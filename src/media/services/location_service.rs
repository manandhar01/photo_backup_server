use crate::media::services::VideoService;
use std::io;
use std::{fs::File, io::BufReader, path::Path};

use exif::{Exif, In, Tag, Value};

use crate::errors::app_error::AppError;
use crate::media::enums::media_type_enum::MediaTypeEnum;
use crate::storage::services::{Folder, FolderService};

/// Where a photo or video was taken, in decimal degrees.
pub type Location = (f64, f64);

/// Video format tags that may hold an ISO 6709 location: iPhones write the
/// Apple key, Android and ffmpeg write `location`.
const VIDEO_LOCATION_TAGS: [&str; 3] = [
    "com.apple.quicktime.location.ISO6709",
    "location",
    "location-eng",
];

pub struct LocationService {}

impl LocationService {
    /// A real position: in range, and not 0,0 (what some cameras write
    /// when they have no fix).
    fn valid(lat: f64, lon: f64) -> Option<Location> {
        let in_range = (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon);
        (in_range && lat.is_finite() && lon.is_finite() && (lat, lon) != (0.0, 0.0))
            .then_some((lat, lon))
    }

    /// GPSLatitude/GPSLongitude (degrees, minutes, seconds) with their
    /// N/S and E/W references.
    pub fn from_exif(exif: &Exif) -> Option<Location> {
        let coordinate = |value_tag: Tag, ref_tag: Tag, negative: u8| -> Option<f64> {
            let field = exif.get_field(value_tag, In::PRIMARY)?;
            let Value::Rational(parts) = &field.value else {
                return None;
            };
            let mut degrees = 0.0;
            for (part, scale) in parts.iter().zip([1.0, 60.0, 3600.0]) {
                if part.denom == 0 {
                    return None;
                }
                degrees += part.to_f64() / scale;
            }
            let sign = match exif.get_field(ref_tag, In::PRIMARY).map(|f| &f.value) {
                Some(Value::Ascii(v)) if v.first().and_then(|s| s.first()) == Some(&negative) => {
                    -1.0
                }
                _ => 1.0,
            };
            Some(sign * degrees)
        };

        let lat = coordinate(Tag::GPSLatitude, Tag::GPSLatitudeRef, b'S')?;
        let lon = coordinate(Tag::GPSLongitude, Tag::GPSLongitudeRef, b'W')?;
        Self::valid(lat, lon)
    }

    /// An ISO 6709 point such as `+27.7172+085.3240+1300.000/` (latitude,
    /// longitude, optional altitude, in decimal degrees).
    pub fn from_iso6709(text: &str) -> Option<Location> {
        let text = text.trim().trim_end_matches('/');
        let starts: Vec<usize> = text
            .char_indices()
            .filter(|&(_, c)| c == '+' || c == '-')
            .map(|(i, _)| i)
            .collect();
        if starts.len() < 2 || starts[0] != 0 {
            return None;
        }
        let end = starts.get(2).copied().unwrap_or(text.len());
        let lat: f64 = text[starts[0]..starts[1]].parse().ok()?;
        let lon: f64 = text[starts[1]..end].parse().ok()?;
        Self::valid(lat, lon)
    }

    /// The location in a video's format tags, if any.
    pub fn from_video_tags(
        tags: &std::collections::HashMap<String, serde_json::Value>,
    ) -> Option<Location> {
        VIDEO_LOCATION_TAGS
            .iter()
            .filter_map(|key| tags.get(*key)?.as_str())
            .find_map(Self::from_iso6709)
    }

    /// Reads a stored file's location. An error if it was cut off by the server stopping.
    pub async fn read_file(
        path: &Path,
        media_type: &MediaTypeEnum,
    ) -> io::Result<Option<Location>> {
        Ok(match media_type {
            MediaTypeEnum::Photo => {
                let path = path.to_path_buf();
                tokio::task::spawn_blocking(move || {
                    let mut reader = BufReader::new(File::open(path).ok()?);
                    let exif = exif::Reader::new().read_from_container(&mut reader).ok()?;
                    Self::from_exif(&exif)
                })
                .await?
            }
            MediaTypeEnum::Video => VideoService::probe(path)
                .await?
                .and_then(|probe| Self::from_video_tags(&probe.format.tags?.extra)),
            MediaTypeEnum::Unknown => None,
        })
    }

    /// Reads locations for media stored before they were read at upload. Rows already checked
    /// are skipped, so it is cheap to run on every start.
    ///
    /// Returns how many items were checked.
    pub async fn backfill(pool: &sqlx::PgPool, upload_dir: &Path) -> Result<usize, AppError> {
        let pending = sqlx::query!(
            r#"select b.id, a.filepath, a.media_type
               from media a
               join media_metadata b on a.id = b.media_id and b.deleted_at is null
               where a.deleted_at is null and b.location_checked_at is null
               order by a.id"#
        )
        .fetch_all(pool)
        .await?;

        if pending.is_empty() {
            return Ok(0);
        }
        let disk = FolderService::check(pool, Folder::Uploads, upload_dir).await?;
        let mut checked = 0;
        for row in pending {
            let media_type = MediaTypeEnum::from(row.media_type);
            let location = Self::read_file(Path::new(&row.filepath), &media_type).await?;
            // Nothing found on a missing disk says nothing about the photo.
            disk.check().await?;

            sqlx::query!(
                r#"update media_metadata
                   set latitude = $2, longitude = $3, location_checked_at = now()
                   where id = $1"#,
                row.id,
                location.map(|l| l.0),
                location.map(|l| l.1)
            )
            .execute(pool)
            .await?;
            checked += 1;
        }

        Ok(checked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_iso6709() {
        assert_eq!(
            LocationService::from_iso6709("+27.7172+085.3240+1300.000/"),
            Some((27.7172, 85.324))
        );
        assert_eq!(
            LocationService::from_iso6709("-33.8568+151.2153/"),
            Some((-33.8568, 151.2153))
        );
        assert_eq!(
            LocationService::from_iso6709("+40.6892-074.0445"),
            Some((40.6892, -74.0445))
        );
        for bad in [
            "",
            "garbage",
            "+27.7",
            "27.7+85.3",
            "+95.0+010.0/",
            "+0.0+0.0/",
        ] {
            assert_eq!(LocationService::from_iso6709(bad), None, "{bad}");
        }
    }
}
