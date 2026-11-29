//! Derived SQL tables for the logical record set (hot plus published cold).
//! Eviction changes the location of a record, so it leaves these tables alone.
use crate::analytics_revision::ChangedRecord;
use crate::{analytics, cold, cost, rollups, storage::Store};
use anyhow::Result;
use duckdb::{Connection, params};

const VERSION: &str = "analytics:read_model";
const LAYOUT: &str = "7";

pub(crate) fn current(s: &Store) -> bool {
    s.setting(VERSION).as_deref() == Some(&format!("{LAYOUT}:{}", cost::version()))
}

pub(crate) fn initialize(s: &Store) -> Result<()> {
    let tx = s.conn.unchecked_transaction()?;
    if s.setting(VERSION).as_deref() == Some(&format!("6:{}", cost::version())) {
        rollups::rebuild_record_counters(s)?;
    } else {
        rebuild(s)?;
    }
    crate::quota::refresh_windows(s)?;
    s.set(VERSION, &format!("{LAYOUT}:{}", cost::version()))?;
    tx.commit()?;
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
         CREATE INDEX analytics_record_id ON analytics_records (id);
         CREATE INDEX analytics_thread_id ON analytics_records (thread_id);
         CREATE INDEX analytics_source_id ON analytics_records (source_id);
         DROP TABLE IF EXISTS analytics_costs;
         CREATE TABLE analytics_costs AS {};
         CREATE INDEX analytics_cost_id ON analytics_costs (id);",
        projection(&record_source),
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
                for bounded in [false, true] {
                    let f = Filter {
                        since: bounded.then(|| (before + Duration::minutes(5)).to_rfc3339()),
                        until: bounded.then(|| (after + Duration::minutes(5)).to_rfc3339()),
                        project: bounded.then(|| "project-1".into()),
                        instance: (bounded && route == "storage").then(|| "test".into()),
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
        let search = |filter: Filter| {
            assert_eq!(
                analytics::query(&raw, "search", &filter).unwrap(),
                analytics::query(&store, "search", &filter).unwrap()
            );
        };
        for term in ["pearl", "a p%rl", "nonexistent", "_"] {
            search(Filter {
                q: Some(term.into()),
                limit: Some(1),
                offset: Some(1),
                ..Filter::default()
            });
        }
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
