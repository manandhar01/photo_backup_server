use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
pub struct RotatePayloadDto {
    /// Degrees to turn by, clockwise: 90, -90 (anticlockwise) or 180.
    pub by: i16,
}

#[derive(Serialize)]
pub struct RotateResponseDto {
    /// The photo's rotation now: 0, 90, 180 or 270.
    pub rotation: i16,
}
