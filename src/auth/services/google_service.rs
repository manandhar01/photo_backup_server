//! Signing in with Google: whose account it is, connecting and disconnecting.
//!
//! - An account is found by Google's id for the person. An address can change hands, so it
//!   connects an account by itself only if Google runs that address, the account has confirmed
//!   it, and nothing is connected yet. Any other is connected with the password.
//! - Google never makes an account.
//! - Each change is saved with the account's row locked, and looks again at what allowed it: a new
//!   password at that moment removes the link and ends the sign-ins.

use mainstay::google::{NotVerified, Person};
use sqlx::{Connection, PgConnection};

use crate::app::AppState;
use crate::auth::visitor::Visitor;
use crate::email::{Mail, hint};
use crate::errors::app_error::AppError;
use crate::user::models::UserModel;

/// The same whether or not an account has the address.
const UNKNOWN: &str = "No account uses this Google account. Sign in with your password and \
                       connect it under Account.";
const REFUSED: &str = "Google sign-in didn't work. Try again.";
const NO_KEYS: &str =
    "Google can't be reached right now. Try again, or sign in with your password.";

pub struct GoogleService {}

impl GoogleService {
    /// Whose token it is. One that isn't good counts as a wrong password does.
    pub async fn verified(
        state: &AppState,
        visitor: &Visitor,
        credential: &str,
    ) -> Result<Person, AppError> {
        let Some(google) = &state.google else {
            return Err(AppError::NotFound(
                "Google sign-in isn't set up on this server.".into(),
            ));
        };
        let limit = &state.attempts.sign_in;
        limit.hit_visitor(visitor.ip)?;
        let verified = google.verify(credential).await;
        if matches!(verified, Ok(_) | Err(NotVerified::NoKeys)) {
            limit.undo_visitor(visitor.ip);
        }
        verified.map_err(|e| match e {
            NotVerified::NoKeys => AppError::ServiceUnavailable(NO_KEYS.into()),
            e => {
                tracing::warn!("{e}");
                AppError::BadRequest(REFUSED.into())
            }
        })
    }

    /// The account this person may get into. Connects it if it is theirs by its address.
    pub async fn account(state: &AppState, who: &Person) -> Result<UserModel, AppError> {
        let mut tx = state.db.begin().await.map_err(AppError::unavailable)?;
        let user = Self::find(&mut tx, state, who)
            .await
            .map_err(AppError::unavailable)?
            .ok_or_else(|| AppError::Forbidden(UNKNOWN.into()))?;
        tx.commit().await.map_err(AppError::unavailable)?;
        state.email.wake();
        Ok(user)
    }

    async fn find(
        conn: &mut PgConnection,
        state: &AppState,
        who: &Person,
    ) -> sqlx::Result<Option<UserModel>> {
        let linked = Self::by_link(conn, who).await?;
        if linked.is_some() || !who.email_is_googles {
            return Ok(linked);
        }
        let theirs = sqlx::query_as!(
            UserModel,
            r#"select * from sys_users
               where lower(email) = lower($1) and email_verified_at is not null
                 and deleted_at is null
               for update"#,
            who.email
        )
        .fetch_optional(&mut *conn)
        .await?;
        match theirs {
            None => Ok(None),
            // Another Google account of theirs. It stays the connected one.
            Some(user) if user.google_sub.is_some() => Ok(Some(user)),
            Some(user) => match Self::connect(conn, state, &user, who).await? {
                Some(user) => Ok(Some(user)),
                // Connected at this very moment.
                None => Self::by_link(conn, who).await,
            },
        }
    }

    async fn by_link(conn: &mut PgConnection, who: &Person) -> sqlx::Result<Option<UserModel>> {
        sqlx::query_as!(
            UserModel,
            r#"select * from sys_users where google_sub = $1 and deleted_at is null for update"#,
            who.sub
        )
        .fetch_optional(conn)
        .await
    }

    /// Connects the Google account and tells the person; `None` if another account has it. The
    /// caller has locked the row and seen that nothing is connected.
    pub async fn connect(
        conn: &mut PgConnection,
        state: &AppState,
        user: &UserModel,
        who: &Person,
    ) -> sqlx::Result<Option<UserModel>> {
        // A step of its own, so that the transaction can go on after a refusal.
        let mut step = conn.begin().await?;
        let saved = sqlx::query_as!(
            UserModel,
            r#"update sys_users set google_sub = $2, google_email = $3, updated_at = now()
               where id = $1 returning *"#,
            user.id,
            who.sub,
            who.email
        )
        .fetch_one(&mut *step)
        .await;
        let user = match saved {
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
                step.rollback().await?;
                return Ok(None);
            }
            saved => saved?,
        };
        step.commit().await?;
        let mail = Mail::GoogleConnected {
            hint: hint(&who.email),
        };
        state.email.tell(conn, &user, &mail).await?;
        tracing::info!("Google connected: user_id={}", user.id);
        Ok(Some(user))
    }

    pub async fn disconnect(conn: &mut PgConnection, user_id: i32) -> sqlx::Result<()> {
        sqlx::query!(
            r#"update sys_users set google_sub = null, google_email = null where id = $1"#,
            user_id
        )
        .execute(conn)
        .await?;
        Ok(())
    }
}
