//! Cursor's agent: `~/.cursor/projects/<folder>/sdk-agent-store/<hash>/index.db` lists runs with times and tokens. The text
//! is in `agent-transcripts/<agent>/<agent>.jsonl`, which has no times of its own.
use super::{Known, Session, Text, Tool, Usage, lines, sqlite, str_at, time};
use anyhow::Result;
use serde_json::Value;
use std::path::Path;

pub(super) fn read(path: &Path, known: &Known) -> Result<Option<Vec<Session>>> {
    let db = sqlite::open(path)?;
    if !sqlite::has_table(&db, "runs")? {
        return Ok(Some(vec![]));
    }
    // The other columns include a key for encrypted content, so only these are ever read.
    let mut stmt = db.prepare(
        "SELECT r.agent_id,r.run_id,r.status,r.model,r.usage_json,coalesce(r.started_at,r.created_at),
           coalesce(r.finished_at,r.cancelled_at),a.workspace_ref
         FROM runs r LEFT JOIN agents a ON a.agent_id=r.agent_id ORDER BY r.agent_id,r.turn_number",
    )?;
    let mut rows = stmt.query([])?;
    let mut sessions: Vec<Session> = vec![];
    let mut left_to_t3 = false;
    while let Some(row) = rows.next()? {
        let agent: String = row.get(0)?;
        if known.session(&agent) {
            left_to_t3 = true;
            continue;
        }
        if sessions.last().is_none_or(|s| s.id != agent) {
            sessions.push(Session {
                id: agent,
                cwd: row.get::<_, Option<String>>(7)?.unwrap_or_default(),
                ..Default::default()
            });
        }
        let session = sessions.last_mut().expect("just added");
        let run: String = row.get(1)?;
        let Some(started) = time(&row.get::<_, Option<String>>(5)?.unwrap_or_default()) else {
            continue;
        };
        let turn = session.begin(run.clone(), &started);
        turn.model = row.get::<_, Option<String>>(3)?.unwrap_or_default();
        if let Some(ended) = row.get::<_, Option<String>>(6)?.as_deref().and_then(time) {
            turn.touch(&ended);
        }
        let status: Option<String> = row.get(2)?;
        turn.status = match status.unwrap_or_default().as_str() {
            "FINISHED" => "completed",
            "ERROR" => "failed",
            "CANCELLED" => "interrupted",
            _ => "",
        };
        let usage: Value = row
            .get::<_, Option<String>>(4)?
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        let n = |key: &str| usage[key].as_i64().unwrap_or(0);
        if usage["inputTokens"].is_i64() {
            turn.usage.insert(
                run,
                Usage {
                    input: n("inputTokens"),
                    cached: n("cacheReadTokens"),
                    written: n("cacheWriteTokens"),
                    output: n("outputTokens"),
                    reasoning: n("reasoningTokens"),
                },
            );
        }
    }
    let project = path.ancestors().nth(3).unwrap_or(path);
    for session in &mut sessions {
        let file = project
            .join("agent-transcripts")
            .join(&session.id)
            .join(format!("{}.jsonl", session.id));
        if file.exists() {
            transcript(session, &file)?;
        }
    }
    Ok(if sessions.is_empty() && left_to_t3 {
        None
    } else {
        Some(sessions)
    })
}

/// Prompts and runs are both in order, so the nth prompt belongs to the nth run.
fn transcript(session: &mut Session, file: &Path) -> Result<()> {
    let (mut run, mut number) = (None::<usize>, 0usize);
    lines(file, |line| {
        number += 1;
        let Ok(entry) = serde_json::from_slice::<Value>(line) else {
            return true;
        };
        let user = str_at(&entry, "role") == "user";
        for (index, block) in entry["message"]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            let id = format!("{}:{number}:{index}", session.id);
            let text = str_at(block, "text");
            if user {
                if text.trim_start().starts_with("<available_subagent_types>") {
                    continue;
                }
                let next = run.map_or(0, |r| r + 1);
                run = Some(next);
                let body = text
                    .split_once("<user_query>")
                    .and_then(|(_, rest)| rest.split_once("</user_query>"))
                    .map_or(text, |(query, _)| query)
                    .trim();
                if let Some(turn) = session.turns.get_mut(next) {
                    turn.prompts.push(Text {
                        id,
                        at: turn.started.clone(),
                        body: body.into(),
                    });
                }
            } else if let Some(turn) = run.and_then(|r| session.turns.get_mut(r)) {
                if str_at(block, "type") == "tool_use" {
                    turn.tools.push(Tool {
                        id,
                        name: str_at(block, "name").into(),
                        at: turn.started.clone(),
                        // Neither a result nor an end is recorded.
                        status: "unknown",
                        input: block["input"].clone(),
                        ..Default::default()
                    });
                } else if !text.trim().is_empty() {
                    turn.answers.push(Text {
                        id,
                        at: turn.ended.clone(),
                        body: text.into(),
                    });
                }
            }
        }
        true
    })
}
