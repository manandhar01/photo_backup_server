use serde::Deserialize;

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
}
