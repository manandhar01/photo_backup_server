//! Live Photos: an iPhone still (HEIC/JPEG) and its short clip (MOV) arrive
//! as two uploads, from the phone app or the web page, in either order. Both
//! carry Apple's content identifier: the photo in its Apple MakerNote, the
//! clip in its QuickTime metadata. When the second one arrives they're
//! linked: the photo gets `live_video_id`, the clip `live_photo_id`. Linked
//! clips are hidden from the library and follow their photo to the trash.

use crate::errors::app_error::AppError;
use crate::media::{enums::media_type_enum::MediaTypeEnum, models::MediaModel};

/// The QuickTime metadata key iPhones write in a Live Photo's clip.
pub const QUICKTIME_CONTENT_IDENTIFIER: &str = "com.apple.quicktime.content.identifier";

/// Apple MakerNote tag holding the Live Photo's content identifier.
const MAKERNOTE_CONTENT_IDENTIFIER: u16 = 0x0011;

pub struct LivePhotoService {}

impl LivePhotoService {
    /// The content identifier in an Apple MakerNote (EXIF tag 0x927C of
    /// iPhone photos), or None for any other maker's note.
    ///
    /// Layout: "Apple iOS\0", a 2-byte version, "MM" (big-endian), then an
    /// IFD of 12-byte entries whose value offsets count from the start of
    /// the MakerNote.
    pub fn content_identifier_from_makernote(note: &[u8]) -> Option<String> {
        const HEADER: &[u8] = b"Apple iOS\0";
        if !note.starts_with(HEADER) || note.get(12..14)? != b"MM" {
            return None;
        }
        let u16_at = |at: usize| {
            note.get(at..at + 2)
                .map(|b| u16::from_be_bytes([b[0], b[1]]))
        };
        let u32_at = |at: usize| {
            note.get(at..at + 4)
                .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize)
        };

        let ifd = 14;
        let entries = u16_at(ifd)? as usize;
        for i in 0..entries.min(256) {
            let entry = ifd + 2 + i * 12;
            if u16_at(entry)? != MAKERNOTE_CONTENT_IDENTIFIER {
                continue;
            }
            // Type 2 is ASCII; anything else isn't the identifier we know.
            if u16_at(entry + 2)? != 2 {
                return None;
            }
            let count = u32_at(entry + 4)?;
            let bytes = if count <= 4 {
                note.get(entry + 8..entry + 8 + count)?
            } else {
                let offset = u32_at(entry + 8)?;
                note.get(offset..offset.checked_add(count)?)?
            };
            return Self::clean(&String::from_utf8_lossy(bytes));
        }
        None
    }

    /// Trims the trailing NUL and whitespace; None if nothing usable is left.
    pub fn clean(raw: &str) -> Option<String> {
        let id = raw.trim_matches(|c: char| c == '\0' || c.is_whitespace());
        (!id.is_empty() && id.len() <= 200).then(|| id.to_string())
    }

    /// Links `media` with the other half of its Live Photo, if that has been
    /// uploaded. Returns whether a pair was made.
    pub async fn pair(
        pool: &sqlx::PgPool,
        media: &MediaModel,
        content_identifier: &str,
    ) -> Result<bool, AppError> {
        let (photo_type, video_type) = (MediaTypeEnum::Photo as i32, MediaTypeEnum::Video as i32);
        let is_photo = match media.media_type {
            MediaTypeEnum::Photo => true,
            MediaTypeEnum::Video => false,
            MediaTypeEnum::Unknown => return Ok(false),
        };

        let mut tx = pool.begin().await?;
        // The oldest unlinked match of the other kind.
        let other = sqlx::query_scalar!(
            r#"select m.id from media m
               join media_metadata mm on mm.media_id = m.id and mm.deleted_at is null
               where m.user_id = $1 and m.deleted_at is null and m.id <> $2
                 and m.media_type = $3 and mm.content_identifier = $4
                 and (case when $5 then m.live_photo_id else m.live_video_id end) is null
               order by m.id
               limit 1
               for update of m"#,
            media.user_id,
            media.id,
            if is_photo { video_type } else { photo_type },
            content_identifier,
            is_photo,
        )
        .fetch_optional(&mut *tx)
        .await?;

        let Some(other) = other else {
            return Ok(false);
        };
        let (photo, video) = if is_photo {
            (media.id, other)
        } else {
            (other, media.id)
        };

        sqlx::query!(
            r#"update media set live_video_id = $2, updated_at = now()
               where id = $1 and live_video_id is null"#,
            photo,
            video
        )
        .execute(&mut *tx)
        .await?;
        // The clip takes the photo's trash state, so a clip uploaded after
        // its photo was trashed doesn't sit alone in the library.
        sqlx::query!(
            r#"update media v set live_photo_id = p.id, trashed_at = p.trashed_at, updated_at = now()
               from media p
               where v.id = $2 and p.id = $1 and v.live_photo_id is null"#,
            photo,
            video
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        tracing::info!("Linked Live Photo {photo} with its clip {video}");
        Ok(true)
    }
}

/// An Apple MakerNote with the given entries (tag, ASCII value), for tests.
#[cfg(test)]
pub fn makernote(entries: &[(u16, &str)]) -> Vec<u8> {
    let mut note = b"Apple iOS\0\x00\x01MM".to_vec();
    note.extend((entries.len() as u16).to_be_bytes());
    let data_start = 14 + 2 + entries.len() * 12 + 4;
    let mut data = Vec::new();
    for (tag, value) in entries {
        let mut bytes = value.as_bytes().to_vec();
        bytes.push(0);
        note.extend(tag.to_be_bytes());
        note.extend(2u16.to_be_bytes());
        note.extend((bytes.len() as u32).to_be_bytes());
        if bytes.len() <= 4 {
            bytes.resize(4, 0);
            note.extend(&bytes);
        } else {
            note.extend(((data_start + data.len()) as u32).to_be_bytes());
            data.extend(bytes);
        }
    }
    note.extend([0, 0, 0, 0]);
    note.extend(data);
    note
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_content_identifier() {
        let id = "8D3E8D4D-37A4-4E2A-9F1B-2C9A7B5E1D00";
        let note = makernote(&[(0x0001, "x"), (0x0011, id), (0x0017, "other")]);
        assert_eq!(
            LivePhotoService::content_identifier_from_makernote(&note).as_deref(),
            Some(id)
        );
    }

    #[test]
    fn ignores_other_notes_and_bad_data() {
        let without = makernote(&[(0x0001, "x")]);
        assert_eq!(
            LivePhotoService::content_identifier_from_makernote(&without),
            None
        );
        assert_eq!(
            LivePhotoService::content_identifier_from_makernote(b"Nikon\0\x02\x10\0\0MM\0\x01"),
            None
        );
        // Truncated: the offset points past the end.
        let mut cut = makernote(&[(0x0011, "ABCDEFGH-1234")]);
        cut.truncate(cut.len() - 6);
        assert_eq!(
            LivePhotoService::content_identifier_from_makernote(&cut),
            None
        );
        assert_eq!(
            LivePhotoService::content_identifier_from_makernote(&[]),
            None
        );
    }

    #[test]
    fn cleans_identifiers() {
        assert_eq!(LivePhotoService::clean(" ABC\0").as_deref(), Some("ABC"));
        assert_eq!(LivePhotoService::clean("\0\0"), None);
        assert_eq!(LivePhotoService::clean(&"x".repeat(201)), None);
    }
}
