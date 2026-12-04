//! Dashboard API: generated request paths and query strings sent through an in-process axum router to the same
//! filter parsing (`Query<Filter>`), path routing and validation (`analytics::api_request`), dispatch
//! (`analytics::query`) and error mapping (`analytics::api_error`) the service uses, over a small synthetic store
//! (`fixture::build`). Every answer must be JSON with an expected status; a 500 is a failure.
//! A share of inputs calls `analytics::query` directly with filters a URL cannot express.
use crate::generate::{self, pick};
use crate::harness::{Component, Outcome};
use axum::{Router, routing::get};
use rand::{Rng, rngs::StdRng};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use t3ui_core::analytics::{self, Filter};
use t3ui_core::config::{Config, default_config};
use t3ui_core::storage::Store;
use tower::ServiceExt;

/// Every operation `analytics::query` dispatches, plus near misses.
const OPERATIONS: &[&str] = &[
    "overview",
    "usage/efficiency",
    "models",
    "activity/hourly",
    "usage/projects",
    "usage/machines",
    "usage/tools",
    "usage/tool-summary",
    "usage/tool-hours",
    "data-quality/fields",
    "data-quality",
    "storage",
    "quota/current",
    "quota/windows",
    "quota/notifications",
    "quota/live",
    "quota/resets",
    "quota/samples",
    "projects",
    "threads",
    "tool-calls",
    "agents",
    "model-turns",
    "search",
    "timeline",
    "cost/prices",
    "cost/coverage",
    "update",
    "",
    "/",
    "overview/",
    "usage",
    "quota/",
    "threads/",
    "Overview",
    "..",
    "%2e%2e/overview",
];
const RECORD_ROOTS: &[&str] = &["threads", "projects", "agents", "tool-calls", "model-turns"];
const KEYS: &[&str] = &[
    "limit",
    "offset",
    "cursor",
    "project",
    "model",
    "provider",
    "harness",
    "instance",
    "run_status",
    "since",
    "until",
    "q",
    "id",
    "include_content",
    "kind",
    "shape",
];
const KINDS: &[&str] = &[
    "prompt",
    "answer",
    "tool",
    "agent",
    "run",
    "thread",
    "project",
    "instance",
    "model_turn",
    "external_request",
    "",
    "PROMPT",
    "a_b",
];

type Shared = Arc<Mutex<Store>>;

/// The service's `/api/v1/{*path}` handler, built from the same core functions.
async fn api(
    axum::extract::State(s): axum::extract::State<Shared>,
    axum::extract::Path(path): axum::extract::Path<String>,
    query: Result<axum::extract::Query<Filter>, axum::extract::rejection::QueryRejection>,
) -> axum::response::Response {
    use axum::{
        http::{StatusCode, header},
        response::IntoResponse,
    };
    let answer = |(status, body): (u16, Value)| {
        (
            StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            axum::Json(body),
        )
            .into_response()
    };
    let f = match query {
        Ok(axum::extract::Query(f)) => f,
        Err(_) => {
            return answer(analytics::invalid_filters(
                "Unknown filter or invalid parameter value",
            ));
        }
    };
    let (name, f) = match analytics::api_request(&path, f) {
        Ok(request) => request,
        Err(refused) => return answer(refused),
    };
    let result = tokio::task::spawn_blocking(move || {
        let db = s
            .lock()
            .map_err(|_| anyhow::anyhow!("Database unavailable"))?
            .try_clone()?;
        let result = analytics::query(&db, &name, &f)?;
        Ok::<_, anyhow::Error>(serde_json::to_vec(&result)?)
    })
    .await;
    match result {
        Ok(Ok(bytes)) => ([(header::CONTENT_TYPE, "application/json")], bytes).into_response(),
        Ok(Err(error)) => answer(analytics::api_error(&error)),
        Err(_) => answer((500, json!({"error":{"code":"query_task_failed"}}))),
    }
}

pub struct Api {
    runtime: tokio::runtime::Runtime,
    router: Router,
    store: Shared,
    /// Real values from the store, so filters match rows and not only miss.
    ids: Vec<String>,
    projects: Vec<String>,
    models: Vec<String>,
    _work: PathBuf,
}

impl Api {
    fn config(dir: &Path) -> anyhow::Result<Config> {
        let mut c: Config = toml::from_str(&default_config(dir))?;
        c.storage.duckdb_path = dir.join("runtrace.duckdb").to_string_lossy().into();
        c.storage.archive_path = dir.join("archive").to_string_lossy().into();
        c.storage.purge_ledger_path = Some(dir.join("purges.jsonl").to_string_lossy().into());
        c.storage.memory_limit_mb = 512;
        c.storage.content_retention_days = 36_500;
        Ok(c)
    }

    /// The synthetic store is built once per output folder (writing it takes minutes on a busy machine) and every
    /// process starts from a fresh copy, so a restart in a long run costs seconds and no input sees another's writes.
    pub fn new(work: &Path) -> anyhow::Result<Self> {
        // Beside the component folders, so a fresh campaign (which archives those) keeps it.
        let template = work
            .parent()
            .and_then(Path::parent)
            .unwrap_or(work)
            .join("api-fixture-template");
        let done = template.join("complete");
        if !done.exists() {
            let _ = std::fs::remove_dir_all(&template);
            std::fs::create_dir_all(&template)?;
            let started = std::time::Instant::now();
            {
                let s = Store::open(&Self::config(&template)?)?;
                t3ui_core::fixture::build(&s, "local", "2026-11-01T12:00:00Z")?;
                s.enable_analytics()?;
                s.conn.execute_batch("CHECKPOINT")?;
            }
            std::fs::write(&done, format!("{:.1} s", started.elapsed().as_secs_f64()))?;
        }
        let dir = work.join(format!("api-store-{}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
        std::fs::create_dir_all(&dir)?;
        std::fs::copy(
            template.join("runtrace.duckdb"),
            dir.join("runtrace.duckdb"),
        )?;
        let s = Store::open(&Self::config(&dir)?)?;
        s.enable_analytics()?;
        let column = |sql: &str| -> anyhow::Result<Vec<String>> {
            let mut stmt = s.conn.prepare(sql)?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            Ok(rows.collect::<Result<_, _>>()?)
        };
        let ids = column(
            "SELECT source_id FROM records WHERE kind IN ('thread','project','agent','tool','model_turn') ORDER BY id LIMIT 200",
        )?;
        let projects =
            column("SELECT DISTINCT project_id FROM records WHERE project_id<>'' ORDER BY 1")?;
        let models =
            column("SELECT DISTINCT model FROM records WHERE model IS NOT NULL ORDER BY 1")?;
        let store = Arc::new(Mutex::new(s));
        let router = Router::new()
            .route("/api/v1/{*path}", get(api))
            .with_state(store.clone());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(4)
            .build()?;
        Ok(Self {
            runtime,
            router,
            store,
            ids,
            projects,
            models,
            _work: dir,
        })
    }

    fn filter_value(&self, rng: &mut StdRng, key: &str) -> String {
        if rng.gen_bool(0.15) {
            return generate::string(rng);
        }
        match key {
            "limit" | "offset" => pick(
                rng,
                &[
                    "0",
                    "1",
                    "2",
                    "50",
                    "100",
                    "500",
                    "501",
                    "20000",
                    "20001",
                    "1000000",
                    "1000001",
                    "4294967295",
                    "4294967296",
                    "-1",
                    "1.5",
                    "",
                    "abc",
                    "1e3",
                    "+5",
                    " 5",
                    "05",
                ],
            )
            .to_string(),
            "include_content" => {
                pick(rng, &["true", "false", "1", "0", "yes", "", "TRUE"]).to_string()
            }
            "cursor" => pick(rng, &["start", "", "bad", "0:abc"]).to_string(),
            "since" | "until" => generate::time(rng),
            "run_status" => pick(
                rng,
                &[
                    "running",
                    "completed",
                    "failed",
                    "cancelled",
                    "Running",
                    "done",
                    "",
                ],
            )
            .to_string(),
            "provider" => pick(
                rng,
                &[
                    "openai",
                    "anthropic",
                    "xai",
                    "meta",
                    "google",
                    "qwen",
                    "other",
                    "OpenAI",
                    "",
                    "a_b",
                ],
            )
            .to_string(),
            "harness" => pick(
                rng,
                &["codex", "claudeAgent", "grok", "gemini", "x-y_z", "", "a b"],
            )
            .to_string(),
            "shape" => pick(rng, &["lean", "full", ""]).to_string(),
            "kind" => pick(rng, KINDS).to_string(),
            "instance" => pick(rng, &["local", "fixture", "remote", ""]).to_string(),
            "project" => self
                .projects
                .get(rng.gen_range(0..self.projects.len().max(1)))
                .cloned()
                .unwrap_or_default(),
            "model" => self
                .models
                .get(rng.gen_range(0..self.models.len().max(1)))
                .cloned()
                .unwrap_or_default(),
            "id" => self
                .ids
                .get(rng.gen_range(0..self.ids.len().max(1)))
                .cloned()
                .unwrap_or_default(),
            "q" => {
                if rng.gen_bool(0.1) {
                    "q".repeat(rng.gen_range(490..520))
                } else {
                    generate::string(rng)
                }
            }
            _ => generate::string(rng),
        }
    }

    fn generate_http(&self, rng: &mut StdRng) -> String {
        let path = if rng.gen_bool(0.3) {
            let id = if rng.gen_bool(0.7) {
                self.ids
                    .get(rng.gen_range(0..self.ids.len().max(1)))
                    .cloned()
                    .unwrap_or_default()
            } else {
                generate::string(rng)
            };
            let tail = pick(
                rng,
                &["", "/timeline", "/tree", "/other", "/timeline/x", "/"],
            );
            format!(
                "{}/{}{tail}",
                pick(rng, RECORD_ROOTS),
                generate::percent_encode(&id)
            )
        } else {
            pick(rng, OPERATIONS).to_string()
        };
        let mut pairs = vec![];
        for _ in 0..rng.gen_range(0..6) {
            let key = if rng.gen_bool(0.93) {
                pick(rng, KEYS).to_string()
            } else {
                generate::string(rng)
            };
            let value = self.filter_value(rng, &key);
            let encoded = if rng.gen_bool(0.05) {
                // Raw text, which may not even be a valid URI; the request is then refused before the router.
                value
            } else {
                generate::percent_encode(&value)
            };
            pairs.push(format!("{}={encoded}", generate::percent_encode(&key)));
        }
        if rng.gen_bool(0.03) {
            pairs.push("limit".into());
        }
        let query = pairs.join("&");
        format!("http /api/v1/{path}?{query}")
    }

    fn generate_direct(&self, rng: &mut StdRng) -> String {
        let mut f = json!({});
        for _ in 0..rng.gen_range(0..6) {
            let key = *pick(rng, KEYS);
            let value = match key {
                "limit" | "offset" => json!(rng.gen_range(0..2_000_000u32)),
                "include_content" => json!(rng.gen_bool(0.5)),
                _ => json!(self.filter_value(rng, key)),
            };
            f[key] = value;
        }
        let name = if rng.gen_bool(0.1) {
            generate::string(rng)
        } else {
            pick(rng, OPERATIONS).to_string()
        };
        json!({"direct":name,"filter":f}).to_string()
    }

    fn http(&self, target: &str) -> Outcome {
        let request = match axum::http::Request::get(target).body(axum::body::Body::empty()) {
            Ok(r) => r,
            // Not a URI: an HTTP server refuses it before any Runtrace code runs.
            Err(_) => return Outcome::Rejected,
        };
        let router = self.router.clone();
        let response = self.runtime.block_on(async move {
            let response = router
                .oneshot(request)
                .await
                .expect("the router is infallible");
            let status = response.status().as_u16();
            let body = axum::body::to_bytes(response.into_body(), 64 * 1024 * 1024).await;
            (status, body)
        });
        let (status, body) = response;
        let Ok(body) = body else {
            return Outcome::Violation(format!("{status}: body unreadable or over 64 MiB"));
        };
        let parsed: Result<Value, _> = serde_json::from_slice(&body);
        let operation = target
            .trim_start_matches("/api/v1/")
            .split('?')
            .next()
            .unwrap_or("")
            .split('/')
            .next()
            .unwrap_or("")
            .to_string();
        match (status, parsed) {
            (200, Ok(_)) => Outcome::Accepted,
            (400 | 404, Ok(_)) => Outcome::Rejected,
            // The router itself answers a path it cannot decode with plain text, before Runtrace's handler.
            (400, Err(_)) => Outcome::Rejected,
            // No API route (an empty path after /api/v1/): the service's dashboard fallback answers it, not the API.
            (404, Err(_)) if operation.is_empty() => Outcome::Rejected,
            (503, Ok(_)) => Outcome::Rejected,
            (500, Ok(v)) => Outcome::Violation(format!(
                "500 {} on {operation}",
                v["error"]["code"].as_str().unwrap_or("?")
            )),
            (status, Ok(_)) => {
                Outcome::Violation(format!("unexpected status {status} on {operation}"))
            }
            (status, Err(_)) => {
                Outcome::Violation(format!("{status} body is not JSON on {operation}"))
            }
        }
    }

    fn direct(&self, input: &Value) -> Outcome {
        let Ok(f) = serde_json::from_value::<Filter>(input["filter"].clone()) else {
            return Outcome::Rejected;
        };
        let name = input["direct"].as_str().unwrap_or("");
        let db = self
            .store
            .lock()
            .unwrap()
            .try_clone()
            .expect("clone the store connection");
        let result = analytics::query(&db, name, &f);
        if f.validate().is_err() || (f.cursor.is_some() && !analytics::supports_cursor(name)) {
            // The service never dispatches such a filter; the dispatcher must still refuse it on its own.
            return match result {
                Ok(_) => Outcome::Violation(format!("{name} answered an invalid filter")),
                Err(_) => Outcome::Rejected,
            };
        }
        let Err(error) = result else {
            return Outcome::Accepted;
        };
        let (status, body) = analytics::api_error(&error);
        if status == 500 {
            return Outcome::Violation(format!(
                "direct 500 {} on {}",
                body["error"]["code"].as_str().unwrap_or("?"),
                name.split('/').next().unwrap_or("")
            ));
        }
        Outcome::Rejected
    }
}

impl Component for Api {
    fn name(&self) -> &'static str {
        "api"
    }
    fn extension(&self) -> &'static str {
        "txt"
    }
    fn mode(&self, input: &[u8]) -> &'static str {
        if input.starts_with(b"http ") {
            "http"
        } else {
            "direct"
        }
    }
    fn generate(&mut self, rng: &mut StdRng) -> Vec<u8> {
        if rng.gen_bool(0.75) {
            self.generate_http(rng).into_bytes()
        } else {
            self.generate_direct(rng).into_bytes()
        }
    }
    fn execute(&mut self, input: &[u8]) -> Outcome {
        let text = String::from_utf8_lossy(input);
        if let Some(target) = text.strip_prefix("http ") {
            self.http(target)
        } else {
            match serde_json::from_str::<Value>(&text) {
                Ok(v) => self.direct(&v),
                Err(_) => Outcome::Rejected,
            }
        }
    }
}
