use axum::{
    Extension,
    extract::{ConnectInfo, State},
    http::{HeaderMap, StatusCode},
};
use axum_extra::{TypedHeader, headers::UserAgent};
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
    services::{LoginActivityService, PasswordService, RefreshTokenService},
};
use crate::errors::app_error::AppError;
use crate::errors::extract::Json;
use crate::user::{dtos::UserResponseDto, models::UserModel, services::UserService};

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
        tracing::error!(
            "Failed to save login activity: {}",
            mainstay::cause::of_database(&e)
        );
    }
}

pub async fn register(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(payload): Json<RegisterRequestDto>,
) -> Result<Json<UserResponseDto>, AppError> {
    validate_registration(&payload)?;

    // Every one counts, also those that succeed.
    let limit = &state.attempts.registration;
    limit.hit_visitor(state.client_ip(&headers, peer))?;
    limit.hit_account(&payload.email.trim().to_lowercase())?;

    let hashed_password = PasswordService::hash(&payload.password).await?;

    let mut tx = state.db.begin().await.map_err(AppError::unavailable)?;
    // The first account may always be made, or nobody could get in.
    if UserService::any_registered(&mut tx)
        .await
        .map_err(AppError::unavailable)?
    {
        if !state.allow_registration {
            return Err(AppError::Forbidden(
                "Registration is closed on this server".into(),
            ));
        }
        // Nothing proves that an email is the visitor's own, and this one gives admin rights.
        if state.is_admin_email(payload.email.trim()) {
            return Err(AppError::Forbidden(
                "This email can't be registered on this server".into(),
            ));
        }
    }

    let user = UserService::create_user(
        &mut *tx,
        payload.email.trim(),
        payload.username.trim(),
        &hashed_password,
    )
    .await
    .map_err(|e| match AppError::from(e) {
        AppError::Conflict(_) => AppError::Conflict("Email or username already in use".into()),
        other => other,
    })?;
    tx.commit().await.map_err(AppError::unavailable)?;

    Ok(Json(user.into()))
}

pub async fn login(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    user_agent: Option<TypedHeader<UserAgent>>,
    Json(payload): Json<LoginRequestDto>,
) -> Result<Json<LoginResponseDto>, AppError> {
    let ip = state.client_ip(&headers, peer);
    let limit = &state.attempts.sign_in;

    limit.hit_visitor(ip)?;
    let user = match UserService::find_user_by_email(&state.db, &payload.email).await {
        Ok(user) => user,
        Err(e) => {
            limit.undo_visitor(ip);
            return Err(AppError::unavailable(e));
        }
    };
    // By id, so that no other way to write an email gets more attempts.
    let account = match &user {
        Some(user) => format!("id {}", user.id),
        None => format!("email {}", payload.email.trim().to_lowercase()),
    };
    limit.hit_account(&account)?;

    let checked = PasswordService::check(&state.db, user.as_ref(), &payload.password).await;
    // Only wrong passwords use attempts up.
    if !matches!(checked, Ok(false)) {
        limit.undo_visitor(ip);
        limit.undo_account(&account);
    }
    let right = checked?;

    let activity = LoginActivityDto {
        user_id: user.as_ref().map(|u| u.id),
        email: payload.email,
        success: right,
        ip_address: Some(ip.to_string()),
        user_agent: user_agent.map(|TypedHeader(ua)| ua.to_string()),
    };
    record_login_activity(&state.db, activity).await;

    match user {
        Some(user) if right => {
            info!("Login successful: user_id={}", user.id);
            Ok(Json(RefreshTokenService::sign_in(&state.tokens, &user)?))
        }
        user => {
            warn!("Login failed: user_id={:?}", user.map(|u| u.id));
            Err(AppError::Unauthorized("Invalid credentials".into()))
        }
    }
}

pub async fn refresh_tokens(
    State(state): State<Arc<AppState>>,
    Extension(refresh_token_payload): Extension<RefreshTokenPayloadDto>,
    Extension(user): Extension<UserModel>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    user_agent: Option<TypedHeader<UserAgent>>,
) -> Result<Json<LoginResponseDto>, AppError> {
    let mut activity = LoginActivityDto {
        user_id: Some(user.id),
        email: user.email.clone(),
        success: false,
        ip_address: Some(state.client_ip(&headers, peer).to_string()),
        user_agent: user_agent.map(|TypedHeader(ua)| ua.to_string()),
    };

    let response = match RefreshTokenService::exchange(
        &state.db,
        &state.tokens,
        &user,
        &refresh_token_payload,
    )
    .await
    {
        Ok(response) => response,
        Err(e) => {
            record_login_activity(&state.db, activity).await;
            warn!(
                "Token refresh failed: user_id={}, reason={}",
                user.id,
                e.for_log()
            );
            return Err(e);
        }
    };

    activity.success = true;
    record_login_activity(&state.db, activity).await;
    info!("Token refresh successful: user_id={}", user.id);

    Ok(Json(response))
}

/// Ends the sign-in of the refresh token sent in the Authorization header, with every token
/// given out for it. Access tokens already issued stay valid until they expire (JWT_VALIDITY).
pub async fn logout(
    State(state): State<Arc<AppState>>,
    Extension(refresh_token_payload): Extension<RefreshTokenPayloadDto>,
    Extension(user): Extension<UserModel>,
) -> Result<StatusCode, AppError> {
    RefreshTokenService::log_out(&state.db, &state.tokens, &user, &refresh_token_payload).await?;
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
