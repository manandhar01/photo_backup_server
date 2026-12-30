use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
pub struct GoogleSignInDto {
    /// The token that Google signed.
    pub credential: String,
}

/// From the web app, opened by the phone app.
#[derive(Deserialize)]
pub struct GooglePhoneDto {
    pub credential: String,
    /// The SHA-256 of the phone app's verifier, in lowercase hex.
    pub challenge: String,
}

#[derive(Serialize)]
pub struct PhoneCodeDto {
    pub code: String,
}

/// From the phone app.
#[derive(Deserialize)]
pub struct PhoneTokensDto {
    pub code: String,
    pub verifier: String,
}
