use super::*;
use std::{fs, path::Path, process::Command};

fn crash_config(root: &Path) -> Config {
    let mut config: Config = toml::from_str(include_str!("../../../config/default.toml")).unwrap();
    config.storage.duckdb_path = root.join("data/test.duckdb").to_string_lossy().into();
    config.storage.archive_path = root.join("archive").to_string_lossy().into();
    config
}

fn sample(s: &Store, used: f64) {
    s.conn
        .execute(
            "INSERT INTO quota_samples VALUES(?,?,?,?,?,?,?,?)",
            params![
                "synthetic",
                "five_hour",
                "2000-01-01T00:00:00Z",
                used,
                "2000-01-01T05:00:00Z",
                300,
                "synthetic",
                "synthetic"
            ],
        )
        .unwrap();
}

fn samples(s: &Store) -> Vec<Value> {
    let _snapshot = read_snapshot(s).unwrap();
    s.rows(
        "SELECT to_json(q)::VARCHAR FROM quota_samples q ORDER BY provider,window_kind,sampled_at",
        &[],
    )
    .unwrap()
}

fn archive_count(c: &Config) -> usize {
    fs::read_dir(&c.storage.archive_path).unwrap().count()
}

#[test]
fn crash_worker() {
    let Some(stage) = std::env::var_os("RUNTRACE_TEST_ARCHIVE_CRASH_STAGE") else {
        return;
    };
    let root = std::env::var_os("RUNTRACE_TEST_ARCHIVE_CRASH_ROOT").unwrap();
    let c = crash_config(Path::new(&root));
    let s = Store::open(&c).unwrap();
    if matches!(stage.to_str(), Some("snapshot_staged" | "snapshot_renamed")) {
        let directory = archive_directory(&c, true).unwrap().unwrap();
        let publication = Publication::begin(
            &s.conn,
            &directory,
            format!("snapshot-{}", uuid::Uuid::now_v7()),
        )
        .unwrap();
        fs::create_dir(&publication.temporary).unwrap();
        fs::write(
            publication.temporary.join("records.parquet"),
            b"synthetic partial",
        )
        .unwrap();
        if stage == "snapshot_renamed" {
            publication.publish().unwrap();
        }
        std::process::exit(86);
    }
    compact_with_hook(&c, &s, |current| {
        if stage == current {
            // Skip destructors and the ordinary publication error path.
            std::process::exit(86);
        }
        Ok(())
    })
    .unwrap();
    panic!("Crash point was never reached");
}

fn crash(root: &Path, stage: &str) {
    let result = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "cold::crash_tests::crash_worker"])
        .env("RUNTRACE_TEST_ARCHIVE_CRASH_ROOT", root)
        .env("RUNTRACE_TEST_ARCHIVE_CRASH_STAGE", stage)
        .output()
        .unwrap();
    assert_eq!(
        result.status.code(),
        Some(86),
        "{stage}: {} {}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn killed_publication_recovers_at_each_boundary() {
    for stage in [
        "after_intent",
        "after_copy",
        "after_delete",
        "after_rename",
        "after_manifest_insert",
        "before_commit",
        "after_commit",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let c = crash_config(tmp.path());
        let s = Store::open(&c).unwrap();
        sample(&s, 10.0);
        let before = samples(&s);
        assert_eq!(before.len(), 1);
        drop(s);

        crash(tmp.path(), stage);
        let reopened = Store::open(&c).unwrap();
        let committed = usize::from(stage == "after_commit");
        assert_eq!(archive_count(&c), committed, "{stage}");
        assert_eq!(
            verify(&reopened).unwrap()["verified_cold_segments"],
            committed
        );
        assert_eq!(samples(&reopened), before);
        assert_eq!(compact(&c, &reopened).unwrap()["moved_rows"], 1 - committed);
        assert_eq!(archive_count(&c), 1);
        assert_eq!(samples(&reopened), before);
    }
}

#[test]
fn killed_retirement_preserves_rows_and_reclaims_the_superseded_file() {
    for stage in ["before_retire_commit", "after_retire_commit"] {
        let tmp = tempfile::tempdir().unwrap();
        let c = crash_config(tmp.path());
        let s = Store::open(&c).unwrap();
        sample(&s, 10.0);
        compact(&c, &s).unwrap();
        sample(&s, 20.0);
        let before = samples(&s);
        assert_eq!(before.len(), 1);
        drop(s);

        crash(tmp.path(), stage);
        let reopened = Store::open(&c).unwrap();
        let expected = if stage == "before_retire_commit" {
            2
        } else {
            1
        };
        assert_eq!(archive_count(&c), expected, "{stage}");
        assert_eq!(
            verify(&reopened).unwrap()["verified_cold_segments"],
            expected
        );
        assert_eq!(samples(&reopened), before);
        compact(&c, &reopened).unwrap();
        assert_eq!(archive_count(&c), 1);
        assert_eq!(verify(&reopened).unwrap()["verified_cold_segments"], 1);
        assert_eq!(samples(&reopened), before);
    }
}

#[test]
fn retirement_keeps_legacy_backup_dependencies_and_pinned_readers() {
    let tmp = tempfile::tempdir().unwrap();
    let c = crash_config(tmp.path());
    let writer = Store::open(&c).unwrap();
    sample(&writer, 10.0);
    compact(&c, &writer).unwrap();
    let original = samples(&writer);
    drop(writer);

    let legacy = c
        .storage
        .install_dir()
        .join("backups/before-update-synthetic");
    fs::create_dir_all(&legacy).unwrap();
    let copied = legacy.join("test.duckdb");
    fs::copy(&c.storage.duckdb_path, &copied).unwrap();
    let writer = Store::open(&c).unwrap();
    sample(&writer, 20.0);
    compact(&c, &writer).unwrap();
    assert_eq!(archive_count(&c), 2);
    let mut rollback = crash_config(&legacy);
    rollback.storage.duckdb_path = copied.to_string_lossy().into();
    let backup = Store::open(&rollback).unwrap();
    assert_eq!(samples(&backup), original);
    drop(backup);
    fs::remove_file(copied).unwrap();
    fs::remove_dir(legacy).unwrap();

    let reader = writer.try_clone().unwrap();
    let pin = read_snapshot(&reader).unwrap();
    compact(&c, &writer).unwrap();
    assert_eq!(archive_count(&c), 2);
    assert_eq!(
        reader
            .rows("SELECT to_json(q)::VARCHAR FROM quota_samples q", &[])
            .unwrap(),
        samples(&writer)
    );
    drop(pin);
    compact(&c, &writer).unwrap();
    assert_eq!(archive_count(&c), 1);
}

#[test]
fn killed_snapshot_publication_preserves_registered_bundles() {
    let tmp = tempfile::tempdir().unwrap();
    let c = crash_config(tmp.path());
    let s = Store::open(&c).unwrap();
    sample(&s, 10.0);
    crate::archive::run(&c, &s, "run").unwrap();
    drop(s);
    for stage in ["snapshot_staged", "snapshot_renamed"] {
        crash(tmp.path(), stage);
        let reopened = Store::open(&c).unwrap();
        assert_eq!(archive_count(&c), 1);
        assert_eq!(
            crate::archive::run(&c, &reopened, "verify").unwrap()["snapshot_bundles"],
            1
        );
    }
}
