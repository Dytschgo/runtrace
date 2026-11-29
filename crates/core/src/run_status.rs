//! The statuses of related runs, grouped by the relationship records use.
use anyhow::Result;
use duckdb::Connection;

pub(crate) fn mask(status: &str) -> String {
    format!(
        "CASE {status} WHEN 'running' THEN 1 WHEN 'completed' THEN 2 \
        WHEN 'failed' THEN 4 WHEN 'cancelled' THEN 8 ELSE 0 END"
    )
}

const KEY_KIND: &str = "CASE r.kind WHEN 'run' THEN 0 WHEN 'thread' THEN 1 WHEN 'project' THEN 2 WHEN 'instance' THEN 3 ELSE 4 END";
const KEY_VALUE: &str = "CASE r.kind WHEN 'run' THEN r.id WHEN 'thread' THEN r.source_id
    WHEN 'project' THEN r.source_id WHEN 'instance' THEN '' ELSE nullif(r.run_id,'') END";

fn keys(predicate: &str) -> String {
    format!(
        "SELECT instance_id AS related_instance,unnest([0,1,2,3,4]) AS key_kind,
           unnest([id,thread_id,project_id,'',source_id]) AS key_value,{} AS status_bit
         FROM analytics_records WHERE kind='run' AND status IN ('running','completed','failed','cancelled')
         AND {predicate}",
        mask("status"),
    )
}

pub(crate) fn join(predicate: &str) -> String {
    format!(
        "(SELECT r.*,run_status_mask FROM (SELECT * FROM analytics_records r WHERE {predicate}) r
         JOIN analytics_run_status_keys m
           ON m.related_instance=r.instance_id AND m.key_kind=({KEY_KIND}) AND m.key_value=({KEY_VALUE}))",
    )
}

const KEY_COLUMNS: &str = "related_instance,key_kind,key_value";
const STATUS_COUNTS: &str = "running,completed,failed,cancelled";
const COUNTS_TO_MASK: &str = "(CASE WHEN running>0 THEN 1 ELSE 0 END)
    +(CASE WHEN completed>0 THEN 2 ELSE 0 END)
    +(CASE WHEN failed>0 THEN 4 ELSE 0 END)
    +(CASE WHEN cancelled>0 THEN 8 ELSE 0 END)";

fn status_counts(source: &str, count: &str) -> String {
    format!(
        "SELECT {KEY_COLUMNS},
           coalesce({count} FILTER (WHERE status_bit=1),0)::BIGINT AS running,
           coalesce({count} FILTER (WHERE status_bit=2),0)::BIGINT AS completed,
           coalesce({count} FILTER (WHERE status_bit=4),0)::BIGINT AS failed,
           coalesce({count} FILTER (WHERE status_bit=8),0)::BIGINT AS cancelled
         FROM ({source}) WHERE key_value IS NOT NULL GROUP BY ALL"
    )
}

pub(crate) fn rebuild(conn: &Connection) -> Result<()> {
    conn.execute_batch(&format!(
        "CREATE OR REPLACE TABLE analytics_run_status_keys AS
           SELECT *,{COUNTS_TO_MASK} AS run_status_mask FROM ({})
           ORDER BY key_kind,key_value,related_instance",
        status_counts(&keys("true"), "count(*)"),
    ))?;
    Ok(())
}

pub(crate) fn stage(conn: &Connection) -> Result<()> {
    conn.execute_batch(&format!(
        "CREATE OR REPLACE TEMP TABLE analytics_previous_status AS {}",
        keys("id IN (SELECT id FROM analytics_changes)"),
    ))?;
    Ok(())
}

pub(crate) fn extend_dirty(conn: &Connection) -> Result<()> {
    let changed = keys("id IN (SELECT id FROM analytics_changes)");
    conn.execute_batch(&format!(
        "CREATE OR REPLACE TEMP TABLE analytics_dirty_status AS
           SELECT * FROM ({}) WHERE running<>0 OR completed<>0 OR failed<>0 OR cancelled<>0",
        status_counts(
            &format!(
                "SELECT *,1 AS delta FROM ({changed})
                      UNION ALL SELECT *,-1 AS delta FROM analytics_previous_status"
            ),
            "sum(delta)",
        ),
    ))?;
    if conn.query_row("SELECT EXISTS(FROM analytics_dirty_status)", [], |r| {
        r.get(0)
    })? {
        // The counts preserve contributions from runs outside this write.
        // Only changes to the resulting mask invalidate dependent rollups.
        conn.execute_batch(&format!(
            "CREATE OR REPLACE TEMP TABLE analytics_next_status AS
               SELECT *,{COUNTS_TO_MASK} AS run_status_mask FROM (
                 SELECT {KEY_COLUMNS}, coalesce(p.run_status_mask,0) AS previous_mask,
                      coalesce(p.running,0)+d.running AS running,
                      coalesce(p.completed,0)+d.completed AS completed,
                      coalesce(p.failed,0)+d.failed AS failed,
                      coalesce(p.cancelled,0)+d.cancelled AS cancelled
                 FROM analytics_dirty_status d LEFT JOIN analytics_run_status_keys p USING({KEY_COLUMNS})
               );
             DELETE FROM analytics_run_status_keys WHERE ({KEY_COLUMNS}) IN (
               SELECT ({KEY_COLUMNS}) FROM analytics_next_status
             );
             INSERT INTO analytics_run_status_keys
               SELECT {KEY_COLUMNS},{STATUS_COUNTS},run_status_mask
               FROM analytics_next_status WHERE run_status_mask<>0",
        ))?;
        // A run can change the membership of metadata and children outside
        // its own bucket. Select these by relationship, not by run timestamp.
        conn.execute_batch(&format!(
            "CREATE OR REPLACE TEMP TABLE analytics_status_dependents AS
             SELECT r.bucket,r.instance_id,r.project_id,r.thread_id,r.kind FROM analytics_records r
             SEMI JOIN (FROM analytics_next_status WHERE run_status_mask<>previous_mask AND key_kind<>0) d
                ON d.related_instance=r.instance_id
                AND d.key_kind=({KEY_KIND}) AND d.key_value=({KEY_VALUE});
             INSERT INTO analytics_dirty_hours
               SELECT DISTINCT bucket,instance_id,project_id FROM analytics_status_dependents;
             INSERT INTO analytics_dirty_threads
               SELECT DISTINCT instance_id,thread_id FROM analytics_status_dependents WHERE kind='model_turn'",
        ))?;
    }
    Ok(())
}
