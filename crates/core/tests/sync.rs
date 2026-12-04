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
    t3ui_core::fixture::build(&single, "local", "2026-11-27T12:00:00Z").unwrap();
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
    let _ = (eh, ehb);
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
