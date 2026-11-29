//! Derived SQL tables for the logical record set (hot plus published cold).
//! Eviction changes the location of a record, so it leaves these tables alone.
use crate::analytics_revision::ChangedRecord;
use crate::{analytics, cold, config::Config, cost, rollups, storage::Store};
use anyhow::{Context, Result};
use duckdb::{Connection, params};

const VERSION: &str = "analytics:read_model";
const LAYOUT: &str = "6";
const RECORD_INDEXES: [&str; 3] = [
    "CREATE INDEX analytics_record_id ON analytics_records (id)",
    "CREATE INDEX analytics_thread_id ON analytics_records (thread_id)",
    "CREATE INDEX analytics_source_id ON analytics_records (source_id)",
];
const COST_INDEX: &str = "CREATE INDEX analytics_cost_id ON analytics_costs (id)";

pub(crate) fn current(s: &Store) -> bool {
    s.setting(VERSION).as_deref() == Some(&format!("{LAYOUT}:{}", cost::version()))
}

pub(crate) fn initialize(s: &Store) -> Result<()> {
    let tx = s.conn.unchecked_transaction()?;
    rebuild(s)?;
    s.set(VERSION, &format!("{LAYOUT}:{}", cost::version()))?;
    s.commit_read_model(tx)?;
    Ok(())
}

/// An exclusive backfill can materialize committed segments in bounded groups.
/// The version is published only when every derived table is complete.
pub(crate) fn initialize_import(s: &mut Store, c: &Config) -> Result<()> {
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
    rollups::rebuild(s).context("Calculate initial rollups")?;
    // Native ART builders retain buffers until their connection closes.
    for index in RECORD_INDEXES.into_iter().chain([COST_INDEX]) {
        s.reopen_import_writer(c)?;
        s.conn
            .execute_batch(index)
            .context("Build initial analytics index")?;
    }
    s.reopen_import_writer(c)?;
    s.set(VERSION, &format!("{LAYOUT}:{}", cost::version()))?;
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
         {COST_INDEX};",
        projection(&record_source),
        RECORD_INDEXES.join(";"),
        priced("kind='model_turn'"),
    ))?;
    rollups::rebuild(s)
}

fn priced(predicate: &str) -> String {
    let pricing = cost::ctes().replace("JOIN records r", "JOIN analytics_records r");
    format!(
        "WITH cost_input AS (SELECT * FROM analytics_records WHERE {predicate}), {pricing}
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

pub(crate) fn record_view(s: &Store) -> Result<()> {
    let cutoff = (crate::storage::clock() - chrono::Duration::days(s.content_retention_days))
        .timestamp_micros();
    s.conn.execute_batch(&format!(
        "CREATE OR REPLACE TEMP VIEW records AS SELECT * EXCLUDE(expired) REPLACE(
          CASE WHEN expired THEN NULL ELSE search_text END AS search_text,
          CASE WHEN expired AND preview_doc IS NOT NULL THEN
            CAST(json_merge_patch(preview_doc,'{{\"content_redacted\":null,\"content_truncated\":null}}') AS VARCHAR)
            ELSE preview_doc END AS preview_doc,
          CASE WHEN expired THEN NULL ELSE redacted_characters END AS redacted_characters,
          CASE WHEN expired THEN expired_json_characters ELSE json_characters END AS json_characters
        ) FROM (SELECT *,
            kind IN ('prompt','answer','tool','agent') AND at_us<{cutoff} AS expired
            FROM analytics_records)"
    ))?;
    Ok(())
}

pub(crate) fn retain_content(s: &Store, days: i64) -> Result<()> {
    let cutoff = (crate::storage::clock() - chrono::Duration::days(days)).timestamp_micros();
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

fn changed_records(conn: &Connection) -> Result<Vec<ChangedRecord>> {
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

fn ttl_changes(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM request_cost_evidence
             WHERE turn_id IN (SELECT id FROM analytics_changes) AND write_5m+write_1h>0)",
        [],
        |row| row.get(0),
    )?)
}

pub(crate) fn refresh_prices(conn: &Connection, refresh_ttl: bool) -> Result<()> {
    // Evidence can change an inferred duration on another turn. Only turns
    // with cache writes can use that inference, even across archive segments.
    let changed = "id IN (SELECT id FROM analytics_changes)";
    let affected = if refresh_ttl {
        " OR id IN (SELECT id FROM analytics_records WHERE kind='model_turn' AND cache_write_tokens>0)"
    } else {
        ""
    };
    let predicate = format!("{changed}{affected}");
    conn.execute_batch(&format!(
        "DELETE FROM analytics_costs WHERE {predicate};
         INSERT INTO analytics_costs {};",
        priced(&format!("kind='model_turn' AND ({predicate})")),
    ))?;
    rollups::finish_refresh(conn, &predicate)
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

    #[test]
    fn summaries_and_search_match_raw_through_correction_eviction_purge_and_restore() {
        let temp = tempfile::tempdir().unwrap();
        let mut config: Config =
            toml::from_str(include_str!("../../../config/default.toml")).unwrap();
        config.storage.duckdb_path = temp.path().join("stats.duckdb").to_string_lossy().into();
        config.storage.archive_path = temp.path().join("archive").to_string_lossy().into();
        let store = Store::open(&config).unwrap();
        let raw = store.try_clone().unwrap();
        let before = clock() - Duration::days(45);
        let after = before + Duration::minutes(15);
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
                "cost/coverage",
                "threads",
                "projects",
                "tool-calls",
                "search",
                "timeline",
                "cost/thread",
            ] {
                for bounded in [false, true] {
                    let f = Filter {
                        since: bounded.then(|| (before + Duration::minutes(5)).to_rfc3339()),
                        until: bounded.then(|| (after + Duration::minutes(5)).to_rfc3339()),
                        project: bounded.then(|| "project-1".into()),
                        id: (route == "timeline" || route == "cost/thread")
                            .then(|| "thread-1".into()),
                        q: (route == "search").then(|| "pearl".into()),
                        include_content: (route == "search" || route == "timeline").then_some(true),
                        ..Filter::default()
                    };
                    let expected = analytics::query(raw, route, &f).unwrap();
                    let actual = analytics::query(optimized, route, &f)
                        .unwrap_or_else(|error| panic!("{route} (bounded={bounded}): {error}"));
                    assert_eq!(expected, actual, "{route} (bounded={bounded})");
                }
            }
        };
        assert_equivalent(&raw, &store);
        cold::compact(&config, &store).unwrap();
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
}
