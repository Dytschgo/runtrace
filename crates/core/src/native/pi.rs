//! Pi: `~/.pi/agent/sessions/--<folder>--/<time>_<session>.jsonl`.
use super::{Known, Session, Text, Tool, Usage, lines, str_at, time};
use anyhow::Result;
use serde_json::{Value, json};
use std::path::Path;

fn joined(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        blocks => blocks
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

pub(super) fn read(path: &Path, known: &Known) -> Result<Option<Vec<Session>>> {
    // T3 names these sessions by their file.
    if known.session(&path.to_string_lossy()) {
        return Ok(None);
    }
    let mut session = Session::default();
    lines(path, |line| {
        if let Ok(entry) = serde_json::from_slice::<Value>(line) {
            record(&mut session, &entry);
        }
        true
    })?;
    if known.session(&session.id) {
        return Ok(None);
    }
    Ok(Some(vec![session]))
}

fn record(session: &mut Session, entry: &Value) {
    let Some(at) = time(str_at(entry, "timestamp")) else {
        return;
    };
    match str_at(entry, "type") {
        "session" if session.id.is_empty() => {
            session.id = str_at(entry, "id").into();
            session.cwd = str_at(entry, "cwd").into();
            return;
        }
        "session_info" => {
            session.title = str_at(entry, "name").into();
            return;
        }
        "message" => {}
        _ => return,
    }
    let message = &entry["message"];
    let id = format!("{}:{}", session.id, str_at(entry, "id"));
    match str_at(message, "role") {
        "user" => session.begin(id.clone(), &at).prompts.push(Text {
            id,
            at,
            body: joined(&message["content"]),
        }),
        "toolResult" => {
            let call = format!("{}:{}", session.id, str_at(message, "toolCallId"));
            if let Some(turn) = session.turns.last_mut() {
                turn.touch(&at);
                if let Some(tool) = turn.tools.iter_mut().find(|t| t.id == call) {
                    tool.ended = at;
                    tool.status = if message["isError"] == true {
                        "failed"
                    } else {
                        "completed"
                    };
                    tool.output = json!(joined(&message["content"]));
                }
            }
        }
        "assistant" => {
            let name = session.id.clone();
            if session.turns.is_empty() {
                session.begin(id.clone(), &at);
            }
            let turn = session.turns.last_mut().expect("a turn was just added");
            turn.touch(&at);
            turn.model = str_at(message, "model").into();
            for block in message["content"].as_array().into_iter().flatten() {
                if str_at(block, "type") == "toolCall" {
                    turn.tools.push(Tool {
                        id: format!("{name}:{}", str_at(block, "id")),
                        name: str_at(block, "name").into(),
                        at: at.clone(),
                        input: block["arguments"].clone(),
                        ..Default::default()
                    });
                }
            }
            let body = joined(&message["content"]);
            if !body.trim().is_empty() {
                turn.answers.push(Text {
                    id: id.clone(),
                    at,
                    body,
                });
            }
            let usage = &message["usage"];
            let n = |key: &str| usage[key].as_i64().unwrap_or(0);
            if usage["input"].is_i64() {
                let (cached, written) = (n("cacheRead"), n("cacheWrite"));
                turn.usage.insert(
                    id,
                    Usage {
                        input: n("input") + cached + written,
                        cached,
                        written,
                        output: n("output"),
                        reasoning: n("reasoning"),
                    },
                );
            }
            turn.status = match str_at(message, "stopReason") {
                "toolUse" => "",
                "error" => "failed",
                "aborted" => "interrupted",
                _ => "completed",
            };
        }
        _ => {}
    }
}
