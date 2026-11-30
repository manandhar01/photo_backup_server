use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
pub struct UploadResponseDto {
    pub success: bool,
    pub message: String,
    pub chunk_received: usize,
    pub file_id: Option<String>,
    /// Set once the last chunk is in: the new media, or the existing one if `duplicate`.
    pub media_id: Option<i32>,
    /// True when the file was already in the user's library and was not stored again.
    pub duplicate: bool,
    /// True when the matching media was in the trash and has been restored.
    pub restored: bool,
    /// True when the stored copy was missing or damaged and this upload replaced it.
    pub repaired: bool,
}
