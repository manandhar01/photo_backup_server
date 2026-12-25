//! Copies the upload folder into a backup folder, one file at a time.
//!
//! Blocking filesystem code: call it from `spawn_blocking`.

use chrono::{NaiveDate, Utc};
use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
    time::SystemTime,
};

/// Files that leave the upload folder are moved here, under the date they
/// left, and kept for a while before being purged.
pub const REMOVED_DIR: &str = "removed";

/// Refuse to move more than this share of the backup to `removed/` in one
/// run once it holds more than `MASS_REMOVAL_MIN` files: that looks like a
/// missing or unmounted upload folder, not deletions.
const MASS_REMOVAL_SHARE: f64 = 0.5;
const MASS_REMOVAL_MIN: usize = 20;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SyncStats {
    pub files_copied: u64,
    pub bytes_copied: u64,
    pub files_removed: u64,
    /// Files in the upload folder (and so in the backup after this run).
    pub files_total: u64,
}

#[derive(Debug)]
pub enum SyncError {
    /// A folder looks wrong, or is gone; nothing more was changed.
    Refused(String),
    /// The server is stopping. What was copied is whole and stays.
    Stopped,
    Io(io::Error),
}

impl From<io::Error> for SyncError {
    fn from(e: io::Error) -> Self {
        SyncError::Io(e)
    }
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SyncError::Refused(reason) => f.write_str(reason),
            SyncError::Stopped => f.write_str("The server stopped during the backup"),
            SyncError::Io(e) => write!(f, "Couldn't copy files: {e}"),
        }
    }
}

/// Skipped everywhere: hidden files (.DS_Store), half-written copies.
fn ignored(name: &str) -> bool {
    name.starts_with('.') || name.ends_with(".part")
}

/// Every file under `root` as a path relative to it. Uploads still in
/// progress (`{user}/temp/`) are left out when `skip_temp` is set.
fn list_files(root: &Path, skip_temp: bool) -> io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut stack = vec![PathBuf::new()];

    while let Some(rel) = stack.pop() {
        let entries = match fs::read_dir(root.join(&rel)) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound && rel.as_os_str().is_empty() => {
                return Ok(files);
            }
            Err(e) => return Err(e),
        };

        for entry in entries {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if ignored(&name) {
                continue;
            }

            let child = rel.join(&name);
            let kind = entry.file_type()?;
            if kind.is_dir() {
                // `{user}/temp` holds chunks of uploads in progress.
                if skip_temp && name == "temp" && rel.components().count() == 1 {
                    continue;
                }
                stack.push(child);
            } else if kind.is_file() {
                files.push(child);
            }
            // Symlinks and other special files are not backed up.
        }
    }

    files.sort();
    Ok(files)
}

fn modified(meta: &fs::Metadata) -> Option<SystemTime> {
    meta.modified().ok()
}

/// Whether `dest` already holds the same file as `src`: stored files never
/// change in place (a repair replaces the file, giving it a new time), so
/// size and modification time are enough.
fn up_to_date(src: &fs::Metadata, dest: &Path) -> bool {
    match fs::metadata(dest) {
        Ok(d) => d.len() == src.len() && modified(&d) == modified(src),
        Err(_) => false,
    }
}

/// Copies through a `.part` file and renames it, so the backup never holds
/// half a file under the real name. Keeps the source's modification time.
fn copy_file(src: &Path, dest: &Path, src_meta: &fs::Metadata) -> io::Result<u64> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }

    let mut part = dest.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);

    let result = (|| {
        let bytes = fs::copy(src, &part)?;
        let file = fs::File::options().write(true).open(&part)?;
        if let Some(time) = modified(src_meta) {
            file.set_modified(time)?;
        }
        file.sync_all()?;
        drop(file);
        fs::rename(&part, dest)?;
        Ok(bytes)
    })();

    if result.is_err() {
        let _ = fs::remove_file(&part);
    }
    result
}

/// Makes `backup_files` a copy of `upload_dir`: new and changed files are
/// copied; files no longer in `upload_dir`, and the previous copies of
/// changed files, are moved to `{removed_root}/{today}/`. Refuses (changing nothing) if `upload_dir` is
/// missing or looks emptied while the backup is not. `go_on` is asked before each
/// file; its error ends the copying.
pub fn sync(
    upload_dir: &Path,
    backup_files: &Path,
    removed_root: &Path,
    today: NaiveDate,
    go_on: &dyn Fn() -> Result<(), SyncError>,
) -> Result<SyncStats, SyncError> {
    if !upload_dir.is_dir() {
        return Err(SyncError::Refused(
            "The upload folder is missing, so nothing was backed up. Check the disk is mounted."
                .into(),
        ));
    }

    let source = list_files(upload_dir, true)?;
    let existing = list_files(backup_files, false)?;
    let source_set: HashSet<&PathBuf> = source.iter().collect();
    let gone: Vec<&PathBuf> = existing
        .iter()
        .filter(|p| !source_set.contains(p))
        .collect();

    if !existing.is_empty() && source.is_empty() {
        return Err(SyncError::Refused(
            "The upload folder is empty but the backup isn't, so nothing was changed. Check the disk is mounted."
                .into(),
        ));
    }
    if existing.len() > MASS_REMOVAL_MIN
        && gone.len() as f64 > existing.len() as f64 * MASS_REMOVAL_SHARE
    {
        return Err(SyncError::Refused(format!(
            "{} of {} backed-up files are no longer in the upload folder, so nothing was changed. \
             If they really were deleted, move them out of the backup by hand.",
            gone.len(),
            existing.len()
        )));
    }

    let mut stats = SyncStats {
        files_total: source.len() as u64,
        ..Default::default()
    };
    let removed_today = removed_root.join(today.format("%Y-%m-%d").to_string());

    for rel in &source {
        go_on()?;
        let src = upload_dir.join(rel);
        let Ok(meta) = fs::metadata(&src) else {
            continue; // removed since it was listed
        };
        let dest = backup_files.join(rel);
        if up_to_date(&meta, &dest) {
            continue;
        }
        // Stored originals only change when repaired, so a changed one may be
        // damaged: keep the previous copy instead of overwriting it.
        // Thumbnails and previews are rebuilt from originals; just replace them.
        if dest.exists() && !derived(rel) {
            set_aside(backup_files, &removed_today, rel)?;
            stats.files_removed += 1;
        }
        match copy_file(&src, &dest, &meta) {
            Ok(bytes) => {
                stats.files_copied += 1;
                stats.bytes_copied += bytes;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound && !src.exists() => {} // deleted meanwhile
            Err(e) => return Err(e.into()),
        }
    }

    for rel in gone {
        go_on()?;
        set_aside(backup_files, &removed_today, rel)?;
        stats.files_removed += 1;
    }

    Ok(stats)
}

/// Thumbnails and previews (`{user}/thumbnails/…`, `{user}/previews/…`):
/// generated from the originals, so an old copy is never worth keeping.
fn derived(rel: &Path) -> bool {
    matches!(
        rel.components().nth(1).and_then(|c| c.as_os_str().to_str()),
        Some("thumbnails" | "previews")
    )
}

/// Moves `backup_files/rel` to `removed_today/rel`.
fn set_aside(backup_files: &Path, removed_today: &Path, rel: &Path) -> io::Result<()> {
    let dest = removed_today.join(rel);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::rename(backup_files.join(rel), dest)
}

/// Deletes `{removed_root}/{date}` folders older than `keep_days`. Returns
/// how many folders were deleted. Folders not named as dates are left alone.
pub fn purge_removed(removed_root: &Path, keep_days: u32, today: NaiveDate) -> io::Result<usize> {
    let entries = match fs::read_dir(removed_root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };

    let mut purged = 0;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(date) = NaiveDate::parse_from_str(&name, "%Y-%m-%d") else {
            continue;
        };
        if (today - date).num_days() > i64::from(keep_days) && entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())?;
            purged += 1;
        }
    }

    Ok(purged)
}

/// Today's date in UTC, for naming `removed/` folders.
pub fn today() -> NaiveDate {
    Utc::now().date_naive()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, data: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    fn day(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    struct Dirs {
        _root: tempfile::TempDir,
        uploads: PathBuf,
        files: PathBuf,
        removed: PathBuf,
    }

    fn dirs() -> Dirs {
        let root = tempfile::tempdir().unwrap();
        Dirs {
            uploads: root.path().join("uploads"),
            files: root.path().join("backup/files"),
            removed: root.path().join("backup/removed"),
            _root: root,
        }
    }

    #[test]
    fn copies_new_and_changed_files_only() {
        let d = dirs();
        write(&d.uploads.join("u1/a.jpg"), b"aaaa");
        write(&d.uploads.join("u1/thumbnails/a.webp"), b"t");
        write(&d.uploads.join("u1/temp/abc/chunk_0"), b"in progress");
        write(&d.uploads.join("u1/.DS_Store"), b"mac");
        write(&d.uploads.join("u2/b.mov"), b"bbbbbb");

        let first = sync(&d.uploads, &d.files, &d.removed, day("2026-12-01"), &|| {
            Ok(())
        })
        .unwrap();
        assert_eq!(first.files_copied, 3);
        assert_eq!(first.bytes_copied, 11);
        assert_eq!(first.files_total, 3);
        assert_eq!(fs::read(d.files.join("u1/a.jpg")).unwrap(), b"aaaa");
        assert!(
            !d.files.join("u1/temp").exists(),
            "uploads in progress are skipped"
        );
        assert!(!d.files.join("u1/.DS_Store").exists());

        // Nothing changed: nothing copied.
        let again = sync(&d.uploads, &d.files, &d.removed, day("2026-12-01"), &|| {
            Ok(())
        })
        .unwrap();
        assert_eq!(again.files_copied, 0);

        // A repaired file (new contents, new time) is copied again.
        write(&d.uploads.join("u1/a.jpg"), b"AAAA");
        fs::File::options()
            .write(true)
            .open(d.uploads.join("u1/a.jpg"))
            .unwrap()
            .set_modified(SystemTime::now() + std::time::Duration::from_secs(5))
            .unwrap();
        let repaired = sync(&d.uploads, &d.files, &d.removed, day("2026-12-01"), &|| {
            Ok(())
        })
        .unwrap();
        assert_eq!(repaired.files_copied, 1);
        assert_eq!(fs::read(d.files.join("u1/a.jpg")).unwrap(), b"AAAA");
        // The previous copy is kept: a changed file might be a damaged one.
        assert_eq!(repaired.files_removed, 1);
        assert_eq!(
            fs::read(d.removed.join("2026-12-01/u1/a.jpg")).unwrap(),
            b"aaaa"
        );

        // A regenerated thumbnail just replaces the old one: nothing kept.
        write(&d.uploads.join("u1/thumbnails/a.webp"), b"smaller");
        fs::File::options()
            .write(true)
            .open(d.uploads.join("u1/thumbnails/a.webp"))
            .unwrap()
            .set_modified(SystemTime::now() + std::time::Duration::from_secs(9))
            .unwrap();
        let rethumbed = sync(&d.uploads, &d.files, &d.removed, day("2026-12-01"), &|| {
            Ok(())
        })
        .unwrap();
        assert_eq!(rethumbed.files_copied, 1);
        assert_eq!(rethumbed.files_removed, 0);
        assert_eq!(
            fs::read(d.files.join("u1/thumbnails/a.webp")).unwrap(),
            b"smaller"
        );
        assert!(!d.removed.join("2026-12-01/u1/thumbnails").exists());

        let leftovers: Vec<_> = list_files(&d.files, false).unwrap();
        assert!(
            leftovers
                .iter()
                .all(|p| !p.to_string_lossy().ends_with(".part"))
        );
    }

    #[test]
    fn deleted_files_move_to_removed_and_are_purged_later() {
        let d = dirs();
        write(&d.uploads.join("u1/keep.jpg"), b"k");
        write(&d.uploads.join("u1/gone.jpg"), b"g");
        sync(&d.uploads, &d.files, &d.removed, day("2026-12-01"), &|| {
            Ok(())
        })
        .unwrap();

        fs::remove_file(d.uploads.join("u1/gone.jpg")).unwrap();
        let stats = sync(&d.uploads, &d.files, &d.removed, day("2026-12-02"), &|| {
            Ok(())
        })
        .unwrap();
        assert_eq!(stats.files_removed, 1);
        assert!(!d.files.join("u1/gone.jpg").exists());
        assert_eq!(
            fs::read(d.removed.join("2026-12-02/u1/gone.jpg")).unwrap(),
            b"g",
            "kept for a while in case the delete was a mistake"
        );

        fs::create_dir_all(d.removed.join("not-a-date")).unwrap();
        assert_eq!(purge_removed(&d.removed, 30, day("2027-01-01")).unwrap(), 0);
        assert_eq!(purge_removed(&d.removed, 30, day("2027-01-02")).unwrap(), 1);
        assert!(!d.removed.join("2026-12-02").exists());
        assert!(d.removed.join("not-a-date").exists());
        assert!(d.files.join("u1/keep.jpg").exists());
    }

    #[test]
    fn refuses_when_the_upload_folder_looks_missing_or_emptied() {
        let d = dirs();
        for i in 0..30 {
            write(&d.uploads.join(format!("u1/{i}.jpg")), b"x");
        }
        sync(&d.uploads, &d.files, &d.removed, day("2026-12-01"), &|| {
            Ok(())
        })
        .unwrap();

        // Unmounted disk: the folder exists but is empty.
        let moved = d.uploads.with_file_name("uploads-elsewhere");
        fs::rename(&d.uploads, &moved).unwrap();
        fs::create_dir_all(&d.uploads).unwrap();
        let err = sync(&d.uploads, &d.files, &d.removed, day("2026-12-02"), &|| {
            Ok(())
        })
        .unwrap_err();
        assert!(matches!(err, SyncError::Refused(_)), "{err}");

        // Missing entirely.
        fs::remove_dir(&d.uploads).unwrap();
        let err = sync(&d.uploads, &d.files, &d.removed, day("2026-12-02"), &|| {
            Ok(())
        })
        .unwrap_err();
        assert!(matches!(err, SyncError::Refused(_)), "{err}");

        // Most files gone at once.
        fs::rename(&moved, &d.uploads).unwrap();
        for i in 0..20 {
            fs::remove_file(d.uploads.join(format!("u1/{i}.jpg"))).unwrap();
        }
        let err = sync(&d.uploads, &d.files, &d.removed, day("2026-12-02"), &|| {
            Ok(())
        })
        .unwrap_err();
        assert!(err.to_string().contains("20 of 30"), "{err}");

        // Nothing was touched by the refusals.
        assert_eq!(list_files(&d.files, false).unwrap().len(), 30);
        assert!(!d.removed.exists());
    }

    #[test]
    fn copying_ends_when_a_disk_goes_away() {
        let d = dirs();
        write(&d.uploads.join("u/1.jpg"), b"one");
        write(&d.uploads.join("u/2.jpg"), b"two");
        let asked = std::cell::Cell::new(0);
        let go_on = || {
            asked.set(asked.get() + 1);
            if asked.get() > 1 {
                return Err(SyncError::Refused("gone".into()));
            }
            Ok(())
        };
        let err = sync(&d.uploads, &d.files, &d.removed, day("2026-12-01"), &go_on).unwrap_err();
        assert!(matches!(err, SyncError::Refused(_)), "{err}");
        assert!(d.files.join("u/1.jpg").exists());
        assert!(!d.files.join("u/2.jpg").exists());
    }

    #[test]
    fn a_stopped_copy_changes_nothing_more() {
        let d = dirs();
        write(&d.uploads.join("u1/a.jpg"), b"aaaa");
        let err = sync(&d.uploads, &d.files, &d.removed, day("2026-12-01"), &|| {
            Err(SyncError::Stopped)
        })
        .unwrap_err();
        assert!(matches!(err, SyncError::Stopped), "{err}");
        assert!(!d.files.join("u1/a.jpg").exists());
    }
}
