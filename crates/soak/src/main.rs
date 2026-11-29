//! runtrace-soak: long-running generated-input tests of the importer, the dashboard API and the settings loader.
//!
//! ```text
//! runtrace-soak run       --component <importer|api|config> --out <dir> --seconds <n> [--seed <n>] [--timeout-seconds 10] [--memory-mb 2048]
//! runtrace-soak replay    --component <...> --out <dir> <saved input or folder>...
//! runtrace-soak reproduce --component <...> --out <dir> --seed <n> --start <index> --count <n>
//! runtrace-soak prepare   --component <...> --out <dir>
//! runtrace-soak confirm   --component <...> --out <dir> [--timeout-seconds 10]
//! ```
//! `run` keeps its totals in `<out>/<component>/state.json` and adds to them on every start, so a supervisor can
//! restart it after a time-limit or memory exit (codes 3 and 4) without losing the count. See scripts/hcd/soak/run.ps1.
mod api;
mod config;
mod generate;
mod harness;
mod importer;

use std::path::PathBuf;
use std::time::Duration;

fn usage() -> ! {
    eprintln!(
        "usage: runtrace-soak <run|replay|reproduce|prepare|confirm> --component <importer|api|config> --out <dir> [--seconds n] [--seed n] [--timeout-seconds n] [--memory-mb n] [--start n --count n] [inputs...]"
    );
    std::process::exit(2)
}

fn main() {
    let started = std::time::Instant::now();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = args.first().cloned() else {
        usage()
    };
    let mut component = None;
    let mut out = None;
    let mut seconds = 60.0;
    let mut seed = None;
    let mut timeout = 10u64;
    let mut memory = 2048u64;
    let mut start = 0u64;
    let mut count = 1000u64;
    let mut paths = vec![];
    let mut i = 1;
    while i < args.len() {
        let value = || args.get(i + 1).cloned().unwrap_or_else(|| usage());
        match args[i].as_str() {
            "--component" => component = Some(value()),
            "--out" => out = Some(PathBuf::from(value())),
            "--seconds" => seconds = value().parse().unwrap_or_else(|_| usage()),
            "--seed" => seed = Some(value().parse().unwrap_or_else(|_| usage())),
            "--timeout-seconds" => timeout = value().parse().unwrap_or_else(|_| usage()),
            "--memory-mb" => memory = value().parse().unwrap_or_else(|_| usage()),
            "--start" => start = value().parse().unwrap_or_else(|_| usage()),
            "--count" => count = value().parse().unwrap_or_else(|_| usage()),
            other => {
                paths.push(PathBuf::from(other));
                i += 1;
                continue;
            }
        }
        i += 2;
    }
    let (Some(component), Some(out)) = (component, out) else {
        usage()
    };
    // Settings overrides from the environment would steer the loader away from the generated text.
    // SAFETY: no other thread exists yet.
    unsafe { std::env::remove_var("RUNTRACE_TEST_FIXTURES") };
    for name in ["DB", "SOURCE", "CONFIG", "NO_UPDATE_CHECK", "HOME", "NOW"] {
        for prefix in ["RUNTRACE_", "T3UI_"] {
            // SAFETY: no other thread exists yet.
            unsafe { std::env::remove_var(format!("{prefix}{name}")) };
        }
    }
    harness::install_panic_hook();
    // Only one `run` per component and output folder at a time, so its scratch folder left by a killed run is cleared.
    // A replay or reproduction beside a running soak gets a folder of its own.
    let work = if command == "run" {
        out.join(&component).join("work")
    } else {
        out.join(&component)
            .join(format!("work-{command}-{}", std::process::id()))
    };
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).expect("create the work folder");
    if component == "importer" {
        let logs = work.join("agent-logs");
        std::fs::create_dir_all(&logs).expect("create the empty agent log folder");
        // SAFETY: set the fixture environment before the importer or watchdog starts any threads.
        unsafe {
            std::env::set_var("RUNTRACE_TEST_FIXTURES", "1");
            std::env::set_var("RUNTRACE_REQUEST_USAGE_ROOT", logs);
        };
    }
    let mut target: Box<dyn harness::Component> = match component.as_str() {
        "importer" => Box::new(importer::Importer::new(&work)),
        "api" => match api::Api::new(&work) {
            Ok(a) => Box::new(a),
            Err(e) => {
                eprintln!("building the synthetic API store failed: {e:#}");
                std::process::exit(5);
            }
        },
        "config" => Box::new(config::Settings),
        _ => usage(),
    };
    let code = match command.as_str() {
        "run" => {
            let seed = seed.unwrap_or_else(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64 ^ u64::from(std::process::id()))
                    .unwrap_or(1)
            });
            harness::run(
                target.as_mut(),
                &harness::Settings {
                    out,
                    seconds,
                    started,
                    seed,
                    timeout: Duration::from_secs(timeout),
                    memory_ceiling_mb: memory,
                },
            )
        }
        // Builds what the component needs (the API's synthetic store) and stops, so a timed run starts at once.
        "prepare" => 0,
        "confirm" => harness::confirm(target.as_mut(), &out, Duration::from_secs(timeout)),
        "replay" => harness::replay(target.as_mut(), &paths),
        "reproduce" => {
            let seed = seed.unwrap_or_else(|| usage());
            harness::reproduce(
                target.as_mut(),
                seed,
                start,
                count,
                &out.join(&component).join("reproduced"),
            );
            0
        }
        _ => usage(),
    };
    // The work folder holds only scratch stores and sources; the state and saved inputs stay.
    drop(target);
    let _ = std::fs::remove_dir_all(&work);
    std::process::exit(code);
}
