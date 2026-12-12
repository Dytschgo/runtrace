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
const BACKGROUND_MB: u32 = 256;
const PARKED_MB: u32 = 32;

pub(crate) struct Memory {
    state: Mutex<State>,
    job_done: Condvar,
    quiet: Duration,
    active_mb: u32,
    config: Config,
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
    disconnected: bool,
    idle_limit_error: Option<String>,
    requests: usize,
    jobs: usize,
    collecting: bool,
    quiet_since: Instant,
    last_use: Option<SystemTime>,
    wake_failed_at: Option<SystemTime>,
}

#[derive(Serialize)]
pub(crate) struct Report {
    pub wake_failed_at: Option<chrono::DateTime<chrono::Utc>>,
    pub memory_mode: &'static str,
    pub last_use_at: Option<chrono::DateTime<chrono::Utc>>,
    pub duckdb_memory_limit_mb: Option<u32>,
    pub duckdb_idle_limit_error: Option<String>,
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

struct Background<'a> {
    memory: &'a Memory,
    collector: bool,
}

#[derive(Clone, Copy)]
enum Job {
    Collector,
    Peer,
    Quota,
    Other,
}

impl Drop for Background<'_> {
    fn drop(&mut self) {
        let mut state = self.memory.state.lock().unwrap();
        state.jobs -= 1;
        if self.collector {
            state.collecting = false;
        }
        if state.idle && state.jobs == 0 {
            state.park(&self.memory.config, false);
        }
        self.memory.job_done.notify_all();
    }
}

impl Memory {
    pub(crate) fn new(config: &Config, control: Store) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                control,
                idle: false,
                limit_mb: config.storage.memory_limit_mb,
                disconnected: false,
                idle_limit_error: None,
                requests: 0,
                jobs: 0,
                collecting: false,
                quiet_since: Instant::now(),
                last_use: None,
                wake_failed_at: None,
            }),
            job_done: Condvar::new(),
            quiet: Duration::from_secs(u64::from(config.server.idle_release_minutes) * 60),
            active_mb: config.storage.memory_limit_mb,
            config: config.clone(),
            activity: watch::Sender::new(Activity::default()),
        })
    }

    pub(crate) fn connect(&self) -> Result<Store> {
        let state = self.state.lock().unwrap();
        anyhow::ensure!(!state.disconnected, "Database is parked between operations");
        state.control.try_clone()
    }

    pub(crate) fn activity(&self) -> watch::Receiver<Activity> {
        self.activity.subscribe()
    }

    pub(crate) fn report(&self) -> Report {
        let state = self.state.lock().unwrap();
        Report {
            memory_mode: if state.idle { "idle" } else { "active" },
            last_use_at: state.last_use.map(Into::into),
            wake_failed_at: state.wake_failed_at.map(Into::into),
            duckdb_memory_limit_mb: (!state.disconnected).then_some(state.limit_mb),
            duckdb_idle_limit_error: state.idle_limit_error.clone(),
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
                if let Err(error) = state.wake(&memory.config, ACTIVE_THREADS) {
                    state.wake_failed_at = Some(SystemTime::now());
                    return Err(error);
                }
                state.wake_failed_at = None;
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
        self.background_job(Job::Other, job)
    }

    pub(crate) fn sample<T>(&self, job: impl FnOnce(&Store, u32, bool) -> Result<T>) -> Result<T> {
        self.background_job(Job::Quota, job)
    }

    /// Peer commits can trigger a checkpoint, including while the dashboard is idle.
    pub(crate) fn sync_peer<T>(&self, job: impl FnOnce(&Store) -> Result<T>) -> Result<T> {
        self.background_job(Job::Peer, |store, _, _| job(store))
    }

    /// Collection needs the configured budget even when the dashboard is quiet.
    /// One sampler can share the writer's instance while collection is in flight.
    pub(crate) fn collect<T>(&self, job: impl FnOnce(&Store, u32, bool) -> Result<T>) -> Result<T> {
        self.background_job(Job::Collector, job)
    }

    fn background_job<T>(
        &self,
        kind: Job,
        job: impl FnOnce(&Store, u32, bool) -> Result<T>,
    ) -> Result<T> {
        let collector = matches!(kind, Job::Collector);
        let mut state = self.state.lock().unwrap();
        while state.idle && state.jobs > usize::from(matches!(kind, Job::Quota) && state.collecting)
        {
            state = self.job_done.wait(state).unwrap();
        }
        if state.idle && state.jobs == 0 {
            let (mb, threads) = match kind {
                Job::Collector => (self.active_mb, ACTIVE_THREADS),
                Job::Peer => (self.active_mb, 1),
                Job::Quota | Job::Other => (self.active_mb.min(BACKGROUND_MB), 1),
            };
            if state.disconnected {
                state.reconnect(&self.config, mb, threads)?;
            } else {
                state.limit(mb)?;
                state.threads(threads)?;
            }
        }
        let connection = state.control.try_clone()?;
        let limit = state.limit_mb;
        let idle = state.idle;
        state.jobs += 1;
        state.collecting |= collector;
        drop(state);
        let _job = Background {
            memory: self,
            collector,
        };
        // Close the worker connection before the lease parks the last instance.
        let store = connection;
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
        state.park(&self.config, true);
        self.activity.send_modify(|mode| mode.idle = true);
    }
}

impl State {
    fn reconnect(&mut self, config: &Config, mb: u32, threads: u32) -> Result<()> {
        self.control.reconnect_idle(config, mb, threads)?;
        self.disconnected = false;
        self.limit_mb = mb;
        Ok(())
    }

    fn wake(&mut self, config: &Config, threads: u32) -> Result<()> {
        let mb = config.storage.memory_limit_mb;
        if self.disconnected {
            return self.reconnect(config, mb, threads);
        }
        self.limit(mb)?;
        self.threads(threads)?;
        if self.wake_failed_at.is_some() {
            self.control.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM records LIMIT 1)",
                [],
                |r| r.get::<_, bool>(0),
            )?;
        }
        Ok(())
    }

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

    fn park(&mut self, config: &Config, entering_idle: bool) {
        self.control.analytics_revision().release_history();
        let file_backed = config.storage.duckdb_path != ":memory:";
        if entering_idle || !file_backed {
            let target = config.storage.memory_limit_mb.min(PARKED_MB);
            self.idle_limit_error = self.limit(target).err().map(|error| error.to_string());
            if let Some(error) = &self.idle_limit_error {
                tracing::warn!(operation = "idle_release", requested_mb = target, limit_mb = self.limit_mb, %error);
            }
        }
        // The buffer limit excludes native allocations that can stay resident
        // even after DuckDB accepts 32 MB. Checkpoint with the configured storage
        // budget: the smaller job budget can invalidate the database mid-checkpoint.
        if file_backed {
            let result = self
                .limit(config.storage.memory_limit_mb)
                .and_then(|_| self.control.disconnect_idle());
            match result {
                Ok(()) => self.disconnected = true,
                Err(error) => {
                    tracing::warn!(operation = "idle_disconnect", error = %crate::job_deadline::error_detail(&error))
                }
            }
        }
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
        setup_with_budget(minutes, 256)
    }

    fn setup_with_budget(minutes: u32, mb: u32) -> (tempfile::TempDir, Arc<Memory>) {
        let temp = tempfile::tempdir().unwrap();
        let mut config = Config::from_toml(
            &t3ui_core::config::default_config(temp.path()),
            &temp.path().join("config.toml"),
        )
        .unwrap();
        config.storage.memory_limit_mb = mb;
        config.server.idle_release_minutes = minutes;
        let store = Store::open_exclusive(&config).unwrap();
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

    #[tokio::test]
    async fn failed_wake_stays_unready_until_a_successful_read() {
        let (_temp, memory) = setup(1);
        elapse(&memory);
        memory.release_if_quiet(|| {});
        let db = std::path::Path::new(&memory.config.storage.duckdb_path);
        let saved = db.with_extension("saved");
        assert!(memory.report().wake_failed_at.is_none());
        std::fs::rename(db, &saved).unwrap();
        assert!(memory.request().await.is_err());
        let failure = memory.report().wake_failed_at.unwrap();
        assert!(!db.exists());
        std::fs::rename(&saved, db).unwrap();
        // A probe must neither wake storage nor mask the failure.
        assert_eq!(memory.report().wake_failed_at, Some(failure));
        assert!(memory.report().duckdb_memory_limit_mb.is_none());
        assert_eq!(memory.activity().borrow().wakes, 0);
        let lease = memory.request().await.unwrap();
        assert!(memory.report().wake_failed_at.is_none());
        assert_eq!(memory.activity().borrow().wakes, 1);
        drop(lease);
        elapse(&memory);
        memory.release_if_quiet(|| {});
        assert!(memory.report().duckdb_memory_limit_mb.is_none());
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
        assert_eq!(idle.duckdb_memory_limit_mb, None);
        assert_eq!(idle.duckdb_idle_limit_error, None);

        let barrier = Arc::new(tokio::sync::Barrier::new(8));
        let mut requests = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let (barrier, memory, queries) = (barrier.clone(), memory.clone(), queries.clone());
            requests.spawn(async move {
                barrier.wait().await;
                let usage = memory.request().await.unwrap();
                assert_eq!(memory.report().duckdb_memory_limit_mb, Some(256));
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

    #[tokio::test]
    async fn refused_idle_limit_is_reported_and_the_file_reopens_under_the_same_lease() {
        let (_temp, memory) = setup(1);
        let before = memory.connect().unwrap();
        before
            .conn
            .execute_batch(
                "SET threads=1; SET checkpoint_threshold='-1';
             CREATE TABLE index_pressure AS SELECT md5(i::VARCHAR)||md5((i+1)::VARCHAR)
               ||repeat('x',128) AS code FROM range(160000) t(i);
             CREATE INDEX index_pressure_code ON index_pressure(code)",
            )
            .unwrap();
        drop(before);

        elapse(&memory);
        memory.release_if_quiet(|| {});
        let health = serde_json::to_value(memory.report()).unwrap();
        assert_eq!(health["memory_mode"], "idle");
        assert!(health["duckdb_memory_limit_mb"].is_null());
        assert!(
            health["duckdb_idle_limit_error"]
                .as_str()
                .unwrap()
                .contains("could not free up enough memory")
        );
        assert!(
            Store::open(&memory.config).is_err(),
            "the parked service still owns the writer lease"
        );

        let usage = memory.request().await.unwrap();
        let reader = memory.connect().unwrap();
        let rows: i64 = reader
            .conn
            .query_row("SELECT count(*) FROM index_pressure", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 160000);
        assert_eq!(memory.report().duckdb_memory_limit_mb, Some(256));
        drop(reader);
        drop(usage);
    }

    #[tokio::test]
    async fn idle_job_checkpoints_with_the_configured_budget_before_parking() {
        let (_temp, memory) = setup(1);
        elapse(&memory);
        memory.release_if_quiet(|| {});
        assert!(memory.state.lock().unwrap().disconnected);

        memory
            .background(|store, _, idle| {
                assert!(idle);
                store.conn.execute_batch(
                    "SET checkpoint_threshold='-1';
                 CREATE TABLE checkpoint_pressure AS SELECT
                   md5(i::VARCHAR)||md5((i+1)::VARCHAR)||repeat('x',128) AS code
                 FROM range(64000) t(i);
                 CREATE INDEX checkpoint_pressure_code ON checkpoint_pressure(code)",
                )?;
                // Use a small job budget to put the checkpoint under pressure without a large fixture.
                memory.state.lock().unwrap().limit(22)?;
                Ok(())
            })
            .unwrap();

        assert!(memory.state.lock().unwrap().disconnected);
        let _request = memory.request().await.unwrap();
        let reader = memory.connect().unwrap();
        let rows: i64 = reader
            .conn
            .query_row("SELECT count(*) FROM checkpoint_pressure", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(rows, 64000);
    }

    #[test]
    fn idle_peer_writes_use_the_configured_budget_with_one_worker() {
        let (_temp, memory) = setup_with_budget(1, 512);
        let configured_limit: String = memory
            .connect()
            .unwrap()
            .conn
            .query_row("SELECT current_setting('memory_limit')", [], |row| {
                row.get(0)
            })
            .unwrap();
        elapse(&memory);
        memory.release_if_quiet(|| {});

        memory
            .sync_peer(|store| {
                let (limit, threads): (String, u32) = store.conn.query_row(
                    "SELECT current_setting('memory_limit'), current_setting('threads')",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                assert_eq!(limit, configured_limit);
                assert_eq!(threads, 1);
                Ok(())
            })
            .unwrap();

        assert_eq!(memory.report().duckdb_memory_limit_mb, None);
    }

    #[test]
    fn disabled_release_keeps_the_active_budget() {
        let (_temp, memory) = setup(0);
        elapse(&memory);
        memory.release_if_quiet(|| panic!("Idle release was disabled"));
        assert_eq!(memory.report().duckdb_memory_limit_mb, Some(256));
        assert_eq!(memory.report().last_use_at, None);
    }

    #[test]
    fn idle_quota_sampling_can_finish_while_collection_owns_the_writer() {
        let (_temp, memory) = setup(1);
        elapse(&memory);
        memory.release_if_quiet(|| {});
        std::thread::scope(|scope| {
            let (started, wait) = std::sync::mpsc::channel();
            let (sampled, finish) = std::sync::mpsc::channel();
            scope.spawn(|| {
                memory
                    .collect(move |_, limit, idle| {
                        assert!(idle);
                        assert_eq!(limit, 256);
                        started.send(()).unwrap();
                        finish.recv_timeout(Duration::from_secs(5)).unwrap();
                        Ok(())
                    })
                    .unwrap();
            });
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            memory
                .sample(|store, _, idle| {
                    assert!(idle);
                    store.conn.execute_batch("SELECT 1")?;
                    sampled.send(()).unwrap();
                    Ok(())
                })
                .unwrap();
        });
        assert_eq!(memory.report().duckdb_memory_limit_mb, None);
    }
}
