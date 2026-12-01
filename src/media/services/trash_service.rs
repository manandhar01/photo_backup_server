use chrono::{DateTime, Duration as ChronoDuration, Utc};
use std::{
    collections::{hash_map::Entry, HashMap},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::fs;

use crate::auth::services::AuthService;
use crate::errors::app_error::AppError;
use crate::media::{
    dtos::{MediaListRow, PaginationMetadataDto, TrashListPayloadDto, TrashListResponseDto},
    models::MediaModel,
    services::{FileService, MediaService},
};
use crate::user::models::UserModel;

/// How often expired trash is purged.
const PURGE_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Media moves through three states:
/// - live: `trashed_at` and `deleted_at` are null; shown in the library.
/// - trashed: `trashed_at` is set; hidden from the library but the files are
///   kept and it can be restored.
/// - deleted: `deleted_at` is set; the files are gone. The row is kept.
pub struct TrashService {}

impl TrashService {
    /// Moves live media to the trash. Returns false if it was not live (already
    /// trashed, deleted, missing or someone else's). A Live Photo's clip goes
    /// with it.
    pub async fn move_to_trash(
        pool: &sqlx::PgPool,
        id: i32,
        user_id: i32,
    ) -> Result<bool, sqlx::Error> {
        let actor_id = AuthService::id();
        let mut tx = pool.begin().await?;

        let trashed = sqlx::query!(
            r#"update media set trashed_at = now(), updated_at = now(), updated_by = $3
               where id = $1 and user_id = $2 and deleted_at is null and trashed_at is null
               returning trashed_at"#,
            id,
            user_id,
            actor_id
        )
        .fetch_optional(&mut *tx)
        .await?;

        let Some(row) = trashed else {
            return Ok(false);
        };
        sqlx::query!(
            r#"update media set trashed_at = $2, updated_at = now(), updated_by = $3
               where live_photo_id = $1 and deleted_at is null and trashed_at is null"#,
            id,
            row.trashed_at,
            actor_id
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        Ok(true)
    }

    /// Takes media out of the trash. Returns false if it was not in the trash.
    /// A Live Photo's clip comes back with it.
    pub async fn restore(pool: &sqlx::PgPool, id: i32, user_id: i32) -> Result<bool, sqlx::Error> {
        let actor_id = AuthService::id();
        let mut tx = pool.begin().await?;

        let result = sqlx::query!(
            r#"update media set trashed_at = null, updated_at = now(), updated_by = $3
               where id = $1 and user_id = $2 and deleted_at is null and trashed_at is not null"#,
            id,
            user_id,
            actor_id
        )
        .execute(&mut *tx)
        .await?;

        if result.rows_affected() != 1 {
            return Ok(false);
        }
        sqlx::query!(
            r#"update media set trashed_at = null, updated_at = now(), updated_by = $2
               where live_photo_id = $1 and deleted_at is null and trashed_at is not null"#,
            id,
            actor_id
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        Ok(true)
    }

    pub async fn list(
        pool: &sqlx::PgPool,
        user_id: i32,
        payload: TrashListPayloadDto,
        retention_days: u32,
    ) -> Result<TrashListResponseDto, AppError> {
        let (limit, offset) = MediaService::validate_page(payload.limit, payload.offset)?;

        let data = sqlx::query_as!(
            MediaListRow,
            r#"select a.*, to_jsonb(b) as media_metadata
               from media a
               left join media_metadata b on a.id = b.media_id and b.deleted_at is null
               where a.user_id = $1 and a.deleted_at is null and a.trashed_at is not null
                 and a.live_photo_id is null
               order by a.trashed_at desc, a.id desc
               limit $2 offset $3"#,
            user_id,
            limit,
            offset
        )
        .fetch_all(pool)
        .await?;

        let total = sqlx::query_scalar!(
            r#"select count(*) from media
               where user_id = $1 and deleted_at is null and trashed_at is not null
                 and live_photo_id is null"#,
            user_id
        )
        .fetch_one(pool)
        .await?
        .unwrap_or(0);

        Ok(TrashListResponseDto {
            data,
            pagination: PaginationMetadataDto {
                limit,
                offset,
                total,
            },
            retention_days,
        })
    }

    /// Permanently deletes one trashed item and its files. Returns false if it
    /// was not in the trash.
    pub async fn delete_permanently(
        pool: &sqlx::PgPool,
        upload_dir: &Path,
        user: &UserModel,
        id: i32,
    ) -> Result<bool, AppError> {
        let actor_id = AuthService::id();

        // The item and, for a Live Photo, its clip.
        let deleted = sqlx::query_as!(
            MediaModel,
            r#"update media set deleted_at = now(), updated_at = now(), updated_by = $3
               where user_id = $2 and deleted_at is null and trashed_at is not null
                 and (id = $1 or (live_photo_id = $1 and exists (
                     select 1 from media p where p.id = $1 and p.user_id = $2
                       and p.deleted_at is null and p.trashed_at is not null)))
               returning *"#,
            id,
            user.id,
            actor_id
        )
        .fetch_all(pool)
        .await?;

        if !deleted.iter().any(|m| m.id == id) {
            return Ok(false);
        }
        for media in &deleted {
            Self::remove_files(upload_dir, user, media).await;
        }
        Ok(true)
    }

    /// Permanently deletes everything in the user's trash. Returns how many items.
    pub async fn empty(
        pool: &sqlx::PgPool,
        upload_dir: &Path,
        user: &UserModel,
    ) -> Result<usize, AppError> {
        let actor_id = AuthService::id();

        let deleted = sqlx::query_as!(
            MediaModel,
            r#"update media set deleted_at = now(), updated_at = now(), updated_by = $2
               where user_id = $1 and deleted_at is null and trashed_at is not null
               returning *"#,
            user.id,
            actor_id
        )
        .fetch_all(pool)
        .await?;

        for media in &deleted {
            Self::remove_files(upload_dir, user, media).await;
        }

        Ok(deleted.len())
    }

    /// Permanently deletes every user's media trashed before `cutoff`.
    /// Returns how many items.
    pub async fn purge_trashed_before(
        pool: &sqlx::PgPool,
        upload_dir: &Path,
        cutoff: DateTime<Utc>,
    ) -> Result<usize, AppError> {
        let purged = sqlx::query_as!(
            MediaModel,
            r#"update media set deleted_at = now(), updated_at = now()
               where deleted_at is null and trashed_at is not null and trashed_at < $1
               returning *"#,
            cutoff
        )
        .fetch_all(pool)
        .await?;

        let mut users: HashMap<i32, Option<UserModel>> = HashMap::new();

        for media in &purged {
            if let Entry::Vacant(entry) = users.entry(media.user_id) {
                // Not filtered by users.deleted_at: a deleted account's trash is purged too.
                let user = sqlx::query_as!(
                    UserModel,
                    r#"select * from users where id = $1"#,
                    media.user_id
                )
                .fetch_optional(pool)
                .await?;
                entry.insert(user);
            }

            match &users[&media.user_id] {
                Some(user) => Self::remove_files(upload_dir, user, media).await,
                None => Self::remove_file(&PathBuf::from(&media.filepath), media.id).await,
            }
        }

        Ok(purged.len())
    }

    /// Purges expired trash now and then every hour, for the life of the process.
    pub fn spawn_purger(pool: sqlx::PgPool, upload_dir: PathBuf, retention_days: u32) {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(PURGE_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            loop {
                interval.tick().await;

                let cutoff = Utc::now() - ChronoDuration::days(retention_days.into());

                match Self::purge_trashed_before(&pool, &upload_dir, cutoff).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!("Permanently deleted {n} item(s) from the trash"),
                    Err(e) => tracing::warn!("Trash purge failed: {e:?}"),
                }
            }
        });
    }

    /// Removes the stored file, thumbnail and preview. Failures are logged, not
    /// returned: the row is already marked deleted.
    async fn remove_files(upload_dir: &Path, user: &UserModel, media: &MediaModel) {
        Self::remove_file(&PathBuf::from(&media.filepath), media.id).await;

        for path in FileService::derived_paths(upload_dir, user, &media.filename) {
            Self::remove_file(&path, media.id).await;
        }
    }

    async fn remove_file(path: &Path, media_id: i32) {
        if let Err(e) = fs::remove_file(path).await {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(
                    "Failed to remove {} for media {media_id}: {e}",
                    path.display()
                );
            }
        }
    }
}
