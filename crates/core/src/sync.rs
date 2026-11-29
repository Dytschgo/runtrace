//! One computer's history, read by another Runtrace (the hub) so a single dashboard shows several machines.
//!
//! The sharing computer exports its own records (never ones it received from others) in pages ordered by when it
//! stored them. The hub writes each page under the peer's machine name, with the cursor in the same transaction, so a
//! stopped pull resumes where it left off. Writing an unchanged record is a no-op, which makes re-reading safe: every
//! pull starts a little before the cursor, to cover records the peer committed late, and a pull whose counts disagree
//! with the peer's reads everything again.
use crate::storage::Store;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

/// Bumped when the pages change shape; a hub refuses a peer that speaks another version.
pub const PROTOCOL: u64 = 1;
/// The most records one page carries.
pub const MAX_PAGE: usize = 2000;
/// How far before its cursor each pull starts again.
pub const OVERLAP_MINUTES: i64 = 15;

/// This installation's permanent identity, created the first time it is asked for.
pub fn machine_id(s: &Store) -> Result<String> {
    if let Some(id) = s.setting("machine_id") {
        return Ok(id);
    }
    let id = uuid::Uuid::now_v7().to_string();
    s.set("machine_id", &id)?;
    Ok(id)
}

/// Where a pull continues: after this storage time, and after this record id within it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cursor {
    pub captured_at: String,
    pub id: String,
}
impl Cursor {
    pub fn parse(text: &str) -> Result<Self> {
        if text.is_empty() {
            return Ok(Self::default());
        }
        let (captured_at, id) = text.split_once('|').context("A cursor is <time>|<id>")?;
        ensure!(
            captured_at.is_empty() || crate::storage::parse_time(captured_at).is_some(),
            "The cursor's time is not an RFC 3339 instant"
        );
        Ok(Self {
            captured_at: captured_at.into(),
            id: id.into(),
        })
    }
    pub fn to_text(&self) -> String {
        if self.captured_at.is_empty() {
            String::new()
        } else {
            format!("{}|{}", self.captured_at, self.id)
        }
    }
    /// Comparable position: storage time, then record id. Times share one format, so text order is time order.
    fn position(&self) -> (&str, &str) {
        (&self.captured_at, &self.id)
    }
    /// The same position moved back by the overlap, so records a peer committed after later ones are not skipped.
    pub fn rewound(&self) -> Self {
        match crate::storage::parse_time(&self.captured_at) {
            Some(t) => Self {
                captured_at: (t - chrono::Duration::minutes(OVERLAP_MINUTES))
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                id: String::new(),
            },
            None => Self::default(),
        }
    }
}

/// Content encrypted with this computer's keychain key cannot be read anywhere else, so it stays here.
fn shareable(mut data: Value) -> Value {
    if let Some(o) = data.as_object_mut() {
        for key in ["content_ciphertext", "repository_path_encrypted"] {
            if let Some(v) = o.get_mut(key) {
                *v = Value::Null;
            }
        }
    }
    data
}

/// One page of this computer's own records after `after`, oldest first, from hot and cold storage alike.
pub fn export_page(s: &Store, instance: &str, after: &Cursor, limit: usize) -> Result<Value> {
    let limit = limit.clamp(1, MAX_PAGE);
    let _snapshot = crate::cold::read_snapshot(s)?;
    let mut stmt = s.conn.prepare(
        "SELECT id,kind,source_id,project_id,thread_id,run_id,occurred_at,source_updated_at,capture_quality,capture_source,source_version,captured_at,CAST(data AS VARCHAR) FROM records WHERE instance_id=? AND (captured_at>? OR (captured_at=? AND id>?)) ORDER BY captured_at,id LIMIT ?",
    )?;
    let rows = stmt.query_map(
        duckdb::params![
            instance,
            after.captured_at,
            after.captured_at,
            after.id,
            limit as i64
        ],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                json!({
                    "kind": r.get::<_, String>(1)?,
                    "source_id": r.get::<_, String>(2)?,
                    "project_id": r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    "thread_id": r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                    "run_id": r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                    "occurred_at": r.get::<_, Option<String>>(6)?.unwrap_or_default(),
                    "source_updated_at": r.get::<_, Option<String>>(7)?.unwrap_or_default(),
                    "capture_quality": r.get::<_, Option<String>>(8)?.unwrap_or_default(),
                    "capture_source": r.get::<_, Option<String>>(9)?.unwrap_or_default(),
                    "source_version": r.get::<_, Option<String>>(10)?.unwrap_or_default(),
                    "captured_at": r.get::<_, String>(11)?,
                    "data": r.get::<_, String>(12)?,
                }),
            ))
        },
    )?;
    let mut records = Vec::new();
    let mut last = None;
    for row in rows {
        let (id, mut record) = row?;
        let data: Value = serde_json::from_str(record["data"].as_str().unwrap_or("null"))?;
        record["data"] = shareable(data);
        last = Some(Cursor {
            captured_at: record["captured_at"].as_str().unwrap_or_default().into(),
            id,
        });
        records.push(record);
    }
    let done = records.len() < limit;
    Ok(json!({
        "protocol": PROTOCOL,
        "records": records,
        "next": last.map(|c| c.to_text()).unwrap_or_else(|| after.to_text()),
        "done": done,
    }))
}

/// How many records of each kind this computer holds of its own, for the hub to compare with what it has.
pub fn summary(s: &Store, instance: &str) -> Result<Value> {
    let _snapshot = crate::cold::read_snapshot(s)?;
    let mut stmt = s
        .conn
        .prepare("SELECT kind,count(*) FROM records WHERE instance_id=? GROUP BY kind")?;
    let mut counts = serde_json::Map::new();
    for row in stmt.query_map([instance], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
    })? {
        let (kind, n) = row?;
        counts.insert(kind, json!(n));
    }
    Ok(json!({"protocol": PROTOCOL, "counts": counts}))
}

/// The same counts for what this hub holds of a peer.
pub fn held(s: &Store, peer: &str) -> Result<Value> {
    Ok(summary(s, peer)?["counts"].clone())
}

/// The capture sources a record can name. Anything else came from a newer peer and is kept as `peer`.
fn known_source(source: &str) -> &'static str {
    match source {
        "t3_sqlite_v2" => "t3_sqlite_v2",
        crate::session_logs::SOURCE => crate::session_logs::SOURCE,
        crate::legacy::SOURCE => crate::legacy::SOURCE,
        _ => "peer",
    }
}

pub fn cursor_key(peer: &str) -> String {
    format!("sync_cursor:{peer}")
}

/// Writes one page under the peer's machine name and moves its cursor, in one transaction.
/// Returns how many records changed. Records purged on this hub stay purged.
pub fn import_page(s: &Store, peer: &str, page: &Value) -> Result<usize> {
    ensure!(
        page["protocol"].as_u64() == Some(PROTOCOL),
        "The peer speaks sync protocol {}, this Runtrace speaks {PROTOCOL}; update the older one",
        page["protocol"]
    );
    let records = page["records"]
        .as_array()
        .context("The page has no records list")?;
    let next = Cursor::parse(page["next"].as_str().unwrap_or_default())?;
    s.conn.execute_batch("BEGIN")?;
    let result = (|| -> Result<usize> {
        // Purges on this hub, loaded once per page and applied as Store::blocked applies them.
        let mut threads = std::collections::HashSet::new();
        let mut projects = std::collections::HashSet::new();
        let mut before: Vec<String> = vec![];
        {
            let mut stmt = s.conn.prepare("SELECT scope,source_id FROM tombstones")?;
            for row in
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            {
                let (scope, id) = row?;
                match scope.as_str() {
                    "thread" => {
                        threads.insert(id);
                    }
                    "project" => {
                        projects.insert(id);
                    }
                    "before" => before.push(id),
                    _ => {}
                }
            }
        }
        let mut incoming = Vec::with_capacity(records.len());
        for r in records {
            let text = |k: &str| r[k].as_str().unwrap_or_default().to_string();
            let (kind, source) = (text("kind"), text("source_id"));
            ensure!(
                !kind.is_empty() && !source.is_empty(),
                "A record has no kind or source id"
            );
            let (thread, project, date) =
                (text("thread_id"), text("project_id"), text("occurred_at"));
            if threads.contains(&thread)
                || projects.contains(&project)
                || before.iter().any(|cutoff| cutoff.as_str() > date.as_str())
            {
                continue;
            }
            incoming.push(crate::storage::Incoming {
                kind,
                source,
                project,
                thread,
                run: text("run_id"),
                date,
                updated: text("source_updated_at"),
                quality: text("capture_quality"),
                version: text("source_version"),
                capture_source: known_source(r["capture_source"].as_str().unwrap_or_default()),
                data: r["data"].clone(),
            });
        }
        let changed = s.put_many(peer, incoming)?;
        // Only forward: a page re-read from before the cursor must not move it back, or idle pulls would drift.
        let stored =
            Cursor::parse(&s.setting(&cursor_key(peer)).unwrap_or_default()).unwrap_or_default();
        if !next.captured_at.is_empty() && next.position() > stored.position() {
            s.set(&cursor_key(peer), &next.to_text())?;
        }
        Ok(changed)
    })();
    match result {
        Ok(changed) => {
            s.conn.execute_batch("COMMIT")?;
            s.analytics_committed();
            Ok(changed)
        }
        Err(error) => {
            let _ = s.conn.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

/// Kinds where the peer has more records than this hub, which means a pull missed some.
pub fn missing(peer_counts: &Value, held: &Value) -> Vec<String> {
    peer_counts
        .as_object()
        .map(|o| {
            o.iter()
                .filter(|(kind, n)| {
                    n.as_i64().unwrap_or(0) > held[kind.as_str()].as_i64().unwrap_or(0)
                })
                .map(|(kind, _)| kind.clone())
                .collect()
        })
        .unwrap_or_default()
}

/// A new sharing token: 32 random bytes as hex.
pub fn new_token() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// Compares tokens in time that does not depend on where they differ.
pub fn same_token(given: &str, expected: &str) -> bool {
    let (a, b) = (given.as_bytes(), expected.as_bytes());
    if a.len() != b.len() || b.is_empty() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
