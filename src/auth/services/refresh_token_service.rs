//! Refresh tokens: how a device stays signed in.
//!
//! Every exchange gives a new token, which names its sign-in and the token it replaced. The old
//! one keeps working until its replacement is itself exchanged: only then is it certain that the
//! device got the answer. So a lost answer can be asked for again, and when an app and its
//! background task refresh at the same moment, both of their new tokens work.
//!
//! The table holds only what no longer works, by hash: replaced tokens, and sign-ins that were
//! logged out, which end every token given out for them.

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use std::time::Duration;

use crate::auth::{
    dtos::{LoginResponseDto, RefreshTokenPayloadDto, ReplacedTokenDto},
    services::AuthService,
};
use crate::config::TokenSettings;
use crate::errors::app_error::AppError;
use crate::user::models::UserModel;
use crate::utility::hex::to_hex;

const CLEANUP_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

pub struct RefreshTokenService {}

impl RefreshTokenService {
    /// The first tokens of a new sign-in.
    pub fn sign_in(
        settings: &TokenSettings,
        user: &UserModel,
    ) -> Result<LoginResponseDto, AppError> {
        Self::token_pair(settings, user, uuid::Uuid::new_v4().to_string(), None)
    }

    /// Exchanges a refresh token for new tokens. `Unauthorized` if it no longer works.
    pub async fn exchange(
        pool: &PgPool,
        settings: &TokenSettings,
        user: &UserModel,
        current: &RefreshTokenPayloadDto,
    ) -> Result<LoginResponseDto, AppError> {
        let hash = sha256(&current.token);
        let sign_in = sign_in_id(current);

        let ended = sqlx::query_scalar!(
            r#"select exists(select 1 from refresh_tokens where token_hash = any($1)) as "ended!""#,
            &[hash.clone(), sign_in_hash(&sign_in)]
        )
        .fetch_one(pool)
        .await
        .map_err(AppError::unavailable)?;
        if ended {
            tracing::warn!("User {} sent a refresh token that no longer works", user.id);
            return Err(AppError::Unauthorized("Invalid credentials".into()));
        }

        // The device has this token, so it no longer needs the one before.
        if let Some(replaced) = &current.claims.replaces {
            Self::end(pool, user.id, &replaced.hash, time(replaced.exp)).await?;
        }

        let replaces = ReplacedTokenDto {
            hash,
            exp: current.claims.exp,
        };
        Self::token_pair(settings, user, sign_in, Some(replaces))
    }

    /// Ends the whole sign-in `current` belongs to: that token, those before it, and any other
    /// given out for them. Not an error if it has already ended.
    pub async fn log_out(
        pool: &PgPool,
        settings: &TokenSettings,
        user: &UserModel,
        current: &RefreshTokenPayloadDto,
    ) -> Result<(), AppError> {
        // Remembered for as long as any of its tokens could be valid.
        let newest = Utc::now() + chrono::Duration::seconds(settings.refresh_seconds);
        let until = newest.max(time(current.claims.exp));
        Self::end(pool, user.id, &sign_in_hash(&sign_in_id(current)), until).await
    }

    fn token_pair(
        settings: &TokenSettings,
        user: &UserModel,
        sign_in: String,
        replaces: Option<ReplacedTokenDto>,
    ) -> Result<LoginResponseDto, AppError> {
        Ok(LoginResponseDto {
            access_token: AuthService::generate_access_token(settings, user.id)
                .map_err(|_| AppError::internal())?,
            refresh_token: AuthService::generate_refresh_token(
                settings, user.id, sign_in, replaces,
            )
            .map_err(|_| AppError::internal())?,
        })
    }

    async fn end(
        pool: &PgPool,
        user_id: i32,
        hash: &str,
        expires_at: DateTime<Utc>,
    ) -> Result<(), AppError> {
        sqlx::query!(
            r#"insert into refresh_tokens (user_id, token_hash, expires_at) values ($1, $2, $3)
               on conflict (token_hash) do nothing"#,
            user_id,
            hash,
            expires_at
        )
        .execute(pool)
        .await
        .map_err(AppError::unavailable)?;
        Ok(())
    }

    /// Deletes the rows of tokens that have expired, and so are refused anyway. A day late, to
    /// be clear of small differences between clocks.
    pub async fn delete_expired(pool: &PgPool) -> Result<u64, sqlx::Error> {
        let result = sqlx::query!(
            r#"delete from refresh_tokens where expires_at < now() - interval '1 day'"#
        )
        .execute(pool)
        .await?;
        Ok(result.rows_affected())
    }

    /// Deletes expired rows at start-up and then once a day.
    pub fn spawn_cleanup(pool: PgPool) {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(CLEANUP_INTERVAL);
            loop {
                tick.tick().await;
                match Self::delete_expired(&pool).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!("Deleted {n} expired refresh token(s)"),
                    Err(e) => tracing::warn!("Could not delete expired refresh tokens: {e}"),
                }
            }
        });
    }
}

fn sha256(text: &str) -> String {
    use sha2::{Digest, Sha256};
    to_hex(&Sha256::digest(text.as_bytes()))
}

/// The sign-in a token belongs to. A token from before they had ids starts one, named after
/// itself, so exchanging it twice gives tokens of the same sign-in.
fn sign_in_id(current: &RefreshTokenPayloadDto) -> String {
    match &current.claims.sid {
        Some(id) => id.clone(),
        None => sha256(&current.token),
    }
}

/// How an ended sign-in is recorded. Never the same as a token's own hash.
fn sign_in_hash(id: &str) -> String {
    sha256(&format!("sign-in:{id}"))
}

fn time(exp: usize) -> DateTime<Utc> {
    i64::try_from(exp)
        .ok()
        .and_then(|exp| DateTime::from_timestamp(exp, 0))
        .unwrap_or_else(Utc::now)
}
