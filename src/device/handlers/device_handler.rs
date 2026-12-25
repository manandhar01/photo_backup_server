use axum::{Extension, extract::State, http::StatusCode};
use std::sync::Arc;

use crate::app::AppState;
use crate::device::{
    dtos::{BackupOverviewDto, DeviceReportDto},
    services::DeviceService,
};
use crate::errors::app_error::AppError;
use crate::errors::extract::Json;
use crate::user::models::UserModel;

/// A phone reports a backup attempt.
pub async fn report_device(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Json(report): Json<DeviceReportDto>,
) -> Result<StatusCode, AppError> {
    DeviceService::report(&state.db, user.id, report).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Every account's backups, for the admin.
pub async fn get_backup_overview(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
) -> Result<Json<BackupOverviewDto>, AppError> {
    state.ensure_admin(&user)?;
    Ok(Json(DeviceService::overview(&state.db).await?))
}
