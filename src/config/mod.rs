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

pub fn get_refresh_token_expiry() -> i64 {
    dotenv().ok();

    let default_value = 2 * 24 * 60 * 60;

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

/// Uploads are refused when they would leave less free disk space than this.
pub fn get_min_free_bytes() -> u64 {
    let default_mb = 1024;

    let mb = env::var("MIN_FREE_SPACE_MB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(default_mb);

    mb.saturating_mul(1024 * 1024)
}

pub fn get_max_chunk_bytes() -> usize {
    let default_value = 16 * 1024 * 1024;

    env::var("MAX_CHUNK_BYTES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(default_value)
}

pub fn get_frontend_origins() -> Vec<String> {
    env::var("FRONTEND_ORIGIN")
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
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
}
