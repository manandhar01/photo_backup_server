//! Whether the disks behind UPLOAD_DIR and BACKUP_DIR are there.
//!
//! When a disk isn't mounted, its mount folder is usually still there, empty and on the system
//! disk. So each folder holds a marker file, and the database knows what is in it. Check with
//! [`FolderService::check`] before writing or removing anything, and before taking "no such file"
//! for an answer.

use mainstay::cause;
use sqlx::PgPool;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

use crate::errors::app_error::AppError;
use crate::utility::durable;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Folder {
    Uploads,
    Backups,
}

impl Folder {
    /// In the database and on the command line.
    pub fn name(self) -> &'static str {
        match self {
            Folder::Uploads => "uploads",
            Folder::Backups => "backups",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        [Folder::Uploads, Folder::Backups]
            .into_iter()
            .find(|f| f.name() == name)
    }

    /// The setting that says where it is. The log names this, not the path, which can be private.
    fn setting(self) -> &'static str {
        match self {
            Folder::Uploads => "UPLOAD_DIR",
            Folder::Backups => "BACKUP_DIR",
        }
    }

    /// Hidden, so that backups and scans pass over it.
    pub fn marker_file(self) -> &'static str {
        match self {
            Folder::Uploads => ".photo-backup-uploads",
            Folder::Backups => ".photo-backup-backups",
        }
    }

    /// Fit to show users.
    fn missing(self) -> &'static str {
        match self {
            Folder::Uploads => {
                "The server's photo disk isn't connected, so it can't store anything right now. \
                 Try again later"
            }
            Folder::Backups => {
                "The server's backup disk isn't connected, so the backup couldn't be made"
            }
        }
    }
}

/// A folder that was there a moment ago. Looking again needs no database, so it can be done for
/// every file.
#[derive(Debug, Clone)]
pub struct Mark {
    folder: Folder,
    file: PathBuf,
    marker: String,
}

impl Mark {
    /// Blocking. The error is fit to show users.
    pub fn check_blocking(&self) -> Result<(), String> {
        let problem = match read_marker(&self.file) {
            Ok(Some(found)) if found == self.marker => return Ok(()),
            Ok(Some(_)) => "the marker file there belongs to another disk".to_string(),
            Ok(None) => "the marker file is missing".to_string(),
            Err(e) => format!("the marker file can't be read: {}", cause::of(&e.into())),
        };
        log_missing(self.folder, &problem);
        Err(self.folder.missing().into())
    }

    pub async fn check(&self) -> Result<(), AppError> {
        let mark = self.clone();
        tokio::task::spawn_blocking(move || mark.check_blocking())
            .await
            .map_err(|_| AppError::internal())?
            .map_err(AppError::ServiceUnavailable)
    }

    /// Puts the same marker into `dir`, a copy of this folder. Blocking.
    pub fn copy_to(&self, dir: &Path) -> io::Result<()> {
        write_marker(&dir.join(self.folder.marker_file()), &self.marker)
    }
}

fn log_missing(folder: Folder, problem: &str) {
    tracing::error!(
        "The folder in {} isn't the one this server uses: {problem}. Is its disk mounted? Nothing \
         is written or removed there until it is back. If it is a new disk, see \"Disks\" in \
         docs/running.md",
        folder.setting()
    );
}

/// The first line; the rest is for people.
fn read_marker(file: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(file) {
        Ok(text) => Ok(text
            .lines()
            .next()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

fn write_marker(file: &Path, marker: &str) -> io::Result<()> {
    let text = format!(
        "{marker}\n\nThe photo backup server knows by this file that the right disk is mounted \
         here.\nKeep it, and copy it along with the other files.\n"
    );
    durable::write(file, text.as_bytes())?;
    durable::sync_dir(file.parent().unwrap_or(Path::new(".")))
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, AppError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| AppError::internal())
}

pub struct FolderService {}

impl FolderService {
    /// `ServiceUnavailable` unless `dir` is there and is the folder the server set up. Sets it up
    /// if it never was, on a new server or the first time a version with markers runs.
    pub async fn check(pool: &PgPool, folder: Folder, dir: &Path) -> Result<Mark, AppError> {
        let marker = match Self::recorded(pool, folder).await? {
            Some(marker) => marker,
            None => Self::set_up(pool, folder, dir).await?,
        };
        let mark = Mark {
            folder,
            file: dir.join(folder.marker_file()),
            marker,
        };
        mark.check().await?;
        Ok(mark)
    }

    async fn recorded(pool: &PgPool, folder: Folder) -> Result<Option<String>, AppError> {
        sqlx::query_scalar!(
            r#"select marker from storage_folders where name = $1"#,
            folder.name()
        )
        .fetch_optional(pool)
        .await
        .map_err(AppError::unavailable)
    }

    async fn set_up(pool: &PgPool, folder: Folder, dir: &Path) -> Result<String, AppError> {
        let used_before = match folder {
            Folder::Uploads => Self::lacks_all_photos(pool, dir).await?,
            Folder::Backups => Self::lacks_all_backups(pool, dir).await?,
        };
        if let Some(problem) = used_before {
            log_missing(folder, problem);
            return Err(AppError::ServiceUnavailable(folder.missing().into()));
        }
        let new = dir.to_path_buf();
        blocking(move || fs::create_dir_all(new))
            .await?
            .map_err(|e| Self::cant_write(folder, e))?;
        Self::mark(pool, folder, dir, false).await
    }

    /// Why `dir` can't be where the photos are, if it can't.
    async fn lacks_all_photos(pool: &PgPool, dir: &Path) -> Result<Option<&'static str>, AppError> {
        let any = sqlx::query_scalar!(
            r#"select exists(select 1 from media where deleted_at is null) as "any!""#
        )
        .fetch_one(pool)
        .await
        .map_err(AppError::unavailable)?;
        if !any {
            return Ok(None);
        }
        let problem = Some("the library has photos, but none of their files are there");
        let root = dir.to_path_buf();
        // The usual case, without going through the whole library.
        if blocking(move || fs::read_dir(root).map_or(true, |mut d| d.next().is_none())).await? {
            return Ok(problem);
        }
        let photos = sqlx::query!(
            r#"select u.uuid, m.filename from media m
               join sys_users u on u.id = m.user_id
               where m.deleted_at is null
               order by m.id desc"#
        )
        .fetch_all(pool)
        .await
        .map_err(AppError::unavailable)?;
        let root = dir.to_path_buf();
        let found = blocking(move || {
            photos
                .iter()
                .any(|p| root.join(p.uuid.to_string()).join(&p.filename).is_file())
        })
        .await?;
        Ok(if found { None } else { problem })
    }

    /// The same for the backups.
    async fn lacks_all_backups(
        pool: &PgPool,
        dir: &Path,
    ) -> Result<Option<&'static str>, AppError> {
        let any = sqlx::query_scalar!(
            r#"select exists(select 1 from backup_runs where status = 'completed') as "any!""#
        )
        .fetch_one(pool)
        .await
        .map_err(AppError::unavailable)?;
        let dumps = dir.join("db");
        let there =
            blocking(move || fs::read_dir(dumps).is_ok_and(|mut d| d.next().is_some())).await?;
        Ok((any && !there).then_some("there have been backups, but none are there"))
    }

    /// Makes `dir` the server's folder from now on, whatever is or isn't in it. Only for the
    /// owner to ask for. A running server takes it from its next check.
    pub async fn accept(pool: &PgPool, folder: Folder, dir: &Path) -> Result<(), AppError> {
        let root = dir.to_path_buf();
        if !blocking(move || root.is_dir()).await? {
            return Err(AppError::BadRequest(format!(
                "there is no folder where {} points",
                folder.setting()
            )));
        }
        Self::mark(pool, folder, dir, true).await.map(drop)
    }

    /// Records the marker in `dir`, writing a new one if it has none. If another request was
    /// first, its marker stays, unless `replace`.
    async fn mark(
        pool: &PgPool,
        folder: Folder,
        dir: &Path,
        replace: bool,
    ) -> Result<String, AppError> {
        let mut tx = pool.begin().await.map_err(AppError::unavailable)?;
        // One at a time. Reading the table, as pg_dump does, goes on.
        sqlx::query("lock table storage_folders in exclusive mode")
            .execute(&mut *tx)
            .await
            .map_err(AppError::unavailable)?;
        let recorded = sqlx::query_scalar!(
            r#"select marker from storage_folders where name = $1"#,
            folder.name()
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(AppError::unavailable)?;
        if let Some(marker) = recorded
            && !replace
        {
            return Ok(marker);
        }

        // One that is there already stays: this may be a disk from before, or a restored copy.
        let file = dir.join(folder.marker_file());
        let marker = blocking(move || {
            if let Some(marker) = read_marker(&file)? {
                return Ok(marker);
            }
            let marker = uuid::Uuid::new_v4().to_string();
            write_marker(&file, &marker)?;
            Ok(marker)
        })
        .await?
        .map_err(|e: io::Error| Self::cant_write(folder, e))?;

        sqlx::query!(
            r#"insert into storage_folders (name, marker) values ($1, $2)
               on conflict (name) do update set marker = excluded.marker, set_up_at = now()"#,
            folder.name(),
            marker
        )
        .execute(&mut *tx)
        .await
        .map_err(AppError::unavailable)?;
        tx.commit().await.map_err(AppError::unavailable)?;
        tracing::info!("Set up the folder in {}", folder.setting());
        Ok(marker)
    }

    fn cant_write(folder: Folder, e: io::Error) -> AppError {
        tracing::error!(
            "Can't write to the folder in {}: {}",
            folder.setting(),
            cause::of(&e.into())
        );
        AppError::ServiceUnavailable(format!(
            "The server can't write to its {} disk",
            match folder {
                Folder::Uploads => "photo",
                Folder::Backups => "backup",
            }
        ))
    }
}
