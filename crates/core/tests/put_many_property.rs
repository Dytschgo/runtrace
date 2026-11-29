//! `Store::put_many` must store exactly what one `Store::put` per record, in order, stores: the same records and the
//! same observation events, for any batches, including repeated records within one batch and records already stored.
//! Generated with proptest; set PROPTEST_CASES for a longer run.
use proptest::prelude::*;
use serde_json::{Value, json};
use t3ui_core::config::Config;
use t3ui_core::storage::{Incoming, Store};

#[derive(Clone, Debug)]
struct Row {
    kind: &'static str,
    source: String,
    project: &'static str,
    thread: &'static str,
    run: &'static str,
    date: &'static str,
    updated: &'static str,
    quality: &'static str,
    version: &'static str,
    capture_source: &'static str,
    data: Value,
}

impl Row {
    fn incoming(&self) -> Incoming {
        Incoming {
            kind: self.kind.into(),
            source: self.source.clone(),
            project: self.project.into(),
            thread: self.thread.into(),
            run: self.run.into(),
            date: self.date.into(),
            updated: self.updated.into(),
            quality: self.quality.into(),
            version: self.version.into(),
            capture_source: self.capture_source,
            data: self.data.clone(),
        }
    }
}

/// Times both before and inside the content retention window, a date-only and a broken one.
const DATES: &[&str] = &[
    "2020-01-01T00:00:00Z",
    "2026-11-01T00:00:00Z",
    "2026-11-01T00:00:00.5+02:00",
    "2026-11-02",
    "not a time",
];
const UPDATED: &[&str] = &[
    "2026-11-01T00:00:00Z",
    "2026-11-02T00:00:00Z",
    "2026-11-03T00:00:00Z",
    "",
    "garbage",
];

fn small_text() -> impl Strategy<Value = Value> {
    prop_oneof![
        Just(Value::Null),
        "[a-z ]{0,12}".prop_map(Value::from),
        Just(json!("x".repeat(600))),
        Just(json!("ü😀\u{0}'\"")),
    ]
}

fn number() -> impl Strategy<Value = Value> {
    prop_oneof![
        Just(Value::Null),
        (0i64..5000).prop_map(Value::from),
        Just(json!(-1)),
        Just(json!(i64::MAX)),
        Just(json!(u64::MAX)),
        Just(json!(1.5)),
        Just(json!("12")),
    ]
}

fn data() -> impl Strategy<Value = Value> {
    (
        small_text(),
        small_text(),
        prop_oneof![
            Just(Value::Null),
            Just(json!("completed")),
            Just(json!("failed"))
        ],
        number(),
        number(),
        number(),
        prop_oneof![
            Just(Value::Null),
            Just(json!("complete")),
            Just(json!("partial"))
        ],
        prop_oneof![
            Just(Value::Null),
            Just(json!("codex")),
            Just(json!(""))
        ],
        prop_oneof![
            Just(Value::Null),
            Just(json!("provider-thread:provider:claudeAgent:native-thread:a")),
            Just(json!("x"))
        ],
        prop_oneof![
            Just(Value::Null),
            Just(json!("2026-11-01T00:00:00Z")),
            Just(json!("bad"))
        ],
        prop_oneof![
            Just(Value::Null),
            Just(json!("enc:1")),
            Just(json!("enc:2"))
        ],
        any::<bool>(),
    )
        .prop_map(
            |(content, model, status, input, output, duration, usage, provider, thread_id, started, cipher, object)| {
                if !object {
                    // Not every stored document is an object.
                    return content;
                }
                let mut d = json!({"content_redacted":content,"model":model,"status":status,"input_tokens":input,
                    "output_tokens":output,"total_tokens":output,"duration_ms":duration,"usage_status":usage,"provider":provider,
                    "provider_thread_id":thread_id,"started_at":started,"completed_at":"2026-11-01T00:00:01Z","content_ciphertext":cipher,
                    "has_subagents":true,"tool_name":"shell","redaction_categories":["path"]});
                d.as_object_mut().unwrap().retain(|_, v| !v.is_null());
                d
            },
        )
}

fn row() -> impl Strategy<Value = Row> {
    (
        prop::sample::select(vec![
            "prompt",
            "answer",
            "tool",
            "agent",
            "model_turn",
            "run",
            "thread",
        ]),
        0u8..4,
        prop::sample::select(vec!["p0", "p1", ""]),
        prop::sample::select(vec!["t0", "t1"]),
        prop::sample::select(vec!["", "r0"]),
        prop::sample::select(DATES.to_vec()),
        prop::sample::select(UPDATED.to_vec()),
        prop::sample::select(vec!["partial", "complete"]),
        prop::sample::select(vec!["v1", "v2"]),
        prop::sample::select(vec!["t3_sqlite_v2", "sync"]),
        data(),
    )
        .prop_map(
            |(
                kind,
                source,
                project,
                thread,
                run,
                date,
                updated,
                quality,
                version,
                capture_source,
                data,
            )| Row {
                kind,
                source: format!("s{source}"),
                project,
                thread,
                run,
                date,
                updated,
                quality,
                version,
                capture_source,
                data,
            },
        )
}

fn store(dir: &std::path::Path) -> Store {
    let mut c: Config =
        toml::from_str(&t3ui_core::config::default_config(dir)).expect("default settings");
    c.storage.duckdb_path = dir.join("store.duckdb").to_string_lossy().into();
    c.storage.archive_path = dir.join("archive").to_string_lossy().into();
    c.storage.purge_ledger_path = Some(dir.join("purges.jsonl").to_string_lossy().into());
    c.storage.memory_limit_mb = 256;
    // 2020 dates fall outside this window and lose their content; November 2026 dates keep it.
    c.storage.content_retention_days = 30;
    Store::open(&c).expect("open a scratch store")
}

/// Every stored column but the capture instant, which is the wall clock of the write.
fn records(s: &Store) -> Vec<String> {
    s.rows(
        "SELECT to_json(r)::VARCHAR FROM (SELECT * EXCLUDE (captured_at) FROM records) r ORDER BY r.id",
        &[],
    )
    .unwrap()
    .into_iter()
    .map(|v| v.to_string())
    .collect()
}

fn events(s: &Store) -> Vec<String> {
    s.rows(
        "SELECT to_json(e)::VARCHAR FROM (SELECT * EXCLUDE (received_at) FROM events) e ORDER BY e.event_id",
        &[],
    )
    .unwrap()
    .into_iter()
    .map(|v| v.to_string())
    .collect()
}

fn check(batches: &[Vec<Row>]) -> Result<(), TestCaseError> {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("many")).unwrap();
    std::fs::create_dir_all(tmp.path().join("one")).unwrap();
    let many = store(&tmp.path().join("many"));
    let one = store(&tmp.path().join("one"));
    for batch in batches {
        many.conn.execute_batch("BEGIN").unwrap();
        let changed_many = many
            .put_many("local", batch.iter().map(Row::incoming).collect())
            .unwrap();
        many.conn.execute_batch("COMMIT").unwrap();
        one.conn.execute_batch("BEGIN").unwrap();
        let mut changed_one = 0;
        for r in batch {
            one.capture_source.set(r.capture_source);
            if one
                .put(
                    "local",
                    r.kind,
                    &r.source,
                    r.project,
                    r.thread,
                    r.run,
                    r.date,
                    r.updated,
                    r.quality,
                    r.version,
                    r.data.clone(),
                )
                .unwrap()
            {
                changed_one += 1;
            }
        }
        one.conn.execute_batch("COMMIT").unwrap();
        prop_assert_eq!(changed_many, changed_one, "changed counts differ");
    }
    prop_assert_eq!(records(&many), records(&one), "stored records differ");
    prop_assert_eq!(events(&many), events(&one), "observation events differ");
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: std::env::var("PROPTEST_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(48),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]
    #[test]
    fn put_many_stores_what_repeated_put_stores(batches in prop::collection::vec(prop::collection::vec(row(), 0..10), 1..5)) {
        check(&batches)?;
    }
}

/// Shrunk cases proptest found, kept as fixed regressions.
#[test]
fn a_record_repeated_in_one_batch_is_written_in_order() {
    let base = Row {
        kind: "prompt",
        source: "s0".into(),
        project: "p0",
        thread: "t0",
        run: "",
        date: "2026-11-01T00:00:00Z",
        updated: "2026-11-01T00:00:00Z",
        quality: "partial",
        version: "v1",
        capture_source: "t3_sqlite_v2",
        data: json!({"content_redacted":"a"}),
    };
    let changed = Row {
        data: json!({"content_redacted":"b"}),
        updated: "2026-11-02T00:00:00Z",
        ..base.clone()
    };
    // Changed then changed back, in one batch: every intermediate version leaves its event, as with one put each.
    check(&[vec![base.clone()], vec![changed.clone(), base.clone()]]).unwrap();
    // The same content twice with a fresher source time first: the fresher time must not be lost.
    let fresher = Row {
        updated: "2026-11-03T00:00:00Z",
        ..base.clone()
    };
    check(&[vec![base.clone()], vec![fresher, base.clone()]]).unwrap();
    // A new record, then a different version of it, in the first batch.
    check(&[vec![base, changed]]).unwrap();
}
