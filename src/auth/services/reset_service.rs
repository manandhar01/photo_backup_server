//! A forgotten password: a code by email, and only once that was right a new password.

use mainstay::cause;
use sqlx::{PgConnection, PgPool};

use crate::app::AppState;
use crate::auth::services::{CodeService, PasswordService};
use crate::email::{Mail, Reason};
use crate::errors::app_error::AppError;
use crate::user::{models::UserModel, services::UserService};
use crate::utility::hex::{sha256, to_hex};

const TOO_LATE: &str = "This took too long, or something changed meanwhile. Ask for a new code.";

pub struct ResetService {}

impl ResetService {
    /// The live account that a code for a new password may go to: its address is known to be its
    /// owner's. One that was only typed in could be a stranger's.
    pub async fn account(pool: &PgPool, email: &str) -> Result<Option<i32>, sqlx::Error> {
        let user = UserService::find_user_by_email(pool, email).await?;
        Ok(user
            .filter(|user| user.email_verified_at.is_some())
            .map(|user| user.id))
    }

    /// Sends a code if the address may have one. Nobody who asks learns whether it did.
    pub async fn send_code(state: &AppState, email: &str) {
        let sent = async {
            if let Some(id) = Self::account(&state.db, email).await? {
                // Why there was none is for nobody to know either.
                let _ = CodeService::send(state, id, email, Reason::Reset).await?;
            }
            Ok(())
        };
        if let Err(e) = sent.await {
            tracing::error!("Could not send a code: {}", cause::of_database(&e));
        }
    }

    /// After the right code: what the new password can be set with, once and for 15 minutes.
    pub async fn token(pool: &PgPool, user_id: i32, email: &str) -> Result<String, AppError> {
        let token = to_hex(&rand::random::<[u8; 32]>());
        sqlx::query!(
            r#"insert into sys_password_resets (user_id, token_hash, email, expires_at)
               values ($1, $2, $3, now() + interval '15 minutes')
               on conflict (user_id) do update set token_hash = excluded.token_hash,
                   email = excluded.email, expires_at = excluded.expires_at"#,
            user_id,
            sha256(&token),
            email
        )
        .execute(pool)
        .await
        .map_err(AppError::unavailable)?;
        Ok(token)
    }

    /// Sets a new password with [`Self::token`]. Returns the account as it is then.
    pub async fn set(state: &AppState, token: &str, password: &str) -> Result<UserModel, AppError> {
        let too_late = || AppError::BadRequest(TOO_LATE.into());
        PasswordService::check_new(password)?;
        let token = sha256(token);
        // Looked up before hashing, which is slow on purpose: anybody can send this.
        let user_id = sqlx::query_scalar!(
            r#"select user_id from sys_password_resets
               where token_hash = $1 and expires_at > now()"#,
            token
        )
        .fetch_optional(&state.db)
        .await
        .map_err(AppError::unavailable)?
        .ok_or_else(too_late)?;
        let hash = PasswordService::hash(password).await?;

        let mut tx = state.db.begin().await.map_err(AppError::unavailable)?;
        let user = UserService::lock(&mut tx, user_id)
            .await
            .map_err(AppError::unavailable)?
            .ok_or_else(too_late)?;
        // It is gone if another change came first.
        let email = sqlx::query_scalar!(
            r#"delete from sys_password_resets where token_hash = $1 returning email"#,
            token
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(AppError::unavailable)?;
        if email != Some(user.email.to_ascii_lowercase()) {
            return Err(too_late());
        }
        let user = Self::replace(&mut tx, user_id, &hash)
            .await
            .map_err(AppError::unavailable)?;
        state
            .email
            .tell(&mut tx, &user, &Mail::PasswordReset)
            .await
            .map_err(AppError::unavailable)?;
        tx.commit().await.map_err(AppError::unavailable)?;
        state.email.wake();
        Ok(user)
    }

    /// For whoever runs the server, without a code.
    pub async fn by_owner(pool: &PgPool, email: &str, password: &str) -> Result<(), String> {
        PasswordService::check_new(password).map_err(|e| match e {
            AppError::BadRequest(why) => why,
            e => e.for_log(),
        })?;
        let failed = |e: sqlx::Error| cause::of_database(&e);
        let user = UserService::find_user_by_email(pool, email.trim())
            .await
            .map_err(failed)?
            // The accounts that the migrations make are nobody's.
            .filter(|user| user.password_hash.is_some())
            .ok_or("no account has this email")?;
        let hash = PasswordService::hash(password)
            .await
            .map_err(|e| e.for_log())?;
        let mut tx = pool.begin().await.map_err(failed)?;
        UserService::lock(&mut tx, user.id).await.map_err(failed)?;
        Self::replace(&mut tx, user.id, &hash)
            .await
            .map_err(failed)?;
        tx.commit().await.map_err(failed)
    }

    /// Whoever knew the old password may have connected a Google account of their own, so that
    /// goes too, with every sign-in.
    async fn replace(conn: &mut PgConnection, id: i32, hash: &str) -> sqlx::Result<UserModel> {
        sqlx::query!(
            r#"update sys_users set password_hash = $2, google_sub = null, google_email = null
               where id = $1"#,
            id,
            hash
        )
        .execute(&mut *conn)
        .await?;
        UserService::end_sign_ins(conn, id).await
    }

    pub async fn delete_expired(pool: &PgPool) -> sqlx::Result<u64> {
        let done = sqlx::query!(r#"delete from sys_password_resets where expires_at < now()"#)
            .execute(pool)
            .await?;
        Ok(done.rows_affected())
    }
}
