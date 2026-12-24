//! Antigravity's CLI and editor: `conversations/<id>.db` holds tokens, model and folder; the readable steps are in
//! `brain/<id>/.system_generated/logs/transcript*.jsonl`. Its oldest conversations are encrypted and only have the latter.
use super::{Known, Session, Text, Tool, Usage, lines, sqlite, str_at, time, time_ms};
use anyhow::Result;
use serde_json::{Value, json};
use std::path::Path;

struct Step {
    index: i64,
    kind: String,
    source: String,
    status: String,
    at: String,
    body: String,
    calls: Vec<(String, Value)>,
}

pub(super) fn read(path: &Path, known: &Known) -> Result<Option<Vec<Session>>> {
    // <root>/conversations/<id>.db, or <root>/brain/<id>/.system_generated/logs/<transcript>
    let database = path.extension().is_some_and(|e| e == "db");
    let (root, id) = if database {
        (path.ancestors().nth(2), path.file_stem())
    } else {
        (
            path.ancestors().nth(5),
            path.ancestors().nth(3).and_then(Path::file_name),
        )
    };
    let (Some(root), Some(id)) = (root, id.and_then(|n| n.to_str())) else {
        return Ok(Some(vec![]));
    };
    if known.session(id) {
        return Ok(None);
    }
    let mut session = Session {
        id: id.into(),
        ..Default::default()
    };
    let db = database.then(|| sqlite::open(path)).transpose()?;
    let db = match db {
        Some(db) if sqlite::has_table(&db, "steps")? => Some(db),
        _ => None,
    };
    if let Some(db) = &db {
        let blob: Option<Vec<u8>> = db
            .prepare("SELECT data FROM trajectory_metadata_blob LIMIT 1")?
            .query_map([], |r| r.get(0))?
            .next()
            .transpose()?;
        if let Some(blob) = blob {
            session.cwd = sqlite::text(&blob, &[1, 1])
                .or_else(|| sqlite::text(&blob, &[7]))
                .map(folder)
                .unwrap_or_default();
            session.parent = sqlite::text(&blob, &[5])
                .filter(|p| !p.is_empty() && *p != id)
                .map(str::to_owned);
            session.depth = usize::from(session.parent.is_some());
        }
        if session.parent.as_deref().is_some_and(|p| known.session(p)) {
            return Ok(None);
        }
    }
    if session.cwd.is_empty() {
        session.cwd = workspace(root, id);
    }
    let steps = transcript(path, root, id)?;
    let steps = match (&db, steps.is_empty()) {
        (Some(db), true) => stored_steps(db)?,
        _ => steps,
    };
    // Where each turn starts, to place usage recorded by step number.
    let mut starts: Vec<i64> = vec![];
    for step in steps {
        record(&mut session, step, &mut starts);
    }
    if let Some(db) = &db {
        usage(db, &mut session, &starts)?;
    }
    Ok(Some(vec![session]))
}

/// `file:///c%3A/Code/x` as a path.
fn folder(uri: &str) -> String {
    let Some(raw) = uri.strip_prefix("file://") else {
        return uri.into();
    };
    let mut bytes = Vec::with_capacity(raw.len());
    let mut rest = raw.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        let hex = (byte == b'%')
            .then(|| std::str::from_utf8(tail.get(..2)?).ok())
            .flatten()
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        rest = if hex.is_some() { &tail[2..] } else { tail };
        bytes.push(hex.unwrap_or(byte));
    }
    let path = String::from_utf8_lossy(&bytes).into_owned();
    if path.as_bytes().get(2) == Some(&b':') {
        path[1..].replace('/', "\\")
    } else {
        path
    }
}

fn workspace(root: &Path, id: &str) -> String {
    let mut found = String::new();
    let _ = lines(&root.join("history.jsonl"), |line| {
        if let Ok(entry) = serde_json::from_slice::<Value>(line)
            && entry["conversationId"] == id
        {
            found = str_at(&entry, "workspace").into();
        }
        found.is_empty()
    });
    found
}

fn transcript(path: &Path, root: &Path, id: &str) -> Result<Vec<Step>> {
    let logs = root.join("brain").join(id).join(".system_generated/logs");
    let full = logs.join("transcript_full.jsonl");
    let file = if full.exists() {
        full
    } else if logs.join("transcript.jsonl").exists() {
        logs.join("transcript.jsonl")
    } else if path.extension().is_some_and(|e| e == "jsonl") {
        path.into()
    } else {
        return Ok(vec![]);
    };
    let mut steps = Vec::new();
    lines(&file, |line| {
        if let Ok(entry) = serde_json::from_slice::<Value>(line)
            && let Some(at) = time(str_at(&entry, "created_at"))
        {
            let calls = entry["tool_calls"].as_array().into_iter().flatten();
            steps.push(Step {
                index: entry["step_index"].as_i64().unwrap_or(0),
                kind: str_at(&entry, "type").into(),
                source: str_at(&entry, "source").into(),
                status: str_at(&entry, "status").into(),
                at,
                body: match str_at(&entry, "content") {
                    "" => str_at(&entry, "error"),
                    text => text,
                }
                .into(),
                calls: calls
                    .map(|c| (str_at(c, "name").to_string(), c["args"].clone()))
                    .collect(),
            });
        }
        true
    })?;
    Ok(steps)
}

/// The same steps from the database, for a conversation whose transcript is gone.
fn stored_steps(db: &rusqlite::Connection) -> Result<Vec<Step>> {
    let mut stmt =
        db.prepare("SELECT idx,step_type,status,metadata,step_payload FROM steps ORDER BY idx")?;
    let mut rows = stmt.query([])?;
    let mut steps = Vec::new();
    while let Some(row) = rows.next()? {
        let (index, kind, status): (i64, i64, i64) = (row.get(0)?, row.get(1)?, row.get(2)?);
        let metadata: Vec<u8> = row.get::<_, Option<_>>(3)?.unwrap_or_default();
        let payload: Vec<u8> = row.get::<_, Option<_>>(4)?.unwrap_or_default();
        let Some(at) = stamp(&metadata, &[1]) else {
            continue;
        };
        let text = |path: &[u64]| sqlite::text(&payload, path).unwrap_or("").to_string();
        let mut calls = vec![];
        let (kind, source, body) = match kind {
            14 => ("USER_INPUT", "USER_EXPLICIT", text(&[19, 2])),
            15 => {
                let planner = sqlite::bytes(&payload, &[20]).unwrap_or_default();
                for (id, field) in sqlite::fields(planner) {
                    if let (7, sqlite::Field::Bytes(call)) = (id, field) {
                        let args = sqlite::text(call, &[3]).unwrap_or("");
                        calls.push((
                            sqlite::text(call, &[2]).unwrap_or("").to_string(),
                            serde_json::from_str(args).unwrap_or_else(|_| json!(args)),
                        ));
                    }
                }
                ("PLANNER_RESPONSE", "MODEL", text(&[20, 1]))
            }
            17 => ("ERROR_MESSAGE", "SYSTEM", String::new()),
            23 | 98 | 101 => ("SYSTEM_MESSAGE", "SYSTEM", String::new()),
            132 => ("GENERIC", "MODEL", text(&[140, 2])),
            _ => ("GENERIC", "MODEL", String::new()),
        };
        steps.push(Step {
            index,
            kind: kind.into(),
            source: source.into(),
            status: if status == 7 { "ERROR" } else { "DONE" }.into(),
            at,
            body,
            calls,
        });
    }
    Ok(steps)
}

fn stamp(data: &[u8], path: &[u64]) -> Option<String> {
    let at = sqlite::bytes(data, path)?;
    time_ms(sqlite::number(at, &[1])? * 1000 + sqlite::number(at, &[2]).unwrap_or(0) / 1_000_000)
}

/// What the person typed, without the state the program adds around it.
fn request(body: &str) -> &str {
    body.split_once("<USER_REQUEST>")
        .and_then(|(_, rest)| rest.split_once("</USER_REQUEST>"))
        .map_or(body, |(text, _)| text)
        .trim()
}

fn record(session: &mut Session, step: Step, starts: &mut Vec<i64>) {
    let id = format!("{}:{}", session.id, step.index);
    let first = session.turns.is_empty();
    if step.kind == "USER_INPUT" || first {
        session.begin(id.clone(), &step.at);
        starts.push(step.index);
    }
    let child = session.parent.is_some();
    let turn = session.turns.last_mut().expect("a turn was just added");
    turn.touch(&step.at);
    match step.kind.as_str() {
        "USER_INPUT" => turn.prompts.push(Text {
            id,
            at: step.at,
            body: request(&step.body).into(),
        }),
        // A sub-agent receives its task as a system message.
        "SYSTEM_MESSAGE" if first && child && !step.body.is_empty() => turn.prompts.push(Text {
            id,
            at: step.at,
            body: step.body,
        }),
        "PLANNER_RESPONSE" => {
            turn.status = if step.calls.is_empty() && step.status != "RUNNING" {
                "completed"
            } else {
                ""
            };
            for (index, (name, input)) in step.calls.into_iter().enumerate() {
                turn.tools.push(Tool {
                    id: format!("{id}:{index}"),
                    name,
                    at: step.at.clone(),
                    input,
                    ..Default::default()
                });
            }
            if !step.body.trim().is_empty() {
                turn.answers.push(Text {
                    id,
                    at: step.at,
                    body: step.body,
                });
            }
        }
        "ERROR_MESSAGE" => turn.status = "failed",
        // Results carry no call id. They come back in the order the calls were made.
        _ if step.source == "MODEL" && step.status != "RUNNING" => {
            if let Some(tool) = turn.tools.iter_mut().find(|t| t.status.is_empty()) {
                tool.ended = step.at;
                tool.status = if step.status == "ERROR" {
                    "failed"
                } else {
                    "completed"
                };
                tool.output = json!(step.body);
            }
        }
        _ => {}
    }
}

fn tokens(data: &[u8]) -> Option<Usage> {
    let n = |id| sqlite::number(data, &[id]).unwrap_or(0);
    // Input is stored without what came from the cache.
    let (fresh, cached) = (n(2), n(5));
    let output = sqlite::number(data, &[3])?;
    Some(Usage {
        input: fresh + cached,
        cached,
        written: 0,
        output,
        reasoning: n(9),
    })
}

fn usage(db: &rusqlite::Connection, session: &mut Session, starts: &[i64]) -> Result<()> {
    let mut add =
        |step: Option<i64>, at: Option<String>, key: String, model: &str, usage: Usage| {
            let place = match step {
                Some(step) => starts.partition_point(|s| *s <= step),
                None => session
                    .turns
                    .partition_point(|t| at.as_ref().is_some_and(|at| t.started <= *at)),
            };
            if let Some(turn) = session.turns.get_mut(place.saturating_sub(1)) {
                if !model.is_empty() {
                    turn.model = model.into();
                }
                turn.usage.insert(key, usage);
            }
        };
    let mut stmt = db.prepare("SELECT idx,data FROM gen_metadata ORDER BY idx")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let (index, data): (i64, Vec<u8>) = (row.get(0)?, row.get(1)?);
        let Some(usage) = sqlite::bytes(&data, &[1, 4]).and_then(tokens) else {
            continue;
        };
        // The steps this request produced, as packed numbers or one number each.
        let step = sqlite::bytes(&data, &[2])
            .and_then(first_packed)
            .or_else(|| sqlite::number(&data, &[2]));
        let model = sqlite::text(&data, &[1, 19]).unwrap_or("");
        let at = stamp(&data, &[1, 9, 4]);
        add(step, at, format!("request:{index:09}"), model, usage);
    }
    // Summarizing a long conversation is a request of its own, recorded only on its step.
    let mut stmt = db.prepare("SELECT idx,metadata FROM steps WHERE step_type=23 ORDER BY idx")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let index: i64 = row.get(0)?;
        let data: Vec<u8> = row.get::<_, Option<_>>(1)?.unwrap_or_default();
        if let Some(usage) = sqlite::bytes(&data, &[28, 2]).and_then(tokens) {
            add(Some(index), None, format!("summary:{index:09}"), "", usage);
        }
    }
    Ok(())
}

fn first_packed(data: &[u8]) -> Option<i64> {
    let mut value = 0u64;
    for (index, byte) in data.iter().take(9).enumerate() {
        value |= u64::from(byte & 0x7f) << (7 * index);
        if byte & 0x80 == 0 {
            return i64::try_from(value).ok();
        }
    }
    None
}
