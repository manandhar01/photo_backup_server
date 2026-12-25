use chrono::Utc;
use mainstay::secret::Secret;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{fs, process::Command};

use crate::backup::services::{
    file_sync::{self, SyncStats, REMOVED_DIR},
    PgAddress,
};
use crate::errors::app_error::AppError;
use crate::storage::dtos::BackupRunDto;

/// How often the scheduler checks whether a backup is due.
const SCHEDULER_TICK: Duration = Duration::from_secs(60 * 60);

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
    /// Marks backups left running by a previous process as failed.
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

    /// Starts a backup in the background. Conflict if one is running.
    pub async fn spawn_backup(
        pool: sqlx::PgPool,
        upload_dir: PathBuf,
        config: BackupConfig,
    ) -> Result<i32, AppError> {
        let run_id = Self::start(&pool).await?;
        tokio::spawn(async move { Self::run(&pool, &upload_dir, &config, run_id).await });
        Ok(run_id)
    }

    /// Performs a backup started with `start` and records how it went.
    /// Returns whether it completed.
    pub async fn run(
        pool: &sqlx::PgPool,
        upload_dir: &Path,
        config: &BackupConfig,
        run_id: i32,
    ) -> bool {
        tracing::info!("Backup {run_id} started");

        match Self::back_up(upload_dir, config).await {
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
                    tracing::error!("Could not record that backup {run_id} completed: {e}");
                    return false;
                }
                true
            }
            Err(reason) => {
                tracing::error!("Backup {run_id} failed: {reason}");
                let recorded = sqlx::query!(
                    r#"update backup_runs set status = 'failed', finished_at = now(), error = $2
                       where id = $1"#,
                    run_id,
                    reason
                )
                .execute(pool)
                .await;
                if let Err(e) = recorded {
                    tracing::error!("Could not record that backup {run_id} failed: {e}");
                }
                false
            }
        }
    }

    /// The backup itself. Errors are messages fit to show users (no paths).
    async fn back_up(upload_dir: &Path, config: &BackupConfig) -> Result<SyncStats, String> {
        let db_dir = config.dir.join("db");
        fs::create_dir_all(&db_dir)
            .await
            .map_err(|e| format!("Couldn't create the backup folder: {e}"))?;

        // The database first: files uploaded during the copy are then extra
        // (harmless), never missing from a restore.
        Self::dump_database(config, &db_dir).await?;
        Self::prune_dumps(&db_dir, config.keep_dumps).await;

        let files = config.dir.join("files");
        let removed = config.dir.join(REMOVED_DIR);
        let keep_days = config.keep_removed_days;
        let upload_dir = upload_dir.to_path_buf();

        let stats = tokio::task::spawn_blocking(move || {
            let today = file_sync::today();
            let stats =
                file_sync::sync(&upload_dir, &files, &removed, today).map_err(|e| e.to_string())?;
            if let Err(e) = file_sync::purge_removed(&removed, keep_days, today) {
                tracing::warn!("Could not purge old removed files from the backup: {e}");
            }
            Ok::<_, String>(stats)
        })
        .await
        .map_err(|_| "The backup stopped unexpectedly".to_string())??;

        if let Err(e) = fs::write(config.dir.join("RESTORE.txt"), RESTORE_NOTES).await {
            tracing::warn!("Could not write RESTORE.txt: {e}");
        }

        Ok(stats)
    }

    /// Runs pg_dump into a `.part` file and renames it once complete.
    async fn dump_database(config: &BackupConfig, db_dir: &Path) -> Result<PathBuf, String> {
        let name = format!(
            "{DUMP_PREFIX}{}{DUMP_SUFFIX}",
            Utc::now().format("%Y%m%dT%H%M%S%.3fZ")
        );
        let path = db_dir.join(&name);
        let part = db_dir.join(format!("{name}.part"));

        let address = PgAddress::parse(config.database_url.expose())
            .ok_or("Copying the database failed: DATABASE_URL isn't a database address")?;
        let mut command = Command::new(&config.pg_dump);
        address.apply(&mut command);
        let output = command
            .arg("--format=custom")
            .arg("--no-owner")
            .arg("--file")
            .arg(&part)
            .stdin(Stdio::null())
            .output()
            .await
            .map_err(|e| {
                format!(
                    "Couldn't run {} to copy the database ({e}). Is PostgreSQL's pg_dump installed?",
                    config.pg_dump
                )
            })?;

        if !output.status.success() {
            let _ = fs::remove_file(&part).await;
            // pg_dump doesn't get the password where it could repeat it; this is for a
            // PG_DUMP_PATH that is a script and does.
            let stderr = address.redact(&String::from_utf8_lossy(&output.stderr));
            // The first line names the problem (e.g. a version mismatch).
            let first = stderr.lines().next().unwrap_or("unknown error").trim();
            tracing::error!("pg_dump failed: {stderr}");
            return Err(format!("Copying the database failed: {first}"));
        }

        fs::rename(&part, &path)
            .await
            .map_err(|e| format!("Couldn't save the database copy: {e}"))?;

        Ok(path)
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
                tracing::warn!("Could not remove old database copy {name}: {e}");
            }
        }
    }

    /// Runs a backup whenever `interval` has passed since the last completed
    /// one (checked hourly, and right away at startup).
    pub fn spawn_scheduler(
        pool: sqlx::PgPool,
        upload_dir: PathBuf,
        config: BackupConfig,
        interval: Duration,
    ) {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(SCHEDULER_TICK);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            loop {
                tick.tick().await;

                match Self::is_due(&pool, interval).await {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(e) => {
                        tracing::warn!("Could not check when the last backup ran: {e}");
                        continue;
                    }
                }

                match Self::start(&pool).await {
                    Ok(run_id) => {
                        Self::run(&pool, &upload_dir, &config, run_id).await;
                    }
                    Err(AppError::Conflict(_)) => {}
                    Err(e) => tracing::warn!("Could not start the backup: {e:?}"),
                }
            }
        });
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
