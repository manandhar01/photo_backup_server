use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};

/// Most media ids accepted in one add/remove request.
pub const MAX_ALBUM_MEDIA_PER_REQUEST: usize = 500;

/// Longest album name, in characters.
pub const MAX_ALBUM_NAME_CHARS: usize = 100;

#[derive(Debug, Serialize)]
pub struct AlbumDto {
    pub id: i32,
    pub name: String,
    /// Items in the library (trashed items are not counted).
    pub item_count: i64,
    /// The chosen cover, or the most recently added item; null when empty.
    pub cover_media_id: Option<i32>,
    /// Whether `cover_media_id` was chosen rather than picked automatically.
    pub cover_chosen: bool,
    /// The cover's rotation, for its thumbnail URL.
    pub cover_rotation: i16,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
pub struct AlbumListResponseDto {
    pub data: Vec<AlbumDto>,
}

#[derive(Debug, Deserialize)]
pub struct CreateAlbumPayloadDto {
    pub name: String,
}

/// Absent fields are left unchanged; `"cover_media_id": null` goes back to
/// the automatic cover.
#[derive(Debug, Deserialize)]
pub struct UpdateAlbumPayloadDto {
    pub name: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub cover_media_id: Option<Option<i32>>,
}

/// Tells a field sent as `null` (Some(None)) from one left out (None).
fn present<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Deserialize)]
pub struct AlbumMediaPayloadDto {
    pub media_ids: Vec<i32>,
}

#[derive(Debug, Serialize)]
pub struct AlbumMediaAddedDto {
    /// Items newly added; ones already in the album are not counted.
    pub added: u64,
}

#[derive(Debug, Serialize)]
pub struct AlbumMediaRemovedDto {
    pub removed: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_payload_tells_null_from_missing() {
        let missing: UpdateAlbumPayloadDto = serde_json::from_str(r#"{"name":"x"}"#).unwrap();
        assert_eq!(missing.cover_media_id, None);

        let cleared: UpdateAlbumPayloadDto =
            serde_json::from_str(r#"{"cover_media_id":null}"#).unwrap();
        assert_eq!(cleared.cover_media_id, Some(None));

        let set: UpdateAlbumPayloadDto = serde_json::from_str(r#"{"cover_media_id":7}"#).unwrap();
        assert_eq!(set.cover_media_id, Some(Some(7)));
    }
}
