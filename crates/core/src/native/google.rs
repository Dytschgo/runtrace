//! Gemini CLI (`~/.gemini/tmp/<project>/chats/`) and Qwen Code (`~/.qwen/projects/<project>/chats/`), which grew from it.
use super::{Known, Session, Text, Tool, Usage, lines, str_at, time};
use anyhow::Result;
use serde_json::{Value, json};
use std::path::Path;

/// Google reports thinking beside the answer and Qwen inside it; the total says which.
fn usage(input: i64, output: i64, cached: i64, thoughts: i64, tool: i64, total: i64) -> Usage {
    let inside = thoughts > 0 && total == input + output;
    Usage {
        input: input + tool,
        cached,
        written: 0,
        output: if inside { output } else { output + thoughts },
        reasoning: thoughts,
    }
}

fn texts(parts: &Value) -> String {
    match parts {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter(|p| p["thought"] != true)
            .filter_map(|p| p.as_str().or(p["text"].as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        other => str_at(other, "text").into(),
    }
}

pub(super) fn gemini(path: &Path, known: &Known) -> Result<Option<Vec<Session>>> {
    let mut head = Value::Null;
    let mut messages: Vec<Value> = vec![];
    if path.extension().is_some_and(|e| e == "json") {
        head = serde_json::from_slice(&std::fs::read(path)?)?;
        if let Value::Array(list) = head["messages"].take() {
            messages = list;
        }
    } else {
        lines(path, |line| {
            let Ok(entry) = serde_json::from_slice::<Value>(line) else {
                return true;
            };
            if let Some(to) = entry["$rewindTo"].as_str() {
                // Undone messages were still sent and paid for, so only their order matters here.
                let _ = to;
            } else if entry["sessionId"].is_string() && entry["id"].is_null() {
                head = entry;
            } else if entry["id"].is_string() {
                // A message is written again when its tools finish.
                match messages.iter_mut().rfind(|m| m["id"] == entry["id"]) {
                    Some(old) => *old = entry,
                    None => messages.push(entry),
                }
            } else {
                for patch in std::iter::once(&entry["$patch"])
                    .chain(entry["$patch"]["updates"].as_array().into_iter().flatten())
                {
                    if let Some(message) = messages.iter_mut().rfind(|m| m["id"] == patch["id"]) {
                        for call in patch["toolCalls"].as_array().into_iter().flatten() {
                            let target = message["toolCalls"]
                                .as_array_mut()
                                .into_iter()
                                .flatten()
                                .find(|c| c["id"] == call["id"]);
                            if let Some(target) = target {
                                target["result"] = call["result"].clone();
                            }
                        }
                    }
                }
            }
            true
        })?;
    }
    let id = str_at(&head, "sessionId");
    let parent = head["subagentMetadata"]["parentSessionId"].as_str();
    if known.session(id) || parent.is_some_and(|p| known.session(p)) {
        return Ok(None);
    }
    let mut session = Session {
        id: id.into(),
        parent: parent.map(str::to_owned),
        depth: usize::from(parent.is_some()),
        title: str_at(&head, "summary").into(),
        // <root>/tmp/<project>/chats/<file>
        cwd: path
            .ancestors()
            .nth(2)
            .and_then(|p| std::fs::read_to_string(p.join(".project_root")).ok())
            .map(|root| root.trim().to_string())
            .unwrap_or_default(),
        ..Default::default()
    };
    // The editor extension leaves files with a header and context but no answer.
    if !messages.iter().any(|m| m["type"] == "gemini") {
        return Ok(Some(vec![]));
    }
    for message in &messages {
        let Some(at) = time(str_at(message, "timestamp")) else {
            continue;
        };
        let id = format!("{}:{}", session.id, str_at(message, "id"));
        match str_at(message, "type") {
            "user" => {
                let shown = &message["displayContent"];
                let body = texts(if shown.is_null() {
                    &message["content"]
                } else {
                    shown
                });
                if body.trim_start().starts_with("<session_context>") || body.trim().is_empty() {
                    continue;
                }
                session
                    .begin(id.clone(), &at)
                    .prompts
                    .push(Text { id, at, body });
            }
            "gemini" => {
                if session.turns.is_empty() {
                    session.begin(id.clone(), &at);
                }
                let turn = session.turns.last_mut().expect("a turn was just added");
                turn.touch(&at);
                turn.model = str_at(message, "model").into();
                let calls = message["toolCalls"].as_array();
                for call in calls.into_iter().flatten() {
                    let ended = time(str_at(call, "timestamp")).unwrap_or_else(|| at.clone());
                    turn.touch(&ended);
                    turn.tools.push(Tool {
                        id: format!("{}:{}", id, str_at(call, "id")),
                        name: str_at(call, "name").into(),
                        at: at.clone(),
                        ended,
                        status: match str_at(call, "status") {
                            "success" => "completed",
                            "error" => "failed",
                            "cancelled" => "cancelled",
                            _ => "",
                        },
                        input: call["args"].clone(),
                        output: call["result"].clone(),
                        ..Default::default()
                    });
                }
                turn.status = if calls.is_none_or(Vec::is_empty) {
                    "completed"
                } else {
                    ""
                };
                let tokens = &message["tokens"];
                let n = |key: &str| tokens[key].as_i64().unwrap_or(0);
                if tokens["input"].is_i64() {
                    turn.usage.insert(
                        id.clone(),
                        usage(
                            n("input"),
                            n("output"),
                            n("cached"),
                            n("thoughts"),
                            n("tool"),
                            n("total"),
                        ),
                    );
                }
                let body = texts(&message["content"]);
                if !body.trim().is_empty() {
                    turn.answers.push(Text { id, at, body });
                }
            }
            "error" => {
                if let Some(turn) = session.turns.last_mut() {
                    turn.touch(&at);
                    turn.status = "failed";
                }
            }
            _ => {}
        }
    }
    Ok(Some(vec![session]))
}

pub(super) fn qwen(path: &Path, known: &Known) -> Result<Option<Vec<Session>>> {
    let mut session = Session::default();
    let mut left_to_t3 = false;
    lines(path, |line| {
        let Ok(entry) = serde_json::from_slice::<Value>(line) else {
            return true;
        };
        if session.id.is_empty() {
            session.id = str_at(&entry, "sessionId").into();
            session.cwd = str_at(&entry, "cwd").into();
            session.version = str_at(&entry, "version").into();
            left_to_t3 = known.session(&session.id);
        }
        // Records of a sub-agent repeat in its own file.
        if entry["isSidechain"] != true && entry["sessionId"] == session.id.as_str() {
            qwen_record(&mut session, &entry);
        }
        !left_to_t3
    })?;
    Ok((!left_to_t3).then(|| vec![session]))
}

fn qwen_record(session: &mut Session, entry: &Value) {
    let Some(at) = time(str_at(entry, "timestamp")) else {
        return;
    };
    let id = format!("{}:{}", session.id, str_at(entry, "uuid"));
    let parts = &entry["message"]["parts"];
    let subtype = str_at(entry, "subtype");
    match str_at(entry, "type") {
        "user" if subtype.is_empty() => {
            let body = texts(parts);
            session
                .begin(id.clone(), &at)
                .prompts
                .push(Text { id, at, body });
        }
        // The program starting work by itself, such as on a schedule.
        "user" if matches!(subtype, "cron" | "notification") => {
            if session.turns.last().is_none_or(|t| !t.status.is_empty()) {
                session.begin(id, &at);
            }
        }
        "assistant" => {
            if session.turns.is_empty() {
                session.begin(id.clone(), &at);
            }
            let name = session.id.clone();
            let turn = session.turns.last_mut().expect("a turn was just added");
            turn.touch(&at);
            if let Some(model) = entry["model"].as_str() {
                turn.model = model.into();
            }
            let mut calls = false;
            for call in parts.as_array().into_iter().flatten() {
                let call = &call["functionCall"];
                if call.is_object() {
                    calls = true;
                    turn.tools.push(Tool {
                        id: format!("{name}:{}", str_at(call, "id")),
                        name: str_at(call, "name").into(),
                        at: at.clone(),
                        input: call["args"].clone(),
                        ..Default::default()
                    });
                }
            }
            turn.status = if calls { "" } else { "completed" };
            let meta = &entry["usageMetadata"];
            let n = |key: &str| meta[key].as_i64().unwrap_or(0);
            if meta["promptTokenCount"].is_i64() {
                turn.usage.insert(
                    id.clone(),
                    usage(
                        n("promptTokenCount"),
                        n("candidatesTokenCount"),
                        n("cachedContentTokenCount"),
                        n("thoughtsTokenCount"),
                        n("toolUsePromptTokenCount"),
                        n("totalTokenCount"),
                    ),
                );
            }
            let body = texts(parts);
            if !body.trim().is_empty() {
                turn.answers.push(Text { id, at, body });
            }
        }
        "tool_result" => {
            let name = session.id.clone();
            let Some(turn) = session.turns.last_mut() else {
                return;
            };
            turn.touch(&at);
            for part in parts.as_array().into_iter().flatten() {
                let result = &part["functionResponse"];
                let id = format!("{name}:{}", str_at(result, "id"));
                if let Some(tool) = turn.tools.iter_mut().find(|t| t.id == id) {
                    tool.ended.clone_from(&at);
                    let response = &result["response"];
                    let failed = !response["error"].is_null()
                        || entry["toolCallResult"]["status"] == "error";
                    tool.status = if failed { "failed" } else { "completed" };
                    tool.output = [&response["error"], &response["output"]]
                        .into_iter()
                        .find(|v| !v.is_null())
                        .cloned()
                        .unwrap_or_else(|| json!(null));
                }
            }
        }
        _ => {}
    }
}
