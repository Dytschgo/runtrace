//! A hub reads a peer's history page by page and ends up with the same records under the peer's machine name.
use serde_json::{Value, json};
use t3ui_core::{config::Config, storage::Store, sync};

fn store(dir: &std::path::Path) -> Store {
    std::fs::create_dir_all(dir.join("data")).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, t3ui_core::config::default_config(dir)).unwrap();
    let c = Config::load_from(&path).unwrap();
    Store::open(&c).unwrap()
}

fn pull_all(peer: &Store, hub: &Store, name: &str, limit: usize) -> (usize, usize) {
    let mut cursor = sync::Cursor::parse(&hub.setting(&sync::cursor_key(name)).unwrap_or_default())
        .unwrap()
        .rewound();
    let (mut pages, mut changed) = (0, 0);
    loop {
        let page = sync::export_page(peer, "local", &cursor, limit).unwrap();
        sync::page_cursor(&page, &cursor, "local").unwrap();
        changed += sync::import_page(hub, name, &page).unwrap();
        pages += 1;
        cursor = sync::Cursor::parse(page["next"].as_str().unwrap()).unwrap();
        if page["done"].as_bool().unwrap() {
            return (pages, changed);
        }
    }
}

fn counts(s: &Store, instance: &str) -> Value {
    sync::summary(s, instance).unwrap()["counts"].clone()
}

#[test]
fn a_hub_holds_exactly_the_peers_records_and_rereading_changes_nothing() {
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (peer, hub) = (store(a.path()), store(b.path()));
    t3ui_core::fixture::build(&peer, "local", "2026-11-27T12:00:00Z").unwrap();
    t3ui_core::fixture::build(&hub, "local", "2026-11-27T12:00:00Z").unwrap();
    peer.enable_analytics().unwrap();
    hub.enable_analytics().unwrap();
    let hub_own = counts(&hub, "local");

    let (pages, changed) = pull_all(&peer, &hub, "laptop", 500);
    let peer_counts = counts(&peer, "local");
    let total: i64 = peer_counts
        .as_object()
        .unwrap()
        .values()
        .map(|v| v.as_i64().unwrap())
        .sum();
    assert!(pages > 2, "small pages exercise the cursor");
    assert_eq!(changed as i64, total);
    assert_eq!(counts(&hub, "laptop"), peer_counts);
    assert_eq!(
        counts(&hub, "local"),
        hub_own,
        "the hub's own records are untouched"
    );
    assert!(sync::missing(&peer_counts, &sync::held(&hub, "laptop").unwrap()).is_empty());

    // Token totals agree too, not just counts.
    let tokens = |s: &Store, i: &str| -> i64 {
        s.conn
            .query_row(
                "SELECT coalesce(sum(total_tokens),0) FROM records WHERE instance_id=? AND kind='model_turn'",
                [i],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(tokens(&hub, "laptop"), tokens(&peer, "local"));

    let usage = |s: &Store, instance: &str| {
        t3ui_core::analytics::query(
            s,
            "models",
            &t3ui_core::analytics::Filter {
                instance: Some(instance.into()),
                ..Default::default()
            },
        )
        .unwrap()["data"]
            .clone()
    };
    let peer_usage = usage(&peer, "local");
    assert!(peer_usage.as_array().is_some_and(|rows| !rows.is_empty()));
    assert_eq!(usage(&hub, "laptop"), peer_usage);

    let (_, again) = pull_all(&peer, &hub, "laptop", 500);
    assert_eq!(again, 0, "an overlapping re-read writes nothing");
}

#[test]
fn new_peer_records_arrive_on_the_next_pull_and_purges_on_the_hub_hold() {
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (peer, hub) = (store(a.path()), store(b.path()));
    t3ui_core::fixture::build(&peer, "local", "2026-11-27T12:00:00Z").unwrap();
    pull_all(&peer, &hub, "laptop", 2000);

    peer.put(
        "local",
        "thread",
        "fresh-thread",
        "fresh-project",
        "fresh-thread",
        "",
        "2026-11-27T13:00:00Z",
        "2026-11-27T13:00:00Z",
        "complete",
        "test",
        json!({"title": "New"}),
    )
    .unwrap();
    let (_, changed) = pull_all(&peer, &hub, "laptop", 2000);
    assert_eq!(changed, 1);
    assert_eq!(counts(&hub, "laptop"), counts(&peer, "local"));

    hub.purge("thread", "fresh-thread").unwrap();
    hub.set(&sync::cursor_key("laptop"), "").unwrap();
    pull_all(&peer, &hub, "laptop", 2000);
    let n: i64 = hub
        .conn
        .query_row(
            "SELECT count(*) FROM records WHERE source_id='fresh-thread'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        n, 0,
        "a full re-read does not bring back what the hub purged"
    );
}

#[test]
fn encrypted_content_stays_on_its_computer_and_other_protocols_are_refused() {
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (peer, hub) = (store(a.path()), store(b.path()));
    peer.put(
        "local",
        "prompt",
        "m1",
        "p",
        "t",
        "r",
        "2026-11-27T13:00:00Z",
        "2026-11-27T13:00:00Z",
        "complete",
        "test",
        json!({"content_ciphertext": "c2VjcmV0", "content_redacted": null}),
    )
    .unwrap();
    let page = sync::export_page(&peer, "local", &sync::Cursor::default(), 10).unwrap();
    assert!(page["records"][0]["data"]["content_ciphertext"].is_null());

    let mut other = page.clone();
    other["protocol"] = json!(99);
    assert!(sync::import_page(&hub, "laptop", &other).is_err());
    assert_eq!(
        hub.setting(&sync::cursor_key("laptop")),
        None,
        "a refused page moves nothing"
    );
}

#[test]
fn cursors_round_trip_and_rewind() {
    let c = sync::Cursor::parse("2026-11-27T12:30:00.000Z|abc").unwrap();
    assert_eq!(c.to_text(), "2026-11-27T12:30:00.000Z|abc");
    assert_eq!(c.rewound().captured_at, "2026-11-27T12:15:00.000Z");
    assert_eq!(sync::Cursor::parse("").unwrap(), sync::Cursor::default());
    assert!(sync::Cursor::parse("not a time|x").is_err());
}

/// Every column the bulk writer stores equals what one write per record stores, except when it was written.
fn fingerprint(s: &Store) -> (i64, String, i64, String) {
    let records: (i64, String) = s
        .conn
        .query_row(
            "SELECT count(*), coalesce(bit_xor(hash(id,kind,instance_id,source_id,project_id,thread_id,run_id,occurred_at,source_updated_at,capture_quality,capture_source,source_version,payload_hash,CAST(data AS VARCHAR),model,status,tool_name,tool_category,duration_ms,input_tokens,cached_input_tokens,output_tokens,reasoning_tokens,total_tokens,usage_status,redacted_characters,json_characters,facts_version,search_text,search_version,cache_write_tokens,exit_code,agent_provider,resolved_model,usage_scope,usage_source,has_subagents,elapsed_ms,preview_doc)),0)::VARCHAR FROM records",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let events: (i64, String) = s
        .conn
        .query_row(
            "SELECT count(*), coalesce(bit_xor(hash(event_id,entity_id,event_type,occurred_at,payload_hash,instance_id,project_id,thread_id,capture_quality,capture_source,source_version,source_updated_at)),0)::VARCHAR FROM events",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    (records.0, records.1, events.0, events.1)
}

#[test]
fn the_bulk_writer_stores_exactly_what_single_writes_store() {
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (single, bulk) = (store(a.path()), store(b.path()));
    t3ui_core::fixture::build_one_by_one(&single, "local", "2026-11-27T12:00:00Z").unwrap();
    // Read the single-write store back and write it into an empty one under the same name, in pages.
    let mut cursor = sync::Cursor::default();
    loop {
        let page = sync::export_page(&single, "local", &cursor, 700).unwrap();
        sync::import_page(&bulk, "local", &page).unwrap();
        cursor = sync::Cursor::parse(page["next"].as_str().unwrap()).unwrap();
        if page["done"].as_bool().unwrap() {
            break;
        }
    }
    let (rs, rh, es, eh) = fingerprint(&single);
    let (rb, rhb, eb, ehb) = fingerprint(&bulk);
    assert_eq!(rb, rs, "same number of records");
    assert_eq!(rhb, rh, "same records, column for column");
    // The fixture writes some records more than once, each with an event; the bulk copy writes each record's
    // current state once, so it has one event per record, all of which the single-write store also has.
    assert_eq!(eb, rs);
    assert!(es >= eb);
    let _ = ehb;
    // The fixture itself is written in bulk everywhere else, repeats included: same records and same events.
    let c = tempfile::tempdir().unwrap();
    let batched = store(c.path());
    t3ui_core::fixture::build(&batched, "local", "2026-11-27T12:00:00Z").unwrap();
    assert_eq!(fingerprint(&batched), (rs, rh, es, eh));
}

#[test]
fn idle_pulls_keep_the_cursor_where_it_is() {
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (peer, hub) = (store(a.path()), store(b.path()));
    peer.put(
        "local",
        "thread",
        "only",
        "p",
        "only",
        "",
        "2026-11-27T13:00:00Z",
        "2026-11-27T13:00:00Z",
        "complete",
        "test",
        json!({"title": "One"}),
    )
    .unwrap();
    pull_all(&peer, &hub, "laptop", 10);
    let first = hub.setting(&sync::cursor_key("laptop")).unwrap();
    // A pull whose look-back window comes back empty reports the rewound position as next.
    let rewound = sync::Cursor::parse(&first).unwrap().rewound();
    for _ in 0..5 {
        let empty = json!({"protocol": sync::PROTOCOL, "records": [], "next": rewound.to_text(), "done": true});
        sync::import_page(&hub, "laptop", &empty).unwrap();
    }
    assert_eq!(
        hub.setting(&sync::cursor_key("laptop")).unwrap(),
        first,
        "the cursor never moves back"
    );
    let (_, changed) = pull_all(&peer, &hub, "laptop", 10);
    assert_eq!(changed, 0);
    assert_eq!(hub.setting(&sync::cursor_key("laptop")).unwrap(), first);
}

#[test]
fn bad_pages_do_not_publish_records_or_advance_the_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let hub = store(dir.path());
    let time = "2026-11-27T12:30:00.000Z";
    let after = sync::Cursor::parse(&format!("{time}|")).unwrap();
    let id = t3ui_core::storage::id("local", "thread", "one");
    let key = sync::cursor_key("peer");
    hub.set(&key, &after.to_text()).unwrap();
    let page = json!({"protocol":sync::PROTOCOL,"done":false,"next":format!("{time}|{id}"),
        "records":[{"kind":"thread","source_id":"one","captured_at":time,"data":{"title":"One"}}]});
    assert!(!sync::page_cursor(&page, &after, "local").unwrap().1);
    assert!(sync::page_cursor(&page, &after, "wrong").is_err());
    let mut repeated = page.clone();
    repeated["records"]
        .as_array_mut()
        .unwrap()
        .push(page["records"][0].clone());
    assert!(sync::page_cursor(&repeated, &after, "local").is_err());
    let mut stalled = page.clone();
    stalled["next"] = json!(after.to_text());
    assert!(sync::page_cursor(&stalled, &after, "local").is_err());
    let mut empty = stalled.clone();
    empty["records"] = json!([]);
    assert!(sync::page_cursor(&empty, &after, "local").is_err());
    empty["done"] = json!(true);
    assert!(sync::page_cursor(&empty, &after, "local").unwrap().1);
    empty["next"] = page["next"].clone();
    assert!(sync::page_cursor(&empty, &after, "local").is_err());
    let mut oversized = page.clone();
    oversized["records"] = json!(vec![page["records"][0].clone(); sync::MAX_PAGE + 1]);
    assert!(sync::import_page(&hub, "peer", &oversized).is_err());
    for field in ["done", "next", "records", "protocol"] {
        let mut broken = page.clone();
        broken[field] = Value::Null;
        assert!(sync::import_page(&hub, "peer", &broken).is_err());
    }
    for field in ["captured_at", "kind", "source_id", "data"] {
        let mut broken = page.clone();
        let mut second = page["records"][0].clone();
        second["source_id"] = json!("two");
        second[field] = Value::Null;
        broken["records"].as_array_mut().unwrap().push(second);
        assert!(sync::import_page(&hub, "peer", &broken).is_err());
    }
    assert_eq!(counts(&hub, "peer"), json!({}));
    assert_eq!(hub.setting(&key), Some(after.to_text()));
}

#[test]
fn summary_requires_real_counts_and_reports_both_directions() {
    for counts in [
        json!(null),
        json!([]),
        json!({"run":-1}),
        json!({"run":"3"}),
        json!({"":0}),
        json!({"run":1.5}),
    ] {
        assert!(sync::peer_counts(&json!({"protocol":sync::PROTOCOL,"counts":counts})).is_err());
    }
    assert!(sync::peer_counts(&json!({"protocol":99,"counts":{}})).is_err());
    let summary = json!({"protocol":sync::PROTOCOL,"counts":{"thread":2}});
    let theirs = sync::peer_counts(&summary).unwrap();
    let held = json!({"thread":1,"tool":3});
    assert_eq!(sync::missing(theirs, &held), ["thread"]);
    assert_eq!(sync::missing(&held, theirs), ["tool"]);
}

#[test]
fn summary_matches_export_after_cold_replacement_and_purge() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path());
    let config = Config::load_from(&dir.path().join("config.toml")).unwrap();
    let at = "2020-01-01T12:00:00Z";
    let put = |instance, id, thread, value| {
        s.put(
            instance,
            "prompt",
            id,
            "project",
            thread,
            "run",
            at,
            at,
            "complete",
            "test",
            json!({"body":value}),
        )
        .unwrap();
    };
    let check = |n| {
        let page = sync::export_page(&s, "local", &sync::Cursor::default(), 100).unwrap();
        assert_eq!(page["records"].as_array().unwrap().len(), n);
        assert_eq!(
            counts(&s, "local"),
            if n == 0 {
                json!({})
            } else {
                json!({"prompt":n})
            }
        );
        assert_eq!(counts(&s, "other"), json!({"prompt":1}));
    };
    put("local", "first", "one", 1);
    put("local", "second", "two", 1);
    put("other", "first", "three", 1);
    check(2);
    t3ui_core::cold::compact(&config, &s).unwrap();
    let cold: i64 = s
        .conn
        .query_row("select count(*) from cold_record_keys", [], |r| r.get(0))
        .unwrap();
    assert_eq!(cold, 3);
    check(2);
    s.enable_analytics().unwrap();
    check(2);
    // A record captured today can already be cold because it occurred in 2020.
    let cursor = sync::Cursor::parse("2021-01-01T00:00:00.000Z|first").unwrap();
    let page = sync::export_page(&s, "local", &cursor, 100).unwrap();
    assert_eq!(page["records"].as_array().unwrap().len(), 2);
    put("local", "first", "one", 2);
    check(2);
    s.purge("thread", "two").unwrap();
    check(1);
    t3ui_core::cold::compact(&config, &s).unwrap();
    check(1);
    s.purge("thread", "one").unwrap();
    check(0);
}

#[test]
fn local_agent_continues_a_pull_without_rewriting_history_or_reviving_purges() {
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (peer, hub) = (store(a.path()), store(b.path()));
    let at = "2026-11-27T12:00:00Z";
    let row = || t3ui_core::storage::Incoming {
        kind: "thread".into(),
        source: "t".into(),
        thread: "t".into(),
        project: "p".into(),
        date: at.into(),
        updated: at.into(),
        run: String::new(),
        quality: "complete".into(),
        version: "test".into(),
        capture_source: "t3_sqlite_v2",
        data: json!({"title":"Existing"}),
    };
    peer.put_many("local", vec![row()]).unwrap();
    assert_eq!(pull_all(&peer, &hub, "local", 100).1, 1);
    let cursor = hub.setting(&sync::cursor_key("local")).unwrap();
    let original = counts(&hub, "local");
    assert_eq!(sync::import_agent(&hub, "local", vec![row()]).unwrap(), 0);
    assert_eq!(counts(&hub, "local"), original);
    assert_eq!(hub.setting(&sync::cursor_key("local")).unwrap(), cursor);
    hub.purge("thread", "t").unwrap();
    assert_eq!(sync::import_agent(&hub, "local", vec![row()]).unwrap(), 0);
    assert!(counts(&hub, "local").get("thread").is_none());
}

#[test]
fn pairing_rejects_shared_names_and_credentials() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("config.toml");
    let candidate = |extra: &str| {
        let mut file = t3ui_core::config::default_config(root.path());
        file.push_str(&format!(
            "\n[[sync.agents]]\nname='laptop'\ntoken='{}'\n{extra}",
            "a".repeat(64)
        ));
        std::fs::write(&path, file).unwrap();
        Config::load_from(&path).is_ok()
    };
    assert!(candidate(""));
    assert!(!candidate(&format!(
        "[[sync.peers]]\nname='laptop'\nurl='http://127.0.0.1:9000'\ntoken='{}'",
        "b".repeat(64)
    )));
    assert!(!candidate(&format!(
        "[[sync.agents]]\nname='other'\ntoken='{}'",
        "a".repeat(64)
    )));
}
