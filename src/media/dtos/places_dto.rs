use serde::{Deserialize, Serialize};

use crate::media::dtos::{MediaKind, ScreenshotFilter};

#[derive(Deserialize)]
pub struct PlacesPayloadDto {
    #[serde(default)]
    pub favorites: bool,
    pub media_type: Option<MediaKind>,
    pub q: Option<String>,
    pub screenshots: Option<ScreenshotFilter>,
}

/// Every located item in the library (with the filters), newest first.
#[derive(Serialize)]
pub struct PlacesResponseDto {
    pub points: Vec<PlacePointDto>,
}

#[derive(Serialize)]
pub struct PlacePointDto {
    pub id: i32,
    pub lat: f64,
    pub lng: f64,
    /// For the pin's thumbnail URL.
    pub rotation: i16,
}
