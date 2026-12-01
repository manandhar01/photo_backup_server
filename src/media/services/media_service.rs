use chrono::Utc;

use crate::auth::services::AuthService;
use crate::errors::app_error::AppError;
use crate::media::{
    dtos::{
        ExistingHashDto, MediaListPayloadDto, MediaListResponseDto, MediaListRow,
        MediaTimelinePayloadDto, MediaTimelineResponseDto, PaginationMetadataDto, TimelineMonthDto,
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

    /// Applies defaults and bounds to a page request: returns `(limit, offset)`.
    pub fn validate_page(limit: Option<i64>, offset: Option<i64>) -> Result<(i64, i64), AppError> {
        let limit = limit.unwrap_or(DEFAULT_PAGE_SIZE);
        let offset = offset.unwrap_or(0);

        if !(1..=MAX_PAGE_SIZE).contains(&limit) {
            return Err(AppError::BadRequest(format!(
                "limit must be between 1 and {MAX_PAGE_SIZE}"
            )));
        }

        if offset < 0 {
            return Err(AppError::BadRequest("offset must not be negative".into()));
        }

        Ok((limit, offset))
    }

    /// The user's library: live media only, not the trash. `album_id` limits
    /// it to one album (the caller checks the album is the user's).
    pub async fn media_list(
        pool: &sqlx::PgPool,
        user_id: i32,
        payload: MediaListPayloadDto,
        album_id: Option<i32>,
    ) -> Result<MediaListResponseDto, AppError> {
        let (limit, offset) = Self::validate_page(payload.limit, payload.offset)?;

        let media = sqlx::query_as!(
            MediaListRow,
            // taken_at is stored without a time zone (EXIF has none), so it is read as UTC
            // to give a stable order regardless of the session's time zone.
            r#"select a.*, to_jsonb(b) as media_metadata
               from media a
               left join media_metadata b on a.id = b.media_id and b.deleted_at is null
               where a.deleted_at is null and a.trashed_at is null and a.user_id = $1
                 and (not $5 or a.favorited_at is not null)
                 and ($6::int is null or exists (
                     select 1 from album_media am where am.album_id = $6 and am.media_id = a.id))
               order by
                   case when $4 = 'uploaded' then a.created_at
                        else coalesce(b.taken_at at time zone 'UTC', a.created_at) end desc nulls last,
                   a.id desc
               limit $2 offset $3"#,
            user_id,
            limit,
            offset,
            payload.sort.as_str(),
            payload.favorites,
            album_id
        )
        .fetch_all(pool)
        .await?;

        let total = sqlx::query_scalar!(
            r#"select count(*) from media a
               where a.deleted_at is null and a.trashed_at is null and a.user_id = $1
                 and (not $2 or a.favorited_at is not null)
                 and ($3::int is null or exists (
                     select 1 from album_media am where am.album_id = $3 and am.media_id = a.id))"#,
            user_id,
            payload.favorites,
            album_id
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

    /// The months of the user's library (or one album), newest first, each with
    /// how many items it has and where its first item is in `media_list` with
    /// the same sort and filters, so a client can jump straight to it.
    ///
    /// Months are bucketed the way the web client groups them: `taken_at` as
    /// stored (wall-clock time, no zone), otherwise the upload time in `tz`.
    /// Because the list orders `taken_at` as UTC, a month can interleave with
    /// its neighbours at the edges; `offset` is still its first item.
    pub async fn media_timeline(
        pool: &sqlx::PgPool,
        user_id: i32,
        payload: MediaTimelinePayloadDto,
        album_id: Option<i32>,
    ) -> Result<MediaTimelineResponseDto, AppError> {
        let tz = payload.tz.as_deref().unwrap_or("UTC");

        let known = sqlx::query_scalar!(
            r#"select exists(select 1 from pg_timezone_names where name = $1) as "known!""#,
            tz
        )
        .fetch_one(pool)
        .await?;
        if !known {
            return Err(AppError::BadRequest(format!(
                "Unknown time zone: {}",
                tz.chars().take(64).collect::<String>()
            )));
        }

        // The window's order must stay identical to media_list's.
        let rows = sqlx::query!(
            r#"with ordered as (
                   select
                       row_number() over (order by
                           case when $2 = 'uploaded' then a.created_at
                                else coalesce(b.taken_at at time zone 'UTC', a.created_at) end desc nulls last,
                           a.id desc) - 1 as pos,
                       case when $2 = 'uploaded' then a.created_at at time zone $5
                            else coalesce(b.taken_at, a.created_at at time zone $5) end as local
                   from media a
                   left join media_metadata b on a.id = b.media_id and b.deleted_at is null
                   where a.deleted_at is null and a.trashed_at is null and a.user_id = $1
                     and (not $3 or a.favorited_at is not null)
                     and ($4::int is null or exists (
                         select 1 from album_media am where am.album_id = $4 and am.media_id = a.id))
               )
               select extract(year from local)::int as year,
                      extract(month from local)::int as month,
                      count(*) as "count!",
                      min(pos) as "offset!"
               from ordered
               group by 1, 2
               order by 4"#,
            user_id,
            payload.sort.as_str(),
            payload.favorites,
            album_id,
            tz
        )
        .fetch_all(pool)
        .await?;

        Ok(MediaTimelineResponseDto {
            months: rows
                .into_iter()
                .map(|r| TimelineMonthDto {
                    year: r.year,
                    month: r.month,
                    count: r.count,
                    offset: r.offset,
                })
                .collect(),
        })
    }

    /// The user's media, live or in the trash (so the trash can show thumbnails
    /// and previews). Permanently deleted media is not found.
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

    /// Marks or unmarks the user's media (live or trashed) as a favourite.
    /// Returns false if there is no such media.
    pub async fn set_favorite(
        pool: &sqlx::PgPool,
        id: i32,
        user_id: i32,
        favorite: bool,
    ) -> Result<bool, sqlx::Error> {
        // Re-favouriting keeps the original time; updated_at is left alone so
        // a favourite isn't treated as an edit to the media.
        let result = sqlx::query!(
            r#"update media
               set favorited_at = case when $3 then coalesce(favorited_at, now()) else null end
               where id = $1 and user_id = $2 and deleted_at is null"#,
            id,
            user_id,
            favorite
        )
        .execute(pool)
        .await?;

        Ok(result.rows_affected() == 1)
    }

    /// The user's media whose file has this SHA-256, if any, as `(id, in_trash)`.
    /// Live media is preferred over trashed media.
    pub async fn find_by_hash(
        pool: &sqlx::PgPool,
        user_id: i32,
        hash: &str,
    ) -> Result<Option<(i32, bool)>, sqlx::Error> {
        let row = sqlx::query!(
            r#"select m.id, m.trashed_at is not null as "in_trash!"
               from media m join media_metadata mm on mm.media_id = m.id
               where m.user_id = $1 and m.deleted_at is null and mm.deleted_at is null and mm.hash = $2
               order by m.trashed_at is not null, m.id
               limit 1"#,
            user_id,
            hash
        )
        .fetch_optional(pool)
        .await?;

        Ok(row.map(|r| (r.id, r.in_trash)))
    }

    /// Which of `hashes` the user already has (live media only: a trashed file
    /// is restored if it is uploaded again), with the oldest
    /// matching media id for each. Media the latest integrity scan found
    /// missing or damaged is left out, so clients upload it again to repair it.
    pub async fn find_existing_hashes(
        pool: &sqlx::PgPool,
        user_id: i32,
        hashes: &[String],
    ) -> Result<Vec<ExistingHashDto>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"select distinct on (mm.hash) mm.hash as "hash!", m.id
               from media m
               join media_metadata mm on mm.media_id = m.id
               where m.user_id = $1 and m.deleted_at is null and m.trashed_at is null
                 and mm.deleted_at is null and mm.hash = any($2)
                 and not exists (
                     select 1 from integrity_issues i
                     where i.media_id = m.id and i.kind in ('missing', 'corrupted')
                       and i.scan_id = (select max(id) from integrity_scans
                                        where status = 'completed'))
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
}
