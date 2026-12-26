//! Every CLI's format as seen on real computers, with invented content.
use super::*;
use rusqlite::Connection;

const AT: &str = "2026-12-20T10:00:0";
const A: &str = "01840000-0000-7000-8000-00000000000a";
const B: &str = "01840000-0000-7000-8000-00000000000b";
const C: &str = "01840000-0000-7000-8000-00000000000c";

#[derive(Default)]
struct Memory {
    rows: Vec<Incoming>,
    stamps: HashMap<String, String>,
    passes: usize,
}
impl Sink for Memory {
    fn stamp(&self, key: &str) -> Option<String> {
        self.stamps.get(key).cloned()
    }
    fn policy(&self, _: &str) -> Option<String> {
        Some("redacted_only".into())
    }
    fn accept(&mut self, rows: Vec<Incoming>) -> Result<()> {
        self.passes += 1;
        self.rows.extend(rows);
        Ok(())
    }
    fn finished(&mut self, key: String, stamp: String) -> Result<()> {
        self.stamps.insert(key, stamp);
        Ok(())
    }
    fn running(&mut self) -> bool {
        true
    }
}
impl Memory {
    fn of(&self, kind: &str) -> Vec<&Incoming> {
        self.rows.iter().filter(|r| r.kind == kind).collect()
    }
    fn texts(&self, kind: &str) -> Vec<&str> {
        self.of(kind)
            .iter()
            .map(|r| str_at(&r.data, "content_redacted"))
            .collect()
    }
    /// Status, model, input, cached, output and reasoning of each turn.
    fn turns(&self) -> Vec<(&str, &str, [Option<i64>; 4])> {
        self.of("model_turn")
            .iter()
            .map(|r| {
                let n = |k: &str| r.data[k].as_i64();
                (
                    str_at(&r.data, "status"),
                    str_at(&r.data, "model"),
                    [
                        n("input_tokens"),
                        n("cached_input_tokens"),
                        n("output_tokens"),
                        n("reasoning_tokens"),
                    ],
                )
            })
            .collect()
    }
}

fn write(home: &Path, name: &str, lines: &[Value]) -> PathBuf {
    let path = home.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    fs::write(&path, text).unwrap();
    path
}

fn quiet(path: &Path) {
    let old = std::time::SystemTime::now() - Duration::from_secs(3600);
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(old)
        .unwrap();
}

fn known(ids: &[&str]) -> Known {
    Known {
        sessions: ids.iter().map(|s| session_key(s)).collect(),
        ..Default::default()
    }
}

fn pass(home: &Path, known: Known, since: Option<&str>, sink: &mut Memory) -> Report {
    let scope = Scope {
        home: home.into(),
        instance: "laptop",
        display_name: "Laptop",
        policy: "redacted_only",
        key: None,
        retention_days: 36_500,
        since: since.and_then(parse_time),
        known,
    };
    let units = discover(home, &|_| None);
    collect_units(&scope, units, sink).unwrap()
}

fn run(home: &Path) -> Memory {
    let mut sink = Memory::default();
    let report = pass(home, Known::default(), None, &mut sink);
    assert!(report.complete);
    assert!(report.harnesses.values().all(|h| h.unreadable == 0));
    let mut ids = HashSet::new();
    assert!(sink.rows.iter().all(|r| ids.insert((&r.kind, &r.source))));
    assert!(
        sink.rows
            .iter()
            .all(|r| r.version.starts_with(VERSION_PREFIX))
    );
    sink
}

fn claude_turn(session: &str, entry: &str) -> Vec<Value> {
    let line = |uuid: &str, second: u8, rest: Value| {
        let mut v = json!({"uuid":format!("{session}-{uuid}"),"sessionId":session,"cwd":"/code/app","version":"2.1.0","entrypoint":entry,
            "isSidechain":false,"timestamp":format!("{AT}{second}.000Z")});
        v.as_object_mut()
            .unwrap()
            .extend(rest.as_object().unwrap().clone());
        v
    };
    let usage = json!({"input_tokens":5,"cache_creation_input_tokens":100,"cache_read_input_tokens":900,"output_tokens":60,"output_tokens_details":{"thinking_tokens":20}});
    let reply = |id: &str, stop: &str, block: Value| json!({"type":"assistant","requestId":"r","message":{"id":id,"model":"claude-opus-5-6","content":[block],"stop_reason":stop,"usage":usage}});
    vec![
        line(
            "1",
            0,
            json!({"type":"user","message":{"role":"user","content":"Fix it, PASSWORD=super-secret"}}),
        ),
        // One reply, logged once per block with the same usage.
        line(
            "2",
            1,
            reply("m1", "tool_use", json!({"type":"text","text":"Looking"})),
        ),
        line(
            "3",
            2,
            reply(
                "m1",
                "tool_use",
                json!({"type":"tool_use","id":format!("{session}-t1"),"name":"Bash","input":{"command":"ls"}}),
            ),
        ),
        line(
            "4",
            3,
            json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":format!("{session}-t1"),"is_error":true,"content":"Exit code 2\nno"}]}}),
        ),
        line(
            "5",
            4,
            reply("m2", "end_turn", json!({"type":"text","text":"Done"})),
        ),
        line(
            "6",
            5,
            json!({"type":"user","origin":{"kind":"task-notification"},"message":{"content":"<task-notification>x"}}),
        ),
    ]
}

#[test]
fn claude_counts_each_reply_once_and_redacts() {
    let home = tempfile::tempdir().unwrap();
    let path = write(
        home.path(),
        &format!(".claude/projects/app/{A}.jsonl"),
        &claude_turn(A, "cli"),
    );
    write(
        home.path(),
        &format!(".claude/projects/app/{A}/subagents/agent-x1.jsonl"),
        &[
            json!({"type":"user","uuid":"s1","sessionId":A,"agentId":"x1","isSidechain":true,"cwd":"/code/app","timestamp":format!("{AT}2Z"),"message":{"content":"Search"}}),
            json!({"type":"assistant","uuid":"s2","sessionId":A,"agentId":"x1","isSidechain":true,"timestamp":format!("{AT}3Z"),"message":{"id":"m9","model":"claude-haiku-5-5","stop_reason":"end_turn","content":[{"type":"text","text":"Found"}],"usage":{"input_tokens":1,"output_tokens":2}}}),
        ],
    );
    quiet(&path);
    let sink = run(home.path());
    assert_eq!(
        sink.turns()[1],
        (
            "completed",
            "claude-opus-5-6",
            [Some(2010), Some(1800), Some(120), Some(40)]
        )
    );
    assert_eq!(sink.turns()[0].2[0], Some(1));
    assert!(sink.texts("prompt")[1].contains("Fix it"));
    assert!(
        !sink
            .rows
            .iter()
            .any(|r| r.data.to_string().contains("super-secret"))
    );
    assert_eq!(sink.of("tool")[0].data["exit_code"], 2);
    assert_eq!(sink.of("tool")[0].data["status"], "failed");
    assert_eq!(sink.of("agent").len(), 1);
    let threads = sink.of("thread");
    assert_eq!(
        threads[0].data["parent_thread_id"],
        threads[1].source.as_str()
    );
    assert_eq!(sink.of("project").len(), 1);
    assert_eq!(sink.of("instance").len(), 1);
}

#[test]
fn windows_session_paths_match_whatever_their_separators() {
    let known = known(&[r"C:\Users\A\.pi\agent\sessions\x.jsonl"]);
    assert!(known.session(r"c:/users/a/.pi\agent/sessions\x.jsonl"));
    assert!(!known.session(r"C:\Users\A\.pi\agent\sessions\y.jsonl"));
}

#[test]
fn t3_sessions_are_left_to_t3() {
    let home = tempfile::tempdir().unwrap();
    write(
        home.path(),
        &format!(".claude/projects/app/{A}.jsonl"),
        &claude_turn(A, "t3-code"),
    );
    // An older T3 did not name itself, but its database knows the session.
    write(
        home.path(),
        &format!(".claude/projects/app/{B}.jsonl"),
        &claude_turn(B, "sdk-ts"),
    );
    let codex = |id: &str, extra: Value| {
        let mut meta = json!({"id":id,"cwd":"/code/app","originator":"codex_exec"});
        meta.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        vec![json!({"timestamp":format!("{AT}0Z"),"type":"session_meta","payload":meta})]
    };
    let name =
        |id: &str| format!(".codex/sessions/2026/12/20/rollout-2026-12-20T10-00-00-{id}.jsonl");
    write(
        home.path(),
        &name(A),
        &codex(A, json!({"originator":"T3 Code"})),
    );
    write(
        home.path(),
        &name(C),
        &codex(
            C,
            json!({"source":{"subagent":{"thread_spawn":{"parent_thread_id":B,"depth":1}}}}),
        ),
    );
    let pi = write(
        home.path(),
        &format!(".pi/agent/sessions/--code--/x_{C}.jsonl"),
        &[json!({"type":"session","id":C,"timestamp":format!("{AT}0Z")})],
    );
    let mut sink = Memory::default();
    let report = pass(
        home.path(),
        known(&[B, &pi.to_string_lossy()]),
        None,
        &mut sink,
    );
    assert!(sink.rows.is_empty());
    assert_eq!(report.harnesses["claudeAgent"].left_to_t3, 2);
    assert_eq!(report.harnesses["codex"].left_to_t3, 2);
    assert_eq!(report.harnesses["pi"].left_to_t3, 1);
}

#[test]
fn files_are_read_again_only_when_they_change() {
    let home = tempfile::tempdir().unwrap();
    let lines = claude_turn(A, "cli");
    let name = format!(".claude/projects/app/{A}.jsonl");
    // The turn is still running: nothing is sent, and an unchanged file is not parsed again.
    write(home.path(), &name, &lines[..3]);
    let mut sink = Memory::default();
    pass(home.path(), Known::default(), None, &mut sink);
    assert!(sink.rows.is_empty());
    let again = pass(home.path(), Known::default(), None, &mut sink);
    assert_eq!(again.harnesses["claudeAgent"].read, 0);
    // Left alone for long enough it counts as interrupted.
    quiet(&home.path().join(&name));
    pass(home.path(), Known::default(), None, &mut sink);
    assert_eq!(sink.turns()[0].0, "interrupted");
    sink.rows.clear();
    write(home.path(), &name, &lines[..5]);
    pass(home.path(), Known::default(), None, &mut sink);
    assert_eq!(sink.turns()[0].0, "completed");
    sink.passes = 0;
    pass(home.path(), Known::default(), None, &mut sink);
    assert_eq!(sink.passes, 0);
    // Turns another import already counted stay out.
    let mut late = Memory::default();
    pass(
        home.path(),
        Known::default(),
        Some("2026-12-21T00:00:00Z"),
        &mut late,
    );
    assert!(late.rows.is_empty());
    // A file last written before that is not even opened.
    quiet(&home.path().join(&name));
    let now = Utc::now().to_rfc3339();
    let skipped = pass(home.path(), Known::default(), Some(&now), &mut late);
    assert_eq!(skipped.harnesses["claudeAgent"].read, 0);
}

fn codex_event(second: u8, kind: &str, payload: Value) -> Value {
    json!({"timestamp":format!("{AT}{second}.000Z"),"type":kind,"payload":payload})
}

#[test]
fn codex_reads_requests_errors_and_compressed_files() {
    let home = tempfile::tempdir().unwrap();
    let usage = |n: i64| json!({"input_tokens":n,"cached_input_tokens":800,"cache_write_input_tokens":0,"output_tokens":50,"reasoning_output_tokens":20});
    let item = |turn: &str, item: Value| json!({"type":"item_completed","turn_id":turn,"thread_id":A,"item":item});
    let lines = [
        codex_event(
            0,
            "session_meta",
            json!({"id":A,"cwd":"/code/app","originator":"codex-tui","cli_version":"0.179.0"}),
        ),
        codex_event(
            1,
            "event_msg",
            json!({"type":"task_started","turn_id":"t1"}),
        ),
        codex_event(
            1,
            "turn_context",
            json!({"turn_id":"t1","model":"gpt-6.1-sol"}),
        ),
        codex_event(
            1,
            "response_item",
            json!({"type":"message","role":"user","content":[{"text":"<environment_context>x"}]}),
        ),
        codex_event(
            1,
            "event_msg",
            item(
                "t1",
                json!({"type":"UserMessage","id":"u1","content":[{"text":"Do X"}]}),
            ),
        ),
        codex_event(
            2,
            "response_item",
            json!({"type":"function_call","call_id":"c1","name":"exec","arguments":"{\"cmd\":\"ls\"}"}),
        ),
        codex_event(
            3,
            "response_item",
            json!({"type":"function_call_output","call_id":"c1","output":"Process exited with code 1\nno"}),
        ),
        codex_event(
            3,
            "event_msg",
            json!({"type":"token_count","info":{"total_token_usage":usage(1000),"last_token_usage":usage(1000)}}),
        ),
        codex_event(
            3,
            "token_usage_record",
            json!({"thread_id":A,"turn_id":"t1","response_id":"r1","usage":usage(1000)}),
        ),
        codex_event(
            4,
            "token_usage_record",
            json!({"thread_id":A,"turn_id":"t1","response_id":"r2","usage":usage(1200)}),
        ),
        codex_event(
            4,
            "response_item",
            json!({"type":"message","role":"assistant","id":"a1","content":[{"text":"Done"}]}),
        ),
        codex_event(
            5,
            "event_msg",
            json!({"type":"task_complete","turn_id":"t1"}),
        ),
        codex_event(
            6,
            "event_msg",
            json!({"type":"task_started","turn_id":"t2"}),
        ),
        codex_event(
            6,
            "event_msg",
            item(
                "t2",
                json!({"type":"UserMessage","id":"u2","content":[{"text":"More"}]}),
            ),
        ),
        codex_event(
            7,
            "event_msg",
            json!({"type":"task_complete","turn_id":"t2","error":{"message":"no"}}),
        ),
    ];
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    let path = home.path().join(format!(
        ".codex/sessions/2026/12/20/rollout-2026-12-20T10-00-00-{A}.jsonl.zst"
    ));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, zstd::encode_all(text.as_bytes(), 1).unwrap()).unwrap();
    let sink = run(home.path());
    assert_eq!(
        sink.turns(),
        [
            (
                "completed",
                "gpt-6.1-sol",
                [Some(2200), Some(1600), Some(100), Some(40)]
            ),
            ("failed", "gpt-6.1-sol", [None; 4]),
        ]
    );
    assert_eq!(sink.of("model_turn")[0].data["max_request_input"], 1200);
    assert_eq!(sink.texts("prompt"), ["Do X", "More"]);
    assert_eq!(sink.texts("answer"), ["Done"]);
    assert_eq!(sink.of("tool")[0].data["exit_code"], 1);
}

fn proto(fields: &[(u64, Value)]) -> Vec<u8> {
    fn number(mut n: u64, out: &mut Vec<u8>) {
        while n >= 0x80 {
            out.push(n as u8 | 0x80);
            n >>= 7;
        }
        out.push(n as u8);
    }
    let mut out = vec![];
    for (id, value) in fields {
        let bytes = match value {
            Value::Number(n) => {
                number(id << 3, &mut out);
                number(n.as_u64().unwrap(), &mut out);
                continue;
            }
            Value::String(text) => text.clone().into_bytes(),
            Value::Object(inner) => {
                let inner: Vec<_> = inner
                    .iter()
                    .map(|(k, v)| (k.parse().unwrap(), v.clone()))
                    .collect();
                proto(&inner)
            }
            _ => unreachable!(),
        };
        number(id << 3 | 2, &mut out);
        number(bytes.len() as u64, &mut out);
        out.extend(bytes);
    }
    out
}

#[test]
fn antigravity_joins_its_transcript_with_its_database() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join(".gemini/antigravity-cli");
    fs::create_dir_all(root.join("conversations")).unwrap();
    let database = |id: &str, parent: Option<&str>| {
        let db = Connection::open(root.join(format!("conversations/{id}.db"))).unwrap();
        db.execute_batch("CREATE TABLE steps(idx INTEGER PRIMARY KEY,step_type,status,metadata,step_payload); CREATE TABLE gen_metadata(idx INTEGER PRIMARY KEY,data,size); CREATE TABLE trajectory_metadata_blob(id,data);").unwrap();
        let mut blob = vec![(1, json!({"1":"file:///code/my%20app"}))];
        blob.extend(parent.map(|p| (5, json!(p))));
        db.execute(
            "INSERT INTO trajectory_metadata_blob VALUES('main',?)",
            [proto(&blob)],
        )
        .unwrap();
        let request = |step: u64, input: u64| {
            proto(&[
                (
                    1,
                    json!({"4":{"2":input,"3":120,"5":16000,"9":40,"10":80},"19":"gemini-4-neon"}),
                ),
                (2, json!(step)),
            ])
        };
        db.execute(
            "INSERT INTO gen_metadata VALUES(0,?,1),(1,?,1)",
            [request(1, 3000), request(4, 10)],
        )
        .unwrap();
        let at = |s: u64| json!({"1":{"1":1_797_760_800 + s}});
        let step = |idx: i64, kind: i64, meta: Value, payload: Value| {
            let pack = |v: &Value| {
                proto(
                    &v.as_object()
                        .unwrap()
                        .iter()
                        .map(|(k, v)| (k.parse().unwrap(), v.clone()))
                        .collect::<Vec<_>>(),
                )
            };
            db.execute(
                "INSERT INTO steps VALUES(?,?,3,?,?)",
                rusqlite::params![idx, kind, pack(&meta), pack(&payload)],
            )
            .unwrap();
        };
        step(0, 14, at(0), json!({"19":{"2":"Stored prompt"}}));
        step(1, 15, at(1), json!({"20":{"1":"Stored answer"}}));
        let mut summary = at(2);
        summary["28"] = json!({"2":{"2":7,"3":3}});
        step(5, 23, summary, json!({}));
    };
    database(A, None);
    database(B, Some(A));
    let step = |index: i64, source: &str, kind: &str, status: &str, rest: Value| {
        let mut v = json!({"step_index":index,"source":source,"type":kind,"status":status,"created_at":format!("{AT}{index}Z")});
        v.as_object_mut()
            .unwrap()
            .extend(rest.as_object().unwrap().clone());
        v
    };
    let steps = [
        step(
            0,
            "USER_EXPLICIT",
            "USER_INPUT",
            "DONE",
            json!({"content":"<USER_REQUEST>\nDo X\n</USER_REQUEST>\n<ADDITIONAL_METADATA>noise</ADDITIONAL_METADATA>"}),
        ),
        step(
            1,
            "MODEL",
            "PLANNER_RESPONSE",
            "DONE",
            json!({"content":"Looking.","tool_calls":[{"name":"view_file","args":{"p":"a"}},{"name":"run_command","args":{}}]}),
        ),
        step(2, "MODEL", "VIEW_FILE", "DONE", json!({"content":"text"})),
        step(3, "MODEL", "GENERIC", "ERROR", json!({"content":"bad"})),
        step(
            4,
            "MODEL",
            "PLANNER_RESPONSE",
            "DONE",
            json!({"content":"Done."}),
        ),
    ];
    write(
        &root,
        &format!("brain/{A}/.system_generated/logs/transcript_full.jsonl"),
        &steps,
    );
    // The conversation itself is encrypted; only this log can be read.
    write(
        &root,
        &format!("brain/{C}/.system_generated/logs/transcript.jsonl"),
        &steps,
    );
    let sink = run(home.path());
    let turns = sink.turns();
    assert_eq!(
        turns[0],
        (
            "completed",
            "gemini-4-neon",
            [Some(35017), Some(32000), Some(243), Some(80)]
        )
    );
    assert_eq!(turns[1].0, "completed");
    assert_eq!(turns[2].2, [None; 4]);
    assert_eq!(sink.texts("prompt"), ["Do X", "Stored prompt", "Do X"]);
    assert_eq!(
        sink.texts("answer")[..3],
        ["Looking.", "Done.", "Stored answer"]
    );
    let tools: Vec<_> = sink
        .of("tool")
        .iter()
        .map(|t| str_at(&t.data, "status").to_string())
        .collect();
    assert_eq!(tools[..2], ["completed", "failed"]);
    assert_eq!(sink.of("agent").len(), 1);
    assert_eq!(sink.of("project")[0].data["name"], "my app");
}

#[test]
fn grok_joins_streamed_chunks() {
    let home = tempfile::tempdir().unwrap();
    let update = |ms: i64, update: Value| json!({"timestamp":1,"params":{"update":update,"_meta":{"agentTimestampMs":1_797_760_800_000i64 + ms}}});
    let chunk = |kind: &str, text: &str| json!({"sessionUpdate":kind,"content":{"type":"text","text":text}});
    let folder = format!(".grok/sessions/%2Fcode%2Fapp/{A}");
    write(
        home.path(),
        &format!("{folder}/summary.json"),
        &[json!({"info":{"id":A,"cwd":"/code/app"},"current_model_id":"grok-4.7"})],
    );
    let mut synthetic = chunk("user_message_chunk", "reminder");
    synthetic["_meta"] = json!({"syntheticPrompt":true});
    write(
        home.path(),
        &format!("{folder}/updates.jsonl"),
        &[
            update(0, chunk("user_message_chunk", "Do ")),
            update(1, chunk("user_message_chunk", "X")),
            update(2, synthetic),
            update(3, chunk("agent_thought_chunk", "hm")),
            update(4, chunk("agent_message_chunk", "Look")),
            update(5, chunk("agent_message_chunk", "ing")),
            update(
                6,
                json!({"sessionUpdate":"tool_call","toolCallId":"c1","title":"read_file","rawInput":{"p":"a"}}),
            ),
            update(
                7,
                json!({"sessionUpdate":"tool_call_update","toolCallId":"c1","status":"completed","content":[{"type":"content","content":{"type":"text","text":"ok"}}]}),
            ),
            update(8, chunk("agent_message_chunk", "Done")),
            update(
                9,
                json!({"sessionUpdate":"turn_completed","stop_reason":"end_turn","usage":{"inputTokens":1000,"cachedReadTokens":800,"outputTokens":50,"reasoningTokens":20}}),
            ),
        ],
    );
    let sink = run(home.path());
    assert_eq!(
        sink.turns(),
        [(
            "completed",
            "grok-4.7",
            [Some(1000), Some(800), Some(50), Some(20)]
        )]
    );
    assert_eq!(sink.texts("prompt"), ["Do X"]);
    assert_eq!(sink.texts("answer"), ["Looking", "Done"]);
    assert_eq!(sink.of("tool")[0].data["tool_name"], "read_file");
    assert_eq!(sink.of("tool")[0].data["status"], "completed");
}

#[test]
fn cursor_matches_prompts_to_runs() {
    let home = tempfile::tempdir().unwrap();
    let project = home.path().join(".cursor/projects/code-app");
    fs::create_dir_all(project.join("sdk-agent-store/h1")).unwrap();
    let db = Connection::open(project.join("sdk-agent-store/h1/index.db")).unwrap();
    db.execute_batch(&format!("CREATE TABLE agents(agent_id,workspace_ref,metadata_json); CREATE TABLE runs(run_id,agent_id,turn_number,status,model,usage_json,result,error_code,created_at,started_at,finished_at,cancelled_at);
        INSERT INTO agents VALUES('agent-1','/code/app','blobEncryptionKey');
        INSERT INTO runs VALUES('r1','agent-1',1,'FINISHED','grok-4.7','{{\"inputTokens\":1000,\"cacheReadTokens\":800,\"outputTokens\":50,\"reasoningTokens\":20}}',NULL,NULL,'{AT}0Z','{AT}0Z','{AT}4Z',NULL),
          ('r2','agent-1',2,'CANCELLED','grok-4.7',NULL,NULL,NULL,'{AT}5Z','{AT}5Z',NULL,'{AT}6Z');")).unwrap();
    drop(db);
    let line = |role: &str, blocks: Value| json!({"role":role,"message":{"content":blocks}});
    let user = |text: &str| {
        line(
            "user",
            json!([{"type":"text","text":format!("<timestamp>x</timestamp>\n<user_query>\n{text}\n</user_query>")}]),
        )
    };
    write(
        &project,
        "agent-transcripts/agent-1/agent-1.jsonl",
        &[
            user("One"),
            line(
                "assistant",
                json!([{"type":"text","text":"Looking"},{"type":"tool_use","name":"Read","input":{"p":"a"}}]),
            ),
            user("Two"),
        ],
    );
    let sink = run(home.path());
    assert_eq!(
        sink.turns(),
        [
            (
                "completed",
                "grok-4.7",
                [Some(1000), Some(800), Some(50), Some(20)]
            ),
            ("interrupted", "grok-4.7", [None; 4]),
        ]
    );
    assert_eq!(sink.texts("prompt"), ["One", "Two"]);
    assert_eq!(sink.of("tool").len(), 1);
    assert!(
        !sink
            .rows
            .iter()
            .any(|r| r.data.to_string().contains("blobEncryptionKey"))
    );
}

#[test]
fn muse_reads_grouped_records_and_sub_agents() {
    let home = tempfile::tempdir().unwrap();
    let event = |second: i64, event: Value| json!({"recorded_at":(1_797_760_800 + second) * 1_000_000,"payload_type":"runtime.session","payload":{"kind":"run","run_id":"r1","source_run_record_id":format!("s{second}"),"event":event}});
    let grouped = event(
        2,
        json!({"kind":"assistant_tool_calls_committed","tool_calls":[{"call_id":"c1","name":"read_file","args":"{\"p\":\"a\"}"}]}),
    );
    let folder = format!(".local/share/muse/sessions/2026/12/20/{A}");
    let lines = [
        json!({"recorded_at":1_797_760_800_000_000i64,"payload":{"kind":"metadata","record":{"workspace_root":"/code/app","model_id":"muse-wonder-1.0"}}}),
        event(
            0,
            json!({"kind":"started","prompt":"<runtime_info>x</runtime_info>Do X"}),
        ),
        event(1, json!({"kind":"user_prompt_display","prompt":"Do X"})),
        json!({"children":[{"record_json":grouped.to_string()}]}),
        event(
            3,
            json!({"kind":"tool_result_batch_committed","results":[{"tool_call_id":"c1","text":"ok"}]}),
        ),
        event(
            4,
            json!({"kind":"model_completed","model":"muse-wonder-1.0","usage":{"input_tokens":1000,"cache_read_tokens":800,"cache_write_tokens":0,"output_tokens":50,"reasoning_tokens":20}}),
        ),
        event(
            5,
            json!({"kind":"assistant_message_committed","text":"Done"}),
        ),
        event(6, json!({"kind":"terminal","terminal":"completed"})),
    ];
    write(home.path(), &format!("{folder}/session.jsonl"), &lines);
    let child: Vec<Value> = lines
        .iter()
        .map(|l| serde_json::from_str(&l.to_string().replace("r1", "r2")).unwrap())
        .collect();
    write(
        home.path(),
        &format!("{folder}/subagent/{B}/session.jsonl"),
        &child,
    );
    let sink = run(home.path());
    assert_eq!(
        sink.turns()[0],
        (
            "completed",
            "muse-wonder-1.0",
            [Some(1000), Some(800), Some(50), Some(20)]
        )
    );
    assert_eq!(sink.texts("prompt"), ["Do X", "Do X"]);
    assert_eq!(sink.of("tool")[0].data["status"], "completed");
    assert_eq!(sink.of("agent").len(), 1);
}

#[test]
fn pi_adds_cached_input() {
    let home = tempfile::tempdir().unwrap();
    let message = |id: &str, second: u8, message: Value| json!({"type":"message","id":id,"timestamp":format!("{AT}{second}Z"),"message":message});
    let usage = json!({"input":200,"cacheRead":800,"cacheWrite":0,"output":50,"reasoning":20});
    write(
        home.path(),
        &format!(".pi/agent/sessions/--code-app--/2026_{A}.jsonl"),
        &[
            json!({"type":"session","version":3,"id":A,"timestamp":format!("{AT}0Z"),"cwd":"/code/app"}),
            message(
                "a",
                1,
                json!({"role":"user","content":[{"type":"text","text":"Do X"}]}),
            ),
            message(
                "b",
                2,
                json!({"role":"assistant","model":"m","stopReason":"toolUse","usage":usage,"content":[{"type":"toolCall","id":"c1","name":"read","arguments":{"p":"a"}}]}),
            ),
            message(
                "c",
                3,
                json!({"role":"toolResult","toolCallId":"c1","isError":true,"content":[{"type":"text","text":"no"}]}),
            ),
            message(
                "d",
                4,
                json!({"role":"assistant","model":"m","stopReason":"stop","usage":usage,"content":[{"type":"text","text":"Done"}]}),
            ),
        ],
    );
    let sink = run(home.path());
    assert_eq!(
        sink.turns(),
        [(
            "completed",
            "m",
            [Some(2000), Some(1600), Some(100), Some(40)]
        )]
    );
    assert_eq!(sink.of("tool")[0].data["status"], "failed");
}

#[test]
fn gemini_and_qwen_count_thinking_once() {
    let home = tempfile::tempdir().unwrap();
    let messages = json!([
        {"id":"1","timestamp":format!("{AT}1Z"),"type":"user","content":[{"text":"Do X"}]},
        {"id":"2","timestamp":format!("{AT}2Z"),"type":"gemini","model":"gemini-2.5-pro","content":"Done","toolCalls":[],"tokens":{"input":100,"output":10,"cached":40,"thoughts":5,"tool":0,"total":115}},
    ]);
    write(
        home.path(),
        ".gemini/tmp/p/chats/session-1.json",
        &[json!({"sessionId":A,"startTime":format!("{AT}0Z"),"messages":messages})],
    );
    fs::write(home.path().join(".gemini/tmp/p/.project_root"), "/code/app").unwrap();
    // What the editor extension leaves behind, and the newer line format.
    write(
        home.path(),
        ".gemini/tmp/p/chats/session-2.jsonl",
        &[
            json!({"sessionId":B,"startTime":"x"}),
            json!({"id":"1","type":"user","timestamp":format!("{AT}0Z"),"content":"<session_context>"}),
        ],
    );
    write(
        home.path(),
        ".gemini/tmp/p/chats/session-3.jsonl",
        &[
            json!({"sessionId":C}),
            messages[0].clone(),
            messages[1].clone(),
            messages[1].clone(),
        ],
    );
    let qwen = |uuid: &str, second: u8, rest: Value| {
        let mut v = json!({"uuid":uuid,"sessionId":A,"cwd":"/code/app","version":"1","timestamp":format!("{AT}{second}Z")});
        v.as_object_mut()
            .unwrap()
            .extend(rest.as_object().unwrap().clone());
        v
    };
    let meta = json!({"promptTokenCount":100,"candidatesTokenCount":15,"cachedContentTokenCount":40,"thoughtsTokenCount":5,"totalTokenCount":115});
    write(
        home.path(),
        &format!(".qwen/projects/-code-app/chats/{A}.jsonl"),
        &[
            qwen(
                "1",
                1,
                json!({"type":"user","message":{"parts":[{"text":"Do Y"}]}}),
            ),
            qwen(
                "2",
                2,
                json!({"type":"assistant","model":"qwen4-coder","usageMetadata":meta,"message":{"parts":[{"text":"hm","thought":true},{"functionCall":{"id":"c1","name":"read_file","args":{}}}]}}),
            ),
            qwen(
                "3",
                3,
                json!({"type":"tool_result","message":{"parts":[{"functionResponse":{"id":"c1","response":{"output":"ok"}}}]}}),
            ),
            qwen(
                "4",
                4,
                json!({"type":"assistant","model":"qwen4-coder","usageMetadata":meta,"message":{"parts":[{"text":"Done"}]}}),
            ),
        ],
    );
    let sink = run(home.path());
    let gemini = (
        "completed",
        "gemini-2.5-pro",
        [Some(100), Some(40), Some(15), Some(5)],
    );
    assert_eq!(
        sink.turns(),
        [
            gemini,
            gemini,
            (
                "completed",
                "qwen4-coder",
                [Some(200), Some(80), Some(30), Some(10)]
            )
        ]
    );
    assert_eq!(sink.texts("prompt"), ["Do X", "Do X", "Do Y"]);
    assert_eq!(sink.of("project").len(), 1);
}

#[test]
fn copilot_opencode_and_crush_are_read() {
    let home = tempfile::tempdir().unwrap();
    let event = |second: u8, kind: &str, data: Value| json!({"id":format!("e{second}"),"timestamp":format!("{AT}{second}Z"),"type":kind,"data":data});
    write(
        home.path(),
        &format!(".copilot/session-state/{A}/events.jsonl"),
        &[
            event(
                0,
                "session.start",
                json!({"copilotVersion":"1","selectedModel":"gpt-6","context":{"cwd":"/code/app"}}),
            ),
            event(1, "user.message", json!({"content":"Do X"})),
            event(
                2,
                "assistant.message",
                json!({"content":"","toolRequests":[{}]}),
            ),
            event(
                3,
                "tool.execution_start",
                json!({"toolCallId":"c1","toolName":"bash","arguments":{"command":"ls"}}),
            ),
            event(
                4,
                "tool.execution_complete",
                json!({"toolCallId":"c1","success":true,"result":{"content":"ok"}}),
            ),
            event(5, "assistant.message", json!({"content":"Done"})),
        ],
    );
    let share = home.path().join(".local/share");
    fs::create_dir_all(share.join("opencode")).unwrap();
    let db = Connection::open(share.join("opencode/opencode.db")).unwrap();
    let ms = 1_797_760_800_000i64;
    db.execute_batch("CREATE TABLE session(id,parent_id,directory,title,version); CREATE TABLE message(id,session_id,time_created,data); CREATE TABLE part(id,message_id,data); CREATE TABLE account(token);
        INSERT INTO session VALUES('ses1',NULL,'/code/app','T','1');").unwrap();
    let reply = json!({"role":"assistant","modelID":"m","finish":"stop","tokens":{"input":10,"output":5,"reasoning":2,"cache":{"read":3,"write":0}},"time":{"created":ms,"completed":ms + 2000}});
    db.execute(
        "INSERT INTO message VALUES('m1','ses1',?,?),('m2','ses1',?,?)",
        rusqlite::params![
            ms,
            json!({"role":"user"}).to_string(),
            ms + 1,
            reply.to_string()
        ],
    )
    .unwrap();
    db.execute("INSERT INTO part VALUES('p1','m1',?),('p2','m2',?),('p3','m2',?)", [
        json!({"type":"text","text":"Do Y"}).to_string(),
        json!({"type":"tool","tool":"bash","state":{"status":"completed","input":{},"output":"ok","time":{"start":ms,"end":ms + 5}}}).to_string(),
        json!({"type":"text","text":"Fine"}).to_string(),
    ]).unwrap();
    drop(db);
    let project = home.path().join("code/crush");
    fs::create_dir_all(project.join(".crush")).unwrap();
    write(
        home.path(),
        ".local/share/crush/projects.json",
        &[json!({"projects":[{"path":project,"data_dir":project.join(".crush")}]})],
    );
    let db = Connection::open(project.join(".crush/crush.db")).unwrap();
    db.execute_batch("CREATE TABLE sessions(id,parent_session_id,title); CREATE TABLE messages(id,session_id,role,parts,model,created_at,updated_at,finished_at);
        INSERT INTO sessions VALUES('c1',NULL,'T');").unwrap();
    db.execute("INSERT INTO messages VALUES('a','c1','user',?,NULL,1797760800,1797760800,NULL),('b','c1','assistant',?,'m2',1797760801,1797760802,1797760802)", [
        json!([{"type":"text","data":{"text":"Do Z"}}]).to_string(),
        json!([{"type":"text","data":{"text":"Yes"}},{"type":"finish","data":{"reason":"end_turn"}}]).to_string(),
    ]).unwrap();
    drop(db);
    let sink = run(home.path());
    assert_eq!(
        sink.turns(),
        [
            ("completed", "gpt-6", [None; 4]),
            ("completed", "m", [Some(13), Some(3), Some(7), Some(2)]),
            ("completed", "m2", [None; 4]),
        ]
    );
    assert_eq!(sink.texts("prompt"), ["Do X", "Do Y", "Do Z"]);
    assert_eq!(sink.texts("answer"), ["Done", "Fine", "Yes"]);
    assert_eq!(sink.of("tool").len(), 2);
}

#[test]
fn reading_changes_nothing_in_the_home_folder() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join(".local/share/opencode");
    fs::create_dir_all(&root).unwrap();
    let db = Connection::open(root.join("opencode.db")).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE session(id,parent_id,directory,title,version); CREATE TABLE message(id,session_id,time_created,data); CREATE TABLE part(id,message_id,data);").unwrap();
    drop(db);
    let list = || {
        let mut names: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let before = list();
    run(home.path());
    assert_eq!(list(), before);
}

#[test]
fn native_limits_do_not_leave_partial_secrets() {
    let home = tempfile::tempdir().unwrap();
    let mut lines = claude_turn(A, "cli");
    let prefix = "safe ".repeat((MAX_TEXT - 12) / 5);
    lines[4]["message"]["content"][0]["text"] =
        json!(format!("{prefix}sk-shortfragmentabcdefghijklmnop"));
    lines[3]["message"]["content"][0]["content"] = json!(format!(
        "{}-----BEGIN PRIVATE KEY-----\nprivatefragment\n{}\n-----END PRIVATE KEY-----",
        "safe ".repeat((MAX_TEXT - 100) / 5),
        "a".repeat(100)
    ));
    write(
        home.path(),
        &format!(".claude/projects/app/{A}.jsonl"),
        &lines,
    );
    let sink = run(home.path());
    for (kind, fragment) in [("answer", "sk-short"), ("tool", "privatefragment")] {
        let row = sink
            .of(kind)
            .into_iter()
            .find(|r| r.data["source_truncated"] == true)
            .unwrap();
        let content = str_at(&row.data, "content_redacted");
        assert!(content.contains("safe "));
        assert!(!content.contains(fragment), "{kind}");
    }
}

#[test]
fn long_text_is_bounded_and_marked() {
    let home = tempfile::tempdir().unwrap();
    let mut lines = claude_turn(A, "cli");
    lines[4]["message"]["content"][0]["text"] = json!("é".repeat(MAX_TEXT));
    write(
        home.path(),
        &format!(".claude/projects/app/{A}.jsonl"),
        &lines,
    );
    let sink = run(home.path());
    let long = sink
        .of("answer")
        .into_iter()
        .find(|a| a.data["source_truncated"] == true)
        .unwrap();
    assert!(str_at(&long.data, "content_redacted").len() <= MAX_TEXT);
}

#[test]
fn folders_that_ask_for_permission_are_not_touched() {
    let home = Path::new("/Users/someone");
    for folder in ["Desktop/app", "Documents", "Library/x"] {
        assert!(guarded(&home.join(folder), home));
    }
    assert!(guarded(Path::new("/Volumes/disk/app"), home));
    assert!(!guarded(&home.join("Code/app"), home));
}
