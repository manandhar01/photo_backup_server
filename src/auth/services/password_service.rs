//! Checking passwords without telling who has an account.

use mainstay::{
    cause,
    password::{self, PasswordError, Verdict},
};
use sqlx::PgPool;

use crate::errors::app_error::AppError;
use crate::user::{models::UserModel, services::UserService};

/// A bcrypt hash of a random password nobody knows, as costly to check as the ones older
/// versions stored.
const BCRYPT_STAND_IN: &str = "$2b$12$hIoikipp1aJL0b3LdZRcyer1Chu5MRhQw6pE4Y7AgnyzDg1Fkajd2";

const MIN_LENGTH: usize = 8;

pub struct PasswordService {}

impl PasswordService {
    /// Whether it may be somebody's new password.
    pub fn check_new(password: &str) -> Result<(), AppError> {
        if password.chars().count() < MIN_LENGTH {
            return Err(AppError::BadRequest(format!(
                "Password must be at least {MIN_LENGTH} characters"
            )));
        }
        Ok(())
    }

    pub async fn hash(password: &str) -> Result<String, AppError> {
        password::hash(password).await.map_err(|e| {
            tracing::error!("Could not hash a password: {e}");
            AppError::internal()
        })
    }

    /// Whether `password` is the one of `user`, or `false` if there is no such user. It takes
    /// the same time whether the account exists, has no password, or has an old one.
    pub async fn check(
        pool: &PgPool,
        user: Option<&UserModel>,
        password: &str,
    ) -> Result<bool, AppError> {
        let stored = user.and_then(|u| u.password_hash.as_deref());
        let verdict = Self::verdict(password, stored).await?;

        // Old bcrypt hashes take much longer to check than new Argon2 ones. While any are left,
        // every check does one of each.
        let is_old = stored.is_some_and(|s| s.starts_with("$2"));
        if UserService::any_bcrypt_password(pool)
            .await
            .map_err(AppError::unavailable)?
        {
            let other = (!is_old).then_some(BCRYPT_STAND_IN);
            Self::verdict(password, other).await?;
        }

        if verdict == Verdict::RightRehash
            && let (Some(user), Some(stored)) = (user, stored)
        {
            Self::upgrade(pool, user, stored, password).await;
        }
        Ok(verdict != Verdict::Wrong)
    }

    async fn verdict(password: &str, stored: Option<&str>) -> Result<Verdict, AppError> {
        match password::verify(password, stored).await {
            Ok(verdict) => Ok(verdict),
            Err(PasswordError::Unreadable) => {
                tracing::error!("A stored password can't be read; nobody can sign in with it");
                Ok(Verdict::Wrong)
            }
            Err(e) => {
                tracing::error!("Could not check a password: {e}");
                Err(AppError::internal())
            }
        }
    }

    /// Stores the password in the current form. Not needed to sign in, so a failure is only
    /// logged; the next sign-in tries again.
    async fn upgrade(pool: &PgPool, user: &UserModel, stored: &str, password: &str) {
        let Ok(new) = Self::hash(password).await else {
            return;
        };
        match UserService::replace_password(pool, user.id, stored, &new).await {
            Ok(true) => tracing::info!("Upgraded the stored password of user {}", user.id),
            Ok(false) => {} // changed meanwhile
            Err(e) => tracing::warn!(
                "Could not upgrade the password of user {}: {}",
                user.id,
                cause::of_database(&e)
            ),
        }
    }
}
