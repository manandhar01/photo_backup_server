use serde::{Deserialize, Serialize};

/// What to zip: some items, or a whole album.
#[derive(Deserialize)]
pub struct ZipPayloadDto {
    pub media_ids: Option<Vec<i32>>,
    pub album_id: Option<i32>,
    /// The zip's name, without ".zip" (defaults to the album's name, or
    /// "Photos <date>").
    pub name: Option<String>,
}

#[derive(Serialize)]
pub struct ZipPreparedDto {
    /// Fetch `GET /media/zip/{token}` within 15 minutes to download.
    pub token: String,
    pub filename: String,
    pub count: usize,
}
