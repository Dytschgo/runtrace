//! Native capture into a full installation. Its own file: the settings below are read from the environment.
use serde_json::json;
use t3ui_core::{
    config::Config,
    native_import,
    storage::{Incoming, Store},
};

#[test]
fn cli_history_is_imported_once_and_purges_hold() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("config.toml");
    std::fs::write(&path, t3ui_core::config::default_config(root.path())).unwrap();
    let mut c = Config::load_from(&path).unwrap();
    c.source.sqlite_path = "none".into();
    let s = Store::open(&c).unwrap();
    let name = c.source.instance_id.clone();
    let session = "01840000-0000-7000-8000-00000000000a";
    let folder = root.path().join("home/.claude/projects/p");
    std::fs::create_dir_all(&folder).unwrap();
    let at = |minutes: i64| (chrono::Utc::now() - chrono::Duration::minutes(minutes)).to_rfc3339();
    let lines = [
        json!({"type":"user","uuid":"u1","sessionId":session,"cwd":"/w/p","timestamp":at(60),
            "message":{"role":"user","content":"Hello"}}),
        json!({"type":"assistant","uuid":"a1","parentUuid":"u1","requestId":"r1","sessionId":session,"cwd":"/w/p",
            "timestamp":at(59),"message":{"id":"m1","role":"assistant","model":"claude-opus-5-6","stop_reason":"end_turn",
            "content":[{"type":"text","text":"Hi"}],"usage":{"input_tokens":5,"output_tokens":7}}}),
    ]
    .map(|l| l.to_string())
    .join("\n");
    std::fs::write(folder.join(format!("{session}.jsonl")), lines + "\n").unwrap();

    // SAFETY: this is the only test in this program.
    unsafe { std::env::set_var("RUNTRACE_TEST_FIXTURES", "1") };
    assert_eq!(
        native_import::collect(&c, &s, || true).unwrap()["state"],
        "disabled"
    );
    unsafe { std::env::set_var("RUNTRACE_NATIVE_HOME", root.path().join("home")) };

    let first = native_import::collect(&c, &s, || true).unwrap();
    assert_eq!(first["state"], "synced");
    assert!(first["changed"].as_u64().unwrap() >= 4, "{first}");
    assert_eq!(
        native_import::collect(&c, &s, || true).unwrap()["changed"],
        0
    );
    let count = |kind: &str| -> i64 {
        s.conn
            .query_row(
                "SELECT count(*) FROM records WHERE kind=? AND capture_source='native_cli'",
                [kind],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(
        (count("thread"), count("prompt"), count("model_turn")),
        (1, 1, 1)
    );

    let thread: String = s
        .conn
        .query_row(
            "SELECT source_id FROM records WHERE kind='thread'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    s.purge("thread", &thread).unwrap();
    s.conn
        .execute("DELETE FROM source_revisions WHERE kind='native_file'", [])
        .unwrap();
    native_import::collect(&c, &s, || true).unwrap();
    assert_eq!(
        (count("thread"), count("prompt"), count("model_turn")),
        (0, 0, 0)
    );

    assert_eq!(native_import::since(&s, &name).unwrap(), None);
    let time = at(10);
    let turn = Incoming {
        kind: "model_turn".into(),
        source: "old".into(),
        project: "p".into(),
        thread: "t".into(),
        date: time.clone(),
        updated: time,
        run: String::new(),
        quality: "complete".into(),
        version: "1".into(),
        capture_source: "session_logs",
        data: json!({"input_tokens":1}),
    };
    s.put_many(&name, vec![turn]).unwrap();
    assert!(native_import::since(&s, &name).unwrap().is_some());
}
