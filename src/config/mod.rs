use dotenvy::dotenv;
use std::env;

pub fn get_jwt_secret() -> String {
    dotenv().ok();

    env::var("JWT_SECRET").expect("JWT_SECRET must be set")
}

pub fn get_access_token_expiry() -> i64 {
    dotenv().ok();

    let default_value = 60 * 60;

    env::var("JWT_VALIDITY")
        .unwrap_or_else(|_| format!("{default_value}"))
        .parse::<i64>()
        .unwrap_or(default_value)
}

/// 90 days. Each refresh issues a new refresh token, so this is how long a device can go without connecting —
/// e.g. a phone that backs up in the background — before signing in again.
const DEFAULT_REFRESH_TOKEN_SECONDS: i64 = 90 * 24 * 60 * 60;

pub fn get_refresh_token_expiry() -> i64 {
    dotenv().ok();

    let default_value = DEFAULT_REFRESH_TOKEN_SECONDS;

    env::var("JWT_REFRESH_VALIDITY")
        .unwrap_or_else(|_| format!("{default_value}"))
        .parse::<i64>()
        .unwrap_or(default_value)
}

pub fn get_upload_dir() -> std::path::PathBuf {
    env::var("UPLOAD_DIR")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "./uploads".to_string())
        .into()
}

/// How long an unfinished upload's chunks are kept without activity.
pub fn get_upload_temp_ttl() -> std::time::Duration {
    let default_hours = 24;

    let hours = env::var("UPLOAD_TEMP_TTL_HOURS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|h| *h > 0)
        .unwrap_or(default_hours);

    std::time::Duration::from_secs(hours * 60 * 60)
}

/// How long trashed media is kept before it is deleted for good.
pub fn get_trash_retention_days() -> u32 {
    let default_days = 30;

    env::var("TRASH_RETENTION_DAYS")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|d| (1..=3650).contains(d))
        .unwrap_or(default_days)
}

/// How often stored files are re-hashed to check they are intact.
/// `None` when `INTEGRITY_SCAN_INTERVAL_HOURS=0` (scheduled scans off).
pub fn get_integrity_scan_interval() -> Option<std::time::Duration> {
    let default_hours = 7 * 24;

    let hours = env::var("INTEGRITY_SCAN_INTERVAL_HOURS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|h| *h <= 24 * 3650)
        .unwrap_or(default_hours);

    (hours > 0).then(|| std::time::Duration::from_secs(hours * 60 * 60))
}

/// Backup settings, or `None` when `BACKUP_DIR` is not set (backups off).
pub fn get_backup_config() -> Option<crate::backup::services::BackupConfig> {
    let dir = env::var("BACKUP_DIR")
        .ok()
        .filter(|v| !v.trim().is_empty())?;

    let number = |name: &str, default: u64| {
        env::var(name)
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(default)
    };

    let hours = number("BACKUP_INTERVAL_HOURS", 24).min(24 * 3650);

    Some(crate::backup::services::BackupConfig {
        dir: dir.trim().into(),
        interval: (hours > 0).then(|| std::time::Duration::from_secs(hours * 60 * 60)),
        keep_dumps: number("BACKUP_KEEP_DUMPS", 14).clamp(1, 10_000) as usize,
        keep_removed_days: number("BACKUP_KEEP_REMOVED_DAYS", 30).min(3650) as u32,
        pg_dump: env::var("PG_DUMP_PATH")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "pg_dump".into()),
        database_url: env::var("DATABASE_URL").unwrap_or_default(),
    })
}

/// Uploads are refused when they would leave less free disk space than this.
pub fn get_min_free_bytes() -> u64 {
    let default_mb = 1024;

    let mb = env::var("MIN_FREE_SPACE_MB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(default_mb);

    mb.saturating_mul(1024 * 1024)
}

/// Whether videos browsers can't play (e.g. iPhone HEVC) get an H.264 copy.
/// On unless `VIDEO_CONVERSION` is `false`, `off` or `0`.
pub fn get_video_conversion_enabled() -> bool {
    !matches!(
        env::var("VIDEO_CONVERSION")
            .unwrap_or_default()
            .trim()
            .to_lowercase()
            .as_str(),
        "false" | "off" | "0" | "no"
    )
}

pub fn get_max_chunk_bytes() -> usize {
    let default_value = 16 * 1024 * 1024;

    env::var("MAX_CHUNK_BYTES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(default_value)
}

/// Accounts with admin rights (seeing everyone's backup status), by email,
/// from the comma-separated `ADMIN_EMAILS`. Compared case-insensitively.
pub fn get_admin_emails() -> Vec<String> {
    env::var("ADMIN_EMAILS")
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Whether anyone may make an account. Only `ALLOW_REGISTRATION=true` opens it, so a mistake
/// leaves it closed.
pub fn get_allow_registration() -> bool {
    env::var("ALLOW_REGISTRATION").is_ok_and(|v| v.trim().eq_ignore_ascii_case("true"))
}

/// The reverse proxies whose `X-Forwarded-For` is believed, from the comma-separated
/// `TRUSTED_PROXIES`. An entry that isn't an address is an error: ignoring it would quietly make
/// everyone behind that proxy share one limit.
pub fn get_trusted_proxies() -> Result<Vec<std::net::IpAddr>, String> {
    env::var("TRUSTED_PROXIES")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.parse()
                .map_err(|_| "TRUSTED_PROXIES must be IP addresses separated by commas".to_string())
        })
        .collect()
}

pub fn get_frontend_origins() -> Vec<String> {
    env::var("FRONTEND_ORIGIN")
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// The time zone for clock times recorded without one (most photos'
/// EXIF dates, dates in filenames). `DEFAULT_TIMEZONE`, an IANA name such
/// as "Asia/Kathmandu"; UTC if unset or unknown.
pub fn get_default_timezone() -> chrono_tz::Tz {
    static TZ: std::sync::OnceLock<chrono_tz::Tz> = std::sync::OnceLock::new();
    *TZ.get_or_init(|| match env::var("DEFAULT_TIMEZONE") {
        Ok(name) if !name.trim().is_empty() => name.trim().parse().unwrap_or_else(|_| {
            tracing::warn!("Unknown DEFAULT_TIMEZONE {name:?}; using UTC");
            chrono_tz::UTC
        }),
        _ => chrono_tz::UTC,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_expiry_reads_refresh_variable() {
        // SAFETY: single test touching these vars; edition 2021 allows set_var.
        env::set_var("JWT_VALIDITY", "60");
        env::set_var("JWT_REFRESH_VALIDITY", "12345");
        assert_eq!(get_refresh_token_expiry(), 12345);
        assert_eq!(get_access_token_expiry(), 60);
    }

    #[test]
    fn refresh_tokens_last_90_days_by_default() {
        assert_eq!(DEFAULT_REFRESH_TOKEN_SECONDS, 7_776_000);
    }
}
