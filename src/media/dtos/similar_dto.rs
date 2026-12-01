use serde::{Deserialize, Serialize};

use crate::media::dtos::MediaListRow;

#[derive(Deserialize)]
pub struct SimilarPayloadDto {
    /// How many of the 64 hash bits may differ for two photos to count as
    /// similar. Small (≈4) finds near-identical copies; larger (≈10) also
    /// finds bursts. Defaults to 6.
    pub max_distance: Option<u32>,
}

#[derive(Serialize)]
pub struct SimilarResponseDto {
    /// Most recent groups first.
    pub groups: Vec<SimilarGroupDto>,
    /// Photos compared.
    pub checked: i64,
    /// Photos not hashed yet (the background pass is still going).
    pub pending: i64,
}

#[derive(Serialize)]
pub struct SimilarGroupDto {
    /// The one to keep if nothing else is chosen: highest resolution, then
    /// largest file, then a favourite. Also first in `items`.
    pub suggested_keep: i32,
    pub items: Vec<MediaListRow>,
}

#[derive(Deserialize)]
pub struct DismissSimilarPayloadDto {
    /// Photos the user says are not the same; no pair of them is suggested
    /// again.
    pub media_ids: Vec<i32>,
}
