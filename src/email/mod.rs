//! Emails: one-time codes, and word about a change to how somebody signs in.
//!
//! Nothing sends one directly. [`Email::queue`] puts it into mainstay's outbox, in the transaction
//! that it is about, and a worker sends it, again later if that fails. Without a mail server
//! (`SMTP_HOST`) the server runs all the same, and what needs an email asks [`Email::is_set_up`]
//! first. A second one (`SMTP_BACKUP_HOST`) gets what the main one doesn't take.
//!
//! Every 10 minutes the log says whether email works: an email about that couldn't arrive.

mod texts;

use std::{sync::Arc, time::Duration};

use lettre::{
    Message,
    message::{Mailbox, header::ContentType},
};
use mainstay::{
    cause,
    mail::{
        MailConfig, Mailer, Via,
        check::{Checked, Queue, Status, once, pause},
    },
    outbox::{self, Due, New, NotSent, Outbox, Schedule},
    workers::Workers,
};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};

use crate::errors::app_error::AppError;
use crate::user::models::UserModel;
pub use texts::hint;

/// As long as mainstay's codes work.
const CODE_WORKS: Duration = Duration::from_secs(15 * 60);
const DAY: Duration = Duration::from_secs(24 * 3600);

/// An email, as it waits in the outbox. Without `Debug`: it can hold a code.
#[derive(Serialize, Deserialize)]
pub enum Mail {
    Code {
        code: String,
        reason: Reason,
    },
    /// With a code.
    PasswordReset,
    /// With the old one.
    PasswordChanged,
    /// To the address the account had. `to_hint` is the new one, by [`hint`].
    EmailChanged {
        to_hint: String,
    },
    /// `hint` is the Google account's address, by [`hint`].
    GoogleConnected {
        hint: String,
    },
    GoogleDisconnected,
}

/// What a code is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reason {
    Reset,
    Confirm,
}

/// Every kind of a code starts with it.
const CODE_KINDS: &str = "code-";
/// How many codes for one reason, and how many notices, go to an address in a day.
const DAILY_TO_ONE: i64 = 10;
/// How many codes go out in a day. Mail providers take only so many emails, and anybody can ask
/// for a code.
const DAILY_CODES: i64 = 50;
/// The lock for counting codes. Any number that no other lock has.
const COUNTING: i64 = 7236502;

impl Reason {
    fn kind(self) -> &'static str {
        match self {
            Self::Reset => "code-reset",
            Self::Confirm => "code-confirm",
        }
    }
}

impl Mail {
    /// The word for it in the outbox and the log.
    fn kind(&self) -> &'static str {
        match self {
            Self::Code { reason, .. } => reason.kind(),
            Self::PasswordReset => "password-reset",
            Self::PasswordChanged => "password-changed",
            Self::EmailChanged { .. } => "email-changed",
            Self::GoogleConnected { .. } => "google-connected",
            Self::GoogleDisconnected => "google-disconnected",
        }
    }
}

struct Smtp {
    mailer: Mailer,
    /// The sender's, for the id of each email.
    domain: String,
}

impl Smtp {
    fn new(config: &MailConfig) -> Result<Option<Self>, String> {
        let Some(mailer) = config.mailer().map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        let from = config.main.from.as_deref();
        let from: Mailbox = from
            .and_then(|from| from.parse().ok())
            .ok_or("MAIL_FROM isn't an email address")?;
        Ok(Some(Self {
            mailer,
            domain: from.email.domain().into(),
        }))
    }
}

/// Whether the settings fit together. An error names the one that doesn't, never its value.
pub fn check(config: &MailConfig) -> Result<(), String> {
    Smtp::new(config).map(|_| ())
}

/// Sends the server's emails, if it has a mail server. Clones share it.
#[derive(Clone)]
pub struct Email {
    pool: PgPool,
    outbox: Outbox,
    smtp: Option<Arc<Smtp>>,
}

impl std::fmt::Debug for Email {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Email")
    }
}

impl Email {
    pub fn new(pool: PgPool, config: &MailConfig) -> Result<Self, String> {
        Ok(Self {
            smtp: Smtp::new(config)?.map(Arc::new),
            outbox: Outbox::new(pool.clone(), Schedule::default()),
            pool,
        })
    }

    pub fn is_set_up(&self) -> bool {
        self.smtp.is_some()
    }

    /// Puts an email into the outbox, in the caller's transaction. After the commit the caller
    /// calls [`Email::wake`]. Without a mail server it does nothing.
    pub async fn queue(&self, conn: &mut PgConnection, to: &str, mail: &Mail) -> sqlx::Result<()> {
        if !self.is_set_up() {
            return Ok(());
        }
        let is_code = matches!(mail, Mail::Code { .. });
        if !is_code && !self.may_send_notice(conn, to).await? {
            return Ok(());
        }
        let payload = serde_json::to_value(mail).map_err(|e| sqlx::Error::Encode(e.into()))?;
        if is_code {
            // It no longer works.
            outbox::withdraw(conn, Some(mail.kind()), to).await?;
        }
        let new = New {
            kind: mail.kind(),
            to,
            payload: &payload,
            expires_in: is_code.then_some(CODE_WORKS),
        };
        outbox::queue(conn, &new).await?;
        Ok(())
    }

    /// Tells somebody about a change to their account. Only at an address that is known to be
    /// theirs: another could be a stranger's.
    pub async fn tell(
        &self,
        conn: &mut PgConnection,
        user: &UserModel,
        mail: &Mail,
    ) -> sqlx::Result<()> {
        match user.email_verified_at {
            Some(_) => self.queue(conn, &user.email, mail).await,
            None => Ok(()),
        }
    }

    /// Codes that wait for an address that the account no longer has.
    pub async fn withdraw_codes(&self, conn: &mut PgConnection, to: &str) -> sqlx::Result<()> {
        for reason in [Reason::Reset, Reason::Confirm] {
            outbox::withdraw(conn, Some(reason.kind()), to).await?;
        }
        Ok(())
    }

    /// Has the worker look now.
    pub fn wake(&self) {
        self.outbox.wake();
    }

    /// Starts the sender and the check.
    pub fn start(&self, workers: &mut Workers) {
        if !self.is_set_up() {
            tracing::info!("SMTP_HOST is not set: nobody can be sent a code by email");
            return;
        }
        let email = self.clone();
        self.outbox.start(workers, move |due| {
            let email = email.clone();
            async move { email.send(due).await }
        });
        let email = self.clone();
        workers.spawn("email check", move |stop| {
            let email = email.clone();
            async move {
                let mut signed_in = None;
                let mut worked = true;
                loop {
                    let status = tokio::select! {
                        () = stop.stopped() => return Ok(()),
                        status = email.check(&mut signed_in) => status,
                    };
                    let Some(status) = status else {
                        return Ok(());
                    };
                    tracing::info!("{}", status.line("email:"));
                    tokio::select! {
                        () = stop.stopped() => return Ok(()),
                        () = tokio::time::sleep(pause(&mut worked, &status)) => {}
                    }
                }
            }
        });
    }

    /// Whether email works; `None` without a mail server. `signed_in` is whether the last check
    /// could sign in, `None` at the start.
    async fn check(&self, signed_in: &mut Option<bool>) -> Option<Status> {
        let result = self.smtp.as_ref()?.mailer.check().await;
        let Checked {
            status,
            queue_error,
        } = once(signed_in, result, self).await;
        if let Some(e) = queue_error {
            tracing::error!("Could not read the emails that wait: {}", cause::of(&e));
        }
        Some(status)
    }

    /// Sends what is due, as the worker does.
    #[cfg(test)]
    pub async fn send_due(&self, stop: &mainstay::serve::Stop) -> sqlx::Result<outbox::Pass> {
        self.outbox.send_due(stop, |due| self.send(due)).await
    }

    async fn send(&self, due: Due) -> Result<(), NotSent> {
        let never = |why: &'static str| NotSent {
            error: anyhow::anyhow!(why),
            own_words: why.into(),
            try_again: false,
        };
        let smtp = self.smtp.as_ref().ok_or(never("no mail server"))?;
        let to: Mailbox = due
            .to
            .parse()
            .map_err(|_| never("the address can't be used for an email"))?;
        let mail: Mail = serde_json::from_value(due.payload)
            .map_err(|_| never("the saved email can't be read"))?;
        let (subject, body) = texts::of(&mail);
        // The same each time, so one that comes twice can be known by it.
        let id = format!("<{}.photo-backup@{}>", due.id, smtp.domain);
        let sent = smtp.mailer.send(Via::Either, |from| {
            Ok(Message::builder()
                .message_id(Some(id.clone()))
                .from(from.clone())
                .to(to.clone())
                .subject(subject.clone())
                .header(ContentType::TEXT_PLAIN)
                .body(body.clone())?)
        });
        sent.await.map_err(|e| NotSent {
            own_words: e.own_words(),
            error: e.into(),
            try_again: true,
        })
    }

    /// Whether another code may be sent to this address today. Call it in the transaction that
    /// then queues the code: until that ends, nobody else counts.
    pub async fn may_send_code(
        &self,
        conn: &mut PgConnection,
        to: &str,
        reason: Reason,
    ) -> sqlx::Result<bool> {
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(COUNTING)
            .execute(&mut *conn)
            .await?;
        let (to_them, to_all): (i64, i64) = sqlx::query_as(
            "SELECT count(*) FILTER (WHERE lower(to_address) = lower($1) AND kind = $3),
                    count(*)
             FROM sys_email_outbox
             WHERE starts_with(kind, $2) AND created_at > now() - interval '1 day'",
        )
        .bind(to)
        .bind(CODE_KINDS)
        .bind(reason.kind())
        .fetch_one(conn)
        .await?;
        let may = to_them < DAILY_TO_ONE && to_all < DAILY_CODES;
        if !may {
            tracing::warn!("No code sent: too many in a day");
        }
        Ok(may)
    }

    /// The same for what isn't a code, such as word of each new password.
    async fn may_send_notice(&self, conn: &mut PgConnection, to: &str) -> sqlx::Result<bool> {
        let sent: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM sys_email_outbox
             WHERE lower(to_address) = lower($1) AND NOT starts_with(kind, $2)
               AND created_at > now() - interval '1 day'",
        )
        .bind(to)
        .bind(CODE_KINDS)
        .fetch_one(conn)
        .await?;
        if sent >= DAILY_TO_ONE {
            tracing::warn!("A notice wasn't sent: too many to one address in a day");
        }
        Ok(sent < DAILY_TO_ONE)
    }
}

/// The address in lowercase, or why it can't be one. Whether it exists, only a code can tell.
pub fn normalize(raw: &str) -> Result<String, AppError> {
    let email = raw.trim();
    // Letters of other alphabets are out: some look like ours, and few mail servers take them.
    let fits = |c: char| c.is_ascii_graphic() && !"@,;:<>()[]\\\"".contains(c);
    let good = email.split_once('@').is_some_and(|(name, domain)| {
        !name.is_empty()
            && email.len() <= 254
            && name.chars().chain(domain.chars()).all(fits)
            && domain.contains('.')
            && domain.split('.').all(|part| !part.is_empty())
    });
    // The mail library has the last word: what it can't read would never be sent.
    if good && email.parse::<lettre::Address>().is_ok() {
        Ok(email.to_ascii_lowercase())
    } else {
        Err(AppError::BadRequest("A valid email is required".into()))
    }
}

impl Queue for Email {
    /// Whether an email failed twice and none was sent since it was written. One bad address
    /// doesn't count: other emails go out after it.
    async fn takes_nothing(&self) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM sys_email_outbox
              WHERE sent_at IS NULL AND gave_up_at IS NULL AND last_error IS NOT NULL
                AND attempts >= 2
                AND created_at > COALESCE((SELECT max(sent_at) FROM sys_email_outbox), '-infinity'))",
        )
        .fetch_one(&self.pool)
        .await?)
    }

    async fn try_again(&self) -> anyhow::Result<()> {
        self.outbox.retry_failed(DAY).await?;
        Ok(())
    }
}
