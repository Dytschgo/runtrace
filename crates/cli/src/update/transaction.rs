use super::{Backup, VERSION, backup, completed_backup_time};
use crate::control;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use t3ui_core::{compression::checksum, config::Config};

#[derive(Deserialize, Serialize)]
struct Pending {
    previous: String,
    target: String,
    database: PathBuf,
    phase: Phase,
}

#[derive(Deserialize, Serialize)]
enum Phase {
    Prepared,
    Trial {
        backup: Option<Backup>,
        fingerprint: DatabaseFingerprint,
    },
    Restored {
        reason: String,
        database_restored: bool,
    },
    Committed,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
struct DatabaseFingerprint {
    database: Option<String>,
    wal: Option<String>,
}

impl DatabaseFingerprint {
    fn read(database: &Path) -> Result<Self> {
        fn digest(path: &Path) -> Result<Option<String>> {
            Ok(if path.try_exists()? {
                Some(checksum(path)?)
            } else {
                None
            })
        }
        Ok(Self {
            database: digest(database)?,
            wal: digest(&wal_path(database))?,
        })
    }
}

pub(super) struct Installation<'a> {
    config: &'a Config,
    exe: PathBuf,
    _lock: File,
}

impl<'a> Installation<'a> {
    pub(super) fn open(config: &'a Config) -> Result<Self> {
        let exe = installed_executable()?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(exe.with_extension("update.lock"))?;
        lock.try_lock()
            .context("Another Runtrace start or update is in progress")?;
        #[cfg(windows)]
        for extension in ["update-old.exe", "update-failed.exe"] {
            let _ = fs::remove_file(exe.with_extension(extension));
        }
        Ok(Self {
            config,
            exe,
            _lock: lock,
        })
    }

    fn previous(&self) -> PathBuf {
        previous_path(&self.exe)
    }

    fn journal(&self) -> PathBuf {
        journal_path(&self.exe)
    }

    pub(super) fn apply(
        &self,
        config_path: &Path,
        tag: &str,
        binary: &[u8],
        restart: bool,
    ) -> Result<()> {
        let staged = self.exe.with_extension("update-download");
        write_staged(&staged, binary, Some(&self.exe))?;
        atomic_copy(&self.exe, &self.previous())?;
        let mut pending = Pending {
            previous: VERSION.to_owned(),
            target: tag.trim_start_matches('v').to_owned(),
            database: std::path::absolute(&self.config.storage.duckdb_path)?,
            phase: Phase::Prepared,
        };
        write_json(&self.journal(), &pending)?;

        if let Err(error) = self.install(config_path, &staged, &mut pending, restart) {
            let reason = format!("{error:#}");
            pending = read_json(&self.journal())?.context("The update journal disappeared")?;
            if matches!(pending.phase, Phase::Committed) {
                return Err(error.context("The candidate passed verification. Runtrace will finalize the update on the next start"));
            }
            self.rollback(config_path, &mut pending, &reason)
                .with_context(|| {
                    format!("Update failed ({reason}) and recovery could not finish")
                })?;
            bail!(
                "Update failed ({reason}). Runtrace {} was restored and is healthy.",
                pending.previous
            );
        }
        println!("Updated Runtrace {VERSION} to {tag}. Health verification passed.");
        Ok(())
    }

    fn install(
        &self,
        config_path: &Path,
        staged: &Path,
        pending: &mut Pending,
        restart: bool,
    ) -> Result<()> {
        let was_running = control::stop(self.config)?;
        let fingerprint = DatabaseFingerprint::read(&pending.database)?;
        let backup = backup(self.config, &pending.target)?;
        pending.phase = Phase::Trial {
            backup,
            fingerprint,
        };
        write_json(&self.journal(), &pending)?;
        swap_executable(staged, &self.exe, "update-old.exe")
            .context("Could not install the candidate executable")?;
        self.start_verified(config_path, &pending.target, true)?;
        if !was_running && !restart {
            control::stop(self.config)?;
        }
        // Persist the verdict before making the report visible or releasing the trial supervisor.
        pending.phase = Phase::Committed;
        write_json(&self.journal(), &pending)?;
        self.finish(pending, "installed", None, false)
    }

    pub(super) fn recover(&self, config_path: &Path) -> Result<bool> {
        let Some(mut pending) = read_json::<Pending>(&self.journal())? else {
            return Ok(false);
        };
        ensure!(
            pending.database == std::path::absolute(&self.config.storage.duckdb_path)?,
            "An unfinished update belongs to another database. Start Runtrace with its original settings."
        );
        match pending.phase {
            Phase::Committed => {
                self.finish(&pending, "installed", None, false)?;
                Ok(false)
            }
            _ => {
                self.rollback(config_path, &mut pending, "The update was interrupted")?;
                println!(
                    "Recovered interrupted update. Runtrace {} is healthy.",
                    pending.previous
                );
                Ok(true)
            }
        }
    }

    fn rollback(&self, config_path: &Path, pending: &mut Pending, reason: &str) -> Result<()> {
        let result = self.restore_and_start(config_path, pending, reason);
        if let Err(error) = &result {
            let detail = format!("{reason}. Recovery error: {error:#}");
            let database_restored = matches!(
                pending.phase,
                Phase::Restored {
                    database_restored: true,
                    ..
                }
            );
            self.record(
                &pending.previous,
                &pending.target,
                "rollback_failed",
                Some(&detail),
                database_restored,
            )?;
        }
        result
    }

    fn restore_and_start(
        &self,
        config_path: &Path,
        pending: &mut Pending,
        reason: &str,
    ) -> Result<()> {
        if !matches!(pending.phase, Phase::Restored { .. }) {
            control::stop(self.config)?;
            let database_restored = match &pending.phase {
                Phase::Trial {
                    backup,
                    fingerprint,
                } if DatabaseFingerprint::read(&pending.database)? != *fingerprint
                    || backup.as_ref().is_some_and(|backup| {
                        backup.cold_sources.iter().any(|(path, expected)| {
                            !checksum(path).is_ok_and(|actual| actual == *expected)
                        })
                    }) =>
                {
                    restore_database(
                        &pending.database,
                        backup.as_ref().map(|backup| backup.database.as_path()),
                    )?;
                    true
                }
                _ => false,
            };
            let previous = self.previous();
            if !self.exe.try_exists()? || checksum(&self.exe)? != checksum(&previous)? {
                let staged = self.exe.with_extension("update-rollback");
                copy_staged(&previous, &staged)?;
                swap_executable(&staged, &self.exe, "update-failed.exe")
                    .context("Could not restore the previous executable")?;
            }
            // Retrying startup after this point must preserve writes made by the restored service.
            pending.phase = Phase::Restored {
                reason: reason.to_owned(),
                database_restored,
            };
            write_json(&self.journal(), &pending)?;
        }
        let Phase::Restored {
            reason,
            database_restored,
        } = &pending.phase
        else {
            unreachable!()
        };
        if !control::running(self.config)
            .is_some_and(|health| health["ready"] == true && health["version"] == pending.previous)
        {
            control::stop(self.config)?;
            self.start_verified(config_path, &pending.previous, false)?;
        }
        self.finish(pending, "rolled_back", Some(reason), *database_restored)
    }

    fn start_verified(&self, config_path: &Path, version: &str, trial: bool) -> Result<()> {
        let journal = self.journal();
        let (mut supervisor, log) = control::start_supervisor(
            self.config,
            config_path,
            &self.exe,
            trial.then_some(journal.as_path()),
        )?;
        let startup = Instant::now();
        let timeout = Duration::from_secs(self.config.update.health_startup_seconds);
        let grace = Duration::from_secs(if trial {
            self.config.update.health_grace_seconds
        } else {
            0
        });
        let mut ready_since = None;
        loop {
            if let Some(status) = supervisor.try_wait()? {
                bail!(
                    "Runtrace {version} exited during verification ({status}). See {}",
                    log.display()
                );
            }
            let health = control::running(self.config);
            if let Some(health) = health {
                ensure!(
                    health["version"] == version,
                    "Expected Runtrace {version}, but readiness reported {}",
                    health["version"]
                );
                if health["ready"] == true {
                    let pid = health["pid"]
                        .as_u64()
                        .context("Readiness has no process ID")?;
                    if control::supervised_pid(self.config) == Some(pid) {
                        let (began, first_pid) =
                            ready_since.get_or_insert_with(|| (Instant::now(), pid));
                        ensure!(
                            *first_pid == pid,
                            "Runtrace restarted during the health grace period"
                        );
                        ensure!(
                            supervisor.try_wait()?.is_none(),
                            "Runtrace exited during verification. See {}",
                            log.display()
                        );
                        if began.elapsed() >= grace {
                            return Ok(());
                        }
                    } else if ready_since.is_some() {
                        bail!("Readiness changed to a different process during verification");
                    }
                } else if ready_since.is_some() {
                    bail!("Runtrace {version} stopped reporting ready during verification");
                }
            } else if ready_since.is_some() {
                bail!("Runtrace {version} stopped answering readiness during verification");
            }
            if ready_since.is_none() && startup.elapsed() >= timeout {
                bail!(
                    "Runtrace {version} did not become ready. See {}",
                    log.display()
                );
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn finish(
        &self,
        pending: &Pending,
        state: &str,
        reason: Option<&str>,
        database_restored: bool,
    ) -> Result<()> {
        self.record(
            &pending.previous,
            &pending.target,
            state,
            reason,
            database_restored,
        )?;
        remove_if_exists(&self.journal())?;
        sync_parent(&self.journal())?;
        let _ = remove_if_exists(&self.exe.with_extension("update-download"));
        Ok(())
    }

    pub(super) fn record_rejection(&self, tag: &str, reason: &str) -> Result<()> {
        self.record(
            VERSION,
            tag.trim_start_matches('v'),
            "rejected",
            Some(reason),
            false,
        )
    }

    fn record(
        &self,
        previous: &str,
        target: &str,
        state: &str,
        reason: Option<&str>,
        database_restored: bool,
    ) -> Result<()> {
        fs::create_dir_all(control::run_dir(self.config))?;
        write_json(
            &result_path(self.config),
            &json!({
                "state": state,
                "previous": previous,
                "target": target,
                "reason": reason,
                "database_restored": database_restored,
                "finished_at": chrono::Utc::now().to_rfc3339(),
            }),
        )
    }
}

pub fn start(config: &Config, config_path: &Path, open_after: bool) -> Result<()> {
    let install = match Installation::open(config) {
        // An in-place update requires a writable program directory. A read-only
        // installation can still start normally when it has no update to recover.
        Err(error)
            if error.downcast_ref::<std::io::Error>().is_some_and(|io| {
                matches!(
                    io.kind(),
                    ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
                )
            }) && !journal_path(&installed_executable()?).try_exists()? =>
        {
            return control::start(config, config_path, open_after);
        }
        result => result?,
    };
    if install.recover(config_path)? {
        if open_after {
            control::open(config)?;
        }
        return Ok(());
    }
    if std::env::current_exe()? != install.exe {
        // The Windows launcher can select the recovery copy just as an updater
        // commits. Let the installed program handle any ordinary start.
        let executable = install.exe.clone();
        drop(install);
        let mut start = t3ui_core::background_command(executable);
        start.arg("start").arg("--config").arg(config_path);
        if open_after {
            start.arg("--open");
        }
        ensure!(
            start.status()?.success(),
            "The installed program could not start"
        );
        return Ok(());
    }
    control::start(config, config_path, open_after)
}

pub fn installation_report(config: &Config) -> Value {
    let pending = installed_executable().and_then(|exe| read_json::<Pending>(&journal_path(&exe)));
    let last = read_json::<Value>(&result_path(config));
    json!({
        "pending": pending.ok().flatten().map(|update| json!({
            "previous": update.previous,
            "target": update.target,
        })),
        "last": last.ok().flatten(),
    })
}

fn journal_path(exe: &Path) -> PathBuf {
    exe.with_extension("update.json")
}

fn previous_path(exe: &Path) -> PathBuf {
    exe.with_extension(if cfg!(windows) {
        "previous.exe"
    } else {
        "previous"
    })
}

fn installed_executable() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let previous_suffix = if cfg!(windows) {
        ".previous.exe"
    } else {
        ".previous"
    };
    if let Some(filename) = exe.file_name().and_then(|name| name.to_str())
        && let Some(stem) = filename.strip_suffix(previous_suffix)
    {
        let installed = exe.with_file_name(format!("{stem}{}", std::env::consts::EXE_SUFFIX));
        if installed.try_exists()? || journal_path(&installed).try_exists()? {
            return Ok(installed);
        }
    }
    Ok(exe)
}

fn result_path(config: &Config) -> PathBuf {
    control::run_dir(config).join("runtrace.update-result.json")
}

fn wal_path(database: &Path) -> PathBuf {
    let mut wal = database.as_os_str().to_owned();
    wal.push(".wal");
    PathBuf::from(wal)
}

fn restore_database(database: &Path, backup: Option<&Path>) -> Result<()> {
    if let Some(backup) = backup {
        let generation = backup
            .parent()
            .and_then(Path::parent)
            .context("Invalid backup path")?;
        ensure!(
            completed_backup_time(generation).is_some(),
            "The pre-update database backup is incomplete"
        );
        let mut staged = database.as_os_str().to_owned();
        staged.push(".update-restore");
        let staged = PathBuf::from(staged);
        copy_staged(backup, &staged)?;
        remove_if_exists(&wal_path(database))?;
        fs::rename(staged, database)?;
        sync_parent(database)?;
    } else {
        remove_if_exists(&wal_path(database))?;
        remove_if_exists(database)?;
    }
    Ok(())
}

fn remove_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes).with_context(|| {
            format!("Invalid update state in {}", path.display())
        })?)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn sync_parent(path: &Path) -> Result<()> {
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        File::open(parent)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn write_staged(path: &Path, bytes: &[u8], permissions_from: Option<&Path>) -> Result<()> {
    let mut file = File::create(path)?;
    if let Some(source) = permissions_from {
        file.set_permissions(fs::metadata(source)?.permissions())?;
    }
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

fn copy_staged(source: &Path, stage: &Path) -> Result<()> {
    fs::copy(source, stage)?;
    OpenOptions::new().write(true).open(stage)?.sync_all()?;
    Ok(())
}

fn atomic_copy(source: &Path, destination: &Path) -> Result<()> {
    let staged = destination.with_extension("update-copy");
    copy_staged(source, &staged)?;
    fs::rename(staged, destination)?;
    sync_parent(destination)
}

fn write_json(path: &Path, data: &impl Serialize) -> Result<()> {
    let staged = path.with_extension("tmp");
    write_staged(&staged, &serde_json::to_vec(data)?, None)?;
    fs::rename(staged, path)?;
    sync_parent(path)
}

fn swap_executable(staged: &Path, exe: &Path, _retired_extension: &str) -> Result<()> {
    #[cfg(windows)]
    if exe.try_exists()? {
        // Windows can rename the running image away, but cannot overwrite it.
        match fs::rename(staged, exe) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == ErrorKind::PermissionDenied => {
                let retired = exe.with_extension(_retired_extension);
                fs::rename(exe, &retired)?;
                fs::rename(staged, exe)?;
                let _ = fs::remove_file(retired);
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        }
    }
    fs::rename(staged, exe)?;
    sync_parent(exe)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wal_only_change_requires_restoring_the_database() {
        let temporary = tempfile::tempdir().unwrap();
        let database = temporary.path().join("history.duckdb");
        let backup = temporary
            .path()
            .join("before-update-fixture/database/history.duckdb");
        let generation = backup.parent().unwrap().parent().unwrap();
        fs::create_dir_all(backup.parent().unwrap()).unwrap();
        fs::write(&backup, b"before").unwrap();
        fs::write(
            generation.join("backup.complete.json"),
            br#"{"format":1,"database":"database/history.duckdb"}"#,
        )
        .unwrap();
        fs::write(&database, b"before").unwrap();
        let original = DatabaseFingerprint::read(&database).unwrap();
        fs::write(wal_path(&database), b"after").unwrap();
        assert!(DatabaseFingerprint::read(&database).unwrap() != original);

        restore_database(&database, Some(&backup)).unwrap();
        assert!(DatabaseFingerprint::read(&database).unwrap() == original);
        assert_eq!(fs::read(backup).unwrap(), b"before");
    }

    #[test]
    fn a_candidate_database_is_removed_if_no_database_existed_before_the_update() {
        let temporary = tempfile::tempdir().unwrap();
        let database = temporary.path().join("history.duckdb");
        let original = DatabaseFingerprint::read(&database).unwrap();
        fs::write(&database, b"new database").unwrap();
        fs::write(wal_path(&database), b"new wal").unwrap();

        restore_database(&database, None).unwrap();
        restore_database(&database, None).unwrap();
        assert!(DatabaseFingerprint::read(&database).unwrap() == original);
    }
}
