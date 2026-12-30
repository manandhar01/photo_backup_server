//! Handing a sign-in from the phone's browser to the phone app.
//!
//! The app makes up a secret (the verifier) and opens the web app with its SHA-256 (the
//! challenge). Somebody signs in with Google there, and the browser goes back to the app with a
//! code. Another app could catch that link, but only ours has the verifier that the code needs.

use std::{
    collections::HashMap,
    sync::{Mutex, PoisonError},
    time::Duration,
};
use tokio::time::Instant;

use crate::user::models::UserModel;
use crate::utility::hex::{sha256, to_hex};

const WORKS: Duration = Duration::from_secs(2 * 60);

struct Waiting {
    user_id: i32,
    session_version: i32,
    challenge: String,
    until: Instant,
}

/// Kept in memory, by hash: after a restart the person presses the button again.
#[derive(Default)]
pub struct PhoneCodes(Mutex<HashMap<String, Waiting>>);

impl PhoneCodes {
    pub fn is_challenge(text: &str) -> bool {
        text.len() == 64 && text.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
    }

    /// A code for this account, in place of an earlier one.
    pub fn give(&self, user: &UserModel, challenge: &str) -> String {
        let code = to_hex(&rand::random::<[u8; 32]>());
        let now = Instant::now();
        let mut waiting = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        waiting.retain(|_, w| w.until > now && w.user_id != user.id);
        waiting.insert(
            sha256(&code),
            Waiting {
                user_id: user.id,
                session_version: user.session_version,
                challenge: challenge.into(),
                until: now + WORKS,
            },
        );
        code
    }

    /// Whose code it is, by id and `session_version`. It is gone after that, also when the
    /// verifier is wrong.
    pub fn take(&self, code: &str, verifier: &str) -> Option<(i32, i32)> {
        let mut waiting = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let found = waiting.remove(&sha256(code))?;
        (found.until > Instant::now() && found.challenge == sha256(verifier))
            .then_some((found.user_id, found.session_version))
    }
}

impl std::fmt::Debug for PhoneCodes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PhoneCodes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(id: i32) -> UserModel {
        UserModel {
            id,
            uuid: uuid::Uuid::nil(),
            email: String::new(),
            username: String::new(),
            password_hash: None,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            session_version: 7,
            email_verified_at: None,
            google_sub: None,
            google_email: None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_code_works_once_with_its_verifier_and_not_for_long() {
        let codes = PhoneCodes::default();
        let challenge = sha256("secret");
        assert!(PhoneCodes::is_challenge(&challenge));
        assert!(!PhoneCodes::is_challenge(&challenge.to_uppercase()));
        assert!(!PhoneCodes::is_challenge("secret"));

        let code = codes.give(&user(1), &challenge);
        assert_eq!(codes.take(&code, "secret"), Some((1, 7)));
        assert_eq!(codes.take(&code, "secret"), None);

        // A wrong guess ends it.
        let code = codes.give(&user(1), &challenge);
        assert_eq!(codes.take(&code, "guess"), None);
        assert_eq!(codes.take(&code, "secret"), None);

        let code = codes.give(&user(1), &challenge);
        tokio::time::advance(WORKS).await;
        assert_eq!(codes.take(&code, "secret"), None);

        // One for each account.
        let first = codes.give(&user(1), &challenge);
        let other = codes.give(&user(2), &challenge);
        let second = codes.give(&user(1), &challenge);
        assert_eq!(codes.take(&first, "secret"), None);
        assert_eq!(codes.take(&other, "secret"), Some((2, 7)));
        assert_eq!(codes.take(&second, "secret"), Some((1, 7)));
    }
}
