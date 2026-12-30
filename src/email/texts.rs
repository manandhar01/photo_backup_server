//! What the emails say. Plain text, without a link and without the person's name.

use super::{Mail, Reason};

/// The subject and the text.
pub fn of(mail: &Mail) -> (String, String) {
    match mail {
        Mail::Code { code, reason } => {
            let (noun, what, otherwise) = match reason {
                Reason::Reset => (
                    "password reset",
                    "set a new Photo Backup password",
                    "your password stays as it is",
                ),
                Reason::Confirm => (
                    "email",
                    "confirm this address for your Photo Backup account",
                    "nothing changes",
                ),
            };
            (
                format!("{code} is your Photo Backup {noun} code"),
                format!(
                    "Your code to {what}:\n\n{code}\n\n\
                     It works for 15 minutes. Don't give it to anyone, whoever asks.\n\
                     If you didn't ask for it, you don't have to do anything: {otherwise}.\n"
                ),
            )
        }
        Mail::PasswordReset => (
            "Your Photo Backup password was reset".into(),
            "Your Photo Backup password was just reset with a code sent to this address. Every \
             device was signed out, and a phone backs up again once you sign in on it.\n\n\
             Wasn't you? Then somebody else can read your email. Change your email's password \
             first, then choose \"Forgot your password?\" on the sign-in page.\n"
                .into(),
        ),
        Mail::PasswordChanged => (
            "Your Photo Backup password was changed".into(),
            "Your Photo Backup password was just changed. Your other devices were signed out, and \
             a phone backs up again once you sign in on it.\n\n\
             Wasn't you? Choose \"Forgot your password?\" on the sign-in page and set a new one. \
             That signs every device out.\n"
                .into(),
        ),
        Mail::EmailChanged { to_hint } => (
            "Your Photo Backup email was changed".into(),
            format!(
                "Your Photo Backup account now has another email, {to_hint}. You sign in with that \
                 one from now on, and nothing more comes to this address.\n\n\
                 Wasn't you? Ask whoever runs your Photo Backup server for help: a code can no \
                 longer be sent here.\n"
            ),
        ),
        Mail::GoogleConnected { hint } => (
            "Google was connected to your Photo Backup account".into(),
            format!(
                "The Google account {hint} can now sign in to your Photo Backup account, with \
                 \"Continue with Google\".\n\n\
                 Wasn't you? Choose \"Forgot your password?\" on the sign-in page and set a new \
                 password. That disconnects Google and signs every device out.\n"
            ),
        ),
        Mail::GoogleDisconnected => (
            "Google was disconnected from your Photo Backup account".into(),
            "Google can no longer sign in to your Photo Backup account. You sign in with your \
             password. Your other devices were signed out, and a phone backs up again once you \
             sign in on it.\n\n\
             Wasn't you? Choose \"Forgot your password?\" on the sign-in page and set a new one. \
             That signs every device out.\n"
                .into(),
        ),
    }
}

/// Enough of an address to know one's own: "r…@gmail.com".
pub fn hint(email: &str) -> String {
    let (name, domain) = email.rsplit_once('@').unwrap_or((email, ""));
    let first: String = name.chars().take(1).collect();
    format!("{first}…@{domain}")
}
