//! Claude Code: `~/.claude/projects/<folder>/<session>.jsonl`, with sub-agents in `<session>/subagents/agent-<id>.jsonl`.
use super::{Known, Session, Text, Tool, Usage, has, lines, str_at, time};
use anyhow::Result;
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path};

const T3_ENTRY: &str = "\"entrypoint\":\"t3-code\"";

/// None when every turn in the file belongs to T3.
pub(super) fn read(path: &Path, known: &Known) -> Result<Option<Vec<Session>>> {
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let own_id = uuid_like(stem).then(|| stem.to_string());
    let mut sessions: BTreeMap<String, Session> = BTreeMap::new();
    let mut title = String::new();
    let mut left_to_t3 = false;
    lines(path, |line| {
        // Cheap checks first: most bytes in these files are lines Runtrace does not use.
        if has(line, T3_ENTRY) {
            left_to_t3 = true;
            return true;
        }
        let message = has(line, "\"type\":\"user\"")
            || has(line, "\"type\":\"assistant\"")
            || has(line, "\"type\":\"queued_command\"");
        if !message && !has(line, "-title\"") && !has(line, "\"type\":\"summary\"") {
            return true;
        }
        let Ok(entry) = serde_json::from_slice::<Value>(line) else {
            return true;
        };
        match str_at(&entry, "type") {
            "custom-title" => title = str_at(&entry, "customTitle").into(),
            "ai-title" if title.is_empty() => title = str_at(&entry, "aiTitle").into(),
            "summary" if title.is_empty() => title = str_at(&entry, "summary").into(),
            "user" | "assistant" | "attachment" => {
                let session = str_at(&entry, "sessionId");
                let side = entry["isSidechain"] == true;
                // A resumed or forked session can start with a copy of the earlier one, which has its own file.
                if session.is_empty()
                    || !entry["forkedFrom"].is_null()
                    || (!side && own_id.as_deref().is_some_and(|id| id != session))
                {
                    return true;
                }
                // Before it named itself, T3 used the SDK's entrypoint. A person can also continue its session by hand.
                if known.session(session) && str_at(&entry, "entrypoint") != "cli" {
                    left_to_t3 = true;
                    return true;
                }
                let agent = str_at(&entry, "agentId");
                let id = match (side, agent) {
                    (false, _) => session.to_string(),
                    (true, "") => format!("{session}/sidechain"),
                    (true, agent) => format!("{session}/{agent}"),
                };
                let target = sessions.entry(id.clone()).or_insert_with(|| Session {
                    id,
                    parent: side.then(|| session.to_string()),
                    depth: usize::from(side),
                    ..Default::default()
                });
                record(target, &entry);
            }
            _ => {}
        }
        true
    })?;
    let mut sessions: Vec<_> = sessions.into_values().collect();
    for session in &mut sessions {
        if session.parent.is_none() {
            session.title.clone_from(&title);
        }
    }
    if stem.starts_with("agent-")
        && let Ok(meta) = std::fs::read_to_string(path.with_extension("meta.json"))
        && let Ok(meta) = serde_json::from_str::<Value>(&meta)
    {
        for session in &mut sessions {
            session.title = str_at(&meta, "description").into();
        }
    }
    Ok(if sessions.is_empty() && left_to_t3 {
        None
    } else {
        Some(sessions)
    })
}

fn uuid_like(text: &str) -> bool {
    text.len() == 36 && text.bytes().filter(|b| *b == b'-').count() == 4
}

fn joined(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b["type"] == "text")
            .map(|b| str_at(b, "text"))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// `/name arguments`, from the tags a slash command is logged with.
fn command(text: &str) -> Option<String> {
    let tag = |name: &str| {
        let (_, rest) = text.split_once(&format!("<{name}>"))?;
        Some(rest.split_once(&format!("</{name}>"))?.0.trim())
    };
    let name = tag("command-name")?;
    Some(
        format!("{name} {}", tag("command-args").unwrap_or(""))
            .trim()
            .into(),
    )
}

fn record(session: &mut Session, entry: &Value) {
    let Some(at) = time(str_at(entry, "timestamp")) else {
        return;
    };
    if session.cwd.is_empty() {
        session.cwd = str_at(entry, "cwd").into();
    }
    session.version = str_at(entry, "version").into();
    match str_at(entry, "type") {
        "user" => user(session, entry, &at),
        "assistant" => assistant(session, entry, &at),
        _ => {
            // A message typed while the turn was running.
            let queued = &entry["attachment"];
            if queued["type"] == "queued_command"
                && queued["commandMode"] == "prompt"
                && let Some(turn) = session.turns.last_mut()
            {
                turn.prompts.push(Text {
                    id: str_at(entry, "uuid").into(),
                    at,
                    body: joined(&queued["prompt"]),
                });
            }
        }
    }
}

fn user(session: &mut Session, entry: &Value, at: &str) {
    let content = &entry["message"]["content"];
    let results: Vec<_> = content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "tool_result")
        .collect();
    if !results.is_empty() {
        for result in results {
            let id = str_at(result, "tool_use_id");
            for turn in session.turns.iter_mut().rev().take(2) {
                let Some(tool) = turn.tools.iter_mut().find(|t| t.id == id) else {
                    continue;
                };
                let failed = result["is_error"] == true;
                tool.ended = at.into();
                tool.status = if failed { "failed" } else { "completed" };
                tool.output = match &result["content"] {
                    Value::String(text) => json!(text),
                    blocks => json!(joined(blocks)),
                };
                if tool.name == "Bash" {
                    // The exit code is only written as the first line of a failed command.
                    tool.exit_code = if failed {
                        tool.output
                            .as_str()
                            .and_then(|t| t.strip_prefix("Exit code "))
                            .and_then(|t| t.lines().next()?.trim().parse().ok())
                    } else {
                        Some(0)
                    };
                }
                turn.touch(at);
                break;
            }
        }
        return;
    }
    let text = joined(content);
    if text.starts_with("[Request interrupted by user") {
        session.close("interrupted");
        return;
    }
    if entry["isMeta"] == true
        || entry["isCompactSummary"] == true
        || text.starts_with("<local-command")
        || text.starts_with("<bash-")
    {
        return;
    }
    let origin = str_at(&entry["origin"], "kind");
    let person = (origin.is_empty() || origin == "human")
        && !text.starts_with("<task-notification>")
        && !text.starts_with("<system-reminder>");
    let id = str_at(entry, "uuid").to_string();
    let turn = session.begin(id.clone(), at);
    if person {
        turn.prompts.push(Text {
            id,
            at: at.into(),
            body: command(&text).unwrap_or(text),
        });
    }
}

fn assistant(session: &mut Session, entry: &Value, at: &str) {
    let message = &entry["message"];
    let id = str_at(message, "id");
    // A reply that follows a finished turn without a new prompt still belongs to it.
    if session.turns.is_empty() {
        session.begin(format!("reply:{id}"), at);
    }
    let turn = session.turns.last_mut().expect("a turn was just added");
    turn.touch(at);
    let model = str_at(message, "model");
    if model == "<synthetic>" {
        if entry["isApiErrorMessage"] == true {
            turn.status = "failed";
        }
        return;
    }
    if !model.is_empty() {
        turn.model = model.into();
    }
    let usage = &message["usage"];
    if let Some(input) = usage["input_tokens"].as_i64() {
        let n = |v: &Value| v.as_i64().unwrap_or(0);
        let (cached, written) = (
            n(&usage["cache_read_input_tokens"]),
            n(&usage["cache_creation_input_tokens"]),
        );
        let detail = &usage["output_tokens_details"];
        let next = Usage {
            input: input + cached + written,
            cached,
            written,
            output: n(&usage["output_tokens"]),
            reasoning: detail["thinking_tokens"]
                .as_i64()
                .or_else(|| detail["reasoning_tokens"].as_i64())
                .unwrap_or(0),
        };
        // One reply is logged once per content block, each with the usage known at that moment.
        let key = format!("{id}:{}", str_at(entry, "requestId"));
        let kept = turn.usage.entry(key).or_insert(next);
        if next.output >= kept.output {
            *kept = next;
        }
    }
    for (index, block) in message["content"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        match str_at(block, "type") {
            "text" if !str_at(block, "text").trim().is_empty() => turn.answers.push(Text {
                id: format!("{}:{index}", str_at(entry, "uuid")),
                at: at.into(),
                body: str_at(block, "text").into(),
            }),
            "tool_use" | "server_tool_use" => turn.tools.push(Tool {
                id: str_at(block, "id").into(),
                name: str_at(block, "name").into(),
                at: at.into(),
                input: block["input"].clone(),
                ..Default::default()
            }),
            _ => {}
        }
    }
    match str_at(message, "stop_reason") {
        "end_turn" | "stop_sequence" | "max_tokens" => turn.status = "completed",
        "refusal" => turn.status = "failed",
        // More work after an end, such as a stop hook asking to go on.
        "tool_use" => turn.status = "",
        _ => {}
    }
}
