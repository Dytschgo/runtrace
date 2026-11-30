//! Decode one project's source projections into normalized batches for the writer.
use super::{
    ImportBatch, Options, ProjectState, ThreadSnapshot, lineage, load_threads,
    projections::Projection, table_exists, text, token_fields,
};
use crate::{
    config::Config,
    privacy,
    storage::{Incoming, id},
};
use anyhow::Result;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::{Duration, Instant},
};

// Expired text still needs the same hashes and redaction counts.
fn protection_policy<'a>(
    c: &Config,
    initial: bool,
    policy: &'a str,
    kind: &str,
    date: &str,
) -> &'a str {
    if initial
        && policy == "redacted_only"
        && crate::storage::content_expired(c.storage.content_retention_days, kind, date)
    {
        "metadata_only"
    } else {
        policy
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn decode_project(
    c: &Config,
    o: &Options,
    source: &rusqlite::Connection,
    mut snapshot_readers: Option<&mut [rusqlite::Connection]>,
    thread_snapshot: Option<&mut ThreadSnapshot>,
    state: &ProjectState,
    initial: bool,
    hot_cutoff: Option<i64>,
    mut flush: impl FnMut(&mut ImportBatch, Option<&str>, Option<&str>) -> Result<()>,
) -> Result<Value> {
    let started = Instant::now();
    // Keep incremental projects on fresh transactions. The initial import
    // uses the read transaction already pinned with its projection readers.
    let transaction = snapshot_readers
        .is_none()
        .then(|| source.unchecked_transaction())
        .transpose()?;
    let source = transaction.as_deref().unwrap_or(source);
    let version = std::path::Path::new(&c.source.sqlite_path)
        .parent()
        .and_then(|p| std::fs::read_to_string(p.join("server-runtime.json")).ok())
        .and_then(|x| serde_json::from_str::<Value>(&x).ok())
        .map(|v| text(&v, "serverVersion").to_string())
        .unwrap_or("unknown".into());
    let (all, selected, foreign_thread_errors) = load_threads(source, o, thread_snapshot)?;
    let mut run_map = BTreeMap::new();
    Projection {
        columns: "p.payload_json",
        from: "orchestration_v2_projection_runs p",
        filter: "",
        order: " ORDER BY p.ordinal,p.rowid",
    }
    .visit(
        source,
        snapshot_readers.as_deref_mut(),
        &selected,
        |_, row| Ok(row.get::<_, String>(0)?),
        |_, raw| {
            let v: Value = serde_json::from_str(&raw)?;
            run_map.insert(text(&v, "id").to_string(), v);
            Ok(())
        },
    )?;
    // Attempts are separate projection rows. A run's ordinal is its position in
    // the conversation, and must never be mistaken for a retry count.
    let mut attempts: HashMap<String, Vec<Value>> = HashMap::new();
    let attempts_supported = table_exists(source, "orchestration_v2_projection_run_attempts")?;
    if attempts_supported {
        let mut stmt = source.prepare("SELECT payload_json FROM orchestration_v2_projection_run_attempts WHERE thread_id=? ORDER BY attempt_ordinal,attempt_id")?;
        for tid in selected.keys() {
            let rows = stmt.query_map([tid], |r| r.get::<_, String>(0))?;
            for row in rows {
                let value: Value = serde_json::from_str(&row?)?;
                attempts
                    .entry(text(&value, "runId").into())
                    .or_default()
                    .push(value);
            }
        }
    }
    let source_index_time = started.elapsed();
    let revisions = &state.revisions;
    // A catch-up pass reads payloads only after a revision cache miss.
    let inline_payload = revisions.is_empty();
    let payload_column = if inline_payload { ",payload_json" } else { "" };
    let policies: HashMap<_, _> = selected
        .values()
        .map(|t| {
            let project = text(t, "projectId");
            let policy = state
                .overrides
                .get(project)
                .map(|p| effective_policy(&c.capture.default_policy, p))
                .unwrap_or_else(|| c.capture.default_policy.clone());
            (project.to_string(), policy)
        })
        .collect();
    let all_tombstones = &state.tombstones;
    let key = if c.capture.default_policy == "full_encrypted" {
        Some(privacy::key(false)?)
    } else {
        None
    };
    let record_tombstones: HashSet<String> = all_tombstones
        .iter()
        .filter(|t| t["scope"] == "record")
        .filter_map(|t| t["id"].as_str().map(str::to_owned))
        .collect();
    let tombstones: Vec<&Value> = all_tombstones
        .iter()
        .filter(|t| t["scope"] != "record")
        .collect();
    let mut batch = ImportBatch::default();
    let skipped = std::cell::Cell::new(0usize);
    let cached = std::cell::Cell::new(0usize);
    let mut newest = state.checkpoint.clone();
    let mut privacy_time = Duration::ZERO;
    let result = (|| {
        let mut put = |kind: &str,
                       v: &Value,
                       mut data: Value,
                       quality: &str,
                       date: &str,
                       thread: &str,
                       project: &str,
                       run: &str,
                       revision: Option<(&'static str, &str, String)>|
         -> Result<()> {
            if let Some((kind, source, hash)) = revision.filter(|_| !o.dry_run) {
                batch.revisions.insert((kind, source.into()), hash);
            }
            let disabled = policies
                .get(project)
                .is_some_and(|policy| policy == "disabled")
                || (!project.is_empty()
                    && !policies.contains_key(project)
                    && state
                        .overrides
                        .get(project)
                        .is_some_and(|p| p == "disabled"));
            if !disabled {
                let updated = text(v, "updatedAt");
                let updated = if updated.is_empty() { date } else { updated };
                if updated > newest.as_str() {
                    newest = updated.into();
                }
                let source = text(v, "id");
                if (!record_tombstones.is_empty()
                    && record_tombstones.contains(&id(&c.source.instance_id, kind, source)))
                    || tombstones.iter().any(|t| match t["scope"].as_str() {
                        Some("thread") => t["id"] == thread,
                        Some("project") => t["id"] == project,
                        Some("before") => t["id"]
                            .as_str()
                            .is_some_and(|d| crate::storage::time_before(date, d)),
                        _ => false,
                    })
                {
                    skipped.set(skipped.get() + 1);
                } else if !o.dry_run {
                    if initial {
                        crate::storage::strip_expired_content(
                            c.storage.content_retention_days,
                            kind,
                            date,
                            &mut data,
                        );
                    }
                    // Keep transactions bounded for tools with megabytes of retained text.
                    let texts = ["content_redacted", "content_ciphertext"]
                        .into_iter()
                        .filter_map(|field| data.get(field).and_then(Value::as_str));
                    let content = texts.clone().map(str::len).sum::<usize>();
                    let bytes = 2048usize.saturating_add(content);
                    batch.content_bytes = batch.content_bytes.saturating_add(bytes);
                    if hot_cutoff.is_some_and(|cutoff| {
                        crate::storage::parse_time(date)
                            .is_none_or(|at| at.timestamp_micros() >= cutoff)
                    }) && (content <= crate::cold::IMPORT_HOT_DOCUMENT_CHARS
                        || texts.map(|s| s.chars().count()).sum::<usize>()
                            <= crate::cold::IMPORT_HOT_DOCUMENT_CHARS)
                    {
                        batch.hot_bytes = batch.hot_bytes.saturating_add(bytes);
                    }
                    batch.records.push(Incoming {
                        kind: kind.into(),
                        source: source.into(),
                        project: project.into(),
                        thread: thread.into(),
                        run: run.into(),
                        date: date.into(),
                        updated: updated.into(),
                        quality: quality.into(),
                        version: version.clone(),
                        capture_source: state.capture_source,
                        data,
                    });
                }
            }
            if batch.full(initial, o.idle_pacing) {
                flush(&mut batch, Some(project), None)?;
                if o.idle_pacing && !initial {
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
            }
            Ok(())
        };
        let has_root = source
            .prepare("PRAGMA table_info(projection_projects)")?
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .any(|n| n == "workspace_root");
        let root_column = if has_root { "workspace_root" } else { "''" };
        let mut stmt=source.prepare(&format!("SELECT project_id,title,created_at,updated_at,{root_column} FROM projection_projects WHERE deleted_at IS NULL"))?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?;
        for row in rows {
            let (id, title, created, updated, root) = row?;
            if o.project.as_ref().is_some_and(|p| p != &id) {
                continue;
            }
            let policy = policies
                .get(&id)
                .cloned()
                .or_else(|| {
                    state
                        .overrides
                        .get(&id)
                        .map(|p| effective_policy(&c.capture.default_policy, p))
                })
                .unwrap_or(c.capture.default_policy.clone());
            let revision = privacy::hash(&format!(
                "project4:{version}:{updated}:{policy}:{}",
                chrono::Utc::now().date_naive()
            ));
            if o.since.as_deref() != Some("")
                && revisions.get(&("project".into(), id.clone())) == Some(&revision)
            {
                cached.set(cached.get() + 1);
                continue;
            }
            let mut data = json!({"name":privacy::redact(&title).0,"t3_project_id":id,"repository_path_hash":privacy::hash(&root),"repository_root_alias":std::path::Path::new(&root).file_name().map(|s|s.to_string_lossy().to_string()),"git_remote_hash":null,"git_remote_alias":null,"logical_project_id":null,"current_branch":null});
            if !root.is_empty() && std::path::Path::new(&root).is_dir() {
                let git = |args: &[&str]| {
                    std::process::Command::new("git")
                        .arg("-C")
                        .arg(&root)
                        .args(args)
                        .output()
                        .ok()
                        .filter(|o| o.status.success())
                        .and_then(|o| String::from_utf8(o.stdout).ok())
                        .map(|s| s.trim().to_string())
                };
                if let Some(remote) = git(&["config", "--get", "remote.origin.url"]) {
                    let canonical = canonical_remote(&remote);
                    data["git_remote_hash"] = json!(privacy::hash(&canonical));
                    data["logical_project_id"] = json!(privacy::hash(&canonical));
                    data["git_remote_alias"] = json!(privacy::redact(&canonical).0);
                }
                data["current_branch"] = git(&["symbolic-ref", "--short", "HEAD"])
                    .map(|s| json!(privacy::redact(&s).0))
                    .unwrap_or(Value::Null);
                if policy == "full_encrypted" {
                    data["repository_path_encrypted"] = json!(privacy::encrypt(
                        &root,
                        key.as_ref()
                            .ok_or_else(|| anyhow::anyhow!("Encryption key required"))?
                    )?);
                }
            }
            put(
                "project",
                &json!({"id":id,"updatedAt":updated}),
                data,
                "partial",
                &created,
                "",
                &id,
                "",
                Some(("project", &id, revision)),
            )?;
        }
        for (id, t) in &selected {
            let (root, depth, known) = lineage(id, &all);
            let policy = policies
                .get(text(t, "projectId"))
                .map(String::as_str)
                .unwrap_or(&c.capture.default_policy);
            let revision = privacy::hash(&format!(
                "thread4:{version}:{policy}:{}:{root}:{depth}:{known}",
                t
            ));
            if o.since.as_deref() != Some("")
                && revisions.get(&("thread".into(), id.clone())) == Some(&revision)
            {
                cached.set(cached.get() + 1);
                continue;
            }
            let rel = t
                .pointer("/lineage/relationshipToParent")
                .and_then(Value::as_str);
            let typ = if rel == Some("subagent") {
                "child"
            } else if t.pointer("/lineage/parentThreadId").is_some() {
                "primary"
            } else {
                "unknown"
            };
            let data = json!({"title":privacy::redact(text(t,"title")).0,"thread_type":typ,"parent_thread_id":t.pointer("/lineage/parentThreadId"),"root_thread_id":root,"depth":depth,"lineage_resolved":known,"relationship_to_parent":rel,"branch":privacy::redact(text(t,"branch")).0,"worktree_available":!text(t,"worktreePath").is_empty(),"model":t.pointer("/modelSelection/model"),"archived_at":t.get("archivedAt"),"tool_coverage":"partial","token_usage":null});
            put(
                "thread",
                t,
                data,
                "partial",
                text(t, "createdAt"),
                id,
                text(t, "projectId"),
                "",
                Some(("thread", id, revision)),
            )?;
        }
        // Later phases use selected threads, not the complete lineage index.
        drop(all);
        for r in run_map.values() {
            let tid = text(r, "threadId");
            let Some(t) = selected.get(tid) else { continue };
            let policy = policies
                .get(text(t, "projectId"))
                .map(String::as_str)
                .unwrap_or(&c.capture.default_policy);
            let attempt_summary = attempt_summary(attempts.get(text(r, "id")), attempts_supported);
            let revision = privacy::hash(&format!("run5:{version}:{policy}:{r}:{attempt_summary}"));
            if o.since.as_deref() != Some("")
                && revisions.get(&("run".into(), text(r, "id").into())) == Some(&revision)
            {
                cached.set(cached.get() + 1);
                continue;
            }
            let data = json!({"duration_ms":duration_ms(r),"provider":r.get("providerInstanceId"),"requested_model":r.pointer("/modelSelection/model"),"resolved_model":null,"status":r.get("status"),"started_at":r.get("startedAt"),"completed_at":r.get("completedAt"),"user_message_id":r.get("userMessageId"),"attempts":attempt_summary,"input_tokens":null,"cached_input_tokens":null,"output_tokens":null,"reasoning_tokens":null,"total_tokens":null});
            put(
                "run",
                r,
                data,
                "partial",
                text(r, "requestedAt"),
                tid,
                text(t, "projectId"),
                text(r, "id"),
                Some(("run", text(r, "id"), revision)),
            )?;
        }
        // Persisted run summaries own their attempt data. Release the source
        // payloads before messages and tools can trigger further cold spills.
        let attempt_ordinals: HashMap<_, _> = attempts
            .into_values()
            .flatten()
            .filter_map(|a| {
                let turn = a["providerTurnId"].as_str().filter(|id| !id.is_empty())?;
                Some((turn.to_owned(), a["attemptOrdinal"].as_u64()?))
            })
            .collect();
        let mut message_payload = source.prepare(
            "SELECT payload_json FROM orchestration_v2_projection_messages WHERE message_id=?",
        )?;
        enum Message<T> {
            Ignored,
            Skipped,
            Cached,
            Decoded(T),
            Deferred(String, String, String),
        }
        let decode_message = |tid: &str,
                              mid: String,
                              updated: &str,
                              rid: String,
                              read: &mut dyn FnMut(&str) -> Result<Value>|
         -> Result<_> {
            let t = &selected[tid];
            let project = text(t, "projectId");
            let policy = policies
                .get(project)
                .map(String::as_str)
                .unwrap_or(&c.capture.default_policy);
            if policy == "disabled" {
                return Ok(Message::Ignored);
            }
            let run = run_map.get(&rid);
            if run.is_none_or(|r| !terminal(r)) {
                return Ok(Message::Skipped);
            }
            if o.since
                .as_ref()
                .is_some_and(|d| !d.is_empty() && crate::storage::time_before(updated, d))
            {
                return Ok(Message::Ignored);
            }
            let revision = privacy::hash(&format!(
                "adapter4:{version}:{updated}:{}:{}:{policy}",
                run.map(|r| text(r, "status")).unwrap_or(""),
                run.map(|r| text(r, "completedAt")).unwrap_or("")
            ));
            if o.since.as_deref() != Some("")
                && revisions.get(&("message".to_string(), mid.clone())) == Some(&revision)
            {
                return Ok(Message::Cached);
            }
            let mut m = read(&mid)?;
            if m.get("streaming") == Some(&Value::Bool(true)) {
                return Ok(Message::Skipped);
            }
            let role = text(&m, "role");
            if !["user", "assistant"].contains(&role) {
                return Ok(Message::Ignored);
            }
            let privacy_started = Instant::now();
            let kind = if role == "user" { "prompt" } else { "answer" };
            let body = match m["text"].take() {
                Value::String(body) => body,
                _ => String::new(),
            };
            let protected = privacy::protect_owned_text(
                body,
                protection_policy(c, initial, policy, kind, text(&m, "createdAt")),
                key.as_ref(),
            )?;
            let protection = privacy_started.elapsed();
            let mut data = protected.into_data();
            data["source_message_id"] = m["id"].clone();
            data["model"] = run
                .and_then(|r| r.pointer("/modelSelection/model"))
                .cloned()
                .unwrap_or(Value::Null);
            data["status"] = run.map(|r| r["status"].clone()).unwrap_or(Value::Null);
            data["prompt_id"] = run
                .map(|r| r["userMessageId"].clone())
                .unwrap_or(Value::Null);
            data["prompt_type"] = json!(if t
                .pointer("/lineage/relationshipToParent")
                .and_then(Value::as_str)
                == Some("subagent")
            {
                if run.and_then(|r| r.get("ordinal")).and_then(Value::as_i64) == Some(1) {
                    "subagent_task"
                } else {
                    "unknown"
                }
            } else if m.get("createdBy").and_then(Value::as_str) == Some("user") {
                if run.and_then(|r| r.get("ordinal")).and_then(Value::as_i64) == Some(1) {
                    "primary"
                } else {
                    "follow_up"
                }
            } else {
                "unknown"
            });
            let date = text(&m, "createdAt").to_owned();
            let metadata = json!({"id":m.get("id"),"updatedAt":m.get("updatedAt")});
            Ok(Message::Decoded((
                kind, metadata, data, date, mid, rid, revision, protection,
            )))
        };
        Projection {
            columns: &format!("p.message_id,p.updated_at,p.run_id{payload_column}"),
            from: "orchestration_v2_projection_messages p",
            filter: "",
            order: " ORDER BY p.created_at,p.message_id",
        }
        .visit(
            source,
            snapshot_readers.as_deref_mut().filter(|_| inline_payload),
            &selected,
            |tid, row| {
                let mid: String = row.get(0)?;
                let updated: String = row.get(1)?;
                let rid = row.get::<_, Option<String>>(2)?.unwrap_or_default();
                if inline_payload {
                    match row.get_ref(3)? {
                        rusqlite::types::ValueRef::Null => {}
                        rusqlite::types::ValueRef::Text(raw) => {
                            return decode_message(tid, mid, &updated, rid, &mut |_| {
                                Ok(serde_json::from_slice(raw)?)
                            });
                        }
                        _ => return Err(rusqlite::types::FromSqlError::InvalidType.into()),
                    }
                }
                Ok(Message::Deferred(mid, updated, rid))
            },
            |tid, message| {
                let message = match message {
                    Message::Deferred(mid, updated, rid) => {
                        decode_message(tid, mid, &updated, rid, &mut |mid| {
                            read_payload(&mut message_payload, mid)
                        })?
                    }
                    decoded => decoded,
                };
                match message {
                    Message::Deferred(..) => unreachable!("Deferred message has been decoded"),
                    Message::Ignored => {}
                    Message::Skipped => skipped.set(skipped.get() + 1),
                    Message::Cached => cached.set(cached.get() + 1),
                    Message::Decoded((
                        kind,
                        metadata,
                        data,
                        date,
                        mid,
                        rid,
                        revision,
                        protection,
                    )) => {
                        privacy_time += protection;
                        put(
                            kind,
                            &metadata,
                            data,
                            "partial",
                            &date,
                            tid,
                            text(&selected[tid], "projectId"),
                            &rid,
                            Some(("message", &mid, revision)),
                        )?;
                    }
                }
                Ok(())
            },
        )?;
        let provider_scan_started = std::time::Instant::now();
        let mut provider_put_ms = 0u128;
        let mut provider_rows = 0u64;
        if table_exists(source, "orchestration_v2_projection_provider_turns")?
            && table_exists(source, "orchestration_v2_projection_nodes")?
        {
            Projection {
                columns: "p.payload_json,n.run_id,p.provider_turn_id",
                from: "orchestration_v2_projection_provider_turns p LEFT JOIN orchestration_v2_projection_nodes n ON p.node_id=n.node_id",
                filter: "",
                order: " ORDER BY p.rowid",
            }
            .visit(
                source, snapshot_readers.as_deref_mut(), &selected,
                |_, row| Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    row.get::<_, String>(2)?,
                )),
                |tid, (raw, rid, source_id)| {
                    let t = &selected[tid];
                    let run = run_map.get(&rid);
                    let policy = policies
                        .get(text(t, "projectId"))
                        .map(String::as_str)
                        .unwrap_or(&c.capture.default_policy);
                    // Hash exact payload + linkage evidence, not timestamps alone: usage
                    // corrections and run/model relinks must invalidate unchanged turns.
                    // A turn in a provider's own sub-agent thread has no run, so it takes the model its thread names.
                    let thread_model = t
                        .pointer("/modelSelection/model")
                        .filter(|m| m.as_str().is_some_and(|s| !s.is_empty()));
                    let requested = run
                        .and_then(|r| r.pointer("/modelSelection/model"))
                        .filter(|m| m.as_str().is_some_and(|s| !s.trim().is_empty()));
                    let fallback = if run.is_none() { thread_model } else { None };
                    let attempt_ordinal = attempt_ordinals.get(&source_id);
                    // The thread's model only joins the revision when it is used, so every other turn keeps its cache.
                    let revision = privacy::hash(&format!(
                        "provider_turn4:{version}:{policy}:{rid}:{raw}:{}{}:{attempt_ordinal:?}",
                        run.map(Value::to_string).unwrap_or_default(),
                        fallback
                            .map(|m| format!(":thread-model:{m}"))
                            .unwrap_or_default()
                    ));
                    if o.since.as_deref() != Some("")
                        && revisions.get(&("model_turn".into(), source_id.clone()))
                            == Some(&revision)
                    {
                        cached.set(cached.get() + 1);
                        return Ok(());
                    }
                    let v: Value = serde_json::from_str(&raw)?;
                    if !terminal(&v) {
                        return Ok(());
                    }
                    let usage = v.get("turnTokenUsage").cloned().unwrap_or(Value::Null);
                    let mut data = token_fields(&usage);
                    data["provider"] = run
                        .map(|r| r["providerInstanceId"].clone())
                        .unwrap_or(Value::Null);
                    data["requested_model"] =
                        requested.or(fallback).cloned().unwrap_or(Value::Null);
                    let (model, model_source) = turn_model(&v, &usage);
                    data["resolved_model"] = json!(model);
                    data["status"] = v["status"].clone();
                    data["duration_ms"] = duration_ms(&v);
                    if data["resolved_model"].is_string() {
                        data["model"] = data["resolved_model"].clone();
                        data["model_source"] = json!(model_source);
                    } else {
                        data["model"] = data["requested_model"].clone();
                    }
                    if fallback.is_some() && !data["resolved_model"].is_string() {
                        data["model_source"] = json!("thread");
                    }
                    if let Some(ordinal) = attempt_ordinal {
                        data["attempt_ordinal"] = json!(ordinal);
                    }
                    data["started_at"] = v["startedAt"].clone();
                    data["completed_at"] = v["completedAt"].clone();
                    data["node_id"] = v["nodeId"].clone();
                    data["provider_thread_id"] = v["providerThreadId"].clone();
                    if text(&v["nativeTurnRef"], "strength") == "strong" {
                        data["native_turn_id"] = v["nativeTurnRef"]["nativeId"].clone();
                        if text(&v["nativeTurnRef"], "driver") == "codex" {
                            let last = &v["tokenUsage"];
                            // The Codex projection carries the latest request's usage
                            // separately from the sum across all requests in the turn.
                            data["codex_last_request"] = json!({
                                "input": last["inputTokens"].as_i64(),
                                "cached": last["cachedInputTokens"].as_i64(),
                                "output": last["outputTokens"].as_i64(),
                                "reasoning": last["reasoningOutputTokens"].as_i64(),
                                "total": last["usedTokens"].as_i64(),
                                "at": last["updatedAt"].as_str(),
                                "multiple_models": usage["models"].as_array().is_some_and(|m| m.len() > 1),
                            });
                        }
                    }
                    data["prompt_id"] = run
                        .map(|r| r["userMessageId"].clone())
                        .unwrap_or(Value::Null);
                    let mut source_v = v.clone();
                    source_v["updatedAt"] = v["completedAt"].clone();
                    provider_rows += 1;
                    let put_started = std::time::Instant::now();
                    put(
                        "model_turn",
                        &source_v,
                        data,
                        "partial",
                        text(&v, "startedAt"),
                        tid,
                        text(t, "projectId"),
                        &rid,
                        Some(("model_turn", text(&v, "id"), revision)),
                    )?;
                    provider_put_ms += put_started.elapsed().as_micros();
                    Ok(())
                },
            )?;
        }
        tracing::debug!(
            target: "t3ui_core::importer",
            operation = "provider_turn_scan",
            project_id = o.project,
            duration_ms = provider_scan_started.elapsed().as_millis() as u64,
            put_ms = (provider_put_ms / 1000) as u64,
            rows = provider_rows
        );

        // Optional richer projections: stream rows to avoid materialising tool output in memory.
        for (table, kind) in [
            ("orchestration_v2_projection_turn_items", "tool"),
            ("orchestration_v2_projection_subagents", "agent"),
        ] {
            if !table_exists(source, table)? {
                continue;
            }
            let id_column = if kind == "tool" {
                "turn_item_id"
            } else {
                "subagent_id"
            };
            let suffix = if kind == "tool" {
                " AND type IN ('command_execution','dynamic_tool','file_change','file_search','web_search') AND status IN ('completed','failed','cancelled','interrupted')"
            } else {
                ""
            };
            let turn_column = if kind == "tool" && column_exists(source, table, "provider_turn_id")?
            {
                "provider_turn_id"
            } else {
                "NULL"
            };
            let mut payload = source.prepare(&format!(
                "SELECT payload_json FROM {table} WHERE {id_column}=?"
            ))?;
            let normalize = |mut v: Value,
                             run: Option<&Value>,
                             policy: &str,
                             provider_turn_id: &Option<String>|
             -> Result<_> {
                let mut take = |name| v.get_mut(name).map(Value::take);
                let fields: &[(&str, &str)] = if kind == "tool" {
                    &[
                        ("arguments", "input"),
                        ("result", "output"),
                        ("diff", "diffStr"),
                        ("file", "fileName"),
                    ]
                } else {
                    &[("task", "prompt"), ("result", "result")]
                };
                let content = Value::Object(
                    fields
                        .iter()
                        .map(|(name, source)| {
                            ((*name).into(), take(*source).unwrap_or(Value::Null))
                        })
                        .collect(),
                );
                let privacy_started = Instant::now();
                let mut data = privacy::protect_owned_json(
                    content,
                    protection_policy(c, initial, policy, kind, text(&v, "startedAt")),
                    key.as_ref(),
                )?
                .into_data();
                let privacy_time = privacy_started.elapsed();
                data["status"] = v["status"].clone();
                data["duration_ms"] = duration_ms(&v);
                data["model"] = run
                    .and_then(|r| r.pointer("/modelSelection/model"))
                    .cloned()
                    .unwrap_or(Value::Null);
                data["started_at"] = v["startedAt"].clone();
                data["completed_at"] = v["completedAt"].clone();
                if kind == "tool" {
                    data["tool_name"] = v.get("toolName").cloned().unwrap_or(v["type"].clone());
                    data["tool_category"] = json!(match text(&v, "type") {
                        "command_execution" => "shell",
                        "file_change" => "file_write",
                        "file_search" | "web_search" => "search",
                        _ => "unknown",
                    });
                    data["exit_code"] = v["exitCode"].clone();
                    data["parent_tool_call_id"] = v["parentItemId"].clone();
                    data["provider_turn_id"] = json!(provider_turn_id);
                } else {
                    data["agent_type"] = json!(if !text(&v, "childThreadId").is_empty() {
                        "t3_child"
                    } else if text(&v, "origin") == "provider_native" {
                        "provider_native_subagent"
                    } else {
                        "unknown"
                    });
                    data["child_thread_id"] = v["childThreadId"].clone();
                    data["parent_agent_run_id"] = v["parentNodeId"].clone();
                    data["model"] = v["model"].clone();
                    let delivery = v
                        .pointer("/completionDelivery/state")
                        .and_then(Value::as_str);
                    data["completion_delivery_state"] =
                        delivery.map(|d| json!(d)).unwrap_or(Value::Null);
                    data["result_returned_to_parent"] = match delivery {
                        Some("acknowledged" | "delivered") => json!(true),
                        _ => Value::Null,
                    };
                }
                let metadata = json!({"id":v.get("id"),"updatedAt":v.get("updatedAt")});
                let started_at = text(&v, "startedAt").to_string();
                Ok((metadata, started_at, data, privacy_time))
            };
            enum Item<T> {
                Skip,
                Cached,
                Read {
                    source_id: String,
                    run_id: String,
                    provider_turn_id: Option<String>,
                    revision: String,
                    decoded: Option<T>,
                },
            }
            Projection {
                columns: &format!("{id_column},run_id,updated_at,{turn_column}{payload_column}"),
                from: &format!("{table} p"),
                filter: suffix,
                order: " ORDER BY p.rowid",
            }
            .visit(
                source,
                snapshot_readers.as_deref_mut().filter(|_| inline_payload),
                &selected,
                |tid, row| {
                    let source_id: String = row.get(0)?;
                    let rid = row.get::<_, Option<String>>(1)?.unwrap_or_default();
                    let updated: String = row.get(2)?;
                    let provider_turn_id: Option<String> = row.get(3)?;
                    let t = &selected[tid];
                    let project = text(t, "projectId");
                    let policy = policies
                        .get(project)
                        .map(String::as_str)
                        .unwrap_or(&c.capture.default_policy);
                    if policy == "disabled" {
                        return Ok(Item::Skip);
                    }
                    let run = run_map.get(&rid);
                    if kind == "tool" && run.is_none_or(|r| !terminal(r)) {
                        return Ok(Item::Skip);
                    }
                    if o.since
                        .as_ref()
                        .is_some_and(|d| !d.is_empty() && crate::storage::time_before(&updated, d))
                    {
                        return Ok(Item::Skip);
                    }
                    let revision = privacy::hash(&format!(
                        "adapter4:{version}:{updated}:{}:{}:{policy}",
                        run.map(|r| text(r, "status")).unwrap_or(""),
                        run.map(|r| text(r, "completedAt")).unwrap_or("")
                    ));
                    let revision = if kind == "agent" {
                        privacy::hash(&format!("structured5:delivery2:{revision}"))
                    } else {
                        privacy::hash(&format!("structured6:{revision}:{provider_turn_id:?}"))
                    };
                    if o.since.as_deref() != Some("")
                        && revisions.get(&(kind.to_string(), source_id.clone())) == Some(&revision)
                    {
                        return Ok(Item::Cached);
                    }
                    let decoded = if inline_payload {
                        match row.get_ref(4)? {
                            rusqlite::types::ValueRef::Null => None,
                            rusqlite::types::ValueRef::Text(raw) => Some(normalize(
                                serde_json::from_slice(raw)?,
                                run,
                                policy,
                                &provider_turn_id,
                            )?),
                            _ => return Err(rusqlite::types::FromSqlError::InvalidType.into()),
                        }
                    } else {
                        None
                    };
                    Ok(Item::Read {
                        source_id,
                        run_id: rid,
                        provider_turn_id,
                        revision,
                        decoded,
                    })
                },
                |tid, item| {
                    let Item::Read {
                        source_id,
                        run_id,
                        provider_turn_id,
                        revision,
                        decoded,
                    } = item
                    else {
                        if matches!(item, Item::Cached) {
                            cached.set(cached.get() + 1);
                        }
                        return Ok(());
                    };
                    let project = text(&selected[tid], "projectId");
                    let (metadata, started_at, data, protection) = match decoded {
                        Some(decoded) => decoded,
                        None => normalize(
                            read_payload(&mut payload, &source_id)?,
                            run_map.get(&run_id),
                            policies
                                .get(project)
                                .map(String::as_str)
                                .unwrap_or(&c.capture.default_policy),
                            &provider_turn_id,
                        )?,
                    };
                    privacy_time += protection;
                    put(
                        kind,
                        &metadata,
                        data,
                        "partial",
                        &started_at,
                        tid,
                        project,
                        &run_id,
                        Some((kind, &source_id, revision)),
                    )?;
                    Ok(())
                },
            )?;
        }
        if let Some(path) = &c.source.justrunit_sqlite_path {
            let external = rusqlite::Connection::open_with_flags(
                path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )?;
            external.execute_batch("BEGIN")?;
            let mut stmt=external.prepare("SELECT j.id,j.thread_id,coalesce(j.t3_thread_id,t.t3_thread_id),j.t3_run_id,j.created_at,t.created_by,j.status FROM jobs j JOIN threads t ON t.id=j.thread_id WHERE coalesce(j.t3_thread_id,t.t3_thread_id) IS NOT NULL")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let source_id: String = row.get(0)?;
                let external_thread: String = row.get(1)?;
                let tid: String = row.get(2)?;
                let Some(t) = selected.get(&tid) else {
                    continue;
                };
                let rid: String = row.get::<_, Option<String>>(3)?.unwrap_or_default();
                let requested: i64 = row.get(4)?;
                let user: String = row.get(5)?;
                let status: String = row.get(6)?;
                let date = chrono::DateTime::from_timestamp_millis(requested)
                    .map(|d| d.to_rfc3339())
                    .unwrap_or_default();
                put(
                    "external_request",
                    &json!({"id":source_id,"updatedAt":date}),
                    json!({"external_source":"justrunit","external_request_id":source_id,"external_thread_id":external_thread,"t3_thread_id":tid,"t3_project_id":text(t,"projectId"),"requested_at":date,"submitted_at":null,"originating_user_fingerprint":privacy::hash(&user),"originating_device":null,"status":status}),
                    "partial",
                    &date,
                    &tid,
                    text(t, "projectId"),
                    &rid,
                    None,
                )?;
            }
        }
        put(
            "instance",
            &json!({"id":c.source.instance_id,"updatedAt":"1970-01-01T00:00:00Z"}),
            json!({"display_name":c.source.display_name,"connection_type":"sqlite_readonly","capabilities":["projects","threads","runs","messages","tools","agents"],"quota":"unavailable","version":version}),
            "partial",
            "1970-01-01T00:00:00Z",
            "",
            "",
            "",
            None,
        )?;
        if !o.dry_run {
            let checkpoint =
                (o.project.is_none() && o.thread_limit.is_none()).then_some(newest.as_str());
            flush(&mut batch, None, checkpoint)?;
        }
        Ok::<_, anyhow::Error>(())
    })();
    result?;
    tracing::debug!(
        target: "runtrace_import_profile",
        operation = "import_project_profile",
        duration_ms = started.elapsed().as_millis() as u64,
        source_index_ms = source_index_time.as_millis() as u64,
        privacy_ms = privacy_time.as_millis() as u64,
        write_ms = batch.writes.as_millis() as u64,
        spill_ms = batch.spills.as_millis() as u64,
        commits = batch.commits,
        changed = batch.changed
    );
    Ok(
        json!({"changed":batch.changed,"unchanged_source_rows_skipped":cached.get(),"skipped_incomplete_or_purged":skipped.get(),"foreign_thread_parse_errors":foreign_thread_errors,"threads_discovered":selected.len(),"checkpoint":newest,"dry_run":o.dry_run,"capture_quality":"partial"}),
    )
}

fn read_payload(payload: &mut rusqlite::Statement<'_>, source_id: &str) -> Result<Value> {
    let raw: String = payload.query_row([source_id], |row| row.get(0))?;
    Ok(serde_json::from_str(&raw)?)
}

fn attempt_summary(rows: Option<&Vec<Value>>, supported: bool) -> Value {
    if !supported {
        return json!({"coverage":"unsupported","observed":null,"reattempts":null,"steering_restarts":null});
    }
    let rows = rows.map(Vec::as_slice).unwrap_or_default();
    let ordinals: std::collections::BTreeSet<_> = rows
        .iter()
        .filter_map(|v| v["attemptOrdinal"].as_u64().filter(|n| *n > 0))
        .collect();
    let complete = !rows.is_empty()
        && ordinals.len() == rows.len()
        && ordinals.last().copied() == Some(rows.len() as u64);
    let steering: std::collections::BTreeSet<_> = rows
        .iter()
        .filter(|v| v["reason"] == "steering_restart")
        .filter_map(|v| v["attemptOrdinal"].as_u64().filter(|n| *n > 1))
        .collect();
    json!({"coverage":if complete {"complete"} else {"partial"},"observed":ordinals.len(),"reattempts":ordinals.iter().filter(|n| **n > 1).count(),"steering_restarts":steering.len()})
}

fn duration_ms(v: &Value) -> Value {
    match (
        chrono::DateTime::parse_from_rfc3339(text(v, "startedAt")),
        chrono::DateTime::parse_from_rfc3339(text(v, "completedAt")),
    ) {
        (Ok(a), Ok(b)) if b >= a => json!((b - a).num_milliseconds()),
        _ => Value::Null,
    }
}

fn terminal(v: &Value) -> bool {
    [
        "completed",
        "failed",
        "cancelled",
        "interrupted",
        "rolled_back",
    ]
    .contains(&text(v, "status"))
}
fn column_exists(c: &rusqlite::Connection, table: &str, column: &str) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?) WHERE name=?)",
        [table, column],
        |row| row.get(0),
    )?)
}
fn turn_model<'a>(turn: &'a Value, usage: &'a Value) -> (Option<&'a str>, &'static str) {
    fn nonempty(value: &Value) -> Option<&str> {
        value
            .as_str()
            .map(str::trim)
            .filter(|model| !model.is_empty())
    }
    if let Some(model) = nonempty(&turn["model"]) {
        return (Some(model), "provider_turn");
    }
    // This list is per turn. A provider session's last model can describe a
    // different turn after a model switch, so it is not historical evidence.
    if let Some(models) = usage["models"].as_array()
        && let [model] = models.as_slice()
        && let Some(model) = nonempty(model)
    {
        return (Some(model), "turn_usage");
    }
    (None, "unavailable")
}
fn canonical_remote(remote: &str) -> String {
    let trimmed = remote.trim().split(['?', '#']).next().unwrap_or("");
    let without_protocol = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let without_credentials = without_protocol
        .rsplit_once('@')
        .map(|(_, rest)| rest)
        .unwrap_or(without_protocol);
    without_credentials
        .replace(':', "/")
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .to_lowercase()
}

fn effective_policy(application: &str, project: &str) -> String {
    let rank = |p: &str| match p {
        "disabled" => 3,
        "metadata_only" => 2,
        "redacted_only" => 1,
        _ => 0,
    };
    if rank(project) > rank(application) {
        project.into()
    } else {
        application.into()
    }
}
