use chrono::{DateTime, Utc};
use mainstay::cause;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
};
use tokio::fs;

use crate::app::AppState;
use crate::auth::services::AuthService;
use crate::errors::app_error::AppError;
use crate::media::{
    dtos::{MediaListRow, PaginationMetadataDto, TrashListPayloadDto, TrashListResponseDto},
    models::MediaModel,
    services::{FileService, MediaService},
};
use crate::user::models::UserModel;

/// How many items' files are removed in one go.
const FILES_AT_ONCE: usize = 100;

/// Media moves through three states:
/// - live: `trashed_at` and `deleted_at` are null; shown in the library.
/// - trashed: `trashed_at` is set; hidden from the library but the files are
///   kept and it can be restored.
/// - deleted: `deleted_at` is set. The row is kept. Its files are removed right after, or later
///   if that was cut off: until then `files_to_remove` lists it.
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
        let mut tx = pool.begin().await?;
        let restored = Self::restore_in(&mut tx, id, user_id).await?;
        tx.commit().await?;
        Ok(restored)
    }

    /// `restore` as a part of the caller's transaction.
    pub async fn restore_in(
        tx: &mut sqlx::PgConnection,
        id: i32,
        user_id: i32,
    ) -> Result<bool, sqlx::Error> {
        let actor_id = AuthService::id();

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
        state: &AppState,
        user: &UserModel,
        id: i32,
    ) -> Result<bool, AppError> {
        let actor_id = AuthService::id();
        let mut tx = state.db.begin().await?;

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
        .fetch_all(&mut *tx)
        .await?;

        if !deleted.iter().any(|m| m.id == id) {
            return Ok(false);
        }
        Self::list_files_to_remove(&mut tx, &deleted).await?;
        tx.commit().await?;
        Self::remove_files_now(state, &deleted).await;
        Ok(true)
    }

    /// Permanently deletes everything in the user's trash. Returns how many items.
    pub async fn empty(state: &AppState, user: &UserModel) -> Result<usize, AppError> {
        let actor_id = AuthService::id();
        let mut tx = state.db.begin().await?;

        let deleted = sqlx::query_as!(
            MediaModel,
            r#"update media set deleted_at = now(), updated_at = now(), updated_by = $2
               where user_id = $1 and deleted_at is null and trashed_at is not null
               returning *"#,
            user.id,
            actor_id
        )
        .fetch_all(&mut *tx)
        .await?;

        Self::list_files_to_remove(&mut tx, &deleted).await?;
        tx.commit().await?;
        Self::remove_files_now(state, &deleted).await;

        Ok(deleted.len())
    }

    /// Permanently deletes every user's media trashed before `cutoff`, except for their files:
    /// `remove_leftover_files` does those. Returns how many items.
    pub async fn purge_trashed_before(
        pool: &sqlx::PgPool,
        cutoff: DateTime<Utc>,
    ) -> Result<usize, AppError> {
        let mut tx = pool.begin().await?;
        // Not filtered by users.deleted_at: a deleted account's trash is purged too.
        let purged = sqlx::query_as!(
            MediaModel,
            r#"update media set deleted_at = now(), updated_at = now()
               where deleted_at is null and trashed_at is not null and trashed_at < $1
               returning *"#,
            cutoff
        )
        .fetch_all(&mut *tx)
        .await?;
        Self::list_files_to_remove(&mut tx, &purged).await?;
        tx.commit().await?;

        Ok(purged.len())
    }

    /// Removes the files of all media deleted for good that still have any: just purged, or
    /// deleted when the server was cut off. Ends early when the server stops. Returns for how
    /// many items it is done.
    pub async fn remove_leftover_files(state: &AppState) -> Result<usize, AppError> {
        let (mut done, mut not_now, mut after) = (0, 0, 0);
        let limit = FILES_AT_ONCE as i64;
        loop {
            let batch = sqlx::query_as!(
                MediaModel,
                r#"select a.* from media a
                   join files_to_remove f on f.media_id = a.id
                   where a.id > $1
                   order by a.id
                   limit $2"#,
                after,
                limit
            )
            .fetch_all(&state.db)
            .await?;
            let Some(last) = batch.last() else { break };
            after = last.id;

            if state.stop.is_stopped() {
                return Ok(done);
            }
            let removed = Self::remove_files(state, &batch).await?;
            done += removed;
            not_now += batch.len() - removed;
        }
        if not_now > 0 {
            tracing::warn!(
                "The files of {not_now} deleted item(s) couldn't be removed; trying again later"
            );
        }
        Ok(done)
    }

    async fn list_files_to_remove(
        tx: &mut sqlx::PgConnection,
        deleted: &[MediaModel],
    ) -> Result<(), sqlx::Error> {
        let ids: Vec<i32> = deleted.iter().map(|m| m.id).collect();
        sqlx::query!(
            r#"insert into files_to_remove (media_id) select unnest($1::int4[])"#,
            &ids
        )
        .execute(tx)
        .await?;
        Ok(())
    }

    /// For a request: the items are deleted whatever happens here, and what doesn't work now is
    /// tried again later.
    async fn remove_files_now(state: &AppState, deleted: &[MediaModel]) {
        for batch in deleted.chunks(FILES_AT_ONCE) {
            if let Err(e) = Self::remove_files(state, batch).await {
                tracing::warn!(
                    "The files of some deleted media stay for now: {}",
                    e.for_log()
                );
            }
        }
    }

    /// Removes the originals, thumbnails, previews and playback copies of media deleted for
    /// good. Returns for how many items they are gone.
    async fn remove_files(state: &AppState, deleted: &[MediaModel]) -> Result<usize, AppError> {
        let ids: Vec<i32> = deleted.iter().map(|m| m.id).collect();
        let user_ids: Vec<i32> = deleted.iter().map(|m| m.user_id).collect();
        let users: HashMap<i32, UserModel> = sqlx::query_as!(
            UserModel,
            r#"select * from sys_users where id = any($1)"#,
            &user_ids
        )
        .fetch_all(&state.db)
        .await?
        .into_iter()
        .map(|u| (u.id, u))
        .collect();
        // Sorted and each once, so that two of these at the same time can't block each other.
        let contents: BTreeSet<(i32, String)> = sqlx::query!(
            r#"select m.user_id, d.hash as "hash!" from media_metadata d
               join media m on m.id = d.media_id
               where m.id = any($1) and d.hash is not null"#,
            &ids
        )
        .fetch_all(&state.db)
        .await?
        .into_iter()
        .map(|row| (row.user_id, row.hash))
        .collect();

        // An upload that is tried again keeps its file name, so the same photo can be back under
        // the very path of a deleted one. Uploads hold this lock from before the file is there
        // until its row is.
        let mut not_being_stored = Vec::new();
        for (user_id, hash) in &contents {
            not_being_stored.push(state.uploads.content(*user_id, hash).lock_owned().await);
        }
        let disk = state.check_uploads().await?;
        // And for one whose connection was lost: its rows can still be saved. From here on, only
        // `tx` is used; see `content_lock`.
        let (permit, mut tx) = state.uploads.begin(&state.db, &contents).await?;
        let in_use: HashSet<i32> = sqlx::query_scalar!(
            r#"select d.id from media d
               where d.id = any($1) and exists (
                   select 1 from media m
                   where m.user_id = d.user_id and m.filename = d.filename
                     and m.deleted_at is null)"#,
            &ids
        )
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .collect();

        let mut done = Vec::new();
        for media in deleted {
            disk.check().await?;
            if in_use.contains(&media.id)
                || Self::remove_files_of(state, &users[&media.user_id], media).await
            {
                done.push(media.id);
            }
        }
        // Otherwise they may only have looked gone.
        disk.check().await?;

        sqlx::query!(
            r#"delete from files_to_remove where media_id = any($1)"#,
            &done
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        drop((permit, not_being_stored));
        Ok(done.len())
    }

    /// Whether they are gone.
    async fn remove_files_of(state: &AppState, user: &UserModel, media: &MediaModel) -> bool {
        let original = PathBuf::from(&media.filepath);
        // Without its folder, the disk is probably not mounted: that isn't "gone".
        let folder = original.parent().unwrap_or(Path::new("."));
        if !fs::try_exists(folder).await.unwrap_or(false) {
            return false;
        }
        let derived = FileService::derived_paths(&state.upload_dir, user, &media.filename);
        for path in std::iter::once(original).chain(derived) {
            if let Err(e) = fs::remove_file(&path).await
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(
                    "Failed to remove a file of media {}: {}",
                    media.id,
                    cause::of(&e.into())
                );
                return false;
            }
        }
        true
    }
}
