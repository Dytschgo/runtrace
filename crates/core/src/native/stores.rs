//! CLIs that keep all sessions in one database: OpenCode (`opencode.db`) and Crush (`crush.db` in each project).
use super::{Known, Session, Text, Tool, Usage, sqlite, str_at, time_ms};
use anyhow::Result;
use serde_json::{Value, json};
use std::path::Path;

/// Only these tables are read. The same file holds sign-in tokens in others.
pub(super) fn opencode(path: &Path, known: &Known) -> Result<Option<Vec<Session>>> {
    let db = sqlite::open(path)?;
    if !sqlite::has_table(&db, "session")? || !sqlite::has_table(&db, "part")? {
        return Ok(Some(vec![]));
    }
    let mut sessions = vec![];
    let mut stmt =
        db.prepare("SELECT id,parent_id,directory,title,version FROM session ORDER BY id")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let text = |i: usize| {
            row.get::<_, Option<String>>(i)
                .map(Option::unwrap_or_default)
        };
        let session = Session {
            id: text(0)?,
            parent: Some(text(1)?).filter(|p| !p.is_empty()),
            depth: usize::from(!text(1)?.is_empty()),
            cwd: text(2)?,
            title: text(3)?,
            version: text(4)?,
            ..Default::default()
        };
        if !known.session(&session.id)
            && !session.parent.as_deref().is_some_and(|p| known.session(p))
        {
            sessions.push(session);
        }
    }
    let mut messages = db.prepare(
        "SELECT id,data,time_created FROM message WHERE session_id=? ORDER BY time_created,id",
    )?;
    let mut parts = db.prepare("SELECT id,data FROM part WHERE message_id=? ORDER BY id")?;
    for session in &mut sessions {
        let mut rows = messages.query([&session.id])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let data: Value = serde_json::from_str(&row.get::<_, String>(1)?).unwrap_or_default();
            let Some(at) = time_ms(row.get(2)?) else {
                continue;
            };
            let pieces = parts
                .query_map([&id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            opencode_message(session, &id, &data, at, pieces);
        }
    }
    Ok(Some(sessions))
}

fn opencode_message(
    session: &mut Session,
    id: &str,
    data: &Value,
    at: String,
    parts: Vec<(String, String)>,
) {
    let user = data["role"] == "user";
    if user || session.turns.is_empty() {
        session.begin(id.into(), &at);
    }
    let turn = session.turns.last_mut().expect("a turn was just added");
    for (part_id, raw) in parts {
        let part: Value = serde_json::from_str(&raw).unwrap_or_default();
        match str_at(&part, "type") {
            "text" if part["synthetic"] != true && !str_at(&part, "text").trim().is_empty() => {
                let text = Text {
                    id: part_id,
                    at: part["time"]["start"]
                        .as_i64()
                        .and_then(time_ms)
                        .unwrap_or_else(|| at.clone()),
                    body: str_at(&part, "text").into(),
                };
                if user {
                    turn.prompts.push(text);
                } else {
                    turn.answers.push(text);
                }
            }
            "tool" => {
                let state = &part["state"];
                let moment = |key: &str| state["time"][key].as_i64().and_then(time_ms);
                turn.tools.push(Tool {
                    id: part_id,
                    name: str_at(&part, "tool").into(),
                    at: moment("start").unwrap_or_else(|| at.clone()),
                    ended: moment("end").unwrap_or_default(),
                    status: match str_at(state, "status") {
                        "completed" => "completed",
                        "error" => "failed",
                        _ => "",
                    },
                    exit_code: state["metadata"]["exit"].as_i64(),
                    input: state["input"].clone(),
                    output: if state["output"].is_null() {
                        state["error"].clone()
                    } else {
                        state["output"].clone()
                    },
                });
            }
            _ => {}
        }
    }
    if user {
        return;
    }
    turn.model = str_at(data, "modelID").into();
    let ended = data["time"]["completed"].as_i64().and_then(time_ms);
    if let Some(ended) = &ended {
        turn.touch(ended);
    }
    turn.status = match (str_at(&data["error"], "name"), str_at(data, "finish")) {
        ("MessageAbortedError", _) => "interrupted",
        ("", "tool-calls") => "",
        ("", _) if ended.is_none() => "",
        ("", _) => "completed",
        _ => "failed",
    };
    let tokens = &data["tokens"];
    let n = |value: &Value| value.as_i64().unwrap_or(0);
    if tokens["input"].is_i64() && ended.is_some() {
        let (cached, written) = (n(&tokens["cache"]["read"]), n(&tokens["cache"]["write"]));
        // Cache use and thinking are both counted beside input and output.
        turn.usage.insert(
            id.into(),
            Usage {
                input: n(&tokens["input"]) + cached + written,
                cached,
                written,
                output: n(&tokens["output"]) + n(&tokens["reasoning"]),
                reasoning: n(&tokens["reasoning"]),
            },
        );
    }
}

/// Crush saves only the size of its last request, not what a turn used, so usage is left as unavailable.
pub(super) fn crush(path: &Path, known: &Known) -> Result<Option<Vec<Session>>> {
    let db = sqlite::open(path)?;
    if !sqlite::has_table(&db, "messages")? {
        return Ok(Some(vec![]));
    }
    // <project>/.crush/crush.db
    let cwd = path.ancestors().nth(2).unwrap_or(path).to_string_lossy();
    let mut sessions = db
        .prepare("SELECT id,parent_session_id,title FROM sessions ORDER BY id")?
        .query_map([], |r| {
            let parent = r.get::<_, Option<String>>(1)?.filter(|p| !p.is_empty());
            Ok(Session {
                id: r.get(0)?,
                depth: usize::from(parent.is_some()),
                parent,
                title: r.get(2)?,
                cwd: cwd.to_string(),
                ..Default::default()
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    sessions.retain(|s| !known.session(&s.id));
    let mut messages = db.prepare(
        "SELECT id,role,parts,model,created_at,coalesce(finished_at,updated_at) FROM messages
         WHERE session_id=? ORDER BY created_at,rowid",
    )?;
    // Older versions stored seconds, newer ones milliseconds.
    let moment = |n: i64| time_ms(if n < 100_000_000_000 { n * 1000 } else { n });
    for session in &mut sessions {
        let mut rows = messages.query([&session.id])?;
        while let Some(row) = rows.next()? {
            let (id, role): (String, String) = (row.get(0)?, row.get(1)?);
            let parts: Value = serde_json::from_str(&row.get::<_, String>(2)?).unwrap_or_default();
            let model: Option<String> = row.get(3)?;
            let (Some(at), ended) = (moment(row.get(4)?), row.get::<_, Option<i64>>(5)?) else {
                continue;
            };
            let ended = ended.and_then(moment).unwrap_or_else(|| at.clone());
            crush_message(session, &id, &role, &parts, model, at, ended);
        }
    }
    Ok(Some(sessions))
}

fn crush_message(
    session: &mut Session,
    id: &str,
    role: &str,
    parts: &Value,
    model: Option<String>,
    at: String,
    ended: String,
) {
    if role == "user" || session.turns.is_empty() {
        session.begin(id.into(), &at);
    }
    let turn = session.turns.last_mut().expect("a turn was just added");
    turn.touch(&ended);
    if role == "assistant"
        && let Some(model) = model
    {
        turn.model = model;
    }
    for (index, part) in parts.as_array().into_iter().flatten().enumerate() {
        let data = &part["data"];
        match str_at(part, "type") {
            "text" if data["hidden"] != true && !str_at(data, "text").trim().is_empty() => {
                let text = Text {
                    id: format!("{id}:{index}"),
                    at: at.clone(),
                    body: str_at(data, "text").into(),
                };
                match role {
                    "user" => turn.prompts.push(text),
                    "assistant" => turn.answers.push(text),
                    _ => {}
                }
            }
            "tool_call" => {
                let input = str_at(data, "input");
                turn.tools.push(Tool {
                    id: format!("{}:{}", session.id, str_at(data, "id")),
                    name: str_at(data, "name").into(),
                    at: at.clone(),
                    input: serde_json::from_str(input).unwrap_or_else(|_| json!(input)),
                    ..Default::default()
                });
            }
            "tool_result" => {
                let call = format!("{}:{}", session.id, str_at(data, "tool_call_id"));
                if let Some(tool) = turn.tools.iter_mut().find(|t| t.id == call) {
                    tool.ended.clone_from(&at);
                    tool.status = if data["is_error"] == true {
                        "failed"
                    } else {
                        "completed"
                    };
                    tool.output = data["content"].clone();
                }
            }
            "finish" => {
                turn.status = match str_at(data, "reason") {
                    "tool_use" => "",
                    "canceled" => "interrupted",
                    "error" | "content_filter" => "failed",
                    _ => "completed",
                };
            }
            _ => {}
        }
    }
}
