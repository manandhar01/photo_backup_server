use axum::{extract::State, http::StatusCode, Extension, Json};
use std::sync::Arc;

use crate::app::AppState;
use crate::errors::app_error::AppError;
use crate::storage::{
    dtos::{
        DiskStatusDto, IssuesDto, LibraryUsageDto, ScanStatusDto, StartScanResponseDto,
        StorageStatusDto,
    },
    services::{DiskService, IntegrityService},
};
use crate::user::models::UserModel;

pub async fn get_storage_status(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
) -> Result<Json<StorageStatusDto>, AppError> {
    let disk = match DiskService::usage(&state.upload_dir) {
        Ok(usage) => Some(DiskStatusDto {
            total_bytes: usage.total_bytes,
            available_bytes: usage.available_bytes,
            min_free_bytes: state.min_free_bytes,
            uploads_blocked: state.min_free_bytes > 0
                && usage.available_bytes < state.min_free_bytes,
        }),
        Err(e) => {
            tracing::warn!("Could not read disk usage: {e}");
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
    }))
}

/// Starts a full integrity scan in the background: 202, or 409 if one is
/// already running. Scans cover every user's files; each user only sees
/// their own results.
pub async fn start_integrity_scan(
    State(state): State<Arc<AppState>>,
) -> Result<(StatusCode, Json<StartScanResponseDto>), AppError> {
    let scan_id = IntegrityService::spawn_scan(state.db.clone(), state.upload_dir.clone()).await?;

    Ok((StatusCode::ACCEPTED, Json(StartScanResponseDto { scan_id })))
}
