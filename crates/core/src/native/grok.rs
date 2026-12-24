//! Grok: `~/.grok/sessions/<folder>/<session>/`, where `updates.jsonl` is the timed event stream.
use super::{Known, Session, Text, Tool, Usage, has, lines, str_at, time_ms};
use anyhow::Result;
use serde_json::{Value, json};
use std::path::Path;

pub(super) fn read(path: &Path, known: &Known) -> Result<Option<Vec<Session>>> {
    let folder = path.parent().unwrap_or(path);
    let id = folder.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let summary: Value = std::fs::read(folder.join("summary.json"))
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_default();
    let parent = summary["parent_session_id"]
        .as_str()
        .filter(|p| !p.is_empty() && *p != id);
    if known.session(id) || parent.is_some_and(|p| known.session(p)) {
        return Ok(None);
    }
    let mut state = State {
        session: Session {
            id: id.into(),
            parent: parent.map(str::to_owned),
            depth: usize::from(parent.is_some()),
            cwd: str_at(&summary["info"], "cwd").into(),
            ..Default::default()
        },
        model: str_at(&summary, "current_model_id").into(),
        chunk: "",
    };
    let mut number = 0usize;
    lines(path, |line| {
        number += 1;
        if !has(line, "\"agent_thought_chunk\"")
            && let Ok(entry) = serde_json::from_slice::<Value>(line)
        {
            state.record(&entry, number);
        }
        true
    })?;
    Ok(Some(vec![state.session]))
}

struct State {
    session: Session,
    model: String,
    /// What the previous line streamed, so the pieces of one message are joined.
    chunk: &'static str,
}

fn when(entry: &Value) -> Option<String> {
    entry["params"]["_meta"]["agentTimestampMs"]
        .as_i64()
        .or_else(|| entry["timestamp_us"].as_i64().map(|t| t / 1000))
        .or_else(|| entry["timestamp"].as_i64().map(|t| t * 1000))
        .and_then(time_ms)
}

/// Text of a tool result, which nests its blocks one level deeper than a message.
fn content(value: &Value) -> String {
    match value {
        Value::Array(items) => items
            .iter()
            .filter_map(|b| b["content"]["text"].as_str().or(b["text"].as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        other => str_at(other, "text").into(),
    }
}

impl State {
    fn record(&mut self, entry: &Value, line: usize) {
        let update = &entry["params"]["update"];
        let Some(at) = when(entry) else { return };
        let id = format!("{}:{line}", self.session.id);
        let kind = str_at(update, "sessionUpdate");
        let previous = std::mem::take(&mut self.chunk);
        match kind {
            "user_message_chunk" => {
                let meta = &update["_meta"];
                let synthetic = !meta["syntheticPrompt"].is_null()
                    && meta["syntheticPrompt"] != false
                    || meta["hideFromScrollback"] == true;
                let model = str_at(meta, "modelId");
                if !model.is_empty() {
                    self.model = model.into();
                }
                let open = self
                    .session
                    .turns
                    .last()
                    .is_some_and(|t| t.status.is_empty());
                if !open {
                    self.session.begin(id.clone(), &at).model = self.model.clone();
                }
                let turn = self.session.turns.last_mut().expect("a turn is open");
                if synthetic {
                    return;
                }
                self.chunk = "user";
                let body = str_at(&update["content"], "text");
                match turn.prompts.last_mut().filter(|_| previous == "user") {
                    Some(prompt) => prompt.body.push_str(body),
                    None => turn.prompts.push(Text {
                        id,
                        at,
                        body: body.into(),
                    }),
                }
            }
            "agent_message_chunk" => {
                let Some(turn) = self.session.turns.last_mut() else {
                    return;
                };
                turn.touch(&at);
                self.chunk = "agent";
                let body = str_at(&update["content"], "text");
                match turn.answers.last_mut().filter(|_| previous == "agent") {
                    Some(answer) => answer.body.push_str(body),
                    None => turn.answers.push(Text {
                        id,
                        at,
                        body: body.into(),
                    }),
                }
            }
            "tool_call" | "tool_call_update" => {
                let Some(turn) = self.session.turns.last_mut() else {
                    return;
                };
                turn.touch(&at);
                let id = format!("{}:{}", self.session.id, str_at(update, "toolCallId"));
                if !turn.tools.iter().any(|t| t.id == id) {
                    turn.tools.push(Tool {
                        id: id.clone(),
                        name: str_at(update, "title").into(),
                        at: at.clone(),
                        ..Default::default()
                    });
                }
                let tool = turn
                    .tools
                    .iter_mut()
                    .rfind(|t| t.id == id)
                    .expect("just added");
                if !update["rawInput"].is_null() {
                    tool.input = update["rawInput"].clone();
                }
                tool.status = match str_at(update, "status") {
                    "completed" => "completed",
                    "failed" => "failed",
                    _ => return,
                };
                tool.ended = at;
                let text = content(&update["content"]);
                if !text.is_empty() {
                    tool.output = json!(text);
                } else if !update["rawOutput"].is_null() {
                    tool.output = update["rawOutput"].clone();
                }
            }
            "turn_completed" => {
                let Some(turn) = self.session.turns.last_mut() else {
                    return;
                };
                turn.touch(&at);
                turn.status = match str_at(update, "stop_reason") {
                    "error" => "failed",
                    "cancelled" | "interrupted" => "interrupted",
                    _ => "completed",
                };
                let usage = &update["usage"];
                let n = |key: &str| usage[key].as_i64().unwrap_or(0);
                if usage["inputTokens"].is_i64() {
                    turn.usage.insert(
                        id,
                        Usage {
                            input: n("inputTokens"),
                            cached: n("cachedReadTokens"),
                            written: n("cacheCreationTokens"),
                            output: n("outputTokens"),
                            reasoning: n("reasoningTokens"),
                        },
                    );
                }
            }
            _ => self.chunk = previous,
        }
    }
}
