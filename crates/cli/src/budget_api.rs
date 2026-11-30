use axum::{
    Extension, Json, Router,
    extract::{Query, State},
    http::StatusCode,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use t3ui_core::{
    budget::{Budget, Check, Finish, MAX_RECENT_DECISIONS, Policy, QuotaCache},
    config::Config,
};
use tokio::sync::{mpsc, oneshot};

use crate::memory::{Memory, RequestUse};

struct Ledger {
    budget: Mutex<Budget>,
    memory: Arc<Memory>,
}

impl Ledger {
    fn with<T>(&self, run: impl FnOnce(&mut Budget) -> anyhow::Result<T>) -> anyhow::Result<T> {
        let mut budget = self
            .budget
            .lock()
            .map_err(|_| anyhow::anyhow!("Budget lock unavailable"))?;
        budget.connect(|| self.memory.connect())?;
        run(&mut budget)
    }
}
type Reply = (StatusCode, Json<Value>);
type Admission = (Check, oneshot::Sender<Value>, RequestUse);

#[derive(Clone)]
struct Shared {
    ledger: Arc<Ledger>,
    checks: mpsc::Sender<Admission>,
}

pub fn routes(
    memory: Arc<Memory>,
    config: &Config,
    quota_cache: QuotaCache,
) -> anyhow::Result<(Router, impl Fn() + use<>)> {
    let mut budget = Budget::new(
        memory.connect()?,
        config.budget.clone(),
        config.source.instance_id.clone(),
    )?;
    if config.source.collect_on_serve {
        budget = budget.with_quota_cache(quota_cache);
    }
    let ledger = Arc::new(Ledger {
        budget: Mutex::new(budget),
        memory,
    });
    let (checks, receiver) = mpsc::channel(128);
    tokio::spawn(admissions(ledger.clone(), receiver));
    let idle_ledger = Arc::downgrade(&ledger);
    let router = Router::new()
        .route("/api/v1/budget", get(policy).put(set_policy))
        .route("/api/v1/budget/status", get(status))
        .route("/api/v1/budget/can-i-spend", post(check))
        .route("/api/v1/budget/report-spend", post(report))
        .route("/api/v1/budget/release", post(release))
        .with_state(Shared { ledger, checks });
    Ok((router, move || {
        if let Some(ledger) = idle_ledger.upgrade() {
            ledger
                .budget
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .release_caches();
        }
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusQuery {
    thread_id: Option<String>,
    session_id: Option<String>,
    limit: Option<usize>,
}

async fn status(
    State(state): State<Shared>,
    Extension(usage): Extension<RequestUse>,
    Query(query): Query<StatusQuery>,
) -> Reply {
    let limit = query.limit.unwrap_or(20);
    if limit > MAX_RECENT_DECISIONS {
        return invalid(format!("limit must be at most {MAX_RECENT_DECISIONS}"));
    }
    run(state.ledger, usage, move |budget| {
        budget.status(query.thread_id, query.session_id, limit)
    })
    .await
}

async fn policy(State(state): State<Shared>, Extension(usage): Extension<RequestUse>) -> Reply {
    run(state.ledger, usage, |budget| {
        Ok(serde_json::to_value(budget.policy()?)?)
    })
    .await
}

async fn set_policy(
    State(state): State<Shared>,
    Extension(usage): Extension<RequestUse>,
    Json(policy): Json<Policy>,
) -> Reply {
    if let Err(error) = policy.validate() {
        return invalid(error);
    }
    run(state.ledger, usage, |budget| {
        Ok(serde_json::to_value(budget.set_policy(policy)?)?)
    })
    .await
}

async fn check(
    State(state): State<Shared>,
    Extension(usage): Extension<RequestUse>,
    Json(request): Json<Check>,
) -> Reply {
    if let Err(error) = request.validate() {
        return invalid(error);
    }
    let (respond, result) = oneshot::channel();
    if state.checks.try_send((request, respond, usage)).is_err() {
        return unavailable();
    }
    match result.await {
        Ok(value) => (StatusCode::OK, Json(value)),
        Err(_) => unavailable(),
    }
}

async fn admissions(ledger: Arc<Ledger>, mut pending: mpsc::Receiver<Admission>) {
    while let Some(first) = pending.recv().await {
        let mut batch = vec![first];
        // Batch requests already reaching the queue without a timer tick.
        tokio::task::yield_now().await;
        while batch.len() < 32 {
            let Ok(next) = pending.try_recv() else { break };
            batch.push(next);
        }
        let (checks, replies): (Vec<_>, Vec<_>) = batch
            .into_iter()
            .map(|(check, reply, usage)| (check, (reply, usage)))
            .unzip();
        let ledger = ledger.clone();
        let result = tokio::task::spawn_blocking(move || {
            let decisions = ledger.with(|budget| budget.check_batch(checks))?;
            for ((reply, _usage), decision) in replies.into_iter().zip(decisions) {
                let _ = reply.send(decision);
            }
            Ok::<_, anyhow::Error>(())
        })
        .await;
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(operation = "budget_check", error = %error),
            Err(error) => tracing::warn!(operation = "budget_check", error = %error),
        }
    }
}

async fn report(
    State(state): State<Shared>,
    Extension(usage): Extension<RequestUse>,
    Json(request): Json<Finish>,
) -> Reply {
    if request.actual.is_none() {
        return invalid("Supply actual spend amounts");
    }
    finish(state.ledger, usage, request).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Release {
    reservation_id: String,
}

async fn release(
    State(state): State<Shared>,
    Extension(usage): Extension<RequestUse>,
    Json(request): Json<Release>,
) -> Reply {
    finish(
        state.ledger,
        usage,
        Finish {
            reservation_id: request.reservation_id,
            actual: None,
            record_id: None,
        },
    )
    .await
}

async fn finish(state: Arc<Ledger>, usage: RequestUse, request: Finish) -> Reply {
    if let Err(error) = request.validate() {
        return invalid(error);
    }
    let result = tokio::task::spawn_blocking(move || {
        let _usage = usage;
        state.with(|budget| budget.finish(request))
    })
    .await;
    match result {
        Ok(Ok(Some(value))) => (StatusCode::OK, Json(value)),
        Ok(Ok(None)) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error":{"code":"reservation_not_found"}})),
        ),
        Ok(Err(error)) if error.is::<t3ui_core::budget::InvalidSettlement>() => invalid(error),
        _ => unavailable(),
    }
}

fn invalid(error: impl std::fmt::Display) -> Reply {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error":{"code":"invalid_budget_request","message":error.to_string()}})),
    )
}

fn unavailable() -> Reply {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(
            json!({"allowed":false,"reason":"Budget data is unavailable.","error":{"code":"budget_unavailable"}}),
        ),
    )
}

async fn run(
    state: Arc<Ledger>,
    usage: RequestUse,
    f: impl FnOnce(&mut Budget) -> anyhow::Result<Value> + Send + 'static,
) -> Reply {
    let result = tokio::task::spawn_blocking(move || {
        let _usage = usage;
        state.with(f)
    })
    .await;
    match result {
        Ok(Ok(value)) => (StatusCode::OK, Json(value)),
        Ok(Err(error)) => {
            tracing::warn!(operation = "budget", error = %error);
            unavailable()
        }
        _ => unavailable(),
    }
}
