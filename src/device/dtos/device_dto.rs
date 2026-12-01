use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// How a backup attempt on a phone ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupOutcome {
    /// Everything on the phone is backed up.
    Complete,
    /// Ran but didn't finish (stopped by the OS, left Wi-Fi, some files failed).
    Partial,
    /// Didn't run (no Wi-Fi, no photo access, signed out, …).
    Skipped,
    /// Ended on an error (server unreachable, disk full, …).
    Failed,
}

/// What a phone sends after each backup attempt.
#[derive(Debug, Deserialize)]
pub struct DeviceReportDto {
    /// Random id the app made on first run (1–64 characters).
    pub device_key: String,
    /// e.g. "Bibek's iPhone" (1–100 characters).
    pub name: String,
    /// "ios" or "android".
    pub platform: String,
    pub app_version: Option<String>,
    /// When the attempt ended, by the phone's clock; the server's time is
    /// used if this is missing or in the future.
    pub attempted_at: Option<DateTime<Utc>>,
    pub outcome: BackupOutcome,
    pub backed_up: Option<i32>,
    pub total: Option<i32>,
    /// Why it didn't complete, shown to the admin.
    pub message: Option<String>,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct DeviceStatusDto {
    pub name: String,
    pub platform: String,
    pub app_version: Option<String>,
    pub last_seen_at: DateTime<Utc>,
    pub last_attempt_at: Option<DateTime<Utc>>,
    pub last_complete_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub backed_up: Option<i32>,
    pub total: Option<i32>,
}

#[derive(Debug, Serialize)]
pub struct UserBackupStatusDto {
    pub id: i32,
    pub username: String,
    pub email: String,
    /// Live photos and videos in their library.
    pub library_count: i64,
    /// When they last added anything (from a phone or the web page).
    pub last_upload_at: Option<DateTime<Utc>>,
    pub devices: Vec<DeviceStatusDto>,
}

#[derive(Debug, Serialize)]
pub struct BackupOverviewDto {
    pub users: Vec<UserBackupStatusDto>,
    /// A phone not fully backed up for longer than this is behind.
    pub stale_after_days: i64,
}
