use chrono::{DateTime, Utc};
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct StorageStatusDto {
    /// Null if the filesystem could not be queried.
    pub disk: Option<DiskStatusDto>,
    /// The caller's media (live and in the trash).
    pub library: LibraryUsageDto,
    pub scan: ScanStatusDto,
    /// The caller's problems found by the latest completed scan.
    pub issues: IssuesDto,
    pub backup: BackupStatusDto,
}

#[derive(Debug, Serialize)]
pub struct BackupStatusDto {
    /// False when BACKUP_DIR is not set: no backups are made.
    pub configured: bool,
    /// Hours between scheduled backups; null when they only run by hand.
    pub interval_hours: Option<u64>,
    pub running: Option<BackupRunDto>,
    /// The most recent backup that finished (completed or failed).
    pub last: Option<BackupRunDto>,
    pub last_success_at: Option<DateTime<Utc>>,
    /// Scheduled backups are on and none has succeeded for twice the interval.
    pub overdue: bool,
}

#[derive(Debug, Serialize)]
pub struct BackupRunDto {
    pub id: i32,
    /// running | completed | failed
    pub status: String,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub files_copied: i32,
    pub bytes_copied: i64,
    pub files_removed: i32,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct DiskStatusDto {
    pub total_bytes: u64,
    pub available_bytes: u64,
    /// Uploads are refused when they would leave less than this free.
    pub min_free_bytes: u64,
    pub uploads_blocked: bool,
}

#[derive(Debug, Serialize)]
pub struct LibraryUsageDto {
    pub items: i64,
    pub bytes: i64,
}

#[derive(Debug, Serialize)]
pub struct ScanStatusDto {
    /// Hours between scheduled scans; null when scheduled scans are off.
    pub interval_hours: Option<u64>,
    /// The scan in progress, if any.
    pub running: Option<ScanDto>,
    /// The most recent scan that finished (completed or failed).
    pub last: Option<ScanDto>,
    /// When the scan whose issues are shown finished.
    pub last_completed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Serialize)]
pub struct ScanDto {
    pub id: i32,
    pub status: String,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub total: i32,
    pub checked: i32,
    pub error: Option<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct IssuesDto {
    pub missing: i64,
    pub corrupted: i64,
    pub orphan: i64,
    /// The first `MAX_ISSUES_LISTED` issues, missing and corrupted first.
    pub items: Vec<IntegrityIssueDto>,
}

#[derive(Debug, Serialize)]
pub struct IntegrityIssueDto {
    pub id: i32,
    /// missing | corrupted | orphan
    pub kind: String,
    /// Null for orphans.
    pub media_id: Option<i32>,
    /// The original file name, or the stored file name for orphans.
    pub name: String,
    pub detail: Option<String>,
    pub in_trash: bool,
    pub detected_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
pub struct StartScanResponseDto {
    pub scan_id: i32,
}

#[derive(Debug, Serialize)]
pub struct StartBackupResponseDto {
    pub backup_id: i32,
}
