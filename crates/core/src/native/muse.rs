//! Muse: `~/.local/share/muse/sessions/<y>/<m>/<d>/<session>/session.jsonl`, with sub-agents in `subagent/<id>/`.
use super::{Known, Session, Text, Tool, Usage, lines, str_at, time_ms};
use anyhow::Result;
use serde_json::{Value, json};
use std::{collections::HashMap, path::Path};

pub(super) fn read(path: &Path, known: &Known) -> Result<Option<Vec<Session>>> {
    let names: Vec<_> = path
        .ancestors()
        .skip(1)
        .filter_map(|p| p.file_name()?.to_str())
        .collect();
    let id = names.first().copied().unwrap_or("");
    let parent = (names.get(1) == Some(&"subagent"))
        .then(|| names.get(2).copied())
        .flatten();
    if known.session(id) || parent.is_some_and(|p| known.session(p)) {
        return Ok(None);
    }
    let mut state = State {
        session: Session {
            id: id.into(),
            parent: parent.map(str::to_owned),
            depth: usize::from(parent.is_some()),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut number = 0usize;
    lines(path, |line| {
        number += 1;
        if let Ok(entry) = serde_json::from_slice::<Value>(line) {
            state.record(&entry, number, 0);
        }
        !state.t3
    })?;
    if state.t3 {
        return Ok(None);
    }
    for turn in &mut state.session.turns {
        // The full prompt includes injected context; it is used only when the clean one was not logged.
        if turn.prompts.is_empty()
            && let Some(prompt) = state.raw_prompts.remove(&turn.id)
        {
            turn.prompts.push(prompt);
        }
    }
    Ok(Some(vec![state.session]))
}

#[derive(Default)]
struct State {
    session: Session,
    t3: bool,
    model: String,
    raw_prompts: HashMap<String, Text>,
}

impl State {
    fn record(&mut self, entry: &Value, line: usize, part: usize) {
        // Several records can be saved as one line, each as JSON text.
        for (index, child) in entry["children"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            if let Some(child) = child["record_json"]
                .as_str()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            {
                self.record(&child, line, part * 1000 + index + 1);
            }
        }
        let Some(at) = entry["recorded_at"]
            .as_i64()
            .and_then(|t| time_ms(t / 1000))
        else {
            return;
        };
        let payload = &entry["payload"];
        if str_at(&payload["record"], "client_info_name").starts_with("t3")
            || str_at(payload, "client_info_name").starts_with("t3")
        {
            self.t3 = true;
        }
        if payload["kind"] == "metadata" {
            let record = &payload["record"];
            self.session.cwd = str_at(record, "workspace_root").into();
            self.model = str_at(record, "model_id").into();
            return;
        }
        if payload["kind"] != "run" {
            return;
        }
        let run = str_at(payload, "run_id");
        let event = &payload["event"];
        let id = format!("{}:{line}:{part}", self.session.id);
        let kind = str_at(event, "kind");
        if kind == "started" && !self.session.turns.iter().any(|t| t.id == run) {
            self.session.begin(run.into(), &at).model = self.model.clone();
            let body = str_at(event, "prompt");
            if !body.is_empty() {
                self.raw_prompts.insert(
                    run.into(),
                    Text {
                        id,
                        at,
                        body: body.into(),
                    },
                );
            }
            return;
        }
        let session = &self.session.id;
        let Some(turn) = self.session.turns.iter_mut().rfind(|t| t.id == run) else {
            return;
        };
        turn.touch(&at);
        match kind {
            "user_prompt_display" => turn.prompts.push(Text {
                id,
                at,
                body: str_at(event, "prompt").into(),
            }),
            "assistant_message_committed" if !str_at(event, "text").trim().is_empty() => {
                turn.answers.push(Text {
                    id,
                    at,
                    body: str_at(event, "text").into(),
                });
            }
            "assistant_tool_calls_committed" => {
                for call in event["tool_calls"].as_array().into_iter().flatten() {
                    let args = str_at(call, "args");
                    turn.tools.push(Tool {
                        id: format!("{session}:{}", str_at(call, "call_id")),
                        name: str_at(call, "name").into(),
                        at: at.clone(),
                        input: serde_json::from_str(args).unwrap_or_else(|_| json!(args)),
                        ..Default::default()
                    });
                }
            }
            "tool_result_batch_committed" => {
                for result in event["results"].as_array().into_iter().flatten() {
                    let id = format!("{session}:{}", str_at(result, "tool_call_id"));
                    if let Some(tool) = turn.tools.iter_mut().find(|t| t.id == id) {
                        tool.ended.clone_from(&at);
                        tool.status = if result["is_error"] == true {
                            "failed"
                        } else {
                            "completed"
                        };
                        tool.output = json!(str_at(result, "text"));
                    }
                }
            }
            "model_completed" => {
                let usage = &event["usage"];
                let n = |key: &str| usage[key].as_i64().unwrap_or(0);
                let model = str_at(event, "model");
                if !model.is_empty() {
                    turn.model = model.into();
                }
                if usage["input_tokens"].is_i64() {
                    let key = match str_at(payload, "source_run_record_id") {
                        "" => id,
                        key => key.into(),
                    };
                    turn.usage.insert(
                        key,
                        Usage {
                            input: n("input_tokens"),
                            cached: n("cache_read_tokens"),
                            written: n("cache_write_tokens"),
                            output: n("output_tokens"),
                            reasoning: n("reasoning_tokens"),
                        },
                    );
                }
            }
            "terminal" => {
                turn.status = match str_at(event, "terminal") {
                    "completed" => "completed",
                    "failed" | "error" => "failed",
                    _ => "interrupted",
                };
            }
            _ => {}
        }
    }
}
