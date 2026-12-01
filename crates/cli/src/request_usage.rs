//! The collector kicks the request log writer after publishing a source round.
use anyhow::Result;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{SyncSender, sync_channel},
    },
    thread::{self, JoinHandle},
};
use t3ui_core::{
    config::Config,
    importer,
    session_logs::{self, RequestUsageProgress, RequestUsageState},
};

use crate::{job_deadline::Deadline, memory::Memory};

pub(crate) type Progress = Arc<Mutex<RequestUsageProgress>>;

pub(crate) struct Job {
    pub progress: Progress,
    pub wake: Option<SyncSender<()>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Job {
    pub fn start(config: &Config, memory: Arc<Memory>, writer: Arc<Mutex<()>>) -> Self {
        let enabled = config.source.collect_on_serve && config.capture.default_policy != "disabled";
        let mut job = Self {
            progress: Arc::new(Mutex::new(RequestUsageProgress {
                state: if enabled {
                    RequestUsageState::Pending
                } else {
                    RequestUsageState::Disabled
                },
                ..Default::default()
            })),
            wake: None,
            stop: Arc::new(AtomicBool::new(false)),
            worker: None,
        };
        if enabled && let Err(error) = job.launch(config, memory, writer) {
            job.progress.lock().unwrap().state = RequestUsageState::Failed;
            tracing::warn!(target: "runtrace", operation = "request_usage_start",
                error_category = importer::error_category(&error));
        }
        job
    }

    fn launch(
        &mut self,
        config: &Config,
        memory: Arc<Memory>,
        writer: Arc<Mutex<()>>,
    ) -> Result<()> {
        let (wake, requested) = sync_channel(1);
        let config = config.clone();
        let progress = self.progress.clone();
        let stop = self.stop.clone();
        let running = move || !stop.load(Ordering::Relaxed);
        self.worker = Some(thread::Builder::new().name("request-usage".into()).spawn(
            move || {
                session_logs::lower_request_usage_thread_priority();
                while requested.recv().is_ok() && running() {
                    let result = memory.background(|store, _, idle| {
                        let deadline = idle
                            .then(|| {
                                Deadline::new(
                                    store,
                                    "request_usage",
                                    std::time::Duration::from_secs(20),
                                )
                            })
                            .transpose()?;
                        let result = session_logs::scan_request_usage(
                            &config,
                            store,
                            &writer,
                            idle,
                            || {
                                running()
                                    && !deadline.as_ref().is_some_and(Deadline::expired)
                                    && (idle || !memory.yield_for_idle())
                            },
                            |update| {
                                let mut latest = progress.lock().unwrap();
                                if update.state == RequestUsageState::Paused
                                    && update.files_total == 0
                                {
                                    latest.state = update.state;
                                    latest.eta_seconds = None;
                                } else {
                                    *latest = update.clone();
                                }
                            },
                        );
                        if let Some(deadline) = deadline {
                            deadline.check()?;
                        }
                        result
                    });
                    if let Err(error) = result {
                        let mut latest = progress.lock().unwrap();
                        latest.state = RequestUsageState::Retrying;
                        latest.eta_seconds = None;
                        let category = importer::error_category(&error);
                        latest.error_category = Some(category);
                        tracing::warn!(target: "runtrace", operation = "request_usage",
                            error_category = category,
                            error = %crate::job_deadline::error_detail(&error));
                    }
                }
            },
        )?);
        self.wake = Some(wake);
        Ok(())
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(wake) = &self.wake {
            let _ = wake.try_send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
