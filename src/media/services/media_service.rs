use chrono::{Datelike, NaiveDate, Utc};
use std::collections::HashMap;

use crate::auth::services::AuthService;
use crate::errors::app_error::AppError;
use crate::media::enums::media_type_enum::MediaTypeEnum;
use crate::media::{
    dtos::{
        BoundsDto, ExistingHashDto, MediaKind, MediaListPayloadDto, MediaListResponseDto,
        MediaListRow, MediaTimelinePayloadDto, MediaTimelineResponseDto, OnThisDayResponseDto,
        OnThisDayYearDto, PaginationMetadataDto, PlacePointDto, PlacesPayloadDto,
        PlacesResponseDto, ScreenshotFilter, TimelineMonthDto,
    },
    models::MediaModel,
};
use crate::user::models::UserModel;

/// Old zone names that browsers still send, and today's. Debian keeps the old ones in a package of
/// its own (tzdata-legacy), so PostgreSQL may not know them.
pub const RENAMED_ZONES: &[(&str, &str)] = &[
    ("Africa/Asmera", "Africa/Nairobi"),
    ("America/Buenos_Aires", "America/Argentina/Buenos_Aires"),
    ("America/Catamarca", "America/Argentina/Catamarca"),
    ("America/Cordoba", "America/Argentina/Cordoba"),
    ("America/Godthab", "America/Nuuk"),
    ("America/Indianapolis", "America/Indiana/Indianapolis"),
    ("America/Jujuy", "America/Argentina/Jujuy"),
    ("America/Louisville", "America/Kentucky/Louisville"),
    ("America/Mendoza", "America/Argentina/Mendoza"),
    ("Asia/Calcutta", "Asia/Kolkata"),
    ("Asia/Katmandu", "Asia/Kathmandu"),
    ("Asia/Rangoon", "Asia/Yangon"),
    ("Asia/Saigon", "Asia/Ho_Chi_Minh"),
    ("Atlantic/Faeroe", "Atlantic/Faroe"),
    ("Europe/Kiev", "Europe/Kyiv"),
    ("Pacific/Enderbury", "Pacific/Kanton"),
    ("Pacific/Ponape", "Pacific/Guadalcanal"),
    ("Pacific/Truk", "Pacific/Port_Moresby"),
];

const DEFAULT_PAGE_SIZE: i64 = 20;
const MAX_PAGE_SIZE: i64 = 100;
const MAX_QUERY_CHARS: usize = 100;
/// Items returned per year by `on_this_day`.
pub const ON_THIS_DAY_PER_YEAR: i64 = 12;

/// Narrows the library beyond the owner (and album): bound into each list
/// query so /media/list, its total and /media/timeline agree.
pub struct MediaFilter {
    pub favorites: bool,
    /// `media.media_type`, or any.
    pub media_type: Option<i32>,
    /// ILIKE patterns that must all match the item's searchable text.
    pub patterns: Vec<String>,
    /// Only items located inside this area.
    pub bounds: Option<BoundsDto>,
    /// `Some(true)`: only screenshots and screen recordings; `Some(false)`: none.
    pub screenshots: Option<bool>,
}

impl MediaFilter {
    pub fn new(
        favorites: bool,
        media_type: Option<MediaKind>,
        q: Option<&str>,
        bounds: Option<BoundsDto>,
        screenshots: Option<ScreenshotFilter>,
    ) -> Result<Self, AppError> {
        if let Some(b) = bounds {
            let lat_ok = |v: f64| (-90.0..=90.0).contains(&v);
            let lon_ok = |v: f64| (-180.0..=180.0).contains(&v);
            if !(lat_ok(b.south) && lat_ok(b.north) && lon_ok(b.west) && lon_ok(b.east))
                || b.south > b.north
            {
                return Err(AppError::BadRequest(
                    "bounds must be south <= north in -90..90 and west, east in -180..180".into(),
                ));
            }
        }

        let q = q.unwrap_or("").trim();
        if q.chars().count() > MAX_QUERY_CHARS {
            return Err(AppError::BadRequest(format!(
                "q must be at most {MAX_QUERY_CHARS} characters"
            )));
        }

        Ok(Self {
            favorites,
            media_type: media_type.map(MediaKind::as_i32),
            patterns: q
                .split_whitespace()
                .map(|word| {
                    let escaped = word
                        .replace('\\', "\\\\")
                        .replace('%', "\\%")
                        .replace('_', "\\_");
                    format!("%{escaped}%")
                })
                .collect(),
            bounds,
            screenshots: screenshots.map(|s| s == ScreenshotFilter::Only),
        })
    }

    fn south(&self) -> Option<f64> {
        self.bounds.map(|b| b.south)
    }
    fn west(&self) -> Option<f64> {
        self.bounds.map(|b| b.west)
    }
    fn north(&self) -> Option<f64> {
        self.bounds.map(|b| b.north)
    }
    fn east(&self) -> Option<f64> {
        self.bounds.map(|b| b.east)
    }
}

pub struct MediaService {}

impl MediaService {
    pub async fn create_media(
        db: impl sqlx::PgExecutor<'_>,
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
        .fetch_one(db)
        .await?;

        Ok(media)
    }

    /// The user's media stored under `filename`, which is unique.
    pub async fn find_by_filename(
        db: impl sqlx::PgExecutor<'_>,
        user_id: i32,
        filename: &str,
    ) -> Result<Option<MediaModel>, sqlx::Error> {
        sqlx::query_as!(
            MediaModel,
            r#"select * from media where user_id = $1 and filename = $2 and deleted_at is null"#,
            user_id,
            filename
        )
        .fetch_optional(db)
        .await
    }

    /// Whether any of the user's media, live or in the trash, is stored in this file.
    pub async fn is_file_in_use(
        db: impl sqlx::PgExecutor<'_>,
        user_id: i32,
        filename: &str,
        filepath: &str,
    ) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar!(
            r#"select exists(
                   select 1 from media
                   where deleted_at is null
                     and (filepath = $3 or (user_id = $1 and filename = $2))
               ) as "in_use!""#,
            user_id,
            filename,
            filepath
        )
        .fetch_one(db)
        .await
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
        let filter = MediaFilter::new(
            payload.favorites,
            payload.media_type,
            payload.q.as_deref(),
            payload.bounds,
            payload.screenshots,
        )?;

        let media = sqlx::query_as!(
            MediaListRow,
            // Newest first by when it was taken; the upload time stands in when unknown.
            r#"select a.*, to_jsonb(b) as media_metadata
               from media a
               left join media_metadata b on a.id = b.media_id and b.deleted_at is null
               where a.deleted_at is null and a.trashed_at is null and a.user_id = $1
                 and a.live_photo_id is null
                 and (not $5 or a.favorited_at is not null)
                 and ($6::int is null or exists (
                     select 1 from album_media am where am.album_id = $6 and am.media_id = a.id))
                 and ($7::int is null or a.media_type = $7)
                 and not exists (
                     select 1 from unnest($8::text[]) p
                     where concat_ws(' ', coalesce(b.original_filename, a.filename), b.camera_make, b.camera_model)
                           not ilike p)
                 and ($13::bool is null
                      or (coalesce(b.subtypes, '{}') && array['screenshot', 'screen_recording']) = $13)
                 and ($9::float8 is null or (
                     b.latitude between $9 and $11::float8
                     and case when $10::float8 <= $12::float8 then b.longitude between $10 and $12
                              else b.longitude >= $10 or b.longitude <= $12 end))
               order by
                   case when $4 = 'uploaded' then a.created_at
                        else coalesce(b.taken_at, a.created_at) end desc nulls last,
                   a.id desc
               limit $2 offset $3"#,
            user_id,
            limit,
            offset,
            payload.sort.as_str(),
            filter.favorites,
            album_id,
            filter.media_type,
            &filter.patterns,
            filter.south(),
            filter.west(),
            filter.north(),
            filter.east(),
            filter.screenshots
        )
        .fetch_all(pool)
        .await?;

        let total = sqlx::query_scalar!(
            r#"select count(*) from media a
               left join media_metadata b on a.id = b.media_id and b.deleted_at is null
               where a.deleted_at is null and a.trashed_at is null and a.user_id = $1
                 and a.live_photo_id is null
                 and (not $2 or a.favorited_at is not null)
                 and ($3::int is null or exists (
                     select 1 from album_media am where am.album_id = $3 and am.media_id = a.id))
                 and ($4::int is null or a.media_type = $4)
                 and not exists (
                     select 1 from unnest($5::text[]) p
                     where concat_ws(' ', coalesce(b.original_filename, a.filename), b.camera_make, b.camera_model)
                           not ilike p)
                 and ($10::bool is null
                      or (coalesce(b.subtypes, '{}') && array['screenshot', 'screen_recording']) = $10)
                 and ($6::float8 is null or (
                     b.latitude between $6 and $8::float8
                     and case when $7::float8 <= $9::float8 then b.longitude between $7 and $9
                              else b.longitude >= $7 or b.longitude <= $9 end))"#,
            user_id,
            filter.favorites,
            album_id,
            filter.media_type,
            &filter.patterns,
            filter.south(),
            filter.west(),
            filter.north(),
            filter.east(),
            filter.screenshots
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
    /// Months are bucketed the way the web client groups them: by the clock
    /// time where it was taken (`taken_at_local`), otherwise the upload time
    /// in `tz`. The list is ordered by the moment, so around midnight on a
    /// month's edge items from different time zones can interleave with a
    /// neighbouring month; `offset` is still its first item.
    pub async fn media_timeline(
        pool: &sqlx::PgPool,
        user_id: i32,
        payload: MediaTimelinePayloadDto,
        album_id: Option<i32>,
    ) -> Result<MediaTimelineResponseDto, AppError> {
        let tz = payload.tz.as_deref().unwrap_or("UTC");
        let filter = MediaFilter::new(
            payload.favorites,
            payload.media_type,
            payload.q.as_deref(),
            payload.bounds,
            payload.screenshots,
        )?;

        let renamed = RENAMED_ZONES.iter().find(|(old, _)| *old == tz);
        // The name as sent if PostgreSQL knows it, otherwise today's.
        let known = sqlx::query_scalar!(
            r#"select name as "name!" from pg_timezone_names
               where name in ($1, $2) order by name = $1 desc limit 1"#,
            tz,
            renamed.map(|(_, new)| *new)
        )
        .fetch_optional(pool)
        .await?;
        let Some(tz) = known else {
            return Err(AppError::BadRequest(format!(
                "Unknown time zone: {}",
                tz.chars().take(64).collect::<String>()
            )));
        };

        // The window's order must stay identical to media_list's.
        let rows = sqlx::query!(
            r#"with ordered as (
                   select
                       row_number() over (order by
                           case when $2 = 'uploaded' then a.created_at
                                else coalesce(b.taken_at, a.created_at) end desc nulls last,
                           a.id desc) - 1 as pos,
                       case when $2 = 'uploaded' then a.created_at at time zone $5
                            else coalesce(b.taken_at_local, a.created_at at time zone $5) end as local
                   from media a
                   left join media_metadata b on a.id = b.media_id and b.deleted_at is null
                   where a.deleted_at is null and a.trashed_at is null and a.user_id = $1
                 and a.live_photo_id is null
                     and (not $3 or a.favorited_at is not null)
                     and ($4::int is null or exists (
                         select 1 from album_media am where am.album_id = $4 and am.media_id = a.id))
                     and ($6::int is null or a.media_type = $6)
                     and not exists (
                         select 1 from unnest($7::text[]) p
                         where concat_ws(' ', coalesce(b.original_filename, a.filename), b.camera_make, b.camera_model)
                               not ilike p)
                     and ($12::bool is null
                          or (coalesce(b.subtypes, '{}') && array['screenshot', 'screen_recording']) = $12)
                     and ($8::float8 is null or (
                         b.latitude between $8 and $10::float8
                         and case when $9::float8 <= $11::float8 then b.longitude between $9 and $11
                                  else b.longitude >= $9 or b.longitude <= $11 end))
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
            filter.favorites,
            album_id,
            &tz,
            filter.media_type,
            &filter.patterns,
            filter.south(),
            filter.west(),
            filter.north(),
            filter.east(),
            filter.screenshots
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

    /// Every located item in the user's library (with the filters), newest
    /// first, for plotting on a map.
    pub async fn places(
        pool: &sqlx::PgPool,
        user_id: i32,
        payload: PlacesPayloadDto,
    ) -> Result<PlacesResponseDto, AppError> {
        let filter = MediaFilter::new(
            payload.favorites,
            payload.media_type,
            payload.q.as_deref(),
            None,
            payload.screenshots,
        )?;

        let points = sqlx::query!(
            r#"select a.id, b.latitude as "lat!", b.longitude as "lng!", a.rotation
               from media a
               join media_metadata b on a.id = b.media_id and b.deleted_at is null
               where a.deleted_at is null and a.trashed_at is null and a.user_id = $1
                 and a.live_photo_id is null
                 and b.latitude is not null and b.longitude is not null
                 and (not $2 or a.favorited_at is not null)
                 and ($3::int is null or a.media_type = $3)
                 and not exists (
                     select 1 from unnest($4::text[]) p
                     where concat_ws(' ', coalesce(b.original_filename, a.filename), b.camera_make, b.camera_model)
                           not ilike p)
                 and ($5::bool is null
                      or (coalesce(b.subtypes, '{}') && array['screenshot', 'screen_recording']) = $5)
               order by coalesce(b.taken_at, a.created_at) desc nulls last, a.id desc"#,
            user_id,
            filter.favorites,
            filter.media_type,
            &filter.patterns,
            filter.screenshots
        )
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|r| PlacePointDto {
            id: r.id,
            lat: r.lat,
            lng: r.lng,
            rotation: r.rotation,
        })
        .collect();

        Ok(PlacesResponseDto { points })
    }

    /// The user's live items with these ids, as list rows, by id.
    pub async fn rows_by_ids(
        pool: &sqlx::PgPool,
        user_id: i32,
        ids: &[i32],
    ) -> Result<HashMap<i32, MediaListRow>, AppError> {
        Ok(sqlx::query_as!(
            MediaListRow,
            // Nullability can't be inferred through any(), so it's spelled out.
            r#"select a.id as "id!", a.uuid as "uuid!", a.user_id as "user_id!",
                      a.filename as "filename!", a.filepath as "filepath!",
                      a.media_type as "media_type!", a.created_at, a.updated_at, a.deleted_at,
                      a.trashed_at, a.favorited_at, a.rotation as "rotation!", a.live_video_id,
                      a.live_photo_id, a.created_by, a.updated_by,
                      to_jsonb(b) as media_metadata
               from media a
               left join media_metadata b on a.id = b.media_id and b.deleted_at is null
               where a.deleted_at is null and a.trashed_at is null and a.user_id = $1
                 and a.live_photo_id is null
                 and a.id = any($2::int[])"#,
            user_id,
            ids
        )
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|r| (r.id, r))
        .collect())
    }

    /// The user's live media taken on `date`'s day and month in earlier years.
    /// Only the capture date counts: an upload date isn't a memory. On 28
    /// February of a non-leap year, 29 February is included too.
    pub async fn on_this_day(
        pool: &sqlx::PgPool,
        user_id: i32,
        date: NaiveDate,
    ) -> Result<OnThisDayResponseDto, AppError> {
        let leap_day_too = date.month() == 2 && date.day() == 28 && !date.leap_year();

        let picks = sqlx::query!(
            r#"select id as "id!", year as "year!", year_total as "year_total!" from (
                   select a.id,
                          extract(year from b.taken_at_local)::int as year,
                          row_number() over w as rn,
                          count(*) over (partition by extract(year from b.taken_at_local)) as year_total
                   from media a
                   join media_metadata b on a.id = b.media_id and b.deleted_at is null
                   where a.deleted_at is null and a.trashed_at is null and a.user_id = $1
                 and a.live_photo_id is null
                     and b.taken_at_local is not null
                     and extract(year from b.taken_at_local)::int < $2::int
                     and ((extract(month from b.taken_at_local)::int = $3::int
                           and extract(day from b.taken_at_local)::int = $4::int)
                          or ($5 and extract(month from b.taken_at_local) = 2
                                 and extract(day from b.taken_at_local) = 29))
                   window w as (partition by extract(year from b.taken_at_local)
                                order by b.taken_at_local, a.id)
               ) t
               where rn <= $6
               order by year desc, rn"#,
            user_id,
            date.year(),
            date.month() as i32,
            date.day() as i32,
            leap_day_too,
            ON_THIS_DAY_PER_YEAR
        )
        .fetch_all(pool)
        .await?;

        let ids: Vec<i32> = picks.iter().map(|p| p.id).collect();
        let mut rows = Self::rows_by_ids(pool, user_id, &ids).await?;

        let mut years: Vec<OnThisDayYearDto> = Vec::new();
        for pick in picks {
            let Some(row) = rows.remove(&pick.id) else {
                continue; // deleted between the two queries
            };
            match years.last_mut() {
                Some(y) if y.year == pick.year => y.items.push(row),
                _ => years.push(OnThisDayYearDto {
                    year: pick.year,
                    years_ago: date.year() - pick.year,
                    total: pick.year_total,
                    items: vec![row],
                }),
            }
        }

        Ok(OnThisDayResponseDto { years })
    }

    /// The user's media, live or in the trash (so the trash can show thumbnails
    /// and previews). Permanently deleted media is not found.
    pub async fn check_media_access(
        db: impl sqlx::PgExecutor<'_>,
        id: i32,
        user_id: i32,
    ) -> Result<MediaModel, sqlx::Error> {
        let media = sqlx::query_as!(
            MediaModel,
            r#"select * from media where deleted_at is null and id = $1 and user_id = $2"#,
            id,
            user_id
        )
        .fetch_one(db)
        .await?;

        Ok(media)
    }

    /// Turns the user's photo by `by` degrees clockwise (90, -90 or 180);
    /// returns its new rotation, or `None` if there's no such photo.
    pub async fn rotate(
        pool: &sqlx::PgPool,
        id: i32,
        user_id: i32,
        by: i16,
    ) -> Result<Option<i16>, AppError> {
        if !matches!(by, 90 | -90 | 180 | -180 | 270 | -270) {
            return Err(AppError::BadRequest("by must be 90, -90 or 180".into()));
        }
        let rotation = sqlx::query_scalar!(
            r#"update media
               set rotation = ((rotation + $3) % 360 + 360) % 360
               where id = $1 and user_id = $2 and deleted_at is null and media_type = $4
               returning rotation"#,
            id,
            user_id,
            by,
            MediaTypeEnum::Photo as i32
        )
        .fetch_optional(pool)
        .await?;
        Ok(rotation)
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
        db: impl sqlx::PgExecutor<'_>,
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
        .fetch_optional(db)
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

    /// Which of `hashes` the user removed: they have no live copy (any
    /// state of repair), but at least one in the trash or deleted for good.
    pub async fn find_removed_hashes(
        pool: &sqlx::PgPool,
        user_id: i32,
        hashes: &[String],
    ) -> Result<Vec<String>, sqlx::Error> {
        sqlx::query_scalar!(
            r#"select distinct mm.hash as "hash!"
               from media m
               join media_metadata mm on mm.media_id = m.id
               where m.user_id = $1 and mm.hash = any($2)
                 and (m.deleted_at is not null or m.trashed_at is not null)
                 and not exists (
                     select 1 from media l
                     join media_metadata lm on lm.media_id = l.id and lm.deleted_at is null
                     where l.user_id = $1 and l.deleted_at is null and l.trashed_at is null
                       and lm.hash = mm.hash)
               order by 1"#,
            user_id,
            hashes
        )
        .fetch_all(pool)
        .await
    }
}
