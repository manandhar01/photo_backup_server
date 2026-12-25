use std::{
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use tokio::fs;

use crate::media::services::FinishService;

/// How often the background sweep runs.
const SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);

pub struct CleanupService {}

impl CleanupService {
    /// Runs a sweep now and then every hour, for the life of the process.
    pub fn spawn_upload_temp_sweeper(upload_dir: PathBuf, max_age: Duration) {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(SWEEP_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            loop {
                interval.tick().await;

                match Self::remove_stale_upload_temp(&upload_dir, max_age).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!("Removed {n} abandoned upload(s)"),
                    Err(e) => tracing::warn!("Upload temp sweep failed: {e}"),
                }
            }
        });
    }

    /// Removes entries under `{upload_dir}/{user}/temp/` not modified for `max_age`.
    ///
    /// Each in-progress upload is a directory of chunks; writing a chunk updates
    /// the directory's mtime, so only uploads that stopped receiving chunks are
    /// removed. One with every chunk is kept: FinishService finishes it.
    /// Returns how many entries were removed.
    pub async fn remove_stale_upload_temp(
        upload_dir: &Path,
        max_age: Duration,
    ) -> std::io::Result<usize> {
        let mut removed = 0;

        let mut users = match fs::read_dir(upload_dir).await {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };

        while let Some(user_dir) = users.next_entry().await? {
            let temp_dir = user_dir.path().join("temp");

            let mut uploads = match fs::read_dir(&temp_dir).await {
                Ok(entries) => entries,
                Err(_) => continue, // no temp dir for this user (or not a directory)
            };

            while let Some(upload) = uploads.next_entry().await? {
                let path = upload.path();
                let Ok(metadata) = fs::symlink_metadata(&path).await else {
                    continue; // removed concurrently
                };

                let age = metadata
                    .modified()
                    .ok()
                    .and_then(|m| SystemTime::now().duration_since(m).ok())
                    .unwrap_or_default();

                if age < max_age || (metadata.is_dir() && FinishService::is_complete(&path).await) {
                    continue;
                }

                let result = if metadata.is_dir() {
                    fs::remove_dir_all(&path).await
                } else {
                    fs::remove_file(&path).await
                };

                match result {
                    Ok(()) => removed += 1,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => tracing::warn!("Could not remove {}: {e}", path.display()),
                }
            }
        }

        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn removes_only_stale_upload_temp_entries() {
        let root = tempfile::tempdir().unwrap();
        let user = root.path().join("8f0c-user");
        let temp = user.join("temp");
        std::fs::create_dir_all(temp.join("abc123")).unwrap();
        std::fs::write(temp.join("abc123").join("chunk_0"), b"x").unwrap();
        std::fs::create_dir_all(temp.join("def456.assembling")).unwrap();

        // Stored media and thumbnails must never be touched.
        std::fs::write(user.join("photo.jpg"), b"keep").unwrap();
        std::fs::create_dir_all(user.join("thumbnails")).unwrap();
        std::fs::write(user.join("thumbnails").join("photo.webp"), b"keep").unwrap();

        // Fresh entries survive a 1-hour threshold.
        let removed =
            CleanupService::remove_stale_upload_temp(root.path(), Duration::from_secs(3600))
                .await
                .unwrap();
        assert_eq!(removed, 0);
        assert!(temp.join("abc123").exists());

        // With no grace period everything in temp/ is stale.
        let removed = CleanupService::remove_stale_upload_temp(root.path(), Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(removed, 2);
        assert!(!temp.join("abc123").exists());
        assert!(!temp.join("def456.assembling").exists());

        assert!(user.join("photo.jpg").exists());
        assert!(user.join("thumbnails").join("photo.webp").exists());
    }

    #[tokio::test]
    async fn missing_upload_dir_is_not_an_error() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("does-not-exist");
        let removed = CleanupService::remove_stale_upload_temp(&missing, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(removed, 0);
    }
}
