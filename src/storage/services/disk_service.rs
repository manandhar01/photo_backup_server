use mainstay::cause;
use std::path::Path;

use crate::errors::app_error::AppError;

#[derive(Debug, Clone, Copy)]
pub struct DiskUsage {
    pub total_bytes: u64,
    pub available_bytes: u64,
}

pub struct DiskService {}

impl DiskService {
    /// Space on the filesystem holding `upload_dir`. Works before the
    /// directory exists by asking about its nearest existing ancestor.
    pub fn usage(upload_dir: &Path) -> std::io::Result<DiskUsage> {
        let path = upload_dir
            .ancestors()
            .find(|p| !p.as_os_str().is_empty() && p.exists())
            .unwrap_or(Path::new("."));

        let stats = fs4::statvfs(path)?;

        Ok(DiskUsage {
            total_bytes: stats.total_space(),
            available_bytes: stats.available_space(),
        })
    }

    /// Refuses to store `incoming` more bytes if that would leave less than
    /// `min_free` available. If the filesystem can't be queried the write is
    /// allowed: a failed check must not block every upload.
    pub fn ensure_space(upload_dir: &Path, incoming: u64, min_free: u64) -> Result<(), AppError> {
        if min_free == 0 {
            return Ok(());
        }

        match Self::usage(upload_dir) {
            Ok(usage) if usage.available_bytes < incoming.saturating_add(min_free) => {
                tracing::warn!(
                    "Refusing {incoming} byte(s): {} available, minimum free is {min_free}",
                    usage.available_bytes
                );
                Err(AppError::InsufficientStorage(
                    "The server is running out of storage space, so it can't accept uploads right now"
                        .into(),
                ))
            }
            Ok(_) => Ok(()),
            Err(e) => {
                tracing::warn!(
                    "Could not check the free space in UPLOAD_DIR: {}",
                    cause::of(&e.into())
                );
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_works_for_a_directory_that_does_not_exist_yet() {
        let root = tempfile::tempdir().unwrap();
        let usage = DiskService::usage(&root.path().join("not/yet/created")).unwrap();
        assert!(usage.total_bytes > 0);
        assert!(usage.available_bytes <= usage.total_bytes);
    }

    #[test]
    fn ensure_space_refuses_when_below_minimum() {
        let root = tempfile::tempdir().unwrap();
        assert!(DiskService::ensure_space(root.path(), 1, 0).is_ok());
        assert!(DiskService::ensure_space(root.path(), 1, 1).is_ok());
        assert!(matches!(
            DiskService::ensure_space(root.path(), 1, u64::MAX / 2),
            Err(AppError::InsufficientStorage(_))
        ));
    }
}
