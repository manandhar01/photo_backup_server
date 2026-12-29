use mainstay::cause;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use tokio::fs;
use uuid::Uuid;

use crate::app::AppState;
use crate::errors::app_error::AppError;
use crate::media::services::FileService;
use crate::storage::dtos::{IntegrityIssueDto, IssuesDto, ScanDto};
use crate::storage::services::{Folder, FolderService};

/// Files newer than this are never reported as orphans: an upload writes its
/// file shortly before the media row that points to it.
const ORPHAN_GRACE: Duration = Duration::from_secs(60 * 60);

/// How often a running scan saves its progress.
const PROGRESS_EVERY: usize = 25;

/// Most issues returned by the status endpoint.
pub const MAX_ISSUES_LISTED: i64 = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueKind {
    /// The media's file is gone or unreadable.
    Missing,
    /// The file's size or SHA-256 no longer matches what was uploaded.
    Corrupted,
    /// A file in a user's folder that no media points to.
    Orphan,
}

impl IssueKind {
    pub fn as_str(self) -> &'static str {
        match self {
            IssueKind::Missing => "missing",
            IssueKind::Corrupted => "corrupted",
            IssueKind::Orphan => "orphan",
        }
    }
}

/// A problem with one stored file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileProblem {
    pub kind: IssueKind,
    pub detail: String,
}

/// One media file to verify.
struct MediaToCheck {
    id: i32,
    user_id: i32,
    filepath: String,
    filename: String,
    size: Option<i64>,
    hash: Option<String>,
}

/// Re-hashes every stored original and compares it with the hash recorded at
/// upload, and looks for files no media points to.
///
/// A scan's problems are stored as `integrity_issues`. Only the latest
/// completed scan's are kept, so they always describe one full pass.
pub struct IntegrityService {}

impl IntegrityService {
    /// Marks the running scan as failed: when the server stops, and at the next start in case
    /// it couldn't then.
    pub async fn mark_interrupted(pool: &sqlx::PgPool) -> Result<u64, sqlx::Error> {
        let result = sqlx::query!(
            r#"update integrity_scans
               set status = 'failed', finished_at = now(),
                   error = 'Interrupted: the server stopped during the scan'
               where status = 'running'"#
        )
        .execute(pool)
        .await?;

        Ok(result.rows_affected())
    }

    /// Records a new running scan. Conflict if one is already running.
    pub async fn start(pool: &sqlx::PgPool) -> Result<i32, AppError> {
        sqlx::query_scalar!(r#"insert into integrity_scans default values returning id"#)
            .fetch_one(pool)
            .await
            .map_err(|e| match AppError::from(e) {
                AppError::Conflict(_) => AppError::Conflict("A scan is already running".into()),
                other => other,
            })
    }

    /// Checks every file for a scan started with `start`, then records it as
    /// completed (or failed). Returns whether it completed. It ends early when the server
    /// stops; the next one starts from the beginning.
    pub async fn run(state: &AppState, scan_id: i32) -> bool {
        let pool = &state.db;
        tracing::info!("Integrity scan {scan_id} started");

        let result = tokio::select! {
            biased;
            () = state.stop.stopped() => {
                tracing::warn!("Integrity scan {scan_id} interrupted: the server is stopping");
                if let Err(e) = Self::mark_interrupted(pool).await {
                    tracing::error!("Could not record that scan {scan_id} was interrupted: {}", cause::of_database(&e));
                }
                return false;
            }
            result = Self::check_all(pool, &state.upload_dir, scan_id) => result,
        };
        match result {
            Ok((checked, issues)) => {
                tracing::info!(
                    "Integrity scan {scan_id} finished: {checked} file(s) checked, {issues} problem(s)"
                );
                true
            }
            Err(e) => {
                tracing::error!("Integrity scan {scan_id} failed: {}", e.for_log());
                let reason = match e {
                    AppError::ServiceUnavailable(reason) => reason,
                    _ => "The scan stopped because of a server error".into(),
                };
                let recorded = sqlx::query!(
                    r#"update integrity_scans
                       set status = 'failed', finished_at = now(), error = $2
                       where id = $1"#,
                    scan_id,
                    reason
                )
                .execute(pool)
                .await;
                if let Err(e) = recorded {
                    tracing::error!(
                        "Could not record that scan {scan_id} failed: {}",
                        cause::of_database(&e)
                    );
                }
                false
            }
        }
    }

    /// Runs a scan if INTEGRITY_SCAN_INTERVAL has passed since the last completed one.
    pub async fn run_if_due(state: &AppState) -> Result<(), AppError> {
        let Some(interval) = state.integrity_scan_interval else {
            return Ok(());
        };
        if !Self::is_due(&state.db, interval).await? {
            return Ok(());
        }
        match Self::start(&state.db).await {
            Ok(scan_id) => {
                Self::run(state, scan_id).await;
                Ok(())
            }
            Err(AppError::Conflict(_)) => Ok(()), // started by hand; let it finish
            Err(e) => Err(e),
        }
    }

    async fn is_due(pool: &sqlx::PgPool, interval: Duration) -> Result<bool, sqlx::Error> {
        let last = sqlx::query_scalar!(
            r#"select max(started_at) from integrity_scans where status = 'completed'"#
        )
        .fetch_one(pool)
        .await?;

        let interval = chrono::Duration::from_std(interval).unwrap_or(chrono::Duration::MAX);

        Ok(match last {
            Some(started) => chrono::Utc::now() - started >= interval,
            None => true,
        })
    }

    /// Returns (files checked, problems found).
    async fn check_all(
        pool: &sqlx::PgPool,
        upload_dir: &Path,
        scan_id: i32,
    ) -> Result<(usize, usize), AppError> {
        // Trashed media is included: it can still be restored, so it must be intact.
        let media = sqlx::query_as!(
            MediaToCheck,
            r#"select distinct on (m.id) m.id, m.user_id, m.filepath, m.filename,
                      mm.size as "size?", mm.hash as "hash?"
               from media m
               left join media_metadata mm on mm.media_id = m.id and mm.deleted_at is null
               where m.deleted_at is null
               order by m.id, mm.id"#
        )
        .fetch_all(pool)
        .await?;

        sqlx::query!(
            r#"update integrity_scans set total = $2 where id = $1"#,
            scan_id,
            media.len() as i32
        )
        .execute(pool)
        .await?;

        let disk = FolderService::check(pool, Folder::Uploads, upload_dir).await?;
        let mut issues = 0;

        for (i, item) in media.iter().enumerate() {
            let problem =
                Self::check_file(PathBuf::from(&item.filepath), item.size, item.hash.clone()).await;

            if let Some(problem) = problem {
                // Without the disk every file would be missing.
                disk.check().await?;
                Self::record_issue(
                    pool,
                    scan_id,
                    item.user_id,
                    Some(item.id),
                    &item.filepath,
                    &problem,
                )
                .await?;
                issues += 1;
            }

            if (i + 1) % PROGRESS_EVERY == 0 {
                sqlx::query!(
                    r#"update integrity_scans set checked = $2 where id = $1"#,
                    scan_id,
                    (i + 1) as i32
                )
                .execute(pool)
                .await?;
            }
        }

        issues += Self::find_orphans(pool, upload_dir, scan_id, &media).await?;
        disk.check().await?;

        // Swap in this scan's issues in one step, so readers never see a mix.
        let mut tx = pool.begin().await?;
        sqlx::query!(
            r#"update integrity_scans
               set status = 'completed', finished_at = now(), checked = total
               where id = $1"#,
            scan_id
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query!(
            r#"delete from integrity_issues where scan_id <> $1"#,
            scan_id
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        Ok((media.len(), issues))
    }

    /// Reports files directly in each user's folder that no media points to.
    /// Sub-folders (thumbnails, previews, temp) and hidden files are skipped.
    async fn find_orphans(
        pool: &sqlx::PgPool,
        upload_dir: &Path,
        scan_id: i32,
        media: &[MediaToCheck],
    ) -> Result<usize, AppError> {
        let mut known: HashMap<i32, HashSet<String>> = HashMap::new();
        for item in media {
            let names = known.entry(item.user_id).or_default();
            names.insert(item.filename.clone());
            if let Some(name) = Path::new(&item.filepath).file_name() {
                names.insert(name.to_string_lossy().into_owned());
            }
        }

        let users = sqlx::query!(r#"select id, uuid from sys_users"#)
            .fetch_all(pool)
            .await?;

        let mut found = 0;
        let empty = HashSet::new();

        for user in users {
            let names = known.get(&user.id).unwrap_or(&empty);

            for path in Self::orphan_candidates(upload_dir, user.uuid, names).await {
                let problem = FileProblem {
                    kind: IssueKind::Orphan,
                    detail: "No media in the library points to this file".into(),
                };
                Self::record_issue(
                    pool,
                    scan_id,
                    user.id,
                    None,
                    &path.to_string_lossy(),
                    &problem,
                )
                .await?;
                found += 1;
            }
        }

        Ok(found)
    }

    async fn orphan_candidates(
        upload_dir: &Path,
        user_uuid: Uuid,
        known: &HashSet<String>,
    ) -> Vec<PathBuf> {
        let mut orphans = Vec::new();

        let Ok(mut entries) = fs::read_dir(upload_dir.join(user_uuid.to_string())).await else {
            return orphans; // no folder: the user never uploaded anything
        };

        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || known.contains(&name) {
                continue;
            }

            let Ok(metadata) = fs::symlink_metadata(entry.path()).await else {
                continue; // removed concurrently
            };
            if !metadata.is_file() {
                continue;
            }

            let age = metadata
                .modified()
                .ok()
                .and_then(|m| SystemTime::now().duration_since(m).ok())
                .unwrap_or_default();
            if age < ORPHAN_GRACE {
                continue;
            }

            orphans.push(entry.path());
        }

        orphans.sort();
        orphans
    }

    async fn record_issue(
        pool: &sqlx::PgPool,
        scan_id: i32,
        user_id: i32,
        media_id: Option<i32>,
        path: &str,
        problem: &FileProblem,
    ) -> Result<(), sqlx::Error> {
        sqlx::query!(
            r#"insert into integrity_issues (scan_id, user_id, media_id, kind, path, detail)
               values ($1, $2, $3, $4, $5, $6)"#,
            scan_id,
            user_id,
            media_id,
            problem.kind.as_str(),
            path,
            problem.detail
        )
        .execute(pool)
        .await?;

        Ok(())
    }

    /// Checks one stored file against the size and SHA-256 recorded at upload.
    /// Hashing is blocking, so it runs off the async runtime.
    pub async fn check_file(
        path: PathBuf,
        size: Option<i64>,
        hash: Option<String>,
    ) -> Option<FileProblem> {
        tokio::task::spawn_blocking(move || Self::check_file_blocking(&path, size, hash.as_deref()))
            .await
            .unwrap_or_else(|_| {
                Some(FileProblem {
                    kind: IssueKind::Missing,
                    detail: "The file could not be checked".into(),
                })
            })
    }

    fn check_file_blocking(
        path: &Path,
        size: Option<i64>,
        hash: Option<&str>,
    ) -> Option<FileProblem> {
        let problem = |kind, detail: String| Some(FileProblem { kind, detail });

        let metadata = match std::fs::metadata(path) {
            Ok(m) if m.is_file() => m,
            Ok(_) => return problem(IssueKind::Missing, "Not a regular file".into()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return problem(IssueKind::Missing, "The file is gone from disk".into());
            }
            Err(e) => return problem(IssueKind::Missing, format!("The file can't be read: {e}")),
        };

        if let Some(expected) = size
            && metadata.len() != expected as u64
        {
            return problem(
                IssueKind::Corrupted,
                format!(
                    "Size is {} bytes; it was {expected} bytes when uploaded",
                    metadata.len()
                ),
            );
        }

        if let Some(expected) = hash {
            match FileService::generate_file_hash(path) {
                Ok(actual) if actual == expected => {}
                Ok(_) => {
                    return problem(
                        IssueKind::Corrupted,
                        "The contents have changed since upload (checksum mismatch)".into(),
                    );
                }
                Err(_) => {
                    return problem(IssueKind::Missing, "The file can't be read".into());
                }
            }
        }

        None
    }

    /// Forgets the issues of one media item, e.g. after it was repaired.
    pub async fn clear_media_issues(
        db: impl sqlx::PgExecutor<'_>,
        media_id: i32,
    ) -> Result<(), sqlx::Error> {
        sqlx::query!(
            r#"delete from integrity_issues where media_id = $1"#,
            media_id
        )
        .execute(db)
        .await?;

        Ok(())
    }

    pub async fn running_scan(pool: &sqlx::PgPool) -> Result<Option<ScanDto>, sqlx::Error> {
        sqlx::query_as!(
            ScanDto,
            r#"select id, status, started_at, finished_at, total, checked, error
               from integrity_scans where status = 'running'
               order by id desc limit 1"#
        )
        .fetch_optional(pool)
        .await
    }

    pub async fn last_finished_scan(pool: &sqlx::PgPool) -> Result<Option<ScanDto>, sqlx::Error> {
        sqlx::query_as!(
            ScanDto,
            r#"select id, status, started_at, finished_at, total, checked, error
               from integrity_scans where status <> 'running'
               order by id desc limit 1"#
        )
        .fetch_optional(pool)
        .await
    }

    pub async fn last_completed_scan(pool: &sqlx::PgPool) -> Result<Option<ScanDto>, sqlx::Error> {
        sqlx::query_as!(
            ScanDto,
            r#"select id, status, started_at, finished_at, total, checked, error
               from integrity_scans where status = 'completed'
               order by id desc limit 1"#
        )
        .fetch_optional(pool)
        .await
    }

    /// The user's problems from scan `scan_id`, ignoring media deleted since.
    pub async fn issues_for_user(
        pool: &sqlx::PgPool,
        scan_id: i32,
        user_id: i32,
    ) -> Result<IssuesDto, sqlx::Error> {
        let counts = sqlx::query!(
            r#"select i.kind, count(*) as "count!"
               from integrity_issues i
               left join media m on m.id = i.media_id
               where i.scan_id = $1 and i.user_id = $2
                 and (i.media_id is null or m.deleted_at is null)
               group by i.kind"#,
            scan_id,
            user_id
        )
        .fetch_all(pool)
        .await?;

        let rows = sqlx::query!(
            r#"select i.id, i.kind, i.media_id, i.path, i.detail, i.created_at,
                      coalesce(m.trashed_at is not null, false) as "in_trash!",
                      (select mm.original_filename from media_metadata mm
                       where mm.media_id = m.id and mm.deleted_at is null
                       order by mm.id limit 1) as original_filename
               from integrity_issues i
               left join media m on m.id = i.media_id
               where i.scan_id = $1 and i.user_id = $2
                 and (i.media_id is null or m.deleted_at is null)
               order by i.kind = 'orphan', i.id
               limit $3"#,
            scan_id,
            user_id,
            MAX_ISSUES_LISTED
        )
        .fetch_all(pool)
        .await?;

        let mut issues = IssuesDto::default();
        for row in counts {
            match row.kind.as_str() {
                "missing" => issues.missing = row.count,
                "corrupted" => issues.corrupted = row.count,
                "orphan" => issues.orphan = row.count,
                _ => {}
            }
        }

        issues.items = rows
            .into_iter()
            .map(|row| {
                let name = row.original_filename.unwrap_or_else(|| {
                    Path::new(&row.path)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                });

                IntegrityIssueDto {
                    id: row.id,
                    kind: row.kind,
                    media_id: row.media_id,
                    name,
                    detail: row.detail,
                    in_trash: row.in_trash,
                    detected_at: row.created_at,
                }
            })
            .collect();

        Ok(issues)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha256_hex(data: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        crate::utility::hex::to_hex(&Sha256::digest(data))
    }

    #[test]
    fn check_file_detects_missing_resized_and_changed_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo.jpg");
        std::fs::write(&path, b"original").unwrap();
        let hash = sha256_hex(b"original");

        assert_eq!(
            IntegrityService::check_file_blocking(&path, Some(8), Some(&hash)),
            None
        );

        // Without a recorded hash only existence and size are checked.
        assert_eq!(
            IntegrityService::check_file_blocking(&path, None, None),
            None
        );

        std::fs::write(&path, b"0riginal").unwrap();
        let changed = IntegrityService::check_file_blocking(&path, Some(8), Some(&hash)).unwrap();
        assert_eq!(changed.kind, IssueKind::Corrupted);
        assert!(changed.detail.contains("checksum"), "{}", changed.detail);

        std::fs::write(&path, b"short").unwrap();
        let resized = IntegrityService::check_file_blocking(&path, Some(8), Some(&hash)).unwrap();
        assert_eq!(resized.kind, IssueKind::Corrupted);
        assert!(resized.detail.contains("5 bytes"), "{}", resized.detail);

        std::fs::remove_file(&path).unwrap();
        let missing = IntegrityService::check_file_blocking(&path, Some(8), Some(&hash)).unwrap();
        assert_eq!(missing.kind, IssueKind::Missing);

        let folder = IntegrityService::check_file_blocking(dir.path(), None, None).unwrap();
        assert_eq!(folder.kind, IssueKind::Missing);
    }
}
