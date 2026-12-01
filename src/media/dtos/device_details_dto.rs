use serde::{Deserialize, Serialize};

/// Most items accepted in one /media/device-details request.
pub const MAX_DEVICE_DETAILS_PER_REQUEST: usize = 500;

/// What the phone's library knows about items it backed up.
#[derive(Deserialize)]
pub struct DeviceDetailsPayloadDto {
    pub items: Vec<DeviceDetailsItemDto>,
}

#[derive(Deserialize)]
pub struct DeviceDetailsItemDto {
    pub media_id: i32,
    /// When the library says it was taken, in milliseconds since the epoch.
    pub taken_at: Option<i64>,
    /// e.g. "screenshot", "panorama", "slow_mo"; unknown kinds are ignored.
    #[serde(default)]
    pub subtypes: Vec<String>,
    /// A favourite on the phone; applied only the first time details arrive.
    pub favorite: Option<bool>,
}

#[derive(Serialize)]
pub struct DeviceDetailsResponseDto {
    /// How many of the items were the caller's and were updated.
    pub updated: usize,
}
