//! Durable at-most-once claims precede delivery to an external notification API.
use crate::{
    config::Quota,
    quota_forecast::{LimitHitBand, MINUTE_MS, WARNING_HORIZON_MS},
    storage::{Store, parse_time},
};
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::Serialize;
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

pub fn snooze(s: &Store, provider: &str, now_ms: i64) -> Result<DateTime<Utc>> {
    anyhow::ensure!(valid_provider(provider), "Invalid quota provider");
    let until = DateTime::from_timestamp_millis(now_ms)
        .and_then(|now| now.checked_add_signed(chrono::Duration::minutes(30)))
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
