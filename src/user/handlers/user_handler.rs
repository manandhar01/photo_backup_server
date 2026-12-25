use axum::{extract::State, Extension};
use std::sync::Arc;
use uuid::Uuid;

use crate::app::AppState;
use crate::errors::app_error::AppError;
use crate::errors::extract::{Json, Path};
use crate::user::{dtos::UserResponseDto, models::UserModel, services::UserService};

/// Users may only see or delete their own account. Anything else is 404, so the
/// API does not reveal which ids or uuids exist.
fn ensure_self(current: &UserModel, is_self: bool) -> Result<(), AppError> {
    if is_self {
        Ok(())
    } else {
        tracing::warn!("User {} tried to access another account", current.id);
        Err(AppError::NotFound("User not found".to_string()))
    }
}

async fn load_user(state: &AppState, user_id: i32) -> Result<Json<UserResponseDto>, AppError> {
    match UserService::find_user_by_id(&state.db, user_id).await? {
        Some(user) => Ok(Json(user.into())),
        None => Err(AppError::NotFound("User not found".to_string())),
    }
}

pub async fn get_user_by_uuid(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<UserModel>,
    Path(uuid): Path<Uuid>,
) -> Result<Json<UserResponseDto>, AppError> {
    ensure_self(&current, current.uuid == uuid)?;
    load_user(&state, current.id).await
}

pub async fn get_user_by_id(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<UserModel>,
    Path(user_id): Path<i32>,
) -> Result<Json<UserResponseDto>, AppError> {
    ensure_self(&current, current.id == user_id)?;
    load_user(&state, current.id).await
}

pub async fn delete_user(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<UserModel>,
    Path(user_id): Path<i32>,
) -> Result<Json<UserResponseDto>, AppError> {
    ensure_self(&current, current.id == user_id)?;

    match UserService::delete_user(&state.db, current.id).await? {
        Some(user) => Ok(Json(user.into())),
        None => Err(AppError::NotFound("User not found".to_string())),
    }
}

pub async fn get_self(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<UserModel>,
) -> Result<Json<UserResponseDto>, AppError> {
    let Json(mut user) = load_user(&state, current.id).await?;
    user.is_admin = state.is_admin(&current);
    Ok(Json(user))
}
