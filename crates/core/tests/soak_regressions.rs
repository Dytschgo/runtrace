//! Inputs the generated-input soak (crates/soak, scripts/hcd/soak/run.ps1) found to fail, kept as fixed regressions.
use serde_json::json;
use std::path::Path;
use t3ui_core::config::{Config, MAX_RETENTION_DAYS, default_config};
use t3ui_core::storage::{Store, retention_cutoff};

fn settings(content_days: &str, hot_days: &str) -> String {
    default_config(Path::new("Z:/synthetic-home"))
        .replace(
            "content_retention_days = 90",
            &format!("content_retention_days = {content_days}"),
        )
        .replace(
            "hot_retention_days = 30",
            &format!("hot_retention_days = {hot_days}"),
        )
}

/// Soak config failure `TimeDelta::days out of bounds` / `DateTime - TimeDelta overflowed`: a retention of billions of
/// days loaded, then panicked in every retention cutoff (each stored prompt, content expiry, cold compaction).
#[test]
fn retention_beyond_the_calendar_is_refused_and_never_overflows() {
    let path = Path::new("Z:/synthetic-home/config.toml");
    for (content, hot) in [
        ("49305781375", "30"),
        ("90", "9223372036854775807"),
        ("36501", "30"),
    ] {
        let error = Config::from_toml(&settings(content, hot), path)
            .err()
            .expect("an over-long retention is refused");
        assert!(error.to_string().contains("at most"), "{error}");
    }
    let c = Config::from_toml(&settings("36500", "36500"), path).expect("100 years loads");
    assert_eq!(c.storage.content_retention_days, MAX_RETENTION_DAYS);
    for days in [
        i64::MAX,
        i64::MIN,
        107_000_000_000,
        -107_000_000_000,
        100_000_000,
    ] {
        let cutoff = retention_cutoff(days);
        assert_eq!(cutoff < chrono::Utc::now(), days >= 0, "{days}");
    }
}

/// A store opened with such a retention (by a caller that builds its settings itself) still stores content.
#[test]
fn a_store_with_an_unbounded_retention_keeps_writing() {
    let tmp = tempfile::tempdir().unwrap();
    let mut c: Config = toml::from_str(&default_config(tmp.path())).unwrap();
    c.storage.duckdb_path = tmp.path().join("s.duckdb").to_string_lossy().into();
    c.storage.archive_path = tmp.path().join("archive").to_string_lossy().into();
    c.storage.content_retention_days = i64::MAX;
    let s = Store::open(&c).unwrap();
    s.enable_analytics().unwrap();
    assert!(
        s.put(
            "local",
            "prompt",
            "p1",
            "p",
            "t",
            "r",
            "2026-01-01T00:00:00Z",
            "2026-01-01T00:00:00Z",
            "partial",
            "synthetic",
            json!({"content_redacted":"kept"}),
        )
        .unwrap()
    );
    t3ui_core::storage::retain_content(&s.conn, i64::MAX).unwrap();
    t3ui_core::analytics::query(&s, "usage/tools", &Default::default()).unwrap();
}

/// Soak API failure `500 source_sync_failed on threads|agents|projects|model-turns|tool-calls`: the service checked a
/// request's filter before its path (`threads/<id>`) turned on full content, so `?limit=501` up to 20000 passed, then
/// failed inside the query and was answered as a server error instead of a bad request.
#[test]
fn a_record_page_too_large_for_full_content_is_a_bad_request() {
    use t3ui_core::analytics::{Filter, api_request};
    for path in [
        "threads/t1",
        "threads/t1/timeline",
        "agents/a1/tree",
        "projects/p1",
        "model-turns/m1/timeline",
        "tool-calls/c1",
    ] {
        for limit in [501, 20_000] {
            let refused = api_request(
                path,
                Filter {
                    limit: Some(limit),
                    ..Default::default()
                },
            )
            .err()
            .unwrap_or_else(|| panic!("{path}?limit={limit} must be refused"));
            assert_eq!(refused.0, 400, "{path}?limit={limit}");
            assert_eq!(refused.1["error"]["code"], "invalid_filters");
        }
        let (_, f) = api_request(
            path,
            Filter {
                limit: Some(500),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(f.include_content, Some(true));
    }
    // A list page of previews may still be large.
    assert!(
        api_request(
            "threads",
            Filter {
                limit: Some(20_000),
                ..Default::default()
            }
        )
        .is_ok()
    );
}

#[test]
fn api_validation_uses_the_resolved_route() {
    use t3ui_core::analytics::{Filter, api_request};

    let (name, filter) = api_request(
        "threads/t1/cost",
        Filter {
            limit: Some(20_000),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(name, "cost/thread");
    assert_eq!(filter.id.as_deref(), Some("t1"));
    assert_eq!(filter.include_content, None);

    let paging = Filter {
        cursor: Some("start".into()),
        ..Default::default()
    };
    let (name, filter) = api_request("threads/t1/timeline", paging.clone()).unwrap();
    assert_eq!(name, "timeline");
    assert_eq!(filter.cursor.as_deref(), Some("start"));

    let refused = api_request("threads/t1/cost", paging).err().unwrap();
    assert_eq!(refused.0, 400);
    assert_eq!(refused.1["error"]["code"], "invalid_filters");
}
