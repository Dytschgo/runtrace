//! A background database job owns its connection until it stops.
use anyhow::Result;
use std::{
    sync::mpsc::{RecvTimeoutError, Sender, channel},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use t3ui_core::storage::Store;

pub(crate) fn error_detail(error: &anyhow::Error) -> String {
    let detail = format!("{error:#}");
    // DuckDB may append a data chunk to an index error.
    let summary = detail.split("\nChunk:").next().unwrap_or_default();
    t3ui_core::privacy::redact(summary)
        .0
        .chars()
        .take(1200)
        .collect()
}

pub(crate) struct Deadline {
    at: Instant,
    stop: Sender<()>,
    worker: Option<JoinHandle<()>>,
}

impl Deadline {
    pub fn new(store: &Store, operation: &'static str, duration: Duration) -> Result<Self> {
        let at = Instant::now() + duration;
        let interrupt = store.conn.interrupt_handle();
        let (stop, finished) = channel();
        let worker = thread::Builder::new()
            .name(format!("{operation}-deadline"))
            .spawn(move || {
                let notice = duration.min(Duration::from_secs(60));
                if finished.recv_timeout(notice) != Err(RecvTimeoutError::Timeout) {
                    return;
                }
                if notice < duration {
                    tracing::warn!(
                        operation,
                        elapsed_secs = notice.as_secs(),
                        "Background job is still running"
                    );
                    if finished.recv_timeout(at.saturating_duration_since(Instant::now()))
                        != Err(RecvTimeoutError::Timeout)
                    {
                        return;
                    }
                }
                tracing::warn!(
                    operation,
                    timeout_secs = duration.as_secs(),
                    "Background job exceeded its time limit"
                );
                loop {
                    interrupt.interrupt();
                    if finished.recv_timeout(Duration::from_millis(250))
                        != Err(RecvTimeoutError::Timeout)
                    {
                        break;
                    }
                }
            })?;
        Ok(Self {
            at,
            stop,
            worker: Some(worker),
        })
    }

    pub fn expired(&self) -> bool {
        Instant::now() >= self.at
    }

    pub fn check(&self) -> Result<()> {
        anyhow::ensure!(!self.expired(), "Background job exceeded its time limit");
        Ok(())
    }
}

impl Drop for Deadline {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupts_only_the_job_connection() {
        let dir = tempfile::tempdir().unwrap();
        let config = t3ui_core::config::Config::from_toml(
            &t3ui_core::config::default_config(dir.path()),
            &dir.path().join("config.toml"),
        )
        .unwrap();
        let store = Store::open(&config).unwrap();
        let other = store.try_clone().unwrap();
        let deadline = Deadline::new(&store, "deadline_test", Duration::from_millis(50)).unwrap();
        let result = store
            .conn
            .execute_batch("SELECT sum(sin(i::DOUBLE)) FROM range(1000000000000) t(i)");
        assert!(result.is_err());
        assert!(deadline.expired());
        drop(deadline);
        other.conn.execute_batch("SELECT 1").unwrap();
        store.conn.execute_batch("SELECT 1").unwrap();
    }
}
