//! Capture billing evidence only for visible local provider turns.
use crate::{cost, privacy, storage::Store};
use anyhow::Result;
use duckdb::params;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

mod backfill;
pub use backfill::{RequestUsageProgress, RequestUsageState};
pub(super) use backfill::{ScanLimits, collect, lower_thread_priority};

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

fn price_requests(turn_model: &str, requests: &[Request]) -> Option<(&'static str, [i64; 5], i64)> {
    let mut units = [0i64; 5];
    let mut ttl_delta = 0i64;
    let mut tiers = HashSet::new();
    for req in requests {
        let model = if req.model.is_empty() {
            turn_model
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

/// Prices stored requests with the current list. Their session log may be gone or on another computer, so waiting for a
/// new scan would lose what is known about each request and leave only an estimate. Returns how many turns were behind.
pub(crate) fn reprice(conn: &duckdb::Connection) -> Result<usize> {
    let ids = conn
        .prepare(
            "SELECT turn_id FROM request_cost_evidence WHERE price_version<>? ORDER BY turn_id",
        )?
        .query_map([cost::version()], |r| r.get::<_, String>(0))?
        .collect::<duckdb::Result<Vec<_>>>()?;
    if ids.is_empty() {
        return Ok(0);
    }
    conn.execute_batch(
        "CREATE OR REPLACE TEMP TABLE repriced_requests(turn_id VARCHAR,tier VARCHAR,units VARCHAR,delta BIGINT)",
    )?;
    let mut rows = conn.appender("repriced_requests")?;
    // The requests of all turns together can be large, so only a page of them is in memory at a time.
    for page in ids.chunks(4_000) {
        let mut stored = conn.prepare_cached(
            "SELECT e.turn_id,e.requests_json,e.reconciled,coalesce(r.resolved_model,r.model,'')
             FROM request_cost_evidence e LEFT JOIN analytics_records r ON r.id=e.turn_id
             WHERE e.price_version<>? AND e.turn_id BETWEEN ? AND ?",
        )?;
        let mut stored = stored.query(params![cost::version(), page[0], page[page.len() - 1]])?;
        while let Some(row) = stored.next()? {
            let requests: Vec<Request> = serde_json::from_str(&row.get::<_, String>(1)?)?;
            let model: String = row.get(3)?;
            let result = row
                .get::<_, bool>(2)?
                .then(|| price_requests(&model, &requests))
                .flatten();
            let units = result
                .map(|(_, units, _)| serde_json::to_string(&units))
                .transpose()?;
            rows.append_row(params![
                row.get::<_, String>(0)?,
                result.map(|(tier, _, _)| tier),
                units,
                result.map_or(0, |(_, _, delta)| delta)
            ])?;
        }
    }
    rows.flush()?;
    drop(rows);
    // DuckDB updates a list column one row at a time, which took over 30 seconds here; replacing the rows takes one.
    conn.execute_batch(&format!(
        "CREATE OR REPLACE TEMP TABLE repriced_evidence AS
           SELECT e.* REPLACE('{}' AS price_version,p.tier AS tier,p.units::BIGINT[] AS units,p.delta AS unknown_ttl_units)
           FROM request_cost_evidence e JOIN repriced_requests p USING(turn_id);
         DELETE FROM request_cost_evidence WHERE turn_id IN (SELECT turn_id FROM repriced_requests);
         INSERT INTO request_cost_evidence BY NAME SELECT * FROM repriced_evidence;
         DROP TABLE repriced_evidence;
         DROP TABLE repriced_requests",
        cost::version()
    ))?;
    Ok(ids.len())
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
    use std::fs::File;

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
            price_requests(&turn.model, &requests),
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
        let refresh = || {
            collect(
                &s,
                "test",
                tmp.path(),
                &tmp.path().join("missing.sqlite"),
                ScanLimits {
                    writer: &Default::default(),
                    idle: false,
                },
                || true,
                |_| {},
            )
            .unwrap()
        };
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
        for route in ["cost/coverage", "activity/hourly"] {
            assert_eq!(
                analytics::query(&s, route, &Default::default()).unwrap(),
                analytics::query(&raw, route, &Default::default()).unwrap(),
                "{route}"
            );
        }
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
            backfill::scan_test_file(&s, file, turn, SESSION).unwrap(),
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
    fn newest_session_commits_first_and_a_restart_keeps_exact_evidence() {
        use crate::session_logs::RequestUsageState;
        use std::{
            fs::FileTimes,
            io::Write,
            sync::atomic::{AtomicBool, Ordering},
            time::{Duration, UNIX_EPOCH},
        };
        let tmp = tempfile::tempdir().unwrap();
        let c: config::Config = toml::from_str(&config::default_config(tmp.path())).unwrap();
        let store = Store::open(&c).unwrap();
        let old_session = "01840000-0000-7000-8000-000000000002";
        let old_at = "2026-11-22T12:01:00Z";
        for (session, at) in [(SESSION, AT), (old_session, old_at)] {
            store.put("test","model_turn",session,"p","t","r",at,at,"partial","fixture",json!({
                "provider_thread_id":format!("provider-thread:provider:claudeAgent:native-thread:{session}"),
                "started_at":at,"completed_at":at,"model":"claude-opus-5-5","usage_status":"complete",
                "input_tokens":100,"output_tokens":20
            })).unwrap();
        }
        store.enable_analytics().unwrap();
        for (folder, session, at, modified) in [
            ("a", SESSION, AT, 200),
            ("z", SESSION, AT, 300),
            ("a", old_session, old_at, 100),
        ] {
            let folder_path = tmp.path().join(".claude/projects").join(folder);
            std::fs::create_dir_all(&folder_path).unwrap();
            let mut file = File::create(folder_path.join(format!("{session}.jsonl"))).unwrap();
            writeln!(
                file,
                "{}",
                json!({
                    "type":"assistant","sessionId":session,"timestamp":at,
                    "message":{"id":folder,"model":"claude-opus-5-5",
                               "usage":{"input_tokens":100,"output_tokens":20}}
                })
            )
            .unwrap();
            file.set_times(
                FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(modified)),
            )
            .unwrap();
        }
        let source = tmp.path().join("missing.sqlite");
        let stop = AtomicBool::new(false);
        let mut latest = RequestUsageProgress::default();
        let first = collect(
            &store,
            "test",
            tmp.path(),
            &source,
            ScanLimits {
                writer: &Default::default(),
                idle: false,
            },
            || !stop.load(Ordering::Relaxed),
            |progress| {
                latest = progress.clone();
                if progress.files_done == 1 {
                    stop.store(true, Ordering::Relaxed);
                }
            },
        )
        .unwrap();
        assert_eq!(first, 1);
        assert_eq!(latest.state, RequestUsageState::Paused);
        assert_eq!(
            (
                latest.files_done,
                latest.files_total,
                latest.turns_exactly_priced
            ),
            (1, 3, 1)
        );
        let get = |store: &Store, session: &str| {
            let id = crate::storage::id("test", "model_turn", session);
            store
                .conn
                .prepare("SELECT requests_json FROM request_cost_evidence WHERE turn_id=?")
                .unwrap()
                .query_row([id], |r| r.get::<_, String>(0))
                .ok()
        };
        let exact = get(&store, SESSION).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&exact).unwrap()[0]["id"], "a");
        assert!(get(&store, old_session).is_none());
        drop(store);
        let store = Store::open(&c).unwrap();
        let restart = collect(
            &store,
            "test",
            tmp.path(),
            &source,
            ScanLimits {
                writer: &Default::default(),
                idle: true,
            },
            || true,
            |progress| latest = progress.clone(),
        )
        .unwrap();
        assert_eq!(restart, 2);
        assert_eq!(latest.state, RequestUsageState::Complete);
        assert_eq!(
            (
                latest.files_done,
                latest.files_total,
                latest.turns_exactly_priced
            ),
            (3, 3, 2)
        );
        assert_eq!(get(&store, SESSION).unwrap(), exact);
        assert!(get(&store, old_session).is_some());
        assert_eq!(
            latest.oldest_covered_at.unwrap().timestamp_micros(),
            time(old_at).unwrap()
        );
        assert_eq!(
            collect(
                &store,
                "test",
                tmp.path(),
                &source,
                ScanLimits {
                    writer: &Default::default(),
                    idle: true
                },
                || true,
                |_| {}
            )
            .unwrap(),
            0,
        );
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
        let refresh = || {
            collect(
                &s,
                "test",
                tmp.path(),
                &tmp.path().join("missing.sqlite"),
                ScanLimits {
                    writer: &Default::default(),
                    idle: false,
                },
                || true,
                |_| {},
            )
            .unwrap()
        };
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
