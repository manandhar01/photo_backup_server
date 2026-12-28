use axum::{Extension, extract::State, http::StatusCode};
use std::sync::Arc;

use crate::app::AppState;
use crate::backup::services::BackupService;
use crate::errors::app_error::AppError;
use crate::errors::extract::Json;
use crate::storage::{
    dtos::{
        BackupStatusDto, DiskStatusDto, IssuesDto, LibraryUsageDto, ScanStatusDto,
        StartBackupResponseDto, StartScanResponseDto, StorageStatusDto,
    },
    services::{DiskService, IntegrityService},
};
use crate::user::models::UserModel;

pub async fn get_storage_status(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
) -> Result<Json<StorageStatusDto>, AppError> {
    // Without its disk, the numbers would be the system disk's.
    let there = state.check_uploads().await.is_ok();
    let disk = match DiskService::usage(&state.upload_dir) {
        _ if !there => None,
        Ok(usage) => Some(DiskStatusDto {
            total_bytes: usage.total_bytes,
            available_bytes: usage.available_bytes,
            min_free_bytes: state.min_free_bytes,
            uploads_blocked: state.min_free_bytes > 0
                && usage.available_bytes < state.min_free_bytes,
        }),
        Err(e) => {
            tracing::warn!(
                "Could not read disk usage: {}",
                mainstay::cause::of(&e.into())
            );
            None
        }
    };

    let library = sqlx::query!(
        r#"select count(*) as "items!", coalesce(sum(mm.size), 0)::bigint as "bytes!"
           from media m
           left join media_metadata mm on mm.media_id = m.id and mm.deleted_at is null
           where m.user_id = $1 and m.deleted_at is null"#,
        user.id
    )
    .fetch_one(&state.db)
    .await?;

    let running = IntegrityService::running_scan(&state.db).await?;
    let last = IntegrityService::last_finished_scan(&state.db).await?;
    let completed = IntegrityService::last_completed_scan(&state.db).await?;

    let issues = match &completed {
        Some(scan) => IntegrityService::issues_for_user(&state.db, scan.id, user.id).await?,
        None => IssuesDto::default(),
    };

    let backup = backup_status(&state).await?;

    Ok(Json(StorageStatusDto {
        disk,
        library: LibraryUsageDto {
            items: library.items,
            bytes: library.bytes,
        },
        scan: ScanStatusDto {
            interval_hours: state.integrity_scan_interval.map(|d| d.as_secs() / 3600),
            running,
            last,
            last_completed_at: completed.and_then(|scan| scan.finished_at),
        },
        issues,
        backup,
    }))
}

async fn backup_status(state: &AppState) -> Result<BackupStatusDto, AppError> {
    let interval = state.backup.as_ref().and_then(|c| c.interval);

    // Read in the order a run moves through (running, then finished), so a
    // backup finishing between the queries can't show as finished in `last`
    // while missing from `last_success_at`.
    let running = BackupService::running(&state.db).await?;
    let last = BackupService::last_finished(&state.db).await?;
    let last_success_at = BackupService::last_success_at(&state.db).await?;

    let overdue = match (&state.backup, interval) {
        (Some(_), Some(interval)) => {
            let allowed = chrono::Duration::from_std(interval * 2).unwrap_or(chrono::Duration::MAX);
            last_success_at.is_none_or(|at| chrono::Utc::now() - at > allowed)
        }
        _ => false,
    };

    Ok(BackupStatusDto {
        configured: state.backup.is_some(),
        interval_hours: interval.map(|d| d.as_secs() / 3600),
        running,
        last,
        last_success_at,
        overdue,
    })
}

/// Starts a backup in the background: 202, 409 if one is running, or 400
/// if backups aren't set up. Admin only (403): it copies everyone's files.
pub async fn start_backup(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
) -> Result<(StatusCode, Json<StartBackupResponseDto>), AppError> {
    state.ensure_admin(&user)?;
    let Some(config) = state.backup.clone() else {
        return Err(AppError::BadRequest(
            "Backups aren't set up on this server (BACKUP_DIR is not set)".into(),
        ));
    };

    let backup_id = BackupService::start(&state.db).await?;
    let tasks = state.changes.clone();
    tasks.spawn(async move { BackupService::run(&state, &config, backup_id).await });

    Ok((
        StatusCode::ACCEPTED,
        Json(StartBackupResponseDto { backup_id }),
    ))
}

/// Starts a full integrity scan in the background: 202, or 409 if one is
/// already running. Scans cover every user's files; each user only sees
/// their own results. Admin only (403): a scan re-reads the whole disk.
pub async fn start_integrity_scan(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
) -> Result<(StatusCode, Json<StartScanResponseDto>), AppError> {
    state.ensure_admin(&user)?;
    let scan_id = IntegrityService::start(&state.db).await?;
    let tasks = state.changes.clone();
    tasks.spawn(async move { IntegrityService::run(&state, scan_id).await });

    Ok((StatusCode::ACCEPTED, Json(StartScanResponseDto { scan_id })))
}
