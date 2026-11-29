use std::process::Command;

#[test]
fn a_pinned_clock_requires_fixture_opt_in() {
    let directory = tempfile::tempdir().unwrap();
    for key in ["RUNTRACE_NOW", "T3UI_NOW"] {
        let run = |fixture_mode: &str| {
            let output = Command::new(env!("CARGO_BIN_EXE_runtrace"))
                .arg("--config")
                .arg(directory.path().join("missing.toml"))
                .arg("init")
                .env_remove("RUNTRACE_NOW")
                .env_remove("T3UI_NOW")
                .env(key, "invalid timestamp")
                .env("RUNTRACE_TEST_FIXTURES", fixture_mode)
                .output()
                .unwrap();
            assert!(!output.status.success());
            String::from_utf8(output.stderr).unwrap()
        };
        assert!(run("0").contains("Cannot read settings at"));
        assert!(run("1").contains("RUNTRACE_NOW must be an RFC 3339 instant"));
    }
}
