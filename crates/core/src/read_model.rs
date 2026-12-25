//! Derived SQL tables for the logical record set (hot plus published cold).
//! Eviction changes the location of a record, so it leaves these tables alone.
use crate::analytics_revision::ChangedRecord;
use crate::{analytics, cold, config::Config, cost, rollups, search_index, storage::Store};
use anyhow::{Context, Result};
use duckdb::{Connection, params};

const VERSION: &str = "analytics:read_model";
const STREAM: &str = "analytics:import_stream";
const LAYOUT: &str = "9";
const RECORD_INDEXES: [(&str, &str); 3] = [
    ("analytics_record_id", "analytics_records(id)"),
    ("analytics_thread_id", "analytics_records(thread_id)"),
    ("analytics_source_id", "analytics_records(source_id)"),
];
const COST_INDEX: (&str, &str) = ("analytics_cost_id", "analytics_costs(id)");

fn index_sql((name, target): (&str, &str)) -> String {
    format!("CREATE INDEX IF NOT EXISTS {name} ON {target}")
}

pub(crate) fn current(s: &Store) -> bool {
    s.setting(VERSION).as_deref() == Some(&format!("{LAYOUT}:{}", cost::version()))
}

pub(crate) fn import_stream_current(s: &Store) -> bool {
    s.setting(STREAM).as_deref() == Some(&stream_version())
}

fn stream_version() -> String {
    // Unpublished batch tables still have the same layout. The added usage
    // rollups are built at publication, including when an old stream resumes.
    format!("8:{}:postings", cost::version())
}

pub(crate) fn initialize(s: &Store) -> Result<()> {
    let tx = s.conn.unchecked_transaction()?;
    let version = s.setting(VERSION).unwrap_or_default();
    let (layout, prices) = version.split_once(':').unwrap_or_default();
    let kept = match layout {
        LAYOUT => true,
        "8" => {
            analytics::usage::rebuild(&s.conn)?;
            true
        }
        "7" => {
            rollups::rebuild_status(&s.conn)?;
            search_index::rebuild(&s.conn)?;
            true
        }
        "6" => {
            rollups::rebuild_record_counters(s)?;
            rollups::rebuild_status(&s.conn)?;
            search_index::rebuild(&s.conn)?;
            true
        }
        _ => {
            rebuild(s)?;
            false
        }
    };
    let requests = crate::session_logs::reprice_requests(&s.conn)
        .context("Apply the new price list to stored requests")?;
    if requests > 0 || (kept && prices != cost::version()) {
        reprice(&s.conn)?;
    }
    discard_import(s)?;
    rollups::clear_import(&s.conn)?;
    crate::quota::refresh_windows(s)?;
    s.set(VERSION, &format!("{LAYOUT}:{}", cost::version()))?;
    s.commit_read_model(tx)?;
    Ok(())
}

/// The stream owns the derived tables only while its version is unpublished.
/// Each record batch and its derived rows commit in the same transaction.
pub(crate) fn begin_import(s: &Store, empty: bool) -> Result<bool> {
    if !s.frozen_load || s.analytics_ready() {
        return Ok(false);
    }
    let conn = &s.conn;
    let version = stream_version();
    let has_evidence: bool =
        conn.query_row("SELECT EXISTS(FROM request_cost_evidence)", [], |row| {
            row.get(0)
        })?;
    if has_evidence {
        discard_import(s)?;
        return Ok(false);
    }
    let resume = import_stream_current(s);
    if empty || resume {
        // The normal 16 MiB WAL threshold keeps rewriting the partially
        // filled analytics row groups. Keep committed batches in the WAL
        // until the final checkpoint, with DuckDB's normal memory limit.
        conn.execute_batch("SET force_compression='auto'; SET checkpoint_threshold='-1'")?;
    }
    if !empty {
        return Ok(resume);
    }
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(&format!(
        "CREATE OR REPLACE TABLE analytics_records AS {} LIMIT 0;
         CREATE OR REPLACE TABLE analytics_costs AS {} LIMIT 0",
        projection("records"),
        priced("false"),
    ))?;
    search_index::import::clear(conn)?;
    search_index::create_postings(conn)?;
    rollups::begin_import(&tx)?;
    s.set(STREAM, &version)?;
    tx.commit()?;
    Ok(true)
}

pub(crate) fn discard_import(s: &Store) -> Result<()> {
    s.conn
        .execute("DELETE FROM settings WHERE key=?", [STREAM])?;
    Ok(())
}

pub(crate) fn stage_import(conn: &Connection) -> Result<()> {
    conn.execute_batch(&format!(
        "CREATE OR REPLACE TEMP TABLE import_records AS SELECT {} FROM records LIMIT 0",
        crate::storage::RECORD_COLUMNS,
    ))?;
    Ok(())
}

pub(crate) fn append_import(
    conn: &Connection,
    segment: i64,
    has_turns: bool,
    has_threads: bool,
) -> Result<()> {
    let started = std::time::Instant::now();
    conn.execute_batch(&format!(
        "CREATE TEMP TABLE import_projected AS {};
         DROP TABLE import_records",
        projection("import_records"),
    ))
    .context("Project streamed analytics and search signatures")?;
    search_index::import::append_documents(conn, segment)?;
    conn.execute_batch("INSERT INTO analytics_records BY NAME SELECT * FROM import_projected")?;
    let projected = started.elapsed();
    if has_turns {
        conn.execute_batch(&format!(
            "CREATE TEMP TABLE import_costs AS {};
             INSERT INTO analytics_costs BY NAME SELECT * FROM import_costs",
            priced_from("kind='model_turn'", "import_projected", "import_projected"),
        ))
        .context("Price streamed model turns")?;
    }
    let priced = started.elapsed();
    rollups::append_import(conn, has_turns, has_threads).context("Accumulate streamed rollups")?;
    conn.execute_batch("DROP TABLE import_projected; DROP TABLE IF EXISTS import_costs")?;
    tracing::trace!(
        target: "runtrace_import_profile",
        operation = "initial_analytics_batch",
        projection_and_search_us = projected.as_micros() as u64,
        turn_prices_us = (priced - projected).as_micros() as u64,
        rollups_and_counters_us = (started.elapsed() - priced).as_micros() as u64,
    );
    Ok(())
}

pub(crate) fn finish_import_rollups(s: &Store) -> Result<()> {
    let started = std::time::Instant::now();
    let tx = s.conn.unchecked_transaction()?;
    rollups::finish_import(&tx).context("Combine streamed rollups")?;
    rollups::rebuild_status(&tx).context("Build per-status rollups")?;
    tx.commit()?;
    trace_import_step("rollups_and_counters", started);
    refresh_import_quota(s)
}

fn refresh_import_quota(s: &Store) -> Result<()> {
    let started = std::time::Instant::now();
    crate::quota::refresh_windows(s)?;
    trace_import_step("quota_windows", started);
    Ok(())
}

/// An exclusive backfill can materialize committed segments in bounded groups.
/// The version is published only when every derived table is complete.
pub(crate) fn initialize_import(s: &mut Store, c: &Config) -> Result<()> {
    let version = format!("{LAYOUT}:{}", cost::version());
    if !import_stream_current(s) {
        materialize_import(s, c)?;
        refresh_import_quota(s)?;
        let started = std::time::Instant::now();
        s.reopen_import_writer(c)?;
        search_index::rebuild_import(&s.conn).context("Build search postings")?;
        trace_import_step("search_postings", started);
    }
    // Reopen between ART builds so each starts with the full memory budget.
    for index in RECORD_INDEXES.into_iter().chain([COST_INDEX]) {
        let started = std::time::Instant::now();
        s.reopen_import_writer(c)?;
        s.conn
            .execute_batch(&index_sql(index))
            .with_context(|| format!("Build {}", index.0))?;
        trace_import_step(index.0, started);
    }
    let tx = s.conn.unchecked_transaction()?;
    rollups::clear_import(&tx)?;
    discard_import(s)?;
    s.set(VERSION, &version)?;
    tx.commit()?;
    Ok(())
}

fn trace_import_step(step: &str, started: std::time::Instant) {
    tracing::debug!(
        target: "runtrace_import_profile",
        operation = "initial_analytics_step",
        step,
        elapsed_ms = started.elapsed().as_millis() as u64,
    );
}

fn materialize_import(s: &mut Store, c: &Config) -> Result<()> {
    let started = std::time::Instant::now();
    s.conn.execute_batch("SET force_compression='auto'")?;
    let native = format!("{}.main.records", cold::quoted_catalog(&s.conn)?);
    s.conn
        .execute_batch(&format!(
            "DROP TABLE IF EXISTS analytics_records;
         CREATE TABLE analytics_records AS {};",
            projection(&native),
        ))
        .context("Materialize hot analytics records")?;
    let generations = s
        .conn
        .prepare(
            "SELECT generation FROM cold_segments WHERE table_name='records' ORDER BY generation",
        )?
        .query_map([], |row| row.get::<_, i64>(0))?
        .collect::<duckdb::Result<Vec<_>>>()?;
    for generations in generations.chunks(8) {
        let first = generations[0];
        let last = generations[generations.len() - 1];
        if let Err(error) = append_import_segments(s, first, last, &[]) {
            if !format!("{error:#}").contains("Out of Memory") {
                return Err(error);
            }
            tracing::debug!(
                target: "runtrace_import_profile",
                operation = "initial_analytics_retry",
                segments = generations.len(),
            );
            // A failed build can retain native buffers on this connection.
            // Retry with small key sets and uncompressed native writes.
            s.reopen_import_writer(c)?;
            s.conn
                .execute_batch("SET force_compression='uncompressed'")?;
            for &generation in generations {
                let ids = s
                    .conn
                    .prepare("SELECT id FROM cold_record_keys WHERE generation=? ORDER BY id")?
                    .query_map([generation], |row| row.get::<_, String>(0))?
                    .collect::<duckdb::Result<Vec<_>>>()?;
                for ids in ids.chunks(128) {
                    append_import_segments(s, generation, generation, ids)?;
                }
            }
            s.conn.execute_batch("SET force_compression='auto'")?;
        }
    }
    trace_import_step("projection_and_search", started);
    let started = std::time::Instant::now();
    let conn = &s.conn;
    conn.execute_batch(&format!(
        "DROP TABLE IF EXISTS analytics_costs;
         CREATE TABLE analytics_costs AS {} LIMIT 0;",
        priced("false"),
    ))
    .context("Initialize analytics cost schema")?;
    let price_partitions = conn
        .prepare(
            "SELECT DISTINCT left(id,1) FROM analytics_records WHERE kind='model_turn' ORDER BY 1",
        )?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<duckdb::Result<Vec<_>>>()?;
    if !price_partitions.is_empty() {
        let mut price = conn.prepare(&format!(
            "INSERT INTO analytics_costs {}",
            priced("kind='model_turn' AND left(id,1)=?"),
        ))?;
        for partition in price_partitions {
            price
                .execute([partition])
                .context("Calculate initial turn prices")?;
        }
    }
    trace_import_step("turn_prices", started);
    let started = std::time::Instant::now();
    rollups::rebuild(s).context("Calculate initial rollups and counters")?;
    trace_import_step("rollups_and_counters", started);
    Ok(())
}

fn append_import_segments(s: &Store, first: i64, last: i64, ids: &[String]) -> Result<()> {
    let source = cold::source_for(
        &s.conn,
        "records",
        s.content_retention_days,
        &cold::RecordScope {
            cold_generations: Some((first, last)),
            ids,
            ..Default::default()
        },
    )?;
    s.conn
        .execute_batch(&format!(
            "INSERT INTO analytics_records BY NAME {}",
            projection(&source),
        ))
        .context("Materialize cold analytics records")?;
    Ok(())
}

pub(crate) fn invalidate(s: &Store) -> Result<()> {
    s.conn
        .execute("DELETE FROM settings WHERE key=?", [VERSION])?;
    Ok(())
}

fn projection(source: &str) -> String {
    format!(
        "SELECT r.* EXCLUDE(data),runtrace_time_us(occurred_at) AS at_us,
            substr(occurred_at,1,13) AS hour_key,{} AS provider_family,
            {} AS driver,{} AS bucket,runtrace_trigrams(search_text) AS search_signature,
            CASE WHEN kind IN ('tool','agent') THEN
              list_distinct(json_extract_string(preview_doc,'$.redaction_categories[*]'))
            END AS redaction_categories,
            CASE WHEN kind='run' THEN json_extract_string(preview_doc,'$.attempts.coverage') END AS attempt_coverage,
            CASE WHEN kind='run' THEN try_cast(json_extract_string(preview_doc,'$.attempts.reattempts') AS BIGINT) END AS reattempts,
            CASE WHEN kind='run' THEN try_cast(json_extract_string(preview_doc,'$.attempts.steering_restarts') AS BIGINT) END AS steering,
            CASE WHEN kind IN ('prompt','answer','tool','agent') THEN
              length(json_merge_patch(data,'{{\"content_redacted\":null,\"content_ciphertext\":null}}')::VARCHAR)
            ELSE json_characters END AS expired_json_characters FROM {source} r",
        analytics::provider_sql(),
        analytics::DRIVER,
        rollups::bucket_sql(),
    )
}

pub(crate) fn rebuild(s: &Store) -> Result<()> {
    let record_source = cold::source(&s.conn, "records", s.content_retention_days)?;
    s.conn.execute_batch(&format!(
        "DROP TABLE IF EXISTS analytics_records;
         CREATE TABLE analytics_records AS {} ORDER BY kind,at_us DESC,id;
         {};
         DROP TABLE IF EXISTS analytics_costs;
         CREATE TABLE analytics_costs AS {};
         {};",
        projection(&record_source),
        RECORD_INDEXES.map(index_sql).join(";"),
        priced("kind='model_turn'"),
        index_sql(COST_INDEX),
    ))?;
    rollups::rebuild(s)?;
    search_index::rebuild(&s.conn)
}

/// A new price list changes costs and the summaries that hold them, nothing else. Rebuilding the records and the search
/// index as well needs more memory than the default limit allows on a large history, and the service then cannot start.
fn reprice(conn: &Connection) -> Result<()> {
    conn.execute_batch(&format!(
        "DROP TABLE IF EXISTS analytics_costs;
         CREATE TABLE analytics_costs AS {};
         {};",
        priced("kind='model_turn'"),
        index_sql(COST_INDEX),
    ))
    .context("Apply the new price list")?;
    rollups::refresh_costs(conn, "true").context("Summarize the new costs")?;
    analytics::usage::rebuild(conn).context("Summarize the new costs by hour")
}

fn priced(predicate: &str) -> String {
    priced_from(predicate, "analytics_records", "analytics_records")
}

fn priced_from(predicate: &str, source: &str, evidence_records: &str) -> String {
    let pricing = cost::ctes().replace("JOIN records r", &format!("JOIN {evidence_records} r"));
    format!(
        "WITH cost_input AS (SELECT * FROM {source} WHERE {predicate}), {pricing}
         SELECT id,payload_hash,units_input,units_cached_input,units_cache_write,units_output,
                units_reasoning,units_total,cost_status,price_model,price_effective_from,
                request_tier,request_units,request_reconciliation,use_long,infer_ttl,assume_1h,ttl_supported
         FROM costed"
    )
}

pub(crate) const COST_CTE: &str = "costed AS (
    SELECT i.*,c.* EXCLUDE(id,payload_hash) FROM cost_input i
    LEFT JOIN analytics_costs c USING(id,payload_hash)
)";

pub(crate) fn cost_ctes(s: &Store) -> &'static str {
    if s.analytics_ready() {
        COST_CTE
    } else {
        cost::ctes()
    }
}

pub(crate) fn record_view(s: &Store, cutoff: Option<i64>) -> Result<()> {
    let cutoff = cutoff.unwrap_or_else(|| {
        crate::storage::retention_cutoff(s.content_retention_days).timestamp_micros()
    });
    s.conn.execute_batch(&format!(
        "CREATE OR REPLACE TEMP VIEW records AS SELECT * EXCLUDE(expired) REPLACE(
          CASE WHEN expired THEN NULL ELSE search_text END AS search_text,
          CASE WHEN expired AND preview_doc IS NOT NULL THEN
            CAST(json_merge_patch(preview_doc,'{{\"content_redacted\":null,\"content_truncated\":null}}') AS VARCHAR)
            ELSE preview_doc END AS preview_doc,
          CASE WHEN expired THEN NULL ELSE redacted_characters END AS redacted_characters,
          CASE WHEN expired THEN expired_json_characters ELSE json_characters END AS json_characters
        ) FROM (SELECT *,rowid AS analytics_page_row,
            kind IN ('prompt','answer','tool','agent') AND at_us<{cutoff} AS expired
            FROM analytics_records)"
    ))?;
    Ok(())
}

pub(crate) fn retain_content(s: &Store, days: i64) -> Result<()> {
    let cutoff = crate::storage::retention_cutoff(days).timestamp_micros();
    stage(&s.conn, &[])?;
    let changed = s.conn.execute(
        "INSERT INTO analytics_changes SELECT id FROM analytics_records
         WHERE kind IN ('prompt','answer','tool','agent') AND at_us<? AND search_signature IS NOT NULL",
        [cutoff],
    )?;
    if changed == 0 {
        return Ok(());
    }
    rollups::start_refresh(&s.conn)?;
    s.conn.execute_batch(
        "UPDATE analytics_records SET search_text=NULL,redacted_characters=NULL,search_signature=NULL,
           json_characters=expired_json_characters,
           preview_doc=CAST(json_merge_patch(preview_doc,'{\"content_redacted\":null,\"content_truncated\":null}') AS VARCHAR)
         WHERE id IN (SELECT id FROM analytics_changes)",
    )?;
    rollups::finish_refresh(&s.conn, "false")
}

pub(crate) fn stage(conn: &Connection, ids: &[String]) -> Result<()> {
    conn.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS analytics_changes(id VARCHAR);
         DELETE FROM analytics_changes",
    )?;
    let mut rows = conn.appender("analytics_changes")?;
    for id in ids {
        rows.append_row([id])?;
    }
    rows.flush()?;
    Ok(())
}

pub(crate) fn refresh_records(s: &Store, ids: &[String]) -> Result<Option<Vec<ChangedRecord>>> {
    if ids.is_empty() {
        return Ok(Some(Vec::new()));
    }
    stage(&s.conn, ids)?;
    let conn = &s.conn;
    let changed = "id IN (SELECT id FROM analytics_changes)";
    let tracked = ids.len() <= 256;
    let mut impact = if tracked {
        changed_records(conn)?
    } else {
        Vec::new()
    };
    let had_ttl = ttl_changes(conn)?;
    rollups::start_refresh(conn)?;
    let catalog = cold::quoted_catalog(conn)?;
    conn.execute_batch(&format!(
        "DELETE FROM analytics_records WHERE {changed};
         INSERT INTO analytics_records {} WHERE {changed};",
        projection(&format!("{catalog}.main.records")),
    ))?;
    let refresh_ttl = had_ttl || ttl_changes(conn)?;
    refresh_prices(conn, refresh_ttl)?;
    if tracked && !refresh_ttl {
        impact.extend(changed_records(conn)?);
        Ok(Some(impact))
    } else {
        Ok(None)
    }
}

pub(crate) fn append_initial_records(
    s: &Store,
    hot_ids: &[String],
    cold_source: Option<&str>,
) -> Result<()> {
    if hot_ids.is_empty() && cold_source.is_none() {
        return Ok(());
    }
    let conn = &s.conn;
    stage(conn, hot_ids)?;
    let catalog = cold::quoted_catalog(conn)?;
    let hot = format!(
        "({} WHERE id IN (SELECT id FROM analytics_changes))",
        projection(&format!("{catalog}.main.records"))
    );
    rollups::start_refresh(conn)?;
    conn.execute_batch(&format!("INSERT INTO analytics_records BY NAME {hot}"))?;
    if let Some(cold) = cold_source {
        conn.execute_batch(&format!(
            "INSERT INTO analytics_records BY NAME {};
             INSERT INTO analytics_changes SELECT id FROM {cold}",
            projection(cold),
        ))?;
    }
    refresh_prices(conn, ttl_changes(conn)?)
}

pub(crate) fn changed_records(conn: &Connection) -> Result<Vec<ChangedRecord>> {
    Ok(conn
        .prepare(
            "SELECT kind,instance_id,project_id,model,provider_family,at_us
        FROM analytics_records WHERE id IN (SELECT id FROM analytics_changes)",
        )?
        .query_map([], |r| {
            Ok(ChangedRecord {
                kind: r.get(0)?,
                instance: r.get(1)?,
                project: r.get(2)?,
                model: r.get(3)?,
                provider: r.get(4)?,
                at: r.get(5)?,
            })
        })?
        .collect::<duckdb::Result<_>>()?)
}

pub(crate) fn ttl_changes(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM request_cost_evidence
             WHERE turn_id IN (SELECT id FROM analytics_changes) AND write_5m+write_1h>0)",
        [],
        |row| row.get(0),
    )?)
}

pub(crate) fn refresh_prices(conn: &Connection, refresh_ttl: bool) -> Result<()> {
    let predicate = write_prices(conn, refresh_ttl)?;
    rollups::finish_refresh(conn, predicate)
}

pub(crate) fn refresh_request_prices(conn: &Connection, refresh_ttl: bool) -> Result<()> {
    let predicate = write_prices(conn, refresh_ttl)?;
    rollups::refresh_costs(conn, predicate)
}

fn write_prices(conn: &Connection, refresh_ttl: bool) -> Result<&'static str> {
    // Evidence can change an inferred duration on another turn. Only turns
    // with cache writes can use that inference, even across archive segments.
    let changed = "id IN (SELECT id FROM analytics_changes)";
    let predicate = if refresh_ttl {
        "id IN (SELECT id FROM analytics_changes)
         OR id IN (SELECT id FROM analytics_records WHERE kind='model_turn' AND cache_write_tokens>0)"
    } else {
        changed
    };
    conn.execute_batch(&format!(
        "DELETE FROM analytics_costs WHERE {predicate};
         INSERT INTO analytics_costs {};",
        priced(&format!("kind='model_turn' AND ({predicate})")),
    ))?;
    Ok(predicate)
}

pub(crate) fn purge(s: &Store, condition: &str, source: &str, ids: &[String]) -> Result<()> {
    stage(&s.conn, ids)?;
    s.conn.execute(
        &format!(
            "INSERT INTO analytics_changes SELECT id FROM analytics_records WHERE {condition}"
        ),
        params![source],
    )?;
    rollups::start_refresh(&s.conn)?;
    // Remove before pricing: this also removes evidence from the duration
    // inference even if its immutable cold record remains on disk.
    s.conn.execute_batch(
        "DELETE FROM analytics_records WHERE id IN (SELECT id FROM analytics_changes)",
    )?;
    refresh_prices(&s.conn, ttl_changes(&s.conn)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{archive, config::Config, storage::clock};
    use analytics::Filter;
    use chrono::Duration;
    use serde_json::{Value, json};

    // Two halves of one comparison, so they run side by side: every route over all time, and over a bounded range.
    #[test]
    fn summaries_and_search_match_raw_through_correction_eviction_purge_and_restore() {
        summaries_and_search_match_raw(false);
    }

    #[test]
    fn bounded_summaries_match_raw_through_correction_eviction_purge_and_restore() {
        summaries_and_search_match_raw(true);
    }

    fn summaries_and_search_match_raw(bounded: bool) {
        let temp = tempfile::tempdir().unwrap();
        let mut config: Config =
            toml::from_str(include_str!("../../../config/default.toml")).unwrap();
        config.storage.duckdb_path = temp.path().join("stats.duckdb").to_string_lossy().into();
        config.storage.archive_path = temp.path().join("archive").to_string_lossy().into();
        let store = Store::open(&config).unwrap();
        let raw = store.try_clone().unwrap();
        let before = clock() - Duration::days(45);
        let after = before + Duration::hours(2);
        let write = |kind, id, project, at: chrono::DateTime<chrono::Utc>, data: Value| {
            let at = at.to_rfc3339();
            store
                .put(
                    "test", kind, id, project, "thread-1", "run-1", &at, &at, "partial", "fixture",
                    data,
                )
                .unwrap();
        };
        write(
            "thread",
            "thread-1",
            "project-1",
            before,
            json!({"model":"gpt-5.4"}),
        );
        write("project", "project-1", "project-1", before, json!({}));
        write(
            "run",
            "run-1",
            "project-1",
            before,
            json!({"model":"gpt-5.4","status":"completed","provider":"codex"}),
        );
        write(
            "run",
            "run-2",
            "project-1",
            before,
            json!({"model":"gpt-5.4","status":"cancelled","provider":"codex"}),
        );
        write(
            "model_turn",
            "turn-1",
            "project-1",
            after,
            json!({"model":"gpt-5.4","usage_status":"complete","input_tokens":42,"output_tokens":11,"total_tokens":53,"duration_ms":53}),
        );
        write(
            "tool",
            "tool-1",
            "project-1",
            before,
            json!({"tool_name":"shell","tool_category":"shell","status":"completed","duration_ms":9,"exit_code":0,"content_redacted":"A pearl in a shell"}),
        );
        write(
            "tool",
            "tool-2",
            "project-1",
            after,
            json!({"tool_name":"shell","tool_category":"shell","status":"failed","duration_ms":27,"exit_code":1,"content_redacted":"Another pearl"}),
        );
        store.conn.execute_batch(
            "INSERT INTO quota_samples VALUES
             ('fixture','hourly','2025-01-01T00:00:00Z',23,'2025-01-01T01:00:00Z',60,NULL,'fixture'),
             ('fixture','hourly','2025-01-01T01:00:00Z',0,'2025-01-01T02:00:00Z',60,NULL,'fixture'),
             ('fixture','hourly','2025-01-01T01:20:00Z',NULL,NULL,60,NULL,'fixture')",
        ).unwrap();
        store.enable_analytics().unwrap();

        let assert_equivalent = |raw: &Store, optimized: &Store| {
            for route in [
                "overview",
                "models",
                "activity/hourly",
                "usage/projects",
                "usage/machines",
                "usage/tools",
                "usage/tool-hours",
                "usage/tool-summary",
                "usage/efficiency",
                "model-turns",
                "data-quality",
                "data-quality/fields",
                "storage",
                "quota/windows",
                "cost/coverage",
                "threads",
                "projects",
                "tool-calls",
                "search",
                "timeline",
                "cost/thread",
            ] {
                let f = Filter {
                    since: bounded.then(|| (before + Duration::minutes(5)).to_rfc3339()),
                    until: bounded.then(|| (after + Duration::minutes(5)).to_rfc3339()),
                    project: bounded.then(|| "project-1".into()),
                    instance: (bounded && route == "storage").then(|| "test".into()),
                    id: (route == "timeline" || route == "cost/thread").then(|| "thread-1".into()),
                    q: (route == "search").then(|| "pearl".into()),
                    include_content: (route == "search" || route == "timeline").then_some(true),
                    limit: (bounded && matches!(route, "threads" | "model-turns" | "tool-calls"))
                        .then_some(1000),
                    ..Filter::default()
                };
                let expected = analytics::query(raw, route, &f).unwrap();
                let actual = analytics::query(optimized, route, &f)
                    .unwrap_or_else(|error| panic!("{route} (bounded={bounded}): {error}"));
                assert_eq!(expected, actual, "{route} (bounded={bounded})");
            }
            for status in ["completed", "failed", "cancelled"] {
                let since = bounded.then(|| (before + Duration::minutes(5)).to_rfc3339());
                let scope = Filter {
                    status: Some(status.into()),
                    project: Some("project-1".into()),
                    since,
                    ..Filter::default()
                };
                for route in [
                    "overview",
                    "data-quality",
                    "threads",
                    "tool-calls",
                    "usage/tools",
                ] {
                    assert_eq!(
                        analytics::query(raw, route, &scope).unwrap(),
                        analytics::query(optimized, route, &scope).unwrap(),
                        "{route} ({status}, bounded={bounded})",
                    );
                }
            }
        };
        assert_equivalent(&raw, &store);
        let search = |filter: Filter| {
            assert_eq!(
                analytics::query(&raw, "search", &filter).unwrap(),
                analytics::query(&store, "search", &filter).unwrap()
            );
        };
        for term in [
            "EAR",
            "%nou%",
            "a p%rl",
            "another%pearl",
            "nonexistent",
            "_",
        ] {
            search(Filter {
                q: Some(term.into()),
                limit: Some(1),
                offset: Some(1),
                ..Filter::default()
            });
        }
        let mut page = Filter {
            q: Some("pearl".into()),
            cursor: Some("start".into()),
            limit: Some(1),
            ..Filter::default()
        };
        search(page.clone());
        page.cursor = Some(
            analytics::query(&raw, "search", &page).unwrap()["next_cursor"]
                .as_str()
                .unwrap()
                .to_string(),
        );
        search(page);
        search(Filter {
            q: Some("pearl".into()),
            offset: Some(300),
            ..Filter::default()
        });
        cold::compact(&config, &store).unwrap();
        assert_equivalent(&raw, &store);
        write(
            "run",
            "run-1",
            "project-1",
            clock(),
            json!({"model":"gpt-5.4","status":"failed","provider":"codex"}),
        );
        assert_equivalent(&raw, &store);
        write(
            "tool",
            "tool-1",
            "project-2",
            clock(),
            json!({"tool_name":"patch","duration_ms":80,"content_redacted":"Corrected record"}),
        );
        assert_equivalent(&raw, &store);
        let snapshot = archive::run(&config, &store, "run").unwrap();
        store.purge("thread", "thread-1").unwrap();
        assert_equivalent(&raw, &store);

        let mut target = config.clone();
        target.storage.duckdb_path = temp.path().join("restore.duckdb").to_string_lossy().into();
        target.storage.archive_path = temp.path().join("restore-archive").to_string_lossy().into();
        let restored = Store::open(&target).unwrap();
        let restored_raw = restored.try_clone().unwrap();
        restored.enable_analytics().unwrap();
        archive::restore(
            &restored,
            std::path::Path::new(snapshot["path"].as_str().unwrap()),
        )
        .unwrap();
        assert_equivalent(&restored_raw, &restored);
        assert_eq!(
            analytics::query(
                &restored,
                "search",
                &Filter {
                    q: Some("record".into()),
                    ..Filter::default()
                }
            )
            .unwrap()["data"],
            json!([])
        );
    }

    #[test]
    fn a_new_price_list_recalculates_costs_and_leaves_everything_else_in_place() {
        let temp = tempfile::tempdir().unwrap();
        let config: Config = toml::from_str(&crate::config::default_config(temp.path())).unwrap();
        let tables = [
            "analytics_costs",
            "analytics_hours",
            "analytics_status_hours",
            "analytics_thread_costs",
            "analytics_status_thread_costs",
            "analytics_usage_threads",
            "analytics_usage_series",
        ];
        let digests = |s: &Store| -> Vec<(String, i64, String)> {
            tables
                .iter()
                .map(|table| {
                    // The order inside a list of durations is not defined, so it is left out of the comparison.
                    let columns: String = s
                        .conn
                        .query_row(
                            "SELECT string_agg(CASE WHEN data_type LIKE '%[]' THEN 'list_sort('||column_name||')'
                                 WHEN data_type='DOUBLE' THEN 'round('||column_name||',6)' ELSE column_name END,',' ORDER BY column_index)
                             FROM duckdb_columns() WHERE table_name=? AND database_name=current_database()",
                            [table],
                            |r| r.get(0),
                        )
                        .unwrap();
                    s.conn
                        .query_row(
                            &format!("SELECT count(*),coalesce(bit_xor(hash({columns})),0)::VARCHAR FROM {table}"),
                            [],
                            |r| Ok((table.to_string(), r.get(0)?, r.get(1)?)),
                        )
                        .unwrap()
                })
                .collect()
        };
        let expected = {
            let store = Store::open(&config).unwrap();
            crate::fixture::build(&store, "local", "2026-11-27T12:00:00Z").unwrap();
            // One turn over the long-context limit made of two requests below it, whose session log is gone.
            store
                .put(
                    "local", "model_turn", "two-requests", "p", "t", "r", "2026-11-20T12:00:00Z",
                    "2026-11-20T12:00:00Z", "complete", "test",
                    json!({"provider":"codex","model":"gpt-6.1-sol","usage_status":"complete","input_tokens":400_000,
                        "cached_input_tokens":0,"output_tokens":2_000,"reasoning_tokens":0}),
                )
                .unwrap();
            let request = |id: &str| {
                json!({"id":id,"at":"2026-11-20T12:00:00Z","model":"gpt-6.1-sol",
                "tokens":[200_000,0,0,1_000,0]})
            };
            store
                .conn
                .execute(
                    "INSERT INTO request_cost_evidence(turn_id,payload_hash,price_version,file_key,requests_json,reconciled,units,tier,unknown_ttl_units)
                     SELECT id,payload_hash,'2026-01-01.1','gone',?,true,[1,1,1,1,1],'standard',0 FROM records WHERE source_id='two-requests'",
                    [json!([request("a"), request("b")]).to_string()],
                )
                .unwrap();
            store.enable_analytics().unwrap();
            let exact = |s: &Store| -> (String, i64) {
                s.conn
                    .query_row(
                        "SELECT cost_status,units_total::BIGINT FROM analytics_costs JOIN analytics_records USING(id)
                         WHERE source_id='two-requests'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .unwrap()
            };
            let (_, one) = cost::request_price(
                "gpt-6.1-sol",
                "2026-11-20T12:00:00Z",
                [200_000, 0, 0, 1_000, 0],
                0,
            )
            .unwrap();
            assert_eq!(
                exact(&store),
                ("priced".into(), 2 * one.iter().sum::<i64>())
            );
            let expected = digests(&store);
            assert!(
                expected.iter().all(|(_, rows, _)| *rows > 0),
                "{expected:?}"
            );
            // As an older price list left it: other costs everywhere, and a mark on what must not be built again.
            for table in tables {
                let priced = if table.starts_with("analytics_usage") {
                    "true"
                } else {
                    "cost_status IS NOT NULL"
                };
                store
                    .conn
                    .execute(
                        &format!("UPDATE {table} SET units_total=coalesce(units_total,0)+1 WHERE {priced}"),
                        [],
                    )
                    .unwrap();
            }
            store
                .conn
                .execute_batch("COMMENT ON TABLE analytics_records IS 'kept'; COMMENT ON TABLE analytics_threads IS 'kept'")
                .unwrap();
            store
                .conn
                .execute_batch("UPDATE request_cost_evidence SET price_version='2026-01-01.1',units=[1,1,1,1,1],tier='long'")
                .unwrap();
            store
                .set(VERSION, &format!("{LAYOUT}:2026-01-01.1"))
                .unwrap();
            assert_ne!(digests(&store), expected);
            expected
        };
        let store = Store::open(&config).unwrap();
        assert!(!current(&store));
        store.enable_analytics().unwrap();
        assert!(current(&store));
        assert_eq!(digests(&store), expected);
        let kept: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM duckdb_tables() WHERE comment='kept'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kept, 2, "records and thread counters were built again");
    }

    #[test]
    fn orphan_counter_updates_when_thread_metadata_arrives() {
        let temp = tempfile::tempdir().unwrap();
        let config: Config = toml::from_str(&crate::config::default_config(temp.path())).unwrap();
        let store = Store::open(&config).unwrap();
        store.enable_analytics().unwrap();
        let at = clock().to_rfc3339();
        let missing = || {
            analytics::query(&store, "data-quality", &Filter::default()).unwrap()
                ["missing_thread_relationships"]
                .clone()
        };
        store
            .put(
                "fixture",
                "prompt",
                "prompt-1",
                "project-1",
                "thread-1",
                "",
                &at,
                &at,
                "partial",
                "fixture",
                json!({}),
            )
            .unwrap();
        assert_eq!(missing(), 1);
        store
            .put(
                "fixture",
                "thread",
                "thread-1",
                "project-2",
                "",
                "",
                &at,
                &at,
                "partial",
                "fixture",
                json!({}),
            )
            .unwrap();
        assert_eq!(missing(), 0);
    }
}
