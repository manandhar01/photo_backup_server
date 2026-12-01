use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use crate::media::dtos::MediaListRow;

#[derive(Deserialize)]
pub struct OnThisDayPayloadDto {
    /// Today in the client's time zone, e.g. "2026-12-01".
    pub date: NaiveDate,
}

/// Media taken on this day in earlier years, most recent year first.
#[derive(Serialize)]
pub struct OnThisDayResponseDto {
    pub years: Vec<OnThisDayYearDto>,
}

#[derive(Serialize)]
pub struct OnThisDayYearDto {
    pub year: i32,
    pub years_ago: i32,
    /// How many items that year has on this day; `items` holds at most
    /// `ON_THIS_DAY_PER_YEAR` of them, earliest first.
    pub total: i64,
    pub items: Vec<MediaListRow>,
}
