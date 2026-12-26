//! Cost totals and per-thread cost breakdowns for analytics.
use super::{Filter, STATUS_MATCH, TURN_RUN_STATUS};
use crate::{cost, storage::Store};
use anyhow::Result;
use serde_json::{Value, json};

pub(super) fn add_cost_totals(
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

pub(super) fn indexed_cost_scope(input: &str, placeholders: &str) -> String {
    format!(
        "WITH cost_input AS ({input}), costed AS (
           SELECT i.*,c.* EXCLUDE(id,payload_hash) FROM cost_input i LEFT JOIN (
             SELECT * FROM analytics_costs WHERE id IN ({placeholders}) OFFSET 0
           ) c USING(id,payload_hash))"
    )
}

/// A thread's rows as cost input, and the query prefix that prices them. The first parameter is the thread.
fn thread_scope(s: &Store, filter: &str) -> (&'static str, String, String) {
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
    (source, criteria, scope)
}

/// What the whole thread `f.id` cost.
pub(crate) fn thread_total(
    s: &Store,
    f: &Filter,
    filter: &str,
    args: &[&dyn duckdb::ToSql],
) -> Result<Option<Value>> {
    let (_, _, scope) = thread_scope(s, filter);
    let mut args = args.to_vec();
    args.insert(0, &f.id);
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
    Ok(s.rows(&summary_sql, &args)?.into_iter().next())
}

pub(super) fn thread_cost(
    s: &Store,
    f: &Filter,
    filter: &str,
    args: &[&dyn duckdb::ToSql],
) -> Result<Value> {
    let summary = thread_total(s, f, filter, args)?;
    let mut args = args.to_vec();
    args.insert(0, &f.id);
    let (source, criteria, scope) = thread_scope(s, filter);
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
        json!({"data":rows,"summary":summary,"limit":limit,"offset":offset,
        "currency":"USD","capture_quality":"partial","tool_cost_status":"unavailable",
        "null_semantics":"null means unavailable, never zero"}),
    )
}
