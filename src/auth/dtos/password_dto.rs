use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
pub struct ForgotPasswordDto {
    pub email: String,
}

/// An address and the six digits sent there.
#[derive(Deserialize)]
pub struct EmailCodeDto {
    pub email: String,
    pub code: String,
}

#[derive(Serialize)]
pub struct ResetTokenDto {
    pub token: String,
}

#[derive(Deserialize)]
pub struct ResetPasswordDto {
    pub token: String,
    pub password: String,
}

/// Which ways to sign in the server offers besides email and password.
#[derive(Serialize)]
pub struct WaysDto {
    /// Whether it can send codes.
    pub email: bool,
    pub google: Option<GoogleWayDto>,
}

#[derive(Serialize)]
pub struct GoogleWayDto {
    pub client_id: String,
    /// The web app's address, where a phone signs in with Google.
    pub web_app: Option<String>,
}
