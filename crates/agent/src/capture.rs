//! Sends what the coding CLIs keep in their own files, through the same one-page queue as T3 history.
use crate::{Page, Sender, content_policy, native, privacy, storage::Incoming};
use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, params};
use std::collections::HashMap;

const FILE: &str = "native_file";
const ROWS: usize = 1000;
const BYTES: usize = 4 * 1024 * 1024;

struct Queue<'a> {
    sender: &'a Sender,
    stamps: HashMap<String, String>,
    rows: Vec<Incoming>,
    revisions: Vec<(String, String, String, String)>,
    bytes: usize,
}

impl Queue<'_> {
    /// The page and the note of what it contains become durable together, then the page is sent.
    fn flush(&mut self) -> Result<()> {
        if self.revisions.is_empty() {
            return Ok(());
        }
        let tx = self.sender.db.unchecked_transaction()?;
        if !self.rows.is_empty() {
            let body = serde_json::to_string(&Page {
                protocol: 1,
                instance: &self.sender.pair.name,
                rows: &self.rows,
            })?;
            ensure!(body.len() <= 64 * 1024 * 1024, "Oversize page");
            tx.execute("INSERT INTO pending VALUES(1,?)", [body])?;
        }
        for (project, kind, source, revision) in self.revisions.drain(..) {
            tx.prepare_cached("INSERT OR REPLACE INTO revisions VALUES(?,?,?,?)")?
                .execute(params![project, kind, source, revision])?;
        }
        tx.commit()?;
        self.rows.clear();
        self.bytes = 0;
        self.sender.drain()
    }
}

impl native::Sink for Queue<'_> {
    fn stamp(&self, key: &str) -> Option<String> {
        self.stamps.get(key).cloned()
    }
    fn policy(&self, project: &str) -> Option<String> {
        let excluded = self
            .sender
            .pair
            .exclude_projects
            .iter()
            .any(|p| p == project);
        (!excluded).then(|| content_policy(&self.sender.pair).into())
    }
    fn accept(&mut self, rows: Vec<Incoming>) -> Result<()> {
        for row in rows {
            let text = serde_json::to_string(&row)?;
            let revision = privacy::hash(&text);
            let sent: Option<String> = self
                .sender
                .db
                .prepare_cached(
                    "SELECT revision FROM revisions WHERE project=? AND kind=? AND source=?",
                )?
                .query_row(params![row.project, row.kind, row.source], |r| r.get(0))
                .optional()?;
            if sent.as_ref() == Some(&revision) {
                continue;
            }
            self.bytes += text.len();
            self.revisions.push((
                row.project.clone(),
                row.kind.clone(),
                row.source.clone(),
                revision,
            ));
            self.rows.push(row);
            if self.rows.len() >= ROWS || self.bytes >= BYTES {
                self.flush()?;
            }
        }
        Ok(())
    }
    fn finished(&mut self, key: String, stamp: String) -> Result<()> {
        // Queued after its rows, so a file never counts as read before they are saved.
        self.revisions
            .push((String::new(), FILE.into(), key, stamp));
        if self.revisions.len() >= ROWS * 2 {
            self.flush()?;
        }
        Ok(())
    }
    fn running(&mut self) -> bool {
        true
    }
}

pub fn scan(sender: &Sender, sqlite_path: &str, since: Option<&str>) -> Result<native::Report> {
    let stamps = sender
        .db
        .prepare("SELECT source,revision FROM revisions WHERE project='' AND kind=?")?
        .query_map([FILE], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut queue = Queue {
        sender,
        stamps,
        rows: vec![],
        revisions: vec![],
        bytes: 0,
    };
    let scope = native::Scope {
        home: match &sender.pair.history_home {
            Some(home) => home.into(),
            None => dirs::home_dir().context("No home directory")?,
        },
        instance: &sender.pair.name,
        display_name: &sender.pair.display_name,
        policy: content_policy(&sender.pair),
        key: None,
        retention_days: 90,
        since: since.and_then(crate::storage::parse_time),
        known: native::Known::load(sqlite_path)?,
    };
    let report = native::collect(&scope, &mut queue)?;
    queue.flush()?;
    Ok(report)
}
