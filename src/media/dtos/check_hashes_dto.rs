use serde::{Deserialize, Serialize};

/// Most hashes accepted in one request.
pub const MAX_HASHES_PER_REQUEST: usize = 500;

#[derive(Deserialize)]
pub struct CheckHashesPayloadDto {
    /// Lowercase hex SHA-256 of whole files.
    pub hashes: Vec<String>,
    /// Also report hashes the user removed (see `removed` in the response).
    #[serde(default)]
    pub include_removed: bool,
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
    /// With `include_removed`: requested hashes the user has no live copy of
    /// but did have and put in the trash or deleted for good. Phones skip
    /// these, so what was removed on the server isn't uploaded again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub removed: Option<Vec<String>>,
}
