//! Capture billing evidence only for visible local provider turns.
use crate::{cost, privacy, storage::Store};
use anyhow::Result;
use duckdb::params;
use memchr::memmem;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{BufRead, BufReader, Seek, SeekFrom},
    path::Path,
};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Provider {
    Codex,
    Claude,
    Muse,
}

fn native_id(id: &str) -> bool {
    uuid::Uuid::parse_str(id).is_ok()
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Cursor {
    parser_version: u32,
    offset: u64,
    observed_len: u64,
    price_version: String,
    horizon: i64,
    windows: String,
    model: String,
    active_task: Option<String>,
    last_total: Option<[i64; 5]>,
    created: Option<std::time::SystemTime>,
    modified: Option<std::time::SystemTime>,
}

#[derive(Deserialize)]
struct Entry {
    #[serde(rename = "type")]
    kind: String,
    timestamp: Option<String>,
    #[serde(default)]
    payload: Payload,
    #[serde(rename = "sessionId")]
    session: Option<String>,
    #[serde(rename = "isSidechain", default)]
    sidechain: bool,
    #[serde(rename = "requestId")]
    request_id: Option<String>,
    message: Option<Message>,
}

#[derive(Default, Deserialize)]
struct Payload {
    #[serde(rename = "type")]
    kind: Option<String>,
    model: Option<String>,
    info: Option<Value>,
    usage: Option<Value>,
    root_turn_id: Option<String>,
    turn_id: Option<String>,
    response_id: Option<String>,
}

#[derive(Deserialize)]
struct Message {
    id: Option<String>,
    model: Option<String>,
    usage: Option<Value>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Request {
    id: String,
    at: String,
    model: String,
    // Gross input (including cache reads and writes), cache reads, cache writes,
    // gross output (including reasoning), and reasoning.
    tokens: [i64; 5],
    cache_write_1h: Option<i64>,
    #[serde(default)]
    native_match: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    direct_match: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    task_match: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    window_match: bool,
}

fn time(at: &str) -> Option<i64> {
    Some(
        chrono::DateTime::parse_from_rfc3339(at)
            .ok()?
            .timestamp_micros(),
    )
}

fn codex_tokens(value: &Value) -> Option<[i64; 5]> {
    Some([
        value["input_tokens"].as_i64()?,
        value["cached_input_tokens"].as_i64()?,
        value["cache_write_input_tokens"].as_i64().unwrap_or(0),
        value["output_tokens"].as_i64()?,
        value["reasoning_output_tokens"].as_i64().unwrap_or(0),
    ])
}

fn read_codex(entry: Entry, cursor: &mut Cursor) -> Option<Request> {
    if entry.kind == "turn_context" {
        cursor.model = entry.payload.model.unwrap_or_default();
        return None;
    }
    if entry.kind != "event_msg" {
        return None;
    }
    match entry.payload.kind.as_deref() {
        Some("task_started") => {
            cursor.active_task = entry.payload.turn_id;
            return None;
        }
        Some("task_complete") => {
            if cursor.active_task == entry.payload.turn_id {
                cursor.active_task = None;
            }
            return None;
        }
        Some("token_count") => {}
        _ => return None,
    }
    let info = entry.payload.info?;
    let total = codex_tokens(&info["total_token_usage"])?;
    if cursor.last_total.replace(total) == Some(total) {
        return None;
    }
    let at = entry.timestamp?;
    Some(Request {
        id: format!("{}:{}", at, cursor.offset),
        at,
        model: cursor.model.clone(),
        tokens: codex_tokens(&info["last_token_usage"])?,
        cache_write_1h: None,
        native_match: false,
        direct_match: false,
        task_match: false,
        window_match: false,
    })
}

fn read_claude(entry: Entry, session: &str) -> Option<Request> {
    if entry.kind != "assistant" || entry.sidechain || entry.session.as_deref() != Some(session) {
        return None;
    }
    let msg = entry.message?;
    let usage = msg.usage?;
    let reads = usage["cache_read_input_tokens"].as_i64().unwrap_or(0);
    let writes = usage["cache_creation_input_tokens"].as_i64().unwrap_or(0);
    let creation = &usage["cache_creation"];
    let minutes = creation["ephemeral_5m_input_tokens"].as_i64();
    let hour = creation["ephemeral_1h_input_tokens"].as_i64();
    let split = match (minutes, hour) {
        (Some(m), Some(h)) if m >= 0 && h >= 0 && m.checked_add(h) == Some(writes) => Some(h),
        (None, Some(h)) if h == writes => Some(h),
        (Some(m), None) if m == writes => Some(0),
        _ => None,
    };
    let mut id = msg.id?;
    if let Some(request) = entry.request_id {
        id.push(':');
        id.push_str(&request);
    }
    let reasoning = &usage["output_tokens_details"];
    Some(Request {
        id,
        at: entry.timestamp?,
        model: msg.model?,
        tokens: [
            usage["input_tokens"]
                .as_i64()?
                .checked_add(reads)?
                .checked_add(writes)?,
            reads,
            writes,
            usage["output_tokens"].as_i64()?,
            reasoning["thinking_tokens"]
                .as_i64()
                .or_else(|| reasoning["reasoning_tokens"].as_i64())
                .unwrap_or(0),
        ],
        cache_write_1h: split,
        native_match: false,
        direct_match: false,
        task_match: false,
        window_match: true,
    })
}

struct Turn {
    id: String,
    revision: String,
    start: i64,
    end: i64,
    model: String,
    tokens: [i64; 5],
    native_turn: Option<String>,
}

#[derive(Deserialize)]
struct MuseRecord {
    payload_type: String,
    recorded_at: i64,
    payload: MuseRun,
}

#[derive(Deserialize)]
struct MuseRun {
    kind: String,
    run_id: String,
    source_run_record_id: Option<String>,
    event: MuseEvent,
}

#[derive(Deserialize)]
struct MuseEvent {
    kind: String,
    model: Option<String>,
    usage: Option<Value>,
}

#[derive(Default)]
struct TurnUpdates {
    requests: Vec<Request>,
    terminal: bool,
}

fn read_muse(
    line: &[u8],
    index: &HashMap<&str, usize>,
    updates: &mut HashMap<usize, TurnUpdates>,
) -> Option<()> {
    let record: MuseRecord = serde_json::from_slice(line).ok()?;
    let run = record.payload;
    if record.payload_type != "runtime.session" || run.kind != "run" {
        return None;
    }
    let position = *index.get(run.run_id.as_str())?;
    let event = run.event;
    if event.kind == "terminal" {
        updates.entry(position).or_default().terminal = true;
        return None;
    }
    if event.kind != "model_completed" {
        return None;
    }
    let at = chrono::DateTime::from_timestamp_micros(record.recorded_at)?.to_rfc3339();
    let usage = event.usage?;
    let req = Request {
        at,
        id: run.source_run_record_id?,
        model: event.model?,
        tokens: [
            usage["input_tokens"].as_i64()?,
            usage["cache_read_tokens"].as_i64()?,
            usage["cache_write_tokens"].as_i64()?,
            usage["output_tokens"].as_i64()?,
            usage["reasoning_tokens"].as_i64()?,
        ],
        cache_write_1h: None,
        native_match: true,
        direct_match: true,
        task_match: false,
        window_match: false,
    };
    updates.entry(position).or_default().requests.push(req);
    Some(())
}

fn read_codex_native(
    entry: Entry,
    model: &str,
    index: &HashMap<&str, usize>,
) -> Option<(usize, Request)> {
    let payload = entry.payload;
    let direct = payload.turn_id.as_deref().and_then(|id| index.get(id));
    let root = payload.root_turn_id.as_deref().and_then(|id| index.get(id));
    let position = *direct.or(root)?;
    Some((
        position,
        Request {
            id: payload.response_id?,
            at: entry.timestamp?,
            model: payload.model.unwrap_or_else(|| model.to_owned()),
            tokens: codex_tokens(&payload.usage?)?,
            cache_write_1h: None,
            native_match: true,
            direct_match: direct.is_some() || payload.turn_id == payload.root_turn_id,
            task_match: false,
            window_match: false,
        },
    ))
}

fn valid([input, reads, writes, output, thinking]: [i64; 5]) -> bool {
    [input, reads, writes, output, thinking]
        .into_iter()
        .all(|n| n >= 0)
        && reads
            .checked_add(writes)
            .is_some_and(|cached| cached <= input)
        && thinking <= output
}

/// Zero-token tolerance in every category. Rounding only occurs after summing
/// the integer billing units, never at the request or rate-component level.
fn reconciles(turn: &Turn, requests: &[Request]) -> bool {
    let mut tokens = [0i64; 5];
    for req in requests {
        if !valid(req.tokens) {
            return false;
        }
        for (sum, count) in tokens.iter_mut().zip(req.tokens) {
            let Some(total) = sum.checked_add(count) else {
                return false;
            };
            *sum = total;
        }
    }
    !requests.is_empty() && tokens == turn.tokens
}

fn price_requests(turn: &Turn, requests: &[Request]) -> Option<(&'static str, [i64; 5], i64)> {
    let mut units = [0i64; 5];
    let mut ttl_delta = 0i64;
    let mut tiers = HashSet::new();
    for req in requests {
        let model = if req.model.is_empty() {
            &turn.model
        } else {
            &req.model
        };
        let (tier, cost) =
            cost::request_price(model, &req.at, req.tokens, req.cache_write_1h.unwrap_or(0))?;
        if req.tokens[2] > 0
            && req.cache_write_1h.is_none()
            && let Some((_, hour)) = cost::request_price(model, &req.at, req.tokens, req.tokens[2])
        {
            ttl_delta = ttl_delta.checked_add(hour[2].checked_sub(cost[2])?)?;
        }
        for (total, component) in units.iter_mut().zip(cost) {
            *total = total.checked_add(component)?;
        }
        tiers.insert(tier);
    }
    match (tiers.contains("standard"), tiers.contains("long")) {
        (true, true) => Some(("mixed", units, ttl_delta)),
        (true, false) => Some(("standard", units, ttl_delta)),
        (false, true) => Some(("long", units, ttl_delta)),
        _ => None,
    }
}

/// Session files can grow after the T3 turn has completed. The cursor only
/// advances through the latest closed window and the rows and cursor commit
/// together. A changed window behind the cursor forces a replay of that file.
fn fingerprint(turns: &[Turn], horizon: i64) -> String {
    let mut keys: Vec<_> = turns
        .iter()
        .filter(|t| t.start <= horizon)
        .map(|t| (&t.id, &t.revision, t.start, t.end))
        .collect();
    keys.sort_unstable();
    privacy::hash(&serde_json::to_string(&keys).expect("serializable turn windows"))
}

fn scan(
    s: &Store,
    instance: &str,
    provider: Provider,
    path: &Path,
    session: &str,
    turns: &[Turn],
    seen: &mut HashSet<String>,
) -> Result<usize> {
    let Ok(file) = File::open(path) else {
        return Ok(0);
    };
    let Ok(meta) = file.metadata() else {
        return Ok(0);
    };
    let file_key = privacy::hash(&format!("{instance}\0{}", path.to_string_lossy()));
    if !seen.insert(file_key.clone()) {
        return Ok(0);
    }
    let stored: Option<String> = s.conn.query_row(
        "SELECT (SELECT cursor_json FROM request_cost_cursors WHERE instance_id=? AND file_key=?)",
        params![instance, file_key],
        |r| r.get(0),
    )?;
    let mut cursor: Cursor = stored
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default();
    let created = meta.created().ok();
    let modified = meta.modified().ok();
    let compressed = path.extension().is_some_and(|x| x == "zst");
    let muse = provider == Provider::Muse;
    // A Muse journal has a native run ID and a terminal marker. Match by ID
    // because journal writes can finish after the projected turn window.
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
    if reset {
        cursor = Cursor {
            parser_version: PARSER_VERSION,
            created,
            price_version: cost::version().into(),
            ..Default::default()
        };
    }
    if !reset && cursor.observed_len == meta.len() && cursor.horizon == horizon {
        return Ok(0);
    }
    let mut reader: Box<dyn BufRead> = if compressed {
        let Ok(decoder) = zstd::stream::read::Decoder::new(file) else {
            return Ok(0);
        };
        Box::new(BufReader::new(decoder))
    } else {
        let mut reader = BufReader::new(file);
        if reader.seek(SeekFrom::Start(cursor.offset)).is_err() {
            return Ok(0);
        }
        Box::new(reader)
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
    loop {
        line.clear();
        let Ok(n) = reader.read_until(b'\n', &mut line) else {
            return Ok(0);
        };
        if n == 0 || line.last() != Some(&b'\n') {
            break;
        }
        if !markers.iter().any(|marker| marker.find(&line).is_some()) {
            cursor.offset += n as u64;
            continue;
        }
        if muse {
            if read_muse(&line, &native_turns, &mut updates).is_some() {
                parsed += 1;
            }
            cursor.offset += n as u64;
            continue;
        }
        if let Ok(entry) = serde_json::from_slice::<Entry>(&line) {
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
                Provider::Claude => read_claude(entry, session),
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
    cursor.horizon = horizon;
    cursor.observed_len = meta.len();
    cursor.modified = modified;
    cursor.windows = fingerprint(turns, horizon);
    let tx = s.conn.unchecked_transaction()?;
    let mut changed_turns = Vec::new();
    if s.analytics_ready() && reset {
        changed_turns = tx
            .prepare("SELECT turn_id FROM request_cost_evidence WHERE file_key=?")?
            .query_map([&file_key], |row| row.get(0))?
            .collect::<duckdb::Result<_>>()?;
    }
    if reset {
        tx.execute(
            "DELETE FROM request_cost_evidence WHERE file_key=?",
            [&file_key],
        )?;
    }
    for (index, added) in updates {
        if added.requests.is_empty() || (muse && !added.terminal) {
            continue;
        }
        let turn = &turns[index];
        changed_turns.push(turn.id.clone());
        let existing: Option<String> = if reset {
            None
        } else {
            tx.prepare_cached(
                "SELECT (SELECT coalesce(alternative_requests_json,requests_json)
                  FROM request_cost_evidence WHERE turn_id=? AND file_key=? AND payload_hash=?)",
            )?
            .query_row(params![turn.id, file_key, turn.revision], |r| r.get(0))?
        };
        let old: Vec<Request> = existing
            .map(|v| serde_json::from_str(&v))
            .transpose()?
            .unwrap_or_default();
        let mut by_id = HashMap::<String, Request>::new();
        for mut req in old.into_iter().chain(added.requests) {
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
        let mut alternatives = None;
        if provider == Provider::Codex {
            // A root ID can also label child responses. Try the direct rows
            // first, then the full native group. The two sources overlap:
            // consider rollout tasks and the window independently.
            let groups: [fn(&Request) -> bool; 4] = [
                |req: &Request| req.direct_match,
                |req: &Request| req.native_match,
                |req: &Request| req.task_match,
                |req: &Request| req.window_match,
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
            if requests.len() != selected.len() {
                alternatives = Some(serde_json::to_string(&requests)?);
            }
            requests = selected;
        }
        let reconciled = reconciles(turn, &requests);
        let result = reconciled
            .then(|| price_requests(turn, &requests))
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
        tx.prepare_cached("INSERT INTO request_cost_evidence
            (turn_id,payload_hash,price_version,file_key,requests_json,tier,units,reconciled,
             write_5m,write_1h,unknown_ttl_units,alternative_requests_json)
            SELECT ?,?,?,?,?,?,?::BIGINT[],?,?,?,?,?
            WHERE NOT EXISTS (SELECT 1 FROM tombstones WHERE scope='record' AND source_id=?)
            ON CONFLICT(turn_id) DO UPDATE SET payload_hash=excluded.payload_hash,price_version=excluded.price_version,
              file_key=excluded.file_key,requests_json=excluded.requests_json,tier=excluded.tier,units=excluded.units,
              reconciled=excluded.reconciled,write_5m=excluded.write_5m,write_1h=excluded.write_1h,
              unknown_ttl_units=excluded.unknown_ttl_units,alternative_requests_json=excluded.alternative_requests_json
            WHERE request_cost_evidence.file_key=excluded.file_key OR request_cost_evidence.units IS NULL
              OR request_cost_evidence.payload_hash<>excluded.payload_hash
              OR request_cost_evidence.price_version<>excluded.price_version")?.execute(
            params![turn.id, turn.revision, cost::version(), file_key, serde_json::to_string(&requests)?,
                result.map(|(tier,_,_)| tier), units, reconciled, write_5m, write_1h,
                result.map_or(0, |(_,_,delta)| delta), alternatives, turn.id])?;
    }
    tx.execute("INSERT INTO request_cost_cursors VALUES (?,?,?) ON CONFLICT(instance_id,file_key) DO UPDATE SET cursor_json=excluded.cursor_json",
        params![instance, file_key, serde_json::to_string(&cursor)?])?;
    if s.analytics_ready() && !changed_turns.is_empty() {
        crate::read_model::stage(&tx, &changed_turns)?;
        crate::rollups::start_refresh(&tx)?;
        crate::read_model::refresh_prices(&tx, true)?;
    }
    if changed_turns.is_empty() {
        tx.commit()?;
    } else {
        s.commit_read_model(tx)?;
    }
    Ok(parsed)
}

fn provider(id: &str) -> Option<(Provider, &str)> {
    let (driver, session) = id
        .strip_prefix("provider-thread:provider:")?
        .split_once(":native-thread:")?;
    let driver = match driver {
        "codex" | "codex-meta" | "codex-ollama" => Provider::Codex,
        "claudeAgent" => Provider::Claude,
        "muse" => Provider::Muse,
        _ => return None,
    };
    Some((driver, session))
}

pub(super) fn collect(s: &Store, instance: &str, home: &Path, source: &Path) -> Result<usize> {
    let roots = [
        (".codex/sessions", Provider::Codex),
        (".codex/archived_sessions", Provider::Codex),
        (".codex-meta/sessions", Provider::Codex),
        (".codex-meta/archived_sessions", Provider::Codex),
        (".codex-ollama/sessions", Provider::Codex),
        (".codex-ollama/archived_sessions", Provider::Codex),
        (".claude/projects", Provider::Claude),
        (".local/share/muse/sessions", Provider::Muse),
    ];
    if !roots.iter().any(|(root, _)| home.join(root).is_dir()) {
        return Ok(0);
    }
    let aliases = session_aliases(source);
    let mut by_session: HashMap<(Provider, String), Vec<Turn>> = HashMap::new();
    let snapshot = crate::cold::read_selected(
        s,
        &["records"],
        &crate::cold::RecordScope {
            kinds: &["model_turn"],
            materialized: s.analytics_ready(),
            ..Default::default()
        },
    )?;
    let mut stmt = s.conn.prepare("SELECT id,payload_hash,thread_id,project_id,
        json_extract_string(preview_doc,'$.provider_thread_id'),
        json_extract_string(preview_doc,'$.started_at'),json_extract_string(preview_doc,'$.completed_at'),
        coalesce(resolved_model,model,''),input_tokens,coalesce(cached_input_tokens,0),coalesce(cache_write_tokens,0),
        output_tokens,coalesce(reasoning_tokens,0),json_extract_string(preview_doc,'$.native_turn_id')
      FROM records WHERE instance_id=? AND kind='model_turn' AND capture_source IS DISTINCT FROM 'session_logs'
        AND (usage_status='complete' OR (usage_status='partial' AND agent_provider='muse'))
        AND input_tokens IS NOT NULL AND output_tokens IS NOT NULL
        AND project_id NOT IN (SELECT substr(key,9) FROM settings WHERE starts_with(key,'privacy:') AND value='disabled')")?;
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
        } else if let Some(alias) = aliases.get(&(thread, id.clone())) {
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
    if by_session.is_empty() {
        return Ok(0);
    }
    let mut parsed = 0;
    let mut seen = HashSet::new();
    for (root, driver) in roots {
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
            if let Some(session) = session.filter(|s| native_id(s))
                && let Some(turns) = by_session.get(&(driver, session.to_ascii_lowercase()))
            {
                parsed += scan(s, instance, driver, &path, session, turns, &mut seen)?;
            }
        }
    }
    Ok(parsed)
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

pub(crate) fn audit(s: &Store, turn_id: &str) -> Result<Value> {
    let sql = format!(
        "WITH cost_input AS (SELECT * FROM records WHERE id=?), {}
         SELECT requests_json,coalesce(resolved_model,model,''),assume_1h
         FROM costed JOIN request_cost_evidence e ON id=e.turn_id AND costed.payload_hash=e.payload_hash
         WHERE e.price_version=? AND request_units IS NOT NULL",
        cost::ctes()
    );
    let mut stmt = s.conn.prepare(&sql)?;
    let mut rows = stmt.query(params![turn_id, cost::version()])?;
    let Some(row) = rows.next()? else {
        return Ok(json!({"data":[]}));
    };
    let (raw, model, assume_1h): (String, String, bool) = (row.get(0)?, row.get(1)?, row.get(2)?);
    let requests: Vec<Request> = serde_json::from_str(&raw)?;
    let data: Vec<_> = requests.into_iter().filter_map(|req| {
        let model = if req.model.is_empty() { &model } else { &req.model };
        let [input, reads, writes, output, reasoning] = req.tokens;
        let mut hour = req.cache_write_1h.unwrap_or(0);
        let mut priced = cost::request_price(model, &req.at, req.tokens, hour)?;
        if writes > 0 && assume_1h && req.cache_write_1h.is_none()
            && let Some(result) = cost::request_price(model, &req.at, req.tokens, writes)
        {
            (hour, priced) = (writes, result);
        }
        let (tier, units) = priced;
        Some(json!({"at":req.at,"model":model,"input_tokens":input,"cached_input_tokens":reads,
            "cache_write_tokens":writes,"output_tokens":output,"reasoning_tokens":reasoning,
            "cache_write_1h_tokens":req.cache_write_1h,"priced_cache_write_1h_tokens":hour,"price_tier":tier,
            "cost_units":units,"cost_usd":units.into_iter().map(i128::from).sum::<i128>() as f64/1e10}))
    }).collect();
    Ok(json!({"data":data}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{analytics, config};

    const AT: &str = "2026-11-29T12:01:00Z";
    const SESSION: &str = "01840000-0000-7000-8000-000000000001";

    #[test]
    fn exact_reconciliation_prices_each_request_at_its_own_boundary() {
        let mut turn = Turn {
            id: "test".into(),
            revision: "rev".into(),
            start: 0,
            end: 0,
            model: "gpt-6.2-sol".into(),
            tokens: [544001, 0, 0, 2000, 0],
            native_turn: None,
        };
        let requests = [272000, 272001].map(|input| Request {
            id: input.to_string(),
            at: AT.into(),
            model: turn.model.clone(),
            tokens: [input, 0, 0, 1000, 0],
            cache_write_1h: None,
            native_match: false,
            direct_match: false,
            task_match: false,
            window_match: true,
        });
        assert!(reconciles(&turn, &requests));
        assert_eq!(
            price_requests(&turn, &requests),
            Some(("mixed", [16_320_040_000, 0, 0, 250_000_000, 0], 0))
        );
        turn.tokens[1] += 1;
        assert!(!reconciles(&turn, &requests));
    }

    #[test]
    fn claude_prices_both_cache_write_durations() {
        let entry = serde_json::from_value(json!({
            "type":"assistant", "timestamp":AT, "sessionId":SESSION,
            "message":{"id":"msg_1","model":"claude-opus-5-5","usage":{
                "input_tokens":25,"cache_read_input_tokens":100,
                "cache_creation_input_tokens":300,"output_tokens":10,
                "output_tokens_details":{"thinking_tokens":7},
                "cache_creation":{"ephemeral_5m_input_tokens":200,"ephemeral_1h_input_tokens":100}
            }}
        }))
        .unwrap();
        let req = read_claude(entry, SESSION).unwrap();
        assert_eq!(req.tokens, [425, 100, 300, 10, 7]);
        assert_eq!(req.cache_write_1h, Some(100));
        assert_eq!(
            cost::request_price(&req.model, &req.at, req.tokens, 100)
                .unwrap()
                .1[2],
            18_000_000
        );
    }

    #[test]
    fn muse_journal_requires_matching_native_run_and_terminal_record() {
        let mut updates = HashMap::new();
        let index = HashMap::from([("run-a", 0)]);
        let at = time(AT).unwrap();
        let mut event = json!({"payload_type":"runtime.session","recorded_at":at,
        "payload":{"kind":"run","run_id":"run-b","source_run_record_id":"req",
            "event":{"kind":"model_completed","model":"muse-spark-1.3","usage":{
                "input_tokens":100,"cache_read_tokens":50,"cache_write_tokens":0,
                "output_tokens":25,"reasoning_tokens":5
            }}
        }});
        let read = |event: &Value, updates: &mut HashMap<usize, TurnUpdates>| {
            read_muse(&serde_json::to_vec(event).unwrap(), &index, updates)
        };
        assert!(read(&event, &mut updates).is_none());
        assert!(updates.is_empty());
        event["payload"]["run_id"] = json!("run-a");
        assert!(read(&event, &mut updates).is_some());
        assert!(!updates[&0].terminal);
        assert_eq!(time(&updates[&0].requests[0].at), Some(at));
        assert_eq!(updates[&0].requests[0].tokens, [100, 50, 0, 25, 5]);
        event["payload"]["event"] = json!({"kind":"terminal"});
        assert!(read(&event, &mut updates).is_none());
        assert!(updates[&0].terminal);
    }

    #[test]
    fn collector_retries_partial_line_and_ignores_duplicate_totals() {
        use std::io::Write;
        let tmp = tempfile::tempdir().unwrap();
        let mut c: config::Config = toml::from_str(&config::default_config(tmp.path())).unwrap();
        c.storage.hot_retention_days = 0;
        let s = Store::open(&c).unwrap();
        let model = "gpt-6.2-sol";
        let start = "2026-11-29T12:00:00Z";
        let end = "2026-11-29T12:02:00Z";
        s.put("test","model_turn","turn","p","t","r",start,end,"partial","fixture",json!({
            "provider_thread_id":format!("provider-thread:provider:codex:native-thread:{SESSION}"),
            "started_at":start,"completed_at":end,"model":model,"usage_status":"complete",
            "input_tokens":400000,"output_tokens":20
        })).unwrap();
        let raw = s.try_clone().unwrap();
        s.enable_analytics().unwrap();
        let dir = tmp.path().join(".codex/sessions");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("rollout-demo-{SESSION}.jsonl"));
        let mut file = File::create(path).unwrap();
        writeln!(
            file,
            "{}",
            json!({"type":"turn_context","timestamp":start,"payload":{"model":model}})
        )
        .unwrap();
        let usage = |total: i64| {
            json!({"type":"event_msg","timestamp":AT,"payload":{"type":"token_count","info":{
                "last_token_usage":{"input_tokens":200000,"cached_input_tokens":0,"output_tokens":10},
                "total_token_usage":{"input_tokens":total,"cached_input_tokens":0,"output_tokens":total / 20000}
            }}})
        };
        writeln!(file, "{}", usage(200000)).unwrap();
        writeln!(file, "{}", usage(200000)).unwrap();
        write!(file, "{}", usage(400000)).unwrap();
        let refresh =
            || collect(&s, "test", tmp.path(), &tmp.path().join("missing.sqlite")).unwrap();
        assert_eq!(refresh(), 1);
        let query = || analytics::query(&s, "model-turns", &Default::default()).unwrap();
        assert_eq!(query()["data"][0]["data"]["cost_status"], "estimated_tier");
        writeln!(file).unwrap();
        assert_eq!(refresh(), 1);
        assert_eq!(refresh(), 0);
        let result = query();
        assert_eq!(
            result,
            analytics::query(&raw, "model-turns", &Default::default()).unwrap()
        );
        let row = &result["data"][0];
        assert_eq!(row["data"]["price_tier"], "standard");
        assert_eq!(row["data"]["cost_status"], "priced");
        assert_eq!(row["data"]["cost_usd"], 0.8002);
        let id = row["id"].as_str().unwrap();
        assert_eq!(audit(&s, id).unwrap()["data"].as_array().unwrap().len(), 2);
        s.purge("thread", "t").unwrap();
        assert_eq!(audit(&s, id).unwrap()["data"], json!([]));
    }

    #[test]
    fn codex_task_ids_reconcile_outside_projected_window() {
        use std::io::Write;
        let tmp = tempfile::tempdir().unwrap();
        let c: config::Config = toml::from_str(&config::default_config(tmp.path())).unwrap();
        let s = Store::open(&c).unwrap();
        let file = tmp.path().join("rollout.jsonl");
        let mut writer = File::create(&file).unwrap();
        let total = |count| json!({"input_tokens":count,"cached_input_tokens":0,"output_tokens":2});
        for row in [
            json!({"type":"event_msg","timestamp":AT,
                "payload":{"type":"task_started","turn_id":"task"}}),
            json!({"type":"event_msg","timestamp":AT,
                "payload":{"type":"token_count","info":{"total_token_usage":total(10),
                    "last_token_usage":total(10)}}}),
            json!({"type":"token_usage_record","timestamp":AT,
                "payload":{"turn_id":"task","response_id":"extra","usage":total(20)}}),
        ] {
            writeln!(writer, "{row}").unwrap();
        }
        let turn = Turn {
            id: "test".into(),
            revision: "rev".into(),
            start: time(AT).unwrap() - 2,
            end: time(AT).unwrap() - 1,
            model: "gpt-6.2-sol".into(),
            tokens: [10, 0, 0, 2, 0],
            native_turn: Some("task".into()),
        };
        assert_eq!(
            scan(
                &s,
                "test",
                Provider::Codex,
                &file,
                SESSION,
                &[turn],
                &mut HashSet::new()
            )
            .unwrap(),
            2
        );
        let (reconciled, requests): (bool, String) = s
            .conn
            .query_row(
                "SELECT reconciled,requests_json FROM request_cost_evidence",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(reconciled);
        let requests: Vec<Request> = serde_json::from_str(&requests).unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].task_match);
        assert!(!requests[0].window_match);
    }

    #[test]
    fn native_codex_request_after_t3_completion_replaces_timestamp_evidence() {
        use std::io::Write;
        let tmp = tempfile::tempdir().unwrap();
        let c: config::Config = toml::from_str(&config::default_config(tmp.path())).unwrap();
        let s = Store::open(&c).unwrap();
        let model = "gpt-6.2-sol";
        let start = "2026-11-29T12:00:00Z";
        let end = "2026-11-29T12:02:00Z";
        let native = "01840000-0000-7000-8000-000000000002";
        s.put("test","model_turn","turn","p","t","r",start,end,"partial","fixture",json!({
            "provider_thread_id":format!("provider-thread:provider:codex:native-thread:{SESSION}"),
            "native_turn_id":native,"started_at":start,"completed_at":end,
            "model":model,"usage_status":"complete","input_tokens":400000,"output_tokens":20
        })).unwrap();
        let dir = tmp.path().join(".codex/sessions");
        std::fs::create_dir_all(&dir).unwrap();
        let mut file = File::create(dir.join(format!("rollout-demo-{SESSION}.jsonl"))).unwrap();
        let usage = json!({"input_tokens":400000,"cached_input_tokens":0,"output_tokens":20});
        writeln!(
            file,
            "{}",
            json!({"type":"event_msg","timestamp":AT,"payload":{
                "type":"token_count","info":{"last_token_usage":usage,"total_token_usage":usage}
            }})
        )
        .unwrap();
        writeln!(
            file,
            "{}",
            json!({"type":"token_usage_record","timestamp":"2026-11-29T12:02:01Z",
                "payload":{"root_turn_id":native,"response_id":"response-one","usage":usage}
            })
        )
        .unwrap();
        let refresh =
            || collect(&s, "test", tmp.path(), &tmp.path().join("missing.sqlite")).unwrap();
        assert_eq!(refresh(), 2);
        assert_eq!(refresh(), 0);
        let result = analytics::query(&s, "model-turns", &Default::default()).unwrap();
        let row = &result["data"][0];
        assert_eq!(row["data"]["cost_status"], "priced");
        assert_eq!(row["data"]["price_tier"], "long");
        let audit = audit(&s, row["id"].as_str().unwrap()).unwrap();
        let requests = audit["data"].as_array().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["at"], "2026-11-29T12:02:01Z");
    }
}
