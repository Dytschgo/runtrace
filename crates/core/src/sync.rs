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
    // Check the authoritative read model and read the payloads in one
    // snapshot. A recently captured record can have an old occurrence date
    // and already be cold, so only skip Parquet when no matching key is cold.
    let _snapshot = crate::cold::read_selected(s, &[], &Default::default())?;
    let hot_only = s.analytics_ready()
        && !after.captured_at.is_empty()
        && !s.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM analytics_records a
         WHERE a.instance_id=? AND a.captured_at>=?
         AND EXISTS(SELECT 1 FROM cold_record_keys c WHERE c.id=a.id))",
            duckdb::params![instance, after.captured_at],
            |r| r.get::<_, bool>(0),
        )?;
    let source = if hot_only {
        "records".to_owned()
    } else {
        crate::cold::source(&s.conn, "records", s.content_retention_days)?
    };
    let mut stmt = s.conn.prepare(&format!(
        "SELECT id,kind,source_id,project_id,thread_id,run_id,occurred_at,source_updated_at,capture_quality,capture_source,source_version,captured_at,CAST(data AS VARCHAR) FROM {source} WHERE instance_id=? AND (captured_at>? OR (captured_at=? AND id>?)) ORDER BY captured_at,id LIMIT ?",
    ))?;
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
    // Both sources track logical records across hot replacement, eviction
    // and purge. Offline stores can be opened before analytics initialization.
    let source = if s.analytics_ready() {
        "analytics_records".to_owned()
    } else {
        crate::cold::record_index_source(&s.conn)?
    };
    let mut stmt = s.conn.prepare(&format!(
        "SELECT kind,count(*) FROM {source} WHERE instance_id=? GROUP BY kind"
    ))?;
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
        crate::native::SOURCE => crate::native::SOURCE,
        _ => "peer",
    }
}

pub fn cursor_key(peer: &str) -> String {
    format!("sync_cursor:{peer}")
}

/// Check the response against the actual request, which may start before
/// the durable high-water mark on an overlapping pull.
pub fn page_cursor(page: &Value, after: &Cursor, instance: &str) -> Result<(Cursor, bool)> {
    let (records, next, done) = page_parts(page)?;
    // Record IDs are derived from the exporter’s namespace, never the
    // hub's name for that peer. Ties on captured_at are common in a batch.
    let mut previous = after.clone();
    for record in records {
        let field = |name: &str| record[name].as_str().context("Missing record identity");
        let current = Cursor {
            captured_at: field("captured_at")?.into(),
            id: crate::storage::id(instance, field("kind")?, field("source_id")?),
        };
        ensure!(
            current.position() > previous.position(),
            "The peer page did not advance in order"
        );
        previous = current;
    }
    ensure!(next == previous, "The peer returned a mismatched cursor");
    Ok((next, done))
}

fn page_parts(page: &Value) -> Result<(&[Value], Cursor, bool)> {
    ensure!(
        page["protocol"].as_u64() == Some(PROTOCOL),
        "Unexpected sync page protocol"
    );
    let records = page["records"]
        .as_array()
        .context("The page has no records list")?;
    ensure!(records.len() <= MAX_PAGE, "Too many records in a sync page");
    let next = Cursor::parse(page["next"].as_str().context("Missing sync cursor")?)?;
    let done = page["done"]
        .as_bool()
        .context("Missing sync completion flag")?;
    if let Some(last) = records.last() {
        ensure!(
            !next.id.is_empty() && last["captured_at"].as_str() == Some(&next.captured_at),
            "The cursor does not match the last record"
        );
    } else {
        ensure!(done, "The peer returned an empty nonterminal page");
    }
    Ok((records, next, done))
}

/// A missing or malformed summary cannot establish a successful pull.
pub fn peer_counts(summary: &Value) -> Result<&Value> {
    ensure!(
        summary["protocol"].as_u64() == Some(PROTOCOL),
        "Unexpected sync summary protocol"
    );
    let counts = summary["counts"]
        .as_object()
        .context("Missing sync counts")?;
    ensure!(
        counts
            .iter()
            .all(|(kind, n)| !kind.is_empty() && n.as_i64().is_some_and(|v| v >= 0)),
        "Invalid sync counts"
    );
    Ok(&summary["counts"])
}

/// Writes one page under the peer's machine name and moves its cursor, in one transaction.
/// Returns how many records changed. Records purged on this hub stay purged.
pub fn import_page(s: &Store, peer: &str, page: &Value) -> Result<usize> {
    let (records, next, _) = page_parts(page)?;
    for r in records {
        ensure!(
            !r["data"].is_null()
                && r["captured_at"]
                    .as_str()
                    .and_then(crate::storage::parse_time)
                    .is_some(),
            "Invalid record payload or capture time"
        );
    }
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
            s.commit_analytics()?;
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

/// What a person deleted here, which no later import may bring back.
pub(crate) struct Purged {
    keys: std::collections::HashSet<(String, String)>,
    before: Vec<String>,
}
impl Purged {
    pub fn load(s: &Store) -> Result<Self> {
        let mut purged = Self {
            keys: Default::default(),
            before: vec![],
        };
        let mut stmt = s.conn.prepare("SELECT scope,source_id FROM tombstones")?;
        for entry in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (scope, key) = entry?;
            if scope == "before" {
                purged.before.push(key);
            } else {
                purged.keys.insert((scope, key));
            }
        }
        Ok(purged)
    }
    pub fn covers(&self, instance: &str, r: &crate::storage::Incoming) -> bool {
        let named = |scope: &str, key: String| self.keys.contains(&(scope.into(), key));
        named("thread", r.thread.clone())
            || named("project", r.project.clone())
            || named("record", crate::storage::id(instance, &r.kind, &r.source))
            || self
                .before
                .iter()
                .any(|t| crate::storage::time_before(&r.date, t))
    }
}

/// The sender retries an unacknowledged page. Use the same source keys and
/// transaction as a pull, without moving a previous installation's pull cursor.
pub fn import_agent(
    s: &Store,
    instance: &str,
    mut rows: Vec<crate::storage::Incoming>,
) -> Result<usize> {
    ensure!(
        !rows.is_empty() && rows.len() <= MAX_PAGE,
        "Invalid agent batch size"
    );
    for row in &mut rows {
        ensure!(
            !row.source.is_empty()
                && row.data.is_object()
                && !["content_ciphertext", "repository_path_encrypted"]
                    .iter()
                    .any(|key| row.data.get(key).is_some_and(|v| !v.is_null()))
                && matches!(
                    row.kind.as_str(),
                    "instance"
                        | "project"
                        | "thread"
                        | "run"
                        | "answer"
                        | "prompt"
                        | "agent"
                        | "model_turn"
                        | "tool"
                )
                && (row.kind != "instance" || row.source == instance),
            "Invalid agent record"
        );
        row.capture_source = if row.version.starts_with(crate::native::VERSION_PREFIX) {
            crate::native::SOURCE
        } else {
            "t3_sqlite_v2"
        };
    }
    s.conn.execute_batch("BEGIN")?;
    let write = || -> Result<usize> {
        let purged = Purged::load(s)?;
        rows.retain(|r| !purged.covers(instance, r));
        s.put_many(instance, rows)
    };
    match write() {
        Ok(n) => {
            s.commit_analytics()?;
            Ok(n)
        }
        Err(e) => {
            let _ = s.conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}
