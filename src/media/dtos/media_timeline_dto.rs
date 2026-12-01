use serde::{Deserialize, Serialize};

use crate::media::dtos::{BoundsDto, MediaKind, MediaSort, ScreenshotFilter};

#[derive(Deserialize)]
pub struct MediaTimelinePayloadDto {
    #[serde(default)]
    pub sort: MediaSort,
    /// Only favourites.
    #[serde(default)]
    pub favorites: bool,
    pub media_type: Option<MediaKind>,
    /// Same as /media/list's `q`.
    pub q: Option<String>,
    pub bounds: Option<BoundsDto>,
    pub screenshots: Option<ScreenshotFilter>,
    /// IANA time zone (e.g. "Asia/Kathmandu") that upload times are bucketed
    /// in, to match how the client groups them. Defaults to UTC.
    pub tz: Option<String>,
}

/// The months of a library, newest first, in the order /media/list returns them.
#[derive(Serialize)]
pub struct MediaTimelineResponseDto {
    pub months: Vec<TimelineMonthDto>,
}

#[derive(Serialize)]
pub struct TimelineMonthDto {
    /// `None` (with `month`) for items with no date at all.
    pub year: Option<i32>,
    /// 1–12.
    pub month: Option<i32>,
    pub count: i64,
    /// Position of the month's first item in /media/list with the same
    /// sort and filters, i.e. the `offset` to request to start at this month.
    pub offset: i64,
}
