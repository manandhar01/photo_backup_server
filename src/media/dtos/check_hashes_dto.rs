use serde::{Deserialize, Serialize};

/// Most hashes accepted in one request.
pub const MAX_HASHES_PER_REQUEST: usize = 500;

#[derive(Deserialize)]
pub struct CheckHashesPayloadDto {
    /// Lowercase hex SHA-256 of whole files.
    pub hashes: Vec<String>,
}

#[derive(Serialize, Debug, PartialEq, Eq)]
pub struct ExistingHashDto {
    pub hash: String,
    pub media_id: i32,
}

#[derive(Serialize)]
pub struct CheckHashesResponseDto {
    /// The subset of requested hashes the user already has, with one media id each.
    pub existing: Vec<ExistingHashDto>,
}
