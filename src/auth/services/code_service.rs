//! Codes by email (mainstay's `codes`): to confirm an address, and for a forgotten password.

use mainstay::codes::{self, Checked, For, NotMade};

use crate::app::AppState;
use crate::auth::{services::SignInService, visitor::Visitor};
use crate::email::{Mail, Reason};
use crate::errors::app_error::AppError;

/// One text for every reason: a visitor must not learn whether the address has an account.
const WRONG: &str = "That code isn't right, or it's no longer valid. Ask for a new one.";

/// Why no code was sent. Only for somebody who is signed in.
pub enum NotSent {
    /// One was, less than a minute ago.
    TooSoon,
    Limit(&'static str),
}

pub struct CodeService {}

impl CodeService {
    /// `None` for the id if the address has no account: then no code is right.
    pub fn of(user_id: Option<i32>, email: &str, reason: Reason) -> For<'_> {
        For {
            user_id: user_id.map(i64::from),
            email,
            purpose: match reason {
                Reason::Reset => "reset-password",
                Reason::Confirm => "confirm-email",
            },
        }
    }

    pub fn ensure_email(state: &AppState) -> Result<(), AppError> {
        if state.email.is_set_up() {
            Ok(())
        } else {
            Err(AppError::NotFound(
                "Email isn't set up on this server.".into(),
            ))
        }
    }

    /// Makes a code and queues its email.
    pub async fn send(
        state: &AppState,
        user_id: i32,
        email: &str,
        reason: Reason,
    ) -> Result<Result<(), NotSent>, sqlx::Error> {
        let mut tx = state.db.begin().await?;
        if !state.email.may_send_code(&mut tx, email, reason).await? {
            let why = "Too many codes were sent today. Try again tomorrow.";
            return Ok(Err(NotSent::Limit(why)));
        }
        let whose = Self::of(Some(user_id), email, reason);
        let code = match codes::make(&mut tx, &whose).await {
            Ok(code) => code.to_string(),
            Err(NotMade::TooSoon) => return Ok(Err(NotSent::TooSoon)),
            Err(NotMade::TooManyTries) => {
                tracing::warn!("No code sent to user {user_id}: too many wrong ones");
                let why = "Too many wrong codes. Try again in 15 minutes.";
                return Ok(Err(NotSent::Limit(why)));
            }
            Err(NotMade::Database(e)) => return Err(e),
        };
        let mail = Mail::Code { code, reason };
        state.email.queue(&mut tx, email, &mail).await?;
        tx.commit().await?;
        state.email.wake();
        Ok(Ok(()))
    }

    /// Uses the code up if it is right. Wrong ones count for the visitor as wrong passwords do,
    /// and never for the account: signing in must not depend on codes.
    pub async fn check(
        state: &AppState,
        visitor: &Visitor,
        whose: &For<'_>,
        typed: &str,
    ) -> Result<(), AppError> {
        let limit = &state.attempts.sign_in;
        limit.hit_visitor(visitor.ip)?;
        let checked = codes::check(&state.db, whose, typed).await;
        if !matches!(checked, Ok(Checked::Wrong | Checked::TooManyTries)) {
            limit.undo_visitor(visitor.ip);
        }
        match checked.map_err(AppError::unavailable)? {
            Checked::Right => Ok(()),
            Checked::Wrong | Checked::TooManyTries => Err(SignInService::wrong(WRONG).await),
        }
    }
}
