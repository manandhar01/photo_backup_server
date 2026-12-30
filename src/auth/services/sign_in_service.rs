//! What every change to how somebody signs in needs.
//!
//! Such a change locks the account's row ([`UserService::lock`]) and then looks again at what
//! allowed it: another one, such as a new password, may have come first.

use sqlx::PgConnection;
use std::time::Duration;

use crate::app::AppState;
use crate::auth::{
    dtos::{LoginActivityDto, LoginResponseDto},
    services::{LoginActivityService, PasswordService, RefreshTokenService},
    visitor::Visitor,
};
use crate::errors::app_error::AppError;
use crate::user::{models::UserModel, services::UserService};

/// Before a wrong password or code is answered, to slow down guessing.
#[cfg(not(test))]
const WRONG_PAUSE: Duration = Duration::from_secs(1);
#[cfg(test)]
const WRONG_PAUSE: Duration = Duration::from_millis(5);

pub struct SignInService {}

impl SignInService {
    /// Signs somebody in who has shown who they are, and records it.
    pub async fn tokens(
        state: &AppState,
        visitor: &Visitor,
        user: &UserModel,
    ) -> Result<LoginResponseDto, AppError> {
        let tokens = RefreshTokenService::sign_in(&state.tokens, user)?;
        let activity = LoginActivityDto {
            user_id: Some(user.id),
            email: user.email.clone(),
            success: true,
            ip_address: Some(visitor.ip.to_string()),
            user_agent: visitor.user_agent.clone(),
        };
        LoginActivityService::record(&state.db, activity).await;
        Ok(tokens)
    }

    /// Checks the current password of somebody who is signed in. A wrong one counts as at
    /// signing in, and is `400`: `401` would make clients forget their tokens.
    pub async fn check_current(
        state: &AppState,
        visitor: &Visitor,
        user: &UserModel,
        password: &str,
    ) -> Result<(), AppError> {
        let limit = &state.attempts.sign_in;
        let account = format!("id {}", user.id);
        limit.hit_visitor(visitor.ip)?;
        limit.hit_account(&account)?;
        let checked = PasswordService::check(&state.db, Some(user), password).await;
        if !matches!(checked, Ok(false)) {
            limit.undo_visitor(visitor.ip);
            limit.undo_account(&account);
        }
        if checked? {
            return Ok(());
        }
        Err(Self::wrong("Your current password isn't right.").await)
    }

    /// The answer to a wrong guess, after a pause.
    pub async fn wrong(message: &str) -> AppError {
        tokio::time::sleep(WRONG_PAUSE).await;
        AppError::BadRequest(message.into())
    }

    /// Locks the account of a request that is being answered. `Unauthorized` if its sign-ins were
    /// ended since the request came.
    pub async fn lock_own(
        conn: &mut PgConnection,
        current: &UserModel,
    ) -> Result<UserModel, AppError> {
        UserService::lock(conn, current.id)
            .await
            .map_err(AppError::unavailable)?
            .filter(|now| now.session_version == current.session_version)
            .ok_or_else(|| AppError::Unauthorized("Invalid credentials".into()))
    }
}
