//! Read the full logical store for scripts/hcd/coldkill.
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use t3ui_core::{
    cold,
    config::Config,
    storage::{Incoming, Store},
};

const TABLES: [(&str, &str, &str); 4] = [
    ("records", "id", "occurred_at"),
    ("events", "event_id", "occurred_at"),
    (
        "quota_samples",
        "provider, window_kind, sampled_at",
        "sampled_at",
    ),
    ("quota_events", "provider, kind, happened_at", "happened_at"),
];

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let path = args.next().context("Expected a fixture config")?;
    let config = Config::load_from(Path::new(&path))?;
    let store = Store::open(&config)?;
    if args.next().as_deref() == Some(std::ffi::OsStr::new("seed-fixture")) {
        println!("{}", seed_fixture(&config, &store)?);
        return Ok(());
    }
    let manifest = store
        .conn
        .prepare("SELECT generation, table_name, path, row_count, sha256 FROM cold_segments ORDER BY generation")?
        .query_map([], |row| {
            Ok(json!({
                "generation": row.get::<_, i64>(0)?,
                "table": row.get::<_, String>(1)?,
                "path": row.get::<_, String>(2)?,
                "rows": row.get::<_, i64>(3)?,
                "sha256": row.get::<_, String>(4)?,
            }))
        })?
        .collect::<duckdb::Result<Vec<_>>>()?;
    let logical = match fingerprint(&config, &store) {
        Ok(tables) => json!({"tables": tables}),
        Err(error) => json!({"error": format!("{error:#}")}),
    };
    println!("{}", json!({"manifest": manifest, "logical": logical}));
    Ok(())
}

fn seed_fixture(config: &Config, store: &Store) -> Result<Value> {
    store.conn.execute_batch("BEGIN")?;
    let mut records = 0;
    for (date, count) in [
        ("2026-09-15T00:00:00.000Z", 512),
        ("2026-10-15T00:00:00.000Z", 4096),
        ("2026-11-20T00:00:00.000Z", 128),
    ] {
        let batch = (0..count)
            .map(|index| Incoming {
                kind: "tool".into(),
                source: format!("{date}-{index}"),
                project: "synthetic-project".into(),
                thread: format!("synthetic-thread-{}", index % 100),
                run: format!("synthetic-run-{}", index % 500),
                date: date.into(),
                updated: date.into(),
                quality: "partial".into(),
                version: "coldkill-fixture".into(),
                capture_source: "t3_sqlite_v2",
                data: json!({
                    "tool_name": "fixture",
                    "status": "completed",
                    "duration_ms": index % 500,
                    "content_redacted": format!("Synthetic tool output {index} for {date}")
                }),
            })
            .collect();
        records += store.put_many(&config.source.instance_id, batch)?;
    }
    store.conn.execute_batch(
        "CREATE TEMP TABLE fixture_quota_times AS
         SELECT strftime(start_at + i * INTERVAL '1 minute', '%Y-%m-%dT%H:%M:%S.000Z') AS sample_time
         FROM (VALUES (TIMESTAMP '2026-09-15', 512), (TIMESTAMP '2026-10-15', 1024),
                      (TIMESTAMP '2026-11-20', 128)) dates(start_at, n),
              range(n) offsets(i);
         INSERT INTO quota_samples SELECT 'fixture', 'weekly', sample_time, 40, NULL, 10080, NULL, 'fixture'
         FROM fixture_quota_times;
         INSERT INTO quota_events SELECT 'fixture', 'rate_limit', sample_time, 'weekly', NULL, 'fixture'
         FROM fixture_quota_times;
         COMMIT; CHECKPOINT;",
    )?;
    Ok(json!({"records_added": records}))
}

fn fingerprint(config: &Config, store: &Store) -> Result<Value> {
    let cutoff = (t3ui_core::storage::clock()
        - chrono::Duration::days(config.storage.hot_retention_days))
    .timestamp_micros();
    let mut fingerprints = serde_json::Map::new();
    let eligible: Vec<i64> = TABLES
        .iter()
        .map(|(table, _, age)| {
            store.conn.query_row(
                &format!("SELECT count(*) FROM {table} WHERE runtrace_time_us({age}) < ?"),
                [cutoff],
                |row| row.get(0),
            )
        })
        .collect::<duckdb::Result<_>>()?;
    let snapshot = cold::read_snapshot(store)?;
    for ((table, keys, _), eligible) in TABLES.into_iter().zip(eligible) {
        let distinct: i64 = store.conn.query_row(
            &format!("SELECT count(*) FROM (SELECT DISTINCT {keys} FROM {table})"),
            [],
            |row| row.get(0),
        )?;
        let mut statement = store.conn.prepare(&format!(
            "SELECT to_json(t) AS row_json FROM {table} t ORDER BY {keys}, row_json"
        ))?;
        let mut rows = statement.query([])?;
        let mut digest = Sha256::new();
        let mut count = 0i64;
        while let Some(row) = rows.next()? {
            let json: String = row.get(0)?;
            digest.update((json.len() as u64).to_le_bytes());
            digest.update(json.as_bytes());
            count += 1;
        }
        fingerprints.insert(
            table.into(),
            json!({
                "rows": count,
                "duplicate_keys": count - distinct,
                "eligible_hot": eligible,
                "sha256": hex::encode(digest.finalize()),
            }),
        );
    }
    drop(snapshot);
    Ok(Value::Object(fingerprints))
}
