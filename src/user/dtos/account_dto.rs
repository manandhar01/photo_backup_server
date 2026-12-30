use serde::Deserialize;

/// The address that is to be confirmed, the present one or another.
#[derive(Deserialize)]
pub struct AskForCodeDto {
    pub email: String,
    /// The current one.
    pub password: String,
}

#[derive(Deserialize)]
pub struct ChangePasswordDto {
    pub current: String,
    pub password: String,
}
