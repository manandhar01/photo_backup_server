use axum::{
    extract::{ConnectInfo, State},
    http::StatusCode,
    Extension, Json,
};
use axum_extra::{headers::UserAgent, TypedHeader};
use chrono::{DateTime, TimeZone, Utc};
use core::net::SocketAddr;
use sqlx::PgPool;
use std::sync::Arc;
use tracing::{info, warn};

use crate::app::AppState;
use crate::auth::{
    dtos::{
        LoginActivityDto, LoginRequestDto, LoginResponseDto, RefreshTokenPayloadDto,
        RegisterRequestDto, VerifyTokenResponseDto,
    },
    services::{LoginActivityService, RefreshTokenService},
};
use crate::errors::app_error::AppError;
use crate::user::{dtos::UserResponseDto, models::UserModel, services::UserService};
use crate::utility::hash::hash_password;

const MIN_PASSWORD_LENGTH: usize = 8;

fn validate_registration(payload: &RegisterRequestDto) -> Result<(), AppError> {
    let email = payload.email.trim();

    if payload.username.trim().is_empty() {
        return Err(AppError::BadRequest("Username is required".into()));
    }

    let valid_email = email
        .split_once('@')
        .is_some_and(|(local, domain)| !local.is_empty() && domain.contains('.'));

    if !valid_email {
        return Err(AppError::BadRequest("A valid email is required".into()));
    }

    if payload.password.chars().count() < MIN_PASSWORD_LENGTH {
        return Err(AppError::BadRequest(format!(
            "Password must be at least {MIN_PASSWORD_LENGTH} characters"
        )));
    }

    Ok(())
}

async fn record_login_activity(pool: &PgPool, activity: LoginActivityDto) {
    if let Err(e) = LoginActivityService::create_log(pool, activity).await {
        tracing::error!("Failed to save login activity: {e}");
    }
}

pub async fn register(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<RegisterRequestDto>,
) -> Result<Json<UserResponseDto>, AppError> {
    validate_registration(&payload)?;

    let password = payload.password.clone();
    let hashed_password = tokio::task::spawn_blocking(move || hash_password(&password))
        .await
        .map_err(|_| AppError::internal())??;

    let user = UserService::create_user(
        &state.db,
        payload.email.trim(),
        payload.username.trim(),
        &hashed_password,
    )
    .await
    .map_err(|e| match AppError::from(e) {
        AppError::Conflict(_) => AppError::Conflict("Email or username already in use".into()),
        other => other,
    })?;

    Ok(Json(user.into()))
}

pub async fn login(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    user_agent: Option<TypedHeader<UserAgent>>,
    Json(payload): Json<LoginRequestDto>,
) -> Result<Json<LoginResponseDto>, AppError> {
    let mut activity = LoginActivityDto {
        user_id: None,
        email: payload.email.clone(),
        success: false,
        ip_address: Some(addr.ip().to_string()),
        user_agent: user_agent.map(|TypedHeader(ua)| ua.to_string()),
    };

    let user = match UserService::find_user_by_email(&state.db, &payload.email).await {
        Ok(Some(user)) => user,
        Ok(None) => {
            record_login_activity(&state.db, activity).await;
            warn!(
                "Login failed: email={}, reason=user not found",
                &payload.email
            );
            return Err(AppError::Unauthorized("Invalid credentials".into()));
        }
        Err(e) => {
            record_login_activity(&state.db, activity).await;
            warn!("Login failed: email={}, reason={e}", &payload.email);
            return Err(AppError::Unauthorized("Invalid credentials".into()));
        }
    };

    activity.user_id = Some(user.id);

    let password = payload.password.clone();
    let candidate = user.clone();
    let password_ok = tokio::task::spawn_blocking(move || candidate.verify_password(&password))
        .await
        .map_err(|_| AppError::internal())?;

    if !password_ok {
        record_login_activity(&state.db, activity).await;
        warn!(
            "Login failed: email={}, reason=wrong password",
            &payload.email
        );
        return Err(AppError::Unauthorized("Invalid credentials".into()));
    }

    let response =
        match RefreshTokenService::generate_token_pair(&state.db, &user, None, None).await {
            Ok(response) => response,
            Err(e) => {
                record_login_activity(&state.db, activity).await;
                warn!("Login failed: email={}, reason={e:?}", &payload.email);
                return Err(e);
            }
        };

    activity.success = true;
    record_login_activity(&state.db, activity).await;
    info!(
        "Login successful: user_id={}, email={}",
        &user.id, &user.email
    );

    Ok(response)
}

pub async fn refresh_tokens(
    State(state): State<Arc<AppState>>,
    Extension(refresh_token_payload): Extension<RefreshTokenPayloadDto>,
    Extension(user): Extension<UserModel>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    user_agent: Option<TypedHeader<UserAgent>>,
) -> Result<Json<LoginResponseDto>, AppError> {
    let mut activity = LoginActivityDto {
        user_id: Some(user.id),
        email: user.email.clone(),
        success: false,
        ip_address: Some(addr.ip().to_string()),
        user_agent: user_agent.map(|TypedHeader(ua)| ua.to_string()),
    };

    let expires_at: Option<DateTime<Utc>> = Utc
        .timestamp_opt(refresh_token_payload.exp as i64, 0)
        .single();

    let response = match RefreshTokenService::generate_token_pair(
        &state.db,
        &user,
        Some(refresh_token_payload.token),
        expires_at,
    )
    .await
    {
        Ok(response) => response,
        Err(e) => {
            record_login_activity(&state.db, activity).await;
            warn!("Token refresh failed: email={}, reason={e:?}", &user.email);
            return Err(e);
        }
    };

    activity.success = true;
    record_login_activity(&state.db, activity).await;
    info!(
        "Token refresh successful: user_id={}, email={}",
        &user.id, &user.email
    );

    Ok(response)
}

/// Revokes the refresh token sent in the Authorization header. Access tokens
/// already issued stay valid until they expire (JWT_VALIDITY).
pub async fn logout(
    State(state): State<Arc<AppState>>,
    Extension(refresh_token_payload): Extension<RefreshTokenPayloadDto>,
    Extension(user): Extension<UserModel>,
) -> Result<StatusCode, AppError> {
    let expires_at = Utc
        .timestamp_opt(refresh_token_payload.exp as i64, 0)
        .single()
        .ok_or_else(AppError::internal)?;

    RefreshTokenService::revoke(&state.db, &user, &refresh_token_payload.token, expires_at).await?;
    info!("Logout: user_id={}", user.id);

    Ok(StatusCode::NO_CONTENT)
}

pub async fn verify() -> Json<VerifyTokenResponseDto> {
    Json(VerifyTokenResponseDto { valid: true })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(email: &str, username: &str, password: &str) -> RegisterRequestDto {
        RegisterRequestDto {
            email: email.into(),
            username: username.into(),
            password: password.into(),
        }
    }

    #[test]
    fn registration_validation() {
        assert!(validate_registration(&payload("a@b.co", "alice", "longenough")).is_ok());
        assert!(validate_registration(&payload("a@b.co", " ", "longenough")).is_err());
        assert!(validate_registration(&payload("not-an-email", "alice", "longenough")).is_err());
        assert!(validate_registration(&payload("@b.co", "alice", "longenough")).is_err());
        assert!(validate_registration(&payload("a@b.co", "alice", "short")).is_err());
    }
}
