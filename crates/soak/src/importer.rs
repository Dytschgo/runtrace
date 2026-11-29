//! Importer row normalisation, two ways.
//!
//! - `unit`: the pure functions that turn source values into record fields (`token_fields`, `lineage`, the privacy
//!   redactors, `preview_doc`, time parsing) on generated JSON and strings, with a few properties they promise.
//! - `import`: a generated synthetic T3 SQLite source (projects, threads, runs, messages, provider turns, tool items,
//!   sub-agents, attempts) with damaged payloads and columns, imported by `importer::import` into a scratch store,
//!   sometimes twice, then read back through `analytics::query`. Refusing a broken source is fine; panicking, hanging,
//!   or failing for a reason other than the source's own damage is a failure.
use crate::generate::{self, pick};
use crate::harness::{Component, Outcome};
use rand::{Rng, rngs::StdRng};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use t3ui_core::analytics::{self, Filter};
use t3ui_core::config::{Config, default_config};
use t3ui_core::importer::{self, Options};
use t3ui_core::storage::Store;

/// Fields the importer reads from payloads, so generated documents mostly carry them.
const KEYS: &[&str] = &[
    "id",
    "threadId",
    "runId",
    "projectId",
    "title",
    "status",
    "createdAt",
    "updatedAt",
    "requestedAt",
    "startedAt",
    "completedAt",
    "lineage",
    "parentThreadId",
    "relationshipToParent",
    "modelSelection",
    "model",
    "providerInstanceId",
    "userMessageId",
    "ordinal",
    "role",
    "createdBy",
    "text",
    "streaming",
    "turnTokenUsage",
    "usageScope",
    "usageStatus",
    "inputTokens",
    "cachedInputTokens",
    "cacheCreationTokens",
    "outputTokens",
    "reasoningTokens",
    "hasSubagents",
    "nodeId",
    "providerThreadId",
    "type",
    "input",
    "output",
    "diffStr",
    "fileName",
    "toolName",
    "exitCode",
    "parentItemId",
    "prompt",
    "result",
    "childThreadId",
    "origin",
    "parentNodeId",
    "completionDelivery",
    "state",
    "attemptOrdinal",
    "reason",
    "branch",
    "worktreePath",
    "archivedAt",
    "password",
    "api_key",
    "Authorization",
];
const RECORD_KEYS: &[&str] = &[
    "content_redacted",
    "content_ciphertext",
    "repository_path_encrypted",
    "model",
    "status",
    "duration_ms",
    "started_at",
    "completed_at",
    "input_tokens",
    "total_tokens",
    "provider",
    "provider_thread_id",
];

/// Source tables, their columns and SQL types, as the importer reads them.
const TABLES: &[(&str, &str)] = &[
    (
        "projection_projects",
        "project_id TEXT,title TEXT,created_at TEXT,updated_at TEXT,deleted_at TEXT,workspace_root TEXT",
    ),
    (
        "orchestration_v2_projection_threads",
        "payload_json TEXT,updated_at TEXT,project_id TEXT",
    ),
    (
        "orchestration_v2_projection_runs",
        "payload_json TEXT,requested_at TEXT,completed_at TEXT,thread_id TEXT,ordinal INTEGER",
    ),
    (
        "orchestration_v2_projection_messages",
        "payload_json TEXT,updated_at TEXT,message_id TEXT PRIMARY KEY,thread_id TEXT,run_id TEXT,created_at TEXT",
    ),
    (
        "orchestration_v2_projection_run_attempts",
        "attempt_id TEXT PRIMARY KEY,thread_id TEXT,run_id TEXT,attempt_ordinal INTEGER,payload_json TEXT",
    ),
    (
        "orchestration_v2_projection_nodes",
        "node_id TEXT,run_id TEXT",
    ),
    (
        "orchestration_v2_projection_provider_turns",
        "provider_turn_id TEXT,thread_id TEXT,node_id TEXT,payload_json TEXT",
    ),
    (
        "orchestration_v2_projection_turn_items",
        "turn_item_id TEXT PRIMARY KEY,thread_id TEXT,run_id TEXT,updated_at TEXT,type TEXT,status TEXT,payload_json TEXT",
    ),
    (
        "orchestration_v2_projection_subagents",
        "subagent_id TEXT,thread_id TEXT,run_id TEXT,updated_at TEXT,payload_json TEXT",
    ),
];
const STATUSES: &[&str] = &[
    "completed",
    "failed",
    "cancelled",
    "interrupted",
    "rolled_back",
    "running",
    "pending",
    "",
];
const TOOL_TYPES: &[&str] = &[
    "command_execution",
    "dynamic_tool",
    "file_change",
    "file_search",
    "web_search",
    "reasoning",
    "",
];
/// A store is reused for this many imports, then replaced, so disk use stays bounded.
const STORE_USES: u32 = 25;
/// The API queries an import is read back through, two per input.
const READBACK: &[&str] = &[
    "overview",
    "search",
    "timeline",
    "tool-calls",
    "model-turns",
    "models",
    "usage/efficiency",
    "data-quality",
];
/// The share of inputs that are whole imports rather than unit calls.
const IMPORT_RATE: f64 = 0.02;

pub struct Importer {
    work: PathBuf,
    store: Option<(Store, Config, u32)>,
    generation: u64,
}

impl Importer {
    pub fn new(work: &Path) -> Self {
        let work = work.join(format!("importer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&work);
        std::fs::create_dir_all(&work).expect("create the importer work folder");
        Self {
            work,
            store: None,
            generation: 0,
        }
    }
}

fn text_value(rng: &mut StdRng) -> String {
    match rng.gen_range(0..6) {
        0 => format!(
            "Synthetic note {} with {}",
            rng.gen_range(0..1000),
            pick(rng, generate::NASTY)
        ),
        1 => "line\n".repeat(rng.gen_range(1..200)),
        2 => "y".repeat(rng.gen_range(1..4_000)),
        _ => generate::string(rng),
    }
}

/// One coherent synthetic history, before damage. Sizes keep an import well under a second on an idle machine: the
/// 10 s limit is there to catch hangs, and a shared machine can slow one input several times over.
fn scenario(rng: &mut StdRng) -> Value {
    let time = |rng: &mut StdRng| -> Value {
        if rng.gen_bool(0.9) {
            json!(generate::recent_time(rng))
        } else {
            generate::value(rng, &[], 0)
        }
    };
    let n_projects = rng.gen_range(1..4);
    let projects: Vec<String> = (0..n_projects)
        .map(|k| {
            if rng.gen_bool(0.9) {
                format!("p{k}")
            } else {
                generate::string(rng)
            }
        })
        .collect();
    let mut tables: Map<String, Value> = Map::new();
    let mut add = |table: &str, row: Value| {
        tables
            .entry(table.to_string())
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .unwrap()
            .push(row);
    };
    for p in &projects {
        let root = pick(
            rng,
            &[
                "",
                "Z:/nonexistent-synthetic/repo",
                "/nonexistent-synthetic/repo",
                "Z:/nonexistent-synthetic/C:\\x",
            ],
        )
        .to_string();
        let deleted = if rng.gen_bool(0.1) {
            time(rng)
        } else {
            Value::Null
        };
        add(
            "projection_projects",
            json!([p, text_value(rng), time(rng), time(rng), deleted, root]),
        );
    }
    let n_threads = rng.gen_range(1..5);
    let threads: Vec<String> = (0..n_threads).map(|k| format!("t{k}")).collect();
    let mut runs = vec![];
    for (k, t) in threads.iter().enumerate() {
        let project = if rng.gen_bool(0.9) {
            pick(rng, &projects).clone()
        } else {
            generate::string(rng)
        };
        let parent = if k > 0 && rng.gen_bool(0.5) {
            json!(pick(rng, &threads))
        } else if rng.gen_bool(0.1) {
            json!(generate::string(rng))
        } else {
            Value::Null
        };
        let relationship = pick(rng, &["subagent", "subagent", "fork", ""]);
        let payload = json!({"id":t,"projectId":project,"title":text_value(rng),"createdAt":time(rng),"updatedAt":time(rng),
            "lineage":{"parentThreadId":parent,"relationshipToParent":relationship},"branch":generate::string(rng),
            "worktreePath":pick(rng,&["","Z:/nonexistent-synthetic/wt"]),"modelSelection":{"model":pick(rng,&["gpt-5","claude-opus","grok-4","","qwen"])},
            "archivedAt":if rng.gen_bool(0.2){time(rng)}else{Value::Null}});
        add(
            "orchestration_v2_projection_threads",
            json!([payload, time(rng), project]),
        );
        for ordinal in 1..=rng.gen_range(0..4) {
            let r = format!("r{}", runs.len());
            let status = pick(rng, STATUSES);
            let payload = json!({"id":r,"threadId":t,"status":status,"ordinal":ordinal,"userMessageId":format!("m-{r}-0"),
                "requestedAt":time(rng),"startedAt":time(rng),"updatedAt":time(rng),"completedAt":time(rng),
                "modelSelection":{"model":pick(rng,&["gpt-5","claude-opus","synthetic-model"])},"providerInstanceId":pick(rng,&["codex","claudeAgent","grok",""])});
            add(
                "orchestration_v2_projection_runs",
                json!([payload, time(rng), time(rng), t, ordinal]),
            );
            runs.push((r, t.clone()));
        }
    }
    let mut serial = 0;
    for (r, t) in &runs {
        for m in 0..rng.gen_range(0..4) {
            let id = format!("m-{r}-{m}");
            let payload = json!({"id":id,"threadId":t,"runId":r,"role":pick(rng,&["user","assistant","system",""]),
                "createdBy":pick(rng,&["user","agent"]),"text":text_value(rng),"createdAt":time(rng),"updatedAt":time(rng),
                "streaming":rng.gen_bool(0.1)});
            add(
                "orchestration_v2_projection_messages",
                json!([payload, time(rng), id, t, r, time(rng)]),
            );
        }
        for a in 1..=rng.gen_range(0..3) {
            let payload = json!({"runId":r,"attemptOrdinal":if rng.gen_bool(0.9){json!(a)}else{generate::integer(rng)},
                "reason":pick(rng,&["steering_restart","retry",""])});
            add(
                "orchestration_v2_projection_run_attempts",
                json!([format!("a-{r}-{a}"), t, r, a, payload]),
            );
        }
        for _ in 0..rng.gen_range(0..3) {
            serial += 1;
            let node = format!("n{serial}");
            add("orchestration_v2_projection_nodes", json!([node, r]));
            let mut usage = json!({"usageScope":pick(rng,&["main_agent","subagents",""]),"usageStatus":pick(rng,&["complete","partial","unavailable"]),
                "hasSubagents":rng.gen_bool(0.3)});
            for k in [
                "inputTokens",
                "cachedInputTokens",
                "cacheCreationTokens",
                "outputTokens",
                "reasoningTokens",
            ] {
                if rng.gen_bool(0.8) {
                    usage[k] = if rng.gen_bool(0.8) {
                        json!(rng.gen_range(0..200_000))
                    } else {
                        generate::integer(rng)
                    };
                }
            }
            let payload = json!({"id":format!("pt{serial}"),"status":pick(rng,STATUSES),"turnTokenUsage":usage,"startedAt":time(rng),
                "completedAt":time(rng),"nodeId":node,"providerThreadId":pick(rng,&["provider:codex:x","provider-thread:provider:claudeAgent:native-thread:abc","",":provider:"])});
            add(
                "orchestration_v2_projection_provider_turns",
                json!([format!("pt{serial}"), t, node, payload]),
            );
        }
        for i in 0..rng.gen_range(0..4) {
            let id = format!("ti-{r}-{i}");
            let typ = pick(rng, TOOL_TYPES);
            let status = pick(rng, STATUSES);
            let payload = json!({"id":id,"threadId":t,"runId":r,"type":typ,"status":status,"startedAt":time(rng),"completedAt":time(rng),
                "updatedAt":time(rng),"input":generate::value(rng,KEYS,3),"output":text_value(rng),"diffStr":generate::string(rng),
                "fileName":generate::string(rng),"toolName":generate::string(rng),"exitCode":generate::integer(rng),"parentItemId":Value::Null});
            add(
                "orchestration_v2_projection_turn_items",
                json!([id, t, r, time(rng), typ, status, payload]),
            );
        }
        for i in 0..rng.gen_range(0..2) {
            let id = format!("sa-{r}-{i}");
            let payload = json!({"id":id,"prompt":text_value(rng),"result":generate::value(rng,KEYS,2),"status":pick(rng,STATUSES),
                "childThreadId":pick(rng,&threads),"origin":pick(rng,&["provider_native","t3",""]),"parentNodeId":"n1","model":"synthetic-model",
                "completionDelivery":{"state":pick(rng,&["acknowledged","delivered","pending",""])},"startedAt":time(rng),"completedAt":time(rng),"updatedAt":time(rng)});
            add(
                "orchestration_v2_projection_subagents",
                json!([id, t, r, time(rng), payload]),
            );
        }
    }
    json!({"projects":projects,"tables":tables})
}

/// Damage to a scenario: changed payload fields, broken JSON, wrong column types, deep nesting, missing tables.
fn damage(rng: &mut StdRng, tables: &mut Map<String, Value>) {
    let names: Vec<String> = tables.keys().cloned().collect();
    if names.is_empty() {
        return;
    }
    for _ in 0..rng.gen_range(0..6) {
        let name = pick(rng, &names).clone();
        let Some(rows) = tables.get_mut(&name).and_then(Value::as_array_mut) else {
            continue;
        };
        if rows.is_empty() {
            continue;
        }
        let i = rng.gen_range(0..rows.len());
        let action = rng.gen_range(0..20);
        match action {
            16 => {
                let copy = rows[i].clone();
                rows.push(copy);
                continue;
            }
            17 => {
                rows.remove(i);
                continue;
            }
            18 => {
                tables.remove(&name);
                continue;
            }
            _ => {}
        }
        let Some(row) = rows[i].as_array_mut() else {
            continue;
        };
        if row.is_empty() {
            continue;
        }
        let c = rng.gen_range(0..row.len());
        match action {
            0..=9 => {
                if row[c].is_object() {
                    generate::mutate_value(rng, &mut row[c], KEYS);
                } else {
                    row[c] = json!(generate::string(rng));
                }
            }
            10 | 11 => row[c] = Value::Null,
            12 => row[c] = generate::integer(rng),
            13 => {
                // Text that is not JSON where JSON is stored.
                let mut bytes = row[c].to_string().into_bytes();
                generate::mutate_bytes(rng, &mut bytes);
                row[c] = json!({"raw": String::from_utf8_lossy(&bytes)});
            }
            14 => {
                row[c] = json!({"raw": generate::deep(rng.gen_range(100..3000), rng.gen_bool(0.5))})
            }
            15 => {
                row[c] = json!({"raw": pick(rng, &["[1]", "\"x\"", "7", "null", "{}", "[]", "true"]).to_string()})
            }
            _ => row[c] = generate::value(rng, KEYS, 3),
        }
    }
}

fn unit_input(rng: &mut StdRng) -> Value {
    let f = *pick(
        rng,
        &[
            "token_fields",
            "lineage",
            "redact",
            "protect",
            "protect_json",
            "preview_doc",
            "time",
        ],
    );
    let policy = *pick(rng, &["redacted_only", "metadata_only", "disabled"]);
    let value = match f {
        "token_fields" => {
            let mut v = generate::value(rng, KEYS, 3);
            if rng.gen_bool(0.6) {
                v = json!({"usageScope":"main_agent","usageStatus":pick(rng,&["complete","partial","unavailable"]),
                    "inputTokens":generate::integer(rng),"outputTokens":generate::integer(rng),"cachedInputTokens":generate::integer(rng)});
            }
            v
        }
        "lineage" => {
            let mut threads = Map::new();
            for k in 0..rng.gen_range(0..8) {
                let parent = if rng.gen_bool(0.8) {
                    json!(format!("t{}", rng.gen_range(0..8)))
                } else {
                    generate::value(rng, &[], 1)
                };
                threads.insert(
                    format!("t{k}"),
                    json!({"lineage":{"relationshipToParent":pick(rng,&["subagent","subagent","fork"]),"parentThreadId":parent}}),
                );
            }
            json!({"start":format!("t{}",rng.gen_range(0..8)),"threads":threads})
        }
        "redact" | "protect" | "time" => json!(if f == "time" {
            generate::time(rng)
        } else {
            text_value(rng)
        }),
        "preview_doc" => {
            let mut v = generate::value(rng, RECORD_KEYS, 3);
            if rng.gen_bool(0.5) {
                v = json!({"content_redacted":text_value(rng),"model":"m"});
            }
            v
        }
        _ => generate::value(rng, KEYS, 4),
    };
    json!({"mode":"unit","fn":f,"policy":policy,"value":value})
}

fn import_input(rng: &mut StdRng) -> Value {
    let mut s = scenario(rng);
    if rng.gen_bool(0.8) {
        damage(rng, s["tables"].as_object_mut().unwrap());
    }
    let projects: Vec<String> = s["projects"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p.as_str().map(String::from))
        .collect();
    let project = if rng.gen_bool(0.15) {
        json!(pick(rng, &projects))
    } else {
        Value::Null
    };
    json!({
        "mode":"import",
        "instance":format!("soak-{}", rng.gen_range(0..u32::MAX)),
        "policy":pick(rng,&["redacted_only","redacted_only","metadata_only","disabled"]),
        "project":project,
        "thread_limit":if rng.gen_bool(0.1){json!(rng.gen_range(0..4))}else{Value::Null},
        "since":if rng.gen_bool(0.1){json!(pick(rng,&["", "2026-06-01T00:00:00Z", "garbage"]))}else{Value::Null},
        "dry_run":rng.gen_bool(0.1),
        // The offline backfill's cold publication (archive_batches) is cold-storage work, not row normalisation, and
        // takes seconds per import on its own; on a shared machine that alone can pass the per-input time limit.
        "archive_batches":false,
        "second_pass":rng.gen_bool(0.3),
        "projects_have_root":rng.gen_bool(0.7),
        "threads_have_project":rng.gen_bool(0.8),
        "tables":s["tables"],
        "readback":[pick(rng, READBACK), pick(rng, READBACK)],
    })
}

fn sql_value(v: &Value) -> rusqlite::types::Value {
    use rusqlite::types::Value as S;
    match v {
        Value::Null => S::Null,
        Value::Bool(b) => S::Integer(i64::from(*b)),
        Value::Number(n) => n
            .as_i64()
            .map(S::Integer)
            .unwrap_or_else(|| S::Real(n.as_f64().unwrap_or(0.0))),
        Value::String(s) => S::Text(s.clone()),
        // A document is stored as its JSON text; `{"raw": ...}` stores that text exactly, valid JSON or not.
        Value::Object(o) if o.len() == 1 && o.get("raw").is_some_and(Value::is_string) => {
            S::Text(o["raw"].as_str().unwrap().to_string())
        }
        other => S::Text(other.to_string()),
    }
}

/// Writes the generated source as a T3 SQLite database.
fn write_source(path: &Path, input: &Value) -> anyhow::Result<()> {
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    let mut db = rusqlite::Connection::open(path)?;
    let tx = db.transaction()?;
    let empty = Map::new();
    let tables = input["tables"].as_object().unwrap_or(&empty);
    for (name, columns) in TABLES {
        let required = [
            "projection_projects",
            "orchestration_v2_projection_threads",
            "orchestration_v2_projection_runs",
            "orchestration_v2_projection_messages",
        ];
        if !tables.contains_key(*name) && !required.contains(name) {
            continue;
        }
        let mut columns = columns.to_string();
        if *name == "projection_projects" && input["projects_have_root"] != true {
            columns = columns.replace(",workspace_root TEXT", "");
        }
        if *name == "orchestration_v2_projection_threads" && input["threads_have_project"] != true {
            columns = columns.replace(",project_id TEXT", "");
        }
        tx.execute_batch(&format!("CREATE TABLE {name}({columns})"))?;
        let width = columns.split(',').count();
        let placeholders = vec!["?"; width].join(",");
        let mut insert = tx.prepare(&format!(
            "INSERT OR IGNORE INTO {name} VALUES({placeholders})"
        ))?;
        for row in tables
            .get(*name)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let values: Vec<rusqlite::types::Value> = row
                .as_array()
                .into_iter()
                .flatten()
                .take(width)
                .map(sql_value)
                .chain(std::iter::repeat(rusqlite::types::Value::Null))
                .take(width)
                .collect();
            insert.execute(rusqlite::params_from_iter(values))?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// An import error the source's own damage explains, which is graceful refusal, not a defect.
fn source_error(category: &str) -> bool {
    matches!(
        category,
        "source_json_invalid" | "source_field_type" | "source_schema_mismatch"
    )
}

impl Importer {
    fn config(&self, dir: &Path, input: &Value, source: &Path) -> anyhow::Result<Config> {
        let mut c: Config = toml::from_str(&default_config(dir))?;
        c.storage.duckdb_path = dir.join("runtrace.duckdb").to_string_lossy().into();
        c.storage.archive_path = dir.join("archive").to_string_lossy().into();
        c.storage.memory_limit_mb = 256;
        c.storage.content_retention_days = 36_500;
        c.storage.purge_ledger_path = Some(dir.join("purges.jsonl").to_string_lossy().into());
        c.source.sqlite_path = source.to_string_lossy().into();
        c.source.instance_id = input["instance"].as_str().unwrap_or("soak").into();
        c.capture.default_policy = input["policy"].as_str().unwrap_or("redacted_only").into();
        // Only policies that need no OS keychain: full_encrypted would read the real credential store.
        if c.capture.default_policy == "full_encrypted" {
            c.capture.default_policy = "redacted_only".into();
        }
        Ok(c)
    }

    fn run_import(&mut self, input: &Value) -> Outcome {
        let source = self.work.join("source.sqlite");
        let clock = Phases::start();
        if write_source(&source, input).is_err() {
            // SQLite refused the generated rows themselves; nothing of Runtrace ran.
            return Outcome::Rejected;
        }
        if self
            .store
            .as_ref()
            .is_none_or(|(_, _, uses)| *uses >= STORE_USES)
        {
            self.store = None;
            self.generation += 1;
            let old = self.work.join(format!("store-{}", self.generation - 1));
            let _ = std::fs::remove_dir_all(old);
            let dir = self.work.join(format!("store-{}", self.generation));
            let _ = std::fs::create_dir_all(&dir);
            let c = match self.config(&dir, input, &source) {
                Ok(c) => c,
                Err(e) => return Outcome::Violation(format!("soak config: {e}")),
            };
            clock.mark("source written");
            match Store::open(&c) {
                Ok(s) => self.store = Some((s, c, 0)),
                Err(e) => {
                    return Outcome::Violation(format!(
                        "opening a new store failed: {}",
                        generate_signature(&e.to_string())
                    ));
                }
            }
        }
        let (s, base, uses) = self.store.as_mut().unwrap();
        *uses += 1;
        let mut c = base.clone();
        c.source.instance_id = input["instance"].as_str().unwrap_or("soak").into();
        c.capture.default_policy = input["policy"].as_str().unwrap_or("redacted_only").into();
        if c.capture.default_policy == "full_encrypted" {
            c.capture.default_policy = "redacted_only".into();
        }
        let options = Options {
            project: input["project"].as_str().map(String::from),
            since: input["since"].as_str().map(String::from),
            dry_run: input["dry_run"] == true,
            thread_limit: input["thread_limit"].as_u64().map(|n| n as usize),
            archive_batches: input["archive_batches"] == true,
            immutable_source_readers: None,
        };
        let passes = if input["second_pass"] == true { 2 } else { 1 };
        for pass in 0..passes {
            clock.mark("ready");
            let result = importer::import(&c, s, &options);
            clock.mark(&format!("import pass {pass}"));
            match result {
                Ok(report) => {
                    for e in report["project_errors"].as_array().into_iter().flatten() {
                        let category = e["error_category"].as_str().unwrap_or("");
                        if !source_error(category) && category != "retry_backoff" {
                            return Outcome::Violation(format!(
                                "import pass {pass} project error {category}"
                            ));
                        }
                    }
                }
                Err(e) => {
                    let category = importer::error_category(&e);
                    if source_error(category) {
                        return Outcome::Rejected;
                    }
                    return Outcome::Violation(format!(
                        "import pass {pass} failed ({category}): {}",
                        generate_signature(&e.to_string())
                    ));
                }
            }
        }
        // What was stored must read back through the API's queries.
        if options.archive_batches {
            // Cold segments make every later query slower; a store that published some is replaced before the next
            // input, so one input's time does not depend on how many came before it.
            *uses = STORE_USES;
        }
        for name in input["readback"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            let f = Filter {
                limit: Some(50),
                instance: Some(c.source.instance_id.clone()),
                ..Default::default()
            };
            let result = analytics::query(s, name, &f);
            clock.mark(&format!("readback {name}"));
            if let Err(e) = result {
                return Outcome::Violation(format!(
                    "readback {name} failed ({}): {}",
                    importer::error_category(&e),
                    generate_signature(&e.to_string())
                ));
            }
        }
        Outcome::Accepted
    }
}

/// Phase timings on stderr when SOAK_PROFILE is set, to find where a slow saved input spends its time on replay.
struct Phases(Option<std::time::Instant>);
impl Phases {
    fn start() -> Self {
        Self(std::env::var_os("SOAK_PROFILE").map(|_| std::time::Instant::now()))
    }
    fn mark(&self, what: &str) {
        crate::harness::phase(&format!("after {what}"));
        if let Some(t) = self.0 {
            eprintln!("{:>8.3} s  {what}", t.elapsed().as_secs_f64());
        }
    }
}

/// The first line of an error, cut short, as a failure signature. Errors here quote synthetic data only.
fn generate_signature(message: &str) -> String {
    message
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(160)
        .collect()
}

fn run_unit(input: &Value) -> Outcome {
    let policy = input["policy"].as_str().unwrap_or("redacted_only");
    let value = &input["value"];
    match input["fn"].as_str().unwrap_or("") {
        "token_fields" => {
            let out = importer::token_fields(value);
            if out["usage_status"] == "complete"
                && let (Some(i), Some(o), Some(t)) = (
                    out["input_tokens"].as_u64(),
                    out["output_tokens"].as_u64(),
                    out["total_tokens"].as_u64(),
                )
                && i.checked_add(o) != Some(t)
            {
                return Outcome::Violation("total_tokens is not input + output".into());
            }
        }
        "lineage" => {
            let threads: HashMap<String, Value> = value["threads"]
                .as_object()
                .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .unwrap_or_default();
            let start = value["start"].as_str().unwrap_or("");
            let (root, depth, _) = importer::lineage(start, &threads);
            if depth > threads.len() {
                return Outcome::Violation("lineage walked further than there are threads".into());
            }
            let _ = root;
        }
        "redact" => {
            let (out, count, categories) = t3ui_core::privacy::redact(value.as_str().unwrap_or(""));
            if count == 0 && out != value.as_str().unwrap_or("") {
                return Outcome::Violation(
                    "redact changed text without counting a redaction".into(),
                );
            }
            if count > 0 && categories.is_empty() {
                return Outcome::Violation("redact counted redactions without a category".into());
            }
        }
        "protect" => {
            match t3ui_core::privacy::protect(value.as_str().unwrap_or(""), policy, None) {
                Ok(p) if policy != "redacted_only" && p.content_redacted.is_some() => {
                    return Outcome::Violation(format!("{policy} kept text"));
                }
                Ok(_) => {}
                Err(_) => return Outcome::Violation("protect failed without encryption".into()),
            }
        }
        "protect_json" => match t3ui_core::privacy::protect_json(value, policy, None) {
            Ok(p) => {
                if let Some(text) = &p.content_redacted
                    && serde_json::from_str::<Value>(text).is_err()
                {
                    return Outcome::Violation(
                        "protect_json produced text that is not JSON".into(),
                    );
                }
                if policy != "redacted_only" && p.content_redacted.is_some() {
                    return Outcome::Violation(format!("{policy} kept JSON text"));
                }
            }
            Err(_) => return Outcome::Violation("protect_json failed without encryption".into()),
        },
        "preview_doc" => {
            let doc = t3ui_core::storage::preview_doc(value);
            match serde_json::from_str::<Value>(&doc) {
                Ok(v) => {
                    if v.get("content_ciphertext").is_some()
                        || v.get("repository_path_encrypted").is_some()
                    {
                        return Outcome::Violation("preview kept encrypted fields".into());
                    }
                    if v["content_redacted"]
                        .as_str()
                        .is_some_and(|s| s.chars().count() > 512)
                    {
                        return Outcome::Violation("preview text over 512 characters".into());
                    }
                }
                Err(_) => return Outcome::Violation("preview_doc is not JSON".into()),
            }
        }
        "time" => {
            let s = value.as_str().unwrap_or("");
            let parsed = t3ui_core::storage::parse_time(s);
            if t3ui_core::storage::time_before(s, s) {
                return Outcome::Violation("a time is before itself".into());
            }
            let _ = parsed.map(|t| t.timestamp_micros());
        }
        _ => return Outcome::Rejected,
    }
    Outcome::Accepted
}

impl Component for Importer {
    fn name(&self) -> &'static str {
        "importer"
    }
    fn extension(&self) -> &'static str {
        "json"
    }
    fn mode(&self, input: &[u8]) -> &'static str {
        if input.starts_with(br#"{"mode":"import""#) {
            "import"
        } else {
            "unit"
        }
    }
    fn generate(&mut self, rng: &mut StdRng) -> Vec<u8> {
        // A whole import takes hundreds of times longer than one unit call, so this rate gives imports most of the time.
        // It depends on the generator alone, so (seed, index) always gives the same input.
        let input = if rng.gen_bool(IMPORT_RATE) {
            import_input(rng)
        } else {
            unit_input(rng)
        };
        // serde_json writes object keys in sorted order without preserve_order, so put the mode first by hand.
        let mode = input["mode"].as_str().unwrap_or("unit").to_string();
        let mut rest = input;
        rest.as_object_mut().unwrap().remove("mode");
        format!("{{\"mode\":\"{mode}\",{}", &rest.to_string()[1..]).into_bytes()
    }
    fn execute(&mut self, input: &[u8]) -> Outcome {
        let Ok(value) = serde_json::from_slice::<Value>(input) else {
            return Outcome::Rejected;
        };
        if value["mode"] == "import" {
            self.run_import(&value)
        } else {
            run_unit(&value)
        }
    }
}
