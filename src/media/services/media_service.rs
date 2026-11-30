use chrono::Utc;

use crate::auth::services::AuthService;
use crate::errors::app_error::AppError;
use crate::media::{
    dtos::{MediaListPayloadDto, MediaListResponseDto, MediaListRow, PaginationMetadataDto},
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
            r#"select a.*, to_jsonb(b) as media_metadata from media a left join media_metadata b on a.id = b.media_id where a.deleted_at is null and a.user_id = $1 order by a.id desc limit $2 offset $3"#,
            user_id,
            limit,
            offset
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
}
