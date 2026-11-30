use axum::Json;
use chrono::{DateTime, Utc};
use sqlx::PgPool;

use crate::auth::{dtos::LoginResponseDto, models::RefreshTokenModel, services::AuthService};
use crate::errors::app_error::AppError;
use crate::user::models::UserModel;

pub struct RefreshTokenService {}

impl RefreshTokenService {
    pub async fn generate_token_pair(
        pool: &PgPool,
        user: &UserModel,
        current_refresh_token: Option<String>,
        current_refresh_token_expires_at: Option<DateTime<Utc>>,
    ) -> Result<Json<LoginResponseDto>, AppError> {
        let access_token = AuthService::generate_access_token(user.id)
            .map_err(|_| AppError::InternalServerError("Something went wrong".into()))?;

        let refresh_token = Self::generate_refresh_token(
            pool,
            user,
            current_refresh_token,
            current_refresh_token_expires_at,
        )
        .await?;

        Ok(Json(LoginResponseDto {
            access_token,
            refresh_token,
        }))
    }

    async fn generate_refresh_token(
        pool: &PgPool,
        user: &UserModel,
        current_refresh_token: Option<String>,
        current_refresh_token_expires_at: Option<DateTime<Utc>>,
    ) -> Result<String, AppError> {
        let new_refresh_token = AuthService::generate_refresh_token(user.id)
            .map_err(|_| AppError::InternalServerError("Something went wrong".into()))?;

        if let (Some(token), Some(expires_at)) =
            (current_refresh_token, current_refresh_token_expires_at)
        {
            // The unique index on refresh_token makes this insert the single, atomic check:
            // if the token was already used, the insert conflicts and the refresh is refused.
            match Self::black_list_refresh_token(pool, user.id, &token, expires_at).await {
                Ok(_) => {}
                Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("23505") => {
                    tracing::warn!("Refresh token reuse detected for user {}", user.id);
                    return Err(AppError::Unauthorized("Invalid credentials".into()));
                }
                Err(e) => return Err(e.into()),
            }
        }

        Ok(new_refresh_token)
    }

    /// Marks the refresh token as used so it can never be exchanged again.
    /// Revoking a token that is already used is not an error.
    pub async fn revoke(
        pool: &PgPool,
        user: &UserModel,
        token: &str,
        expires_at: DateTime<Utc>,
    ) -> Result<(), AppError> {
        match Self::black_list_refresh_token(pool, user.id, token, expires_at).await {
            Ok(_) => Ok(()),
            Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("23505") => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    async fn black_list_refresh_token(
        pool: &PgPool,
        user_id: i32,
        token: &str,
        expires_at: DateTime<Utc>,
    ) -> Result<RefreshTokenModel, sqlx::Error> {
        let record = sqlx::query_as!(
            RefreshTokenModel,
            r#"insert into refresh_tokens (user_id, refresh_token, expires_at) values ($1, $2, $3) returning *"#,
            user_id,
            token,
            expires_at
            )
            .fetch_one(pool)
            .await?;

        Ok(record)
    }
}
