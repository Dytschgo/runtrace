//! HTTP service, background jobs and readiness.
use crate::{
    assets, budget_api, collector, host_load, hosts,
    memory::{Memory, RequestUse},
    peers, power_history, queries, quota_notify, quota_sampler, request_usage, update,
};
use anyhow::Result;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use t3ui_core::{
    analytics::{self, Filter},
    config::Config,
    storage::Store,
};

type Shared = Arc<queries::Queries>;
pub(crate) async fn serve(c: Config, s: Store, config_path: std::path::PathBuf) -> Result<()> {
    serve_with_quota_refresh(c, s, config_path, refresh_quota_with_phase).await
}

pub(crate) async fn serve_with_quota_refresh<F>(
    c: Config,
    s: Store,
    config_path: std::path::PathBuf,
    refresh: F,
) -> Result<()>
where
    F: Fn(&Config, &Store, &dyn Fn(&'static str)) -> Result<Value> + Send + Sync + 'static,
{
    use axum::{Router, routing::get};
    let addr = format!("{}:{}", c.server.host, c.server.port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    let memory = Memory::new(&c, s);
    // The collector's state lives in one typed value; see collector.rs for its states and transitions.
    let status = Arc::new(Mutex::new(collector::CollectorStatus::initial(
        c.source.collect_on_serve,
    )));
    let ready_status = status.clone();
    // The scanners parse and attribute on a separate connection. Only a
    // bounded publication batch shares the import writer's admission.
    let writer_admission = Arc::new(Mutex::new(()));
    let request_usage = request_usage::Job::start(&c, memory.clone(), writer_admission.clone());
    let request_usage_health = request_usage.progress.clone();
    let request_usage_api = request_usage.progress.clone();
    let collector_poll_seconds = c.source.poll_seconds;
    let idle_poll_seconds = c.source.idle_poll_seconds;
    let storage_identity = c.storage_identity()?;
    let budget_quota = t3ui_core::budget::QuotaCache::default();
    let quota_for_budget = budget_quota.clone();
    let (quota_status, _quota_task) =
        quota_sampler::spawn(c.clone(), memory.clone(), move |config, store, phase| {
            let report = refresh(config, store, phase)?;
            phase("budget_cache");
            quota_for_budget.refresh(store)?;
            Ok(report)
        });
    // Other computers: pulls from added peers, and the listener a hub reads this computer from.
    let agent_admission = writer_admission.clone();
    let agents = peers::Agents::new(&c, &config_path);
    let peer_status = peers::spawn_pulls(&c, memory.clone(), writer_admission.clone());
    let sync_health = {
        let peer_status = peer_status.clone();
        let sharing = c.sync.share.then(|| c.sync.listen.clone());
        let agents = agents.clone();
        move || json!({"sharing": sharing, "peers": &*peer_status.lock().unwrap(), "agents": agents.health()})
    };
    if c.sync.share {
        let share_config = c.clone();
        let share_memory = memory.clone();
        tokio::spawn(async move {
            if let Err(error) = peers::share(&share_config, share_memory).await {
                tracing::error!(target: "runtrace", operation = "sync_share", error = %error);
            }
        });
    }
    if c.source.collect_on_serve {
        let collect_memory = memory.clone();
        let collect_config = c.clone();
        let request_usage_wake = request_usage.wake.clone();
        tokio::spawn(async move {
            use collector::Event;
            let mut snapshot = t3ui_core::importer::CollectorSnapshot::default();
            let poll = collect_config.source.poll_seconds;
            let mut delay = poll.min(60);
            let mut activity = collect_memory.activity();
            let mut seen_wakes = activity.borrow().wakes;
            let mut catching_up = false;
            let mut pressure_since = None::<std::time::Instant>;
            let backoff = |d: u64| (d * 2).min(3600);
            loop {
                let mut config = collect_config.clone();
                let configured_mb = config.storage.memory_limit_mb;
                let mut host_limits = config.source.background.clone();
                let recovery_cap = pressure_since
                    .is_some_and(|at| at.elapsed().as_secs() >= 120)
                    .then_some(
                        configured_mb
                            .saturating_add(host_load::WORKING_HEADROOM_MB)
                            .max(2048),
                    );
                if catching_up {
                    // A request woke memory mode. Keep the CPU and RAM checks
                    // but allow this catch-up during keyboard or mouse use.
                    host_limits.idle_seconds = 0;
                }
                let started = std::time::Instant::now();
                let writer_admission = writer_admission.clone();
                let wake = request_usage_wake.clone();
                let round_memory = collect_memory.clone();
                let round_status = status.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let admission = host_load::busy(&host_limits, true, recovery_cap);
                    let result = if let Some(reason) = admission {
                        Ok(collector::Round::Deferred(reason))
                    } else {
                        round_memory.collect(|writer, limit, idle| {
                            config.storage.memory_limit_mb = limit;
                            let _permit = writer_admission
                                .lock()
                                .unwrap_or_else(|poison| poison.into_inner());
                            round_status.lock().unwrap().running();
                            collector::at_priority(idle, || {
                                collector::run_round(
                                    &config,
                                    writer,
                                    &mut snapshot,
                                    idle,
                                    || {
                                        // The admitted writer has already allocated its share.
                                        host_load::busy(
                                            &host_limits,
                                            false,
                                            Some(host_load::WORKING_HEADROOM_MB),
                                        )
                                    },
                                    |report| {
                                        round_status.lock().unwrap().source_finished(report);
                                        if let Some(wake) = wake {
                                            let _ = wake.try_send(());
                                        }
                                    },
                                )
                            })
                        })
                    };
                    (snapshot, result)
                })
                .await;
                let event = match result {
                    Ok((returned, report)) => {
                        snapshot = returned;
                        match report {
                            Ok(collector::Round::Finished(report)) => {
                                pressure_since = None;
                                delay = if snapshot.caught_up() {
                                    poll
                                } else {
                                    poll.min(60)
                                };
                                Event::Synced {
                                    report,
                                    duration_ms: started.elapsed().as_millis(),
                                    at: t3ui_core::storage::now(),
                                }
                            }
                            Ok(collector::Round::Deferred(reason)) => {
                                if reason == host_load::DeferReason::MemoryPressure {
                                    pressure_since.get_or_insert_with(std::time::Instant::now);
                                }
                                delay = poll.min(u64::from(idle_poll_seconds)).min(60);
                                Event::Deferred {
                                    reason,
                                    retry_seconds: delay,
                                }
                            }
                            // The wait is lengthened first, so the reported retry time is the one that follows.
                            Err(error) => {
                                delay = backoff(delay);
                                Event::SyncFailed {
                                    error,
                                    retry_seconds: delay,
                                }
                            }
                        }
                    }
                    Err(error) => {
                        tracing::error!(target: "runtrace", operation = "collect", error = %error, "The import task crashed; retrying with a fresh connection");
                        match collect_memory.background(|_, _, _| Ok(())) {
                            Ok(_) => {
                                snapshot = Default::default();
                                delay = backoff(delay);
                                Event::TaskCrashed {
                                    retry_seconds: delay,
                                }
                            }
                            Err(_) => {
                                let mut st = status.lock().unwrap();
                                *st = st.after(Event::CannotContinue);
                                break;
                            }
                        }
                    }
                };
                let idle_wait = match &event {
                    Event::Synced { report, .. }
                        if report["paused"] != true && report["partial_sync"] != true =>
                    {
                        idle_poll_seconds
                    }
                    _ => delay.try_into().unwrap_or(u32::MAX),
                };
                {
                    let mut st = status.lock().unwrap();
                    *st = st.after(event);
                }
                catching_up =
                    collector::wait_for_poll(&mut activity, &mut seen_wakes, delay, idle_wait)
                        .await;
            }
        });
    }
    // Whether a newer release exists, checked shortly after starting and then once a day. Nothing installs on its own.
    // The update side's state lives in one typed value; see update::UpdateStatus for its states and transitions.
    let update_status = Arc::new(Mutex::new(update::UpdateStatus::new(c.update.check)));
    if c.update.check {
        let status = update_status.clone();
        let cfg = c.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(20)).await;
            loop {
                let cfg2 = cfg.clone();
                let result = tokio::task::spawn_blocking(move || update::check(&cfg2)).await;
                // A failed check (offline, or GitHub unreachable) is tried again within the hour, not the next day.
                let result = result.unwrap_or_else(|e| Err(anyhow::anyhow!(e)));
                let ok = result.is_ok();
                status
                    .lock()
                    .unwrap()
                    .checked(result, t3ui_core::storage::now());
                let wait = if ok { 24 * 3600 } else { 3600 };
                tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
            }
        });
    }
    let read_status = update_status.clone();
    let report_config = c.clone();
    let apply_config = c.clone();
    let apply_path = config_path.clone();
    let port = c.server.port;
    let (budgets, release_budget) = budget_api::routes(memory.clone(), &c, budget_quota)?;
    let quota_actions = quota_notify::routes(memory.clone(), c.quota.clone());
    let queries = Arc::new(queries::Queries::new(memory.clone())?);
    let release_queries = Arc::downgrade(&queries);
    memory.monitor(move || {
        if let Some(queries) = release_queries.upgrade() {
            queries.release();
        }
        release_budget();
    });
    let ready_memory = memory.clone();
    let app = Router::new()
        .route(
            "/api/v1/update",
            get(move || {
                let status = read_status.clone();
                let cfg = report_config.clone();
                async move {
                    let mut report = status.lock().unwrap().report();
                    report["installation"] = update::installation_report(&cfg);
                    axum::Json(report)
                }
            }),
        )
        .route(
            "/api/v1/update/apply",
            axum::routing::post(move |headers: axum::http::HeaderMap| {
                let cfg = apply_config.clone();
                let path = apply_path.clone();
                let status = update_status.clone();
                async move {
                    use axum::http::StatusCode;
                    // Only this computer's own dashboard may ask. A web page elsewhere cannot set this header without the
                    // service agreeing to it first, and it never does, so a click on another site cannot start an update.
                    let header = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).unwrap_or("");
                    let local = |h: &str| [format!("127.0.0.1:{port}"), format!("localhost:{port}"), format!("[::1]:{port}")].iter().any(|x| h == x);
                    let origin_ok = header("origin").is_empty() || header("origin").strip_prefix("http://").is_some_and(local);
                    if header("x-runtrace-action") != "update" || !local(header("host")) || !origin_ok {
                        return (StatusCode::FORBIDDEN, axum::Json(json!({"error":{"code":"forbidden","message":"Updates can only be started from this computer's dashboard"}})));
                    }
                    // Held across the check and the start, so two requests cannot both start an updater.
                    let mut st = status.lock().unwrap();
                    match st.may_apply() {
                        Err(update::ApplyRefused::AlreadyRunning) => return (StatusCode::CONFLICT, axum::Json(json!({"error":{"code":"update_running","message":"An update is already running"}}))),
                        Err(update::ApplyRefused::NothingNewer) => return (StatusCode::CONFLICT, axum::Json(json!({"error":{"code":"no_update","message":"No newer version is known"}}))),
                        Ok(()) => {}
                    }
                    match update::spawn_apply(&cfg, &path) {
                        Ok((child, log)) => {
                            st.applying(child, log);
                            (StatusCode::ACCEPTED, axum::Json(json!({"started":true})))
                        }
                        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error":{"code":"update_failed","message":e.to_string()}}))),
                    }
                }
            }),
        )
        .route(
            "/health/live",
            get(|| async { axum::Json(json!({"status":"live"})) }),
        )
        .route(
            "/health/ready",
            get(move || {
                let status = ready_status.clone();
                let identity = storage_identity.clone();
                let quota_status = quota_status.clone();
                let request_usage = request_usage_health.clone();
                let sync = sync_health();
                let report = ready_memory.report();
                let poll_seconds = if report.memory_mode == "idle" {
                    u64::from(idle_poll_seconds)
                } else {
                    collector_poll_seconds
                };
                async move {
                    let body = json!({"ready":report.wake_failed_at.is_none(),"database_wake_failed_at":report.wake_failed_at,"version":update::VERSION,"pid":std::process::id(),"storage_identity":identity,"poll_seconds":poll_seconds,"collector":status.lock().unwrap().to_json(),"quota_sampler":quota_status.lock().unwrap().to_json(),"request_usage":&*request_usage.lock().unwrap(),"sync":sync,"memory_mode":report.memory_mode,"last_use_at":report.last_use_at,"duckdb_memory_limit_mb":report.duckdb_memory_limit_mb,"duckdb_idle_limit_error":report.duckdb_idle_limit_error});
                    #[cfg(feature = "update-test-fixtures")]
                    let (http, body) = update::test_faults::readiness(body).await;
                    #[cfg(not(feature = "update-test-fixtures"))]
                    let http = axum::http::StatusCode::OK;
                    let http = if report.wake_failed_at.is_some() {
                        axum::http::StatusCode::SERVICE_UNAVAILABLE
                    } else { http };
                    (http, axum::Json(body))
                }
            }),
        )
        .route("/api/v1/cost/progress", get(move || {
            let progress = request_usage_api.clone();
            async move { axum::Json(progress.lock().unwrap().clone()) }
        }))
        .route("/api/v1/mcp/activity", axum::routing::post(|| async { axum::http::StatusCode::NO_CONTENT }))
        .route("/api/v1/{*path}", get(api))
        .with_state(queries)
        .route("/sync/v1/push", peers::push_route(agents.clone(), memory.clone(), agent_admission).merge(peers::hello_route(agents.clone(), memory.clone())))
        .route("/sync/v1/mcp", peers::mcp_route(&c, agents))
        .merge(budgets)
        .merge(quota_actions)
        ;
    // The dashboard built into the program; a build without one serves the folder in the settings instead.
    let app = if assets::embedded() {
        app.fallback(assets::serve)
    } else {
        app.fallback_service(
            tower_http::services::ServeDir::new(&c.dashboard.assets_path)
                .precompressed_br()
                .precompressed_gzip()
                .not_found_service(tower_http::services::ServeFile::new(
                    std::path::Path::new(&c.dashboard.assets_path).join("index.html"),
                )),
        )
    };
    // API answers are compressed on the way out (the dashboard files already are, at build time, and pass through).
    // A fast level: most answers are small, and on loopback the time to compress matters more than the last few bytes.
    let app = app.layer(
        tower_http::compression::CompressionLayer::new()
            .quality(tower_http::CompressionLevel::Precise(4)),
    );
    let host_policy = Arc::new(hosts::HostPolicy::new(&c.server)?);
    let app = app.layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let policy = host_policy.clone();
            let memory = memory.clone();
            async move {
                use axum::response::IntoResponse;
                if let Err(code) = policy.check(request.headers()) {
                    return (
                        axum::http::StatusCode::FORBIDDEN,
                        axum::Json(json!({"error":{"code":code}})),
                    )
                        .into_response();
                }
                if matches!(
                    request.uri().path(),
                    "/health/live" | "/health/ready" | "/sync/v1/push" | "/sync/v1/mcp"
                ) {
                    return next.run(request).await;
                }
                let mut request = request;
                match memory.request().await {
                    Ok(usage) => {
                        request.extensions_mut().insert(usage.clone());
                        next.run(request).await
                    }
                    Err(error) => {
                        tracing::error!(operation = "memory_wake", %error);
                        if request.uri().path() == "/"
                            && request
                                .headers()
                                .get("accept")
                                .and_then(|v| v.to_str().ok())
                                .is_some_and(|v| v.contains("text/html"))
                        {
                            return (
                                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                                [(axum::http::header::CACHE_CONTROL, "no-store")],
                                axum::response::Html(include_str!("wake-failed.html")),
                            )
                                .into_response();
                        }
                        (
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            axum::Json(json!({"error":{"code":"database_unavailable"}})),
                        )
                            .into_response()
                    }
                }
            }
        },
    ));
    println!("Runtrace {} http://{addr}", update::VERSION);
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            #[cfg(unix)]
            {
                let mut term =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                        .expect("signal handler");
                tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = term.recv() => {} }
            }
            #[cfg(not(unix))]
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

pub(crate) fn refresh_quota(c: &Config, s: &Store) -> Result<Value> {
    refresh_quota_with_phase(c, s, &|_| {})
}

fn refresh_quota_with_phase(c: &Config, s: &Store, phase: &dyn Fn(&'static str)) -> Result<Value> {
    phase("power_history");
    power_history::refresh(s)?;
    let caches = t3ui_core::quota_sources::t3_caches(&c.source.sqlite_path);
    if c.quota.checks {
        phase("provider_checks");
        t3ui_core::quota_checks::run_due(s, caches.as_deref())?;
    }
    phase("local_readings");
    let mut report = t3ui_core::quota_sources::collect(s, caches.as_deref())?;
    phase("notifications");
    report["notifications"] = quota_notify::run(c, s)?;
    Ok(report)
}
async fn api(
    axum::extract::State(s): axum::extract::State<Shared>,
    axum::Extension(usage): axum::Extension<RequestUse>,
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
    match s.get(name, f, usage).await {
        Ok(bytes) => ([(header::CONTENT_TYPE, "application/json")], bytes).into_response(),
        Err(error) if error.is::<tokio::task::JoinError>() => {
            answer((500, json!({"error":{"code":"query_task_failed"}})))
        }
        Err(error) => answer(analytics::api_error(&error)),
    }
}
