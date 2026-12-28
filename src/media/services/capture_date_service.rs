//! Works out when a photo or video was taken from every clue available:
//! the file's own tags, the phone's library, the filename and the browser.

use crate::app::AppState;
use std::sync::{Arc, LazyLock};
use std::time::Duration as StdDuration;

use chrono::{
    DateTime, Datelike, Duration, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc,
};
use chrono_tz::Tz;
use regex::Regex;
use tokio::sync::Notify;

use crate::errors::app_error::AppError;
use crate::media::{
    enums::media_type_enum::MediaTypeEnum,
    models::MediaMetadataModel,
    services::{PhotoService, VideoService},
};

/// Where a capture date came from, best first. Stored as `taken_at_source`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DateSource {
    /// The photo's own date with its time zone.
    Exif,
    /// The photo's own clock time, without a zone; the moment is worked out
    /// from the phone's record or the default time zone.
    ExifLocal,
    /// The video's own date.
    Video,
    /// The phone library's record of when it was taken.
    Phone,
    /// A date in the filename, e.g. `IMG_20231201_143005.jpg`.
    Filename,
    /// The file's last-modified time, as the browser reported it.
    Browser,
}

impl DateSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exif => "exif",
            Self::ExifLocal => "exif_local",
            Self::Video => "video",
            Self::Phone => "phone",
            Self::Filename => "filename",
            Self::Browser => "browser",
        }
    }
}

/// Date clues read from the file itself.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct FileDates {
    /// The camera's clock time: DateTimeOriginal, else DateTimeDigitized,
    /// else DateTime (which is really "last edited").
    pub exif_local: Option<NaiveDateTime>,
    /// The time zone recorded with `exif_local` (OffsetTimeOriginal etc.).
    pub exif_offset: Option<FixedOffset>,
    /// iPhone videos: `com.apple.quicktime.creationdate`, local time with its zone.
    pub video_local: Option<DateTime<FixedOffset>>,
    /// The video container's `creation_time`, in UTC.
    pub video_utc: Option<DateTime<Utc>>,
}

/// Everything known about one item.
#[derive(Debug, Default, Clone)]
pub struct DateClues<'a> {
    pub file: FileDates,
    pub filename: &'a str,
    pub phone: Option<DateTime<Utc>>,
    pub browser: Option<DateTime<Utc>>,
}

/// When something was taken: the moment (for sorting) and the clock time
/// where it was taken (for showing and grouping by day).
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureDate {
    pub at: DateTime<Utc>,
    pub local: NaiveDateTime,
    pub source: DateSource,
}

/// Wakes the date worker when phone details may change a date.
#[derive(Debug, Clone, Default)]
pub struct DateQueue(Arc<Notify>);

impl DateQueue {
    pub fn wake(&self) {
        // Stores a permit if the worker is busy, so nothing is missed.
        self.0.notify_one();
    }
}

/// How often the worker looks again without being woken, e.g. for files
/// that were missing because the disk wasn't mounted.
const IDLE_RECHECK: StdDuration = StdDuration::from_secs(60 * 60);

pub struct CaptureDateService;

impl CaptureDateService {
    /// The best capture date from `clues`, or `None` if nothing believable
    /// was found (the upload time is used then). Times without a zone are
    /// read in `tz`.
    pub fn resolve(clues: &DateClues, tz: Tz, now: DateTime<Utc>) -> Option<CaptureDate> {
        // Cameras with a reset clock write 1970 or 2000-01-01 00:00; the
        // first is caught here, the second can't be told from a real date.
        let plausible = |at: &DateTime<Utc>| at.year() >= 1971 && *at <= now + Duration::days(1);
        let in_zone = |local: NaiveDateTime| local_to_utc(local, tz);
        let from_moment = |at: DateTime<Utc>, source| CaptureDate {
            at,
            local: at.with_timezone(&tz).naive_local(),
            source,
        };
        let file = &clues.file;

        if let Some(local) = file.exif_local {
            let found = match file.exif_offset {
                Some(offset) => offset
                    .from_local_datetime(&local)
                    .single()
                    .map(|at| (at.with_timezone(&Utc), DateSource::Exif)),
                None => clues
                    .phone
                    .and_then(|phone| moment_from_matching_clock(local, phone))
                    .or_else(|| in_zone(local))
                    .map(|at| (at, DateSource::ExifLocal)),
            };
            if let Some((at, source)) = found.filter(|(at, _)| plausible(at)) {
                return Some(CaptureDate { at, local, source });
            }
        }

        if let Some(video) = file.video_local {
            let at = video.with_timezone(&Utc);
            if plausible(&at) {
                return Some(CaptureDate {
                    at,
                    local: video.naive_local(),
                    source: DateSource::Video,
                });
            }
        }

        // The phone's record beats a video's UTC time: some Android phones
        // write local time there and label it UTC.
        if let Some(at) = clues.phone.filter(plausible) {
            return Some(from_moment(at, DateSource::Phone));
        }

        if let Some(at) = file.video_utc.filter(plausible) {
            return Some(from_moment(at, DateSource::Video));
        }

        if let Some(local) = Self::filename_date(clues.filename)
            && let Some(at) = in_zone(local).filter(plausible)
        {
            return Some(CaptureDate {
                at,
                local,
                source: DateSource::Filename,
            });
        }

        clues
            .browser
            .filter(plausible)
            .map(|at| from_moment(at, DateSource::Browser))
    }

    /// Works out `metadata`'s capture date from the file's own `dates` plus
    /// the filename, phone and browser dates already on it.
    pub fn apply(metadata: &mut MediaMetadataModel, dates: FileDates, tz: Tz) {
        let clues = DateClues {
            file: dates,
            filename: metadata.original_filename.as_deref().unwrap_or_default(),
            phone: metadata.phone_taken_at,
            browser: metadata.file_modified_at,
        };
        let found = Self::resolve(&clues, tz, Utc::now());
        metadata.taken_at = found.as_ref().map(|d| d.at);
        metadata.taken_at_local = found.as_ref().map(|d| d.local);
        metadata.taken_at_source = found.map(|d| d.source.as_str().to_string());
    }

    /// Works dates out again for media whose `dates_checked_at` is null: media stored before
    /// dates were read this way, and media whose phone details changed (`AppState::dates` wakes
    /// it). Never ends, except with an error.
    pub async fn keep_up(state: Arc<AppState>) -> Result<(), AppError> {
        loop {
            let n = Self::run_pending(&state.db, state.timezone).await?;
            if n > 0 {
                tracing::info!("Worked out capture dates for {n} item(s)");
            }
            let _ = tokio::time::timeout(IDLE_RECHECK, state.dates.0.notified()).await;
        }
    }

    /// Re-reads each pending file and stores its date. Files that are
    /// missing are left pending (the disk may not be mounted yet), so a
    /// date is never worked out without the file's own tags. A date already
    /// known is never replaced by none: if nothing in the file or its clues
    /// gives one, the old date stays. Returns how many were updated.
    pub async fn run_pending(pool: &sqlx::PgPool, tz: chrono_tz::Tz) -> Result<usize, AppError> {
        let mut updated = 0;
        let mut after = 0;
        // One row per query, so media added or deleted meanwhile is seen.
        while let Some(row) = sqlx::query!(
            r#"select b.id, a.filepath, a.media_type, b.original_filename,
                      b.phone_taken_at, b.file_modified_at
               from media a
               join media_metadata b on a.id = b.media_id and b.deleted_at is null
               where a.deleted_at is null and b.dates_checked_at is null and b.id > $1
               order by b.id
               limit 1"#,
            after
        )
        .fetch_optional(pool)
        .await?
        {
            after = row.id;
            let path = row.filepath;
            let media_type = MediaTypeEnum::from(row.media_type);
            let mut metadata = MediaMetadataModel {
                original_filename: row.original_filename,
                phone_taken_at: row.phone_taken_at,
                file_modified_at: row.file_modified_at,
                ..Default::default()
            };

            let probe = if media_type == MediaTypeEnum::Video
                && tokio::fs::try_exists(&path).await.unwrap_or(false)
            {
                VideoService::probe(std::path::Path::new(&path)).await?
            } else {
                None
            };

            let read = tokio::task::spawn_blocking(move || {
                if !std::path::Path::new(&path).is_file() {
                    return None;
                }
                let dates = match media_type {
                    MediaTypeEnum::Photo => PhotoService::extract_photo_metadata(
                        &path,
                        &format!("media_metadata {}", row.id),
                        &mut metadata,
                    ),
                    MediaTypeEnum::Video | MediaTypeEnum::Unknown => probe
                        .map_or_else(FileDates::default, |probe| {
                            VideoService::extract_video_metadata(probe, &mut metadata)
                        }),
                };
                Self::apply(&mut metadata, dates, tz);
                Some(metadata)
            })
            .await
            .map_err(|_| AppError::internal())?;

            let Some(m) = read else { continue };
            // Found nothing: keep whatever date it already had.
            let keep = m.taken_at.is_none();
            sqlx::query!(
                r#"update media_metadata
                   set taken_at = case when $8 then taken_at else $2 end,
                       taken_at_local = case when $8 then taken_at_local else $3 end,
                       taken_at_source = case when $8 then taken_at_source else $4 end,
                       iso = coalesce($5, iso), exposure_time = coalesce($6, exposure_time),
                       lens_model = coalesce($7, lens_model),
                       dates_checked_at = now(), updated_at = now()
                   where id = $1"#,
                row.id,
                m.taken_at,
                m.taken_at_local,
                m.taken_at_source,
                m.iso,
                m.exposure_time,
                m.lens_model,
                keep
            )
            .execute(pool)
            .await?;
            updated += 1;
        }
        Ok(updated)
    }

    /// The date and time in names like `IMG_20231201_143005.jpg`,
    /// `PXL_20231201_143005123.jpg`, `Screenshot_2023-12-01-14-30-05.png`,
    /// `Screen Shot 2023-12-01 at 2.30.05 PM.png`,
    /// `WhatsApp Image 2023-12-01 at 14.30.05.jpeg`; or just the date in
    /// names like `IMG-20231201-WA0001.jpg` (taken as midnight).
    pub fn filename_date(name: &str) -> Option<NaiveDateTime> {
        static DATE_TIME: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r"(?:^|\D)((?:19|20)\d{2})[-_.]?(\d{2})[-_.]?(\d{2})(?:[ _T.-]|\s+at\s+)(\d{1,2})[-_.:h]?(\d{2})[-_.:m]?(\d{2})(?:\s*([AaPp])[Mm])?",
            )
            .unwrap()
        });
        static DATE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?:^|\D)((?:19|20)\d{2})-?(\d{2})-?(\d{2})(?:\D|$)").unwrap()
        });

        let num = |c: &regex::Captures, i: usize| c.get(i)?.as_str().parse::<u32>().ok();

        if let Some(c) = DATE_TIME.captures(name) {
            let date = NaiveDate::from_ymd_opt(num(&c, 1)? as i32, num(&c, 2)?, num(&c, 3)?);
            let mut hour = num(&c, 4)?;
            if let Some(am_pm) = c.get(7) {
                let pm = am_pm.as_str().eq_ignore_ascii_case("p");
                hour = match (hour, pm) {
                    (1..=11, true) => hour + 12,
                    (12, false) => 0,
                    (1..=12, _) => hour,
                    _ => return None, // e.g. "13.00.00 PM"
                };
            }
            let time = NaiveTime::from_hms_opt(hour, num(&c, 5)?, num(&c, 6)?);
            if let (Some(date), Some(time)) = (date, time) {
                return Some(date.and_time(time));
            }
        }

        let c = DATE.captures(name)?;
        NaiveDate::from_ymd_opt(num(&c, 1)? as i32, num(&c, 2)?, num(&c, 3)?)
            .map(|d| d.and_time(NaiveTime::MIN))
    }
}

/// A clock time in `tz` as a moment. In a daylight-saving gap the time
/// doesn't exist, so the hour after it is used.
fn local_to_utc(local: NaiveDateTime, tz: Tz) -> Option<DateTime<Utc>> {
    tz.from_local_datetime(&local)
        .earliest()
        .or_else(|| {
            tz.from_local_datetime(&(local + Duration::hours(1)))
                .earliest()
        })
        .map(|at| at.with_timezone(&Utc))
}

/// If `phone` is the same moment as the camera clock `local` seen from some
/// time zone (a whole number of quarter hours away, within a couple of
/// minutes), returns that moment.
fn moment_from_matching_clock(local: NaiveDateTime, phone: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let diff = (local - phone.naive_utc()).num_seconds();
    let offset = (diff as f64 / 900.0).round() as i64 * 900;
    if (diff - offset).abs() > 120 || offset.abs() > 14 * 3600 {
        return None;
    }
    Some(Utc.from_utc_datetime(&(local - Duration::seconds(offset))))
}

#[cfg(test)]
mod tests {
    use super::*;

    const KTM: Tz = chrono_tz::Asia::Kathmandu;

    fn local(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").unwrap()
    }

    fn utc(s: &str) -> DateTime<Utc> {
        Utc.from_utc_datetime(&local(s))
    }

    fn now() -> DateTime<Utc> {
        utc("2026-12-01 12:00:00")
    }

    fn resolve(clues: DateClues) -> Option<(String, String, &'static str)> {
        CaptureDateService::resolve(&clues, KTM, now()).map(|d| {
            (
                d.at.format("%Y-%m-%d %H:%M:%S").to_string(),
                d.local.format("%Y-%m-%d %H:%M:%S").to_string(),
                d.source.as_str(),
            )
        })
    }

    fn expect(
        at: &str,
        local: &str,
        source: &'static str,
    ) -> Option<(String, String, &'static str)> {
        Some((at.into(), local.into(), source))
    }

    #[test]
    fn photo_with_its_time_zone() {
        let clues = DateClues {
            file: FileDates {
                exif_local: Some(local("2024-08-17 19:05:00")),
                exif_offset: FixedOffset::east_opt(2 * 3600),
                ..Default::default()
            },
            // Ignored: the file's own date wins.
            phone: Some(utc("2024-08-17 10:00:00")),
            ..Default::default()
        };
        assert_eq!(
            resolve(clues),
            expect("2024-08-17 17:05:00", "2024-08-17 19:05:00", "exif")
        );
    }

    #[test]
    fn photo_without_zone_takes_it_from_the_phone() {
        // Taken in Bangkok (UTC+7); the phone's record is a few seconds off.
        let clues = DateClues {
            file: FileDates {
                exif_local: Some(local("2024-03-01 20:00:00")),
                ..Default::default()
            },
            phone: Some(utc("2024-03-01 13:00:03")),
            ..Default::default()
        };
        assert_eq!(
            resolve(clues),
            expect("2024-03-01 13:00:00", "2024-03-01 20:00:00", "exif_local")
        );
    }

    #[test]
    fn photo_without_zone_or_phone_uses_the_default_zone() {
        let clues = DateClues {
            file: FileDates {
                exif_local: Some(local("2024-03-01 06:00:00")),
                ..Default::default()
            },
            // Doesn't line up with the camera clock, so it isn't trusted for the zone.
            phone: Some(utc("2024-03-05 09:17:41")),
            ..Default::default()
        };
        assert_eq!(
            resolve(clues),
            expect("2024-03-01 00:15:00", "2024-03-01 06:00:00", "exif_local")
        );
    }

    #[test]
    fn iphone_video_keeps_its_local_time() {
        let clues = DateClues {
            file: FileDates {
                video_local: DateTime::parse_from_rfc3339("2024-01-02T05:00:00+05:45").ok(),
                video_utc: Some(utc("2024-01-01 23:15:00")),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            resolve(clues),
            expect("2024-01-01 23:15:00", "2024-01-02 05:00:00", "video")
        );
    }

    #[test]
    fn video_in_utc_is_shown_in_the_default_zone() {
        // 23:15 UTC is 05:00 the next day in Kathmandu.
        let clues = DateClues {
            file: FileDates {
                video_utc: Some(utc("2024-01-01 23:15:00")),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            resolve(clues),
            expect("2024-01-01 23:15:00", "2024-01-02 05:00:00", "video")
        );
    }

    #[test]
    fn phone_beats_video_utc_and_filename() {
        let clues = DateClues {
            file: FileDates {
                video_utc: Some(utc("2024-01-01 05:00:00")),
                ..Default::default()
            },
            filename: "VID_20230101_000000.mp4",
            phone: Some(utc("2023-12-31 23:15:00")),
            ..Default::default()
        };
        assert_eq!(
            resolve(clues),
            expect("2023-12-31 23:15:00", "2024-01-01 05:00:00", "phone")
        );
    }

    #[test]
    fn filename_then_browser() {
        let named = DateClues {
            filename: "Screenshot_20231201-143005.png",
            browser: Some(utc("2026-11-30 10:00:00")),
            ..Default::default()
        };
        assert_eq!(
            resolve(named),
            expect("2023-12-01 08:45:05", "2023-12-01 14:30:05", "filename")
        );

        let unnamed = DateClues {
            filename: "cat.png",
            browser: Some(utc("2022-05-05 10:00:00")),
            ..Default::default()
        };
        assert_eq!(
            resolve(unnamed),
            expect("2022-05-05 10:00:00", "2022-05-05 15:45:00", "browser")
        );

        assert_eq!(resolve(DateClues::default()), None);
    }

    #[test]
    fn impossible_dates_are_skipped() {
        let clues = DateClues {
            file: FileDates {
                // A reset camera clock and a date in the future.
                exif_local: Some(local("1970-01-01 00:00:00")),
                video_utc: Some(utc("2031-01-01 00:00:00")),
                ..Default::default()
            },
            filename: "IMG_20240505_101010.jpg",
            ..Default::default()
        };
        assert_eq!(
            resolve(clues),
            expect("2024-05-05 04:25:10", "2024-05-05 10:10:10", "filename")
        );
    }

    #[test]
    fn filename_dates() {
        let cases = [
            ("IMG_20231201_143005.jpg", Some("2023-12-01 14:30:05")),
            ("VID_20231201_143005.mp4", Some("2023-12-01 14:30:05")),
            ("PXL_20231201_143005123.jpg", Some("2023-12-01 14:30:05")),
            ("20231201_143005.jpg", Some("2023-12-01 14:30:05")),
            (
                "Screenshot_20231201-143005.png",
                Some("2023-12-01 14:30:05"),
            ),
            (
                "Screenshot_2023-12-01-14-30-05-123_com.app.png",
                Some("2023-12-01 14:30:05"),
            ),
            (
                "Screenshot 2023-12-01 at 14.30.05.png",
                Some("2023-12-01 14:30:05"),
            ),
            (
                "Screen Shot 2023-12-01 at 2.30.05 PM.png",
                Some("2023-12-01 14:30:05"),
            ),
            (
                "Screen Shot 2023-12-01 at 12.10.00\u{202f}AM.png",
                Some("2023-12-01 00:10:00"),
            ),
            (
                "WhatsApp Image 2023-12-01 at 14.30.05.jpeg",
                Some("2023-12-01 14:30:05"),
            ),
            ("IMG-20231201-WA0001.jpg", Some("2023-12-01 00:00:00")),
            ("IMG_1234.JPG", None),
            ("DSC_20231301_101010.jpg", None),
            ("1700000000.jpg", None),
            ("photo.jpg", None),
        ];
        for (name, want) in cases {
            let got = CaptureDateService::filename_date(name)
                .map(|d| d.format("%Y-%m-%d %H:%M:%S").to_string());
            assert_eq!(got.as_deref(), want, "{name}");
        }
    }

    #[test]
    fn clock_matching() {
        let l = local("2024-03-01 20:00:00");
        assert_eq!(
            moment_from_matching_clock(l, utc("2024-03-01 14:15:00")),
            Some(utc("2024-03-01 14:15:00"))
        );
        assert_eq!(
            moment_from_matching_clock(l, utc("2024-03-01 14:22:00")),
            None
        );
        assert_eq!(
            moment_from_matching_clock(l, utc("2024-02-28 14:15:00")),
            None
        );
    }
}
