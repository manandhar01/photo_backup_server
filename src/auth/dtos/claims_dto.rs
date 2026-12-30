use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ClaimsDto {
    pub sub: i32,
    pub exp: usize,
    pub refresh: bool,
    /// The account's `session_version` when the token was made. Missing, so 0, in tokens from
    /// before there was one.
    #[serde(default)]
    pub ver: i32,
    /// Unique token id, so two tokens issued in the same second never collide.
    #[serde(default)]
    pub jti: String,
    /// Refresh tokens only: the sign-in it belongs to. Missing from tokens made before sign-ins
    /// had ids.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sid: Option<String>,
    /// Refresh tokens only: the token this one was given out for; `None` for the first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<ReplacedTokenDto>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ReplacedTokenDto {
    /// SHA-256 of the token.
    pub hash: String,
    pub exp: usize,
}
