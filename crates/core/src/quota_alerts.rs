//! Durable at-most-once claims precede delivery to an external notification API.
use crate::{
    quota_forecast::{MINUTE_MS, WARNING_HORIZON_MS},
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
    pub limit_hit_at: DateTime<Utc>,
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
    mut deliver: impl FnMut(&Alert) -> Result<()>,
) -> Result<Value> {
    if !enabled {
        return Ok(json!({"state":"disabled","shown":0,"failed":0}));
    }
    let mut shown = 0;
    let mut failed = 0;
    for row in readings {
        let Some((provider, window, reset, sampled, as_of, used, eta)) = (|| {
            Some((
                row["provider"].as_str()?,
                row["window"].as_str()?,
                row["reset_at"].as_str()?,
                row["sampled_at"].as_str()?,
                parse_time(row["forecast"]["as_of"].as_str()?)?,
                row["forecast"]["current_used_percentage"].as_f64()?,
                parse_time(row["forecast"]["limit_hit_at"].as_str()?)?,
            ))
        })() else {
            continue;
        };
        let Some(reset_ms) = parse_time(reset).map(|t| t.timestamp_millis()) else {
            continue;
        };
        let Some(sampled_ms) = parse_time(sampled).map(|t| t.timestamp_millis()) else {
            continue;
        };
        if reset_ms <= now_ms
            || !(0..=20 * MINUTE_MS).contains(&(now_ms - sampled_ms))
            || !(sampled_ms..=now_ms).contains(&as_of.timestamp_millis())
            || row["forecast"]["limit_hit_supported"].as_bool() != Some(true)
            || !(0.0..100.0).contains(&used)
            || !row["used_percentage"]
                .as_f64()
                .is_some_and(|observed| (0.0..=used).contains(&observed))
            || !(1..=WARNING_HORIZON_MS).contains(&(eta.timestamp_millis() - now_ms))
            || eta.timestamp_millis() >= reset_ms
        {
            continue;
        }
        // Respect any warning already claimed for this window by an older version.
        let legacy_key = |threshold: u8| -> Result<String> {
            Ok(claim_key(&serde_json::to_vec(&(
                provider, window, reset_ms, threshold,
            ))?))
        };
        let key = claim_key(&serde_json::to_vec(&(provider, window, reset_ms))?);
        let alert = Alert {
            provider: provider.into(),
            window: window.into(),
            reset_at: reset.into(),
            remaining_percentage: 100.0 - used,
            limit_hit_at: eta,
        };
        let mut entry = json!({"state":"claimed","claimed_epoch_ms":now_ms,"alert":alert});
        if s.conn.execute(
            "INSERT INTO settings SELECT ?,? WHERE NOT EXISTS(SELECT 1 FROM settings WHERE key IN (?,?)) ON CONFLICT(key) DO NOTHING",
            duckdb::params![key, entry.to_string(), legacy_key(20)?, legacy_key(5)?],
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
                hits.push(a.limit_hit_at.timestamp_millis());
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
}
