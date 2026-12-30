//! The server's background work.
//!
//! Everything here ends when the server stops ([`AppState::stop`]) and carries on at the next
//! start. After an error or a panic it is tried again.

use chrono::Utc;
use mainstay::{
    cause::{self, Safe},
    codes,
    workers::Workers,
};
use std::{future::Future, sync::Arc, time::Duration};

use crate::app::AppState;
use crate::auth::services::{RefreshTokenService, ResetService};
use crate::backup::services::BackupService;
use crate::errors::app_error::AppError;
use crate::media::services::{
    CaptureDateService, CleanupService, FinishService, LocationService, PlaybackService,
    SimilarService, ThumbnailService, TrashService,
};
use crate::storage::services::{Folder, FolderService, IntegrityService};

const HOUR: Duration = Duration::from_secs(60 * 60);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// Starts all of it. Call it before the server takes requests: a scan or backup that is still
/// marked as running then was cut off, and would keep new ones from starting.
pub async fn start(state: &Arc<AppState>) -> Workers {
    match IntegrityService::mark_interrupted(&state.db).await {
        Ok(0) => {}
        Ok(n) => tracing::warn!("Marked {n} interrupted integrity scan(s) as failed"),
        Err(e) => tracing::error!(
            "Could not reset interrupted integrity scans: {}",
            cause::of_database(&e)
        ),
    }
    match BackupService::mark_interrupted(&state.db).await {
        Ok(0) => {}
        Ok(n) => tracing::warn!("Marked {n} interrupted backup(s) as failed"),
        Err(e) => tracing::error!(
            "Could not reset interrupted backups: {}",
            cause::of_database(&e)
        ),
    }

    // Sets the folders up, or says so in the log if a disk is missing. The server runs without it:
    // devices stay signed in, and uploads wait.
    let _ = state.check_uploads().await;
    if let Some(config) = &state.backup {
        let _ = FolderService::check(&state.db, Folder::Backups, &config.dir).await;
    }

    let mut all = Workers::new();
    let w = &mut all;

    until_done(w, "uploads", state, FinishService::finish_all_leftovers);
    until_done(w, "thumbnails", state, upgrade_thumbnails);
    until_done(w, "locations", state, read_locations);
    until_done(w, "capture dates", state, CaptureDateService::keep_up);
    until_done(w, "similar photos", state, hash_photos);
    if state.video_conversion {
        until_done(w, "video conversion", state, PlaybackService::keep_up);
    } else {
        tracing::info!("VIDEO_CONVERSION is off: videos are streamed as stored");
    }

    every(w, "expired sign-ins", DAY, state, delete_expired_tokens);
    every(w, "old codes", DAY, state, delete_old_codes);
    state.email.start(w);
    every(w, "abandoned uploads", HOUR, state, sweep_uploads);
    every(w, "trash", HOUR, state, purge_trash);
    if state.integrity_scan_interval.is_some() {
        every(w, "integrity scans", HOUR, state, |state| async move {
            IntegrityService::run_if_due(&state).await
        });
    }
    match &state.backup {
        Some(config) => {
            tracing::info!("Backups go to the folder in BACKUP_DIR");
            if config.interval.is_some() {
                every(w, "backups", HOUR, state, |state| async move {
                    BackupService::run_if_due(&state).await
                });
            }
        }
        None => tracing::warn!("BACKUP_DIR is not set: the server is not backing itself up"),
    }
    all
}

/// Runs `work` until it is done. When the server stops it is dropped at its next pause, so it
/// must be able to start over from anywhere.
fn until_done<F, Fut>(workers: &mut Workers, name: &'static str, state: &Arc<AppState>, work: F)
where
    F: Fn(Arc<AppState>) -> Fut + Send + 'static,
    Fut: Future<Output = Result<(), AppError>> + Send + 'static,
{
    let state = state.clone();
    workers.spawn(name, move |_| {
        let (stop, work) = (state.stop.clone(), work(state.clone()));
        async move {
            tokio::select! {
                biased;
                () = stop.stopped() => Ok(()),
                result = work => result.map_err(described),
            }
        }
    });
}

/// Runs `work` now and then once each `period`. When the server stops it may finish its turn,
/// if that takes no longer than the server waits.
fn every<F, Fut>(
    workers: &mut Workers,
    name: &'static str,
    period: Duration,
    state: &Arc<AppState>,
    work: F,
) where
    F: Fn(Arc<AppState>) -> Fut + Send + 'static,
    Fut: Future<Output = Result<(), AppError>> + Send + 'static,
{
    let state = state.clone();
    workers.every(name, period, move || {
        let (stop, work) = (state.stop.clone(), work(state.clone()));
        async move {
            if stop.is_stopped() {
                return Ok(());
            }
            work.await.map_err(described)
        }
    });
}

pub(crate) fn described(e: AppError) -> anyhow::Error {
    Safe(e.for_log()).into()
}

async fn upgrade_thumbnails(state: Arc<AppState>) -> Result<(), AppError> {
    let n = ThumbnailService::upgrade_lossless(&state.db, &state.upload_dir).await?;
    if n > 0 {
        tracing::info!("Converted {n} thumbnail(s) to lossy WebP");
    }
    // After conversion, so sizes are read from the final files.
    let n = ThumbnailService::backfill_sizes(&state.db, &state.upload_dir).await?;
    if n > 0 {
        tracing::info!("Read the size of {n} thumbnail(s)");
    }
    Ok(())
}

async fn read_locations(state: Arc<AppState>) -> Result<(), AppError> {
    let n = LocationService::backfill(&state.db, &state.upload_dir).await?;
    if n > 0 {
        tracing::info!("Read locations for {n} older item(s)");
    }
    Ok(())
}

async fn hash_photos(state: Arc<AppState>) -> Result<(), AppError> {
    let n = SimilarService::backfill(&state.db, &state.upload_dir).await?;
    if n > 0 {
        tracing::info!("Hashed {n} older photo(s) for finding similar ones");
    }
    Ok(())
}

async fn delete_expired_tokens(state: Arc<AppState>) -> Result<(), AppError> {
    let n = RefreshTokenService::delete_expired(&state.db).await?;
    if n > 0 {
        tracing::info!("Deleted {n} expired refresh token(s)");
    }
    Ok(())
}

async fn delete_old_codes(state: Arc<AppState>) -> Result<(), AppError> {
    codes::purge(&state.db, DAY).await?;
    ResetService::delete_expired(&state.db).await?;
    Ok(())
}

async fn sweep_uploads(state: Arc<AppState>) -> Result<(), AppError> {
    state.check_uploads().await?;
    let n =
        CleanupService::remove_stale_upload_temp(&state.upload_dir, state.upload_temp_ttl).await?;
    if n > 0 {
        tracing::info!("Removed {n} abandoned upload(s)");
    }
    Ok(())
}

async fn purge_trash(state: Arc<AppState>) -> Result<(), AppError> {
    let cutoff = Utc::now() - chrono::Duration::days(state.trash_retention_days.into());
    let n = TrashService::purge_trashed_before(&state.db, cutoff).await?;
    if n > 0 {
        tracing::info!("Permanently deleted {n} item(s) from the trash");
    }
    let n = TrashService::remove_leftover_files(&state).await?;
    if n > 0 {
        tracing::info!("Removed the files of {n} deleted item(s)");
    }
    Ok(())
}
