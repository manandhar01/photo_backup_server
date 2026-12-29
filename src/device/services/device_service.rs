use chrono::Utc;
use sqlx::PgPool;

use crate::device::dtos::{
    BackupOutcome, BackupOverviewDto, DeviceReportDto, DeviceStatusDto, UserBackupStatusDto,
};
use crate::errors::app_error::AppError;

/// Phones not fully backed up for longer than this are shown as behind.
pub const STALE_AFTER_DAYS: i64 = 3;

const MAX_MESSAGE: usize = 500;

pub struct DeviceService {}

impl DeviceService {
    /// Records a phone's backup attempt, adding the phone if it's new.
    pub async fn report(
        pool: &PgPool,
        user_id: i32,
        report: DeviceReportDto,
    ) -> Result<(), AppError> {
        let key = report.device_key.trim();
        let name = report.name.trim();
        if key.is_empty() || key.chars().count() > 64 {
            return Err(AppError::BadRequest(
                "device_key must be 1–64 characters".into(),
            ));
        }
        if name.is_empty() || name.chars().count() > 100 {
            return Err(AppError::BadRequest("name must be 1–100 characters".into()));
        }
        if !matches!(report.platform.as_str(), "ios" | "android") {
            return Err(AppError::BadRequest(
                "platform must be ios or android".into(),
            ));
        }
        let count_ok = |n: Option<i32>| n.is_none_or(|n| n >= 0);
        if !count_ok(report.backed_up) || !count_ok(report.total) {
            return Err(AppError::BadRequest("counts can't be negative".into()));
        }

        let now = Utc::now();
        // A phone's clock may be off; never record a time in the future.
        let at = report.attempted_at.filter(|t| *t <= now).unwrap_or(now);
        let complete = report.outcome == BackupOutcome::Complete;
        let message = if complete {
            None
        } else {
            Some(
                report
                    .message
                    .as_deref()
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                    .unwrap_or(match report.outcome {
                        BackupOutcome::Partial => "Didn't finish",
                        BackupOutcome::Skipped => "Didn't run",
                        _ => "Failed",
                    })
                    .chars()
                    .take(MAX_MESSAGE)
                    .collect::<String>(),
            )
        };
        let app_version = report
            .app_version
            .map(|v| v.trim().chars().take(40).collect::<String>());

        sqlx::query!(
            r#"insert into devices (user_id, device_key, name, platform, app_version,
                                    last_seen_at, last_attempt_at, last_complete_at,
                                    last_error, backed_up, total)
               values ($1, $2, $3, $4, $5, now(), $6::timestamptz,
                       case when $7::bool then $6::timestamptz end, $8, $9, $10)
               on conflict (user_id, device_key) do update set
                   name = excluded.name,
                   platform = excluded.platform,
                   app_version = coalesce(excluded.app_version, devices.app_version),
                   last_seen_at = now(),
                   last_attempt_at = greatest(devices.last_attempt_at, excluded.last_attempt_at),
                   last_complete_at = case when $7::bool
                       then greatest(devices.last_complete_at, $6::timestamptz)
                       else devices.last_complete_at end,
                   last_error = excluded.last_error,
                   backed_up = coalesce(excluded.backed_up, devices.backed_up),
                   total = coalesce(excluded.total, devices.total)"#,
            user_id,
            key,
            name,
            report.platform,
            app_version,
            at,
            complete,
            message,
            report.backed_up,
            report.total,
        )
        .execute(pool)
        .await?;

        Ok(())
    }

    /// Every account with its library size, last upload and phones.
    pub async fn overview(pool: &PgPool) -> Result<BackupOverviewDto, AppError> {
        let users = sqlx::query!(
            r#"select u.id, u.username, u.email,
                      count(m.id) as "library_count!",
                      max(m.created_at) as last_upload_at
               from sys_users u
               left join media m on m.user_id = u.id
                    and m.deleted_at is null and m.trashed_at is null
               -- Built-in system accounts have no password: not people.
               where u.deleted_at is null and u.password_hash is not null
               group by u.id
               order by lower(u.username)"#
        )
        .fetch_all(pool)
        .await?;

        let mut result = Vec::with_capacity(users.len());
        for u in users {
            let devices = sqlx::query_as!(
                DeviceStatusDto,
                r#"select name, platform, app_version, last_seen_at, last_attempt_at,
                          last_complete_at, last_error, backed_up, total
                   from devices where user_id = $1
                   order by last_seen_at desc"#,
                u.id
            )
            .fetch_all(pool)
            .await?;
            result.push(UserBackupStatusDto {
                id: u.id,
                username: u.username,
                email: u.email,
                library_count: u.library_count,
                last_upload_at: u.last_upload_at,
                devices,
            });
        }

        Ok(BackupOverviewDto {
            users: result,
            stale_after_days: STALE_AFTER_DAYS,
        })
    }
}
