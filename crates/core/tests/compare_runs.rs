use serde_json::{Value, json};
use t3ui_core::{
    analytics::{Filter, api_error, api_request, query},
    config::Config,
    storage::Store,
};

const AT: &str = "2026-11-02T12:00:00Z";

struct Fixture {
    _folder: tempfile::TempDir,
    config: Config,
    store: Store,
}

impl Fixture {
    fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        let mut config: Config =
            toml::from_str(include_str!("../../../config/default.toml")).unwrap();
        config.storage.duckdb_path = folder.path().join("test.duckdb").to_string_lossy().into();
        config.storage.archive_path = folder.path().join("archive").to_string_lossy().into();
        config.storage.content_retention_days = 36_500;
        let store = Store::open(&config).unwrap();
        Self {
            _folder: folder,
            config,
            store,
        }
    }
    fn put(&self, machine: &str, kind: &str, id: &str, thread: &str, data: Value) {
        self.store
            .put(
                machine, kind, id, "p", thread, "", AT, AT, "partial", "fixture", data,
            )
            .unwrap();
    }
    fn thread(&self, machine: &str, id: &str) {
        self.put(
            machine,
            "thread",
            id,
            id,
            json!({"title":format!("Run {id}"),"thread_type":"primary"}),
        );
    }
    fn turn(&self, id: &str, thread: &str, tokens: [i64; 3]) {
        let [input, cached, output] = tokens;
        self.put(
            "local",
            "model_turn",
            id,
            thread,
            json!({"provider":"codex","model":"gpt-6.1-sol","status":"completed","duration_ms":1000,
                "usage_status":"complete","input_tokens":input,"cached_input_tokens":cached,
                "output_tokens":output,"total_tokens":input+output}),
        );
    }
    fn tool(&self, id: &str, thread: &str, name: &str, command: Option<&str>) {
        let category = if name == "command_execution" {
            "shell"
        } else {
            "unknown"
        };
        let content = command
            .map(|c| json!({"arguments":c,"diff":null,"file":null,"result":"output"}).to_string());
        self.put(
            "local",
            "tool",
            id,
            thread,
            json!({"tool_name":name,"tool_category":category,"status":"completed","content_redacted":content}),
        );
    }
}

fn runs(id: &str, other: &str) -> Filter {
    Filter {
        id: Some(id.into()),
        other: Some(other.into()),
        ..Filter::default()
    }
}

#[test]
fn compares_tokens_tools_and_estimated_reads() {
    let f = Fixture::new();
    f.thread("local", "plain");
    f.turn("plain-1", "plain", [10_000, 8_000, 500]);
    f.tool(
        "plain-a",
        "plain",
        "command_execution",
        Some("cat a.rs b.rs"),
    );
    f.tool(
        "plain-b",
        "plain",
        "command_execution",
        Some("/bin/bash -lc \"sed -n '1,9p' c.rs\""),
    );
    f.thread("local", "memory");
    f.turn("memory-1", "memory", [9_000, 6_000, 400]);
    f.turn("memory-2", "memory", [4_000, 3_000, 100]);
    f.tool("memory-a", "memory", "command_execution", Some("cat a.rs"));
    f.tool(
        "memory-c",
        "memory",
        "command_execution",
        Some(&format!("echo {}; cat z.rs", "x".repeat(20_000))),
    );
    f.tool("memory-b", "memory", "kite.lookup", Some("query"));

    let before = query(&f.store, "compare/threads", &runs("plain", "memory")).unwrap();
    let change = &before["change"];
    assert_eq!(change["uncached_input_tokens"], 2_000);
    assert_eq!(change["cached_input_tokens"], 1_000);
    assert_eq!(change["output_tokens"], 0);
    assert_eq!(change["turns"], 1);
    assert_eq!(change["working_ms"], 1_000);
    assert_eq!(change["file_reads"], -1);
    assert!(change["cost_usd"].as_f64().is_some(), "{change}");
    assert_eq!(before["data"][0]["file_reads"]["count"], 3);
    assert_eq!(before["data"][0]["file_reads"]["estimated"], true);
    assert_eq!(before["data"][0]["models"], json!(["gpt-6.1-sol"]));
    assert_eq!(before["data"][1]["title"], "Run memory");
    assert_eq!(
        before["tools"],
        json!([
            {"name":"kite.lookup","first":0,"second":1,"change":1},
            {"name":"command_execution","first":2,"second":2,"change":0}
        ])
    );

    // The same answer from the dashboard's read model and after the records move to the archive.
    f.store.enable_analytics().unwrap();
    assert_eq!(
        query(&f.store, "compare/threads", &runs("plain", "memory")).unwrap(),
        before
    );
    t3ui_core::cold::compact(&f.config, &f.store).unwrap();
    assert_eq!(
        query(&f.store, "compare/threads", &runs("plain", "memory")).unwrap(),
        before
    );
}

#[test]
fn a_difference_is_unknown_when_a_run_is_partly_recorded() {
    let f = Fixture::new();
    f.thread("local", "full");
    f.turn("full-1", "full", [100, 50, 10]);
    f.tool("full-a", "full", "command_execution", Some("cat a.rs"));
    f.thread("local", "gaps");
    f.turn("gaps-1", "gaps", [200, 50, 10]);
    f.put(
        "local",
        "model_turn",
        "gaps-2",
        "gaps",
        json!({"provider":"codex","status":"completed","usage_status":"unavailable"}),
    );
    f.tool("gaps-a", "gaps", "command_execution", None);

    let result = query(&f.store, "compare/threads", &runs("full", "gaps")).unwrap();
    for name in [
        "uncached_input_tokens",
        "output_tokens",
        "cost_usd",
        "working_ms",
        "file_reads",
    ] {
        assert_eq!(result["change"][name], Value::Null, "{name}");
    }
    assert_eq!(result["change"]["tool_calls"], 0);
    assert_eq!(result["data"][1]["uncached_input_tokens"], 150);
    assert_eq!(result["data"][1]["turns_with_usage"], 1);
    assert_eq!(result["data"][1]["file_reads"]["count"], Value::Null);
}

#[test]
fn refuses_what_it_cannot_compare() {
    let f = Fixture::new();
    f.thread("local", "one");
    f.thread("local", "shared");
    f.thread("remote", "shared");
    let refused =
        |filter: Filter| api_error(&query(&f.store, "compare/threads", &filter).unwrap_err());

    let (status, body) = refused(runs("one", "missing"));
    assert_eq!(
        (status, &body["error"]["code"]),
        (404, &json!("run_not_found"))
    );
    let (status, body) = refused(runs("one", "shared"));
    assert_eq!(
        (status, &body["error"]["code"]),
        (400, &json!("ambiguous_run"))
    );
    let named = Filter {
        other_instance: Some("remote".into()),
        ..runs("one", "shared")
    };
    let result = query(&f.store, "compare/threads", &named).unwrap();
    assert_eq!(result["data"][1]["instance_id"], "remote");
    assert_eq!(result["change"]["cost_usd"], Value::Null);

    for (path, filter) in [
        (
            "compare/threads",
            Filter {
                id: Some("one".into()),
                ..Filter::default()
            },
        ),
        (
            "compare/threads",
            Filter {
                model: Some("m".into()),
                ..runs("one", "shared")
            },
        ),
        ("threads", runs("one", "shared")),
    ] {
        assert_eq!(api_request(path, filter).err().unwrap().0, 400, "{path}");
    }
}
