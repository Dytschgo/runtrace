//! Two runs side by side: tokens, cost, time and tool calls of each, and how the second differs from the first.
//! A run here is one whole conversation, which for `codex exec` or `claude -p` is one task.
use crate::{
    analytics::{DRIVER, Filter, thread_total},
    cold::{self, RecordScope},
    file_reads,
    storage::{Store, clock, retention_cutoff_at},
};
use anyhow::{Result, ensure};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

pub(crate) const OPERATION: &str = "compare/threads";
/// Tool calls whose text is read at a time. One call can hold a large output.
const TEXT_BATCH: usize = 2_000;
/// The command comes first in a stored call, so the output behind it is not needed.
const COMMAND_CHARACTERS: u32 = 65_536;
/// Where the text starts in a stored record. Finding it is much faster than parsing records with large outputs.
const CONTENT: &str = r#""content_redacted":"#;

/// A comparison that cannot be made, with the HTTP status and code to answer.
#[derive(Debug)]
pub(crate) struct Refused {
    pub status: u16,
    pub code: &'static str,
    message: String,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for Refused {}

pub(crate) fn validate(name: &str, f: &Filter) -> Result<()> {
    if name != OPERATION {
        ensure!(
            f.other.is_none() && f.other_instance.is_none(),
            "other is only supported when comparing two runs"
        );
        return Ok(());
    }
    let given = |id: &Option<String>| id.as_deref().is_some_and(|id| !id.is_empty());
    ensure!(
        given(&f.id) && given(&f.other),
        "id and other must name the two runs to compare"
    );
    ensure!(
        [
            &f.project,
            &f.model,
            &f.provider,
            &f.harness,
            &f.status,
            &f.since,
            &f.until
        ]
        .iter()
        .all(|filter| filter.is_none()),
        "A comparison covers two whole runs, so it takes no other filters"
    );
    Ok(())
}

pub(crate) fn threads(s: &Store, f: &Filter) -> Result<Value> {
    let ready = s.analytics_ready();
    let cutoff = retention_cutoff_at(clock(), s.content_retention_days).timestamp_micros();
    let _snapshot = cold::read_selected(
        s,
        &["records"],
        &RecordScope {
            needs_cost_evidence: !ready,
            materialized: ready,
            content_cutoff: Some(cutoff),
            ..RecordScope::default()
        },
    )?;
    let first = run(s, f.id.as_deref(), f.instance.as_deref(), cutoff)?;
    let second = run(s, f.other.as_deref(), f.other_instance.as_deref(), cutoff)?;
    Ok(json!({
        "change": change(&first, &second),
        "tools": tools(&first, &second),
        "data": [first, second],
        "currency": "USD",
        "capture_quality": "partial",
        "null_semantics": "null means unavailable, never zero",
        "notes": [
            "change is the second run minus the first, and null when either run is not fully recorded",
            "uncached_input_tokens is input minus cached input, and includes cache writes",
            "file_reads is estimated from shell commands for agents without a read tool, such as Codex",
            "tokens and cost of separate sub-agent conversations are not included",
            "a difference does not show what caused it; runs of the same task also vary on their own"
        ]
    }))
}

fn run(s: &Store, id: Option<&str>, instance: Option<&str>, cutoff: i64) -> Result<Value> {
    let id = id.unwrap_or_default();
    // DuckDB uses the thread index only when the scan has one predicate.
    let source = if s.analytics_ready() {
        "(SELECT * FROM records WHERE thread_id=? OFFSET 0)"
    } else {
        "(SELECT * FROM records WHERE thread_id=?)"
    };
    let found = s.rows(
        &format!(
            "SELECT json_object('instance_id',instance_id,'project_id',project_id,
               'title',json_extract_string(preview_doc,'$.title'),'started_at',occurred_at)::VARCHAR
             FROM {source} WHERE kind='thread' AND source_id=? AND (? IS NULL OR instance_id=?)"
        ),
        &[&id, &id, &instance, &instance],
    )?;
    let refuse = |status, code, message: &str| Refused {
        status,
        code,
        message: format!("{message}: {id}"),
    };
    let thread = match found.as_slice() {
        [thread] => thread,
        [] => return Err(refuse(404, "run_not_found", "No run with this id is stored").into()),
        _ => {
            return Err(refuse(
                400,
                "ambiguous_run",
                "Several computers have a run with this id, so name the computer too",
            )
            .into());
        }
    };
    let instance = thread["instance_id"].as_str().unwrap_or_default();
    let args: [&dyn duckdb::ToSql; 2] = [&id, &instance];
    let usage = s
        .rows(
            &format!(
                "WITH turns AS (SELECT * FROM {source} WHERE instance_id=? AND kind='model_turn'
                   AND capture_source IS DISTINCT FROM 'session_logs')
                 SELECT json_object('turns',count(*),
                   'turns_with_usage',count(*) FILTER(WHERE usage_status='complete'
                     AND input_tokens IS NOT NULL AND cached_input_tokens IS NOT NULL AND output_tokens IS NOT NULL),
                   'timed_turns',count(elapsed_ms),
                   'input_tokens',sum(input_tokens),'cached_input_tokens',sum(cached_input_tokens),
                   'uncached_input_tokens',sum(greatest(input_tokens-cached_input_tokens,0)),
                   'cache_write_tokens',sum(cache_write_tokens),'output_tokens',sum(output_tokens),
                   'reasoning_tokens',sum(reasoning_tokens),'working_ms',sum(elapsed_ms),
                   'harness',mode({DRIVER}),
                   'models',coalesce(list_sort(list_distinct(list(coalesce(nullif(resolved_model,''),model)))),[]))::VARCHAR
                 FROM turns"
            ),
            &args,
        )?
        .pop()
        .unwrap_or_default();
    let calls = s.rows(
        &format!(
            "SELECT json_object('name',coalesce(tool_name,'Tool not recorded'),'calls',count(*),
               'failed',count(*) FILTER(WHERE status='failed'))::VARCHAR
             FROM {source} WHERE instance_id=? AND kind='tool'
             GROUP BY coalesce(tool_name,'Tool not recorded') ORDER BY count(*) DESC,1"
        ),
        &args,
    )?;
    let agents = s.rows(
        &format!("SELECT count(*)::VARCHAR FROM {source} WHERE instance_id=? AND kind='agent'"),
        &args,
    )?;
    let scoped = Filter {
        id: Some(id.into()),
        ..Filter::default()
    };
    let cost = thread_total(s, &scoped, "instance_id=?", &[&instance])?;

    let mut run = json!({
        "id": id,
        "sub_agents": agents.first(),
        "tool_calls": calls.iter().filter_map(|t| t["calls"].as_i64()).sum::<i64>(),
        "failed_tool_calls": calls.iter().filter_map(|t| t["failed"].as_i64()).sum::<i64>(),
        "file_reads": reads(s, source, &args, &calls, cutoff)?,
        "tools": calls.iter().map(|t| json!({"name": t["name"], "calls": t["calls"], "failed": t["failed"]})).collect::<Vec<_>>(),
    });
    let fields = run.as_object_mut().expect("run object");
    for part in [thread.clone(), usage, cost.unwrap_or_default()] {
        if let Value::Object(part) = part {
            fields.extend(part);
        }
    }
    Ok(run)
}

/// Reads through a read tool, plus an estimate of the files shell commands printed.
fn reads(
    s: &Store,
    source: &str,
    args: &[&dyn duckdb::ToSql],
    calls: &[Value],
    cutoff: i64,
) -> Result<Value> {
    let tool: i64 = calls
        .iter()
        .filter(|t| t["name"].as_str().is_some_and(file_reads::is_read_tool))
        .filter_map(|t| t["calls"].as_i64())
        .sum();
    let mut statement = s.conn.prepare(&format!(
        "SELECT id,json_extract_string(preview_doc,'$.content_redacted') FROM {source}
         WHERE instance_id=? AND kind='tool' AND tool_category='shell'"
    ))?;
    let (mut shell_calls, mut readable, mut shell) = (0, 0, 0);
    // The stored preview usually holds the whole command, and full records are slow to read, so only the rest are.
    let mut cut = Vec::new();
    for row in statement.query_map(args, |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
    })? {
        let (id, text) = row?;
        shell_calls += 1;
        match text.as_deref().map(command) {
            Some(Some(command)) => {
                readable += 1;
                shell += file_reads::in_command(&command);
            }
            Some(None) => cut.push(id),
            None => {}
        }
    }
    for ids in cut.chunks(TEXT_BATCH) {
        let source = cold::source_for(
            &s.conn,
            "records",
            s.content_retention_days,
            &RecordScope {
                ids,
                content_cutoff: Some(cutoff),
                ..RecordScope::default()
            },
        )?;
        let mut statement = s.conn.prepare(&format!(
            "SELECT substr(data::VARCHAR,strpos(data::VARCHAR,'{CONTENT}')+{},{COMMAND_CHARACTERS}) FROM {source} WHERE id IN ({})",
            CONTENT.len(),
            // The scope narrows what is read, and can still return other rows.
            vec!["?"; ids.len()].join(",")
        ))?;
        for text in statement.query_map(duckdb::params_from_iter(ids), |row| {
            row.get::<_, Option<String>>(0)
        })? {
            if let Some(command) = text?
                .as_deref()
                .and_then(cut_string)
                .as_deref()
                .and_then(command)
            {
                readable += 1;
                shell += file_reads::in_command(&command);
            }
        }
    }
    let unreadable = shell_calls - readable;
    Ok(json!({
        // With no command text at all the shell part is unknown, not zero.
        "count": (readable > 0 || shell_calls == 0).then_some(tool + shell as i64),
        "estimated": shell_calls > 0,
        "shell_calls": shell_calls,
        "shell_calls_without_text": unreadable,
    }))
}

/// A JSON string whose end may have been cut off.
fn cut_string(json: &str) -> Option<String> {
    if let Some(Ok(text)) = serde_json::Deserializer::from_str(json)
        .into_iter::<String>()
        .next()
    {
        return Some(text);
    }
    // The cut can fall inside an escape, which is at most twelve characters long (a surrogate pair).
    json.char_indices().rev().take(13).find_map(|(end, c)| {
        serde_json::from_str(&format!("{}\"", &json[..end + c.len_utf8()])).ok()
    })
}

/// The command a stored shell call ran. The text can be cut short, so only its first value is parsed.
fn command(stored: &str) -> Option<String> {
    let first = stored.strip_prefix("{\"arguments\":")?;
    let arguments = serde_json::Deserializer::from_str(first)
        .into_iter::<Value>()
        .next()?
        .ok()?;
    let arguments = match &arguments {
        Value::String(text) => serde_json::from_str(text)
            .ok()
            .filter(Value::is_object)
            .unwrap_or(arguments),
        _ => arguments,
    };
    let command = match &arguments {
        Value::Object(fields) => ["command", "cmd", "CommandLine"]
            .iter()
            .find_map(|name| fields.get(*name))?,
        other => other,
    };
    match command {
        Value::String(text) => Some(text.clone()),
        // An argument list: the words are already separate, so each is quoted again.
        Value::Array(words) => Some(
            words
                .iter()
                .filter_map(Value::as_str)
                .map(|word| format!("'{}'", word.replace('\'', "\"")))
                .collect::<Vec<_>>()
                .join(" "),
        ),
        _ => None,
    }
}

/// The second run minus the first. A value either run only partly recorded has no reliable difference.
fn change(first: &Value, second: &Value) -> Value {
    let covered = |run: &Value, part: &str| {
        run["turns"].as_i64().is_some_and(|turns| turns > 0) && run[part] == run["turns"]
    };
    let both = |part: &str| covered(first, part) && covered(second, part);
    let tokens = both("turns_with_usage");
    // unpriced_turns also counts the two kinds of estimate, which do have a cost.
    let without_cost = |run: &Value| {
        let count = |name: &str| run[name].as_i64().unwrap_or(0);
        count("unpriced_turns") - count("estimated_tier_turns") - count("estimated_cache_ttl_turns")
    };
    let priced = [first, second]
        .iter()
        .all(|run| without_cost(run) == 0 && run["turns"].as_i64().is_some_and(|turns| turns > 0));
    let mut out = Map::new();
    for (name, known) in [
        ("turns", true),
        ("input_tokens", tokens),
        ("cached_input_tokens", tokens),
        ("uncached_input_tokens", tokens),
        ("output_tokens", tokens),
        ("reasoning_tokens", tokens),
        ("cost_usd", priced),
        ("working_ms", both("timed_turns")),
        ("tool_calls", true),
        ("failed_tool_calls", true),
        ("sub_agents", true),
    ] {
        let value = known.then(|| subtract(&first[name], &second[name]));
        out.insert(name.into(), value.unwrap_or_default());
    }
    let reads = [first, second].map(|run| &run["file_reads"]);
    let known = reads
        .iter()
        .all(|reads| reads["shell_calls_without_text"] == json!(0));
    let value = known.then(|| subtract(&reads[0]["count"], &reads[1]["count"]));
    out.insert("file_reads".into(), value.unwrap_or_default());
    Value::Object(out)
}

fn subtract(first: &Value, second: &Value) -> Value {
    match (first.as_i64(), second.as_i64()) {
        (Some(a), Some(b)) => json!(b - a),
        _ => match (first.as_f64(), second.as_f64()) {
            (Some(a), Some(b)) => json!(b - a),
            _ => Value::Null,
        },
    }
}

/// Every tool either run used, the largest difference first.
fn tools(first: &Value, second: &Value) -> Vec<Value> {
    let mut names: BTreeMap<&str, [i64; 2]> = BTreeMap::new();
    for (side, run) in [first, second].into_iter().enumerate() {
        for tool in run["tools"].as_array().into_iter().flatten() {
            names
                .entry(tool["name"].as_str().unwrap_or_default())
                .or_default()[side] = tool["calls"].as_i64().unwrap_or(0);
        }
    }
    let mut rows: Vec<_> = names.into_iter().collect();
    rows.sort_by_key(|(_, [a, b])| (-(b - a).abs(), -(a + b)));
    rows.into_iter()
        .map(|(name, [a, b])| json!({"name": name, "first": a, "second": b, "change": b - a}))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{command, cut_string};

    #[test]
    fn reads_a_command_whose_record_was_cut_short() {
        let stored = serde_json::json!(r#"{"arguments":"cat a.rs","result":"é😀 long output"}"#);
        // As it can be stored, with every character escaped.
        let escaped = stored
            .to_string()
            .replace('é', r"\u00e9")
            .replace('😀', r"\ud83d\ude00");
        for text in [stored.to_string(), escaped] {
            for (end, _) in text.char_indices().skip(30) {
                let cut = cut_string(&text[..end]).unwrap_or_else(|| panic!("{}", &text[..end]));
                assert_eq!(command(&cut).as_deref(), Some("cat a.rs"), "{cut}");
            }
        }
        assert_eq!(cut_string("null"), None);
    }
}
