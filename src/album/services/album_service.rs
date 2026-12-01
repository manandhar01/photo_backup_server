use crate::album::dtos::{AlbumDto, MAX_ALBUM_MEDIA_PER_REQUEST, MAX_ALBUM_NAME_CHARS};
use crate::auth::services::AuthService;
use crate::errors::app_error::AppError;
use crate::media::dtos::AlbumRefDto;

/// Albums belong to one user and hold that user's media. Only media in the
/// library is shown or counted: trashed items reappear when restored, and
/// permanently deleted ones never do.
pub struct AlbumService {}

impl AlbumService {
    /// Trims the name and checks it is 1–100 characters.
    pub fn validate_name(name: &str) -> Result<String, AppError> {
        let name = name.trim();
        let chars = name.chars().count();

        if chars == 0 || chars > MAX_ALBUM_NAME_CHARS {
            return Err(AppError::BadRequest(format!(
                "Album name must be 1 to {MAX_ALBUM_NAME_CHARS} characters"
            )));
        }

        if name.chars().any(char::is_control) {
            return Err(AppError::BadRequest(
                "Album name can't contain control characters".into(),
            ));
        }

        Ok(name.to_string())
    }

    fn validate_media_ids(ids: &[i32]) -> Result<(), AppError> {
        if ids.is_empty() || ids.len() > MAX_ALBUM_MEDIA_PER_REQUEST {
            return Err(AppError::BadRequest(format!(
                "media_ids must have 1 to {MAX_ALBUM_MEDIA_PER_REQUEST} entries"
            )));
        }

        Ok(())
    }

    /// The user's albums, most recently changed first, or just `album_id`.
    async fn query(
        pool: &sqlx::PgPool,
        user_id: i32,
        album_id: Option<i32>,
    ) -> Result<Vec<AlbumDto>, sqlx::Error> {
        sqlx::query_as!(
            AlbumDto,
            r#"select x.id as "id!", x.name as "name!", x.created_at as "created_at!",
                      x.updated_at as "updated_at!", x.item_count as "item_count!",
                      x.cover_media_id, x.cover_chosen as "cover_chosen!",
                      coalesce((select m.rotation from media m where m.id = x.cover_media_id), 0)::int2
                          as "cover_rotation!"
               from (with live as (
                   select am.album_id, am.media_id, am.added_at
                   from album_media am
                   join media m on m.id = am.media_id
                   where m.deleted_at is null and m.trashed_at is null
               )
               select al.id, al.name, al.created_at, al.updated_at,
                      (select count(*) from live where live.album_id = al.id) as item_count,
                      coalesce(
                          (select live.media_id from live
                           where live.album_id = al.id and live.media_id = al.cover_media_id),
                          (select live.media_id from live where live.album_id = al.id
                           order by live.added_at desc, live.media_id desc limit 1)
                      ) as cover_media_id,
                      exists (select 1 from live
                              where live.album_id = al.id
                                and live.media_id = al.cover_media_id) as cover_chosen
               from albums al
               where al.user_id = $1 and ($2::int is null or al.id = $2)
               ) x
               order by x.updated_at desc, x.id desc"#,
            user_id,
            album_id
        )
        .fetch_all(pool)
        .await
    }

    pub async fn list(pool: &sqlx::PgPool, user_id: i32) -> Result<Vec<AlbumDto>, AppError> {
        Ok(Self::query(pool, user_id, None).await?)
    }

    /// The user's album, or 404 (also for someone else's).
    pub async fn get(
        pool: &sqlx::PgPool,
        user_id: i32,
        album_id: i32,
    ) -> Result<AlbumDto, AppError> {
        Self::query(pool, user_id, Some(album_id))
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| AppError::NotFound("Album not found".into()))
    }

    pub async fn create(
        pool: &sqlx::PgPool,
        user_id: i32,
        name: &str,
    ) -> Result<AlbumDto, AppError> {
        let name = Self::validate_name(name)?;
        let actor_id = AuthService::id();

        let id = sqlx::query_scalar!(
            r#"insert into albums (user_id, name, created_by, updated_by)
               values ($1, $2, $3, $3) returning id"#,
            user_id,
            name,
            actor_id
        )
        .fetch_one(pool)
        .await?;

        Self::get(pool, user_id, id).await
    }

    pub async fn rename(
        pool: &sqlx::PgPool,
        user_id: i32,
        album_id: i32,
        name: &str,
    ) -> Result<(), AppError> {
        let name = Self::validate_name(name)?;
        let actor_id = AuthService::id();

        let result = sqlx::query!(
            r#"update albums set name = $3, updated_at = now(), updated_by = $4
               where id = $1 and user_id = $2"#,
            album_id,
            user_id,
            name,
            actor_id
        )
        .execute(pool)
        .await?;

        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("Album not found".into()));
        }

        Ok(())
    }

    /// Sets the cover to an item in the album, or back to automatic (`None`).
    pub async fn set_cover(
        pool: &sqlx::PgPool,
        user_id: i32,
        album_id: i32,
        media_id: Option<i32>,
    ) -> Result<(), AppError> {
        // Checked first so an unknown album is 404 rather than 400.
        Self::get(pool, user_id, album_id).await?;
        let actor_id = AuthService::id();

        let result = sqlx::query!(
            r#"update albums set cover_media_id = $3, updated_by = $4
               where id = $1 and user_id = $2
                 and ($3::int is null or exists (
                     select 1 from album_media am join media m on m.id = am.media_id
                     where am.album_id = $1 and am.media_id = $3
                       and m.deleted_at is null and m.trashed_at is null))"#,
            album_id,
            user_id,
            media_id,
            actor_id
        )
        .execute(pool)
        .await?;

        if result.rows_affected() == 0 {
            return Err(AppError::BadRequest(
                "The cover must be a photo or video in this album".into(),
            ));
        }

        Ok(())
    }

    /// Deletes the album. Its media stays in the library.
    pub async fn delete(pool: &sqlx::PgPool, user_id: i32, album_id: i32) -> Result<(), AppError> {
        let result = sqlx::query!(
            r#"delete from albums where id = $1 and user_id = $2"#,
            album_id,
            user_id
        )
        .execute(pool)
        .await?;

        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("Album not found".into()));
        }

        Ok(())
    }

    /// Adds the user's library media to the album; other ids (someone else's,
    /// trashed, deleted, unknown) and items already in it are skipped.
    /// Returns how many were added.
    pub async fn add_media(
        pool: &sqlx::PgPool,
        user_id: i32,
        album_id: i32,
        media_ids: &[i32],
    ) -> Result<u64, AppError> {
        Self::validate_media_ids(media_ids)?;
        Self::get(pool, user_id, album_id).await?;
        let actor_id = AuthService::id();

        let mut tx = pool.begin().await?;

        let added = sqlx::query!(
            r#"insert into album_media (album_id, media_id)
               select $1, m.id from media m
               where m.id = any($2) and m.user_id = $3
                 and m.deleted_at is null and m.trashed_at is null
               on conflict do nothing"#,
            album_id,
            media_ids,
            user_id
        )
        .execute(&mut *tx)
        .await?
        .rows_affected();

        if added > 0 {
            sqlx::query!(
                r#"update albums set updated_at = now(), updated_by = $2 where id = $1"#,
                album_id,
                actor_id
            )
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;

        Ok(added)
    }

    /// Takes media out of the album (not out of the library). Returns how many.
    pub async fn remove_media(
        pool: &sqlx::PgPool,
        user_id: i32,
        album_id: i32,
        media_ids: &[i32],
    ) -> Result<u64, AppError> {
        Self::validate_media_ids(media_ids)?;
        Self::get(pool, user_id, album_id).await?;
        let actor_id = AuthService::id();

        let mut tx = pool.begin().await?;

        let removed = sqlx::query!(
            r#"delete from album_media where album_id = $1 and media_id = any($2)"#,
            album_id,
            media_ids
        )
        .execute(&mut *tx)
        .await?
        .rows_affected();

        if removed > 0 {
            sqlx::query!(
                r#"update albums set updated_at = now(), updated_by = $2 where id = $1"#,
                album_id,
                actor_id
            )
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;

        Ok(removed)
    }

    /// The user's albums that contain `media_id`, by name.
    pub async fn albums_for_media(
        pool: &sqlx::PgPool,
        user_id: i32,
        media_id: i32,
    ) -> Result<Vec<AlbumRefDto>, sqlx::Error> {
        sqlx::query_as!(
            AlbumRefDto,
            r#"select al.id, al.name from albums al
               join album_media am on am.album_id = al.id
               where am.media_id = $1 and al.user_id = $2
               order by lower(al.name), al.id"#,
            media_id,
            user_id
        )
        .fetch_all(pool)
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn album_names_are_trimmed_and_bounded() {
        assert_eq!(
            AlbumService::validate_name("  Holiday  ").unwrap(),
            "Holiday"
        );
        assert!(AlbumService::validate_name("   ").is_err());
        assert!(AlbumService::validate_name(&"é".repeat(100)).is_ok());
        assert!(AlbumService::validate_name(&"é".repeat(101)).is_err());
        assert!(AlbumService::validate_name("a\nb").is_err());
    }
}
