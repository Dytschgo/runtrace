//! Coordinate the shared DuckDB budget with request and background lifetimes.
use anyhow::Result;
use serde::Serialize;
use std::{
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant, SystemTime},
};
use t3ui_core::{config::Config, storage::Store};
use tokio::sync::watch;

const ACTIVE_THREADS: u32 = 4;
const BACKGROUND_MB: u32 = 112;
const PARKED_MB: u32 = 32;

pub(crate) struct Memory {
    state: Mutex<State>,
    job_done: Condvar,
    quiet: Duration,
    active_mb: u32,
    activity: watch::Sender<Activity>,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Activity {
    pub idle: bool,
    pub wakes: u64,
}

struct State {
    control: Store,
    idle: bool,
    limit_mb: u32,
    requests: usize,
    jobs: usize,
    quiet_since: Instant,
    last_use: Option<SystemTime>,
}

#[derive(Serialize)]
pub(crate) struct Report {
    pub memory_mode: &'static str,
    pub last_use_at: Option<chrono::DateTime<chrono::Utc>>,
    pub duckdb_memory_limit_mb: u32,
}

/// A request worker can outlive its HTTP client. Keep its lease in the worker
/// so a disconnect does not make an in-flight query look idle.
pub(crate) type RequestUse = Arc<RequestLease>;

pub(crate) struct RequestLease(Arc<Memory>);

impl Drop for RequestLease {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        state.requests -= 1;
        state.quiet_since = Instant::now();
        state.last_use = Some(SystemTime::now());
    }
}

struct Background<'a>(&'a Memory);

impl Drop for Background<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        state.jobs -= 1;
        if state.idle && state.jobs == 0 {
            state.park(self.0.active_mb.min(BACKGROUND_MB));
        }
        self.0.job_done.notify_one();
    }
}

impl Memory {
    pub(crate) fn new(config: &Config, control: Store) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                control,
                idle: false,
                limit_mb: config.storage.memory_limit_mb,
                requests: 0,
                jobs: 0,
                quiet_since: Instant::now(),
                last_use: None,
            }),
            job_done: Condvar::new(),
            quiet: Duration::from_secs(u64::from(config.server.idle_release_minutes) * 60),
            active_mb: config.storage.memory_limit_mb,
            activity: watch::Sender::new(Activity::default()),
        })
    }

    pub(crate) fn connect(&self) -> Result<Store> {
        self.state.lock().unwrap().control.try_clone()
    }

    pub(crate) fn activity(&self) -> watch::Receiver<Activity> {
        self.activity.subscribe()
    }

    pub(crate) fn report(&self) -> Report {
        let state = self.state.lock().unwrap();
        Report {
            memory_mode: if state.idle { "idle" } else { "active" },
            last_use_at: state.last_use.map(Into::into),
            duckdb_memory_limit_mb: state.limit_mb,
        }
    }

    pub(crate) async fn request(self: &Arc<Self>) -> Result<RequestUse> {
        {
            let mut state = self.state.lock().unwrap();
            if !state.idle {
                return Ok(self.admit(&mut state));
            }
        }
        let memory = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut state = memory.state.lock().unwrap();
            if state.idle {
                state.limit(memory.active_mb)?;
                state.threads(ACTIVE_THREADS)?;
                state.idle = false;
                memory.activity.send_modify(|mode| {
                    mode.idle = false;
                    mode.wakes += 1;
                });
                memory.job_done.notify_all();
            }
            Ok(memory.admit(&mut state))
        })
        .await?
    }

    fn admit(self: &Arc<Self>, state: &mut State) -> RequestUse {
        state.requests += 1;
        state.last_use = Some(SystemTime::now());
        Arc::new(RequestLease(self.clone()))
    }

    /// Active jobs retain their independent connections. Idle jobs borrow one
    /// at a time and discard it on completion, failure or unwind. Waking only
    /// grows the budget, so a request needn't wait for an idle scan to finish.
    pub(crate) fn background<T>(
        &self,
        job: impl FnOnce(&Store, u32, bool) -> Result<T>,
    ) -> Result<T> {
        let mut state = self.state.lock().unwrap();
        while state.idle && state.jobs != 0 {
            state = self.job_done.wait(state).unwrap();
        }
        if state.idle
            && let Err(error) = state.limit(self.active_mb.min(BACKGROUND_MB))
        {
            // Keep sampling and collecting when loaded index buffers prevent
            // DuckDB from accepting the smaller budget.
            tracing::warn!(operation = "idle_background_limit", limit_mb = state.limit_mb, %error);
        }
        let connection = state.control.try_clone();
        let limit = state.limit_mb;
        let idle = state.idle;
        state.jobs += 1;
        drop(state);
        let _job = Background(self);
        let store = connection?;
        job(&store, limit, idle)
    }

    pub(crate) fn monitor(self: &Arc<Self>, release: impl Fn() + Send + Sync + 'static) {
        if self.quiet.is_zero() {
            return;
        }
        let memory = Arc::downgrade(self);
        let release = Arc::new(release);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let Some(memory) = memory.upgrade() else {
                    break;
                };
                if memory.due() {
                    let release = release.clone();
                    if let Err(error) = tokio::task::spawn_blocking(move || {
                        memory.release_if_quiet(|| release());
                    })
                    .await
                    {
                        tracing::error!(operation = "idle_release", %error);
                    }
                }
            }
        });
    }

    fn due(&self) -> bool {
        self.is_quiet(&self.state.lock().unwrap())
    }

    pub(crate) fn yield_for_idle(&self) -> bool {
        let state = self.state.lock().unwrap();
        self.past_quiet_period(&state)
    }

    fn is_quiet(&self, state: &State) -> bool {
        state.jobs == 0 && self.past_quiet_period(state)
    }

    fn past_quiet_period(&self, state: &State) -> bool {
        !self.quiet.is_zero()
            && !state.idle
            && state.requests == 0
            && state.quiet_since.elapsed() >= self.quiet
    }

    fn release_if_quiet(&self, release: impl FnOnce()) {
        let mut state = self.state.lock().unwrap();
        if !self.is_quiet(&state) {
            return;
        }
        release();
        state.control.conn.flush_prepared_statement_cache();
        if let Err(error) = state.threads(1) {
            tracing::warn!(operation = "idle_threads", %error);
        }
        state.idle = true;
        state.park(self.active_mb.min(BACKGROUND_MB));
        self.activity.send_modify(|mode| mode.idle = true);
    }
}

impl State {
    fn threads(&self, threads: u32) -> Result<()> {
        self.control
            .conn
            .execute_batch(&format!("SET threads={threads}"))?;
        Ok(())
    }

    fn limit(&mut self, mb: u32) -> Result<()> {
        if self.limit_mb != mb {
            self.control
                .conn
                .execute_batch(&format!("SET memory_limit='{mb}MB'"))?;
            self.limit_mb = mb;
        }
        Ok(())
    }

    fn park(&mut self, background_mb: u32) {
        self.control.analytics_revision().release_history();
        // DuckDB can evict most blocks and still refuse a lower limit when
        // loaded indexes remain pinned. Keep the smallest limit it accepts.
        for mb in [PARKED_MB, 64, background_mb] {
            if self.limit(mb.min(background_mb)).is_ok() {
                break;
            }
        }
        tracing::debug!(operation = "idle_release", limit_mb = self.limit_mb);
        release_heap();
    }
}

#[cfg(windows)]
fn release_heap() {
    use windows_sys::Win32::System::{
        Memory::{HeapOptimizeResources, HeapSetInformation},
        SystemServices::{
            HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION, HEAP_OPTIMIZE_RESOURCES_INFORMATION,
        },
    };
    let info = HEAP_OPTIMIZE_RESOURCES_INFORMATION {
        Version: HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION,
        Flags: 0,
    };
    // SAFETY: Null selects the process heaps. The info structure has the version and
    // size required by HeapOptimizeResources and stays alive through the call.
    unsafe {
        HeapSetInformation(
            std::ptr::null_mut(),
            HeapOptimizeResources,
            (&raw const info).cast(),
            std::mem::size_of_val(&info),
        );
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn release_heap() {
    unsafe extern "C" {
        fn malloc_trim(pad: usize) -> std::ffi::c_int;
    }
    // SAFETY: glibc's malloc_trim is thread-safe and accepts zero padding.
    unsafe { malloc_trim(0) };
}

#[cfg(target_os = "macos")]
fn release_heap() {
    unsafe extern "C" {
        fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
    }
    // SAFETY: A null zone applies to all registered zones. Zero asks for as much memory as possible.
    unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) };
}

#[cfg(not(any(
    windows,
    all(target_os = "linux", target_env = "gnu"),
    target_os = "macos"
)))]
fn release_heap() {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queries::Queries;
    use serde_json::{Value, json};

    fn setup(minutes: u32) -> (tempfile::TempDir, Arc<Memory>) {
        let temp = tempfile::tempdir().unwrap();
        let mut config = Config::from_toml(
            &t3ui_core::config::default_config(temp.path()),
            &temp.path().join("config.toml"),
        )
        .unwrap();
        config.storage.memory_limit_mb = 256;
        config.server.idle_release_minutes = minutes;
        let store = Store::open(&config).unwrap();
        let date = "2026-11-30T12:00:00Z";
        store
            .put(
                "local",
                "run",
                "run-1",
                "project",
                "thread",
                "run-1",
                date,
                date,
                "partial",
                date,
                json!({"status":"completed"}),
            )
            .unwrap();
        store.enable_analytics().unwrap();
        (temp, Memory::new(&config, store))
    }

    fn elapse(memory: &Memory) {
        memory.state.lock().unwrap().quiet_since -= Duration::from_secs(60);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_requests_restore_the_budget_and_read_the_same_data() {
        let (_temp, memory) = setup(1);
        let queries = Arc::new(Queries::new(memory.clone()).unwrap());
        let first_use = memory.request().await.unwrap();
        let read = |queries: Arc<Queries>, usage| async move {
            queries
                .get("overview".into(), Default::default(), usage)
                .await
                .unwrap()
        };
        let before = read(queries.clone(), first_use.clone()).await;
        let value: Value = serde_json::from_slice(&before).unwrap();
        assert!(
            value["data"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| { row["kind"] == "run" && row["count"] == 1 })
        );

        elapse(&memory);
        memory.release_if_quiet(|| panic!("A worker still holds a request lease"));
        assert_eq!(memory.report().memory_mode, "active");
        drop(first_use);
        elapse(&memory);
        memory.release_if_quiet(|| queries.release());
        let idle = memory.report();
        assert_eq!(idle.memory_mode, "idle");
        assert_eq!(idle.duckdb_memory_limit_mb, PARKED_MB);

        let barrier = Arc::new(tokio::sync::Barrier::new(8));
        let mut requests = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let (barrier, memory, queries) = (barrier.clone(), memory.clone(), queries.clone());
            requests.spawn(async move {
                barrier.wait().await;
                let usage = memory.request().await.unwrap();
                assert_eq!(memory.report().duckdb_memory_limit_mb, 256);
                read(queries, usage).await
            });
        }
        while let Some(result) = requests.join_next().await {
            assert_eq!(result.unwrap(), before);
        }
        let active = memory.report();
        assert_eq!(active.memory_mode, "active");
        assert!(active.last_use_at >= idle.last_use_at);
    }

    #[test]
    fn disabled_release_keeps_the_active_budget() {
        let (_temp, memory) = setup(0);
        elapse(&memory);
        memory.release_if_quiet(|| panic!("Idle release was disabled"));
        assert_eq!(memory.report().duckdb_memory_limit_mb, 256);
        assert_eq!(memory.report().last_use_at, None);
    }
}
