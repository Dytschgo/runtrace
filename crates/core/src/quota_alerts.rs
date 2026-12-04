//! Durable at-most-once claims precede delivery to an external notification API.
use crate::{
    config::Quota,
    quota_forecast::{LimitHitBand, MINUTE_MS, WARNING_HORIZON_MS},
    storage::{Store, parse_time},
};
use anyhow::{Result, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[derive(Debug, Serialize)]
pub struct Alert {
    pub provider: String,
    pub window: String,
    pub reset_at: String,
    pub remaining_percentage: f64,
    pub limit_hit_at: Option<DateTime<Utc>>,
    pub limit_hit_band: Option<LimitHitBand>,
    pub early_notice_used_pct: Option<u8>,
}

pub fn valid_provider(provider: &str) -> bool {
    (1..=64).contains(&provider.len())
        && provider
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn snooze_key(provider: &str) -> String {
    format!("quota:snooze:{}", provider.to_ascii_lowercase())
}

/// Notification choices saved from the dashboard. Once saved they take precedence over `[quota]` in config.toml, the
/// same way a saved budget policy does; deleting them returns to the configuration.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NotificationSettings {
    pub notifications: bool,
    pub early_notice_used_pct: Option<u8>,
    #[serde(default)]
    pub muted_providers: Vec<String>,
}

const SETTINGS_KEY: &str = "quota:notification_settings";
/// How long a snooze lasts.
pub const SNOOZE_MINUTES: i64 = 30;

impl NotificationSettings {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.early_notice_used_pct
                .is_none_or(|pct| (1..=99).contains(&pct)),
            "early_notice_used_pct must be between 1 and 99"
        );
        ensure!(
            self.muted_providers.len() <= 32,
            "muted_providers can name at most 32 providers"
        );
        ensure!(
            self.muted_providers.iter().all(|p| valid_provider(p)),
            "muted_providers must contain provider identifiers"
        );
        Ok(())
    }
}

/// The saved choices, if any were saved and still parse.
pub fn saved_settings(s: &Store) -> Option<NotificationSettings> {
    s.setting(SETTINGS_KEY)
        .and_then(|v| serde_json::from_str::<NotificationSettings>(&v).ok())
        .filter(|v| v.validate().is_ok())
}

/// The options notices are checked against: the saved choices over the configuration.
pub fn effective(s: &Store, config: &Quota) -> Quota {
    match saved_settings(s) {
        Some(saved) => Quota {
            notifications: saved.notifications,
            early_notice_used_pct: saved.early_notice_used_pct,
            muted_providers: saved.muted_providers,
            ..config.clone()
        },
        None => config.clone(),
    }
}

pub fn save_settings(s: &Store, settings: &NotificationSettings) -> Result<()> {
    settings.validate()?;
    s.set(SETTINGS_KEY, &serde_json::to_string(settings)?)
}

pub fn clear_settings(s: &Store) -> Result<()> {
    s.conn
        .execute("DELETE FROM settings WHERE key=?", [SETTINGS_KEY])?;
    Ok(())
}

/// What the dashboard shows: the options in effect, where they come from, and every provider still snoozed.
pub fn settings_report(s: &Store, config: &Quota, now_ms: i64) -> Result<Value> {
    let saved = saved_settings(s);
    let quota = effective(s, config);
    let mut statement = s
        .conn
        .prepare("SELECT key, value FROM settings WHERE key LIKE 'quota:snooze:%' ORDER BY key")?;
    let snoozed = statement
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .filter_map(|row| row.ok())
        .filter_map(|(key, value)| {
            let until = value.parse::<i64>().ok().filter(|until| *until > now_ms)?;
            Some(json!({
                "provider": key.trim_start_matches("quota:snooze:"),
                "snoozed_until": DateTime::from_timestamp_millis(until)?,
            }))
        })
        .collect::<Vec<_>>();
    Ok(json!({
        "notifications": quota.notifications,
        "early_notice_used_pct": quota.early_notice_used_pct,
        "muted_providers": quota.muted_providers,
        "source": if saved.is_some() { "saved" } else { "config" },
        "snooze_minutes": SNOOZE_MINUTES,
        "snoozed": snoozed,
    }))
}

pub fn snooze(s: &Store, provider: &str, now_ms: i64) -> Result<DateTime<Utc>> {
    anyhow::ensure!(valid_provider(provider), "Invalid quota provider");
    let until = DateTime::from_timestamp_millis(now_ms)
        .and_then(|now| now.checked_add_signed(chrono::Duration::minutes(SNOOZE_MINUTES)))
        .ok_or_else(|| anyhow::anyhow!("Invalid snooze timestamp"))?;
    s.set(&snooze_key(provider), &until.timestamp_millis().to_string())?;
    Ok(until)
}

/// The caller supplies current readings and a native sink. Claims are committed
/// before the side effect, so a crash or restart cannot repeat a window warning.
/// A crash after claiming but before display can lose a warning; the claim state
/// remains inspectable instead of silently promising exactly-once OS delivery.
pub fn dispatch(
    s: &Store,
    enabled: bool,
    now_ms: i64,
    readings: &[Value],
    deliver: impl FnMut(&Alert) -> Result<()>,
) -> Result<Value> {
    dispatch_configured(
        s,
        &Quota {
            notifications: enabled,
            ..Quota::default()
        },
        now_ms,
        readings,
        deliver,
    )
}

pub fn dispatch_configured(
    s: &Store,
    config: &Quota,
    now_ms: i64,
    readings: &[Value],
    mut deliver: impl FnMut(&Alert) -> Result<()>,
) -> Result<Value> {
    if !config.notifications {
        return Ok(json!({"state":"disabled","shown":0,"failed":0}));
    }
    let mut shown = 0;
    let mut failed = 0;
    for row in readings {
        let Some((provider, window, reset, sampled_ms, reset_ms, observed)) = (|| {
            Some((
                row["provider"].as_str()?,
                row["window"].as_str()?,
                row["reset_at"].as_str()?,
                parse_time(row["sampled_at"].as_str()?)?.timestamp_millis(),
                parse_time(row["reset_at"].as_str()?)?.timestamp_millis(),
                row["used_percentage"].as_f64()?,
            ))
        })() else {
            continue;
        };
        if reset_ms <= now_ms
            || !(0..=20 * MINUTE_MS).contains(&(now_ms - sampled_ms))
            || !(0.0..100.0).contains(&observed)
            || config
                .muted_providers
                .iter()
                .any(|muted| muted.eq_ignore_ascii_case(provider))
            || s.setting(&snooze_key(provider))
                .and_then(|v| v.parse::<i64>().ok())
                .is_some_and(|until| now_ms < until)
        {
            continue;
        }
        let forecast = &row["forecast"];
        let crossing = (|| {
            let as_of = parse_time(forecast["as_of"].as_str()?)?.timestamp_millis();
            let used = forecast["current_used_percentage"].as_f64()?;
            let eta = parse_time(forecast["limit_hit_at"].as_str()?)?;
            ((sampled_ms..=now_ms).contains(&as_of)
                && forecast["limit_hit_supported"].as_bool() == Some(true)
                && (observed..100.0).contains(&used)
                && (1..=WARNING_HORIZON_MS).contains(&(eta.timestamp_millis() - now_ms))
                && eta.timestamp_millis() < reset_ms)
                .then_some((eta, used))
        })();
        let threshold = config
            .early_notice_used_pct
            .filter(|pct| observed >= f64::from(*pct));
        if crossing.is_none() && threshold.is_none() {
            continue;
        }
        // Respect any warning already claimed for this window by an older version.
        let legacy_key = |threshold: u8| -> Result<String> {
            Ok(claim_key(&serde_json::to_vec(&(
                provider, window, reset_ms, threshold,
            ))?))
        };
        let forecast_key = claim_key(&serde_json::to_vec(&(provider, window, reset_ms))?);
        let (key, prior_forecast, eta, used, early) = if let Some((eta, used)) = crossing {
            (forecast_key, None, Some(eta), used, None)
        } else {
            let early_key = claim_key(&serde_json::to_vec(&(provider, window, reset_ms, "early"))?);
            // Skip the early notice after any forecast warning for this window.
            (early_key, Some(forecast_key), None, observed, threshold)
        };
        let alert = Alert {
            provider: provider.into(),
            window: window.into(),
            reset_at: reset.into(),
            remaining_percentage: 100.0 - used,
            limit_hit_at: eta,
            limit_hit_band: eta
                .and_then(|_| serde_json::from_value(forecast["limit_hit_band"].clone()).ok()),
            early_notice_used_pct: early,
        };
        let mut entry = json!({"state":"claimed","claimed_epoch_ms":now_ms,"alert":alert});
        if s.conn.execute(
            "INSERT INTO settings SELECT ?,? WHERE NOT EXISTS(SELECT 1 FROM settings WHERE key IN (?,?,?)) ON CONFLICT(key) DO NOTHING",
            duckdb::params![key, entry.to_string(), prior_forecast, legacy_key(20)?, legacy_key(5)?],
        )? == 0
        {
            if s.setting(&key)
                .and_then(|v| serde_json::from_str::<Value>(&v).ok())
                .is_some_and(|v| v["state"] != "shown")
            {
                failed += 1;
            }
            continue;
        }
        match deliver(&alert) {
            Ok(()) => {
                entry["state"] = json!("shown");
                shown += 1;
            }
            Err(_) => {
                entry["state"] = json!("failed");
                entry["error_category"] = json!("native_notification_failed");
                failed += 1;
            }
        }
        s.set(&key, &entry.to_string())?;
    }
    Ok(json!({"state":if failed>0 {"failed"} else {"ready"},"shown":shown,"failed":failed}))
}

fn claim_key(identity: &[u8]) -> String {
    format!(
        "quota:notification:{}",
        hex::encode(Sha256::digest(identity))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quota_forecast::{History, Reading};

    fn config(tmp: &tempfile::TempDir) -> crate::config::Config {
        let mut c: crate::config::Config =
            toml::from_str(include_str!("../../../config/default.toml")).unwrap();
        c.storage.duckdb_path = tmp.path().join("test.duckdb").to_string_lossy().into();
        c.storage.archive_path = tmp.path().join("archive").to_string_lossy().into();
        c
    }
    fn row(at: i64, reset: i64, used: f64) -> Value {
        let mut history = History::default();
        history.insert(
            "synthetic".into(),
            "five_hour".into(),
            300,
            reset,
            vec![
                Reading {
                    at: at - 30 * MINUTE_MS,
                    used: 90.0,
                },
                Reading { at, used },
            ],
        );
        let forecast = history
            .project("synthetic", "five_hour", reset, at)
            .map(|p| p.summary());
        json!({"provider":"synthetic","window":"five_hour","used_percentage":used,
               "sampled_at":DateTime::from_timestamp_millis(at).unwrap(),
               "reset_at":DateTime::from_timestamp_millis(reset).unwrap(),"forecast":forecast})
    }
    #[test]
    fn forecast_claim_is_once_per_window_and_survives_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let c = config(&tmp);
        let at = parse_time("2026-11-17T12:00:00Z")
            .unwrap()
            .timestamp_millis();
        let s = Store::open(&c).unwrap();
        let reset = at + 60 * MINUTE_MS;
        let mut hits = vec![];
        dispatch(&s, true, at, &[row(at, reset, 92.)], |_| {
            panic!("unsupported forecast warned")
        })
        .unwrap();
        dispatch(
            &s,
            true,
            at,
            &[row(at, reset, 98.), row(at, reset, 99.)],
            |a| {
                hits.push(a.limit_hit_at.unwrap().timestamp_millis());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(hits.len(), 1);
        assert!((at..reset).contains(&hits[0]));
        drop(s);
        let s = Store::open(&c).unwrap();
        let mut same = row(at, reset, 99.);
        same["reset_at"] = json!("2026-11-17T14:00:00+01:00");
        dispatch(&s, true, at, &[same], |_| {
            panic!("restart repeated a warning")
        })
        .unwrap();
        let next = row(at, reset + 60 * MINUTE_MS, 98.);
        assert_eq!(
            dispatch(&s, true, at, &[next], |_| Ok(())).unwrap()["shown"],
            1
        );
        let old_reset = reset + 120 * MINUTE_MS;
        let old_claim =
            claim_key(&serde_json::to_vec(&("synthetic", "five_hour", old_reset, 20u8)).unwrap());
        s.set(&old_claim, r#"{"state":"shown"}"#).unwrap();
        dispatch(&s, true, at, &[row(at, old_reset, 98.)], |_| {
            panic!("upgrade repeated a warning")
        })
        .unwrap();
    }
    #[test]
    fn disabled_stale_expired_invalid_and_failed_delivery_are_honest() {
        let tmp = tempfile::tempdir().unwrap();
        let c = config(&tmp);
        let s = Store::open(&c).unwrap();
        let at = parse_time("2026-11-17T12:00:00Z")
            .unwrap()
            .timestamp_millis();
        let reset = at + 60 * MINUTE_MS;
        let warning = row(at, reset, 98.);
        assert_eq!(
            dispatch(&s, false, at, std::slice::from_ref(&warning), |_| panic!(
                "disabled warning"
            ))
            .unwrap()["state"],
            "disabled"
        );
        assert_eq!(
            s.conn
                .query_row(
                    "SELECT count(*) FROM settings WHERE key LIKE 'quota:notification:%'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            0
        );
        for now in [at + 21 * 60_000, at + 4 * 60 * 60_000, at - 6 * 60_000] {
            dispatch(&s, true, now, std::slice::from_ref(&warning), |_| {
                panic!("invalid freshness")
            })
            .unwrap();
        }
        let mut invalid = warning.clone();
        invalid["used_percentage"] = json!(-1.0);
        dispatch(&s, true, at, &[invalid], |_| panic!("invalid value")).unwrap();
        let failed = dispatch(&s, true, at, std::slice::from_ref(&warning), |_| {
            anyhow::bail!("synthetic sink failure")
        })
        .unwrap();
        assert_eq!(failed["failed"], 1);
        let repeated = dispatch(&s, true, at, &[warning], |_| {
            panic!("failed claim must not repeat")
        })
        .unwrap();
        assert_eq!(repeated["state"], "failed");
        assert_eq!(repeated["failed"], 1);
    }

    #[test]
    fn saved_notification_settings_override_config_and_list_live_snoozes() {
        let tmp = tempfile::tempdir().unwrap();
        let c = config(&tmp);
        let s = Store::open(&c).unwrap();
        let at = parse_time("2026-11-17T12:00:00Z")
            .unwrap()
            .timestamp_millis();
        let configured = Quota {
            early_notice_used_pct: Some(80),
            ..Quota::default()
        };
        let report = settings_report(&s, &configured, at).unwrap();
        assert_eq!(report["source"], "config");
        assert_eq!(report["early_notice_used_pct"], 80);
        assert_eq!(report["snoozed"], json!([]));
        let invalid = NotificationSettings {
            notifications: true,
            early_notice_used_pct: Some(100),
            muted_providers: vec![],
        };
        assert!(save_settings(&s, &invalid).is_err());
        let bad_provider = NotificationSettings {
            early_notice_used_pct: None,
            muted_providers: vec!["not a provider".into()],
            ..invalid.clone()
        };
        assert!(save_settings(&s, &bad_provider).is_err());
        let saved = NotificationSettings {
            notifications: false,
            early_notice_used_pct: Some(70),
            muted_providers: vec!["codex".into()],
        };
        save_settings(&s, &saved).unwrap();
        let quota = effective(&s, &configured);
        assert!(!quota.notifications);
        assert_eq!(quota.early_notice_used_pct, Some(70));
        assert_eq!(quota.muted_providers, vec!["codex".to_string()]);
        assert!(quota.checks);
        snooze(&s, "claude", at).unwrap();
        snooze(&s, "grok", at - 31 * MINUTE_MS).unwrap();
        let report = settings_report(&s, &configured, at).unwrap();
        assert_eq!(report["source"], "saved");
        assert_eq!(report["snoozed"].as_array().unwrap().len(), 1);
        assert_eq!(report["snoozed"][0]["provider"], "claude");
        assert_eq!(
            dispatch_configured(&s, &quota, at, &[row(at, at + 60 * MINUTE_MS, 98.)], |_| {
                panic!("disabled")
            })
            .unwrap()["state"],
            "disabled"
        );
        clear_settings(&s).unwrap();
        assert_eq!(
            settings_report(&s, &configured, at).unwrap()["source"],
            "config"
        );
        assert_eq!(effective(&s, &configured).early_notice_used_pct, Some(80));
    }

    #[test]
    fn early_notice_and_provider_snooze_do_not_consume_the_forecast_claim() {
        let tmp = tempfile::tempdir().unwrap();
        let c = config(&tmp);
        let at = parse_time("2026-11-17T12:00:00Z")
            .unwrap()
            .timestamp_millis();
        let reset = at + 120 * MINUTE_MS;
        let s = Store::open(&c).unwrap();
        let mut options = Quota {
            early_notice_used_pct: Some(90),
            muted_providers: vec!["SYNTHETIC".into()],
            ..Quota::default()
        };
        let mut early = row(at, reset, 92.);
        early["forecast"] = Value::Null;
        dispatch_configured(&s, &options, at, &[early.clone()], |_| panic!("muted")).unwrap();
        options.muted_providers.clear();
        let until = snooze(&s, "Synthetic", at).unwrap().timestamp_millis();
        drop(s);
        let s = Store::open(&c).unwrap();
        let at = until - MINUTE_MS;
        let reading = row(at, reset, 98.);
        dispatch_configured(&s, &options, at, &[reading], |_| panic!("snoozed")).unwrap();
        early["sampled_at"] = json!(DateTime::from_timestamp_millis(until).unwrap());
        assert_eq!(
            dispatch_configured(&s, &options, until, &[early.clone(), early], |alert| {
                assert_eq!(alert.early_notice_used_pct, Some(90));
                assert!(alert.limit_hit_at.is_none());
                Ok(())
            })
            .unwrap()["shown"],
            1
        );
        assert_eq!(
            dispatch_configured(&s, &options, until, &[row(until, reset, 98.)], |alert| {
                let eta = alert.limit_hit_at.unwrap();
                let band = alert.limit_hit_band.as_ref().unwrap();
                assert!(band.earliest_at <= eta);
                assert!(band.latest_at.is_none_or(|end| end >= eta));
                Ok(())
            })
            .unwrap()["shown"],
            1
        );
    }
}
