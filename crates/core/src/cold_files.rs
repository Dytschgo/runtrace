//! Ownership of immutable files is committed independently of publication.
//! A manifest transition and its ownership change share one DuckDB transaction.
use super::{TABLES, index, manifest_path, sync_backup_file};
use crate::{config::Config, storage::Store};
use anyhow::{Context, Result, ensure};
use duckdb::{Connection, params};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, TryLockError},
};

#[derive(Default)]
pub(crate) struct ArchiveFiles {
    writer: Mutex<()>,
    readers: RwLock<()>,
    size: Mutex<Option<([u8; 32], u64)>>,
}

impl ArchiveFiles {
    pub(crate) fn write(&self) -> Result<MutexGuard<'_, ()>> {
        self.writer
            .lock()
            .map_err(|_| anyhow::anyhow!("Archive writer lock poisoned"))
    }

    pub(crate) fn read(&self) -> Result<RwLockReadGuard<'_, ()>> {
        self.readers
            .read()
            .map_err(|_| anyhow::anyhow!("Archive reader lock poisoned"))
    }

    pub(crate) fn registered_bytes(&self, files: &[(String, String)]) -> std::io::Result<u64> {
        // The manifest only points to immutable files. A change to the
        // committed paths or checksums requires a fresh size calculation.
        let mut manifest = Sha256::new();
        for (path, checksum) in files {
            for field in [path, checksum] {
                manifest.update(field.len().to_le_bytes());
                manifest.update(field);
            }
        }
        let key = manifest.finalize().into();
        if let Ok(cached) = self.size.try_lock()
            && let Some((previous, bytes)) = *cached
            && previous == key
        {
            return Ok(bytes);
        }

        let bytes = files
            .iter()
            .map(|(path, _)| fs::metadata(path).map(|file| file.len()))
            .sum::<std::io::Result<_>>()?;
        if let Ok(mut cached) = self.size.try_lock() {
            *cached = Some((key, bytes));
        }
        Ok(bytes)
    }
}

fn metadata(path: &Path) -> std::io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT
    }
    #[cfg(not(windows))]
    meta.file_type().is_symlink()
}

fn sync_directory(directory: &Path) -> Result<()> {
    #[cfg(unix)]
    fs::File::open(directory)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = directory;
    Ok(())
}

pub(crate) fn archive_directory(c: &Config, create: bool) -> Result<Option<PathBuf>> {
    let absolute = std::path::absolute(&c.storage.archive_path)?;
    let chain: Vec<_> = absolute.ancestors().collect();
    for item in chain.into_iter().rev() {
        match metadata(item)? {
            Some(meta) => ensure!(
                meta.is_dir() && !is_link(&meta),
                "Archive path contains a non-directory or reparse point"
            ),
            None if !create => return Ok(None),
            None => {
                fs::create_dir(item)?;
                if let Some(parent) = item.parent() {
                    sync_directory(parent)?;
                }
            }
        }
    }
    Ok(Some(fs::canonicalize(absolute)?))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Segment,
    Snapshot,
}

fn generated_name(name: &str) -> Option<Kind> {
    let valid_id =
        |id: &str| uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.hyphenated().to_string() == id);
    if name.strip_prefix("snapshot-").is_some_and(valid_id) {
        return Some(Kind::Snapshot);
    }
    let stem = name.strip_prefix("cold-")?.strip_suffix(".parquet")?;
    TABLES
        .iter()
        .any(|spec| {
            stem.strip_prefix(spec.name)
                .and_then(|id| id.strip_prefix('-'))
                .is_some_and(valid_id)
        })
        .then_some(Kind::Segment)
}

fn snapshot_files(directory: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let safe_name = matches!(
            name.to_str(),
            Some(
                "manifest.json"
                    | "records.parquet"
                    | "events.parquet"
                    | "checkpoints.parquet"
                    | "settings.parquet"
                    | "tombstones.parquet"
                    | "source_revisions.parquet"
                    | "quota_samples.parquet"
                    | "quota_events.parquet"
                    | "spend_reservations.parquet"
            )
        );
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        ensure!(
            safe_name && meta.is_file() && !is_link(&meta),
            "Unexpected entry in an owned snapshot directory"
        );
        files.push(path);
    }
    Ok(files)
}

pub(crate) struct Publication {
    pub(crate) path: String,
    pub(crate) final_path: PathBuf,
    pub(crate) temporary: PathBuf,
    kind: Kind,
}

impl Publication {
    pub(crate) fn begin(conn: &Connection, directory: &Path, name: String) -> Result<Self> {
        let txn = conn.unchecked_transaction()?;
        let publication = Self::reserve(&txn, directory, name)?;
        txn.commit()?;
        Ok(publication)
    }

    // The caller commits all reservations before staging any file.
    pub(super) fn reserve(
        txn: &duckdb::Transaction<'_>,
        directory: &Path,
        name: String,
    ) -> Result<Self> {
        let kind = generated_name(&name).context("Invalid archive publication name")?;
        let final_path = directory.join(&name);
        let temporary = directory.join(format!("{name}.tmp"));
        ensure!(
            metadata(&final_path)?.is_none() && metadata(&temporary)?.is_none(),
            "Archive publication name is already in use"
        );
        let path = manifest_path(&final_path);
        txn.prepare_cached("INSERT INTO archive_file_cleanup(path) VALUES (?)")?
            .execute([&path])?;
        Ok(Self {
            path,
            final_path,
            temporary,
            kind,
        })
    }

    pub(crate) fn publish(&self) -> Result<()> {
        let meta = fs::symlink_metadata(&self.temporary)?;
        ensure!(!is_link(&meta), "Archive staging path is a reparse point");
        match self.kind {
            Kind::Segment => {
                ensure!(meta.is_file(), "Cold segment staging path is not a file");
                sync_backup_file(&self.temporary)?;
            }
            Kind::Snapshot => {
                ensure!(meta.is_dir(), "Snapshot staging path is not a directory");
                for file in snapshot_files(&self.temporary)? {
                    sync_backup_file(&file)?;
                }
                sync_directory(&self.temporary)?;
            }
        }
        ensure!(
            metadata(&self.final_path)?.is_none(),
            "Archive destination is already in use"
        );
        durable_rename(&self.temporary, &self.final_path)?;
        sync_directory(
            self.final_path
                .parent()
                .context("Archive directory missing")?,
        )
    }

    pub(crate) fn complete(&self, conn: &Connection) -> Result<()> {
        conn.prepare_cached("DELETE FROM archive_file_cleanup WHERE path=?")?
            .execute([&self.path])?;
        Ok(())
    }

    pub(crate) fn rollback(
        &self,
        c: &Config,
        s: &Store,
        directory: &Path,
        error: anyhow::Error,
    ) -> anyhow::Error {
        // COMMIT may report an error after ending the transaction. The recovery
        // transaction confirms independently which names still need cleanup.
        let _ = s.conn.execute_batch("ROLLBACK");
        match recover_files(c, s, directory) {
            Ok(()) => error,
            Err(cleanup) => {
                error.context(format!("Publication file cleanup deferred: {cleanup:#}"))
            }
        }
    }
}

#[cfg(not(windows))]
fn durable_rename(source: &Path, destination: &Path) -> std::io::Result<()> {
    fs::rename(source, destination)
}

#[cfg(windows)]
fn durable_rename(source: &Path, destination: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};
    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<_>>()
    };
    let source = wide(source);
    let destination = wide(destination);
    // The paths are on one volume. Do not allow a copy or overwrite.
    let moved = unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_WRITE_THROUGH,
        )
    };
    if moved == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn recover_archive(c: &Config, s: &Store) -> Result<()> {
    if let Some(directory) = archive_directory(c, false)? {
        let _writer = s.archive_files.write()?;
        recover_files(c, s, &directory)?;
    }
    Ok(())
}

pub(crate) fn recover_files(c: &Config, s: &Store, directory: &Path) -> Result<()> {
    // Readers can still see a previous committed manifest. A pending attempt
    // never appears in any manifest, but retired files need an exclusive pin.
    match s.archive_files.readers.try_write() {
        Ok(_readers) => recover(c, &s.conn, directory, true),
        Err(TryLockError::WouldBlock) => recover(c, &s.conn, directory, false),
        Err(TryLockError::Poisoned(_)) => anyhow::bail!("Archive reader lock poisoned"),
    }
}

fn registered_paths(conn: &Connection) -> Result<Vec<PathBuf>> {
    let paths = conn
        .prepare("SELECT path FROM cold_segments UNION ALL SELECT path FROM archives UNION ALL SELECT directory FROM snapshot_exports")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<duckdb::Result<Vec<_>>>()?;
    let mut registered = Vec::new();
    for path in paths {
        let path = PathBuf::from(path);
        match fs::canonicalize(&path) {
            Ok(resolved) => registered.push(resolved),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                // A legacy export may have stored only a relative location.
                // Also check that spelling against the archive directory.
                registered.push(path);
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(registered)
}

fn covers(registered: &[PathBuf], path: &Path) -> bool {
    registered.iter().any(|reference| {
        reference.starts_with(path)
            || path.starts_with(reference)
            || (reference.is_relative() && reference.file_name() == path.file_name())
    })
}

fn recover(c: &Config, conn: &Connection, directory: &Path, reclaim_retired: bool) -> Result<()> {
    let txn = conn
        .unchecked_transaction()
        .context("Cannot establish an independent archive recovery snapshot")?;
    let owned = txn
        .prepare("SELECT path,retired_sha256 FROM archive_file_cleanup")?
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })?
        .collect::<duckdb::Result<HashMap<_, _>>>()?;
    if owned.is_empty() {
        return Ok(());
    }
    let registered = registered_paths(&txn)?;
    let mut candidates = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let (final_name, temporary) = name
            .strip_suffix(".tmp")
            .map_or((name, false), |n| (n, true));
        let Some(kind) = generated_name(final_name) else {
            continue;
        };
        if covers(&registered, &path) {
            continue;
        }
        let key = manifest_path(&directory.join(final_name));
        let Some(digest) = owned.get(&key) else {
            tracing::warn!(
                operation = "archive-recovery",
                "Retaining an archive entry with unknown ownership"
            );
            continue;
        };
        if digest.is_some() && (temporary || !reclaim_retired) {
            continue;
        }
        candidates.push((path, key, kind));
    }
    let retirement_blocked =
        candidates.iter().any(|(_, key, _)| owned[key].is_some()) && legacy_backup_possible(c)?;
    for (path, key, kind) in candidates {
        let digest = &owned[&key];
        if digest.is_some() && retirement_blocked {
            continue;
        }
        let meta = fs::symlink_metadata(&path)?;
        if is_link(&meta) {
            tracing::warn!(
                operation = "archive-recovery",
                "Retaining an archive reparse point"
            );
            continue;
        }
        match kind {
            Kind::Segment if meta.is_file() => {
                if let Some(expected) = digest
                    && crate::compression::checksum(&path)? != *expected
                {
                    tracing::warn!(
                        operation = "archive-recovery",
                        "Retaining a retired path with changed bytes"
                    );
                    continue;
                }
                fs::remove_file(&path)?;
            }
            Kind::Snapshot if meta.is_dir() && digest.is_none() => {
                let files = match snapshot_files(&path) {
                    Ok(files) => files,
                    Err(error) => {
                        tracing::warn!(operation = "archive-recovery", %error, "Retaining an unrecognized snapshot directory");
                        continue;
                    }
                };
                for file in files {
                    fs::remove_file(file)?;
                }
                fs::remove_dir(&path)?;
            }
            _ => tracing::warn!(
                operation = "archive-recovery",
                "Retaining an unexpected archive entry type"
            ),
        }
    }
    // On Windows retain ownership records after unlink. The delete has no
    // directory-fsync equivalent, so a power cut could expose the name again.
    #[cfg(unix)]
    {
        let mut removed = Vec::new();
        for key in owned.keys() {
            let path = Path::new(key);
            if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
                let local = directory.join(name);
                if manifest_path(&local) == *key
                    && metadata(&local)?.is_none()
                    && metadata(&directory.join(format!("{name}.tmp")))?.is_none()
                {
                    removed.push(key);
                }
            }
        }
        if !removed.is_empty() {
            sync_directory(directory)?;
            for key in removed {
                txn.execute("DELETE FROM archive_file_cleanup WHERE path=?", [key])?;
            }
        }
    }
    txn.commit()?;
    Ok(())
}

/// In the current format update backups keep their own cold files. A legacy
/// database-only copy or a backup being copied can still depend on live paths.
fn legacy_backup_possible(c: &Config) -> Result<bool> {
    let root = c.storage.install_dir().join("backups");
    if let Some(meta) = metadata(&root)? {
        if !meta.is_dir() || is_link(&meta) {
            return Ok(true);
        }
    } else {
        return Ok(false);
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with("before-update-")
        {
            continue;
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if !meta.is_dir() || is_link(&meta) || metadata(&path.join("backup.incomplete"))?.is_some()
        {
            return Ok(true);
        }
        let marker = path.join("backup.complete.json");
        let Some(meta) = metadata(&marker)? else {
            return Ok(true);
        };
        if !meta.is_file() || is_link(&meta) {
            return Ok(true);
        }
        let complete =
            serde_json::from_slice::<serde_json::Value>(&fs::read(marker)?).is_ok_and(|value| {
                value["format"].as_u64() == Some(1)
                    && value["cold_segments"].as_u64().is_some()
                    && value["database"]
                        .as_str()
                        .is_some_and(|file| Path::new(file).parent() == Some(Path::new("database")))
            });
        if !complete {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn retire_superseded(
    c: &Config,
    s: &Store,
    directory: &Path,
    hook: &mut impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    let txn = s.conn.unchecked_transaction()?;
    let mut retired = Vec::new();
    for spec in TABLES {
        let candidates = txn
            .prepare(&format!(
                "SELECT generation,path,sha256 FROM cold_segments s WHERE table_name=? AND NOT EXISTS (SELECT 1 FROM {} k WHERE k.generation=s.generation)",
                index(spec)
            ))?
            .query_map([spec.name], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?
            .collect::<duckdb::Result<Vec<_>>>()?;
        for (generation, path, digest) in candidates {
            if Path::new(&path)
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    generated_name(name) == Some(Kind::Segment)
                        && manifest_path(&directory.join(name)) == path
                })
            {
                retired.push((generation, path, digest));
            }
        }
    }
    if retired.is_empty() || legacy_backup_possible(c)? {
        return Ok(());
    }
    for (generation, path, digest) in retired {
        txn.execute(
            "INSERT INTO archive_file_cleanup VALUES (?,?)",
            params![path, digest],
        )?;
        txn.execute("DELETE FROM cold_segments WHERE generation=?", [generation])?;
        txn.execute(
            "DELETE FROM cold_record_bounds WHERE generation=?",
            [generation],
        )?;
    }
    hook("before_retire_commit")?;
    txn.commit()?;
    hook("after_retire_commit")?;
    recover_files(c, s, directory)
}
