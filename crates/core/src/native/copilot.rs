//! GitHub Copilot CLI: `~/.copilot/session-state/<session>/events.jsonl`. It does not save tokens per request, so usage is
//! left as unavailable.
use super::{Known, Session, Text, Tool, lines, str_at, time};
use anyhow::Result;
use serde_json::{Value, json};
use std::path::Path;

pub(super) fn read(path: &Path, known: &Known) -> Result<Option<Vec<Session>>> {
    let folder = path.parent().and_then(Path::file_name);
    let mut session = Session {
        id: folder.and_then(|n| n.to_str()).unwrap_or("").into(),
        ..Default::default()
    };
    if known.session(&session.id) {
        return Ok(None);
    }
    let mut model = String::new();
    lines(path, |line| {
        if let Ok(entry) = serde_json::from_slice::<Value>(line) {
            record(&mut session, &entry, &mut model);
        }
        true
    })?;
    Ok(Some(vec![session]))
}

fn record(session: &mut Session, entry: &Value, model: &mut String) {
    let Some(at) = time(str_at(entry, "timestamp")) else {
        return;
    };
    let data = &entry["data"];
    let id = format!("{}:{}", session.id, str_at(entry, "id"));
    let kind = str_at(entry, "type");
    match kind {
        "session.start" => {
            session.version = str_at(data, "copilotVersion").into();
            session.cwd = str_at(&data["context"], "cwd").into();
            *model = str_at(data, "selectedModel").into();
            return;
        }
        "session.model_change" => {
            *model = str_at(data, "newModel").into();
            return;
        }
        "user.message" => {
            // Messages with a source were written by the program or a sub-agent's parent.
            let source = str_at(data, "source");
            if !entry["agentId"].is_null() || !(source.is_empty() || source == "user") {
                return;
            }
            let turn = session.begin(id.clone(), &at);
            turn.model.clone_from(model);
            turn.prompts.push(Text {
                id,
                at,
                body: str_at(data, "content").into(),
            });
            return;
        }
        _ => {}
    }
    let name = session.id.clone();
    let Some(turn) = session.turns.last_mut() else {
        return;
    };
    match kind {
        "assistant.message" => {
            turn.touch(&at);
            if let Some(model) = data["model"].as_str() {
                turn.model = model.into();
            }
            if !str_at(data, "content").trim().is_empty() {
                turn.answers.push(Text {
                    id,
                    at,
                    body: str_at(data, "content").into(),
                });
            }
            let calls = data["toolRequests"]
                .as_array()
                .is_some_and(|c| !c.is_empty());
            turn.status = if calls { "" } else { "completed" };
        }
        "tool.execution_start" => {
            turn.touch(&at);
            turn.tools.push(Tool {
                id: format!("{name}:{}", str_at(data, "toolCallId")),
                name: str_at(data, "toolName").into(),
                at,
                input: data["arguments"].clone(),
                ..Default::default()
            });
        }
        "tool.execution_complete" => {
            turn.touch(&at);
            let id = format!("{name}:{}", str_at(data, "toolCallId"));
            if let Some(tool) = turn.tools.iter_mut().find(|t| t.id == id) {
                tool.ended = at;
                let ok = data["success"] == true;
                tool.status = if ok { "completed" } else { "failed" };
                tool.output = json!(if ok {
                    str_at(&data["result"], "content")
                } else {
                    str_at(&data["error"], "message")
                });
            }
        }
        "abort" => {
            turn.touch(&at);
            turn.status = "interrupted";
        }
        "session.error" => {
            turn.touch(&at);
            turn.status = "failed";
        }
        _ => {}
    }
}
