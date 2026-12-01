use serde::Deserialize;

use crate::media::enums::media_type_enum::MediaTypeEnum;

#[derive(Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MediaSort {
    /// Newest first by when the photo/video was taken, falling back to upload
    /// time for files without a capture date.
    #[default]
    Taken,
    /// Newest uploads first.
    Uploaded,
}

impl MediaSort {
    pub fn as_str(self) -> &'static str {
        match self {
            MediaSort::Taken => "taken",
            MediaSort::Uploaded => "uploaded",
        }
    }
}

/// Only photos or only videos.
#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MediaKind {
    Photo,
    Video,
}

impl MediaKind {
    /// The `media.media_type` value.
    pub fn as_i32(self) -> i32 {
        match self {
            MediaKind::Photo => MediaTypeEnum::Photo as i32,
            MediaKind::Video => MediaTypeEnum::Video as i32,
        }
    }
}

/// Screenshots and screen recordings: hidden, or the only items shown.
#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ScreenshotFilter {
    Hide,
    Only,
}

/// A map area: items whose location falls inside it. `west` greater than
/// `east` means the area crosses the 180th meridian.
#[derive(Deserialize, Debug, Clone, Copy)]
pub struct BoundsDto {
    pub south: f64,
    pub west: f64,
    pub north: f64,
    pub east: f64,
}

#[derive(Deserialize)]
pub struct TrashListPayloadDto {
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Deserialize)]
pub struct MediaListPayloadDto {
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    #[serde(default)]
    pub sort: MediaSort,
    /// Only favourites.
    #[serde(default)]
    pub favorites: bool,
    pub media_type: Option<MediaKind>,
    /// Words that must all appear in the file name or camera make/model.
    pub q: Option<String>,
    /// Only items taken inside this area.
    pub bounds: Option<BoundsDto>,
    pub screenshots: Option<ScreenshotFilter>,
}
