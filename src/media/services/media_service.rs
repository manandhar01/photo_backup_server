use chrono::Utc;

use crate::auth::services::AuthService;
use crate::errors::app_error::AppError;
use crate::media::{
    dtos::{
        ExistingHashDto, MediaListPayloadDto, MediaListResponseDto, MediaListRow,
        PaginationMetadataDto,
    },
    models::MediaModel,
};
use crate::user::models::UserModel;

const DEFAULT_PAGE_SIZE: i64 = 20;
const MAX_PAGE_SIZE: i64 = 100;

pub struct MediaService {}

impl MediaService {
    pub async fn create_media(
        pool: &sqlx::PgPool,
        owner: &UserModel,
        filename: &str,
        filepath: &str,
        media_type: i32,
    ) -> Result<MediaModel, sqlx::Error> {
        let actor_id = AuthService::id();
        let now = Utc::now();

        let media = sqlx::query_as!(
            MediaModel,
            r#"insert into media (user_id, filename, filepath, media_type, created_at, updated_at, created_by, updated_by) values ($1, $2, $3, $4, $5, $5, $6, $6) returning *"#,
            owner.id,
            filename,
            filepath,
            media_type,
            now,
            actor_id,
        )
        .fetch_one(pool)
        .await?;

        Ok(media)
    }

    pub async fn media_list(
        pool: &sqlx::PgPool,
        user_id: i32,
        payload: MediaListPayloadDto,
    ) -> Result<MediaListResponseDto, AppError> {
        let limit = payload.limit.unwrap_or(DEFAULT_PAGE_SIZE);
        let offset = payload.offset.unwrap_or(0);

        if !(1..=MAX_PAGE_SIZE).contains(&limit) {
            return Err(AppError::BadRequest(format!(
                "limit must be between 1 and {MAX_PAGE_SIZE}"
            )));
        }

        if offset < 0 {
            return Err(AppError::BadRequest("offset must not be negative".into()));
        }

        let media = sqlx::query_as!(
            MediaListRow,
            // taken_at is stored without a time zone (EXIF has none), so it is read as UTC
            // to give a stable order regardless of the session's time zone.
            r#"select a.*, to_jsonb(b) as media_metadata
               from media a
               left join media_metadata b on a.id = b.media_id and b.deleted_at is null
               where a.deleted_at is null and a.user_id = $1
               order by
                   case when $4 = 'uploaded' then a.created_at
                        else coalesce(b.taken_at at time zone 'UTC', a.created_at) end desc nulls last,
                   a.id desc
               limit $2 offset $3"#,
            user_id,
            limit,
            offset,
            payload.sort.as_str()
        )
        .fetch_all(pool)
        .await?;

        let total = sqlx::query_scalar!(
            r#"select count(*) from media where deleted_at is null and user_id = $1"#,
            user_id
        )
        .fetch_one(pool)
        .await?
        .unwrap_or(0);

        Ok(MediaListResponseDto {
            data: media,
            pagination: PaginationMetadataDto {
                limit,
                offset,
                total,
            },
        })
    }

    pub async fn check_media_access(
        pool: &sqlx::PgPool,
        id: i32,
        user_id: i32,
    ) -> Result<MediaModel, sqlx::Error> {
        let media = sqlx::query_as!(
            MediaModel,
            r#"select * from media where deleted_at is null and id = $1 and user_id = $2"#,
            id,
            user_id
        )
        .fetch_one(pool)
        .await?;

        Ok(media)
    }

    /// The user's live media whose file has this SHA-256, if any.
    pub async fn find_by_hash(
        pool: &sqlx::PgPool,
        user_id: i32,
        hash: &str,
    ) -> Result<Option<i32>, sqlx::Error> {
        sqlx::query_scalar!(
            r#"select m.id from media m join media_metadata mm on mm.media_id = m.id where m.user_id = $1 and m.deleted_at is null and mm.deleted_at is null and mm.hash = $2 order by m.id limit 1"#,
            user_id,
            hash
        )
        .fetch_optional(pool)
        .await
    }

    /// Which of `hashes` the user already has (live media only), with the oldest
    /// matching media id for each.
    pub async fn find_existing_hashes(
        pool: &sqlx::PgPool,
        user_id: i32,
        hashes: &[String],
    ) -> Result<Vec<ExistingHashDto>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"select distinct on (mm.hash) mm.hash as "hash!", m.id
               from media m
               join media_metadata mm on mm.media_id = m.id
               where m.user_id = $1 and m.deleted_at is null and mm.deleted_at is null
                 and mm.hash = any($2)
               order by mm.hash, m.id"#,
            user_id,
            hashes
        )
        .fetch_all(pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(|r| ExistingHashDto {
                hash: r.hash,
                media_id: r.id,
            })
            .collect())
    }

    /// Marks the media deleted; returns false if it was not found or already deleted.
    pub async fn soft_delete(
        pool: &sqlx::PgPool,
        id: i32,
        user_id: i32,
    ) -> Result<bool, sqlx::Error> {
        let actor_id = AuthService::id();

        let result = sqlx::query!(
            r#"update media set deleted_at = now(), updated_at = now(), updated_by = $3 where id = $1 and user_id = $2 and deleted_at is null"#,
            id,
            user_id,
            actor_id
        )
        .execute(pool)
        .await?;

        Ok(result.rows_affected() == 1)
    }
}
