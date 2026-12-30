//! Limits on guessing passwords and on registering. Only these: a device that is signed in is
//! never limited. Counts are kept in memory and start again with the server.

use mainstay::limit::{Limiter, visitor};
use std::{net::IpAddr, time::Duration};

use crate::errors::app_error::AppError;

const WINDOW: Duration = Duration::from_secs(15 * 60);
const PER_ACCOUNT: u32 = 10;
const PER_VISITOR: u32 = 30;

/// Attempts at one thing, by who makes them and by the account they are for. Each is counted
/// before it is checked, so many sent at once can't get past the limit.
pub struct AttemptLimit {
    visitors: Limiter,
    accounts: Limiter,
}

impl Default for AttemptLimit {
    fn default() -> Self {
        Self {
            visitors: Limiter::new(PER_VISITOR, WINDOW),
            accounts: Limiter::new(PER_ACCOUNT, WINDOW),
        }
    }
}

impl AttemptLimit {
    pub fn hit_visitor(&self, ip: IpAddr) -> Result<(), AppError> {
        self.visitors
            .hit(&visitor(ip).to_string())
            .map_err(|e| AppError::TooManyRequests(e.retry_after))
    }

    pub fn hit_account(&self, account: &str) -> Result<(), AppError> {
        self.accounts
            .hit(account)
            .map_err(|e| AppError::TooManyRequests(e.retry_after))
    }

    /// Gives a visitor's attempt back: it wasn't a wrong guess.
    pub fn undo_visitor(&self, ip: IpAddr) {
        self.visitors.undo(&visitor(ip).to_string());
    }

    pub fn undo_account(&self, account: &str) {
        self.accounts.undo(account);
    }
}

#[derive(Default)]
pub struct AttemptLimits {
    pub sign_in: AttemptLimit,
    pub registration: AttemptLimit,
    /// Asking for a code by email. Every one counts.
    pub codes: AttemptLimit,
}

impl std::fmt::Debug for AttemptLimits {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AttemptLimits")
    }
}
