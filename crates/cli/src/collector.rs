//! What the background collector is doing, as one explicit state. Every change goes through `CollectorStatus::after`,
//! so the last good sync time survives failures and pauses, and the health report always names exactly one state.
//!
//! ```text
//! disabled                       (collect_on_serve = false; never changes)
//! starting ──round ok──▶ synced | partial | paused | deferred
//!    │                    ▲  │
//!    └──sync failed──▶ retrying ◀─┘ (sync failed, or the import task crashed: backoff doubles up to an hour)
//!                         │
//!                         └──no connection left to retry with──▶ failed (final)
//! ```
use anyhow::Context;
use serde::Serialize;
use serde_json::{Value, json};
use std::time::Duration;
use t3ui_core::{cold, config::Config, importer, native_import, storage::Store};
use tokio::{sync::watch, time::Instant};

use crate::{host_load::DeferReason, job_deadline::Deadline, memory::Activity};

pub enum Round {
    Finished(Value),
    Deferred(DeferReason),
}

pub fn run_round(
    config: &Config,
    writer: &Store,
    snapshot: &mut importer::CollectorSnapshot,
    idle: bool,
    mut busy: impl FnMut() -> Option<DeferReason>,
    source_ready: impl FnOnce(&Value),
) -> anyhow::Result<Round> {
    let mut reason = None;
    let source_secs = if idle && snapshot.caught_up() {
        180
    } else {
        3600
    };
    let deadline = Deadline::new(writer, "collect_source", Duration::from_secs(source_secs))?;
    let report = snapshot.collect_while(config, writer, idle, || {
        reason = busy();
        !deadline.expired() && reason.is_none()
    });
    deadline.check()?;
    drop(deadline);
    if let Some(reason) = reason {
        return report.map(|_| Round::Deferred(reason));
    }
    let mut report = report.context("Read and persist the T3 source")?;
    if report["paused"] != true {
        let deadline = Deadline::new(writer, "collect_native", Duration::from_secs(3600))?;
        let native = native_import::collect(config, writer, || {
            reason = busy();
            !deadline.expired() && reason.is_none()
        });
        deadline.check()?;
        drop(deadline);
        // Without T3 these files are the whole source, so a failure is the round's failure.
        report["native"] = match native {
            Err(error) if report["t3"] != "absent" => {
                let error_category = importer::error_category(&error);
                let detail = crate::job_deadline::error_detail(&error);
                tracing::warn!(operation = "collect_native", error_category, error = %detail);
                json!({"state":"failed","error_category":error_category,"error":detail})
            }
            native => native.context("Read the coding CLIs' own history")?,
        };
        if let Some(reason) = reason {
            return Ok(Round::Deferred(reason));
        }
    }
    source_ready(&report);
    let maintenance = match busy() {
        Some(reason) => Ok(json!({"state":"deferred","defer_reason":reason})),
        None => (|| {
            let deadline = Deadline::new(writer, "archive_maintenance", Duration::from_secs(300))?;
            let status = cold::maintain_due(config, writer);
            deadline.check()?;
            status
        })(),
    };
    report["storage_maintenance"] = maintenance_report(maintenance);
    Ok(Round::Finished(report))
}

fn maintenance_report(outcome: anyhow::Result<Value>) -> Value {
    outcome.unwrap_or_else(|error| {
        let error_category = importer::error_category(&error);
        let detail = crate::job_deadline::error_detail(&error);
        tracing::warn!(operation = "archive_maintenance", error_category, error = %detail);
        json!({"state":"failed","error_category":error_category,"error":detail})
    })
}

/// Wait from the last finished round. A new wake schedules catch-up ahead of
/// the next regular active poll and gives the first requests time to start.
pub(crate) async fn wait_for_poll(
    activity: &mut watch::Receiver<Activity>,
    seen_wakes: &mut u64,
    active_delay: u64,
    idle_delay: u32,
) -> bool {
    let finished = Instant::now();
    loop {
        let mode = *activity.borrow_and_update();
        let woke = std::mem::replace(seen_wakes, mode.wakes) != mode.wakes;
        if woke && !mode.idle {
            tokio::time::sleep(Duration::from_millis(500)).await;
            return true;
        }
        let delay = if mode.idle {
            u64::from(idle_delay)
        } else {
            active_delay
        };
        tokio::select! {
            _ = tokio::time::sleep_until(finished + Duration::from_secs(delay)) => return false,
            changed = activity.changed() => if changed.is_err() { return false; },
        }
    }
}

#[cfg(windows)]
pub(crate) fn at_priority<T>(idle: bool, run: impl FnOnce() -> T) -> T {
    use windows_sys::Win32::{
        Foundation::HANDLE,
        System::Threading::{
            GetCurrentThread, GetThreadPriority, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        },
    };

    struct ResetPriority(HANDLE, i32);
    impl Drop for ResetPriority {
        fn drop(&mut self) {
            // SAFETY: This thread still owns the pseudo-handle and is returning to the Tokio pool.
            unsafe { SetThreadPriority(self.0, self.1) };
        }
    }
    let _restore = if idle {
        // SAFETY: The pseudo-handle identifies the blocking worker for this call.
        unsafe {
            let current = GetCurrentThread();
            let original = GetThreadPriority(current);
            // Win32 defines THREAD_PRIORITY_ERROR_RETURN as MAXLONG.
            if original == i32::MAX || SetThreadPriority(current, THREAD_PRIORITY_BELOW_NORMAL) == 0
            {
                None
            } else {
                Some(ResetPriority(current, original))
            }
        }
    } else {
        None
    };
    run()
}

#[cfg(not(windows))]
pub(crate) fn at_priority<T>(_idle: bool, run: impl FnOnce() -> T) -> T {
    run()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectorState {
    Disabled,
    Starting,
    Running,
    Synced,
    /// The sync finished, but some projects could not be read.
    Partial,
    /// Capture is paused by the user; nothing new is read.
    Paused,
    /// A scheduled pass waited for the PC to have room for collection.
    Deferred,
    Retrying,
    /// The collector cannot continue until the service restarts.
    Failed,
}

#[derive(Clone, Debug, Serialize)]
pub struct CollectorStatus {
    pub state: CollectorState,
    /// The last time a sync read the source completely or partly. Kept through failures and pauses, so the dashboard
    /// can say how old its data is exactly when capture is not working.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_successful_sync_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<&'static str>,
    #[serde(skip)]
    started: Option<std::time::Instant>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u128>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_category: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub defer_reason: Option<DeferReason>,
}

/// What happened in one round of the collector loop.
pub enum Event {
    Synced {
        report: Value,
        duration_ms: u128,
        at: String,
    },
    SyncFailed {
        error: anyhow::Error,
        retry_seconds: u64,
    },
    Deferred {
        reason: DeferReason,
        retry_seconds: u64,
    },
    TaskCrashed {
        retry_seconds: u64,
    },
    CannotContinue,
}

impl CollectorStatus {
    pub fn initial(collecting: bool) -> Self {
        Self {
            state: if collecting {
                CollectorState::Starting
            } else {
                CollectorState::Disabled
            },
            last_successful_sync_at: None,
            started_at: None,
            phase: None,
            started: None,
            duration_ms: None,
            report: None,
            error_category: None,
            error: None,
            retry_seconds: None,
            defer_reason: None,
        }
    }

    pub fn running(&mut self) {
        self.state = CollectorState::Running;
        self.started_at = Some(t3ui_core::storage::now());
        self.phase = Some("source_sync");
        self.started = Some(std::time::Instant::now());
        self.duration_ms = None;
        self.defer_reason = None;
        self.retry_seconds = None;
        self.error_category = None;
        self.error = None;
    }

    pub fn source_finished(&mut self, report: &Value) {
        self.phase = Some("archive_maintenance");
        if report["paused"] != true {
            self.last_successful_sync_at = Some(t3ui_core::storage::now());
        }
        self.report = Some(report.clone());
    }

    /// The state after an event. The last sync time survives incomplete rounds.
    pub fn after(&self, event: Event) -> Self {
        let carried = Self {
            last_successful_sync_at: self.last_successful_sync_at.clone(),
            ..Self::initial(true)
        };
        match event {
            Event::Synced {
                report,
                duration_ms,
                at,
            } => {
                let paused = report["paused"] == true;
                let state = if paused {
                    CollectorState::Paused
                } else if report["partial_sync"] == true {
                    CollectorState::Partial
                } else {
                    CollectorState::Synced
                };
                if state == CollectorState::Partial {
                    tracing::warn!(
                        operation = "collect",
                        completed_projects = report["projects_synced"].as_u64(),
                        discovered_projects = report["projects_discovered"].as_u64(),
                        "Collector finished with project errors"
                    );
                }
                Self {
                    state,
                    // A paused round read nothing, so the last sync time stays what it was.
                    last_successful_sync_at: if paused {
                        carried.last_successful_sync_at
                    } else {
                        Some(at)
                    },
                    duration_ms: Some(duration_ms),
                    report: Some(report),
                    ..carried
                }
            }
            Event::SyncFailed {
                error,
                retry_seconds,
            } => {
                let category = importer::error_category(&error);
                let detail = crate::job_deadline::error_detail(&error);
                tracing::warn!(
                    operation = "collect",
                    error_category = category,
                    error = %detail,
                    retry_seconds,
                    "Collector round failed"
                );
                Self {
                    state: CollectorState::Retrying,
                    error_category: Some(category),
                    error: Some(detail),
                    duration_ms: self.started.map(|at| at.elapsed().as_millis()),
                    retry_seconds: Some(retry_seconds),
                    ..carried
                }
            }
            Event::Deferred {
                reason,
                retry_seconds,
            } => Self {
                state: CollectorState::Deferred,
                defer_reason: Some(reason),
                retry_seconds: Some(retry_seconds),
                ..carried
            },
            Event::TaskCrashed { retry_seconds } => Self {
                state: CollectorState::Retrying,
                error_category: Some("collector_task_failed"),
                retry_seconds: Some(retry_seconds),
                ..carried
            },
            Event::CannotContinue => Self {
                state: CollectorState::Failed,
                error_category: Some("collector_task_failed"),
                ..carried
            },
        }
    }

    pub fn to_json(&self) -> Value {
        let mut report = serde_json::to_value(self).unwrap_or(Value::Null);
        if let Some(started) = self.started {
            report["elapsed_ms"] = json!(started.elapsed().as_millis());
        }
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn wake_schedules_catch_up_even_if_idle_and_active_updates_coalesce() {
        let (activity, mut subscribed) = watch::channel(Activity::default());
        activity.send_modify(|mode| mode.idle = true);
        activity.send_modify(|mode| {
            mode.idle = false;
            mode.wakes += 1;
        });
        let mut seen_wakes = 0;
        assert!(
            tokio::time::timeout(
                Duration::from_secs(3),
                wait_for_poll(&mut subscribed, &mut seen_wakes, 60, 900),
            )
            .await
            .unwrap()
        );
        assert_eq!(seen_wakes, 1);
    }

    fn synced(report: Value, at: &str) -> Event {
        Event::Synced {
            report,
            duration_ms: 5,
            at: at.into(),
        }
    }

    #[test]
    fn the_last_sync_time_survives_failures_and_pauses() {
        let s = CollectorStatus::initial(true);
        assert_eq!(s.state, CollectorState::Starting);
        let s = s.after(synced(json!({"changed": 3}), "2026-11-08T10:00:00Z"));
        assert_eq!(s.state, CollectorState::Synced);
        let s = s.after(Event::SyncFailed {
            error: anyhow::anyhow!("no such table: projection_projects"),
            retry_seconds: 120,
        });
        assert_eq!(s.to_json()["error_category"], "source_schema_mismatch");
        assert_eq!(
            (s.state, s.retry_seconds),
            (CollectorState::Retrying, Some(120))
        );
        assert_eq!(
            s.last_successful_sync_at.as_deref(),
            Some("2026-11-08T10:00:00Z")
        );
        assert!(
            s.report.is_none(),
            "a failed round has no report of its own"
        );
        let s = s.after(synced(json!({"paused": true}), "2026-11-08T11:00:00Z"));
        assert_eq!(s.state, CollectorState::Paused);
        assert_eq!(
            s.last_successful_sync_at.as_deref(),
            Some("2026-11-08T10:00:00Z"),
            "a paused round read nothing"
        );
        let s = s.after(synced(
            json!({"partial_sync": true}),
            "2026-11-08T12:00:00Z",
        ));
        assert_eq!(
            (s.state, s.last_successful_sync_at.as_deref()),
            (CollectorState::Partial, Some("2026-11-08T12:00:00Z"))
        );
        assert!(s.error_category.is_none());
    }

    #[test]
    fn a_crashed_task_retries_and_only_a_lost_connection_is_final() {
        let s = CollectorStatus::initial(true).after(Event::TaskCrashed { retry_seconds: 60 });
        assert_eq!(
            (s.state, s.error_category),
            (CollectorState::Retrying, Some("collector_task_failed"))
        );
        let s = s.after(Event::CannotContinue);
        assert_eq!(s.state, CollectorState::Failed);
    }

    #[test]
    fn a_busy_pc_keeps_the_last_sync_time_and_uses_the_normal_retry() {
        let last = "2026-11-08T10:00:00Z";
        let status = CollectorStatus::initial(true)
            .after(synced(json!({"changed": 3}), last))
            .after(Event::Deferred {
                reason: DeferReason::MemoryPressure,
                retry_seconds: 60,
            });
        assert_eq!(
            status.to_json(),
            json!({
                "state": "deferred",
                "last_successful_sync_at": last,
                "retry_seconds": 60,
                "defer_reason": "memory_pressure",
            })
        );
        let next = "2026-11-08T10:02:00Z";
        let resumed = status.after(synced(json!({"changed": 1}), next));
        assert_eq!(resumed.state, CollectorState::Synced);
        assert_eq!(resumed.last_successful_sync_at.as_deref(), Some(next));
        assert!(resumed.defer_reason.is_none());
    }

    #[test]
    fn admitted_collection_replaces_the_previous_pressure_state() {
        let mut status = CollectorStatus::initial(true).after(Event::Deferred {
            reason: DeferReason::MemoryPressure,
            retry_seconds: 60,
        });
        status.running();
        let health = status.to_json();
        assert_eq!(health["state"], "running");
        assert!(health["elapsed_ms"].is_number());
        assert!(health["defer_reason"].is_null());
    }

    #[test]
    fn archive_failure_keeps_the_completed_source_sync_visible() {
        let mut status = CollectorStatus::initial(true);
        status.running();
        let mut report = json!({"projects_synced":40,"changed":5});
        status.source_finished(&report);
        assert_eq!(status.to_json()["phase"], "archive_maintenance");
        assert!(status.to_json()["last_successful_sync_at"].is_string());
        report["storage_maintenance"] = maintenance_report(Err(anyhow::anyhow!(
            "Background job exceeded its time limit"
        )));
        let health = status
            .after(synced(report, "2026-11-08T12:00:00Z"))
            .to_json();
        assert_eq!(health["state"], "synced");
        assert_eq!(health["report"]["projects_synced"], 40);
        assert_eq!(
            health["report"]["storage_maintenance"]["error_category"],
            "background_job_timeout"
        );
    }

    #[test]
    fn the_report_keeps_the_shape_the_dashboard_reads() {
        let s = CollectorStatus::initial(false);
        assert_eq!(s.to_json(), json!({"state": "disabled"}));
        let s = CollectorStatus::initial(true)
            .after(synced(json!({"changed": 0}), "2026-11-08T10:00:00Z"));
        let j = s.to_json();
        assert_eq!(j["state"], "synced");
        assert_eq!(j["last_successful_sync_at"], "2026-11-08T10:00:00Z");
        assert_eq!(j["report"]["changed"], 0);
    }
}
