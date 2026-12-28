use anyhow::anyhow;
use chrono::Utc;
use mainstay::{
    cause::{self, Safe},
    secret::Secret,
};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{fs, process::Command};

use crate::app::AppState;
use crate::backup::services::{
    PgAddress,
    file_sync::{self, REMOVED_DIR, SyncError, SyncStats},
};
use crate::errors::app_error::AppError;
use crate::storage::dtos::BackupRunDto;
use crate::storage::services::{Folder, FolderService};
use crate::utility::program;

const DUMP_PREFIX: &str = "photo_backup-";
const DUMP_SUFFIX: &str = ".dump";

/// Written into the backup folder on every run, so whoever finds it later
/// knows how to use it.
const RESTORE_NOTES: &str = include_str!("restore_notes.txt");

#[derive(Debug, Clone)]
pub struct BackupConfig {
    /// Where backups go, ideally another disk.
    pub dir: PathBuf,
    /// Time between scheduled backups; `None` runs them only by hand.
    pub interval: Option<Duration>,
    /// Database dumps to keep (newest first).
    pub keep_dumps: usize,
    /// Days files deleted from the library stay in the backup's `removed/`.
    pub keep_removed_days: u32,
    /// The `pg_dump` program, by name or path.
    pub pg_dump: String,
    /// The server's own database address; see `PgAddress` for what `pg_dump` gets.
    pub database_url: Secret,
}

/// An error of [`BackupService::back_up`]: users are shown `what` and the system's reason.
fn failed(what: &'static str, e: std::io::Error) -> anyhow::Error {
    let shown = format!("{what}: {e}");
    anyhow::Error::new(e).context(what).context(shown)
}

fn sync_failed(e: SyncError) -> anyhow::Error {
    match e {
        SyncError::Io(e) => failed("Couldn't copy files", e),
        // The server's own words, with nothing but numbers in them.
        SyncError::Refused(_) | SyncError::Stopped => Safe(e.to_string()).into(),
    }
}

/// Copies the database and the upload folder into `BackupConfig::dir`:
///
/// ```text
/// db/photo_backup-<time>.dump   pg_dump archives, newest `keep_dumps` kept
/// files/                       a copy of the upload folder
/// removed/<date>/              files that left the upload folder that day,
///                              and previous copies of files that changed
/// RESTORE.txt                  how to restore
/// ```
pub struct BackupService {}

impl BackupService {
    /// Marks the running backup as failed: when the server stops, and at the next start in case
    /// it couldn't then.
    pub async fn mark_interrupted(pool: &sqlx::PgPool) -> Result<u64, sqlx::Error> {
        let result = sqlx::query!(
            r#"update backup_runs
               set status = 'failed', finished_at = now(),
                   error = 'Interrupted: the server stopped during the backup'
               where status = 'running'"#
        )
        .execute(pool)
        .await?;

        Ok(result.rows_affected())
    }

    /// Records a new running backup. Conflict if one is already running.
    pub async fn start(pool: &sqlx::PgPool) -> Result<i32, AppError> {
        sqlx::query_scalar!(r#"insert into backup_runs default values returning id"#)
            .fetch_one(pool)
            .await
            .map_err(|e| match AppError::from(e) {
                AppError::Conflict(_) => AppError::Conflict("A backup is already running".into()),
                other => other,
            })
    }

    /// Performs a backup started with `start` and records how it went.
    /// Returns whether it completed. It ends early when the server stops; what it copied until
    /// then is kept, so the next one has less to do.
    pub async fn run(state: &AppState, config: &BackupConfig, run_id: i32) -> bool {
        let pool = &state.db;
        tracing::info!("Backup {run_id} started");

        let result = tokio::select! {
            biased;
            () = state.stop.stopped() => None,
            result = Self::back_up(state, config) => Some(result),
        };
        let result = match result {
            Some(Err(_)) if program::is_stopping(&state.stop).await => None,
            result => result,
        };
        let Some(result) = result else {
            tracing::warn!("Backup {run_id} interrupted: the server is stopping");
            if let Err(e) = Self::mark_interrupted(pool).await {
                tracing::error!(
                    "Could not record that backup {run_id} was interrupted: {}",
                    cause::of_database(&e)
                );
            }
            return false;
        };
        match result {
            Ok(stats) => {
                tracing::info!(
                    "Backup {run_id} finished: {} file(s) copied ({} bytes), {} moved to removed/",
                    stats.files_copied,
                    stats.bytes_copied,
                    stats.files_removed
                );
                let recorded = sqlx::query!(
                    r#"update backup_runs
                       set status = 'completed', finished_at = now(),
                           files_copied = $2, bytes_copied = $3, files_removed = $4
                       where id = $1"#,
                    run_id,
                    stats.files_copied as i32,
                    stats.bytes_copied as i64,
                    stats.files_removed as i32
                )
                .execute(pool)
                .await;
                if let Err(e) = recorded {
                    tracing::error!(
                        "Could not record that backup {run_id} completed: {}",
                        cause::of_database(&e)
                    );
                    return false;
                }
                true
            }
            Err(e) => {
                tracing::error!("Backup {run_id} failed: {}", cause::of(&e));
                let recorded = sqlx::query!(
                    r#"update backup_runs set status = 'failed', finished_at = now(), error = $2
                       where id = $1"#,
                    run_id,
                    e.to_string()
                )
                .execute(pool)
                .await;
                if let Err(e) = recorded {
                    tracing::error!(
                        "Could not record that backup {run_id} failed: {}",
                        cause::of_database(&e)
                    );
                }
                false
            }
        }
    }

    /// The backup itself. The text of an error is fit to show users (no paths). The log gets less
    /// of it, by `cause::of`.
    async fn back_up(state: &AppState, config: &BackupConfig) -> anyhow::Result<SyncStats> {
        let reason = |e| match e {
            // The server's own words about a disk or the database.
            AppError::ServiceUnavailable(reason) => Safe(reason).into(),
            _ => anyhow!("The backup stopped unexpectedly"),
        };
        let uploads = state.check_uploads().await.map_err(reason)?;
        let backups = FolderService::check(&state.db, Folder::Backups, &config.dir)
            .await
            .map_err(reason)?;

        let db_dir = config.dir.join("db");
        fs::create_dir_all(&db_dir)
            .await
            .map_err(|e| failed("Couldn't create the backup folder", e))?;

        Self::remove_partial_dumps(&db_dir).await;
        // The database first: files uploaded during the copy are then extra
        // (harmless), never missing from a restore.
        Self::dump_database(config, &db_dir).await?;
        backups.check().await.map_err(reason)?;
        Self::prune_dumps(&db_dir, config.keep_dumps).await;

        let files = config.dir.join("files");
        let removed = config.dir.join(REMOVED_DIR);
        let keep_days = config.keep_removed_days;
        let upload_dir = state.upload_dir.clone();
        let stop = state.stop.clone();

        let stats = tokio::task::spawn_blocking(move || {
            let today = file_sync::today();
            // Before each file: either disk can go away in the middle.
            let go_on = || {
                if stop.is_stopped() {
                    return Err(SyncError::Stopped);
                }
                uploads
                    .check_blocking()
                    .and_then(|()| backups.check_blocking())
                    .map_err(SyncError::Refused)
            };
            let stats = file_sync::sync(&upload_dir, &files, &removed, today, &go_on)
                .map_err(sync_failed)?;
            // Also after the last one: a file on a missing disk only looks deleted.
            go_on().map_err(sync_failed)?;
            // Copied back with the files in a restore, it lets the server take them for its own.
            std::fs::create_dir_all(&files)
                .and_then(|()| uploads.copy_to(&files))
                .map_err(|e| failed("Couldn't copy files", e))?;
            if let Err(e) = file_sync::purge_removed(&removed, keep_days, today) {
                tracing::warn!(
                    "Could not purge old removed files from the backup: {}",
                    cause::of(&e.into())
                );
            }
            anyhow::Ok(stats)
        })
        .await
        .map_err(|_| anyhow!("The backup stopped unexpectedly"))??;

        if let Err(e) = fs::write(config.dir.join("RESTORE.txt"), RESTORE_NOTES).await {
            tracing::warn!("Could not write RESTORE.txt: {}", cause::of(&e.into()));
        }

        Ok(stats)
    }

    /// Runs pg_dump into a `.part` file and renames it once complete.
    async fn dump_database(config: &BackupConfig, db_dir: &Path) -> anyhow::Result<PathBuf> {
        let name = format!(
            "{DUMP_PREFIX}{}{DUMP_SUFFIX}",
            Utc::now().format("%Y%m%dT%H%M%S%.3fZ")
        );
        let path = db_dir.join(&name);
        let part = db_dir.join(format!("{name}.part"));

        let address = PgAddress::parse(config.database_url.expose()).ok_or_else(|| {
            anyhow!("Copying the database failed: DATABASE_URL isn't a database address")
        })?;
        let mut command = Command::new(&config.pg_dump);
        address.apply(&mut command);
        command
            .arg("--format=custom")
            .arg("--no-owner")
            .arg("--file")
            .arg(&part);
        let output = program::output(&mut command).await.map_err(|e| {
            let shown = format!(
                "Couldn't run {} to copy the database ({e}). Is PostgreSQL's pg_dump installed?",
                config.pg_dump
            );
            anyhow::Error::new(e)
                .context("Couldn't run pg_dump")
                .context(shown)
        })?;

        if !output.status.success() {
            let _ = fs::remove_file(&part).await;
            // pg_dump doesn't get the password where it could repeat it; this is for a
            // PG_DUMP_PATH that is a script and does.
            let stderr = address.redact(&String::from_utf8_lossy(&output.stderr));
            // The first line names the problem (e.g. a version mismatch).
            let first = stderr.lines().next().unwrap_or("unknown error").trim();
            let shown = format!("Copying the database failed: {first}");
            // It can quote what is in the database, so the log only says where to read it.
            let ended = format!(
                "pg_dump: {}. What it said is on the Storage page",
                output.status
            );
            return Err(anyhow::Error::new(Safe(ended))
                .context("Copying the database failed")
                .context(shown));
        }

        fs::rename(&part, &path)
            .await
            .map_err(|e| failed("Couldn't save the database copy", e))?;

        Ok(path)
    }

    /// Removes what a backup that was cut off left of its dump. Only one runs at a time.
    async fn remove_partial_dumps(db_dir: &Path) {
        let Ok(mut entries) = fs::read_dir(db_dir).await else {
            return;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            let dump = name.strip_suffix(".part").unwrap_or_default();
            if dump.starts_with(DUMP_PREFIX)
                && dump.ends_with(DUMP_SUFFIX)
                && let Err(e) = fs::remove_file(entry.path()).await
            {
                tracing::warn!(
                    "Could not remove unfinished database copy {name}: {}",
                    cause::of(&e.into())
                );
            }
        }
    }

    /// Keeps the newest `keep` dumps. Only files this service names are touched.
    async fn prune_dumps(db_dir: &Path, keep: usize) {
        let Ok(mut entries) = fs::read_dir(db_dir).await else {
            return;
        };

        let mut dumps = Vec::new();
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(DUMP_PREFIX) && name.ends_with(DUMP_SUFFIX) {
                dumps.push(name);
            }
        }

        // Timestamped names sort oldest first.
        dumps.sort();
        let excess = dumps.len().saturating_sub(keep.max(1));
        for name in &dumps[..excess] {
            if let Err(e) = fs::remove_file(db_dir.join(name)).await {
                tracing::warn!(
                    "Could not remove old database copy {name}: {}",
                    cause::of(&e.into())
                );
            }
        }
    }

    /// Runs a backup if BACKUP_INTERVAL_HOURS have passed since the last completed one.
    pub async fn run_if_due(state: &AppState) -> Result<(), AppError> {
        let Some(config) = &state.backup else {
            return Ok(());
        };
        let Some(interval) = config.interval else {
            return Ok(());
        };
        if !Self::is_due(&state.db, interval).await? {
            return Ok(());
        }
        match Self::start(&state.db).await {
            Ok(run_id) => {
                Self::run(state, config, run_id).await;
                Ok(())
            }
            Err(AppError::Conflict(_)) => Ok(()), // started by hand; let it finish
            Err(e) => Err(e),
        }
    }

    async fn is_due(pool: &sqlx::PgPool, interval: Duration) -> Result<bool, sqlx::Error> {
        let last = sqlx::query_scalar!(
            r#"select max(started_at) from backup_runs where status = 'completed'"#
        )
        .fetch_one(pool)
        .await?;

        let interval = chrono::Duration::from_std(interval).unwrap_or(chrono::Duration::MAX);

        Ok(match last {
            Some(started) => Utc::now() - started >= interval,
            None => true,
        })
    }

    pub async fn running(pool: &sqlx::PgPool) -> Result<Option<BackupRunDto>, sqlx::Error> {
        sqlx::query_as!(
            BackupRunDto,
            r#"select id, status, started_at, finished_at, files_copied, bytes_copied,
                      files_removed, error
               from backup_runs where status = 'running' order by id desc limit 1"#
        )
        .fetch_optional(pool)
        .await
    }

    pub async fn last_finished(pool: &sqlx::PgPool) -> Result<Option<BackupRunDto>, sqlx::Error> {
        sqlx::query_as!(
            BackupRunDto,
            r#"select id, status, started_at, finished_at, files_copied, bytes_copied,
                      files_removed, error
               from backup_runs where status <> 'running' order by id desc limit 1"#
        )
        .fetch_optional(pool)
        .await
    }

    pub async fn last_success_at(
        pool: &sqlx::PgPool,
    ) -> Result<Option<chrono::DateTime<Utc>>, sqlx::Error> {
        sqlx::query_scalar!(
            r#"select max(finished_at) from backup_runs where status = 'completed'"#
        )
        .fetch_one(pool)
        .await
    }
}
