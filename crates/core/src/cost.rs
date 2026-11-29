use serde_json::{Value, json};
use std::sync::OnceLock;

const CATALOG: &str = include_str!("prices/list-prices.json");
const CATEGORIES: [&str; 5] = [
    "input",
    "cached_input",
    "cache_write",
    "output",
    "reasoning",
];

pub(crate) fn catalog() -> &'static Value {
    static CATALOG_VALUE: OnceLock<Value> = OnceLock::new();
    CATALOG_VALUE
        .get_or_init(|| serde_json::from_str(CATALOG).expect("valid bundled price catalog"))
}

pub(crate) fn version() -> &'static str {
    catalog()["version"].as_str().expect("catalog version")
}

fn literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn rate(value: &Value) -> Option<i64> {
    let decimal = value.as_number()?.to_string();
    let (whole, fraction) = decimal.split_once('.').unwrap_or((&decimal, ""));
    assert!(fraction.len() <= 4, "Price rate exceeds catalog precision");
    Some(
        format!("{whole}{fraction:0<4}")
            .parse()
            .expect("decimal price"),
    )
}

fn rates(value: &Value) -> String {
    ["input", "cache_read", "cache_write", "output"]
        .map(|key| {
            rate(&value[key])
                .map(|number| number.to_string())
                .unwrap_or_else(|| "NULL".into())
        })
        .join(",")
}

pub(crate) fn request_price(
    model: &str,
    at: &str,
    tokens: [i64; 5],
    write_1h: i64,
) -> Option<(&'static str, [i64; 5])> {
    static SUFFIXES: OnceLock<(regex::Regex, regex::Regex)> = OnceLock::new();
    let (effort, date) = SUFFIXES.get_or_init(|| {
        (
            regex::Regex::new("-(minimal|low|medium|high|xhigh|max|none)$").unwrap(),
            regex::Regex::new("-(20[0-9]{2}-[0-9]{2}-[0-9]{2}|20[0-9]{6})$").unwrap(),
        )
    });
    let model = model.trim().to_ascii_lowercase();
    let key = effort.replace(&model, "");
    let key = date.replace(&key, "");
    let at = chrono::DateTime::parse_from_rfc3339(at).ok()?.to_utc();
    let day = at.format("%Y-%m-%d").to_string();
    let row = catalog()["rates"]
        .as_array()?
        .iter()
        .filter(|row| {
            (row["model"].as_str() == Some(key.as_ref())
                || row["aliases"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|a| a.as_str() == Some(key.as_ref())))
                && row["effective_from"]
                    .as_str()
                    .is_some_and(|start| start <= day.as_str())
        })
        .max_by_key(|row| row["effective_from"].as_str())?;
    if row["effective_until"]
        .as_str()
        .is_some_and(|end| end <= day.as_str())
    {
        return None;
    }
    let [input, reads, writes, output, thinking] = tokens;
    let long = &row["long_context"];
    let use_long = long["min_input_tokens"]
        .as_i64()
        .is_some_and(|min| input >= min);
    let prices = if use_long {
        &long["usd_per_million"]
    } else {
        &row["usd_per_million"]
    };
    let charge = |n: i64, key: &str| {
        if n == 0 {
            Some(0)
        } else {
            n.checked_mul(rate(&prices[key])?)
        }
    };
    let write_1h_units = charge(write_1h, "long_cache_write")?;
    Some((
        if use_long { "long" } else { "standard" },
        [
            charge(input.checked_sub(reads)?.checked_sub(writes)?, "input")?,
            charge(reads, "cache_read")?,
            charge(writes.checked_sub(write_1h)?, "cache_write")?.checked_add(write_1h_units)?,
            charge(output.checked_sub(thinking)?, "output")?,
            charge(thinking, "output")?,
        ],
    ))
}

fn price_values() -> &'static str {
    static VALUES: OnceLock<String> = OnceLock::new();
    VALUES.get_or_init(|| {
        let mut rows = Vec::new();
        for row in catalog()["rates"].as_array().expect("catalog rows") {
            let model = row["model"].as_str().expect("catalog model");
            let from = row["effective_from"].as_str().expect("effective date");
            let long = &row["long_context"];
            let aliases = row["aliases"].as_array().into_iter().flatten();
            for alias in std::iter::once(model).chain(aliases.filter_map(Value::as_str)) {
                rows.push(format!(
                    "({},{},runtrace_time_us({}),{},{},{},{},{},{})",
                    literal(alias),
                    literal(model),
                    literal(from),
                    row["effective_until"]
                        .as_str()
                        .map_or("NULL".into(), |until| format!(
                            "runtrace_time_us({})",
                            literal(until)
                        )),
                    literal(from),
                    row["local"].as_bool().unwrap_or(false),
                    long["min_input_tokens"]
                        .as_i64()
                        .map_or("NULL".into(), |n| n.to_string()),
                    rates(&row["usd_per_million"]),
                    rates(&long["usd_per_million"]),
                ));
            }
        }
        rows.join(",")
    })
}

/// Appended after a caller-defined cost_input CTE. Callers page or filter records
/// first so only relevant turns enter the dated, equality-keyed price lookup.
/// Integer units carry 1/10,000 of a micro-dollar, including for aggregation.
pub(crate) fn ctes() -> &'static str {
    static CTES: OnceLock<String> = OnceLock::new();
    CTES.get_or_init(|| {
        format!(
            "
    price_rows(alias,price_model,starts_us,expires_us,price_effective_from,is_local,min_long,
           short_input,short_read,short_write,short_output,long_input,long_read,long_write,long_output)
      AS (VALUES {values}),
    prices AS (
      SELECT *,least(expires_us,lead(starts_us) OVER (PARTITION BY alias ORDER BY starts_us)) ends_us
      FROM price_rows
    ),
    price_keys AS (
      SELECT *, CASE WHEN kind='model_turn' THEN runtrace_time_us(occurred_at) END AS price_time,
        CASE WHEN kind='model_turn' THEN
        regexp_replace(regexp_replace(lower(trim(coalesce(nullif(trim(resolved_model),''),
          nullif(trim(model),'')))), '-(minimal|low|medium|high|xhigh|max|none)$',''),
          '-(20[0-9]{{2}}-[0-9]{{2}}-[0-9]{{2}}|20[0-9]{{6}})$','') END AS price_key
      FROM cost_input
    ),
    matched_prices AS (
      SELECT k.*,p.* EXCLUDE(alias,starts_us,ends_us,expires_us),
        e.units AS request_units,e.tier AS request_tier,
        CASE WHEN e.reconciled THEN 'reconciled' WHEN e.turn_id IS NOT NULL THEN 'unreconciled'
          ELSE 'unavailable' END AS request_reconciliation,
        coalesce(cached_input_tokens,0)::HUGEINT AS cache_reads,
        coalesce(cache_write_tokens,0)::HUGEINT AS cache_writes,
        coalesce(reasoning_tokens,0)::HUGEINT AS thinking
      FROM price_keys k LEFT JOIN prices p
        ON k.price_key=p.alias AND k.price_time>=p.starts_us
          AND (p.ends_us IS NULL OR k.price_time<p.ends_us)
      LEFT JOIN request_cost_evidence e ON k.id=e.turn_id AND k.payload_hash=e.payload_hash
        AND e.price_version={version}
    ),
    billing_tokens AS (
      SELECT *,
        input_tokens::HUGEINT-cache_reads-cache_writes AS uncached,
        output_tokens::HUGEINT-thinking AS visible_output,
        input_tokens::HUGEINT>=min_long AS use_long
      FROM matched_prices
    ),
    classified_costs AS (
      SELECT *,
        CASE WHEN kind<>'model_turn' THEN NULL
          WHEN is_local THEN 'local'
          WHEN price_key IS NULL THEN 'unknown_model'
          WHEN request_units IS NOT NULL THEN 'priced'
          WHEN capture_source IS NOT DISTINCT FROM 'session_logs'
            OR usage_status IS DISTINCT FROM 'complete'
            OR input_tokens IS NULL OR output_tokens IS NULL
            OR least(uncached,cache_reads,cache_writes,visible_output,thinking)<0 THEN 'no_usage'
          WHEN short_input IS NULL OR (cache_writes>0 AND short_write IS NULL)
            OR (cache_reads>0 AND short_read IS NULL) THEN 'unpriced_model'
          WHEN use_long THEN 'estimated_tier'
          ELSE 'priced' END AS cost_status
      FROM billing_tokens
    ),
    cost_components AS (
      SELECT *,
        CASE WHEN cost_status='local' THEN 0 WHEN cost_status IN ('priced','estimated_tier') THEN
          coalesce(request_units[1],uncached * CASE WHEN use_long THEN long_input ELSE short_input END) END AS units_input,
        CASE WHEN cost_status='local' THEN 0 WHEN cost_status IN ('priced','estimated_tier') THEN
          coalesce(request_units[2],cache_reads * coalesce(CASE WHEN use_long THEN long_read ELSE short_read END,0)) END AS units_cached_input,
        CASE WHEN cost_status='local' THEN 0 WHEN cost_status IN ('priced','estimated_tier') THEN
          coalesce(request_units[3],cache_writes * coalesce(CASE WHEN use_long THEN long_write ELSE short_write END,0)) END AS units_cache_write,
        CASE WHEN cost_status='local' THEN 0 WHEN cost_status IN ('priced','estimated_tier') THEN
          coalesce(request_units[4],visible_output * CASE WHEN use_long THEN long_output ELSE short_output END) END AS units_output,
        CASE WHEN cost_status='local' THEN 0 WHEN cost_status IN ('priced','estimated_tier') THEN
          coalesce(request_units[5],thinking * CASE WHEN use_long THEN long_output ELSE short_output END) END AS units_reasoning
      FROM classified_costs
    ),
    costed AS (
      SELECT *,units_input+units_cached_input+units_cache_write+units_output+units_reasoning AS units_total
      FROM cost_components
    )",
            values = price_values(),
            version = literal(version()),
        )
    })
}

fn usd(value: &str) -> String {
    format!("({value}) * 0.0000000001::DECIMAL(11,10)")
}

fn cost_fields(aggregate: bool) -> String {
    std::iter::once("total")
        .chain(CATEGORIES)
        .map(|part| {
            let label = if part == "total" {
                String::new()
            } else {
                format!("_{part}")
            };
            let units = if aggregate {
                format!("sum(units_{part})")
            } else {
                format!("units_{part}")
            };
            format!("'cost{label}_usd',{}", usd(&units))
        })
        .collect::<Vec<_>>()
        .join(",")
}

pub(crate) fn turn_json() -> String {
    format!(
        "CASE WHEN kind='model_turn' THEN json_object({},'cost_status',cost_status,
          'price_version',{},'price_model',price_model,'price_effective_from',price_effective_from,
          'price_tier',CASE cost_status WHEN 'priced' THEN coalesce(request_tier,'standard') WHEN 'estimated_tier' THEN 'long'
            WHEN 'local' THEN 'local' END,
          'price_tier_is_estimated',CASE WHEN cost_status IN ('priced','estimated_tier') THEN cost_status='estimated_tier' END,
          'request_reconciliation',request_reconciliation,'request_pricing_used',request_units IS NOT NULL) END",
        cost_fields(false),
        literal(catalog()["version"].as_str().expect("catalog version"))
    )
}

pub(crate) fn totals_json() -> String {
    format!(
        "json_object({},'priced_turns',count(*) FILTER(WHERE cost_status='priced'),
          'local_turns',count(*) FILTER(WHERE cost_status='local'),
          'estimated_tier_turns',count(*) FILTER(WHERE cost_status='estimated_tier'),
          'unpriced_turns',count(*) FILTER(WHERE cost_status NOT IN ('priced','local')),
          'price_version',{})",
        cost_fields(true),
        literal(catalog()["version"].as_str().expect("catalog version"))
    )
}

pub(crate) fn empty_totals() -> Value {
    let mut total = json!({"cost_usd":null,"priced_turns":0,"local_turns":0,
        "unpriced_turns":0,"estimated_tier_turns":0,"price_version":catalog()["version"]});
    for part in CATEGORIES {
        total[format!("cost_{part}_usd")] = Value::Null;
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{analytics, config, storage::Store};
    use std::collections::HashSet;

    #[test]
    fn catalog_has_unique_dated_aliases_and_source_metadata() {
        let mut keys = HashSet::new();
        assert_eq!(catalog()["currency"], "USD");
        for row in catalog()["rates"].as_array().unwrap() {
            let date = row["effective_from"].as_str().unwrap();
            chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").unwrap();
            chrono::NaiveDate::parse_from_str(row["retrieved_at"].as_str().unwrap(), "%Y-%m-%d")
                .unwrap();
            assert!(row["source"].as_str().unwrap().starts_with("https://"));
            for model in std::iter::once(&row["model"])
                .chain(row["aliases"].as_array().into_iter().flatten())
            {
                assert!(keys.insert((model.as_str().unwrap(), date)));
            }
        }
    }

    #[test]
    fn effective_rates_aliases_and_token_accounting() {
        let db = duckdb::Connection::open_in_memory().unwrap();
        crate::time_sql::register(&db).unwrap();
        db.execute_batch(include_str!("../../../migrations/010_request_cost.sql"))
            .unwrap();
        let sql = format!(
            "WITH fixture(kind,model,resolved_model,occurred_at,input_tokens,cached_input_tokens,
               cache_write_tokens,output_tokens,reasoning_tokens,usage_status,capture_source) AS (VALUES
              ('model_turn','gpt-6.1-sol',' GPT-6.2-SOL-High ','2026-11-20',100000,25000,5000,4000,1000,'complete','fixture'),
              ('model_turn','gpt-6.2-sol',NULL,'2026-11-16',100000,25000,5000,4000,1000,'complete','fixture'),
              ('model_turn','claude-sonnet-5-5',NULL,'2026-10-06',40000,20000,10000,1000,0,'complete','fixture'),
              ('model_turn','claude-sonnet-5-5',NULL,'2026-10-07',40000,20000,10000,1000,0,'complete','fixture'),
              ('model_turn','gpt-6.1-sol',NULL,'2026-11-20',300000,25000,5000,4000,1000,'complete','fixture'),
              ('model_turn','qwen3:8b',NULL,'2026-11-20',NULL,NULL,NULL,NULL,NULL,'unavailable','fixture'),
              ('model_turn','grok-4.7',NULL,'2026-11-20',NULL,NULL,NULL,NULL,NULL,'unavailable','fixture'),
              ('model_turn',NULL,NULL,'2026-11-20',40000,10000,0,500,0,'complete','fixture')
            ), cost_input AS (SELECT *,'' AS id,'' AS payload_hash FROM fixture),
            {} SELECT {}::VARCHAR FROM costed",
            ctes(),
            turn_json()
        );
        let observed: Vec<_> = db
            .prepare(&sql)
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|row| serde_json::from_str::<Value>(&row.unwrap()).unwrap())
            .collect();
        let by_amount = |amount: f64| {
            observed
                .iter()
                .find(|row| row["cost_usd"] == json!(amount))
                .unwrap()
        };
        let first = by_amount(0.195);
        assert_eq!(first["price_model"], "gpt-6.2-sol");
        assert_eq!(first["cost_input_usd"], 0.14);
        assert_eq!(first["cost_cached_input_usd"], 0.0025);
        assert_eq!(first["cost_cache_write_usd"], 0.0125);
        assert_eq!(first["cost_output_usd"], 0.03);
        assert_eq!(first["cost_reasoning_usd"], 0.01);
        assert_eq!(by_amount(0.059)["price_effective_from"], "2026-09-28");
        assert_eq!(by_amount(0.057)["price_effective_from"], "2026-10-07");
        assert_eq!(by_amount(1.17)["price_tier"], "long");
        assert_eq!(by_amount(1.17)["cost_status"], "estimated_tier");
        assert_eq!(by_amount(1.17)["price_tier_is_estimated"], true);
        assert_eq!(by_amount(0.0)["cost_status"], "local");
        for status in ["unknown_model", "unpriced_model", "no_usage"] {
            assert!(
                observed
                    .iter()
                    .any(|row| row["cost_status"] == status && row["cost_usd"].is_null())
            );
        }
    }

    #[test]
    fn fixture_covers_pages_thread_breakdown_and_cost_totals() {
        let tmp = tempfile::tempdir().unwrap();
        let mut c: config::Config = toml::from_str(&config::default_config(tmp.path())).unwrap();
        c.storage.hot_retention_days = 0;
        let s = Store::open(&c).unwrap();
        crate::fixture::build(&s, "fixture", "2026-11-27T12:00:00Z").unwrap();
        let query =
            |route, filter: &analytics::Filter| analytics::query(&s, route, filter).unwrap();
        let page = query(
            "model-turns",
            &analytics::Filter {
                shape: Some("lean".into()),
                ..Default::default()
            },
        );
        let priced = page["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["data"]["cost_status"] == "priced")
            .unwrap();
        assert!(priced["data"]["cost_usd"].as_f64().unwrap() > 0.0);
        let f = analytics::Filter {
            id: priced["thread_id"].as_str().map(str::to_owned),
            ..Default::default()
        };
        let breakdown = query("cost/thread", &f);
        assert!(breakdown["summary"]["priced_turns"].as_u64().unwrap() > 0);
        let thread = query("threads", &f);
        assert_eq!(
            breakdown["summary"]["cost_usd"],
            thread["data"][0]["data"]["cost_usd"]
        );
        let models = query("models", &Default::default());
        assert!(
            models["data"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["priced_turns"].as_u64().unwrap() > 0)
        );
        let coverage = query("cost/coverage", &Default::default());
        let captured: i64 = s
            .conn
            .query_row(
                "SELECT count(*) FROM records WHERE kind='model_turn'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            coverage["data"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["count"].as_i64().unwrap())
                .sum::<i64>(),
            captured
        );
        crate::cold::compact(&c, &s).unwrap();
        assert_eq!(coverage, query("cost/coverage", &Default::default()));
    }
}
