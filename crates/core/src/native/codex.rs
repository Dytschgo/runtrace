//! Codex: `~/.codex/sessions/<y>/<m>/<d>/rollout-<time>-<session>.jsonl`, sometimes compressed. Formats from several years differ;
//! the newest records are preferred and older ones fill in when a turn has none of the newer kind.
use super::{Known, Session, Text, Tool, Usage, has, lines, str_at, time, time_ms};
use anyhow::Result;
use serde_json::{Value, json};
use std::{collections::HashMap, path::Path};

#[derive(Default)]
struct State {
    session: Session,
    t3: bool,
    forked: bool,
    created: String,
    model: String,
    last_total: Option<Usage>,
    /// Per turn: what the newer event records gave, and what the older response items gave.
    drafts: HashMap<String, Draft>,
    /// Turns copied from the session this one was forked from.
    inherited: bool,
    /// A sub-agent's own lines start here; earlier ones repeat its parent's conversation.
    own_from: i64,
}

#[derive(Default)]
struct Draft {
    event_prompts: Vec<Text>,
    item_prompts: Vec<Text>,
    event_tools: Vec<Tool>,
    item_tools: Vec<Tool>,
    records: usize,
}

pub(super) fn read(path: &Path, known: &Known) -> Result<Option<Vec<Session>>> {
    let mut state = State::default();
    let mut line_number = 0usize;
    lines(path, |line| {
        line_number += 1;
        if has(line, "\"type\":\"reasoning\"")
            || has(line, "\"type\":\"world_state\"")
            || has(line, "\"type\":\"compacted\"")
        {
            return true;
        }
        if let Ok(entry) = serde_json::from_slice::<Value>(line) {
            state.record(&entry, known, line_number);
        }
        // Its header already says that T3 started it.
        !state.t3
    })?;
    if state.t3 {
        return Ok(None);
    }
    let mut session = state.session;
    for turn in &mut session.turns {
        let Some(draft) = state.drafts.remove(&turn.id) else {
            continue;
        };
        turn.prompts = if draft.event_prompts.is_empty() {
            draft.item_prompts
        } else {
            draft.event_prompts
        };
        turn.tools = if draft.event_tools.is_empty() {
            draft.item_tools
        } else {
            draft.event_tools
        };
    }
    Ok(Some(vec![session]))
}

fn usage(value: &Value) -> Option<Usage> {
    Some(Usage {
        input: value["input_tokens"].as_i64()?,
        cached: value["cached_input_tokens"].as_i64().unwrap_or(0),
        written: value["cache_write_input_tokens"].as_i64().unwrap_or(0),
        output: value["output_tokens"].as_i64()?,
        reasoning: value["reasoning_output_tokens"].as_i64().unwrap_or(0),
    })
}

fn texts(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Context Codex adds under the user role. Newer files label it; older ones are known by how it starts.
fn injected(payload: &Value, text: &str) -> bool {
    let kinds = &payload["internal_chat_message_metadata_passthrough"]["content_item_kinds"];
    if let Some(kinds) = kinds.as_array() {
        return !kinds
            .iter()
            .any(|k| k.as_str().is_some_and(|k| k.starts_with("user.")));
    }
    let text = text.trim_start();
    text.starts_with("# AGENTS.md instructions")
        || [
            "<environment_context>",
            "<user_instructions>",
            "<permissions",
            "<turn_aborted>",
            "<skill>",
            "<subagent_notification>",
            "<collaboration_mode>",
        ]
        .iter()
        .any(|tag| text.starts_with(tag))
}

fn status(item: &Value) -> &'static str {
    match str_at(item, "status").to_ascii_lowercase().as_str() {
        "failed" | "error" => "failed",
        "declined" | "cancelled" | "canceled" => "cancelled",
        _ if item["exit_code"].as_i64().is_some_and(|c| c != 0)
            || item["result"]["isError"] == true =>
        {
            "failed"
        }
        _ => "completed",
    }
}

/// When a UUIDv7 was made.
fn made(id: &str) -> Option<String> {
    let hex: String = id.chars().filter(|c| *c != '-').take(13).collect();
    (hex.len() == 13 && hex.ends_with('7') && id.len() == 36)
        .then(|| i64::from_str_radix(&hex[..12], 16).ok().and_then(time_ms))
        .flatten()
}

impl State {
    fn record(&mut self, entry: &Value, known: &Known, line: usize) {
        let Some(at) = time(str_at(entry, "timestamp")) else {
            return;
        };
        let payload = &entry["payload"];
        match str_at(entry, "type") {
            "session_meta" => self.meta(payload, &at, known),
            "turn_context" => {
                self.model = str_at(payload, "model").into();
                let id = str_at(payload, "turn_id");
                if !id.is_empty() {
                    self.enter(id, &at);
                }
                if let Some(turn) = self
                    .session
                    .turns
                    .last_mut()
                    .filter(|t| t.status.is_empty())
                {
                    turn.model.clone_from(&self.model);
                }
            }
            "token_usage_record" => self.request(payload),
            "event_msg" => self.event(payload, &at, line),
            "response_item" if entry["ordinal"].as_i64().is_none_or(|n| n >= self.own_from) => {
                self.item(payload, &at, line);
            }
            _ => {}
        }
    }

    fn meta(&mut self, payload: &Value, at: &str, known: &Known) {
        // A fork repeats its parent's header after its own.
        if !self.session.id.is_empty() {
            return;
        }
        let id = str_at(payload, "id");
        self.session.id = id.into();
        self.session.cwd = str_at(payload, "cwd").into();
        self.session.version = str_at(payload, "cli_version").into();
        self.created = time(str_at(payload, "timestamp")).unwrap_or_else(|| at.into());
        self.forked = !payload["forked_from_id"].is_null();
        self.own_from = payload["subagent_history_start_ordinal"]
            .as_i64()
            .unwrap_or(0);
        let source = &payload["source"];
        let spawn = &source["subagent"]["thread_spawn"];
        let parent = [&spawn["parent_thread_id"], &payload["parent_thread_id"]]
            .into_iter()
            .find_map(Value::as_str)
            .filter(|p| !p.is_empty() && *p != id);
        if let Some(parent) = parent {
            self.session.parent = Some(parent.into());
            self.session.depth = spawn["depth"].as_u64().unwrap_or(1) as usize;
            self.session.root = payload["session_id"]
                .as_str()
                .filter(|root| !root.is_empty() && *root != id)
                .map(str::to_owned);
            self.session.title = str_at(spawn, "agent_nickname").into();
        }
        let originator = str_at(payload, "originator").to_lowercase();
        self.t3 = originator
            .replace([' ', '-', '_'], "")
            .starts_with("t3code")
            || known.session(id)
            || parent.is_some_and(|p| known.session(p))
            || self
                .session
                .root
                .as_deref()
                .is_some_and(|r| known.session(r));
    }

    /// The turn a record belongs to, started if it is new.
    fn enter(&mut self, id: &str, at: &str) {
        if self.forked {
            // Turns made before this session existed are the parent's, whatever time they were copied.
            self.inherited = made(id).is_some_and(|m| m < self.created);
        }
        if self.inherited || self.session.turns.iter().rev().take(8).any(|t| t.id == id) {
            return;
        }
        let model = self.model.clone();
        self.session.begin(id.into(), at).model = model;
    }

    fn draft(&mut self) -> Option<&mut Draft> {
        if self.inherited {
            return None;
        }
        let id = self.session.turns.last()?.id.clone();
        Some(self.drafts.entry(id).or_default())
    }

    fn request(&mut self, payload: &Value) {
        // A shared rollout can carry a sub-agent's requests, which its own file reports.
        if self.inherited || str_at(payload, "thread_id") != self.session.id {
            return;
        }
        let Some(tokens) = usage(&payload["usage"]) else {
            return;
        };
        let turn_id = str_at(payload, "turn_id");
        let Some(turn) = self
            .session
            .turns
            .iter_mut()
            .rev()
            .find(|t| t.id == turn_id)
        else {
            return;
        };
        let draft = self.drafts.entry(turn_id.into()).or_default();
        if draft.records == 0 {
            // These name each request exactly, so they replace the running totals read so far.
            turn.usage.clear();
        }
        draft.records += 1;
        turn.usage
            .insert(str_at(payload, "response_id").into(), tokens);
    }

    fn event(&mut self, payload: &Value, at: &str, line: usize) {
        let kind = str_at(payload, "type");
        match kind {
            "task_started" | "turn_started" => {
                let id = str_at(payload, "turn_id");
                if !id.is_empty() {
                    self.enter(id, at);
                }
            }
            "task_complete" | "turn_complete" | "turn_aborted" => {
                let id = str_at(payload, "turn_id");
                if let Some(turn) = self.session.turns.last_mut()
                    && !self.inherited
                    && (id.is_empty() || id == turn.id)
                {
                    turn.touch(at);
                    turn.status = if kind == "turn_aborted" {
                        "interrupted"
                    } else if !payload["error"].is_null() || turn.status == "failed" {
                        "failed"
                    } else {
                        "completed"
                    };
                }
            }
            "user_message" => {
                self.ensure_turn(at, line);
                let id = format!("{}:{line}", self.session.id);
                let body = str_at(payload, "message").to_string();
                if let Some(draft) = self.draft() {
                    draft.event_prompts.push(Text {
                        id,
                        at: at.into(),
                        body,
                    });
                }
            }
            "item_completed" => {
                let turn_id = str_at(payload, "turn_id");
                if !turn_id.is_empty() {
                    self.enter(turn_id, at);
                }
                self.completed(payload, at);
            }
            "token_count" => {
                let info = &payload["info"];
                let Some(total) = usage(&info["total_token_usage"]) else {
                    return;
                };
                // The same total is logged again when only the rate limits changed.
                if self.last_total.replace(total) == Some(total) || self.inherited {
                    return;
                }
                let Some(last) = usage(&info["last_token_usage"]) else {
                    return;
                };
                let Some(turn) = self.session.turns.last_mut() else {
                    return;
                };
                if self.drafts.get(&turn.id).is_none_or(|d| d.records == 0) {
                    turn.usage.insert(format!("count:{line:09}"), last);
                }
            }
            "error" => {
                if let Some(turn) = self.session.turns.last_mut().filter(|_| !self.inherited) {
                    turn.touch(at);
                    turn.status = "failed";
                }
            }
            _ => {}
        }
    }

    /// The oldest files have no turn ids; there a prompt starts one.
    fn ensure_turn(&mut self, at: &str, line: usize) {
        let named = self
            .session
            .turns
            .last()
            .is_some_and(|t| !t.id.contains(":line:"));
        if !named && !self.inherited {
            self.session.close("completed");
            let id = format!("{}:line:{line}", self.session.id);
            let model = self.model.clone();
            self.session.begin(id, at).model = model;
        }
    }

    fn completed(&mut self, payload: &Value, at: &str) {
        let item = &payload["item"];
        let started = payload["started_at_ms"].as_i64().and_then(time_ms);
        let ended = payload["completed_at_ms"].as_i64().and_then(time_ms);
        let tool = |name: &str, input: Value, output: Value| Tool {
            id: format!("{}:{}", str_at(payload, "thread_id"), str_at(item, "id")),
            name: name.into(),
            at: started.clone().unwrap_or_else(|| at.into()),
            ended: ended.clone().unwrap_or_else(|| at.into()),
            status: status(item),
            exit_code: item["exit_code"].as_i64(),
            input,
            output,
        };
        let made = match str_at(item, "type") {
            "UserMessage" => {
                let text = Text {
                    id: format!("{}:{}", self.session.id, str_at(item, "id")),
                    at: at.into(),
                    body: texts(&item["content"]),
                };
                if let Some(draft) = self.draft() {
                    draft.event_prompts.push(text);
                }
                return;
            }
            "CommandExecution" => tool(
                "command_execution",
                json!({"command":item["command"],"cwd":item["cwd"]}),
                item["aggregated_output"].clone(),
            ),
            "McpToolCall" => tool(
                str_at(item, "tool"),
                json!({"server":item["server"],"arguments":item["arguments"]}),
                if item["result"].is_null() {
                    item["error"].clone()
                } else {
                    json!(texts(&item["result"]["content"]))
                },
            ),
            "FileChange" => tool("file_change", item["changes"].clone(), Value::Null),
            "WebSearch" => tool("web_search", item["query"].clone(), Value::Null),
            "Extension" => tool(str_at(item, "kind"), item["query"].clone(), Value::Null),
            "ImageView" => tool("image_view", item["path"].clone(), Value::Null),
            _ => return,
        };
        if let Some(draft) = self.draft() {
            draft.event_tools.push(made);
        }
    }

    fn item(&mut self, payload: &Value, at: &str, line: usize) {
        let turn_id = str_at(
            &payload["internal_chat_message_metadata_passthrough"],
            "turn_id",
        );
        if !turn_id.is_empty() {
            self.enter(turn_id, at);
        }
        if self.inherited {
            return;
        }
        let session = self.session.id.clone();
        match str_at(payload, "type") {
            "message" => {
                let body = texts(&payload["content"]);
                let id = match str_at(payload, "id") {
                    "" => format!("{session}:{line}"),
                    id => format!("{session}:{id}"),
                };
                let text = Text {
                    id,
                    at: at.into(),
                    body,
                };
                match str_at(payload, "role") {
                    "user" if !injected(payload, &text.body) => {
                        if let Some(draft) = self.draft() {
                            draft.item_prompts.push(text);
                        }
                    }
                    "assistant" if !text.body.trim().is_empty() => {
                        if let Some(turn) = self.session.turns.last_mut() {
                            turn.touch(at);
                            turn.answers.push(text);
                        }
                    }
                    _ => {}
                }
            }
            "function_call" | "custom_tool_call" | "local_shell_call" => {
                let raw = payload["arguments"].as_str().or(payload["input"].as_str());
                let input = match raw {
                    Some(text) => serde_json::from_str(text).unwrap_or_else(|_| json!(text)),
                    None => payload["action"].clone(),
                };
                let name = match str_at(payload, "name") {
                    "" => "local_shell",
                    name => name,
                };
                let tool = Tool {
                    id: format!("{session}:{}", str_at(payload, "call_id")),
                    name: name.into(),
                    at: at.into(),
                    input,
                    ..Default::default()
                };
                if let Some(turn) = self.session.turns.last_mut() {
                    turn.touch(at);
                }
                if let Some(draft) = self.draft() {
                    draft.item_tools.push(tool);
                }
            }
            "function_call_output" | "custom_tool_call_output" => {
                let id = format!("{session}:{}", str_at(payload, "call_id"));
                let mut output = match &payload["output"] {
                    Value::String(text) => json!(text),
                    blocks @ Value::Array(_) => json!(texts(blocks)),
                    other => json!(texts(&other["content"])),
                };
                // Older shells wrap their output with the exit code.
                let wrapped = output
                    .as_str()
                    .filter(|t| t.starts_with('{'))
                    .and_then(|t| serde_json::from_str::<Value>(t).ok())
                    .filter(|v| v["metadata"]["exit_code"].is_i64());
                let mut exit_code = output.as_str().and_then(|t| {
                    let (_, rest) = t.split_once("Process exited with code ")?;
                    rest.lines().next()?.trim().parse().ok()
                });
                if let Some(wrapped) = wrapped {
                    exit_code = wrapped["metadata"]["exit_code"].as_i64();
                    output = wrapped["output"].clone();
                }
                if let Some(turn) = self.session.turns.last_mut() {
                    turn.touch(at);
                }
                let tool = self
                    .draft()
                    .and_then(|d| d.item_tools.iter_mut().rev().find(|t| t.id == id));
                if let Some(tool) = tool {
                    tool.ended = at.into();
                    tool.exit_code = exit_code;
                    tool.status = if exit_code.is_some_and(|c| c != 0) {
                        "failed"
                    } else {
                        "completed"
                    };
                    tool.output = output;
                }
            }
            _ => {}
        }
    }
}
