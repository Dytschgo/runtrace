//! The loop every component runs in: one generated input at a time, each inside `catch_unwind`, watched by a thread
//! that ends the process when an input runs past its time limit or the process passes its memory ceiling. Every
//! failure is recorded under a signature with up to a few saved inputs, and the running totals are written to
//! `state.json` often enough that a restart loses at most a few seconds of accounting.
use rand::{SeedableRng, rngs::StdRng};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What one input did.
pub enum Outcome {
    /// The code accepted the input and answered.
    Accepted,
    /// The code refused the input with an error, which is graceful handling.
    Rejected,
    /// The code answered, but broke a property it promises. The text is the signature.
    Violation(String),
}

/// One component under test.
pub trait Component {
    fn name(&self) -> &'static str;
    /// The file extension of a saved input.
    fn extension(&self) -> &'static str;
    /// A new input, from this generator alone, so `(seed, index)` always gives the same input.
    fn generate(&mut self, rng: &mut StdRng) -> Vec<u8>;
    /// Runs one input. Panics are caught by the harness.
    fn execute(&mut self, input: &[u8]) -> Outcome;
    /// A short label for the kind of input, used to count executions per mode.
    fn mode(&self, input: &[u8]) -> &'static str;
}

pub struct Settings {
    pub out: PathBuf,
    /// The run ends this long after `started`, the process's start, so setup time counts against it.
    pub seconds: f64,
    pub started: Instant,
    pub seed: u64,
    pub timeout: Duration,
    pub memory_ceiling_mb: u64,
}

#[derive(Serialize, Deserialize, Default, Clone)]
pub struct Failure {
    pub signature: String,
    /// panic, timeout, memory or violation.
    pub kind: String,
    pub count: u64,
    pub first_at: String,
    pub last_at: String,
    pub saved_inputs: Vec<String>,
    /// For each saved input, the session seed and input index it came from, for `reproduce` when a failure needs the
    /// inputs before it (a store reused across inputs).
    #[serde(default)]
    pub origins: Vec<String>,
    /// Set by hand once a fix lands, so a later report can tell fixed from open. The soak never sets it.
    #[serde(default)]
    pub fixed: bool,
}

#[derive(Serialize, Deserialize, Default, Clone)]
pub struct State {
    pub component: String,
    pub executions: u64,
    pub accepted: u64,
    pub rejected: u64,
    pub failures_total: u64,
    pub executions_by_mode: BTreeMap<String, u64>,
    /// Seconds spent executing inputs of each mode.
    #[serde(default)]
    pub seconds_by_mode: BTreeMap<String, f64>,
    /// Seconds spent running inputs, summed over every process lifetime.
    pub run_seconds: f64,
    pub sessions: u64,
    pub started_at: String,
    pub updated_at: String,
    /// Seconds since the last failure (or since the first start), summed over lifetimes.
    pub clean_seconds: f64,
    pub longest_clean_seconds: f64,
    pub last_failure_at: Option<String>,
    pub peak_memory_mb: u64,
    pub failures: BTreeMap<String, Failure>,
    /// Seed and first index of the current session, so an input lost to an abort can be regenerated.
    pub session_seed: u64,
    pub session_first_index: u64,
    pub last_persisted_index: u64,
    /// An input that ran past the time limit, waiting for `confirm` to run it again in isolation.
    #[serde(default)]
    pub pending_timeout: Option<Pending>,
    /// Timed-out inputs that finished within the limit every time `confirm` ran them in isolation: slowed by a busy
    /// machine, not hung. Not failures; kept here with their replay times (the last 50).
    #[serde(default)]
    pub slow_under_load: Vec<Slow>,
    #[serde(default)]
    pub slow_under_load_total: u64,
}

#[derive(Serialize, Deserialize, Default, Clone)]
pub struct Pending {
    pub signature: String,
    pub input_file: String,
    pub index: u64,
    pub origin: String,
    pub at: String,
    /// What the input was doing when the limit passed, if the component says.
    pub phase: String,
}

#[derive(Serialize, Deserialize, Default, Clone)]
pub struct Slow {
    pub at: String,
    pub origin: String,
    pub phase: String,
    pub input_file: String,
    pub isolated_seconds: Vec<f64>,
}

const MAX_SAVED_PER_SIGNATURE: usize = 5;
const MAX_SIGNATURES: usize = 200;
const PERSIST_EVERY: Duration = Duration::from_secs(10);

/// Attempts `confirm` makes; every one must finish within the limit for a timeout to count as load, not a hang.
const CONFIRM_ATTEMPTS: usize = 3;
const MAX_SLOW_KEPT: usize = 50;

static PANICS: AtomicU64 = AtomicU64::new(0);
static PHASE: Mutex<String> = Mutex::new(String::new());

/// Names what the current input is doing, so a time-limit report says where it was.
pub fn phase(what: &str) {
    if let Ok(mut p) = PHASE.lock() {
        p.clear();
        p.push_str(what);
    }
}
fn current_phase() -> String {
    PHASE.lock().map(|p| p.clone()).unwrap_or_default()
}
static LAST_PANIC: Mutex<Option<String>> = Mutex::new(None);

/// A quiet panic hook: it keeps the message and location for the signature instead of printing every caught panic.
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "non-string panic".into());
        let location = info
            .location()
            .map(|l| format!("{}:{}", l.file().replace('\\', "/"), l.line()))
            .unwrap_or_default();
        PANICS.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut last) = LAST_PANIC.lock() {
            *last = Some(format!("{message} @ {location}"));
        }
    }));
}

/// Digits vary between occurrences of one bug (sizes, offsets), so they are folded out of a signature.
pub fn normalise(text: &str) -> String {
    let mut out = String::new();
    let mut in_digits = false;
    for c in text.chars().take(300) {
        if c.is_ascii_digit() {
            if !in_digits {
                out.push('N');
            }
            in_digits = true;
        } else {
            in_digits = false;
            out.push(c);
        }
    }
    out
}

fn short_hash(text: &str) -> String {
    use sha2::Digest;
    hex::encode(&sha2::Sha256::digest(text.as_bytes())[..6])
}

pub fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// The seed of input `index` in a session seeded `seed`.
pub fn input_rng(seed: u64, index: u64) -> StdRng {
    StdRng::seed_from_u64(seed ^ index.wrapping_mul(0x9E37_79B9_7F4A_7C15))
}

/// This process's committed memory in MiB (private bytes on Windows, resident on Linux).
pub fn process_memory_mb() -> u64 {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::ProcessStatus::{
            GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        // SAFETY: the counters struct is plain data, sized by `cb`, and the pseudo handle needs no closing.
        unsafe {
            let mut counters: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
            counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
            if GetProcessMemoryInfo(
                GetCurrentProcess(),
                &mut counters as *mut PROCESS_MEMORY_COUNTERS_EX as *mut PROCESS_MEMORY_COUNTERS,
                counters.cb,
            ) != 0
            {
                return (counters.PrivateUsage / (1024 * 1024)) as u64;
            }
            0
        }
    }
    #[cfg(not(windows))]
    {
        std::fs::read_to_string("/proc/self/statm")
            .ok()
            .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
            .map(|pages| pages * 4096 / (1024 * 1024))
            .unwrap_or(0)
    }
}

struct Current {
    started: Instant,
    input: Arc<Vec<u8>>,
    index: u64,
}

struct Shared {
    state: State,
    dir: PathBuf,
    extension: &'static str,
    /// Accounting for the time since the last persist.
    run_mark: Instant,
}

impl Shared {
    fn state_path(&self) -> PathBuf {
        self.dir.join("state.json")
    }
    /// Folds elapsed time into the totals and writes the state atomically (a temporary file, then a rename).
    fn persist(&mut self) {
        let elapsed = self.run_mark.elapsed().as_secs_f64();
        self.run_mark = Instant::now();
        self.state.run_seconds += elapsed;
        self.state.clean_seconds += elapsed;
        self.state.longest_clean_seconds = self
            .state
            .longest_clean_seconds
            .max(self.state.clean_seconds);
        self.state.updated_at = now();
        let tmp = self.dir.join("state.json.tmp");
        if let Ok(text) = serde_json::to_string_pretty(&self.state)
            && std::fs::write(&tmp, text).is_ok()
        {
            let _ = std::fs::rename(&tmp, self.state_path());
        }
    }
    fn record(&mut self, kind: &str, signature: &str, input: &[u8], index: u64) {
        // Fold the clean stretch up to this failure into the totals first.
        self.persist();
        self.state.failures_total += 1;
        self.state.clean_seconds = 0.0;
        self.state.last_failure_at = Some(now());
        let key = format!("{kind}:{}", normalise(signature));
        if !self.state.failures.contains_key(&key) && self.state.failures.len() >= MAX_SIGNATURES {
            // Bounded disk and state size: past this many distinct failures, only the count grows.
            let overflow = self
                .state
                .failures
                .entry("overflow:too-many-signatures".into())
                .or_default();
            overflow.count += 1;
            return;
        }
        let failure = self
            .state
            .failures
            .entry(key.clone())
            .or_insert_with(|| Failure {
                signature: signature.chars().take(2000).collect(),
                kind: kind.into(),
                first_at: now(),
                ..Default::default()
            });
        failure.count += 1;
        failure.last_at = now();
        if failure.saved_inputs.len() < MAX_SAVED_PER_SIGNATURE {
            let folder = self.dir.join("failures").join(short_hash(&key));
            let _ = std::fs::create_dir_all(&folder);
            let file = folder.join(format!(
                "input-{}.{}",
                failure.saved_inputs.len(),
                self.extension
            ));
            if std::fs::write(&file, input).is_ok() {
                let _ = std::fs::write(folder.join("signature.txt"), &key);
                failure
                    .saved_inputs
                    .push(file.to_string_lossy().replace('\\', "/"));
                failure
                    .origins
                    .push(format!("seed {} index {index}", self.state.session_seed));
            }
        }
        eprintln!("[{}] {} failure: {}", now(), kind, key);
        self.persist();
    }
}

/// Runs a component until its time is up. Returns the process exit code: 0 at the deadline; the watchdog exits the
/// process itself with 3 (time limit) or 4 (memory ceiling) after saving the input and the state.
pub fn run(component: &mut dyn Component, settings: &Settings) -> i32 {
    let dir = settings.out.join(component.name());
    std::fs::create_dir_all(&dir).expect("create the component's output folder");
    let mut state: State = std::fs::read_to_string(dir.join("state.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    if state.started_at.is_empty() {
        state.started_at = now();
    }
    state.component = component.name().into();
    state.sessions += 1;
    state.session_seed = settings.seed;
    let first_index = state.executions;
    state.session_first_index = first_index;
    let shared = Arc::new(Mutex::new(Shared {
        state,
        dir,
        extension: component.extension(),
        run_mark: Instant::now(),
    }));
    {
        let mut s = shared.lock().unwrap();
        // A timeout `confirm` never looked at counts as a failure, the cautious reading.
        if let Some(p) = s.state.pending_timeout.take() {
            let input = std::fs::read(&p.input_file).unwrap_or_default();
            let signature = if p.phase.is_empty() {
                p.signature.clone()
            } else {
                format!("{} ({})", p.signature, p.phase)
            };
            s.record("timeout", &signature, &input, p.index);
        }
        s.persist();
    }
    let current: Arc<Mutex<Option<Current>>> = Arc::new(Mutex::new(None));
    {
        let shared = shared.clone();
        let current = current.clone();
        let timeout = settings.timeout;
        let ceiling = settings.memory_ceiling_mb;
        let name = component.name();
        std::thread::Builder::new()
            .name("watchdog".into())
            .spawn(move || {
                let mut last_persist = Instant::now();
                loop {
                    std::thread::sleep(Duration::from_millis(200));
                    let memory = process_memory_mb();
                    let over_time = current.lock().ok().and_then(|c| {
                        c.as_ref()
                            .filter(|c| c.started.elapsed() > timeout)
                            .map(|c| (c.input.clone(), c.index))
                    });
                    let over_memory = (memory > ceiling)
                        .then(|| {
                            current
                                .lock()
                                .ok()
                                .and_then(|c| c.as_ref().map(|c| (c.input.clone(), c.index)))
                        })
                        .flatten();
                    let mut s = shared.lock().unwrap();
                    s.state.peak_memory_mb = s.state.peak_memory_mb.max(memory);
                    if let Some((input, index)) = over_time {
                        // Not a failure yet: `confirm` runs it again on its own first (see Pending).
                        s.state.last_persisted_index = index;
                        let folder = s.dir.join("failures").join("pending");
                        let _ = std::fs::create_dir_all(&folder);
                        let file = folder.join(format!("index-{index}.{}", s.extension));
                        let _ = std::fs::write(&file, input.as_slice());
                        let seed = s.state.session_seed;
                        let phase = current_phase();
                        eprintln!(
                            "[{}] input {index} ran past the time limit in phase '{phase}'; pending confirmation",
                            now()
                        );
                        s.state.pending_timeout = Some(Pending {
                            signature: format!("{name} input ran past {} s", timeout.as_secs()),
                            input_file: file.to_string_lossy().replace('\\', "/"),
                            index,
                            origin: format!("seed {seed} index {index}"),
                            at: now(),
                            phase,
                        });
                        s.persist();
                        std::process::exit(3);
                    }
                    if let Some((input, index)) = over_memory {
                        s.state.last_persisted_index = index;
                        s.record(
                            "memory",
                            &format!("{name} process passed {ceiling} MiB"),
                            &input,
                            index,
                        );
                        std::process::exit(4);
                    }
                    if last_persist.elapsed() >= PERSIST_EVERY {
                        if let Some(c) = current
                            .lock()
                            .ok()
                            .and_then(|c| c.as_ref().map(|c| c.index))
                        {
                            s.state.last_persisted_index = c;
                        }
                        s.persist();
                        last_persist = Instant::now();
                    }
                }
            })
            .expect("start the watchdog");
    }
    let deadline = settings.started + Duration::from_secs_f64(settings.seconds.max(0.0));
    let mut index = first_index;
    let mut last_progress = Instant::now();
    while Instant::now() < deadline {
        let mut rng = input_rng(settings.seed, index);
        let generated = std::panic::catch_unwind(AssertUnwindSafe(|| component.generate(&mut rng)));
        let Ok(input) = generated else {
            // A generator bug is the harness's own, never the product's; it is still recorded so it is seen.
            let message = LAST_PANIC.lock().unwrap().take().unwrap_or_default();
            shared.lock().unwrap().record(
                "harness",
                &format!("generator panicked: {message}"),
                &[],
                index,
            );
            index += 1;
            continue;
        };
        let input = Arc::new(input);
        phase("");
        *current.lock().unwrap() = Some(Current {
            started: Instant::now(),
            input: input.clone(),
            index,
        });
        let panics_before = PANICS.load(Ordering::SeqCst);
        let started = Instant::now();
        let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| component.execute(&input)));
        let took = started.elapsed().as_secs_f64();
        *current.lock().unwrap() = None;
        let mode = component.mode(&input);
        // A panic on another thread (a blocking task the API ran) is caught there, not here; the hook counts it.
        let stray_panic = PANICS.load(Ordering::SeqCst) != panics_before;
        let mut s = shared.lock().unwrap();
        s.state.executions += 1;
        *s.state.executions_by_mode.entry(mode.into()).or_default() += 1;
        *s.state.seconds_by_mode.entry(mode.into()).or_default() += took;
        match outcome {
            Err(_) => {
                let message = LAST_PANIC.lock().unwrap().take().unwrap_or_default();
                s.record("panic", &message, &input, index);
            }
            Ok(_) if stray_panic => {
                let message = LAST_PANIC.lock().unwrap().take().unwrap_or_default();
                s.record("panic", &message, &input, index);
            }
            Ok(Outcome::Accepted) => s.state.accepted += 1,
            Ok(Outcome::Rejected) => s.state.rejected += 1,
            Ok(Outcome::Violation(signature)) => s.record("violation", &signature, &input, index),
        }
        if last_progress.elapsed() >= Duration::from_secs(300) {
            last_progress = Instant::now();
            eprintln!(
                "[{}] {}: {} executions, {:.2} h, {} failures",
                now(),
                s.state.component,
                s.state.executions,
                s.state.run_seconds / 3600.0,
                s.state.failures_total
            );
        }
        drop(s);
        index += 1;
    }
    let mut s = shared.lock().unwrap();
    s.state.last_persisted_index = index;
    s.persist();
    0
}

/// Runs a pending timed-out input again, alone, up to CONFIRM_ATTEMPTS times under the same time limit. If every
/// attempt finishes, the timeout was the machine's load and is kept as `slow_under_load`, not a failure. If one runs
/// past the limit again, this process exits 3 with the timeout still pending, and the next `run` records it as a
/// failure. Returns 0 when nothing was pending or the input was cleared.
pub fn confirm(component: &mut dyn Component, out: &Path, timeout: Duration) -> i32 {
    let dir = out.join(component.name());
    let path = dir.join("state.json");
    let Some(mut state) = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str::<State>(&t).ok())
    else {
        return 0;
    };
    let Some(pending) = state.pending_timeout.clone() else {
        return 0;
    };
    let Ok(input) = std::fs::read(&pending.input_file) else {
        return 0;
    };
    let started = Arc::new(Mutex::new(Instant::now()));
    {
        let started = started.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_millis(200));
                if started
                    .lock()
                    .map(|s| s.elapsed() > timeout)
                    .unwrap_or(false)
                {
                    eprintln!(
                        "[{}] confirm: the input ran past {} s again, in phase '{}'",
                        now(),
                        timeout.as_secs(),
                        current_phase()
                    );
                    std::process::exit(3);
                }
            }
        });
    }
    let mut seconds = vec![];
    for _ in 0..CONFIRM_ATTEMPTS {
        *started.lock().unwrap() = Instant::now();
        let t = Instant::now();
        let _ = std::panic::catch_unwind(AssertUnwindSafe(|| component.execute(&input)));
        seconds.push((t.elapsed().as_secs_f64() * 1000.0).round() / 1000.0);
    }
    eprintln!(
        "[{}] confirm: finished within the limit every time ({seconds:?} s); slow under load, not a hang",
        now()
    );
    state.pending_timeout = None;
    state.slow_under_load_total += 1;
    state.slow_under_load.push(Slow {
        at: pending.at,
        origin: pending.origin,
        phase: pending.phase,
        input_file: pending.input_file,
        isolated_seconds: seconds,
    });
    if state.slow_under_load.len() > MAX_SLOW_KEPT {
        state.slow_under_load.remove(0);
    }
    let tmp = dir.join("state.json.tmp");
    if let Ok(text) = serde_json::to_string_pretty(&state)
        && std::fs::write(&tmp, text).is_ok()
    {
        let _ = std::fs::rename(&tmp, &path);
    }
    0
}

/// Runs saved inputs (files or folders of them) once each and prints what each did. Used to confirm a fix.
pub fn replay(component: &mut dyn Component, paths: &[PathBuf]) -> i32 {
    let mut files = vec![];
    for p in paths {
        collect_files(p, component.extension(), &mut files);
    }
    let mut failed = 0;
    for file in files {
        let input = match std::fs::read(&file) {
            Ok(i) => i,
            Err(e) => {
                println!("{}: unreadable: {e}", file.display());
                failed += 1;
                continue;
            }
        };
        let before = PANICS.load(Ordering::SeqCst);
        let started = Instant::now();
        let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| component.execute(&input)));
        let stray = PANICS.load(Ordering::SeqCst) != before;
        let verdict = match outcome {
            Err(_) => format!(
                "PANIC {}",
                LAST_PANIC.lock().unwrap().take().unwrap_or_default()
            ),
            Ok(_) if stray => format!(
                "PANIC {}",
                LAST_PANIC.lock().unwrap().take().unwrap_or_default()
            ),
            Ok(Outcome::Accepted) => "accepted".into(),
            Ok(Outcome::Rejected) => "rejected".into(),
            Ok(Outcome::Violation(v)) => format!("VIOLATION {v}"),
        };
        if verdict.starts_with("PANIC") || verdict.starts_with("VIOLATION") {
            failed += 1;
        }
        println!(
            "{}: {verdict} ({:.3} s)",
            file.display(),
            started.elapsed().as_secs_f64()
        );
    }
    i32::from(failed > 0)
}

/// Regenerates and runs inputs `start..start+count` of a seed, printing each index first, to find an input that
/// aborted the process (a stack overflow cannot be caught) after a restart.
pub fn reproduce(component: &mut dyn Component, seed: u64, start: u64, count: u64, save: &Path) {
    use std::io::Write;
    let _ = std::fs::create_dir_all(save);
    for index in start..start + count {
        let input = component.generate(&mut input_rng(seed, index));
        let file = save.join(format!(
            "seed-{seed}-index-{index}.{}",
            component.extension()
        ));
        let _ = std::fs::write(&file, &input);
        print!("{index} {} ", component.mode(&input));
        let _ = std::io::stdout().flush();
        let started = Instant::now();
        let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| component.execute(&input)));
        let took = started.elapsed().as_secs_f64();
        match outcome {
            Err(_) => println!(
                "PANIC {} ({took:.3} s)",
                LAST_PANIC.lock().unwrap().take().unwrap_or_default()
            ),
            Ok(Outcome::Violation(v)) => println!("VIOLATION {v} ({took:.3} s)"),
            Ok(_) => {
                let _ = std::fs::remove_file(&file);
                println!("ok ({took:.3} s)");
            }
        }
    }
}

fn collect_files(path: &Path, extension: &str, out: &mut Vec<PathBuf>) {
    if path.is_dir() {
        if let Ok(entries) = std::fs::read_dir(path) {
            let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
            entries.sort();
            for e in entries {
                collect_files(&e, extension, out);
            }
        }
    } else if path.extension().and_then(|e| e.to_str()) == Some(extension) {
        out.push(path.to_path_buf());
    }
}
