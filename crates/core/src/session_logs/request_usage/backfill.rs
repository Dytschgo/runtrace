use super::{
    Cursor, Entry, Provider, Request, Turn, TurnUpdates, fingerprint, native_id, price_requests,
    provider, read_claude, read_codex, read_codex_native, read_muse, reconciles, time,
};
use crate::{cost, privacy, storage::Store};
use anyhow::Result;
use duckdb::params;
use memchr::memmem;
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet},
    fs::{File, Metadata},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RequestUsageState {
    Disabled,
    #[default]
    Pending,
    Scanning,
    Complete,
    Paused,
    Retrying,
    Failed,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct RequestUsageProgress {
    pub state: RequestUsageState,
    pub files_done: usize,
    pub files_total: usize,
    pub files_failed: usize,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub oldest_covered_at: Option<chrono::DateTime<chrono::Utc>>,
    pub turns_exactly_priced: u64,
    pub eta_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_category: Option<&'static str>,
}

const ROOTS: [(&str, Provider); 8] = [
    (".codex/sessions", Provider::Codex),
    (".codex/archived_sessions", Provider::Codex),
    (".codex-meta/sessions", Provider::Codex),
    (".codex-meta/archived_sessions", Provider::Codex),
    (".codex-ollama/sessions", Provider::Codex),
    (".codex-ollama/archived_sessions", Provider::Codex),
    (".claude/projects", Provider::Claude),
    (".local/share/muse/sessions", Provider::Muse),
];

struct FileJob<'a> {
    path: PathBuf,
    provider: Provider,
    session: String,
    turns: &'a [Turn],
    key: String,
    meta: Metadata,
    cursor: Cursor,
    reset: bool,
    newest_turn: i64,
}

fn plan_cursor(
    mut cursor: Cursor,
    meta: &Metadata,
    compressed: bool,
    provider: Provider,
    turns: &[Turn],
) -> (Cursor, bool, bool) {
    let created = meta.created().ok();
    let modified = meta.modified().ok();
    let muse = provider == Provider::Muse;
    // Muse matches native run IDs irrespective of the projected turn window.
    let horizon = if muse {
        i64::MAX
    } else {
        turns.iter().map(|t| t.end).max().unwrap_or_default()
    };
    const PARSER_VERSION: u32 = 4;
    let reset = cursor.parser_version != PARSER_VERSION
        || cursor.observed_len > meta.len()
        || (!compressed && cursor.offset > meta.len())
        || cursor.created != created
        || (cursor.observed_len == meta.len() && cursor.modified != modified)
        || cursor.price_version != cost::version()
        || cursor.windows != fingerprint(turns, cursor.horizon)
        || ((compressed || muse)
            && (cursor.observed_len != meta.len() || cursor.horizon != horizon));
    let unchanged = !reset && cursor.observed_len == meta.len() && cursor.horizon == horizon;
    if reset {
        cursor = Cursor {
            parser_version: PARSER_VERSION,
            created,
            price_version: cost::version().into(),
            ..Default::default()
        };
    }
    cursor.horizon = horizon;
    cursor.observed_len = meta.len();
    cursor.modified = modified;
    cursor.windows = fingerprint(turns, horizon);
    (cursor, reset, unchanged)
}

struct FileScan {
    cursor: Cursor,
    updates: HashMap<usize, TurnUpdates>,
    parsed: usize,
    read: Duration,
    json: Duration,
}

fn scan_file(job: &FileJob<'_>, running: &(impl Fn() -> bool + Sync)) -> Option<FileScan> {
    let file = File::open(&job.path).ok()?;
    let meta = file.metadata().ok()?;
    // If the file moved between discovery and open, the next pass will
    // replan it. An append can safely be read up to the planned length.
    if meta.created().ok() != job.meta.created().ok()
        || meta.len() < job.meta.len()
        || (meta.len() == job.meta.len() && meta.modified().ok() != job.meta.modified().ok())
    {
        return None;
    }
    let turns = job.turns;
    let provider = job.provider;
    let mut cursor = job.cursor.clone();
    let horizon = cursor.horizon;
    let muse = provider == Provider::Muse;
    let compressed = job.path.extension().is_some_and(|x| x == "zst");
    let mut reader: Box<dyn BufRead> = if compressed {
        let decoder = zstd::stream::read::Decoder::new(file.take(job.meta.len())).ok()?;
        Box::new(BufReader::with_capacity(128 * 1024, decoder))
    } else {
        let mut file = file;
        file.seek(SeekFrom::Start(cursor.offset)).ok()?;
        Box::new(BufReader::with_capacity(
            128 * 1024,
            file.take(job.meta.len().saturating_sub(cursor.offset)),
        ))
    };
    let mut line = Vec::new();
    let mut updates: HashMap<usize, TurnUpdates> = HashMap::new();
    let native_turns: HashMap<_, _> = turns
        .iter()
        .enumerate()
        .filter_map(|(i, turn)| Some((turn.native_turn.as_deref()?, i)))
        .collect();
    let mut resume = None;
    let markers: &[&[u8]] = match provider {
        Provider::Codex => &[
            b"\"token_count\"",
            b"\"token_usage_record\"",
            b"\"turn_context\"",
            b"\"task_started\"",
            b"\"task_complete\"",
        ],
        Provider::Claude => &[b"\"assistant\""],
        Provider::Muse => &[b"\"model_completed\"", b"\"terminal\""],
    };
    let markers: Vec<_> = markers.iter().map(memmem::Finder::new).collect();
    let mut parsed = 0;
    let profile = tracing::enabled!(tracing::Level::DEBUG);
    let (mut read, mut json) = (Duration::ZERO, Duration::ZERO);
    for line_index in 0u64.. {
        if line_index % 1024 == 0 && !running() {
            return None;
        }
        line.clear();
        let phase = profile.then(Instant::now);
        let n = reader.read_until(b'\n', &mut line).ok()?;
        if let Some(phase) = phase {
            read += phase.elapsed();
        }
        if n == 0 || line.last() != Some(&b'\n') {
            break;
        }
        if !markers.iter().any(|marker| marker.find(&line).is_some()) {
            cursor.offset += n as u64;
            continue;
        }
        let phase = profile.then(Instant::now);
        if muse {
            if read_muse(&line, &native_turns, &mut updates).is_some() {
                parsed += 1;
            }
            if let Some(phase) = phase {
                json += phase.elapsed();
            }
            cursor.offset += n as u64;
            continue;
        }
        let entry = serde_json::from_slice::<Entry>(&line);
        if let Some(phase) = phase {
            json += phase.elapsed();
        }
        if let Ok(entry) = entry {
            if entry
                .timestamp
                .as_deref()
                .and_then(time)
                .is_some_and(|at| at > horizon)
            {
                if provider != Provider::Codex || native_turns.is_empty() {
                    break;
                }
                // Native Codex records can arrive after the T3 window has
                // closed. Keep the offset before the tail so the next pass
                // can attach rows for turns that are still open today.
                if resume.is_none() {
                    resume = Some(cursor.clone());
                }
            }
            if provider == Provider::Codex && entry.kind == "token_usage_record" {
                if let Some((index, request)) =
                    read_codex_native(entry, &cursor.model, &native_turns)
                {
                    updates.entry(index).or_default().requests.push(request);
                    parsed += 1;
                }
                cursor.offset += n as u64;
                continue;
            }
            let request = match provider {
                Provider::Codex => read_codex(entry, &mut cursor),
                Provider::Claude => read_claude(entry, &job.session),
                Provider::Muse => unreachable!(),
            };
            if let Some(mut req) = request
                && let Some(at) = time(&req.at)
            {
                let mut matched = turns
                    .iter()
                    .enumerate()
                    .filter(|(_, turn)| turn.start <= at && at <= turn.end);
                let window = matched
                    .next()
                    .filter(|_| matched.next().is_none())
                    .map(|(i, _)| i);
                let task = if provider == Provider::Codex {
                    cursor
                        .active_task
                        .as_deref()
                        .and_then(|id| native_turns.get(id))
                        .copied()
                } else {
                    None
                };
                req.task_match = task.is_some();
                req.window_match = window.is_some() && (task.is_none() || task == window);
                if let Some(index) = task.or(window) {
                    updates.entry(index).or_default().requests.push(req);
                    parsed += 1;
                }
            }
        }
        cursor.offset += n as u64;
    }
    if let Some(before_tail) = resume {
        cursor = before_tail;
    }
    Some(FileScan {
        cursor,
        updates,
        parsed,
        read,
        json,
    })
}

fn persist_batch(
    s: &Store,
    instance: &str,
    jobs: &[FileJob<'_>],
    scans: &[Option<FileScan>],
) -> Result<()> {
    if scans.iter().all(Option::is_none) {
        return Ok(());
    }
    let tx = s.conn.unchecked_transaction()?;
    tx.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS request_scan_files(
            file_key VARCHAR, cursor_json VARCHAR, reset BOOLEAN);
         CREATE TEMP TABLE IF NOT EXISTS request_scan_evidence AS
            SELECT * REPLACE (units::VARCHAR AS units)
            FROM request_cost_evidence LIMIT 0;
         DELETE FROM request_scan_files;
         DELETE FROM request_scan_evidence",
    )?;
    {
        let mut files = tx.appender("request_scan_files")?;
        for (job, scan) in jobs.iter().zip(scans) {
            if let Some(scan) = scan {
                files.append_row(params![
                    job.key,
                    serde_json::to_string(&scan.cursor)?,
                    job.reset
                ])?;
            }
        }
        files.flush()?;
    }
    // One lookup per batch for both discarded evidence and the old part of
    // an appended log. The stored alternative groups must survive a resume.
    let mut changed_turns = Vec::new();
    let mut existing = HashMap::new();
    {
        let mut stmt = tx.prepare_cached(
            "SELECT turn_id,payload_hash,file_key,reset,
                    coalesce(alternative_requests_json,requests_json)
             FROM request_cost_evidence JOIN request_scan_files USING(file_key)",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            if row.get::<_, bool>(3)? {
                changed_turns.push(id);
            } else {
                existing.insert(
                    id,
                    (
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(4)?,
                    ),
                );
            }
        }
    }
    {
        let mut evidence = tx.appender("request_scan_evidence")?;
        for (job, scan) in jobs.iter().zip(scans) {
            let Some(scan) = scan else {
                continue;
            };
            for (&index, added) in &scan.updates {
                if added.requests.is_empty() || (job.provider == Provider::Muse && !added.terminal)
                {
                    continue;
                }
                let turn = &job.turns[index];
                let previous = existing
                    .get(&turn.id)
                    .filter(|(revision, file, _)| revision == &turn.revision && file == &job.key)
                    .map(|(_, _, requests)| requests.as_str());
                let (requests, alternatives) =
                    merge_requests(turn, job.provider, previous, &added.requests)?;
                let reconciled = reconciles(turn, &requests);
                let result = reconciled
                    .then(|| price_requests(&turn.model, &requests))
                    .flatten();
                let units = result
                    .map(|(_, units, _)| serde_json::to_string(&units))
                    .transpose()?;
                let [write_5m, write_1h] = if reconciled {
                    requests
                        .iter()
                        .filter_map(|req| Some((req.tokens[2], req.cache_write_1h?)))
                        .fold([0, 0], |[m, h], (writes, hour)| {
                            [m + writes - hour, h + hour]
                        })
                } else {
                    [0, 0]
                };
                evidence.append_row(params![
                    turn.id,
                    turn.revision,
                    cost::version(),
                    job.key,
                    serde_json::to_string(&requests)?,
                    result.map(|(tier, _, _)| tier),
                    units,
                    reconciled,
                    write_5m,
                    write_1h,
                    result.map_or(0, |(_, _, delta)| delta),
                    alternatives
                ])?;
                changed_turns.push(turn.id.clone());
            }
        }
        evidence.flush()?;
    }

    let reprice = s.analytics_ready() && !changed_turns.is_empty();
    let had_ttl = if reprice {
        crate::read_model::stage(&tx, &changed_turns)?;
        crate::read_model::ttl_changes(&tx)?
    } else {
        false
    };
    let eligible = if s.analytics_ready() {
        "AND EXISTS(FROM analytics_records r WHERE r.id=e.turn_id AND r.payload_hash=e.payload_hash
             AND r.project_id NOT IN (SELECT substr(key,9) FROM settings
                                     WHERE starts_with(key,'privacy:') AND value='disabled'))"
    } else {
        ""
    };
    tx.execute_batch(&format!(
        "DELETE FROM request_cost_evidence
         WHERE file_key IN (SELECT file_key FROM request_scan_files WHERE reset);
         INSERT INTO request_cost_evidence BY NAME
         SELECT e.* REPLACE (units::BIGINT[] AS units) FROM request_scan_evidence e
         WHERE NOT EXISTS (SELECT 1 FROM tombstones WHERE scope='record' AND source_id=e.turn_id)
           {eligible}
         ON CONFLICT(turn_id) DO UPDATE SET payload_hash=excluded.payload_hash,price_version=excluded.price_version,
           file_key=excluded.file_key,requests_json=excluded.requests_json,tier=excluded.tier,units=excluded.units,
           reconciled=excluded.reconciled,write_5m=excluded.write_5m,write_1h=excluded.write_1h,
           unknown_ttl_units=excluded.unknown_ttl_units,alternative_requests_json=excluded.alternative_requests_json
         WHERE request_cost_evidence.file_key=excluded.file_key OR request_cost_evidence.units IS NULL
           OR request_cost_evidence.payload_hash<>excluded.payload_hash
           OR request_cost_evidence.price_version<>excluded.price_version"
    ))?;
    tx.prepare_cached(
        "INSERT INTO request_cost_cursors SELECT ?, file_key, cursor_json FROM request_scan_files
         ON CONFLICT(instance_id,file_key) DO UPDATE SET cursor_json=excluded.cursor_json",
    )?
    .execute([instance])?;
    if reprice {
        let refresh_ttl = had_ttl || crate::read_model::ttl_changes(&tx)?;
        crate::read_model::refresh_request_prices(&tx, refresh_ttl)?;
        let changed = if refresh_ttl || changed_turns.len() > 256 {
            None
        } else {
            Some(crate::read_model::changed_records(&tx)?)
        };
        s.analytics_revision().commit(changed, || tx.commit())?;
    } else {
        tx.commit()?;
    }
    Ok(())
}

fn merge_requests(
    turn: &Turn,
    provider: Provider,
    previous: Option<&str>,
    added: &[Request],
) -> Result<(Vec<Request>, Option<String>)> {
    let old: Vec<Request> = previous
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or_default();
    let mut by_id = HashMap::<String, Request>::new();
    for mut req in old.into_iter().chain(added.iter().cloned()) {
        if let Some(previous) = by_id.get(&req.id) {
            // A Claude API message may be repeated for several content blocks.
            if previous.tokens[3] > req.tokens[3] {
                continue;
            }
            if time(&previous.at) < time(&req.at) {
                req.at.clone_from(&previous.at);
            }
        }
        by_id.insert(req.id.clone(), req);
    }
    let mut requests: Vec<_> = by_id.into_values().collect();
    requests.sort_unstable_by(|a, b| a.at.cmp(&b.at).then(a.id.cmp(&b.id)));
    if provider != Provider::Codex {
        return Ok((requests, None));
    }
    // A root ID can also label child responses. Try the direct rows first,
    // then the full native group. Rollout tasks and windows can overlap.
    let groups: [fn(&Request) -> bool; 4] = [
        |req| req.direct_match,
        |req| req.native_match,
        |req| req.task_match,
        |req| req.window_match,
    ];
    let mut selected = Vec::new();
    for filter in groups {
        let group: Vec<_> = requests.iter().filter(|req| filter(req)).cloned().collect();
        if reconciles(turn, &group) {
            selected = group;
            break;
        }
        if selected.is_empty() {
            selected = group;
        }
    }
    let alternatives = (requests.len() != selected.len())
        .then(|| serde_json::to_string(&requests))
        .transpose()?;
    Ok((selected, alternatives))
}

fn inventory(
    s: &Store,
    instance: &str,
    source: &Path,
) -> Result<(Sessions, HashMap<String, Cursor>)> {
    let mut aliases = None;
    let mut by_session: HashMap<(Provider, String), Vec<Turn>> = HashMap::new();
    let snapshot = (!s.analytics_ready())
        .then(|| {
            crate::cold::read_selected(
                s,
                &["records"],
                &crate::cold::RecordScope {
                    kinds: &["model_turn"],
                    ..Default::default()
                },
            )
        })
        .transpose()?;
    // Published facts include cold records, so service attribution can read
    // them without holding an archive publication or file reclamation guard.
    let records = if snapshot.is_some() {
        "records"
    } else {
        "analytics_records"
    };
    let mut stmt = s.conn.prepare(&format!("SELECT id,payload_hash,thread_id,project_id,
        json_extract_string(preview_doc,'$.provider_thread_id'),
        json_extract_string(preview_doc,'$.started_at'),json_extract_string(preview_doc,'$.completed_at'),
        coalesce(resolved_model,model,''),input_tokens,coalesce(cached_input_tokens,0),coalesce(cache_write_tokens,0),
        output_tokens,coalesce(reasoning_tokens,0),json_extract_string(preview_doc,'$.native_turn_id')
      FROM {records} WHERE instance_id=? AND kind='model_turn' AND capture_source IS DISTINCT FROM 'session_logs'
        AND (usage_status='complete' OR (usage_status='partial' AND agent_provider='muse'))
        AND input_tokens IS NOT NULL AND output_tokens IS NOT NULL
        AND project_id NOT IN (SELECT substr(key,9) FROM settings WHERE starts_with(key,'privacy:') AND value='disabled')"))?;
    let mut rows = stmt.query([instance])?;
    while let Some(r) = rows.next()? {
        let Some(id) = r.get::<_, Option<String>>(4)? else {
            continue;
        };
        let Some((provider, native)) = provider(&id) else {
            continue;
        };
        let thread: String = r.get(2)?;
        let session = if native_id(native) {
            native
        } else if let Some(alias) = aliases
            .get_or_insert_with(|| session_aliases(source))
            .get(&(thread, id))
        {
            alias
        } else {
            continue;
        };
        let Some(start) = r.get::<_, Option<String>>(5)?.as_deref().and_then(time) else {
            continue;
        };
        let Some(end) = r.get::<_, Option<String>>(6)?.as_deref().and_then(time) else {
            continue;
        };
        if start > end {
            continue;
        }
        by_session
            .entry((provider, session.to_ascii_lowercase()))
            .or_default()
            .push(Turn {
                id: r.get(0)?,
                revision: r.get(1)?,
                start,
                end,
                model: r.get(7)?,
                tokens: [r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?, r.get(12)?],
                native_turn: r.get(13)?,
            });
    }
    drop(rows);
    drop(stmt);
    drop(snapshot);

    let mut stmt = s
        .conn
        .prepare("SELECT file_key,cursor_json FROM request_cost_cursors WHERE instance_id=?")?;
    let mut cursors = HashMap::new();
    for row in stmt.query_map([instance], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })? {
        let (file, raw) = row?;
        if let Ok(cursor) = serde_json::from_str(&raw) {
            cursors.insert(file, cursor);
        }
    }
    Ok((by_session, cursors))
}

type Sessions = HashMap<(Provider, String), Vec<Turn>>;

fn plan_files<'a>(
    home: &Path,
    instance: &str,
    by_session: &'a Sessions,
    cursors: &mut HashMap<String, Cursor>,
    progress: &mut RequestUsageProgress,
) -> (Vec<FileJob<'a>>, Option<i64>, Option<i64>) {
    let mut groups: HashMap<_, Vec<FileJob<'a>>> = HashMap::new();
    let mut seen = HashSet::new();
    let mut oldest = None;
    let mut failed_at = None;
    for (root, driver) in ROOTS {
        let mut paths = Vec::new();
        let dir = home.join(root);
        crate::quota_sources::files_with_extension(&dir, "jsonl", &mut paths);
        if driver == Provider::Codex {
            crate::quota_sources::files_with_extension(&dir, "zst", &mut paths);
        }
        paths.sort_unstable();
        for path in paths {
            let Some(stem) = path.file_stem().and_then(|v| v.to_str()) else {
                continue;
            };
            let stem = stem.strip_suffix(".jsonl").unwrap_or(stem);
            let session = match driver {
                Provider::Codex => stem
                    .strip_prefix("rollout-")
                    .and_then(|s| s.get(s.len().saturating_sub(36)..)),
                Provider::Claude => Some(stem),
                Provider::Muse if stem == "session" => path
                    .ancestors()
                    .skip(1)
                    .filter_map(|part| part.file_name()?.to_str())
                    .find(|id| by_session.contains_key(&(driver, id.to_ascii_lowercase()))),
                Provider::Muse => None,
            };
            let Some(session) = session.filter(|id| native_id(id)).map(str::to_owned) else {
                continue;
            };
            let group = (driver, session.to_ascii_lowercase());
            let Some(turns) = by_session.get(&group) else {
                continue;
            };
            let key = privacy::hash(&format!("{instance}\0{}", path.to_string_lossy()));
            if !seen.insert(key.clone()) {
                continue;
            }
            let newest_turn = turns.iter().map(|turn| turn.end).max().unwrap_or_default();
            progress.files_total += 1;
            let Ok(meta) = path.metadata() else {
                progress.files_failed += 1;
                failed_at = failed_at.into_iter().chain([newest_turn]).max();
                continue;
            };
            let compressed = path.extension().is_some_and(|x| x == "zst");
            let (cursor, reset, unchanged) = plan_cursor(
                cursors.remove(&key).unwrap_or_default(),
                &meta,
                compressed,
                driver,
                turns,
            );
            oldest = oldest
                .into_iter()
                .chain(turns.iter().map(|turn| turn.start))
                .min();
            progress.bytes_total += meta.len();
            if unchanged {
                progress.files_done += 1;
                progress.bytes_done += meta.len();
            } else {
                groups.entry(group).or_default().push(FileJob {
                    path,
                    session,
                    provider: driver,
                    turns,
                    key,
                    meta,
                    cursor,
                    reset,
                    newest_turn,
                });
            }
        }
    }
    let mut groups: Vec<_> = groups.into_values().collect();
    groups.sort_by_cached_key(|group| {
        // Recent turn windows lead even when old logs were archived recently.
        // Within a session keep the original root/path order. If several
        // files offer evidence for one turn, the first exact result wins.
        std::cmp::Reverse((
            group[0].newest_turn,
            group
                .iter()
                .filter_map(|job| job.meta.modified().ok())
                .max(),
            group[0].path.clone(),
        ))
    });
    (groups.into_iter().flatten().collect(), oldest, failed_at)
}

const BATCH_FILES: usize = 64;
const BATCH_BYTES: u64 = 256 * 1024 * 1024;

fn pending_batch<'a>(jobs: &'a [FileJob<'a>], max_bytes: u64) -> &'a [FileJob<'a>] {
    let mut bytes: u64 = 0;
    let mut sessions = HashSet::new();
    let count = jobs
        .iter()
        .take(BATCH_FILES)
        .take_while(|job| {
            let combined = bytes.saturating_add(job.meta.len());
            let accepted = (sessions.is_empty() || combined <= max_bytes)
                && sessions.insert((job.provider, job.session.to_ascii_lowercase()));
            bytes = combined;
            accepted
        })
        .count();
    &jobs[..count]
}

fn scan_batch(jobs: &[FileJob<'_>], running: &(impl Fn() -> bool + Sync)) -> Vec<Option<FileScan>> {
    // Spread round-robin across two workers. Results stay in plan order.
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            lower_thread_priority();
            jobs.iter()
                .step_by(2)
                .map(|job| scan_file(job, running))
                .collect::<Vec<_>>()
        });
        let odd = jobs
            .iter()
            .skip(1)
            .step_by(2)
            .map(|job| scan_file(job, running));
        let mut odd = odd.collect::<Vec<_>>().into_iter();
        let mut scanned = Vec::with_capacity(jobs.len());
        for even in worker.join().expect("request usage worker panicked") {
            scanned.push(even);
            scanned.extend(odd.next());
        }
        scanned
    })
}

fn progress_cutoff(
    oldest: Option<i64>,
    pending: Option<i64>,
) -> Option<chrono::DateTime<chrono::Utc>> {
    pending
        .or(oldest)
        .and_then(chrono::DateTime::from_timestamp_micros)
}

pub(in crate::session_logs) struct ScanLimits<'a> {
    pub writer: &'a Mutex<()>,
    pub idle: bool,
}

pub(in crate::session_logs) fn collect(
    s: &Store,
    instance: &str,
    home: &Path,
    source: &Path,
    limits: ScanLimits<'_>,
    running: impl Fn() -> bool + Sync,
    mut report: impl FnMut(&RequestUsageProgress),
) -> Result<usize> {
    let ScanLimits { writer, idle } = limits;
    let started = Instant::now();
    let mut progress = RequestUsageProgress {
        state: RequestUsageState::Complete,
        ..Default::default()
    };
    if !ROOTS.iter().any(|(root, _)| home.join(root).is_dir()) {
        report(&progress);
        return Ok(0);
    }
    let (sessions, mut cursors) = inventory(s, instance, source)?;
    let attribution_ms = started.elapsed().as_millis();
    progress.turns_exactly_priced = exact_count(s, instance)?;
    let (jobs, oldest, mut failed_at) =
        plan_files(home, instance, &sessions, &mut cursors, &mut progress);
    let planning_ms = started.elapsed().as_millis() - attribution_ms;
    let planned_bytes = progress.bytes_done;
    let bytes_to_scan = progress.bytes_total - planned_bytes;
    if !jobs.is_empty() {
        progress.state = RequestUsageState::Scanning;
    } else if failed_at.is_some() {
        progress.state = RequestUsageState::Retrying;
    }
    // The newest turn still awaiting a file bounds coverage even if the
    // filesystem modification order differs from the turn dates.
    let mut suffix = vec![None; jobs.len() + 1];
    for (i, job) in jobs.iter().enumerate().rev() {
        suffix[i] = suffix[i + 1].into_iter().chain([job.newest_turn]).max();
    }
    if progress.files_done > 0 {
        progress.oldest_covered_at = progress_cutoff(oldest, suffix[0].max(failed_at));
    }
    report(&progress);

    let scan_started = Instant::now();
    let (mut decode, mut write, mut writer_wait) = (Duration::ZERO, Duration::ZERO, Duration::ZERO);
    let (mut plain_read, mut zstd_read, mut json) =
        (Duration::ZERO, Duration::ZERO, Duration::ZERO);
    let mut parsed = 0;
    let mut position = 0;
    let max_bytes = if idle { 32 * 1024 * 1024 } else { BATCH_BYTES };
    'scan: while position < jobs.len() && running() {
        let batch = pending_batch(&jobs[position..], max_bytes);
        let phase = Instant::now();
        let scans = if idle {
            batch.iter().map(|job| scan_file(job, &running)).collect()
        } else {
            scan_batch(batch, &running)
        };
        decode += phase.elapsed();
        if !running() {
            break;
        }
        let phase = Instant::now();
        {
            let _permit = loop {
                match writer.try_lock() {
                    Ok(permit) => break permit,
                    Err(std::sync::TryLockError::Poisoned(error)) => break error.into_inner(),
                    Err(std::sync::TryLockError::WouldBlock) => {
                        if !running() {
                            break 'scan;
                        }
                        std::thread::sleep(Duration::from_millis(25));
                    }
                }
            };
            if !running() {
                break;
            }
            writer_wait += phase.elapsed();
            let phase = Instant::now();
            persist_batch(s, instance, batch, &scans)?;
            write += phase.elapsed();
        }
        progress.turns_exactly_priced = exact_count(s, instance)?;
        for (job, scan) in batch.iter().zip(scans) {
            if let Some(scan) = scan {
                if job.path.extension().is_some_and(|ext| ext == "zst") {
                    zstd_read += scan.read;
                } else {
                    plain_read += scan.read;
                }
                json += scan.json;
                progress.files_done += 1;
                progress.bytes_done += job.meta.len();
                parsed += scan.parsed;
            } else {
                progress.files_failed += 1;
                failed_at = failed_at.into_iter().chain([job.newest_turn]).max();
            }
        }
        position += batch.len();
        let pending = suffix[position].max(failed_at);
        if progress.files_done > 0 {
            progress.oldest_covered_at = progress_cutoff(oldest, pending);
        }
        let scanned = progress.bytes_done - planned_bytes;
        progress.eta_seconds = (position < jobs.len() && scanned > 0 && progress.files_failed == 0)
            .then(|| {
                (scan_started.elapsed().as_secs_f64() * (bytes_to_scan - scanned) as f64
                    / scanned as f64)
                    .ceil() as u64
            });
        if position == jobs.len() {
            progress.state = if progress.files_failed == 0 {
                RequestUsageState::Complete
            } else {
                RequestUsageState::Retrying
            };
        }
        report(&progress);
        // Yield to quota and collection once this round has committed a batch.
        // Even a large individual log can make progress on the next pass.
        if idle && scan_started.elapsed() >= Duration::from_secs(5) {
            break;
        }
    }
    if position < jobs.len() {
        progress.state = RequestUsageState::Paused;
        progress.eta_seconds = None;
        report(&progress);
    }
    if !jobs.is_empty() {
        tracing::debug!(
            operation = "request_usage",
            attribution_ms = attribution_ms as u64,
            planning_ms = planning_ms as u64,
            read_and_parse_ms = decode.as_millis() as u64,
            plain_read_worker_ms = plain_read.as_millis() as u64,
            zstd_read_worker_ms = zstd_read.as_millis() as u64,
            json_worker_ms = json.as_millis() as u64,
            writer_wait_ms = writer_wait.as_millis() as u64,
            write_ms = write.as_millis() as u64,
            files_done = progress.files_done,
            bytes_done = progress.bytes_done,
            parsed,
            "Request usage scan timings"
        );
    }
    Ok(parsed)
}

fn exact_count(s: &Store, instance: &str) -> Result<u64> {
    // The background writer uses the published analytics read model. The
    // offline command needn't build that model just to perform the scan.
    if !s.analytics_ready() {
        return Ok(0);
    }
    Ok(s.conn
        .prepare_cached(
            "SELECT count(*) FROM analytics_costs c JOIN analytics_records r USING(id,payload_hash)
         WHERE r.instance_id=? AND c.cost_status='priced' AND c.request_units IS NOT NULL",
        )?
        .query_row([instance], |row| row.get(0))?)
}

// A pending provider thread is only usable when the source still associates
// that very same provider thread with its native session ID.
fn session_aliases(source: &Path) -> HashMap<(String, String), String> {
    fn read(source: &Path) -> rusqlite::Result<HashMap<(String, String), String>> {
        let conn = rusqlite::Connection::open_with_flags(
            source,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let mut stmt = conn.prepare(
            "SELECT thread_id,provider_thread_id,
            json_extract(payload_json,'$.nativeThreadRef.nativeId')
            FROM orchestration_v2_projection_provider_threads
            WHERE json_extract(payload_json,'$.nativeThreadRef.strength')='strong'",
        )?;
        let mut aliases = HashMap::new();
        for row in stmt.query_map([], |r| Ok(((r.get(0)?, r.get(1)?), r.get::<_, String>(2)?)))? {
            let (key, session) = row?;
            if native_id(&session) {
                aliases.insert(key, session);
            }
        }
        Ok(aliases)
    }
    read(source).unwrap_or_default()
}

pub(in crate::session_logs) fn lower_thread_priority() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
    #[cfg(target_os = "linux")]
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, libc::gettid() as u32, 5);
    }
    #[cfg(target_os = "macos")]
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
    }
}

#[cfg(test)]
pub(super) fn scan_test_file(s: &Store, path: PathBuf, turn: Turn, session: &str) -> Result<usize> {
    let turns = [turn];
    let meta = path.metadata()?;
    let provider = Provider::Codex;
    let (cursor, reset, _) = plan_cursor(Cursor::default(), &meta, false, provider, &turns);
    let job = FileJob {
        path,
        provider,
        session: session.into(),
        turns: &turns,
        key: "test-file".into(),
        meta,
        cursor,
        reset,
        newest_turn: turns[0].end,
    };
    let scan = scan_file(&job, &|| true);
    let parsed = scan.as_ref().map_or(0, |scan| scan.parsed);
    persist_batch(s, "test", &[job], &[scan])?;
    Ok(parsed)
}
