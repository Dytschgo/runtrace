//! Detach an offline database backup from the installation's cold files.
use super::{absolute_segment_path, sync_file};
use anyhow::{Result, ensure};
use duckdb::{Connection, params};

/// Detach a stopped database backup from the installation's immutable files.
/// Only the copied database is rewritten; callers preserve older backups until
/// this succeeds. A failed copy leaves the original installation untouched.
pub fn make_backup_self_contained(
    database: &std::path::Path,
    directory: &std::path::Path,
) -> Result<Vec<(std::path::PathBuf, String)>> {
    let directory = std::fs::canonicalize(directory)?;
    let database = std::fs::canonicalize(database)?;
    ensure!(
        database.parent() == Some(directory.join("database").as_path()),
        "Backup database must be inside its dedicated database directory"
    );
    let conn = Connection::open_with_flags(
        &database,
        duckdb::Config::default()
            .with("autoinstall_known_extensions", "false")?
            .with("autoload_known_extensions", "false")?,
    )?;
    let has_manifest: bool = conn.query_row(
        "SELECT count(*)>0 FROM information_schema.tables WHERE table_catalog=current_database() AND table_schema='main' AND table_name='cold_segments'",
        [], |row| row.get(0),
    )?;
    if !has_manifest {
        conn.execute_batch("DROP TABLE IF EXISTS archive_file_cleanup; CHECKPOINT")?;
        drop(conn);
        finish_backup_database(&database, &directory)?;
        return Ok(Vec::new());
    }
    let files: Vec<(i64, String, String)> = conn
        .prepare("SELECT generation,path,sha256 FROM cold_segments ORDER BY generation")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<duckdb::Result<_>>()?;
    let mut replacements = Vec::with_capacity(files.len());
    let mut source_paths = Vec::with_capacity(files.len());
    for (generation, source, digest) in &files {
        ensure!(
            std::path::Path::new(source).is_absolute(),
            "Registered cold paths must be anchored before backing up"
        );
        let segments = directory.join("cold");
        std::fs::create_dir_all(&segments)?;
        let destination = segments.join(format!("segment-{generation}.parquet"));
        std::fs::copy(source, &destination)?;
        ensure!(
            crate::compression::checksum(&destination)? == *digest,
            "Copied backup segment checksum mismatch"
        );
        sync_file(&destination)?;
        source_paths.push((std::fs::canonicalize(source)?, digest.clone()));
        replacements.push((*generation, absolute_segment_path(&destination)?));
    }
    #[cfg(unix)]
    if !files.is_empty() {
        std::fs::File::open(directory.join("cold"))?.sync_all()?;
    }
    conn.execute_batch("BEGIN")?;
    for (generation, path) in replacements {
        conn.execute(
            "UPDATE cold_segments SET path=? WHERE generation=?",
            params![path, generation],
        )?;
    }
    // A database copy has no ownership of the installation's pending files.
    conn.execute_batch("DROP TABLE IF EXISTS archive_file_cleanup; COMMIT; CHECKPOINT")?;
    drop(conn);
    finish_backup_database(&database, &directory)?;
    Ok(source_paths)
}

fn finish_backup_database(database: &std::path::Path, directory: &std::path::Path) -> Result<()> {
    sync_file(database)?;
    #[cfg(not(unix))]
    let _ = directory;
    #[cfg(unix)]
    {
        std::fs::File::open(directory.join("database"))?.sync_all()?;
        std::fs::File::open(directory)?.sync_all()?;
    }
    Ok(())
}
