//! Writes what `native` reads from the coding CLIs' own files into this installation's database.
use crate::{
    config::Config,
    native::{self, Known, Scope, Sink},
    privacy,
    storage::{Incoming, Store, parse_time},
    sync::Purged,
};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::collections::HashMap;

/// Files read completely, remembered beside the T3 source's revisions.
const FILE: &str = "native_file";
const BATCH: usize = 1000;

struct Writer<'a, R: FnMut() -> bool> {
    s: &'a Store,
    instance: &'a str,
    default_policy: &'a str,
    policies: HashMap<String, String>,
    stamps: HashMap<String, String>,
    purged: Purged,
    rows: Vec<Incoming>,
    read: HashMap<(&'static str, String), String>,
    changed: usize,
    ready: R,
}

impl<R: FnMut() -> bool> Writer<'_, R> {
    /// Records and the note that their file was read are committed together.
    fn flush(&mut self) -> Result<()> {
        while !self.rows.is_empty() || !self.read.is_empty() {
            let rest = self.rows.split_off(self.rows.len().min(BATCH));
            let rows = std::mem::replace(&mut self.rows, rest);
            let read = if self.rows.is_empty() {
                std::mem::take(&mut self.read)
            } else {
                HashMap::new()
            };
            self.s.begin_record_batch()?;
            let write = (|| {
                let changed = self.s.put_many(self.instance, rows)?;
                self.s.save_revisions(self.instance, read)?;
                Ok::<_, anyhow::Error>(changed)
            })();
            match write {
                Ok(changed) => {
                    self.s.commit_record_batch()?;
                    self.changed += changed;
                }
                Err(error) => {
                    let _ = self.s.rollback_record_batch();
                    return Err(error);
                }
            }
        }
        Ok(())
    }
}

impl<R: FnMut() -> bool> Sink for Writer<'_, R> {
    fn stamp(&self, key: &str) -> Option<String> {
        self.stamps.get(key).cloned()
    }
    fn policy(&self, project: &str) -> Option<String> {
        Some(
            self.policies
                .get(project)
                .map_or(self.default_policy, String::as_str)
                .into(),
        )
    }
    fn accept(&mut self, rows: Vec<Incoming>) -> Result<()> {
        let purged = &self.purged;
        self.rows.extend(
            rows.into_iter()
                .filter(|r| !purged.covers(self.instance, r)),
        );
        if self.rows.len() >= BATCH {
            self.flush()?;
        }
        Ok(())
    }
    fn finished(&mut self, key: String, stamp: String) -> Result<()> {
        self.read.insert((FILE, key), stamp);
        if self.read.len() >= BATCH {
            self.flush()?;
        }
        Ok(())
    }
    fn running(&mut self) -> bool {
        (self.ready)()
    }
}

/// The instant up to which a machine's CLI usage was already imported once from its session logs. Native capture starts
/// after it, so that usage is not counted twice.
pub fn since(s: &Store, instance: &str) -> Result<Option<String>> {
    let source = if s.analytics_ready() {
        "analytics_records".to_string()
    } else {
        crate::cold::source(&s.conn, "records", s.content_retention_days)?
    };
    Ok(s.conn.query_row(
        &format!("SELECT max(coalesce(source_updated_at,occurred_at)) FROM {source} WHERE instance_id=? AND kind='model_turn' AND capture_source='session_logs'"),
        [instance],
        |r| r.get(0),
    )?)
}

/// Reads every CLI file that changed since the last pass.
pub fn collect(c: &Config, s: &Store, ready: impl FnMut() -> bool) -> Result<Value> {
    if !c.source.native || c.capture.default_policy == "disabled" {
        return Ok(json!({"state":"disabled"}));
    }
    let home = match crate::config::fixture_env("NATIVE_HOME") {
        Some(home) => home.into(),
        // A test run must never read the real history of whoever runs it.
        None if std::env::var("RUNTRACE_TEST_FIXTURES").as_deref() == Ok("1") => {
            return Ok(json!({"state":"disabled"}));
        }
        None => dirs::home_dir().context("No home folder found")?,
    };
    let started = std::time::Instant::now();
    let policies: HashMap<String, String> = s
        .conn
        .prepare("SELECT substr(key,9),value FROM settings WHERE starts_with(key,'privacy:')")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<duckdb::Result<_>>()?;
    let stamps = s
        .conn
        .prepare("SELECT source_id,revision FROM source_revisions WHERE instance_id=? AND kind=?")?
        .query_map([c.source.instance_id.as_str(), FILE], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<duckdb::Result<_>>()?;
    let encrypted = c.capture.default_policy == "full_encrypted"
        || policies.values().any(|p| p == "full_encrypted");
    let scope = Scope {
        home,
        instance: &c.source.instance_id,
        display_name: &c.source.display_name,
        policy: &c.capture.default_policy,
        key: encrypted.then(|| privacy::key(false)).transpose()?,
        retention_days: c.storage.content_retention_days,
        since: since(s, &c.source.instance_id)?
            .as_deref()
            .and_then(parse_time),
        known: Known::load(&c.source.sqlite_path)?,
    };
    let mut writer = Writer {
        s,
        instance: &c.source.instance_id,
        default_policy: &c.capture.default_policy,
        policies,
        stamps,
        purged: Purged::load(s)?,
        rows: Vec::new(),
        read: HashMap::new(),
        changed: 0,
        ready,
    };
    let report = native::collect(&scope, &mut writer)?;
    writer.flush()?;
    let mut out = serde_json::to_value(report)?;
    out["state"] = json!(if out["complete"] == true {
        "synced"
    } else {
        "deferred"
    });
    out["changed"] = json!(writer.changed);
    out["duration_ms"] = json!(started.elapsed().as_millis() as u64);
    Ok(out)
}
