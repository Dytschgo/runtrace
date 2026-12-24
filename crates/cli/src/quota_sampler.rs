//! Quota sampling must continue while an import or cold maintenance is busy.
use anyhow::Result;
use serde::Serialize;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use t3ui_core::{config::Config, storage::Store};

use crate::{job_deadline::Deadline, memory::Memory};

const REFRESH_LIMIT: Duration = Duration::from_secs(75);

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Disabled,
    Waiting,
    Running,
    Ready,
    Retrying,
}

#[derive(Serialize)]
pub struct Status {
    pub state: State,
    /// Completion of a sampling pass, not proof that every provider has a fresh
    /// reading. Provider timestamps and unavailable reasons remain in quota/live.
    pub last_successful_refresh_at: Option<String>,
    pub duration_ms: Option<u128>,
    pub error_category: Option<&'static str>,
    pub error: Option<String>,
    pub phase: Option<&'static str>,
    pub started_at: Option<String>,
    pub log_scan_budget_reached: bool,
    #[serde(skip)]
    started: Option<Instant>,
    pub poll_seconds: u64,
}

impl Status {
    pub fn to_json(&self) -> Value {
        let mut report = serde_json::json!(self);
        if let Some(started) = self.started {
            report["elapsed_ms"] = serde_json::json!(started.elapsed().as_millis());
        }
        report
    }
}

/// One serial sampling loop on connections independent of the import writer.
/// A fresh connection each cycle also discards a failed transaction or panic.
pub fn spawn<F>(
    config: Config,
    memory: Arc<Memory>,
    refresh: F,
) -> (Arc<Mutex<Status>>, Option<tokio::task::JoinHandle<()>>)
where
    F: Fn(&Config, &Store, &dyn Fn(&'static str)) -> Result<Value> + Send + Sync + 'static,
{
    let poll_seconds = config.source.poll_seconds.clamp(1, 60);
    let enabled = config.source.collect_on_serve;
    let status = Arc::new(Mutex::new(Status {
        state: if enabled {
            State::Waiting
        } else {
            State::Disabled
        },
        last_successful_refresh_at: None,
        duration_ms: None,
        error_category: None,
        error: None,
        phase: None,
        started_at: None,
        log_scan_budget_reached: false,
        started: None,
        poll_seconds,
    }));
    if !enabled {
        return (status, None);
    }
    let shared_status = status.clone();
    let refresh = Arc::new(refresh);
    let task = tokio::spawn(async move {
        loop {
            {
                let mut status = shared_status.lock().unwrap();
                status.state = State::Waiting;
                status.phase = None;
                status.started_at = None;
            }
            let refresh_config = config.clone();
            let refresh = refresh.clone();
            let memory = memory.clone();
            let status = shared_status.clone();
            let result = tokio::task::spawn_blocking(move || {
                memory.sample(|store, _, _| {
                    {
                        let mut current = status.lock().unwrap();
                        current.state = State::Running;
                        current.started = Some(Instant::now());
                        current.started_at = Some(t3ui_core::storage::now());
                        current.phase = Some("starting");
                    }
                    let deadline = Deadline::new(store, "quota_refresh", REFRESH_LIMIT)?;
                    let report = refresh(&refresh_config, store, &|phase| {
                        status.lock().unwrap().phase = Some(phase);
                    });
                    deadline.check()?;
                    report
                })
            })
            .await
            .unwrap_or_else(|error| Err(error.into()));
            {
                let mut current = shared_status.lock().unwrap();
                current.duration_ms = current.started.take().map(|at| at.elapsed().as_millis());
                match result {
                    Ok(report) => {
                        current.state = State::Ready;
                        current.last_successful_refresh_at = Some(t3ui_core::storage::now());
                        current.error_category = None;
                        current.error = None;
                        current.log_scan_budget_reached = report["log_scan_budget_reached"] == true;
                    }
                    Err(error) => {
                        current.state = State::Retrying;
                        current.error_category = Some(
                            if current
                                .duration_ms
                                .is_some_and(|ms| ms >= REFRESH_LIMIT.as_millis())
                            {
                                "quota_refresh_timeout"
                            } else {
                                "quota_refresh_failed"
                            },
                        );
                        let error = crate::job_deadline::error_detail(&error);
                        tracing::warn!(operation = "quota_refresh", phase = current.phase, duration_ms = current.duration_ms.map(|ms| ms as u64), %error);
                        current.error = Some(error);
                    }
                }
            }
            // No overlap or burst of missed ticks; failures retry within a minute.
            tokio::time::sleep(Duration::from_secs(poll_seconds)).await;
        }
    });
    (status, Some(task))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use t3ui_core::{analytics, quota_alerts, quota_sources, storage::clock};

    fn setup() -> (tempfile::TempDir, Config, Store) {
        let temp = tempfile::tempdir().unwrap();
        let config: Config = serde_json::from_value(json!({
            "server":{"host":"127.0.0.1","port":1},
            "dashboard":{"timezone":"UTC"},
            "storage":{"duckdb_path":temp.path().join("test.duckdb"),"archive_path":temp.path().join("archive"),"purge_ledger_path":temp.path().join("purges.jsonl"),"hot_retention_days":30,"content_retention_days":90,"zstd_level":3},
            "capture":{"default_policy":"redacted_only","store_stream_chunks":false},
            "source":{"instance_id":"neutral","display_name":"Neutral machine","sqlite_path":temp.path().join("absent.sqlite"),"poll_seconds":1,"collect_on_serve":true,"native":false},
            "quota":{"checks":false,"notifications":false},
            "update":{"check":false}
        })).unwrap();
        let store = Store::open(&config).unwrap();
        (temp, config, store)
    }

    async fn until(mut predicate: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(8), async {
            while !predicate() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("Sampling did not advance while import was blocked");
    }

    #[tokio::test]
    async fn readings_and_forecast_warning_advance_during_an_uncommitted_import() {
        let (temp, config, store) = setup();
        let writer = store.try_clone().unwrap();
        writer
            .conn
            .execute_batch("CREATE TABLE busy_import_probe(value INTEGER)")
            .unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let import = std::thread::spawn(move || {
            writer
                .conn
                .execute_batch("BEGIN; INSERT INTO busy_import_probe VALUES(1)")
                .unwrap();
            started_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(25));
            writer.conn.execute_batch("COMMIT").unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let home = temp.path().join("neutral-home");
        let cache = temp.path().join("caches");
        std::fs::create_dir_all(&cache).unwrap();
        let used = Arc::new(AtomicUsize::new(98));
        let amount = used.clone();
        let delivered = Arc::new(Mutex::new(Vec::new()));
        let sink = delivered.clone();
        let last_dispatched = Arc::new(AtomicUsize::new(0));
        let observed = last_dispatched.clone();
        let reset = (clock() + chrono::Duration::hours(1))
            .format("%Y-%m-%dT%H:%M:00Z")
            .to_string();
        let baseline = (clock() - chrono::Duration::minutes(31)).to_rfc3339();
        store.conn.execute(
            "INSERT INTO quota_samples VALUES ('neutral','five_hour',?,90,?,300,NULL,'fixture')",
            [&baseline, &reset],
        ).unwrap();
        let memory = Memory::new(&config, store.try_clone().unwrap());
        let (status, task) = spawn(config, memory, move |_, sample, _| {
            let now = clock();
            std::fs::write(cache.join("neutral.json"), json!({"driver":"synthetic","instanceId":"neutral","enabled":true,"usageLimits":{"checkedAt":now.to_rfc3339(),"windows":[{"id":"five_hour","usedPercent":amount.load(Ordering::SeqCst),"resetsAt":reset,"windowDurationMins":300}]}}).to_string())?;
            quota_sources::collect_from(sample, &home, Some(&cache))?;
            let readings = analytics::query(sample, "quota/current", &Default::default())?;
            let report = quota_alerts::dispatch(
                sample,
                true,
                clock().timestamp_millis(),
                readings["data"].as_array().unwrap(),
                |alert| {
                    sink.lock().unwrap().push(alert.limit_hit_at);
                    Ok(())
                },
            )?;
            if let Some(current) = readings["data"][0]["used_percentage"].as_f64() {
                observed.store(current as usize, Ordering::SeqCst);
            }
            Ok(report)
        });
        until(|| delivered.lock().unwrap().len() == 1).await;
        used.store(99, Ordering::SeqCst);
        until(|| last_dispatched.load(Ordering::SeqCst) == 99).await;
        assert!(
            !import.is_finished(),
            "Import completed before quota advanced"
        );
        let live: Value =
            serde_json::from_str(&store.setting(quota_sources::LIVE).unwrap()).unwrap();
        assert_eq!(
            live["harnesses"][0]["windows"][0]["used_percentage"].as_f64(),
            Some(99.0)
        );
        let live = analytics::query(&store, "quota/live", &Default::default()).unwrap();
        let forecast = &live["data"][0]["windows"][0]["forecast"];
        assert_eq!(forecast["current_used_percentage"], 99.0);
        assert_eq!(forecast["at_3h"]["used_percentage"], 100.0);
        assert!(forecast["limit_hit_at"].is_string());
        assert_eq!(delivered.lock().unwrap().len(), 1);
        assert!(status.lock().unwrap().last_successful_refresh_at.is_some());
        release_tx.send(()).unwrap();
        import.join().unwrap();
        task.unwrap().abort();
        assert_eq!(
            store
                .conn
                .query_row("SELECT count(*) FROM busy_import_probe", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn errors_and_panics_discard_transactions_and_retry() {
        let (_temp, config, store) = setup();
        let attempts = Arc::new(AtomicUsize::new(0));
        let calls = attempts.clone();
        let memory = Memory::new(&config, store.try_clone().unwrap());
        let (status, task) = spawn(config, memory, move |_, sample, _| {
            let attempt = calls.fetch_add(1, Ordering::SeqCst);
            sample.conn.execute_batch("BEGIN")?;
            sample.set("quota:test-uncommitted", "pending")?;
            if attempt == 0 {
                anyhow::bail!("Neutral refresh failure")
            }
            assert_ne!(attempt, 1, "Neutral refresh panic");
            sample.conn.execute_batch("ROLLBACK")?;
            Ok(json!({}))
        });
        until(|| status.lock().unwrap().last_successful_refresh_at.is_some()).await;
        task.unwrap().abort();
        assert!(attempts.load(Ordering::SeqCst) >= 3);
        assert!(store.setting("quota:test-uncommitted").is_none());
    }

    #[test]
    fn actual_server_samples_despite_import_failure_and_honors_notifications_off() {
        let (_temp, mut config, store) = setup();
        // Exercise a real source failure regardless of the test host's load.
        config.source.background.enabled = false;
        let port = std::env::var("RUNTRACE_TEST_SERVER_PORT")
            .map(|value| value.parse::<u16>().expect("fixture port"))
            .unwrap_or(0);
        let listener = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
        config.server.port = listener.local_addr().unwrap().port();
        drop(listener);
        let url = format!("http://127.0.0.1:{}/health/ready", config.server.port);
        let writer = store.try_clone().unwrap();
        // This runtime is dropped before the store/temp directory, including all
        // detached collector tasks. No test worker retains scratch file handles.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let server = tokio::spawn(crate::serve::serve_with_quota_refresh(
                config,
                writer,
                std::path::PathBuf::from("unused-test-config.toml"),
                |config, sample, _| {
                    sample.set(
                        quota_sources::LIVE,
                        &json!({"read_at":t3ui_core::storage::now(),"harnesses":[]}).to_string(),
                    )?;
                    crate::quota_notify::run(config, sample)
                },
            ));
            let deadline = Instant::now() + Duration::from_secs(8);
            loop {
                let url = url.clone();
                let response = tokio::task::spawn_blocking(move || -> Result<Value> {
                    Ok(ureq::get(&url).call()?.body_mut().read_json()?)
                })
                .await
                .unwrap();
                if let Ok(health) = response
                    && health["quota_sampler"]["last_successful_refresh_at"].is_string()
                    && health["collector"]["state"] == "retrying"
                {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "Server quota sampling waited for successful import"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let notification: Value =
                serde_json::from_str(&store.setting("quota:notifications").unwrap()).unwrap();
            assert_eq!(notification["state"], "disabled");
            assert!(store.setting(quota_sources::LIVE).is_some());
            server.abort();
            let _ = server.await;
        });
        drop(runtime);
    }
}
