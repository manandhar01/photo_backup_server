//! Details only the phone's library knows: when it was taken (for files
//! without a date of their own), what kind of photo it is, and whether it
//! is a favourite.

use std::sync::LazyLock;

use chrono::DateTime;
use regex::Regex;

use crate::errors::app_error::AppError;
use crate::media::dtos::{DeviceDetailsItemDto, MAX_DEVICE_DETAILS_PER_REQUEST};

/// The kinds of photo and video that are stored; anything else is dropped.
pub const SUBTYPES: [&str; 10] = [
    "screenshot",
    "screen_recording",
    "panorama",
    "hdr",
    "portrait",
    "slow_mo",
    "timelapse",
    "cinematic",
    "spatial",
    "live",
];

pub struct DeviceDetailsService;

impl DeviceDetailsService {
    /// Known kinds only, each once, in a stable order.
    pub fn clean_subtypes(given: &[String]) -> Vec<String> {
        SUBTYPES
            .iter()
            .filter(|known| given.iter().any(|g| g == *known))
            .map(|s| s.to_string())
            .collect()
    }

    /// Kinds that can be told from the file alone, for uploads from the web
    /// and from Android (whose library doesn't say). Keep in step with the
    /// update in the media_subtypes migration.
    pub fn guess_subtypes(
        filename: &str,
        mime_type: &str,
        camera_make: Option<&str>,
    ) -> Vec<String> {
        static RECORDING: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)^(screen[ _-]?recording|screenrecorder|rpreplay)").unwrap()
        });
        static SHOT: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"(?i)^(screen[ _-]?shot)").unwrap());

        if RECORDING.is_match(filename) {
            vec!["screen_recording".into()]
        } else if SHOT.is_match(filename) || (mime_type == "image/png" && camera_make.is_none()) {
            vec!["screenshot".into()]
        } else {
            vec![]
        }
    }

    /// Stores the phone's details for the caller's media; ids that aren't
    /// theirs are skipped. Returns how many items were updated and whether
    /// any capture date needs working out again.
    pub async fn apply(
        pool: &sqlx::PgPool,
        user_id: i32,
        items: &[DeviceDetailsItemDto],
    ) -> Result<(usize, bool), AppError> {
        if items.len() > MAX_DEVICE_DETAILS_PER_REQUEST {
            return Err(AppError::BadRequest(format!(
                "At most {MAX_DEVICE_DETAILS_PER_REQUEST} items per request"
            )));
        }

        let mut updated = 0;
        let mut requeued = false;
        let mut tx = pool.begin().await?;
        for item in items {
            let taken_at = item.taken_at.and_then(DateTime::from_timestamp_millis);
            let subtypes = Self::clean_subtypes(&item.subtypes);
            let row = sqlx::query_scalar!(
                r#"with target as (
                       select b.id, a.id as media_id, b.phone_details_at is null as first
                       from media a
                       join media_metadata b on a.id = b.media_id and b.deleted_at is null
                       where a.id = $1 and a.user_id = $2 and a.deleted_at is null
                   ), favorite as (
                       -- Only the first time: afterwards the server's choice stands.
                       update media set favorited_at = now()
                       where id = (select media_id from target where first)
                         and $5 and favorited_at is null
                   )
                   update media_metadata b
                   set phone_taken_at = coalesce($3, b.phone_taken_at),
                       subtypes = array(select distinct s from unnest(b.subtypes || $4::text[]) s order by s),
                       phone_details_at = coalesce(b.phone_details_at, now()),
                       -- A new phone date can only beat dates other than the
                       -- photo's own date with its time zone.
                       dates_checked_at = case
                           when $3::timestamptz is not null
                                and $3 is distinct from b.phone_taken_at
                                and b.taken_at_source is distinct from 'exif'
                           then null else b.dates_checked_at end,
                       updated_at = now()
                   from target
                   where b.id = target.id
                   returning b.dates_checked_at is null as "requeued!""#,
                item.media_id,
                user_id,
                taken_at,
                &subtypes,
                item.favorite.unwrap_or(false)
            )
            .fetch_optional(&mut *tx)
            .await?;

            if let Some(again) = row {
                updated += 1;
                requeued |= again;
            }
        }
        tx.commit().await?;
        Ok((updated, requeued))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_subtypes() {
        let given = ["slow_mo", "nonsense", "screenshot", "slow_mo"].map(String::from);
        assert_eq!(
            DeviceDetailsService::clean_subtypes(&given),
            ["screenshot", "slow_mo"]
        );
    }

    #[test]
    fn guesses_screen_captures() {
        let guess = |name, mime, make| DeviceDetailsService::guess_subtypes(name, mime, make);
        assert_eq!(
            guess("Screenshot_20231201-143005.png", "image/png", None),
            ["screenshot"]
        );
        assert_eq!(
            guess(
                "Screen Shot 2023-12-01 at 2.30.05 PM.png",
                "image/png",
                None
            ),
            ["screenshot"]
        );
        assert_eq!(guess("IMG_0005.PNG", "image/png", None), ["screenshot"]);
        assert_eq!(
            guess("Screen_Recording_20231201.mp4", "video/mp4", None),
            ["screen_recording"]
        );
        assert_eq!(
            guess("RPReplay_Final1701441005.mp4", "video/mp4", None),
            ["screen_recording"]
        );
        assert!(guess("IMG_0005.HEIC", "image/heif", Some("Apple")).is_empty());
        assert!(guess("export.png", "image/png", Some("Canon")).is_empty());
    }
}
