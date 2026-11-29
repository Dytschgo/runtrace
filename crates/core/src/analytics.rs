use crate::{cost, storage::Store};
use anyhow::{Result, ensure};
use duckdb::OptionalExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
#[derive(Default, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Filter {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    /// "start" begins keyset paging, then use the returned next_cursor.
    pub cursor: Option<String>,
    pub project: Option<String>,
    pub model: Option<String>,
    /// A provider family (openai, anthropic, xai, meta, google, qwen, other), worked out per record as the dashboard does.
    pub provider: Option<String>,
    /// The agent program that ran a record (codex, claudeAgent, grokÃƒÂ¢Ã¢â€šÂ¬Ã‚Â¦), as T3 names its provider instance.
    /// A turn or run matches by its own; anything else by the thread it ran in, so prompts, tools and sub-agents follow.
    pub harness: Option<String>,
    pub instance: Option<String>,
    /// Status of the containing run. Metadata rows match related runs on the same machine.
    #[serde(rename = "run_status")]
    pub status: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub q: Option<String>,
    pub id: Option<String>,
    pub include_content: Option<bool>,
    /// One record kind, for the timeline only.
    pub kind: Option<String>,
    /// "lean" returns provider turns with only the fields the dashboard reads, about half the bytes of the stored document.
    pub shape: Option<String>,
}
impl Filter {
    pub fn validate(&self) -> Result<()> {
        // A preview page is the same price at any size, see below.
        // Reading the stored records costs about the same for 500 rows as for 20,000, so pages of previews may be large.
        // Full content stays in small pages, because that is what can be big.
        let most = if self.include_content == Some(true) {
            500
        } else {
            20_000
        };
        ensure!(
            (1..=most).contains(&self.limit.unwrap_or(100)),
            "limit must be <= 500, or <= 20000 without full content"
        );
        ensure!(self.offset.unwrap_or(0) <= 1_000_000, "offset too large");
        if self.cursor.is_some() {
            ensure!(
                self.offset.unwrap_or(0) == 0,
                "cursor cannot be combined with an offset"
            );
            self.page_boundary()?;
        }
        ensure!(
            self.kind.as_ref().is_none_or(
                |k| k.len() <= 32 && k.chars().all(|c| c.is_ascii_lowercase() || c == '_')
            ),
            "kind must be a record kind"
        );
        for d in [&self.since, &self.until].into_iter().flatten() {
            chrono::DateTime::parse_from_rfc3339(d)?;
        }
        ensure!(
            self.shape.as_deref().is_none_or(|s| s == "lean"),
            "shape must be lean"
        );
        ensure!(
            self.provider
                .as_ref()
                .is_none_or(|p| p.len() <= 32 && p.chars().all(|c| c.is_ascii_lowercase())),
            "provider must be a provider family"
        );
        ensure!(
            self.harness
                .as_ref()
                .is_none_or(|h| (1..=64).contains(&h.len())
                    && h.chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')),
            "harness must be a provider instance name"
        );
        ensure!(
            self.status
                .as_deref()
                .is_none_or(|s| ["running", "completed", "failed", "cancelled"].contains(&s)),
            "status must be running, completed, failed or cancelled"
        );
        ensure!(
            self.q.as_ref().is_none_or(|q| q.len() <= 500),
            "Search must be <= 500 characters"
        );
        Ok(())
    }

    pub(crate) fn page_boundary(&self) -> Result<Option<(i64, &str)>> {
        let Some(cursor) = self.cursor.as_deref().filter(|cursor| *cursor != "start") else {
            return Ok(None);
        };
        let (at, id) = cursor
            .split_once(':')
            .ok_or_else(|| anyhow::anyhow!("invalid cursor"))?;
        ensure!(
            id.len() == 64 && id.bytes().all(|c| c.is_ascii_hexdigit()),
            "invalid cursor"
        );
        Ok(Some((
            at.parse().map_err(|_| anyhow::anyhow!("invalid cursor"))?,
            id,
        )))
    }
}

const NULL_PAGE_TIME: i64 = i64::MIN;

pub fn supports_cursor(name: &str) -> bool {
    matches!(
        name,
        "projects" | "threads" | "tool-calls" | "agents" | "model-turns" | "search" | "timeline"
    )
}
/// The agent that ran a record, from its own field or from a provider thread id such as provider-thread:provider:codex:native-thread:abc.
/// agent_provider is stored from the record's own field or its provider thread id; the thread it ran in is the last resort.
pub(crate) const DRIVER: &str = "coalesce(agent_provider,nullif(regexp_extract(coalesce(thread_id,''),'(?:^|:)provider:([^:]+)',1),''))";

/// A record's provider family. The model name decides when it is recorded, otherwise the agent that ran it does.
/// This matches modelProvider and turnProvider in the dashboard, so a provider's rows and its counts agree.
pub fn provider_sql() -> String {
    format!(
        "CASE WHEN nullif(model,'') IS NOT NULL THEN CASE WHEN regexp_matches(model,'(?i)^(gpt|codex|o[0-9]|chatgpt)') THEN 'openai' WHEN regexp_matches(model,'(?i)claude') THEN 'anthropic' WHEN regexp_matches(model,'(?i)grok') THEN 'xai' WHEN regexp_matches(model,'(?i)muse|llama') THEN 'meta' WHEN regexp_matches(model,'(?i)gemini') THEN 'google' WHEN regexp_matches(model,'(?i)qwen') THEN 'qwen' ELSE 'other' END WHEN {DRIVER} IS NULL THEN NULL WHEN {DRIVER}='codex' THEN 'openai' WHEN {DRIVER} IN ('claudeAgent','claude') THEN 'anthropic' WHEN {DRIVER}='grok' THEN 'xai' WHEN {DRIVER}='muse' THEN 'meta' WHEN {DRIVER} IN ('gemini','antigravity') THEN 'google' ELSE 'other' END"
    )
}

/// Whether a record belongs to the harness given as the next three parameters. A turn or run by its own; a record of a run
/// (a prompt, answer, tool call or sub-agent) by that run's; anything else by the harness that ran most of its thread.
/// Each record belongs to one harness, so the counts of all harnesses add up to the whole.
fn harness_match(driver: &str) -> String {
    format!(
        "CASE WHEN kind IN ('model_turn','run') THEN {driver} IS NOT DISTINCT FROM ?          WHEN nullif(run_id,'') IS NOT NULL AND (instance_id,run_id) IN (SELECT instance_id,source_id FROM records WHERE kind='run') THEN (instance_id,run_id) IN (SELECT instance_id,source_id FROM records WHERE kind='run' AND {driver}=?)          ELSE (instance_id,thread_id) IN (SELECT instance_id,thread_id FROM (SELECT instance_id,thread_id,d,row_number() OVER (PARTITION BY instance_id,thread_id ORDER BY n DESC,d) rn FROM (SELECT instance_id,thread_id,{driver} d,count(*) n FROM records WHERE kind IN ('model_turn','run') GROUP BY ALL HAVING d IS NOT NULL)) WHERE rn=1 AND d=?) END"
    )
}

// Give each run a key for every relationship the status filter supports. The
// lookup joins on equality before it scans candidate records for the result.
const STATUS_MATCH: &str = "(instance_id,
    CASE kind WHEN 'run' THEN 0 WHEN 'thread' THEN 1 WHEN 'project' THEN 2 WHEN 'instance' THEN 3 ELSE 4 END,
    CASE kind WHEN 'run' THEN id WHEN 'thread' THEN source_id WHEN 'project' THEN source_id
              WHEN 'instance' THEN '' ELSE nullif(run_id,'') END
) IN (
    SELECT (instance_id,key_kind,key_value) FROM (
        SELECT instance_id,
            unnest([0,1,2,3,4]) AS key_kind,
            unnest([id,thread_id,project_id,'',source_id]) AS key_value
        FROM records WHERE kind='run' AND status=?
    ) matching WHERE key_value IS NOT NULL
)";

fn status_match(name: &str) -> &'static str {
    match name {
        "tool-calls" | "usage/tools" | "usage/tool-summary" | "usage/tool-hours" => TURN_RUN_STATUS,
        _ => STATUS_MATCH,
    }
}

const THREAD_RUN_STATUS: &str = "(instance_id,source_id) IN (
    SELECT (instance_id,thread_id) FROM records
    WHERE kind='run' AND status=? AND thread_id IS NOT NULL
)";
const TURN_RUN_STATUS: &str = "(instance_id,nullif(run_id,'')) IN (
    SELECT (instance_id,source_id) FROM records
    WHERE kind='run' AND status=? AND source_id IS NOT NULL
)";

fn scoped_quality_counts(
    s: &Store,
    filter: &str,
    args: &[&dyn duckdb::ToSql],
) -> Result<Vec<Value>> {
    // Compare each relation on its own keys. Expanding matching runs into
    // five struct keys makes the join hash every record's synthetic key.
    let mut args = args.to_vec();
    args.rotate_right(1);
    let filter = filter.replace(STATUS_MATCH, "true");
    s.rows(
        &format!(
            "WITH matching AS MATERIALIZED (
                SELECT instance_id,id,source_id,thread_id,project_id
                FROM records WHERE kind='run' AND status=?
            ), scoped AS NOT MATERIALIZED (
                SELECT kind,capture_quality,instance_id,id,source_id,run_id
                FROM records WHERE {filter}
            ), matched AS (
                SELECT r.kind,r.capture_quality FROM scoped r
                    SEMI JOIN matching m ON r.instance_id=m.instance_id AND r.id=m.id
                    WHERE r.kind='run'
                UNION ALL SELECT r.kind,r.capture_quality FROM scoped r
                    SEMI JOIN matching m ON r.instance_id=m.instance_id AND r.source_id=m.thread_id
                    WHERE r.kind='thread'
                UNION ALL SELECT r.kind,r.capture_quality FROM scoped r
                    SEMI JOIN matching m ON r.instance_id=m.instance_id AND r.source_id=m.project_id
                    WHERE r.kind='project'
                UNION ALL SELECT r.kind,r.capture_quality FROM scoped r
                    SEMI JOIN matching m ON r.instance_id=m.instance_id
                    WHERE r.kind='instance'
                UNION ALL SELECT r.kind,r.capture_quality FROM scoped r
                    SEMI JOIN matching m ON r.instance_id=m.instance_id AND nullif(r.run_id,'')=m.source_id
                    WHERE r.kind NOT IN ('run','thread','project','instance')
            )
            SELECT json_object('kind',kind,'capture_quality',capture_quality,'count',count(*))::VARCHAR
            FROM matched GROUP BY kind,capture_quality ORDER BY kind,capture_quality"
        ),
        &args,
    )
}

fn record_scope<'a>(
    name: &str,
    f: &'a Filter,
    since: Option<i64>,
    until: Option<i64>,
) -> crate::cold::RecordScope<'a> {
    use crate::cold::RecordScope;
    let facts_only = match name {
        "model-turns" => f.shape.as_deref() == Some("lean"),
        "projects" | "threads" | "tool-calls" | "agents" | "search" | "timeline" => false,
        _ => true,
    };
    // These scopes use related runs or threads that can fall outside the
    // queried period. A storage report also includes installation-wide totals.
    if f.harness.is_some() || f.status.is_some() || matches!(name, "storage" | "data-quality") {
        return RecordScope {
            facts_only,
            ..RecordScope::default()
        };
    }
    let kinds: &[&str] = match name {
        "activity/hourly" => &["prompt", "model_turn"],
        "models" => &["run", "model_turn", "thread", "agent"],
        "projects" => &["project", "model_turn"],
        "threads" => &["thread", "model_turn"],
        "usage/tools" | "usage/tool-summary" | "usage/tool-hours" | "tool-calls" => &["tool"],
        "data-quality/fields" => &["tool", "agent"],
        "usage/efficiency" | "cost/thread" => &["run", "model_turn", "tool"],
        "model-turns" | "cost/coverage" => &["model_turn"],
        "agents" => &["agent"],
        _ => &[],
    };
    let identity = match name {
        "agents" | "model-turns" | "tool-calls" | "timeline" | "search" | "cost/thread" => {
            f.id.as_deref()
        }
        _ => None,
    };
    RecordScope {
        since,
        until,
        kinds,
        identity,
        facts_only,
        ..RecordScope::default()
    }
}

/// The answer to a request whose filters were refused: 400 with the reason.
pub fn invalid_filters(message: &str) -> (u16, Value) {
    (
        400,
        json!({"error":{"code":"invalid_filters","message":message}}),
    )
}

/// Which analytics operation a dashboard API path (after `/api/v1/`) asks for. A path that names one record,
/// such as `threads/<id>` or `threads/<id>/timeline`, sets that record and full content on the filter.
pub fn api_operation(path: &str, f: &mut Filter) -> String {
    let parts: Vec<_> = path.split('/').collect();
    if let ["threads", id, "cost"] = parts.as_slice() {
        f.id = Some((*id).into());
        "cost/thread".into()
    } else if parts.len() >= 2
        && ["threads", "projects", "agents", "tool-calls", "model-turns"].contains(&parts[0])
    {
        f.id = Some(parts[1].into());
        f.include_content = Some(true);
        match parts.get(2) {
            Some(&"timeline") => "timeline",
            Some(&"tree") => "agents",
            _ => parts[0],
        }
        .to_string()
    } else {
        path.to_string()
    }
}

/// The operation and filter a dashboard API request asks for, or the 400 answer when its filter is refused.
/// The filter is checked after the path has set its record and full content, so a page too large for full content
/// (`threads/<id>?limit=501`) is refused as a bad request instead of failing inside the query.
pub fn api_request(
    path: &str,
    mut f: Filter,
) -> std::result::Result<(String, Filter), (u16, Value)> {
    let name = api_operation(path, &mut f);
    if let Err(error) = f.validate() {
        return Err(invalid_filters(&error.to_string()));
    }
    if f.cursor.is_some() && !supports_cursor(&name) {
        return Err(invalid_filters("cursor is only supported on record lists"));
    }
    Ok((name, f))
}

/// The HTTP status and JSON body the dashboard API sends when an analytics query fails.
pub fn api_error(error: &anyhow::Error) -> (u16, Value) {
    if error.to_string() == "Unknown analytics operation" {
        return (404, json!({"error":{"code":"unknown_endpoint"}}));
    }
    let category = crate::importer::error_category(error);
    tracing::warn!(operation = "api_query", error_category = category);
    let (status, message) = if category == "database_memory_limit" {
        (503, "Query exceeded the configured database memory budget")
    } else {
        (500, "Analytics query failed; inspect local service logs")
    };
    (
        status,
        json!({"error":{"code":category,"message":message,"retryable":category=="database_memory_limit"}}),
    )
}

pub fn query(s: &Store, name: &str, f: &Filter) -> Result<Value> {
    let span = tracing::trace_span!("analytics_query", route = name);
    let _entered = span.enter();
    f.validate()?;
    ensure!(
        f.cursor.is_none() || supports_cursor(name),
        "cursor is only supported on record lists"
    );
    if name == "cost/prices" {
        return Ok(cost::catalog().clone());
    }
    if name == "cost/thread" {
        ensure!(
            f.id.as_deref().is_some_and(|id| !id.is_empty()),
            "Thread id is required"
        );
    }
    if name == "cost/requests" {
        let _snapshot = crate::cold::read_snapshot_for(s, "records")?;
        return crate::session_logs::request_cost_audit(
            s,
            f.id.as_deref()
                .ok_or_else(|| anyhow::anyhow!("Model turn record id is required"))?,
        );
    }
    let boundary = f.page_boundary()?;
    let instant = |date: &Option<String>| {
        date.as_deref()
            .and_then(crate::storage::parse_time)
            .map(|time| time.timestamp_micros())
    };
    let since = instant(&f.since);
    let until = instant(&f.until);
    let tables: &[&str] = match name {
        "quota/notifications" => &[],
        "quota/current" | "quota/live" | "quota/samples" => &["quota_samples"],
        "quota/resets" => &["quota_events"],
        "quota/windows" if s.analytics_ready() => &[],
        "quota/windows" => &["quota_samples", "quota_events"],
        _ => &["records"],
    };
    let mut scope = record_scope(name, f, since, until);
    scope.materialized = s.analytics_ready();
    let clock = crate::storage::clock();
    let content_cutoff =
        crate::storage::retention_cutoff_at(clock, s.content_retention_days).timestamp_micros();
    scope.content_cutoff = Some(content_cutoff);
    let time_key = if scope.materialized {
        "at_us"
    } else {
        "runtrace_time_us(occurred_at)"
    };
    // Pricing can infer cache-write duration from other turns for the same
    // harness. Keep those turns visible even when the response is scoped.
    if matches!(
        name,
        "overview"
            | "models"
            | "activity/hourly"
            | "usage/projects"
            | "usage/machines"
            | "projects"
            | "threads"
            | "cost/coverage"
            | "cost/thread"
            | "model-turns"
            | "timeline"
            | "search"
    ) {
        scope.needs_cost_evidence = !s.analytics_ready();
    }
    let _snapshot = crate::cold::read_selected(s, tables, &scope)?;
    let use_rollups = scope.materialized && crate::rollups::supports(name, f);
    let lower = format!("{time_key}>=?");
    let upper = format!("{time_key}<=?");
    let mut conditions = vec!["true".to_string()];
    let mut args: Vec<&dyn duckdb::ToSql> = Vec::new();
    for (clause, value) in [
        (
            "project_id=?",
            f.project.as_ref().map(|v| v as &dyn duckdb::ToSql),
        ),
        (
            "instance_id=?",
            f.instance.as_ref().map(|v| v as &dyn duckdb::ToSql),
        ),
        (
            lower.as_str(),
            since
                .as_ref()
                .filter(|_| !use_rollups)
                .map(|v| v as &dyn duckdb::ToSql),
        ),
        (
            upper.as_str(),
            until
                .as_ref()
                .filter(|_| !use_rollups)
                .map(|v| v as &dyn duckdb::ToSql),
        ),
        ("model=?", f.model.as_ref().map(|v| v as &dyn duckdb::ToSql)),
    ] {
        if let Some(value) = value {
            conditions.push(clause.to_string());
            args.push(value);
        }
    }
    if let Some(provider) = &f.provider {
        conditions.push(if scope.materialized {
            "provider_family=?".to_string()
        } else {
            format!("({})=?", provider_sql())
        });
        args.push(provider);
    }
    if let Some(harness) = &f.harness {
        conditions.push(harness_match(if scope.materialized {
            "driver"
        } else {
            DRIVER
        }));
        args.extend([harness as &dyn duckdb::ToSql; 3]);
    }
    if let Some(status) = &f.status {
        conditions.push(status_match(name).to_string());
        args.push(status);
    }
    let filter = conditions.join(" AND ");
    let filter = filter.as_str();
    let expiry = (name == "usage/tools").then_some(content_cutoff);
    let bucket_input = use_rollups.then(|| {
        let status = f.status.is_some();
        let rollup_filter = if status {
            filter.replace(status_match(name), &crate::rollups::status_filter())
        } else {
            filter.to_string()
        };
        crate::rollups::scoped(&rollup_filter, since, until, expiry, status)
    });
    if use_rollups && (since.is_some() || until.is_some() || expiry.is_some()) {
        args.extend_from_within(..);
    }
    let mut rows=match name{
 _ if name!="data-quality" && bucket_input.is_some()=>crate::rollups::read(s,name,bucket_input.as_deref().unwrap(),&args)?,
 // Session-log hours are not provider turns, so they are never counted as records here.
 "overview"=>s.rows(&format!("SELECT json_object('kind',kind,'count',count(*))::VARCHAR FROM records WHERE {filter} AND NOT (kind='model_turn' AND capture_source IS NOT DISTINCT FROM 'session_logs') GROUP BY kind ORDER BY kind"),&args)?,
 "usage/efficiency"=>efficiency(s,filter,&args)?,
 // Session-log hours add their tokens but are never provider turns, so turn counts, coverage and latency leave them out.
 // Threads and sub-agents per model come in the same pass, so the Models page needs no query per model. A model is listed only when it ran.
 "models"=>s.rows(&format!("SELECT json_object('model',model,'calls',NULL,'observed_runs',count(*) FILTER(WHERE kind='run'),'observed_provider_turns',count(*) FILTER(WHERE kind='model_turn' AND capture_source IS DISTINCT FROM 'session_logs'),'session_log_blocks',count(*) FILTER(WHERE kind='model_turn' AND capture_source='session_logs'),'input_tokens',sum(CASE WHEN kind='model_turn' THEN input_tokens END),'cached_input_tokens',sum(CASE WHEN kind='model_turn' THEN cached_input_tokens END),'cache_write_tokens',sum(CASE WHEN kind='model_turn' THEN cache_write_tokens END),'cache_write_observed_turns',count(*) FILTER(WHERE kind='model_turn' AND capture_source IS DISTINCT FROM 'session_logs' AND cache_write_tokens IS NOT NULL),'output_tokens',sum(CASE WHEN kind='model_turn' THEN output_tokens END),'reasoning_tokens',sum(CASE WHEN kind='model_turn' THEN reasoning_tokens END),'total_tokens',sum(CASE WHEN kind='model_turn' THEN total_tokens END),'complete_usage_turns',count(*) FILTER(WHERE kind='model_turn' AND capture_source IS DISTINCT FROM 'session_logs' AND usage_status='complete'),'turns_with_usage',count(*) FILTER(WHERE kind='model_turn' AND capture_source IS DISTINCT FROM 'session_logs' AND (input_tokens IS NOT NULL OR cached_input_tokens IS NOT NULL OR output_tokens IS NOT NULL OR reasoning_tokens IS NOT NULL OR cache_write_tokens IS NOT NULL)),'median_latency_ms',median(duration_ms) FILTER(WHERE kind='model_turn' AND capture_source IS DISTINCT FROM 'session_logs'),'p95_latency_ms',quantile_cont(duration_ms,0.95) FILTER(WHERE kind='model_turn' AND capture_source IS DISTINCT FROM 'session_logs'),'observed_threads',count(*) FILTER(WHERE kind='thread'),'observed_agents',count(*) FILTER(WHERE kind='agent'),'capture_quality','partial')::VARCHAR FROM records WHERE kind IN ('run','model_turn','thread','agent') AND {filter} GROUP BY model HAVING count(*) FILTER(WHERE kind IN ('run','model_turn'))>0 ORDER BY count(*) FILTER(WHERE kind='run') DESC,model ASC NULLS LAST LIMIT 500"),&args)?,
 "activity/hourly"=>s.rows(&format!("SELECT json_object('hour',substr(occurred_at,1,13)||':00:00Z','prompts',count(*) FILTER(WHERE kind='prompt'))::VARCHAR FROM records WHERE (kind='prompt' OR (kind='model_turn' AND capture_source IS DISTINCT FROM 'session_logs')) AND {filter} GROUP BY substr(occurred_at,1,13) ORDER BY substr(occurred_at,1,13) LIMIT 500"),&args)?,
 "cost/coverage"=>s.rows(&format!("WITH cost_input AS (SELECT * FROM records WHERE kind='model_turn' AND {filter}), {} SELECT json_object('cost_status',cost_status,'count',count(*),'reconciled',count(*) FILTER (WHERE request_reconciliation='reconciled'),'unreconciled',count(*) FILTER (WHERE request_reconciliation='unreconciled'))::VARCHAR FROM costed GROUP BY cost_status ORDER BY cost_status",crate::read_model::cost_ctes(s)),&args)?,
 "cost/thread"=>return thread_cost(s, f, filter, &args),
 "usage/projects"|"usage/machines"=>{let dimension=if name=="usage/projects"{"project_id"}else{"instance_id"};s.rows(&format!("SELECT json_object('dimension','{dimension}','identity',{dimension},'observed_threads',count(*) FILTER(WHERE kind='thread'),'observed_prompts',count(*) FILTER(WHERE kind='prompt'),'observed_answers',count(*) FILTER(WHERE kind='answer'),'observed_runs',count(*) FILTER(WHERE kind='run'),'observed_provider_turns',count(*) FILTER(WHERE kind='model_turn' AND capture_source IS DISTINCT FROM 'session_logs'),'reported_turns',count(total_tokens) FILTER(WHERE kind='model_turn' AND capture_source IS DISTINCT FROM 'session_logs'),'observed_tool_calls',count(*) FILTER(WHERE kind='tool'),'observed_agents',count(*) FILTER(WHERE kind='agent'),'input_tokens',sum(CASE WHEN kind='model_turn' THEN input_tokens END),'output_tokens',sum(CASE WHEN kind='model_turn' THEN output_tokens END),'total_tokens',sum(CASE WHEN kind='model_turn' THEN total_tokens END),'capture_quality','partial')::VARCHAR FROM records WHERE {filter} AND {dimension}<>'' GROUP BY {dimension} ORDER BY count(*) FILTER(WHERE kind='prompt') DESC,{dimension} ASC LIMIT 500"),&args)?},
 "usage/tools"=>s.rows(&format!("SELECT json_object('name',coalesce(tool_name,'Tool not recorded'),'category',CASE WHEN count(DISTINCT tool_category)>1 THEN 'mixed' ELSE coalesce(min(tool_category),'unknown') END,'calls',count(*),'failed',count(*) FILTER(WHERE status='failed'),'statusKnown',count(status),'p50',median(duration_ms),'p95',quantile_cont(duration_ms,0.95),'max',max(duration_ms),'timed',count(duration_ms),'chars',coalesce(sum(redacted_characters),0),'capture_quality','partial')::VARCHAR FROM records WHERE kind='tool' AND {filter} GROUP BY tool_name ORDER BY count(*) DESC,tool_name LIMIT 500"),&args)?,
 // One row summarising every tool call in the window, so headline rates never come from a sample.
 "usage/tool-summary"=>s.rows(&format!("SELECT json_object('calls',count(*),'failed',count(*) FILTER(WHERE status='failed'),'statusKnown',count(status),'p50',median(duration_ms),'p95',quantile_cont(duration_ms,0.95),'timed',count(duration_ms),'shell',count(*) FILTER(WHERE tool_category='shell'),'exitKnown',count(*) FILTER(WHERE tool_category='shell' AND exit_code IS NOT NULL),'nonZero',count(*) FILTER(WHERE tool_category='shell' AND exit_code<>0),'capture_quality','partial')::VARCHAR FROM records WHERE kind='tool' AND {filter}"),&args)?,
 // Tool calls per hour by status, so the daily chart covers the whole window rather than the calls loaded.
 "usage/tool-hours"=>s.rows(&format!("SELECT json_object('hour',substr(occurred_at,1,13)||':00:00Z','completed',count(*) FILTER(WHERE status='completed'),'cancelled',count(*) FILTER(WHERE status='cancelled'),'failed',count(*) FILTER(WHERE status='failed'),'running',count(*) FILTER(WHERE status='running'),'unknown',count(*) FILTER(WHERE status IS NULL OR status NOT IN ('completed','cancelled','failed','running')))::VARCHAR FROM records WHERE kind='tool' AND {filter} GROUP BY substr(occurred_at,1,13) ORDER BY substr(occurred_at,1,13) LIMIT 500"),&args)?,
 // Field coverage of every tool call and the redaction categories of every tool call and sub-agent, so Data Quality never measures a sample.
 // Each count matches how the dashboard reads a record: an empty string is not a value, and an unknown category is not a category.
 "data-quality/fields"=>{
    let tools=s.rows(&format!("SELECT json_object('calls',count(*),'duration',count(elapsed_ms),'status',count(nullif(status,'')),'category',count(*) FILTER(WHERE nullif(tool_category,'') IS NOT NULL AND tool_category<>'unknown'),'shell',count(*) FILTER(WHERE tool_category='shell'),'exit',count(*) FILTER(WHERE tool_category='shell' AND exit_code IS NOT NULL))::VARCHAR FROM records WHERE kind='tool' AND {filter}"),&args)?;
    let categories=if scope.materialized { "redaction_categories" } else { "list_distinct(json_extract_string(preview_doc,'$.redaction_categories[*]'))" };
    let redactions=s.rows(&format!("SELECT json_object('category',category,'records',count(*))::VARCHAR FROM (SELECT unnest({categories}) category FROM records WHERE kind IN ('tool','agent') AND {filter}) WHERE nullif(category,'') IS NOT NULL GROUP BY category ORDER BY count(*) DESC,category"),&args)?;
    return Ok(json!({"tools":tools.into_iter().next(),"redactions":redactions,"capture_quality":"partial","null_semantics":"null means unavailable, never zero"}));
 },
 "data-quality"=>{let data=if let Some(input)=&bucket_input { crate::rollups::read(s,name,input,&args)? } else if scope.materialized && f.status.is_some() { scoped_quality_counts(s,filter,&args)? } else { s.rows(&format!("SELECT json_object('kind',kind,'capture_quality',capture_quality,'count',count(*))::VARCHAR FROM records WHERE {filter} GROUP BY kind,capture_quality ORDER BY kind,capture_quality"),&args)? };
 let checkpoints=s.rows("SELECT json_object('instance_id',instance_id,'source_updated_at',source_updated_at,'last_successful_sync_at',last_successful_sync_at)::VARCHAR FROM checkpoints ORDER BY instance_id",&[])?;
 let project_checkpoints=s.rows("SELECT json_object('instance_id',instance_id,'project_id',project_id,'source_updated_at',source_updated_at,'last_successful_sync_at',last_successful_sync_at)::VARCHAR FROM project_sync_checkpoints ORDER BY instance_id,project_id LIMIT 500",&[])?;
 let reports=s.rows("SELECT value FROM settings WHERE key LIKE 'import_report:%' ORDER BY key",&[])?;
 let progress=s.rows("SELECT value FROM settings WHERE key LIKE 'collector_progress:%' ORDER BY key",&[])?;
 let index=if scope.materialized { "records".to_string() } else { crate::cold::record_index_source(&s.conn)? };
 let orphan_scope=if f.model.is_none() && f.provider.is_none() && f.harness.is_none() && f.status.is_none() {
   index.as_str()
 } else {"records"};
 let mut orphan_filter=filter.to_string();
 let mut orphan_args=if use_rollups && (since.is_some() || until.is_some()) { args[..args.len()/2].to_vec() } else { args.clone() };
 if use_rollups {
    if let Some(ref since)=since { orphan_filter.push_str(" AND at_us>=?"); orphan_args.push(since); }
    if let Some(ref until)=until { orphan_filter.push_str(" AND at_us<=?"); orphan_args.push(until); }
 }
 let orphans:i64=if use_rollups && f.status.is_none() && f.model.is_none() && f.provider.is_none() && since.is_none() && until.is_none() {
   s.conn.query_row(&format!("SELECT coalesce(sum(n),0)::BIGINT FROM analytics_threads WHERE orphaned AND {filter}"),orphan_args.as_slice(),|r|r.get(0))?
 } else if scope.materialized && !s.conn.query_row(
     "SELECT EXISTS(FROM analytics_threads WHERE orphaned)", [], |r|r.get::<_,bool>(0),
 )? {
   0
 } else if scope.materialized {
   s.conn.query_row(&format!("SELECT count(*) FROM (SELECT DISTINCT instance_id,thread_id FROM analytics_threads WHERE orphaned) o
     JOIN (SELECT instance_id,thread_id FROM records WHERE kind<>'thread' AND {orphan_filter}) r USING(instance_id,thread_id)"),
     orphan_args.as_slice(),|r|r.get(0))?
 } else { s.conn.query_row(&format!("SELECT count(*) FROM (SELECT * FROM {orphan_scope} WHERE {orphan_filter}) r
   WHERE r.thread_id<>'' AND r.kind<>'thread' AND NOT EXISTS(
      SELECT 1 FROM {index} t WHERE t.kind='thread' AND t.instance_id=r.instance_id AND t.source_id=r.thread_id
   )"),orphan_args.as_slice(),|r|r.get(0))? };
 let mut report=json!({"data":data,"capture_quality":"partial","checkpoints":checkpoints,"project_checkpoints":project_checkpoints,"import_reports":reports,"sync_progress":progress,"missing_thread_relationships":orphans,"unavailable_fields":["first_token_at","historical_quota"],"partial_fields":["legacy_messages_without_terminal_runs","historical_tools","provider_turn_tokens","native_subagent_tokens","resolved_model","cost"],"quota_status":"unsupported_adapter","null_semantics":"null means unavailable, never zero"});
 if f.instance.is_some() || f.status.is_some() {
   report["scope_reason"]=json!("Record coverage follows the selected machine and run status. Collector checkpoints and import reports remain installation-wide across all machines and run statuses.");
   report["collection_scope"]=json!("installation");
 }
 return Ok(report);},
 "storage"=>{
    if f.instance.is_none() && f.status.is_none() {return s.logical_stats();}
    let mut result=if scope.materialized && f.status.is_none() && args.len()==1 {
      s.summary_stats(f.instance.as_deref())?
    } else {
      s.scoped_stats(filter,&args)?
    };
    result["scope_reason"]=json!("Logical records match the selected machine and run status. File sizes, archive segments, maintenance and event-history totals remain installation-wide across all machines and run statuses.");
    result["physical_scope"]=json!("installation");
    return Ok(result);
 },
 // The latest reading per provider and window. Once its reset has passed, what is left is unknown until the next reading.
 "quota/current"=>current_quota(s,clock)?,
 // One row per window that reset or will reset. The last reading before a reset is the most that is known to have been used.
 "quota/windows"=>quota_windows(s, clock)?,
 "quota/notifications"=>s.setting("quota:notifications").map(|v|serde_json::from_str(&v)).transpose()?.into_iter().collect(),
 // What T3 last heard from every harness about its limits, as read on the last sync.
 "quota/live"=>live_quota(s,clock)?,
 // Every time a provider refused work for a reached limit, grouped by the reset it was waiting for.
 "quota/resets"=>s.rows("SELECT json_object('provider',provider,'window',window_kind,'reset_at',reset_at,'first_hit_at',min(happened_at),'last_hit_at',max(happened_at),'hits',count(*),'capture_quality','partial')::VARCHAR FROM quota_events GROUP BY provider,window_kind,reset_at ORDER BY min(happened_at) DESC NULLS LAST,provider,window_kind NULLS LAST,reset_at NULLS LAST LIMIT 200",&[])?,
 "quota/samples"=>s.rows("SELECT json_object('provider',provider,'window',window_kind,'sampled_at',sampled_at,'used_percentage',used_percent,'reset_at',reset_at)::VARCHAR FROM quota_samples WHERE (? IS NULL OR runtrace_time_us(sampled_at)>=runtrace_time_us(?)) AND (? IS NULL OR runtrace_time_us(sampled_at)<=runtrace_time_us(?)) ORDER BY sampled_at,provider,window_kind,reset_at NULLS LAST",&[&f.since,&f.since,&f.until,&f.until])?,
 "projects"|"threads"|"tool-calls"|"agents"|"model-turns"|"search"|"timeline"=>{
    let timeline_kind=if name=="timeline"{f.kind.clone().unwrap_or_default()}else{String::new()};
    let kind=match name{"projects"=>"project","threads"=>"thread","tool-calls"=>"tool","agents"=>"agent","model-turns"=>"model_turn",_=>timeline_kind.as_str()};
    let limit=f.limit.unwrap_or(100);
    let offset=f.offset.unwrap_or(0);
    let full=f.include_content.unwrap_or(name=="timeline");
    let pattern=f.q.as_ref().map(|q|format!("%{q}%"));
    let mut a=args.clone();
    let projection=if full {
      "data".to_string()
    } else {
      // The stored list view, so a page never reads the full documents. Opening the database fills it for every row, and each write stores it.
      "CASE WHEN kind='model_turn' THEN json_merge_patch(preview_doc::JSON,json_object('total_tokens',CASE WHEN usage_status='complete' THEN total_tokens ELSE NULL END)) ELSE preview_doc::JSON END".to_string()
    };
    let with_turn_cost=kind=="model_turn" || kind.is_empty();
    let cost_projection=if with_turn_cost {format!(",'_cost',{}",cost::turn_json())} else {String::new()};
    // A lean turn carries what a chart and a list need: the token columns, the model, the provider worked out here, and how long it ran.
    let lean_turn=kind=="model_turn" && f.shape.as_deref()==Some("lean");
    let driver=if scope.materialized {"driver"} else {DRIVER};
    let lean=|| format!("json_object('id',id,'source_id',source_id,'kind',kind,'instance_id',instance_id,'project_id',project_id,'thread_id',thread_id,'run_id',run_id,'occurred_at',occurred_at,'capture_quality',capture_quality,'data',json_object('provider',{driver},'model',nullif(model,''),'resolved_model',resolved_model,'status',status,'usage_status',usage_status,'usage_scope',usage_scope,'usage_source',usage_source,'has_subagents',has_subagents,'duration_ms',elapsed_ms,'input_tokens',input_tokens,'cached_input_tokens',cached_input_tokens,'cache_write_tokens',cache_write_tokens,'output_tokens',output_tokens,'reasoning_tokens',reasoning_tokens,'total_tokens',CASE WHEN usage_status='complete' THEN total_tokens END,{}))::VARCHAR",cost::turn_fields());
    let metadata="'id',id,'source_id',source_id,'kind',kind,'instance_id',instance_id,'project_id',project_id,'thread_id',thread_id,'run_id',run_id,'occurred_at',occurred_at,'source_updated_at',source_updated_at,'capture_quality',capture_quality,'capture_source',capture_source,'source_version',source_version,'captured_at',captured_at,'payload_hash',payload_hash";
    let full_fields=if full {format!("json_object({metadata}{cost_projection})::VARCHAR,data::VARCHAR,total_tokens,usage_status")} else {format!("json_object({metadata}{cost_projection},'data',{projection})::VARCHAR")};
    let fields=if lean_turn {lean()} else {full_fields};
    let read=|sql:&str,args:&[&dyn duckdb::ToSql]| if full && !lean_turn {full_record_rows(s,sql,args)} else {s.rows(sql,args)};
    let mut predicate=if name=="threads" && f.status.is_some() {
      let relation=if scope.materialized {
        format!("(instance_id,source_id) IN (SELECT (related_instance,key_value)
           FROM analytics_run_status_keys WHERE key_kind=1 AND {})",crate::rollups::status_filter())
      } else {
        THREAD_RUN_STATUS.to_string()
      };
      filter.replace(STATUS_MATCH,&relation)
    } else {
      filter.to_string()
    };
    if !kind.is_empty() {
      predicate.push_str(" AND kind=?");
      a.push(&kind);
    }
    if let Some(id) = &f.id && !scope.materialized {
      predicate.push_str(" AND (source_id=? OR thread_id=?)");
      a.extend([id as &dyn duckdb::ToSql,id]);
    }
    if let Some(pattern) = &pattern {
      predicate.push_str(" AND search_text LIKE lower(?)");
      a.push(pattern);
    }
    let signature=if scope.materialized { f.q.as_deref().and_then(crate::search_index::needle) } else { None };
    if let Some(ref signature)=signature {
      predicate.push_str(" AND (search_signature & CAST(? AS UHUGEINT))=CAST(? AS UHUGEINT)");
      a.extend([signature as &dyn duckdb::ToSql, signature]);
    }
    if let Some((ref at, ref id)) = boundary {
      let key = format!("coalesce({time_key},CAST('{NULL_PAGE_TIME}' AS BIGINT))");
      predicate.push_str(&format!(" AND ({key}<? OR ({key}=? AND id>?))"));
      a.extend([at as &dyn duckdb::ToSql, at, id]);
    }
    let mut page_source="records".to_string();
    let mut fetch_source="records".to_string();
    if let Some(id)=f.id.as_ref().filter(|_| scope.materialized) {
        // Keep additional filters above the identity lookups. DuckDB uses the
        // single-column ART indexes only when these scans have one predicate.
        page_source="(SELECT * FROM (SELECT * FROM records WHERE source_id=? OFFSET 0)
            UNION ALL SELECT * FROM (SELECT * FROM records WHERE thread_id=? OFFSET 0)
            WHERE source_id IS DISTINCT FROM ?)".to_string();
        a.splice(..0,[id as &dyn duckdb::ToSql,id,id]);
    }
    if !scope.materialized && f.status.is_none() && f.harness.is_none() && f.id.is_none()
        && let Some(latest_cold) = crate::cold::latest_cold_record(s, kind)?
        && since.is_none_or(|since| since <= latest_cold)
        && until.is_none_or(|until| until > latest_cold) {
        // If the whole requested page is strictly newer than every eligible
        // archive row, its ordering and selection can use just native records.
        let last = limit as i64 + offset as i64 - 1;
        let mut args = a.clone();
        args.extend([&latest_cold as &dyn duckdb::ToSql, &last]);
        let native = format!("{}.main.records", crate::cold::quoted_catalog(&s.conn)?);
        if s.conn.query_row(&format!(
            "SELECT EXISTS(SELECT 1 FROM {native} WHERE {predicate}
                          AND runtrace_time_us(occurred_at)>? LIMIT 1 OFFSET ?)"
        ), args.as_slice(), |row| row.get(0))? {
            fetch_source=native.clone();
            page_source=native;
        }
    }
    let indexed_search=scope.materialized && name=="search" && pattern.is_some() && f.id.is_none();
    // Measured narrow late-fetch helps small tool pages. Large IN lists force
    // costly random reads. Bulk pages materialize narrow IDs, then join once;
    // this keeps large JSON out of the offset TopN memory at the shared budget.
    if indexed_search || (scope.materialized && !lean_turn && (full || (name=="timeline" && f.id.is_some()))) {
      let ids:Vec<String>=if indexed_search {
        crate::search_index::page(&s.conn,&predicate,&a,f,(since,until),content_cutoff)?
      } else {
        a.extend([&limit as &dyn duckdb::ToSql,&offset]);
        let sql=format!("SELECT id FROM {page_source} WHERE {predicate} ORDER BY {time_key} DESC NULLS LAST,id LIMIT ? OFFSET ?");
        s.conn.prepare(&sql)?.query_map(a.as_slice(),|r|r.get(0))?.collect::<duckdb::Result<_>>()?
      };
      if ids.is_empty() { vec![] } else {
        let (source, order)=if full {
          (crate::cold::source_for(&s.conn,"records",s.content_retention_days,&crate::cold::RecordScope {ids:&ids,content_cutoff:Some(content_cutoff),..Default::default()})?,
           "ORDER BY runtrace_time_us(occurred_at) DESC NULLS LAST,id")
        } else {
          ("records".to_string(),"ORDER BY at_us DESC NULLS LAST,id")
        };
        let placeholders=std::iter::repeat_n("?",ids.len()).collect::<Vec<_>>().join(",");
        let mut selected:Vec<&dyn duckdb::ToSql>=ids.iter().map(|id|id as &dyn duckdb::ToSql).collect();
        let selection=format!("SELECT * FROM {source} WHERE id IN ({placeholders})");
        if with_turn_cost {
          selected.extend_from_within(..);
          let scope=indexed_cost_scope(&selection,&placeholders);
          read(&format!("{scope} SELECT {fields} FROM costed {order}"),&selected)?
        } else {
          read(&format!("SELECT {fields} FROM ({selection}) page {order}"),&selected)?
        }
      }
    } else {
      a.extend([&limit as &dyn duckdb::ToSql,&offset]);
      if name=="tool-calls" && limit<=100 {
      let sql=format!("SELECT id FROM {page_source} WHERE {predicate} ORDER BY {time_key} DESC NULLS LAST,id LIMIT ? OFFSET ?");
      let ids:Vec<String>=s.conn.prepare(&sql)?.query_map(a.as_slice(),|r|r.get(0))?.collect::<duckdb::Result<_>>()?;
      if ids.is_empty() { vec![] } else {
        let placeholders=std::iter::repeat_n("?",ids.len()).collect::<Vec<_>>().join(",");
        let selected:Vec<&dyn duckdb::ToSql>=ids.iter().map(|id|id as &dyn duckdb::ToSql).collect();
        read(&format!("SELECT {fields} FROM {fetch_source} WHERE id IN ({placeholders}) ORDER BY {time_key} DESC NULLS LAST,id"),&selected)?
      }
    } else if scope.materialized && f.id.is_none() && limit>=1000
        && matches!(name,"agents"|"threads"|"model-turns"|"tool-calls") {
      // Keep wide previews and turn facts out of the TopN. The position is
      // valid for the entire read snapshot, even when a writer corrects a row.
      let selection=format!("SELECT analytics_page_row FROM records WHERE {predicate}
          ORDER BY {time_key} DESC NULLS LAST,id LIMIT ? OFFSET ?");
      let page=format!("SELECT records.* FROM records SEMI JOIN ({selection}) picked USING(analytics_page_row) WHERE kind=?");
      a.push(&kind);
      if with_turn_cost {
        read(&format!("WITH cost_input AS ({page}), {} SELECT {fields} FROM costed
            ORDER BY {time_key} DESC NULLS LAST,id",crate::read_model::COST_CTE),&a)?
      } else {
        read(&format!("SELECT {fields} FROM ({page}) page ORDER BY {time_key} DESC NULLS LAST,id"),&a)?
      }
    } else if name=="tool-calls" && scope.materialized {
      read(&format!("SELECT {fields} FROM (SELECT * FROM {page_source} WHERE {predicate}
          ORDER BY {time_key} DESC NULLS LAST,id LIMIT ? OFFSET ?) page ORDER BY {time_key} DESC NULLS LAST,id"),&a)?
    } else if name=="tool-calls" {
      read(&format!("WITH selected_page AS MATERIALIZED (SELECT id FROM {page_source} WHERE {predicate} ORDER BY {time_key} DESC NULLS LAST,id LIMIT ? OFFSET ?) SELECT {fields} FROM {page_source} JOIN selected_page USING(id) ORDER BY {time_key} DESC NULLS LAST,id"),&a)?
    } else if with_turn_cost {
      read(&format!("WITH cost_input AS (SELECT * FROM {page_source} WHERE {predicate} ORDER BY {time_key} DESC NULLS LAST,id LIMIT ? OFFSET ?), {} SELECT {fields} FROM costed ORDER BY {time_key} DESC NULLS LAST,id",crate::read_model::cost_ctes(s)),&a)?
    } else {
      read(&format!("SELECT {fields} FROM (SELECT * FROM {page_source} WHERE {predicate} ORDER BY {time_key} DESC NULLS LAST,id LIMIT ? OFFSET ?) page ORDER BY {time_key} DESC NULLS LAST,id"),&a)?
      }
    }
 },
 _=>anyhow::bail!("Unknown analytics operation")};
    for row in &mut rows {
        if let Some(Value::Object(cost)) = row.as_object_mut().and_then(|row| row.remove("_cost"))
            && let Some(data) = row["data"].as_object_mut()
        {
            data.extend(cost);
        }
    }
    if !rows.is_empty() && !use_rollups {
        add_cost_totals(s, name, f, filter, &args, &mut rows)?;
    }
    let next = if f.cursor.is_some() {
        Some(
            rows.last()
                .filter(|_| rows.len() == f.limit.unwrap_or(100) as usize)
                .and_then(|row| {
                    let id = row["id"].as_str()?;
                    let at = row["occurred_at"]
                        .as_str()
                        .and_then(crate::storage::parse_time)
                        .map_or(NULL_PAGE_TIME, |time| time.timestamp_micros());
                    Some(format!("{at}:{id}"))
                }),
        )
    } else {
        None
    };
    let mut result = json!({"limit":f.limit.unwrap_or(100),"offset":f.offset.unwrap_or(0),"timezone":"UTC","capture_quality":"partial","null_semantics":"null means unavailable, never zero"});
    result["data"] = Value::Array(rows);
    if let Some(next) = next {
        result["next_cursor"] = json!(next);
    }
    if name.starts_with("quota/") && (f.instance.is_some() || f.status.is_some()) {
        result["scope"] = json!("installation");
        result["scope_reason"] = json!(
            "Quota readings and alert status remain installation-wide across all machines and run statuses. They are not attributed to individual runs."
        );
    }
    Ok(result)
}

fn add_cost_totals(
    s: &Store,
    name: &str,
    f: &Filter,
    filter: &str,
    args: &[&dyn duckdb::ToSql],
    rows: &mut [Value],
) -> Result<()> {
    let (key_sql, fields) = match name {
        "overview" => ("json_array(kind)", &["kind"][..]),
        "models" => ("json_array(model)", &["model"][..]),
        "activity/hourly" => (
            "json_array(substr(occurred_at,1,13)||':00:00Z')",
            &["hour"][..],
        ),
        "usage/projects" => ("json_array(project_id)", &["identity"][..]),
        "usage/machines" => ("json_array(instance_id)", &["identity"][..]),
        "projects" => (
            "json_array(instance_id,project_id)",
            &["instance_id", "source_id"][..],
        ),
        "threads" => (
            "json_array(instance_id,thread_id)",
            &["instance_id", "source_id"][..],
        ),
        _ => return Ok(()),
    };
    let keys: Vec<_> = rows
        .iter()
        .map(|row| fields.iter().map(|k| &row[*k]).collect::<Vec<_>>())
        .collect();
    let keys = serde_json::to_string(&keys)?;
    let mut params = args.to_vec();
    let summary_source =
        if s.analytics_ready() && f.since.is_none() && f.until.is_none() && f.harness.is_none() {
            match (name, f.status.is_some()) {
                ("threads", true) => Some(("analytics_status_thread_costs", "thread_id", "true")),
                ("threads", false) => Some(("analytics_thread_costs", "thread_id", "true")),
                ("projects", true) => Some((
                    "analytics_status_hours",
                    "project_id",
                    "kind='model_turn' AND capture_source IS DISTINCT FROM 'session_logs'",
                )),
                ("projects", false) => Some((
                    "analytics_hours",
                    "project_id",
                    "kind='model_turn' AND capture_source IS DISTINCT FROM 'session_logs'",
                )),
                _ => None,
            }
        } else {
            None
        };
    let single_id = (rows.len() == 1)
        .then(|| rows[0]["source_id"].as_str())
        .flatten();
    let turn_filter = if f.status.is_some() {
        std::borrow::Cow::Owned(filter.replace(STATUS_MATCH, TURN_RUN_STATUS))
    } else {
        std::borrow::Cow::Borrowed(filter)
    };
    let sql = if let Some((table, dimension, kind_filter)) = summary_source {
        let filter = if f.status.is_some() {
            filter.replace(STATUS_MATCH, &crate::rollups::status_filter())
        } else {
            filter.to_string()
        };
        let table = if let Some(ref id) = single_id {
            params.insert(0, id);
            format!("(SELECT * FROM {table} WHERE {dimension}=? OFFSET 0)")
        } else {
            table.to_string()
        };
        params.push(&keys);
        format!(
            "WITH h AS (SELECT * FROM {table} WHERE {kind_filter} AND {filter}), selected AS (
               SELECT json_extract_string(k,'$[0]') wanted_instance,json_extract_string(k,'$[1]') identity
               FROM unnest(json_extract(?,'$[*]')) page(k)
             )
             SELECT json_object('key', {key_sql}::VARCHAR, 'total', {})::VARCHAR FROM h
             SEMI JOIN selected ON h.instance_id=selected.wanted_instance AND h.{dimension}=selected.identity
             GROUP BY h.instance_id,h.{dimension}",
            cost::bucket_totals_json()
        )
    } else if s.analytics_ready() && name == "threads" {
        params.insert(0, &keys);
        format!(
            "WITH selected AS (
                SELECT json_extract_string(k,'$[0]') instance_id,json_extract_string(k,'$[1]') thread_id
                FROM unnest(json_extract(?,'$[*]')) page(k)
            ), cost_input AS (
                SELECT r.* FROM (SELECT * FROM records
                    WHERE kind='model_turn' AND capture_source IS DISTINCT FROM 'session_logs' AND {turn_filter}
                ) r SEMI JOIN selected USING(instance_id,thread_id)
            ), {}
            SELECT json_object('key',{key_sql}::VARCHAR,'total',{})::VARCHAR
            FROM costed GROUP BY instance_id,thread_id",
            crate::read_model::cost_ctes(s),
            cost::totals_json()
        )
    } else {
        params.push(&keys);
        format!(
            "WITH cost_input AS (
           SELECT *, {key_sql}::VARCHAR AS cost_group FROM records
           WHERE kind='model_turn' AND capture_source IS DISTINCT FROM 'session_logs' AND {turn_filter}
             AND {key_sql}::VARCHAR IN (SELECT unnest(json_extract(?,'$[*]'))::VARCHAR)
         ), {}
         SELECT json_object('key',cost_group,'total',{})::VARCHAR FROM costed GROUP BY cost_group",
            crate::read_model::cost_ctes(s),
            cost::totals_json()
        )
    };
    let totals = s.rows(&sql, &params)?;
    let mut by_key: std::collections::HashMap<_, _> = totals
        .into_iter()
        .filter_map(|mut row| Some((row["key"].as_str()?.to_owned(), row["total"].take())))
        .collect();
    for row in rows {
        let key = serde_json::to_string(&fields.iter().map(|k| &row[*k]).collect::<Vec<_>>())?;
        let target = if matches!(name, "threads" | "projects") {
            &mut row["data"]
        } else {
            row
        };
        if let Some(target) = target.as_object_mut() {
            let Value::Object(total) = by_key.remove(&key).unwrap_or_else(cost::empty_totals)
            else {
                unreachable!("cost totals object");
            };
            target.extend(total);
        }
    }
    Ok(())
}

fn indexed_cost_scope(input: &str, placeholders: &str) -> String {
    format!(
        "WITH cost_input AS ({input}), costed AS (
           SELECT i.*,c.* EXCLUDE(id,payload_hash) FROM cost_input i LEFT JOIN (
             SELECT * FROM analytics_costs WHERE id IN ({placeholders}) OFFSET 0
           ) c USING(id,payload_hash))"
    )
}

fn thread_cost(s: &Store, f: &Filter, filter: &str, args: &[&dyn duckdb::ToSql]) -> Result<Value> {
    let mut args = args.to_vec();
    args.insert(0, &f.id);
    let (source, predicate) = if s.analytics_ready() {
        ("(SELECT * FROM records WHERE thread_id=? OFFSET 0)", "true")
    } else {
        ("records", "thread_id=?")
    };
    let criteria = format!(
        "{predicate} AND {filter}
        AND kind IN ('model_turn','run','tool') AND capture_source IS DISTINCT FROM 'session_logs'"
    );
    let scope = format!(
        "WITH cost_input AS (SELECT * FROM {source} WHERE {criteria}), {}",
        crate::read_model::cost_ctes(s)
    );
    let summary_sql = if s.analytics_ready()
        && f.since.is_none()
        && f.until.is_none()
        && f.harness.is_none()
        && f.status.is_none()
    {
        format!(
            "SELECT {}::VARCHAR FROM (SELECT * FROM analytics_thread_costs WHERE thread_id=? OFFSET 0) WHERE {filter}",
            cost::bucket_totals_json()
        )
    } else {
        format!(
            "{scope} SELECT {}::VARCHAR FROM costed WHERE kind='model_turn'",
            cost::totals_json()
        )
    };
    let summary = s.rows(&summary_sql, &args)?;
    let limit = f.limit.unwrap_or(100);
    let offset = f.offset.unwrap_or(0);
    args.extend([&limit as &dyn duckdb::ToSql, &offset]);
    let projection = format!("SELECT json_object(
        'kind',kind,'id',source_id,'instance_id',instance_id,'run_id',nullif(run_id,''),
        'occurred_at',occurred_at,'status',status,'model',coalesce(nullif(resolved_model,''),model),
        'provider_turn_id',CASE WHEN kind='model_turn' THEN source_id ELSE json_extract_string(preview_doc,'$.provider_turn_id') END,
        'attempt_ordinal',json_extract(preview_doc,'$.attempt_ordinal'),
        'tool_name',tool_name,'attempts',json_extract(preview_doc,'$.attempts'),
        'cost_usd',CASE WHEN kind='model_turn' THEN units_total * 0.0000000001::DECIMAL(11,10) END,
        'turn_cost',{}
      )::VARCHAR FROM costed", cost::turn_json());
    let rows = if s.analytics_ready() {
        let sql = format!(
            "SELECT id FROM {source} WHERE {criteria}
            ORDER BY at_us DESC NULLS LAST,id LIMIT ? OFFSET ?"
        );
        let ids: Vec<String> = s
            .conn
            .prepare(&sql)?
            .query_map(args.as_slice(), |row| row.get(0))?
            .collect::<duckdb::Result<_>>()?;
        if ids.is_empty() {
            Vec::new()
        } else {
            let placeholders = std::iter::repeat_n("?", ids.len())
                .collect::<Vec<_>>()
                .join(",");
            let input = format!("SELECT * FROM records WHERE id IN ({placeholders})");
            let scope = indexed_cost_scope(&input, &placeholders);
            let mut selected: Vec<&dyn duckdb::ToSql> = ids.iter().map(|id| id as _).collect();
            selected.extend_from_within(..);
            s.rows(
                &format!("{scope} {projection} ORDER BY at_us DESC NULLS LAST,id"),
                &selected,
            )?
        }
    } else {
        s.rows(&format!("{scope} {projection} ORDER BY runtrace_time_us(occurred_at) DESC NULLS LAST,id LIMIT ? OFFSET ?"), &args)?
    };
    Ok(
        json!({"data":rows,"summary":summary.into_iter().next(),"limit":limit,"offset":offset,
        "currency":"USD","capture_quality":"partial","tool_cost_status":"unavailable",
        "null_semantics":"null means unavailable, never zero"}),
    )
}

/// Ratios of captured work, with separate denominators for supported coverage.
/// A conversation's run ordinal does not measure retries. Only explicit attempt
/// ordinals count, and a missing ordinal makes that thread's retry rate unknown.
fn efficiency(s: &Store, filter: &str, args: &[&dyn duckdb::ToSql]) -> Result<Vec<Value>> {
    let attempts = if s.analytics_ready() {
        "attempt_coverage AS coverage, reattempts, steering"
    } else {
        "CASE WHEN kind='run' THEN json_extract_string(preview_doc,'$.attempts.coverage') END coverage,
      CASE WHEN kind='run' THEN try_cast(json_extract_string(preview_doc,'$.attempts.reattempts') AS BIGINT) END reattempts,
      CASE WHEN kind='run' THEN try_cast(json_extract_string(preview_doc,'$.attempts.steering_restarts') AS BIGINT) END steering"
    };
    s.rows(
        &format!(
            r#"
WITH scoped AS MATERIALIZED (
    SELECT instance_id,thread_id,run_id,kind,capture_source,
      {attempts}
    FROM records WHERE kind IN ('run','model_turn','tool') AND {filter}
), run_usage AS (
    SELECT nullif(run_id,'') IS NOT NULL linked, count(*) FILTER(WHERE kind='tool') tools,
      count(*) FILTER(WHERE kind='model_turn') provider_turns
    FROM scoped
    WHERE kind='tool' OR (kind='model_turn' AND capture_source IS DISTINCT FROM 'session_logs')
    GROUP BY instance_id,run_id
), thread_attempts AS (
    SELECT instance_id,thread_id,count(*) runs,
      count(*) FILTER(WHERE coverage='complete') covered_runs,
      sum(reattempts) reattempts,sum(steering) steering
    FROM scoped WHERE kind='run' AND nullif(thread_id,'') IS NOT NULL GROUP BY instance_id,thread_id
), attempt_totals AS (
    SELECT coalesce(sum(runs),0) runs,coalesce(sum(covered_runs),0) covered_runs,count(*) threads,
      count(*) FILTER(WHERE runs=covered_runs) covered_threads,
      sum(reattempts) FILTER(WHERE runs=covered_runs) reattempts,
      sum(steering) FILTER(WHERE runs=covered_runs) steering FROM thread_attempts
), totals AS (
    SELECT coalesce(sum(tools),0) tools,coalesce(sum(provider_turns),0) provider_turns,
      coalesce(sum(tools) FILTER(WHERE linked AND provider_turns>0),0) linked_tools,
      coalesce(sum(provider_turns) FILTER(WHERE linked),0) linked_turns
    FROM run_usage
)
SELECT json_object('tools',tools,'provider_turns',provider_turns,
    'linked_tools',linked_tools,'linked_turns',linked_turns,
    'tools_per_turn',linked_tools*1.0/nullif(linked_turns,0),
    'runs',runs,'covered_runs',covered_runs,'threads',threads,'covered_threads',covered_threads,
    'reattempts',reattempts,'steering_restarts',steering,
    'retries_per_thread',reattempts*1.0/nullif(covered_threads,0),
    'capture_quality','partial')::VARCHAR FROM totals CROSS JOIN attempt_totals
"#
        ),
        args,
    )
}

// DuckDB's JSON object builder retains large parsed documents for an entire
// vector. Read bounded full documents as strings and assemble the API envelope
// one row at a time, preserving null-token and ciphertext-exclusion semantics.
fn full_record_rows(s: &Store, sql: &str, args: &[&dyn duckdb::ToSql]) -> Result<Vec<Value>> {
    let started = std::time::Instant::now();
    let mut stmt = s.conn.prepare(sql)?;
    let rows = stmt.query_map(args, |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<i64>>(2)?,
            r.get::<_, Option<String>>(3)?,
        ))
    })?;
    crate::storage::decode_rows(rows, started, |(metadata, data, tokens, status)| {
        let mut metadata: Value = serde_json::from_str(&metadata)?;
        let mut data: Value = serde_json::from_str(data.as_deref().unwrap_or("null"))?;
        if !data.is_object() {
            data = json!({});
        }
        let object = data.as_object_mut().unwrap();
        object.remove("content_ciphertext");
        object.remove("repository_path_encrypted");
        if metadata["kind"] == "model_turn" {
            match tokens.filter(|_| status.as_deref() == Some("complete")) {
                Some(tokens) => {
                    object.insert("total_tokens".into(), json!(tokens));
                }
                None => {
                    object.remove("total_tokens");
                }
            }
        }
        metadata["data"] = data;
        Ok(metadata)
    })
}

/// Readings no further apart than this, starting and ending this close to a window's edges, watched the whole window.
const COVERED_GAP_MS: i64 = crate::quota::MAX_READING_GAP_MS;

/// A finished window is complete when its readings cover it from start to end, so the last one before the reset is close
/// to what was really left. Anything less is partial: more may have been used between readings.
fn quota_windows(s: &Store, clock: chrono::DateTime<chrono::Utc>) -> Result<Vec<Value>> {
    let now = clock.timestamp_micros();
    let source = if s.analytics_ready() {
        "analytics_quota_windows".to_string()
    } else {
        format!(
            "({})",
            crate::quota::window_counts("quota_samples", "quota_events")
        )
    };
    let rows = s.rows(
        &format!(
            "WITH windows AS (
           SELECT *,runtrace_time_us(reset_at)<={now} OR next_window_at IS NOT NULL ended,
             CASE WHEN runtrace_time_us(reset_at)>{now} THEN next_window_at END ended_early_at
           FROM {source} ORDER BY reset_at DESC NULLS LAST,provider,window_kind LIMIT 200
         )
         SELECT json_object('provider',provider,'window',window_kind,'reset_at',reset_at,
            'ended',ended,'ended_early_at',ended_early_at,'peak_used_percentage',peak,
            'unused_percentage_before_reset',CASE WHEN ended THEN 100-last_used END,
            'first_sample_at',first_at,'last_sample_at',last_at,'samples',n,
            'window_minutes',window_minutes,'sample_times',times,'limit_hits',limit_hits)::VARCHAR
         FROM windows ORDER BY reset_at DESC NULLS LAST,provider,window_kind"
        ),
        &[],
    )?;
    window_coverage(s, rows, clock.timestamp_millis())
}

fn window_coverage(s: &Store, rows: Vec<Value>, now: i64) -> Result<Vec<Value>> {
    let power: Value = s
        .setting("quota:power")
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null);
    let sleep = power["intervals"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let ms = |v: &Value| {
        v.as_str()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .map(|d| d.timestamp_millis())
    };
    Ok(rows
        .into_iter()
        .map(|mut r| {
            let reset = ms(&r["reset_at"]);
            let end = ms(&r["ended_early_at"]).or(reset);
            let start = reset
                .zip(r["window_minutes"].as_i64())
                .filter(|(_, m)| *m > 0)
                .and_then(|(reset, m)| reset.checked_sub(m.checked_mul(60_000)?));
            let times: Vec<i64> = r["sample_times"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(ms)
                .collect();
            let gaps = start
                .zip(end)
                .map(|(start, end)| {
                    crate::quota::reading_gaps(
                        &times,
                        start,
                        if r["ended"] == true {
                            end
                        } else {
                            end.min(now)
                        },
                        sleep,
                    )
                })
                .unwrap_or_default();
            let mut reasons = vec![];
            if r["ended"] != true {
                reasons.push("window_still_running");
            }
            if start.is_none() || end.is_none() {
                reasons.push("window_length_unreported");
            }
            if !gaps.is_empty() {
                reasons.push("missing_readings");
            }
            let complete = r["ended"] == true
                && start.zip(end).is_some_and(|(start, end)| {
                    let samples: Vec<crate::quota::Sample> = times
                        .iter()
                        .copied()
                        .map(|at| crate::quota::Sample {
                            sampled_at: at,
                            reset_at: end,
                            remaining_percentage: Some(0.0),
                            valid: true,
                        })
                        .collect();
                    crate::quota::reset_window(&samples, start, end, COVERED_GAP_MS).complete
                });
            if let Some(o) = r.as_object_mut() {
                o.remove("sample_times");
                o.insert("gaps".into(), json!(gaps));
                o.insert("coverage_reasons".into(), json!(reasons));
                o.insert(
                    "capture_quality".into(),
                    json!(if complete { "complete" } else { "partial" }),
                );
            }
            r
        })
        .collect())
}

fn current_quota(s: &Store, clock: chrono::DateTime<chrono::Utc>) -> Result<Vec<Value>> {
    let mut rows = current_quota_rows(s, clock, None)?;
    if !rows.is_empty() {
        let history = crate::quota_forecast::History::load_for(s, clock, None)?;
        for row in &mut rows {
            let provider = row["provider"].as_str().unwrap_or_default().to_string();
            let sampled = row["sampled_at"]
                .as_str()
                .and_then(crate::storage::parse_time);
            history.enrich(row, &provider, sampled, clock, &[])?;
        }
    }
    Ok(rows)
}

pub(crate) fn current_quota_rows(
    s: &Store,
    clock: chrono::DateTime<chrono::Utc>,
    provider: Option<&str>,
) -> Result<Vec<Value>> {
    let now = clock.timestamp_micros();
    s.rows(&format!("SELECT json_object('provider',provider,'window',window_kind,'used_percentage',used_percent,'remaining_percentage',CASE WHEN runtrace_time_us(reset_at)>{now} THEN 100-used_percent END,'reset_at',reset_at,'reset_passed',runtrace_time_us(reset_at)<={now},'window_minutes',window_minutes,'sampled_at',sampled_at,'plan',plan,'source',source,'capture_quality','partial')::VARCHAR FROM (SELECT *,row_number() OVER (PARTITION BY provider,window_kind ORDER BY sampled_at DESC) rn FROM quota_samples WHERE (? IS NULL OR provider=?)) WHERE rn=1 ORDER BY provider,window_kind"),&[&provider,&provider])
}

/// The live snapshot the collector keeps, one row per harness, each carrying when it was read.
fn live_quota(s: &Store, clock: chrono::DateTime<chrono::Utc>) -> Result<Vec<Value>> {
    let mut rows = live_quota_rows(s).unwrap_or_default();
    if !rows.is_empty() {
        let history = crate::quota_forecast::History::load_for(s, clock, None)?;
        for harness in &mut rows {
            let provider = harness["quota_key"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let sampled = harness["checked_at"]
                .as_str()
                .and_then(crate::storage::parse_time);
            for row in harness["windows"].as_array_mut().into_iter().flatten() {
                history.enrich(row, &provider, sampled, clock, &[])?;
            }
        }
    }
    Ok(rows)
}

pub(crate) fn live_quota_rows(s: &Store) -> Result<Vec<Value>> {
    let saved: Option<String> = s
        .conn
        .prepare_cached("SELECT value FROM settings WHERE key=?")?
        .query_row([crate::quota_sources::LIVE], |row| row.get(0))
        .optional()?;
    let Some(saved) = saved else {
        return Ok(vec![]);
    };
    let mut value: Value = serde_json::from_str(&saved)?;
    let read_at = value["read_at"].take();
    let mut rows: Vec<Value> =
        serde_json::from_value(value["harnesses"].take()).unwrap_or_default();
    for harness in &mut rows {
        harness["read_at"] = read_at.clone();
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyset_pages_keep_timestamp_ties_and_cold_details() {
        let temp = tempfile::tempdir().unwrap();
        let mut config: crate::config::Config =
            toml::from_str(include_str!("../../../config/default.toml")).unwrap();
        config.storage.duckdb_path = temp.path().join("test.duckdb").to_string_lossy().into();
        config.storage.archive_path = temp.path().join("archive").to_string_lossy().into();
        let store = Store::open(&config).unwrap();
        for (id, at) in [
            ("a", "2020-01-02T00:00:00Z"),
            ("b", "2020-01-02T01:00:00+01:00"),
            ("c", "2020-01-01T00:00:00Z"),
            ("d", "legacy-invalid-time"),
        ] {
            store
                .put(
                    "local",
                    "prompt",
                    id,
                    "project",
                    "thread",
                    "run",
                    at,
                    at,
                    "partial",
                    "test",
                    json!({"fixture":id}),
                )
                .unwrap();
        }
        let scope = Filter {
            id: Some("thread".into()),
            ..Filter::default()
        };
        let hot = query(&store, "timeline", &scope).unwrap();
        crate::cold::compact(&config, &store).unwrap();
        assert_eq!(query(&store, "timeline", &scope).unwrap(), hot);
        let mut paged = Filter {
            cursor: Some("start".into()),
            limit: Some(1),
            ..scope.clone()
        };
        let mut data = Vec::new();
        loop {
            let page = query(&store, "timeline", &paged).unwrap();
            data.extend(page["data"].as_array().unwrap().iter().cloned());
            paged.cursor = page["next_cursor"].as_str().map(str::to_string);
            if paged.cursor.is_none() {
                break;
            }
        }
        assert_eq!(json!(data), hot["data"]);
        let since = Filter {
            since: Some("2020-01-02T00:00:00Z".into()),
            ..scope
        };
        let bounded = query(&store, "timeline", &since).unwrap();
        assert_eq!(bounded["data"].as_array().unwrap().len(), 2);
    }
}
