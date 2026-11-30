//! Exact hourly summaries. Time predicates replace the two edge buckets with
//! aggregates over their matching records, so a partial hour is never rounded.
use crate::{analytics::Filter, run_status, search_index, storage::Store};
use anyhow::Result;
use serde_json::Value;

pub(crate) const HOUR: i64 = 3_600_000_000;
const COORDINATES: &str = "bucket,instance_id,project_id";

pub(crate) fn bucket_sql() -> String {
    format!("at_us // {HOUR}")
}

const PRICED_RECORDS: &str =
    "analytics_records r LEFT JOIN analytics_costs c USING(id,payload_hash)";
const HOUR_DIMENSIONS: &str = "bucket,hour_key,kind,instance_id,project_id,model,provider_family,
    capture_source,capture_quality,status,tool_name,tool_category,cost_status,request_reconciliation";
const COST_DIMENSIONS: &str = "instance_id,project_id,thread_id,model,provider_family,cost_status";
const THREAD_DIMENSIONS: &str = "instance_id,project_id,thread_id";
const COST_UNITS: &[&str] = &[
    "units_total",
    "units_input",
    "units_cached_input",
    "units_cache_write",
    "units_output",
    "units_reasoning",
];

fn summarize(source: &str, predicate: &str, expiry: Option<i64>, status: bool) -> String {
    let status_dimension = if status { ",run_status_mask" } else { "" };
    let chars = expiry.map_or_else(
        || "redacted_characters".to_string(),
        |at| format!("CASE WHEN at_us<{at} THEN NULL ELSE redacted_characters END"),
    );
    format!(
        "SELECT {HOUR_DIMENSIONS}{status_dimension},count(*) n,
            sum(input_tokens) FILTER (WHERE kind='model_turn') input_tokens,
            sum(cached_input_tokens) FILTER (WHERE kind='model_turn') cached_input_tokens,
            sum(cache_write_tokens) FILTER (WHERE kind='model_turn') cache_write_tokens,
            sum(output_tokens) FILTER (WHERE kind='model_turn') output_tokens,
            sum(reasoning_tokens) FILTER (WHERE kind='model_turn') reasoning_tokens,
            sum(total_tokens) FILTER (WHERE kind='model_turn') total_tokens,
            count(total_tokens) reported_turns,
            count(cache_write_tokens) cache_write_observed_turns,
            count(*) FILTER (WHERE usage_status='complete') complete_usage_turns,
            count(*) FILTER (WHERE coalesce(input_tokens,cached_input_tokens,cache_write_tokens,output_tokens,reasoning_tokens) IS NOT NULL) turns_with_usage,
            list(duration_ms) FILTER (WHERE duration_ms IS NOT NULL) durations,
            count(duration_ms) timed,max(duration_ms) max_ms,
            count(exit_code) exit_known,count(*) FILTER (WHERE exit_code<>0) non_zero,
            sum({chars}) chars,
            sum(units_total) units_total,sum(units_input) units_input,
            sum(units_cached_input) units_cached_input,sum(units_cache_write) units_cache_write,
            sum(units_output) units_output,sum(units_reasoning) units_reasoning
         FROM {source}
         WHERE {predicate} GROUP BY ALL"
    )
}

pub(crate) fn rebuild(s: &Store) -> Result<()> {
    s.conn.execute_batch(&format!(
        "DROP TABLE IF EXISTS analytics_hours;
         CREATE TABLE analytics_hours AS {} ORDER BY kind,bucket,project_id",
        summarize(PRICED_RECORDS, "true", None, false),
    ))?;
    rebuild_record_counters(s)?;
    rebuild_status(&s.conn)
}

pub(crate) fn rebuild_record_counters(s: &Store) -> Result<()> {
    s.conn.execute_batch(&format!(
        "DROP TABLE IF EXISTS analytics_threads;
         CREATE TABLE analytics_threads AS {} ORDER BY instance_id,project_id,thread_id;
         DROP TABLE IF EXISTS analytics_storage;
         CREATE TABLE analytics_storage AS {} ORDER BY bucket,instance_id,project_id,kind;
         DROP TABLE IF EXISTS analytics_thread_hours;
         DROP TABLE IF EXISTS analytics_thread_costs;
         CREATE TABLE analytics_thread_costs AS {} ORDER BY thread_id,instance_id;
         CREATE INDEX analytics_thread_cost_id ON analytics_thread_costs(thread_id)",
        summarize_threads("true", "true"),
        summarize_storage("analytics_records", "true"),
        summarize_thread_costs(PRICED_RECORDS, "true", false),
    ))?;
    Ok(())
}

pub(crate) fn rebuild_status(conn: &duckdb::Connection) -> Result<()> {
    run_status::rebuild(conn)?;
    let source = status_source("true");
    conn.execute_batch(&format!(
        "CREATE OR REPLACE TABLE analytics_status_hours AS {} ORDER BY kind,bucket,project_id;
         CREATE OR REPLACE TABLE analytics_status_thread_costs AS {} ORDER BY thread_id,instance_id;
         CREATE INDEX analytics_status_thread_cost_id ON analytics_status_thread_costs(thread_id)",
        summarize(&source, "true", None, true),
        summarize_thread_costs(&source, "true", true),
    ))?;
    crate::analytics::usage::rebuild(conn)
}

fn status_source(predicate: &str) -> String {
    format!(
        "{} r LEFT JOIN analytics_costs c USING(id,payload_hash)",
        run_status::join(predicate)
    )
}

pub(crate) fn start_refresh(conn: &duckdb::Connection) -> Result<()> {
    conn.execute_batch(&format!(
        "CREATE TEMP TABLE IF NOT EXISTS analytics_dirty_hours AS
           SELECT {COORDINATES} FROM analytics_records LIMIT 0;
         DELETE FROM analytics_dirty_hours;
         INSERT INTO analytics_dirty_hours SELECT DISTINCT {COORDINATES}
         FROM analytics_records WHERE id IN (SELECT id FROM analytics_changes);
         CREATE TEMP TABLE IF NOT EXISTS analytics_dirty_threads AS
           SELECT instance_id,thread_id FROM analytics_records LIMIT 0;
         DELETE FROM analytics_dirty_threads;
         {DIRTY_THREADS}"
    ))?;
    run_status::stage(conn)?;
    search_index::stage(conn)
}

const DIRTY_THREADS: &str = "INSERT INTO analytics_dirty_threads
    SELECT DISTINCT instance_id,CASE WHEN kind='thread' THEN source_id ELSE thread_id END
    FROM analytics_records WHERE id IN (SELECT id FROM analytics_changes)
    AND (CASE WHEN kind='thread' THEN source_id ELSE thread_id END) IS NOT NULL";

pub(crate) fn finish_refresh(conn: &duckdb::Connection, repriced: &str) -> Result<()> {
    run_status::extend_dirty(conn)?;
    let on = "a.bucket IS NOT DISTINCT FROM d.bucket
        AND a.instance_id=d.instance_id AND a.project_id IS NOT DISTINCT FROM d.project_id";
    let dirty = format!("EXISTS(SELECT 1 FROM analytics_dirty_hours d WHERE {on})");
    let dirty_thread =
        "(instance_id,thread_id) IN (SELECT (instance_id,thread_id) FROM analytics_dirty_threads)";
    let dirty_metadata =
        "(instance_id,source_id) IN (SELECT (instance_id,thread_id) FROM analytics_dirty_threads)";
    conn.execute_batch(&format!(
        "INSERT INTO analytics_dirty_hours SELECT DISTINCT {COORDINATES}
           FROM analytics_records WHERE {repriced};
         DELETE FROM analytics_hours a WHERE {dirty};
         INSERT INTO analytics_hours {};
         DELETE FROM analytics_storage a WHERE {dirty};
         INSERT INTO analytics_storage {};
         {DIRTY_THREADS};
         DELETE FROM analytics_threads WHERE {dirty_thread};
         INSERT INTO analytics_threads {};
         INSERT INTO analytics_dirty_threads SELECT DISTINCT instance_id,thread_id
           FROM analytics_records WHERE kind='model_turn' AND ({repriced});
         DELETE FROM analytics_thread_costs WHERE {dirty_thread};
         INSERT INTO analytics_thread_costs {};
         DELETE FROM analytics_status_hours a WHERE {dirty};
         INSERT INTO analytics_status_hours {};
         DELETE FROM analytics_status_thread_costs WHERE {dirty_thread};
         INSERT INTO analytics_status_thread_costs {}",
        summarize(PRICED_RECORDS, &dirty.replace("a.", "r."), None, false),
        summarize_storage("analytics_records", &dirty.replace("a.", "r.")),
        summarize_threads(dirty_thread, dirty_metadata),
        summarize_thread_costs(PRICED_RECORDS, dirty_thread, false),
        summarize(
            &status_source(&dirty.replace("a.", "r.")),
            "true",
            None,
            true
        ),
        summarize_thread_costs(
            &status_source(&format!("kind='model_turn' AND {dirty_thread}")),
            "true",
            true
        ),
    ))?;
    crate::analytics::usage::refresh(conn)?;
    search_index::refresh(conn)
}

/// Evidence changes only turn prices. Keep the other hourly rows, thread
/// metadata, storage sizes, run status keys and search postings intact.
pub(crate) fn refresh_costs(conn: &duckdb::Connection, repriced: &str) -> Result<()> {
    let dirty_hours = "kind='model_turn' AND EXISTS(
        SELECT 1 FROM request_price_hours d WHERE a.bucket IS NOT DISTINCT FROM d.bucket
          AND a.instance_id=d.instance_id AND a.project_id IS NOT DISTINCT FROM d.project_id)";
    let dirty_threads =
        "(instance_id,thread_id) IN (SELECT instance_id,thread_id FROM request_price_threads)";
    conn.execute_batch(&format!(
        "CREATE OR REPLACE TEMP TABLE request_price_hours AS
           SELECT DISTINCT {COORDINATES} FROM analytics_records WHERE kind='model_turn' AND ({repriced});
         CREATE OR REPLACE TEMP TABLE request_price_threads AS
           SELECT DISTINCT instance_id,thread_id FROM analytics_records WHERE kind='model_turn' AND ({repriced});
         DELETE FROM analytics_hours a WHERE {dirty_hours};
         INSERT INTO analytics_hours {};
         DELETE FROM analytics_status_hours a WHERE {dirty_hours};
         INSERT INTO analytics_status_hours {};
         DELETE FROM analytics_thread_costs WHERE {dirty_threads};
         INSERT INTO analytics_thread_costs {};
         DELETE FROM analytics_status_thread_costs WHERE {dirty_threads};
         INSERT INTO analytics_status_thread_costs {}",
        summarize(PRICED_RECORDS, &dirty_hours.replace("a.", "r."), None, false),
        summarize(&status_source(&dirty_hours.replace("a.", "r.")), "true", None, true),
        summarize_thread_costs(PRICED_RECORDS, dirty_threads, false),
        summarize_thread_costs(&status_source(&format!("kind='model_turn' AND {dirty_threads}")), "true", true),
    ))?;
    Ok(())
}

fn summarize_thread_costs(source: &str, predicate: &str, status: bool) -> String {
    let status_dimension = if status { ",run_status_mask" } else { "" };
    format!(
        "SELECT {COST_DIMENSIONS}{status_dimension},count(*) n,
            sum(units_total) units_total,sum(units_input) units_input,
            sum(units_cached_input) units_cached_input,sum(units_cache_write) units_cache_write,
            sum(units_output) units_output,sum(units_reasoning) units_reasoning
         FROM {source}
         WHERE ({TURN}) AND thread_id IS NOT NULL AND {predicate} GROUP BY ALL"
    )
}

fn summarize_threads(predicate: &str, metadata: &str) -> String {
    format!(
        "WITH members AS (
           SELECT instance_id,project_id,thread_id,count(*) n,max(at_us) last_activity_us
           FROM analytics_records WHERE nullif(thread_id,'') IS NOT NULL AND kind<>'thread'
           AND {predicate} GROUP BY ALL
         ), metadata AS (
           SELECT DISTINCT instance_id,source_id AS thread_id, true present
           FROM analytics_records WHERE kind='thread' AND {metadata}
         )
         SELECT members.*,present IS NULL AS orphaned FROM members LEFT JOIN metadata USING(instance_id,thread_id)"
    )
}

fn summarize_storage(source: &str, predicate: &str) -> String {
    format!(
        "SELECT {COORDINATES},kind,count(*) n,sum(redacted_characters) chars,
            sum(json_characters) json_chars,sum(expired_json_characters) expired_chars,
            bit_or(search_signature) search_bits,
            min(occurred_at) oldest_at,max(occurred_at) newest_at
         FROM {source} r WHERE {predicate} GROUP BY ALL"
    )
}

// These are additive partials over disjoint record batches. Keep the original
// SQL groups and nullable aggregates so the regular refresh path can take over.
pub(crate) fn begin_import(conn: &duckdb::Connection) -> Result<()> {
    conn.execute_batch(&format!(
        "CREATE OR REPLACE TABLE analytics_import_hours AS {} LIMIT 0;
         CREATE OR REPLACE TABLE analytics_import_storage AS {} LIMIT 0;
         CREATE OR REPLACE TABLE analytics_import_thread_costs AS {} LIMIT 0;
         CREATE OR REPLACE TABLE analytics_import_thread_members AS
           SELECT {THREAD_DIMENSIONS},count(*) n,max(at_us) last_activity_us
           FROM analytics_records GROUP BY ALL LIMIT 0;
         CREATE OR REPLACE TABLE analytics_import_thread_metadata AS
           SELECT instance_id,source_id AS thread_id,true present FROM analytics_records LIMIT 0",
        summarize(PRICED_RECORDS, "false", None, false),
        summarize_storage("analytics_records", "false"),
        summarize_thread_costs(PRICED_RECORDS, "false", false),
    ))?;
    Ok(())
}

pub(crate) fn append_import(
    conn: &duckdb::Connection,
    has_turns: bool,
    has_threads: bool,
) -> Result<()> {
    let started = std::time::Instant::now();
    let priced = if has_turns {
        "import_projected r LEFT JOIN import_costs c USING(id,payload_hash)"
    } else {
        "import_projected r LEFT JOIN analytics_costs c ON false"
    };
    conn.execute_batch(&format!(
        "INSERT INTO analytics_import_hours {}",
        summarize(priced, "true", None, false),
    ))?;
    if has_turns {
        conn.execute_batch(&format!(
            "INSERT INTO analytics_import_thread_costs {}",
            summarize_thread_costs(priced, "true", false),
        ))?;
    }
    let rollups = started.elapsed();
    conn.execute_batch(&format!(
        "INSERT INTO analytics_import_storage {};
         INSERT INTO analytics_import_thread_members
           SELECT {THREAD_DIMENSIONS},count(*),max(at_us) FROM import_projected
           WHERE nullif(thread_id,'') IS NOT NULL AND kind<>'thread' GROUP BY ALL",
        summarize_storage("import_projected", "true"),
    ))?;
    if has_threads {
        conn.execute_batch(
            "INSERT INTO analytics_import_thread_metadata
             SELECT instance_id,source_id,true FROM import_projected WHERE kind='thread'",
        )?;
    }
    tracing::trace!(
        target: "runtrace_import_profile",
        operation = "initial_analytics_rollups",
        rollups_us = rollups.as_micros() as u64,
        counters_us = (started.elapsed() - rollups).as_micros() as u64,
    );
    Ok(())
}

pub(crate) fn finish_import(conn: &duckdb::Connection) -> Result<()> {
    const HOUR_SUMS: &[&str] = &[
        "input_tokens",
        "cached_input_tokens",
        "cache_write_tokens",
        "output_tokens",
        "reasoning_tokens",
        "total_tokens",
    ];
    const HOUR_COUNTS: &[&str] = &[
        "reported_turns",
        "cache_write_observed_turns",
        "complete_usage_turns",
        "turns_with_usage",
    ];
    let sum = |columns: &[&str], cast: &str| {
        columns
            .iter()
            .map(|c| format!("sum({c}){cast} AS {c}"))
            .collect::<Vec<_>>()
            .join(",")
    };
    let costs = sum(COST_UNITS, "");
    conn.execute_batch(&format!(
        "CREATE OR REPLACE TABLE analytics_hours AS
           SELECT {HOUR_DIMENSIONS},sum(n)::BIGINT n,{tokens},{usage},
             flatten(list(durations) FILTER (WHERE durations IS NOT NULL)) durations,
             sum(timed)::BIGINT timed,max(max_ms) max_ms,sum(exit_known)::BIGINT exit_known,
             sum(non_zero)::BIGINT non_zero,sum(chars) chars,{costs}
           FROM analytics_import_hours GROUP BY ALL ORDER BY kind,bucket,project_id;
         CREATE OR REPLACE TABLE analytics_storage AS
           SELECT {COORDINATES},kind,sum(n)::BIGINT n,sum(chars) chars,sum(json_chars) json_chars,
             sum(expired_chars) expired_chars,bit_or(search_bits) search_bits,
             min(oldest_at) oldest_at,max(newest_at) newest_at
           FROM analytics_import_storage GROUP BY ALL ORDER BY bucket,instance_id,project_id,kind;
         CREATE OR REPLACE TABLE analytics_threads AS
           WITH members AS (
             SELECT {THREAD_DIMENSIONS},sum(n)::BIGINT n,max(last_activity_us) last_activity_us
             FROM analytics_import_thread_members GROUP BY ALL
           )
           SELECT members.*,present IS NULL AS orphaned FROM members LEFT JOIN
             analytics_import_thread_metadata USING(instance_id,thread_id)
           ORDER BY instance_id,project_id,thread_id;
         CREATE OR REPLACE TABLE analytics_thread_costs AS
           SELECT {COST_DIMENSIONS},sum(n)::BIGINT n,{costs}
           FROM analytics_import_thread_costs GROUP BY ALL ORDER BY thread_id,instance_id",
        tokens = sum(HOUR_SUMS, ""),
        usage = sum(HOUR_COUNTS, "::BIGINT"),
    ))?;
    Ok(())
}

pub(crate) fn clear_import(conn: &duckdb::Connection) -> Result<()> {
    conn.execute_batch(
        "DROP TABLE IF EXISTS analytics_import_hours;
         DROP TABLE IF EXISTS analytics_import_storage;
         DROP TABLE IF EXISTS analytics_import_thread_members;
         DROP TABLE IF EXISTS analytics_import_thread_metadata;
         DROP TABLE IF EXISTS analytics_import_thread_costs",
    )?;
    Ok(())
}

pub(crate) fn storage_input(cutoff: i64, instance: Option<&str>) -> String {
    let bucket = cutoff / HOUR;
    let scope = if instance.is_some() {
        "instance_id=?"
    } else {
        "true"
    };
    format!(
        "SELECT kind,n,CASE WHEN bucket<{bucket} AND kind IN ('prompt','answer','tool','agent')
                    THEN NULL ELSE chars END AS chars,
                CASE WHEN bucket<{bucket} AND kind IN ('prompt','answer','tool','agent')
                    THEN expired_chars ELSE json_chars END AS json_chars,oldest_at,newest_at
         FROM analytics_storage WHERE {scope} AND bucket IS DISTINCT FROM {bucket}
         UNION ALL
         SELECT kind,count(*) n,
                sum(CASE WHEN at_us<{cutoff} AND kind IN ('prompt','answer','tool','agent')
                    THEN NULL ELSE redacted_characters END),
                sum(CASE WHEN at_us<{cutoff} AND kind IN ('prompt','answer','tool','agent')
                    THEN expired_json_characters ELSE json_characters END),
                min(occurred_at),max(occurred_at)
         FROM analytics_records WHERE bucket={bucket} AND {scope} GROUP BY kind"
    )
}

pub(crate) fn supports(name: &str, f: &Filter) -> bool {
    f.harness.is_none()
        && matches!(
            name,
            "overview"
                | "activity/hourly"
                | "models"
                | "usage/projects"
                | "usage/machines"
                | "usage/tools"
                | "usage/tool-hours"
                | "usage/tool-summary"
                | "cost/coverage"
                | "data-quality"
        )
}

pub(crate) fn scoped(
    filters: &str,
    since: Option<i64>,
    until: Option<i64>,
    expiry: Option<i64>,
    status: bool,
) -> String {
    let table = if status {
        "analytics_status_hours"
    } else {
        "analytics_hours"
    };
    let mut predicate = vec![filters.to_string()];
    let mut edges = Vec::new();
    let mut raw = vec!["true".to_string()];
    for (time, comparator) in [(since, ">="), (until, "<=")] {
        if let Some(time) = time {
            let hour = time / HOUR;
            predicate.push(format!("bucket {comparator} {hour}"));
            edges.push(hour);
            raw.push(format!("at_us {comparator} {time}"));
        }
    }
    let columns = if let Some(at) = expiry {
        let bucket = at / HOUR;
        edges.push(bucket);
        format!("* REPLACE(CASE WHEN bucket<{bucket} THEN NULL ELSE chars END AS chars)")
    } else {
        "*".to_string()
    };
    let middle = predicate.join(" AND ");
    if edges.is_empty() {
        return format!("SELECT * FROM {table} WHERE {middle}");
    }
    let edges = edges
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let boundary_filter = format!("bucket IN ({edges}) AND {}", raw.join(" AND "));
    let boundary = if status {
        summarize(&status_source(&boundary_filter), "true", expiry, true)
    } else {
        summarize(PRICED_RECORDS, &boundary_filter, expiry, false)
    };
    format!("SELECT {columns} FROM {table} WHERE {middle} AND (bucket IS NULL OR bucket NOT IN ({edges}))
             UNION ALL SELECT * FROM ({boundary}) edges WHERE {filters}")
}

pub(crate) fn status_filter() -> String {
    format!("(run_status_mask & ({})) <> 0", run_status::mask("?"))
}

const TURN: &str = "kind='model_turn' AND capture_source IS DISTINCT FROM 'session_logs'";

pub(crate) fn read(
    s: &Store,
    name: &str,
    input: &str,
    args: &[&dyn duckdb::ToSql],
) -> Result<Vec<Value>> {
    let costs = crate::cost::bucket_cost_fields(TURN);
    let query = match name {
        "overview" => format!("SELECT json_object('kind',kind,'count',sum(n),{costs})::VARCHAR FROM h
            WHERE NOT (kind='model_turn' AND capture_source IS NOT DISTINCT FROM 'session_logs') GROUP BY kind ORDER BY kind"),
        "activity/hourly" => format!("SELECT json_object('hour',hour_key||':00:00Z','prompts',
            coalesce(sum(n) FILTER(WHERE kind='prompt'),0),{costs})::VARCHAR FROM h
            WHERE kind='prompt' OR ({TURN}) GROUP BY hour_key ORDER BY hour_key LIMIT 500"),
        "models" => format!("SELECT json_object('model',model,'calls',NULL,
            'observed_runs',coalesce(sum(n) FILTER(WHERE kind='run'),0),
            'observed_provider_turns',coalesce(sum(n) FILTER(WHERE {TURN}),0),
            'session_log_blocks',coalesce(sum(n) FILTER(WHERE kind='model_turn' AND capture_source='session_logs'),0),
            'input_tokens',sum(input_tokens),'cached_input_tokens',sum(cached_input_tokens),
            'cache_write_tokens',sum(cache_write_tokens),
            'cache_write_observed_turns',coalesce(sum(cache_write_observed_turns) FILTER(WHERE {TURN}),0),
            'output_tokens',sum(output_tokens),'reasoning_tokens',sum(reasoning_tokens),'total_tokens',sum(total_tokens),
            'complete_usage_turns',coalesce(sum(complete_usage_turns) FILTER(WHERE {TURN}),0),
            'turns_with_usage',coalesce(sum(turns_with_usage) FILTER(WHERE {TURN}),0),
            'median_latency_ms',list_aggregate(flatten(list(durations) FILTER(WHERE {TURN})),'median'),
            'p95_latency_ms',list_aggregate(flatten(list(durations) FILTER(WHERE {TURN})),'quantile_cont',0.95),
            'observed_threads',coalesce(sum(n) FILTER(WHERE kind='thread'),0),
            'observed_agents',coalesce(sum(n) FILTER(WHERE kind='agent'),0),'capture_quality','partial',{costs})::VARCHAR
            FROM h WHERE kind IN ('run','model_turn','thread','agent') GROUP BY model
            HAVING sum(n) FILTER(WHERE kind IN ('run','model_turn'))>0
            ORDER BY coalesce(sum(n) FILTER(WHERE kind='run'),0) DESC,model ASC NULLS LAST LIMIT 500"),
        "usage/projects" | "usage/machines" => {
            let dimension = if name == "usage/projects" { "project_id" } else { "instance_id" };
            format!("SELECT json_object('dimension','{dimension}','identity',{dimension},
                'observed_threads',coalesce(sum(n) FILTER(WHERE kind='thread'),0),
                'observed_prompts',coalesce(sum(n) FILTER(WHERE kind='prompt'),0),
                'observed_answers',coalesce(sum(n) FILTER(WHERE kind='answer'),0),
                'observed_runs',coalesce(sum(n) FILTER(WHERE kind='run'),0),
                'observed_provider_turns',coalesce(sum(n) FILTER(WHERE {TURN}),0),
                'reported_turns',coalesce(sum(reported_turns) FILTER(WHERE {TURN}),0),
                'observed_tool_calls',coalesce(sum(n) FILTER(WHERE kind='tool'),0),
                'observed_agents',coalesce(sum(n) FILTER(WHERE kind='agent'),0),
                'input_tokens',sum(input_tokens),'output_tokens',sum(output_tokens),'total_tokens',sum(total_tokens),
                'capture_quality','partial',{costs})::VARCHAR FROM h WHERE {dimension}<>'' GROUP BY {dimension}
                ORDER BY coalesce(sum(n) FILTER(WHERE kind='prompt'),0) DESC,{dimension} ASC LIMIT 500")
        }
        "usage/tools" => "SELECT json_object('name',coalesce(tool_name,'Tool not recorded'),
            'category',CASE WHEN count(DISTINCT tool_category)>1 THEN 'mixed' ELSE coalesce(min(tool_category),'unknown') END,
            'calls',sum(n),'failed',coalesce(sum(n) FILTER(WHERE status='failed'),0),
            'statusKnown',coalesce(sum(n) FILTER(WHERE status IS NOT NULL),0),
            'p50',list_aggregate(flatten(list(durations)),'median'),
            'p95',list_aggregate(flatten(list(durations)),'quantile_cont',0.95),
            'max',max(max_ms),'timed',sum(timed),'chars',coalesce(sum(chars),0),'capture_quality','partial')::VARCHAR
            FROM h WHERE kind='tool' GROUP BY tool_name ORDER BY sum(n) DESC,tool_name LIMIT 500".to_string(),
        "usage/tool-summary" => "SELECT json_object('calls',coalesce(sum(n),0),
            'failed',coalesce(sum(n) FILTER(WHERE status='failed'),0),
            'statusKnown',coalesce(sum(n) FILTER(WHERE status IS NOT NULL),0),
            'p50',list_aggregate(flatten(list(durations)),'median'),
            'p95',list_aggregate(flatten(list(durations)),'quantile_cont',0.95),
            'timed',coalesce(sum(timed),0),'shell',coalesce(sum(n) FILTER(WHERE tool_category='shell'),0),
            'exitKnown',coalesce(sum(exit_known) FILTER(WHERE tool_category='shell'),0),
            'nonZero',coalesce(sum(non_zero) FILTER(WHERE tool_category='shell'),0),'capture_quality','partial')::VARCHAR
            FROM h WHERE kind='tool'".to_string(),
        "usage/tool-hours" => "SELECT json_object('hour',hour_key||':00:00Z',
            'completed',coalesce(sum(n) FILTER(WHERE status='completed'),0),
            'cancelled',coalesce(sum(n) FILTER(WHERE status='cancelled'),0),
            'failed',coalesce(sum(n) FILTER(WHERE status='failed'),0),
            'running',coalesce(sum(n) FILTER(WHERE status='running'),0),
            'unknown',coalesce(sum(n) FILTER(WHERE status IS NULL OR status NOT IN ('completed','cancelled','failed','running')),0))::VARCHAR
            FROM h WHERE kind='tool' GROUP BY hour_key ORDER BY hour_key LIMIT 500".to_string(),
        "cost/coverage" => "SELECT json_object('cost_status',cost_status,'count',sum(n),
            'reconciled',coalesce(sum(n) FILTER(WHERE request_reconciliation='reconciled'),0),
            'unreconciled',coalesce(sum(n) FILTER(WHERE request_reconciliation='unreconciled'),0))::VARCHAR
            FROM h WHERE kind='model_turn' GROUP BY cost_status ORDER BY cost_status".to_string(),
        "data-quality" => "SELECT json_object('kind',kind,'capture_quality',capture_quality,'count',sum(n))::VARCHAR
            FROM h GROUP BY kind,capture_quality ORDER BY kind,capture_quality".to_string(),
        _ => unreachable!("rollup route"),
    };
    s.rows(&format!("WITH h AS ({input}) {query}"), args)
}
