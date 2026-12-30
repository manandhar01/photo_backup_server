//! What somebody changes about how they sign in, while they are.

use axum::{Extension, extract::State, http::StatusCode};
use std::sync::Arc;

use crate::app::AppState;
use crate::auth::{
    dtos::{EmailCodeDto, LoginResponseDto},
    services::{CodeService, GoogleService, NotSent, PasswordService, SignInService},
    visitor::Visitor,
};
use crate::email::{self, Mail, Reason, hint};
use crate::errors::app_error::AppError;
use crate::errors::extract::Json;
use crate::user::{
    dtos::{AskForCodeDto, ChangePasswordDto, ConnectGoogleDto, UserResponseDto},
    models::UserModel,
    services::UserService,
};

/// Sends a code to an address, to confirm the present one or change to another.
pub async fn ask_for_code(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    visitor: Visitor,
    Json(payload): Json<AskForCodeDto>,
) -> Result<StatusCode, AppError> {
    CodeService::ensure_email(&state)?;
    let email = email::normalize(&payload.email)?;
    if user.email_verified_at.is_some() && user.email == email {
        return Err(AppError::BadRequest("That's your email already.".into()));
    }
    SignInService::check_current(&state, &visitor, &user, &payload.password).await?;
    state.attempts.codes.hit_visitor(visitor.ip)?;
    // An address that is taken gets its code too: only who reads it may learn that.
    let sent = CodeService::send(&state, user.id, &email, Reason::Confirm).await;
    match sent.map_err(AppError::unavailable)? {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(NotSent::Limit(why)) => Err(AppError::BadRequest(why.into())),
        // After a lost answer the client doesn't know that there is one: `409` tells it.
        Err(NotSent::TooSoon) => Err(AppError::Conflict(
            "A code was sent less than a minute ago. Look for that one, or wait a moment.".into(),
        )),
    }
}

/// Saves the address once its code is right.
pub async fn confirm_email(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<UserModel>,
    visitor: Visitor,
    Json(payload): Json<EmailCodeDto>,
) -> Result<Json<UserResponseDto>, AppError> {
    let email = email::normalize(&payload.email)?;
    let whose = CodeService::of(Some(current.id), &email, Reason::Confirm);
    CodeService::check(&state, &visitor, &whose, &payload.code).await?;

    let mut tx = state.db.begin().await.map_err(AppError::unavailable)?;
    let before = SignInService::lock_own(&mut tx, &current).await?;
    let user = UserService::set_email(&mut tx, before.id, &email)
        .await
        .map_err(|e| match &e {
            sqlx::Error::Database(refused) if refused.is_unique_violation() => {
                AppError::Conflict("Another account uses that email.".into())
            }
            _ => AppError::unavailable(e),
        })?;
    if before.email.to_ascii_lowercase() != email {
        let old = &before.email;
        let mail = Mail::EmailChanged {
            to_hint: hint(&email),
        };
        async {
            state.email.withdraw_codes(&mut tx, old).await?;
            state.email.tell(&mut tx, &before, &mail).await
        }
        .await
        .map_err(AppError::unavailable)?;
    }
    tx.commit().await.map_err(AppError::unavailable)?;
    state.email.wake();
    tracing::info!("Email confirmed: user_id={}", user.id);
    Ok(Json(state.describe(user)))
}

/// Signs every other device out; the answer is a new sign-in for this one.
pub async fn change_password(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<UserModel>,
    visitor: Visitor,
    Json(payload): Json<ChangePasswordDto>,
) -> Result<Json<LoginResponseDto>, AppError> {
    PasswordService::check_new(&payload.password)?;
    SignInService::check_current(&state, &visitor, &current, &payload.current).await?;
    let hash = PasswordService::hash(&payload.password).await?;

    let mut tx = state.db.begin().await.map_err(AppError::unavailable)?;
    let own = SignInService::lock_own(&mut tx, &current).await?;
    let user = async {
        UserService::set_password(&mut tx, own.id, &hash).await?;
        let user = UserService::end_sign_ins(&mut tx, own.id).await?;
        let mail = Mail::PasswordChanged;
        state.email.tell(&mut tx, &user, &mail).await?;
        tx.commit().await?;
        Ok(user)
    }
    .await
    .map_err(AppError::unavailable)?;
    state.email.wake();
    tracing::info!("Password changed: user_id={}", user.id);
    Ok(Json(SignInService::tokens(&state, &visitor, &user).await?))
}

/// Connects any Google account, once the password is right.
pub async fn connect_google(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<UserModel>,
    visitor: Visitor,
    Json(payload): Json<ConnectGoogleDto>,
) -> Result<Json<UserResponseDto>, AppError> {
    let who = GoogleService::verified(&state, &visitor, &payload.credential).await?;
    SignInService::check_current(&state, &visitor, &current, &payload.password).await?;

    let mut tx = state.db.begin().await.map_err(AppError::unavailable)?;
    let own = SignInService::lock_own(&mut tx, &current).await?;
    match &own.google_sub {
        // The answer got lost, and they ask again.
        Some(connected) if *connected == who.sub => return Ok(Json(state.describe(own))),
        Some(_) => {
            return Err(AppError::Conflict(
                "A Google account is connected already. Disconnect it first.".into(),
            ));
        }
        None => {}
    }
    let user = GoogleService::connect(&mut tx, &state, &own, &who)
        .await
        .map_err(AppError::unavailable)?
        .ok_or_else(|| {
            AppError::Conflict("That Google account is connected to another account.".into())
        })?;
    tx.commit().await.map_err(AppError::unavailable)?;
    state.email.wake();
    Ok(Json(state.describe(user)))
}

/// Disconnects Google and signs every other device out: whoever came in with it must be out. The
/// answer is a new sign-in for this one.
pub async fn disconnect_google(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<UserModel>,
    visitor: Visitor,
) -> Result<Json<LoginResponseDto>, AppError> {
    let mut tx = state.db.begin().await.map_err(AppError::unavailable)?;
    let own = SignInService::lock_own(&mut tx, &current).await?;
    if own.google_sub.is_none() {
        // Recording the sign-in would wait for this lock.
        tx.rollback().await.map_err(AppError::unavailable)?;
        return Ok(Json(SignInService::tokens(&state, &visitor, &own).await?));
    }
    if own.password_hash.is_none() {
        return Err(AppError::Conflict(
            "Set a password first, so you can still sign in.".into(),
        ));
    }
    let user = async {
        GoogleService::disconnect(&mut tx, own.id).await?;
        let user = UserService::end_sign_ins(&mut tx, own.id).await?;
        let mail = Mail::GoogleDisconnected;
        state.email.tell(&mut tx, &user, &mail).await?;
        tx.commit().await?;
        Ok(user)
    }
    .await
    .map_err(AppError::unavailable)?;
    state.email.wake();
    tracing::info!("Google disconnected: user_id={}", user.id);
    Ok(Json(SignInService::tokens(&state, &visitor, &user).await?))
}
