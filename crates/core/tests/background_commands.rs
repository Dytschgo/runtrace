// Catch both qualified and imported constructors, including multiline calls.
use std::{fs, path::Path};
fn check_tree(dir: &Path, forbidden: &regex::Regex) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            check_tree(&path, forbidden);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let mut code = fs::read_to_string(&path).unwrap();
            if path.ends_with("core/src/background.rs") {
                assert!(code.contains("creation_flags(CREATE_NO_WINDOW)"));
                code = code.replacen("std::process::Command::new(program)", "", 1);
            }
            assert!(
                !forbidden.is_match(&code),
                "Use background_command in {}",
                path.display()
            );
        }
    }
}
#[test]
fn background_processes_are_windowless() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let forbidden = regex::Regex::new(
        r"\bCommand\s*(?:::\s*new\b|as\s+\w+)|\bCREATE_NEW_CONSOLE\b|\bDETACHED_PROCESS\b",
    )
    .unwrap();
    for dir in ["cli/src", "core/src", "agent/src"] {
        check_tree(&root.join(dir), &forbidden);
    }
    let agent = fs::read_to_string(root.join("agent/src/main.rs")).unwrap();
    assert!(agent.contains(r#"#![cfg_attr(windows, windows_subsystem = "windows")]"#));
    let control = fs::read_to_string(root.join("cli/src/control.rs")).unwrap();
    assert!(control.contains("wscript.exe //B //NoLogo") && control.contains(", 0, False"));
}
