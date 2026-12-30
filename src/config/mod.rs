//! The server's settings, read and checked once at start. One that is missing or can't be read
//! stops the start. Errors name the setting and never show its value.

use axum::http::HeaderValue;
use mainstay::{
    config::{ConfigError, from_vars, min_length},
    mail::MailConfig,
    secret::Secret,
};
use serde::Deserialize;
use std::{net::IpAddr, ops::RangeInclusive, path::PathBuf, str::FromStr, time::Duration};

use crate::backup::services::BackupConfig;
use crate::email;

const HOUR: u64 = 60 * 60;
const TEN_YEARS_IN_DAYS: u64 = 3650;
const MIB: u64 = 1024 * 1024;

/// How to sign in: what tokens are signed with, and how long they last.
#[derive(Debug, Clone)]
pub struct TokenSettings {
    pub secret: Secret,
    pub access_seconds: i64,
    /// Each refresh gives a new refresh token, so this is how long a device can go without
    /// connecting, e.g. a phone that backs up in the background, before signing in again.
    pub refresh_seconds: i64,
}

#[derive(Debug)]
pub struct Settings {
    pub port: u16,
    pub database_url: Secret,
    pub tokens: TokenSettings,
    pub upload_dir: PathBuf,
    pub max_chunk_bytes: usize,
    /// How long an upload that misses chunks is kept without new ones.
    pub upload_temp_ttl: Duration,
    /// Days trashed media is kept before it is deleted for good.
    pub trash_retention_days: u32,
    /// Time between scheduled integrity scans; `None` turns them off.
    pub integrity_scan_interval: Option<Duration>,
    /// Uploads are refused when they would leave less free disk space than this.
    pub min_free_bytes: u64,
    /// Whether videos browsers can't play (e.g. iPhone HEVC) get an H.264 copy.
    pub video_conversion: bool,
    /// For clock times recorded without a zone (most photos' EXIF dates, dates in filenames).
    pub timezone: chrono_tz::Tz,
    /// `None` when BACKUP_DIR isn't set.
    pub backup: Option<BackupConfig>,
    /// Whether anyone may register, not only the first account.
    pub allow_registration: bool,
    /// Lowercase emails of admin accounts.
    pub admin_emails: Vec<String>,
    /// Reverse proxies whose `X-Forwarded-For` is believed.
    pub trusted_proxies: Vec<IpAddr>,
    /// Web apps that may call the server; empty for any.
    pub frontend_origins: Vec<HeaderValue>,
    /// The mail servers; without one, nobody can be sent a code.
    pub mail: MailConfig,
    /// This server's client id at Google; without one, nobody can sign in with Google.
    pub google_client_id: Option<String>,
}

/// The settings as written. Their names are the fields' in capitals.
#[derive(Deserialize)]
struct Written {
    port: Option<u64>,
    database_url: Secret,
    jwt_secret: Secret,
    jwt_validity: Option<u64>,
    jwt_refresh_validity: Option<u64>,
    upload_dir: Option<PathBuf>,
    max_chunk_bytes: Option<u64>,
    upload_temp_ttl_hours: Option<u64>,
    trash_retention_days: Option<u64>,
    integrity_scan_interval_hours: Option<u64>,
    min_free_space_mb: Option<u64>,
    video_conversion: Option<String>,
    default_timezone: Option<String>,
    backup_dir: Option<PathBuf>,
    backup_interval_hours: Option<u64>,
    backup_keep_dumps: Option<u64>,
    backup_keep_removed_days: Option<u64>,
    pg_dump_path: Option<String>,
    allow_registration: Option<String>,
    admin_emails: Option<String>,
    trusted_proxies: Option<String>,
    frontend_origin: Option<String>,
    google_client_id: Option<String>,
}

const NAMES: [&str; 23] = [
    "PORT",
    "DATABASE_URL",
    "JWT_SECRET",
    "JWT_VALIDITY",
    "JWT_REFRESH_VALIDITY",
    "UPLOAD_DIR",
    "MAX_CHUNK_BYTES",
    "UPLOAD_TEMP_TTL_HOURS",
    "TRASH_RETENTION_DAYS",
    "INTEGRITY_SCAN_INTERVAL_HOURS",
    "MIN_FREE_SPACE_MB",
    "VIDEO_CONVERSION",
    "DEFAULT_TIMEZONE",
    "BACKUP_DIR",
    "BACKUP_INTERVAL_HOURS",
    "BACKUP_KEEP_DUMPS",
    "BACKUP_KEEP_REMOVED_DAYS",
    "PG_DUMP_PATH",
    "ALLOW_REGISTRATION",
    "ADMIN_EMAILS",
    "TRUSTED_PROXIES",
    "FRONTEND_ORIGIN",
    "GOOGLE_CLIENT_ID",
];

/// Used exactly as written. In the others, spaces around the value don't count.
const EXACT: [&str; 4] = ["DATABASE_URL", "JWT_SECRET", "UPLOAD_DIR", "PG_DUMP_PATH"];

fn names() -> impl Iterator<Item = &'static str> {
    NAMES.into_iter().chain(MailConfig::NAMES)
}

impl Settings {
    /// Reads `.env`, if there is one, and the environment, which wins.
    pub fn from_env() -> Result<Self, String> {
        match dotenvy::dotenv() {
            Ok(_) => {}
            Err(e) if e.not_found() => {}
            // Its own text shows the line.
            Err(dotenvy::Error::LineParse(line, _)) => return Err(unreadable_line(&line)),
            Err(_) => return Err("the .env file can't be read".into()),
        }

        let mut vars = Vec::new();
        for name in names() {
            if let Some(value) = std::env::var_os(name) {
                let value = value
                    .into_string()
                    .map_err(|_| ConfigError::WrongForm(name.into()).to_string())?;
                vars.push((name.to_string(), value));
            }
        }
        Self::from_vars(vars)
    }

    fn from_vars(vars: Vec<(String, String)>) -> Result<Self, String> {
        let mail = MailConfig::from_vars(vars.iter().cloned()).map_err(|e| e.to_string())?;
        email::check(&mail)?;
        // `NAME=` with nothing after it is the same as no line.
        let vars = vars
            .into_iter()
            .filter(|(_, value)| !value.trim().is_empty())
            .map(|(name, value)| match EXACT.contains(&name.as_str()) {
                true => (name, value),
                false => (name, value.trim().to_string()),
            });
        let s: Written = from_vars(vars).map_err(|e| e.to_string())?;

        min_length("JWT_SECRET", &s.jwt_secret, 32).map_err(|e| e.to_string())?;
        // Its own error can show parts of the address.
        sqlx::postgres::PgConnectOptions::from_str(s.database_url.expose())
            .map_err(|_| "DATABASE_URL isn't a Postgres address (not shown here)")?;

        let max_days = TEN_YEARS_IN_DAYS;
        let max_hours = max_days * 24;
        let max_seconds = max_hours * HOUR;
        let hours = |n: u64| Duration::from_secs(n * HOUR);
        let every = |n: u64| (n > 0).then(|| hours(n));

        let backup_interval = number(
            "BACKUP_INTERVAL_HOURS",
            s.backup_interval_hours,
            24,
            0..=max_hours,
        )?;
        let keep_dumps = number("BACKUP_KEEP_DUMPS", s.backup_keep_dumps, 14, 1..=10_000)?;
        let keep_removed_days = number(
            "BACKUP_KEEP_REMOVED_DAYS",
            s.backup_keep_removed_days,
            30,
            0..=max_days,
        )?;
        let backup = s.backup_dir.map(|dir| BackupConfig {
            dir,
            interval: every(backup_interval),
            keep_dumps: keep_dumps as usize,
            keep_removed_days: keep_removed_days as u32,
            pg_dump: s.pg_dump_path.unwrap_or_else(|| "pg_dump".into()),
            database_url: s.database_url.clone(),
        });

        Ok(Self {
            port: number("PORT", s.port, 3000, 1..=u64::from(u16::MAX))? as u16,
            database_url: s.database_url,
            tokens: TokenSettings {
                secret: s.jwt_secret,
                access_seconds: number("JWT_VALIDITY", s.jwt_validity, HOUR, 1..=max_seconds)?
                    as i64,
                refresh_seconds: number(
                    "JWT_REFRESH_VALIDITY",
                    s.jwt_refresh_validity,
                    90 * 24 * HOUR,
                    1..=max_seconds,
                )? as i64,
            },
            upload_dir: s.upload_dir.unwrap_or_else(|| "./uploads".into()),
            // The phone app sends 8 MiB at a time: with less, no larger photo could be backed up.
            max_chunk_bytes: number(
                "MAX_CHUNK_BYTES",
                s.max_chunk_bytes,
                16 * MIB,
                8 * MIB..=1024 * MIB,
            )? as usize,
            upload_temp_ttl: hours(number(
                "UPLOAD_TEMP_TTL_HOURS",
                s.upload_temp_ttl_hours,
                24,
                1..=max_hours,
            )?),
            trash_retention_days: number(
                "TRASH_RETENTION_DAYS",
                s.trash_retention_days,
                30,
                1..=max_days,
            )? as u32,
            integrity_scan_interval: every(number(
                "INTEGRITY_SCAN_INTERVAL_HOURS",
                s.integrity_scan_interval_hours,
                7 * 24,
                0..=max_hours,
            )?),
            min_free_bytes: s.min_free_space_mb.unwrap_or(1024).saturating_mul(MIB),
            video_conversion: match s.video_conversion.map(|v| v.to_lowercase()).as_deref() {
                None | Some("true" | "on" | "1" | "yes") => true,
                Some("false" | "off" | "0" | "no") => false,
                Some(_) => return Err("VIDEO_CONVERSION must be true or false".into()),
            },
            timezone: match s.default_timezone {
                None => chrono_tz::UTC,
                Some(name) => name
                    .parse()
                    .map_err(|_| "DEFAULT_TIMEZONE must be a name like Asia/Kathmandu")?,
            },
            backup,
            // Only these two words, so that a guess can't open it.
            allow_registration: match s.allow_registration.map(|v| v.to_lowercase()).as_deref() {
                None | Some("false") => false,
                Some("true") => true,
                Some(_) => return Err("ALLOW_REGISTRATION must be true or false".into()),
            },
            admin_emails: list(s.admin_emails.as_deref())
                .map(str::to_ascii_lowercase)
                .collect(),
            trusted_proxies: list(s.trusted_proxies.as_deref())
                .map(str::parse)
                .collect::<Result<_, _>>()
                .map_err(|_| "TRUSTED_PROXIES must be IP addresses separated by commas")?,
            frontend_origins: list(s.frontend_origin.as_deref())
                .map(origin)
                .collect::<Option<_>>()
                .ok_or(
                    "FRONTEND_ORIGIN must be addresses like https://photos.example.com, \
                     without a path, separated by commas",
                )?,
            mail,
            google_client_id: match s.google_client_id {
                Some(id) if !is_client_id(&id) => {
                    return Err(format!("GOOGLE_CLIENT_ID must end in {CLIENT_ID_END}"));
                }
                id => id,
            },
        })
    }
}

fn number(
    name: &str,
    written: Option<u64>,
    default: u64,
    allowed: RangeInclusive<u64>,
) -> Result<u64, String> {
    let n = written.unwrap_or(default);
    if allowed.contains(&n) {
        return Ok(n);
    }
    let (from, to) = (allowed.start(), allowed.end());
    Err(format!("{name} must be from {from} to {to}"))
}

fn list(written: Option<&str>) -> impl Iterator<Item = &str> {
    written
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

const CLIENT_ID_END: &str = ".apps.googleusercontent.com";

/// Something else that Google gives, such as the secret, would otherwise be shown to everybody.
fn is_client_id(written: &str) -> bool {
    let name = written.strip_suffix(CLIENT_ID_END);
    name.is_some_and(|name| {
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    })
}

/// An origin the way browsers send it, which is all it is compared with.
fn origin(written: &str) -> Option<HeaderValue> {
    let url = url::Url::parse(written).ok()?;
    let only_origin = matches!(url.scheme(), "http" | "https")
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none()
        && url.username().is_empty()
        && url.password().is_none();
    only_origin.then(|| url.origin().ascii_serialization().parse().ok())?
}

fn unreadable_line(line: &str) -> String {
    let name = line.split('=').next().unwrap_or_default().trim();
    let name = name.strip_prefix("export ").unwrap_or(name).trim();
    if names().any(|known| known == name) {
        format!("the line {name} in the .env file can't be read (not shown here)")
    } else {
        "a line in the .env file can't be read (not shown here)".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NEEDED: [(&str, &str); 2] = [
        (
            "DATABASE_URL",
            "postgres://someone:marker-db@localhost/photos",
        ),
        ("JWT_SECRET", "marker-jwt-0123456789-0123456789"),
    ];

    fn read(changed: &[(&str, &str)]) -> Result<Settings, String> {
        let kept = NEEDED
            .iter()
            .filter(|(name, _)| changed.iter().all(|(c, _)| c != name));
        let vars = kept.chain(changed);
        Settings::from_vars(vars.map(|(n, v)| (n.to_string(), v.to_string())).collect())
    }

    #[test]
    fn everything_else_has_a_default() {
        let all_blank: Vec<_> = names()
            .filter(|n| NEEDED.iter().all(|(needed, _)| needed != n))
            .map(|n| (n, " "))
            .collect();
        for s in [read(&[]).unwrap(), read(&all_blank).unwrap()] {
            assert_eq!(s.port, 3000);
            assert_eq!(s.tokens.access_seconds, 3600);
            assert_eq!(s.tokens.refresh_seconds, 7_776_000);
            assert_eq!(s.upload_dir, PathBuf::from("./uploads"));
            assert_eq!(s.max_chunk_bytes, 16_777_216);
            assert_eq!(s.upload_temp_ttl, Duration::from_secs(24 * 3600));
            assert_eq!(s.trash_retention_days, 30);
            assert_eq!(
                s.integrity_scan_interval,
                Some(Duration::from_secs(7 * 24 * 3600))
            );
            assert_eq!(s.min_free_bytes, 1024 * 1024 * 1024);
            assert!(s.video_conversion && !s.allow_registration && s.backup.is_none());
            assert_eq!(s.timezone, chrono_tz::UTC);
            assert!(s.admin_emails.is_empty() && s.trusted_proxies.is_empty());
            assert!(s.frontend_origins.is_empty());
            assert!(s.mail.main.host.is_none() && s.mail.backup.host.is_none());
        }
    }

    #[test]
    fn settings_are_read() {
        let s = read(&[
            ("PORT", " 4000 "),
            ("JWT_VALIDITY", "60"),
            ("JWT_REFRESH_VALIDITY", "12345"),
            ("INTEGRITY_SCAN_INTERVAL_HOURS", "0"),
            ("MIN_FREE_SPACE_MB", "0"),
            ("VIDEO_CONVERSION", "Off"),
            ("DEFAULT_TIMEZONE", "Asia/Kathmandu"),
            ("BACKUP_DIR", "/backup"),
            ("BACKUP_INTERVAL_HOURS", "0"),
            ("BACKUP_KEEP_DUMPS", "3"),
            ("ALLOW_REGISTRATION", "TRUE"),
            ("ADMIN_EMAILS", "Me@Example.com, ,you@example.com"),
            ("TRUSTED_PROXIES", "127.0.0.1, ::1"),
            ("GOOGLE_CLIENT_ID", "12-ab.apps.googleusercontent.com"),
            ("SMTP_HOST", "smtp.example.com"),
            ("SMTP_USER", "user"),
            ("SMTP_PASS", " with spaces "),
            ("MAIL_FROM", "Photos <photos@example.com>"),
            ("SMTP_BACKUP_HOST", "smtp2.example.com"),
            ("SMTP_BACKUP_PORT", "2525"),
            (
                "FRONTEND_ORIGIN",
                "http://localhost:3000, https://Photos.example.com/",
            ),
        ])
        .unwrap();
        assert_eq!(s.port, 4000);
        assert_eq!(s.tokens.access_seconds, 60);
        assert_eq!(s.tokens.refresh_seconds, 12345);
        assert_eq!(s.integrity_scan_interval, None);
        assert_eq!(s.min_free_bytes, 0);
        assert!(!s.video_conversion && s.allow_registration);
        assert_eq!(s.timezone, chrono_tz::Asia::Kathmandu);
        let backup = s.backup.unwrap();
        assert_eq!((backup.interval, backup.keep_dumps), (None, 3));
        assert_eq!(backup.pg_dump, "pg_dump");
        assert_eq!(s.admin_emails, ["me@example.com", "you@example.com"]);
        assert_eq!(s.trusted_proxies.len(), 2);
        assert_eq!(s.mail.main.host.as_deref(), Some("smtp.example.com"));
        assert_eq!(s.mail.main.password.unwrap().expose(), " with spaces ");
        assert_eq!(s.mail.backup.port, 2525);
        assert!(s.google_client_id.is_some());
        assert_eq!(
            s.frontend_origins,
            ["http://localhost:3000", "https://photos.example.com"]
        );
    }

    /// Trimming either could sign everyone out, or lose sight of the photos.
    #[test]
    fn secrets_and_folders_are_kept_as_written() {
        let secret = " marker-jwt-0123456789-0123456789 ";
        let s = read(&[("JWT_SECRET", secret), ("UPLOAD_DIR", "/photos ")]).unwrap();
        assert_eq!(s.tokens.secret.expose(), secret);
        assert_eq!(s.upload_dir, PathBuf::from("/photos "));
    }

    #[test]
    fn a_wrong_setting_is_named_and_not_shown() {
        for (name, value) in [
            ("DATABASE_URL", ""),
            ("DATABASE_URL", "marker"),
            (
                "DATABASE_URL",
                "postgres://someone:marker@localhost:marker/photos",
            ),
            ("JWT_SECRET", ""),
            ("JWT_SECRET", "marker-0123456789-0123456789-01"),
            ("PORT", "marker"),
            ("PORT", "0"),
            ("PORT", "70000"),
            ("JWT_VALIDITY", "-1"),
            ("JWT_VALIDITY", "0"),
            ("JWT_REFRESH_VALIDITY", "9000000000"),
            ("MAX_CHUNK_BYTES", "16MB"),
            ("MAX_CHUNK_BYTES", "4194304"),
            ("UPLOAD_TEMP_TTL_HOURS", "0"),
            ("TRASH_RETENTION_DAYS", "0"),
            ("TRASH_RETENTION_DAYS", "30 days"),
            ("INTEGRITY_SCAN_INTERVAL_HOURS", "weekly"),
            ("MIN_FREE_SPACE_MB", "1.5"),
            ("VIDEO_CONVERSION", "marker"),
            ("DEFAULT_TIMEZONE", "marker"),
            // Also without BACKUP_DIR: it would be found out only on the day it is set.
            ("BACKUP_INTERVAL_HOURS", "daily"),
            ("BACKUP_KEEP_DUMPS", "0"),
            ("BACKUP_KEEP_REMOVED_DAYS", "4000"),
            ("ALLOW_REGISTRATION", "yes"),
            ("TRUSTED_PROXIES", "10.0.0.0/8"),
            ("TRUSTED_PROXIES", "127.0.0.1, marker"),
            ("FRONTEND_ORIGIN", "*"),
            ("FRONTEND_ORIGIN", "marker.example.com"),
            ("FRONTEND_ORIGIN", "https://photos.example.com/marker"),
            ("GOOGLE_CLIENT_ID", "marker"),
            (
                "GOOGLE_CLIENT_ID",
                "https://marker.apps.googleusercontent.com",
            ),
            ("SMTP_HOST", "https://marker.example.com"),
            ("SMTP_PORT", "marker"),
            ("SMTP_BACKUP_HOST", "marker.example.com"),
        ] {
            let error = read(&[(name, value)]).expect_err(&format!("{name}={value}"));
            assert!(error.contains(name), "{name}={value}: {error}");
            assert!(!error.contains("marker"), "{error}");
        }
    }

    /// Found out at the start, not when somebody has forgotten their password.
    #[test]
    fn mail_settings_that_dont_fit_together_stop_the_start() {
        let host = ("SMTP_HOST", "marker.example.com");
        let from = ("MAIL_FROM", "marker");
        for (vars, name) in [
            (vec![host], "MAIL_FROM"),
            (vec![host, from], "MAIL_FROM"),
            (
                vec![
                    host,
                    ("MAIL_FROM", "a@example.com"),
                    ("SMTP_USER", "marker"),
                ],
                "SMTP_PASS",
            ),
        ] {
            let error = read(&vars).unwrap_err();
            assert!(error.contains(name), "{error}");
            assert!(!error.contains("marker"), "{error}");
        }
    }

    #[test]
    fn an_unreadable_line_is_named_and_not_shown() {
        for line in ["JWT_SECRET=\"marker", "export JWT_SECRET = marker marker"] {
            let error = unreadable_line(line);
            assert!(error.contains("JWT_SECRET"), "{error}");
            assert!(!error.contains("marker"), "{error}");
        }
        assert!(!unreadable_line("marker").contains("marker"));
    }

    #[test]
    fn printing_the_settings_shows_no_secret() {
        let printed = format!("{:?}", read(&[("BACKUP_DIR", "/backup")]).unwrap());
        assert!(!printed.contains("marker"), "{printed}");
    }

    #[test]
    fn every_setting_is_documented() {
        let docs = include_str!("../../docs/running.md");
        let example = include_str!("../../env.example");
        for name in names() {
            assert!(docs.contains(&format!("| `{name}` |")), "docs: {name}");
            let line = format!("{name}=");
            assert!(example.lines().any(|l| l.starts_with(&line)), "{name}");
        }
    }
}
