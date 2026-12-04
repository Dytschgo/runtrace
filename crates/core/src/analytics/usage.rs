//! Additive provider-turn facts for the Overview and Harnesses first reads.
use super::{DRIVER, Filter, provider_sql};
use crate::{cost, rollups::HOUR, run_status, storage::Store};
use anyhow::{Result, ensure};
use duckdb::{Connection, ToSql};
use serde_json::{Value, json};

const SLICE: i64 = 300_000_000;
const MINUTE: i64 = 60_000_000;
const METRICS: [(&str, &str); 7] = [
    ("total_tokens", "complete_total"),
    ("input_tokens", "input_tokens"),
    ("uncached_input_tokens", "uncached"),
    ("cached_input_tokens", "cached_input_tokens"),
    ("cache_write_tokens", "cache_write_tokens"),
    ("output_tokens", "output_tokens"),
    ("reasoning_tokens", "reasoning_tokens"),
];
const DIMS: &str = "slice, record_hour, instance_id, project_id, thread_id, model, driver, provider_family, run_status_mask";
const ALL_DIMS: &str =
    "slice, record_hour, instance_id, project_id, model, driver, provider_family, run_status_mask";

pub(super) fn handles(name: &str) -> bool {
    matches!(name, "usage/harnesses" | "usage/threads" | "usage/series")
}

pub(super) fn validate(name: &str, f: &Filter) -> Result<()> {
    if name == "usage/series" {
        ensure!(
            f.group_by
                .as_deref()
                .is_none_or(|by| ["model", "harness", "provider", "project"].contains(&by)),
            "group_by must be model, harness, provider or project"
        );
        ensure!(
            f.bucket_minutes
                .is_none_or(|minutes| [5, 15, 60, 360, 1440, 10080].contains(&minutes)),
            "bucket_minutes must be 5, 15, 60, 360, 1440 or 10080"
        );
        ensure!(
            f.bucket_offset_minutes
                .is_none_or(|minutes| (-10080..=10080).contains(&minutes) && minutes % 5 == 0),
            "bucket_offset_minutes must be a multiple of 5 between -10080 and 10080"
        );
        ensure!(
            f.series_metric.as_deref().is_none_or(|metric| {
                ["all", "turns"].contains(&metric)
                    || METRICS.iter().any(|(name, _)| *name == metric)
            }),
            "series_metric must be a token metric, turns or all"
        );
    }
    Ok(())
}

fn measures(aggregate: bool) -> String {
    let mut fields = Vec::new();
    for (name, raw) in METRICS {
        if aggregate {
            fields.extend([
                format!("sum({name}) AS {name}"),
                format!("sum({name}_rows) AS {name}_rows"),
                format!("sum({name}_turns) AS {name}_turns"),
                format!("sum(complete_{name}) AS complete_{name}"),
            ]);
        } else {
            fields.extend([
                format!("sum({raw}) AS {name}"),
                format!("count({raw}) AS {name}_rows"),
                format!("count({raw}) FILTER(WHERE NOT log_row) AS {name}_turns"),
                format!("sum({raw}) FILTER(WHERE complete_total IS NOT NULL) AS complete_{name}"),
            ]);
        }
    }
    if aggregate {
        fields.push(
            "sum(records) records,sum(turns) turns,sum(with_usage_turns) with_usage_turns,
            sum(parts_only_records) parts_only_records,min(first_at) first_at,max(last_at) last_at,
            sum(units_total) units_total,sum(costed_turns) costed_turns"
                .into(),
        );
    } else {
        fields.push(
            "count(*) records,count(*) FILTER(WHERE NOT log_row) turns,
            count(*) FILTER(WHERE NOT log_row AND summary_has_usage) with_usage_turns,
            count(*) FILTER(WHERE complete_total IS NULL AND has_usage) parts_only_records,
            min(occurred_at) first_at,max(occurred_at) last_at,
            sum(units_total) FILTER(WHERE NOT log_row) units_total,
            count(units_total) FILTER(WHERE NOT log_row) costed_turns"
                .into(),
        );
    }
    fields.join(",")
}

fn summarize(source: &str, dims: &str) -> String {
    format!("SELECT {dims},{} FROM (
        SELECT *,at_us // {SLICE} - CASE WHEN at_us % {SLICE}<0 THEN 1 ELSE 0 END slice,
            CASE WHEN usage_status='complete' THEN total_tokens END complete_total,
            CASE WHEN input_tokens IS NOT NULL THEN greatest(0,input_tokens-coalesce(cached_input_tokens,0)-coalesce(cache_write_tokens,0)) END uncached,
            usage_source IS NOT DISTINCT FROM 'session_log' log_row,
            coalesce(input_tokens,cached_input_tokens,output_tokens,reasoning_tokens,
                CASE WHEN usage_status='complete' THEN total_tokens END) IS NOT NULL summary_has_usage,
            (summary_has_usage OR cache_write_tokens IS NOT NULL) has_usage
        FROM {source}
    ) GROUP BY ALL", measures(false))
}

fn materialized(predicate: &str) -> String {
    format!("(SELECT r.at_us,r.bucket record_hour,r.occurred_at,r.instance_id,r.project_id,r.thread_id,r.model,r.driver,r.provider_family,
            r.usage_status,r.usage_source,r.total_tokens,r.input_tokens,r.cached_input_tokens,
            r.cache_write_tokens,r.output_tokens,r.reasoning_tokens,c.units_total,coalesce(m.run_status_mask,0) run_status_mask
        FROM (FROM analytics_records r WHERE kind='model_turn' AND ({predicate})) r
        LEFT JOIN analytics_costs c USING(id,payload_hash)
        LEFT JOIN (FROM analytics_run_status_keys WHERE key_kind=4) m
          ON m.related_instance=r.instance_id AND m.key_value=nullif(r.run_id,''))")
}

pub(crate) fn rebuild(conn: &Connection) -> Result<()> {
    conn.execute_batch(&format!(
        "CREATE OR REPLACE TABLE analytics_usage_threads AS {} ORDER BY slice,instance_id,project_id;
         CREATE OR REPLACE TABLE analytics_usage_series AS
           SELECT {ALL_DIMS},{} FROM analytics_usage_threads GROUP BY ALL ORDER BY slice,instance_id,project_id",
        summarize(&materialized("true"), DIMS),
        measures(true)
    ))?;
    Ok(())
}

pub(crate) fn refresh(conn: &Connection) -> Result<()> {
    let dirty = |table: &str, bucket: &str| {
        format!(
            "EXISTS (SELECT 1 FROM analytics_dirty_hours d
        WHERE {table}.{bucket} IS NOT DISTINCT FROM d.bucket AND {table}.instance_id=d.instance_id
        AND {table}.project_id IS NOT DISTINCT FROM d.project_id)"
        )
    };
    // One SQL statement can change a turn, its price, or the run it belongs to.
    // The shared dirty hours already account for all three cases.
    let dirty_usage = dirty("a", "record_hour");
    let dirty_raw = dirty("r", "bucket");
    conn.execute_batch(&format!(
        "DELETE FROM analytics_usage_threads a WHERE {dirty_usage};
         INSERT INTO analytics_usage_threads {};
         DELETE FROM analytics_usage_series a WHERE {dirty_usage};
         INSERT INTO analytics_usage_series SELECT {ALL_DIMS},{} FROM analytics_usage_threads a
            WHERE {dirty_usage} GROUP BY ALL",
        summarize(&materialized(&dirty_raw), DIMS),
        measures(true)
    ))?;
    Ok(())
}

pub(super) fn query(
    s: &Store,
    name: &str,
    f: &Filter,
    since: Option<i64>,
    until: Option<i64>,
) -> Result<Value> {
    validate(name, f)?;
    let threads = name == "usage/threads";
    let dims = if threads { DIMS } else { ALL_DIMS };
    let mut where_sql = vec!["true".to_owned()];
    let mut args: Vec<&dyn ToSql> = vec![];
    for (column, value) in [
        ("project_id", &f.project),
        ("instance_id", &f.instance),
        ("model", &f.model),
        ("provider_family", &f.provider),
        ("driver", &f.harness),
        ("thread_id", &f.id),
    ] {
        if let Some(value) = value.as_ref().filter(|_| column != "thread_id" || threads) {
            where_sql.push(format!("{column}=?"));
            args.push(value);
        }
    }
    if let Some(status) = &f.status {
        where_sql.push(format!(
            "(run_status_mask & ({}))<>0",
            run_status::mask("?")
        ));
        args.push(status);
    }
    let condition = where_sql.join(" AND ");
    let raw_filter = time_filter("at_us", since, until);
    let input = if s.analytics_ready() {
        let table = if threads {
            "analytics_usage_threads"
        } else {
            "analytics_usage_series"
        };
        let slice_since = since.map(|time| time.div_euclid(SLICE));
        let slice_until = until.map(|time| time.div_euclid(SLICE));
        let slice_filter = time_filter("slice", slice_since, slice_until);
        let edges: Vec<_> = [slice_since, slice_until]
            .into_iter()
            .flatten()
            .map(|t| t.to_string())
            .collect();
        if edges.is_empty() {
            format!("SELECT * FROM {table} WHERE {condition}")
        } else {
            let edges = edges.join(",");
            let edge_hours = [slice_since, slice_until]
                .into_iter()
                .flatten()
                .flat_map(|slice| [slice * SLICE / HOUR, ((slice + 1) * SLICE - 1) / HOUR])
                .map(|hour| hour.to_string())
                .collect::<Vec<_>>()
                .join(",");
            let boundary = summarize(
                &materialized(&format!("bucket IN ({edge_hours}) AND {raw_filter}
                    AND (at_us // {SLICE} - CASE WHEN at_us % {SLICE}<0 THEN 1 ELSE 0 END) IN ({edges})")),
                dims,
            );
            args.extend_from_within(..);
            format!("SELECT * FROM {table} WHERE {slice_filter} AND slice NOT IN ({edges}) AND {condition}
                    UNION ALL SELECT * FROM ({boundary}) edges WHERE {condition}")
        }
    } else {
        let mask = run_status::mask("m.status");
        let source = format!("(SELECT costed.*,runtrace_time_us(occurred_at) at_us, at_us // {HOUR} record_hour,
            {} driver,{} provider_family,
            coalesce((SELECT bit_or({mask}) FROM records m WHERE m.kind='run'
              AND m.instance_id=costed.instance_id AND m.source_id=nullif(costed.run_id,'')),0) run_status_mask
            FROM costed)", DRIVER, provider_sql());
        let facts = summarize(&source, dims);
        format!(
            "WITH cost_input AS (FROM records WHERE kind='model_turn' AND {}),
            {} SELECT * FROM ({facts}) WHERE {condition}",
            time_filter("runtrace_time_us(occurred_at)", since, until),
            crate::read_model::cost_ctes(s)
        )
    };
    let _snapshot = if s.analytics_ready() {
        None
    } else {
        Some(crate::cold::read_snapshot_for(s, "records")?)
    };
    let (keys, page, fields) = match name {
        "usage/threads" => (
            "instance_id,thread_id".to_string(),
            format!(
                "ORDER BY last_at DESC NULLS LAST,instance_id,thread_id LIMIT {} OFFSET {}",
                f.limit.unwrap_or(100),
                f.offset.unwrap_or(0)
            ),
            "'instance_id',instance_id,'thread_id',thread_id",
        ),
        "usage/harnesses" => (
            "coalesce(nullif(driver,''),'not-recorded') AS harness".into(),
            "ORDER BY turns DESC,harness".into(),
            "'harness',harness",
        ),
        _ => {
            let size = i64::from(f.bucket_minutes.unwrap_or(1440)) * MINUTE;
            let anchor = f.bucket_offset_minutes.map_or_else(
                || {
                    if size == 10080 * MINUTE {
                        4 * 1440 * MINUTE
                    } else {
                        0
                    }
                },
                |offset| i64::from(offset) * MINUTE,
            );
            let delta = format!("(slice * {SLICE} - ({anchor}))");
            let group = match f.group_by.as_deref() {
                Some("harness") => "coalesce(nullif(driver,''),'not-recorded')",
                Some("provider") => "coalesce(provider_family,'not-recorded')",
                Some("project") => "coalesce(nullif(project_id,''),'none')",
                _ => "coalesce(nullif(model,''),'not-recorded')",
            };
            (
                format!(
                    "((({delta} // {size}) - CASE WHEN {delta} % {size}<0 THEN 1 ELSE 0 END) * {size} + ({anchor})) AS bucket_us,{group} AS group_key"
                ),
                "ORDER BY bucket_us,group_key".into(),
                "'bucket_ms',bucket_us // 1000,'group',group_key",
            )
        }
    };
    let series = name == "usage/series";
    let metric = f.series_metric.as_deref().unwrap_or("total_tokens");
    let measures_json = if series && metric != "all" {
        let (reported, reported_turns) = if metric == "turns" {
            ("records".into(), "turns".into())
        } else {
            (format!("{metric}_rows"), format!("{metric}_turns"))
        };
        format!(
            "'value',{metric},'reported',{reported},'reported_turns',{reported_turns},
            'has_usage',total_tokens_rows+parts_only_records>0"
        )
    } else {
        let counts = |suffix: &str| {
            METRICS
                .iter()
                .map(|(m, _)| format!("'{m}',{m}{suffix}"))
                .collect::<Vec<_>>()
                .join(",")
        };
        let complete = METRICS
            .iter()
            .map(|(m, _)| format!("'{m}',complete_{m}"))
            .collect::<Vec<_>>()
            .join(",");
        format!(
            "'turns_with_usage',with_usage_turns,'parts_only_records',parts_only_records,
            'cost_usd',{},'costed_turns',costed_turns,{},'reported',json_object({}),
            'reported_turns',json_object({}),'complete_parts',json_object({complete})",
            cost::usd("units_total"),
            counts(""),
            counts("_rows"),
            counts("_turns")
        )
    };
    let series_time = if series { "slice IS NOT NULL" } else { "true" };
    let rows = s.rows(&format!(
        "WITH u AS ({input}), grouped AS (SELECT {keys},{} FROM u WHERE {series_time} GROUP BY ALL {page})
         SELECT json_object({fields},'records',records,'turns',turns,'first_at',first_at,'last_at',last_at,
            {measures_json})::VARCHAR FROM grouped {page_order}",
        measures(true),
        page_order = page.split(" LIMIT ").next().unwrap_or_default()
    ), &args)?;
    Ok(
        json!({"data":rows,"limit":f.limit.unwrap_or(100),"offset":f.offset.unwrap_or(0),"timezone":"UTC","capture_quality":"partial","null_semantics":"null means unavailable, never zero"}),
    )
}

fn time_filter(column: &str, since: Option<i64>, until: Option<i64>) -> String {
    let mut conditions = vec!["true".to_string()];
    if let Some(since) = since {
        conditions.push(format!("{column}>={since}"));
    }
    if let Some(until) = until {
        conditions.push(format!("{column}<={until}"));
    }
    conditions.join(" AND ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct ClientTotal {
        records: u64,
        turns: u64,
        tokens: Option<i64>,
        uncached: Option<i64>,
        with_total: u64,
        with_total_turns: u64,
        with_usage_turns: u64,
        parts_only: u64,
        cost: Option<f64>,
        last: String,
    }

    impl ClientTotal {
        // The lean model-turn fields are what toTurn, metricValue, harnessTotals
        // and Overview's per-thread activity fold consume in the dashboard.
        fn add(&mut self, row: &Value) {
            let d = &row["data"];
            let log = d["usage_source"] == "session_log";
            self.records += 1;
            self.turns += u64::from(!log);
            if !log
                && [
                    "input_tokens",
                    "cached_input_tokens",
                    "output_tokens",
                    "reasoning_tokens",
                    "total_tokens",
                ]
                .iter()
                .any(|key| d[key].is_number())
            {
                self.with_usage_turns += 1;
            }
            if let Some(total) = d["total_tokens"].as_i64() {
                *self.tokens.get_or_insert(0) += total;
                self.with_total += 1;
                self.with_total_turns += u64::from(!log);
            } else if [
                "input_tokens",
                "cached_input_tokens",
                "cache_write_tokens",
                "output_tokens",
                "reasoning_tokens",
            ]
            .iter()
            .any(|key| d[key].is_number())
            {
                self.parts_only += 1;
            }
            if let Some(input) = d["input_tokens"].as_i64() {
                *self.uncached.get_or_insert(0) += (input
                    - d["cached_input_tokens"].as_i64().unwrap_or(0)
                    - d["cache_write_tokens"].as_i64().unwrap_or(0))
                .max(0);
            }
            if !log && let Some(cost) = d["cost_usd"].as_f64() {
                *self.cost.get_or_insert(0.) += cost;
            }
            let time = row["occurred_at"].as_str().unwrap();
            if time > self.last.as_str() {
                self.last = time.into();
            }
        }

        fn assert_fields(&self, row: &Value) {
            assert_eq!(row["records"], self.records);
            assert_eq!(row["turns"], self.turns);
            assert_eq!(row["turns_with_usage"], self.with_usage_turns);
            assert_eq!(row["total_tokens"].as_i64(), self.tokens);
            assert_eq!(row["uncached_input_tokens"].as_i64(), self.uncached);
            assert_eq!(row["reported"]["total_tokens"], self.with_total);
            assert_eq!(row["reported_turns"]["total_tokens"], self.with_total_turns);
            assert_eq!(row["parts_only_records"], self.parts_only);
            assert_eq!(row["last_at"], self.last);
            match (row["cost_usd"].as_f64(), self.cost) {
                (Some(server), Some(client)) => assert!((server - client).abs() < 1e-8),
                (None, None) => {}
                other => panic!("Cost availability differs: {other:?}"),
            }
        }
    }

    #[test]
    fn rollups_match_dashboard_folds_of_the_synthetic_history() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join("runtrace.toml");
        std::fs::write(&cfg, crate::config::default_config(tmp.path())).unwrap();
        let config = crate::config::Config::load_from(&cfg).unwrap();
        let store = Store::open(&config).unwrap();
        crate::fixture::build(&store, "synthetic", "2026-11-20T19:00:00Z").unwrap();
        let latest = super::super::query(
            &store,
            "model-turns",
            &Filter {
                shape: Some("lean".into()),
                ..Filter::default()
            },
        )
        .unwrap();
        let row = latest["data"][0].clone();
        let project = row["project_id"].as_str().unwrap().to_string();
        let model = row["data"]["model"].as_str().map(str::to_owned);
        let scoped = Filter {
            since: Some("2026-11-15T00:01:13Z".into()),
            until: Some("2026-11-20T18:59:57Z".into()),
            instance: Some("synthetic".into()),
            project: Some(project),
            model,
            status: Some("completed".into()),
            ..Filter::default()
        };
        let fallback = super::super::query(&store, "usage/harnesses", &scoped).unwrap();
        store.enable_analytics().unwrap();
        assert_eq!(
            super::super::query(&store, "usage/harnesses", &scoped).unwrap(),
            fallback
        );

        for mut f in [Filter::default(), scoped] {
            f.limit = Some(20_000);
            f.group_by = Some("model".into());
            f.bucket_minutes = Some(15);
            f.bucket_offset_minutes = Some(-5);
            f.series_metric = Some("all".into());
            let lean = super::super::query(
                &store,
                "model-turns",
                &Filter {
                    shape: Some("lean".into()),
                    ..f.clone()
                },
            )
            .unwrap();
            let mut harnesses = BTreeMap::<_, ClientTotal>::new();
            let mut threads = BTreeMap::<_, ClientTotal>::new();
            let mut series = BTreeMap::<_, ClientTotal>::new();
            for row in lean["data"].as_array().unwrap() {
                let d = &row["data"];
                let harness = d["provider"]
                    .as_str()
                    .filter(|key| !key.is_empty())
                    .unwrap_or("not-recorded");
                harnesses.entry(harness.to_owned()).or_default().add(row);
                let thread = (
                    row["instance_id"].as_str().unwrap().to_owned(),
                    row["thread_id"].as_str().unwrap_or("").to_owned(),
                );
                threads.entry(thread).or_default().add(row);
                let model = d["model"].as_str().unwrap_or("not-recorded");
                let time = crate::storage::parse_time(row["occurred_at"].as_str().unwrap())
                    .unwrap()
                    .timestamp_millis();
                let bucket = (time + 300_000).div_euclid(900_000) * 900_000 - 300_000;
                series
                    .entry((bucket, model.to_owned()))
                    .or_default()
                    .add(row);
            }
            assert!(!series.is_empty());
            let payload = super::super::query(&store, "usage/harnesses", &f).unwrap();
            for row in payload["data"].as_array().unwrap() {
                harnesses
                    .remove(row["harness"].as_str().unwrap())
                    .unwrap()
                    .assert_fields(row);
            }
            assert!(harnesses.is_empty());
            let payload = super::super::query(&store, "usage/threads", &f).unwrap();
            for row in payload["data"].as_array().unwrap() {
                let key = (
                    row["instance_id"].as_str().unwrap().to_owned(),
                    row["thread_id"].as_str().unwrap_or("").to_owned(),
                );
                threads.remove(&key).unwrap().assert_fields(row);
            }
            assert!(threads.is_empty());
            let payload = super::super::query(&store, "usage/series", &f).unwrap();
            for row in payload["data"].as_array().unwrap() {
                let key = (
                    row["bucket_ms"].as_i64().unwrap(),
                    row["group"].as_str().unwrap().to_owned(),
                );
                series.remove(&key).unwrap().assert_fields(row);
            }
            assert!(series.is_empty());
        }
    }
}
