use chrono::{Duration, Utc};
use jsonwebtoken::{DecodingKey, EncodingKey, Header, Validation, decode, encode};

use crate::auth::dtos::{ClaimsDto, ReplacedTokenDto};
use crate::config::TokenSettings;
use crate::user::models::UserModel;

tokio::task_local! {
    pub static CURRENT_USER: UserModel;
}

pub struct AuthService {}

impl AuthService {
    pub fn generate_access_token(
        settings: &TokenSettings,
        user: &UserModel,
    ) -> Result<String, jsonwebtoken::errors::Error> {
        let expiration = Utc::now()
            .checked_add_signed(Duration::seconds(settings.access_seconds))
            .expect("valid timestamp")
            .timestamp() as usize;

        let claims = ClaimsDto {
            sub: user.id,
            ver: user.session_version,
            exp: expiration,
            refresh: false,
            jti: uuid::Uuid::new_v4().to_string(),
            sid: None,
            replaces: None,
        };

        encode(
            &Header::default(),
            &claims,
            &EncodingKey::from_secret(settings.secret.expose().as_bytes())?,
        )
    }

    pub fn generate_refresh_token(
        settings: &TokenSettings,
        user: &UserModel,
        sign_in: String,
        replaces: Option<ReplacedTokenDto>,
    ) -> Result<String, jsonwebtoken::errors::Error> {
        let expiration = Utc::now()
            .checked_add_signed(Duration::seconds(settings.refresh_seconds))
            .expect("valid timestamp")
            .timestamp() as usize;

        let claims = ClaimsDto {
            sub: user.id,
            ver: user.session_version,
            exp: expiration,
            refresh: true,
            jti: uuid::Uuid::new_v4().to_string(),
            sid: Some(sign_in),
            replaces,
        };

        encode(
            &Header::default(),
            &claims,
            &EncodingKey::from_secret(settings.secret.expose().as_bytes())?,
        )
    }

    pub fn validate_token(
        settings: &TokenSettings,
        token: &str,
    ) -> Result<ClaimsDto, jsonwebtoken::errors::Error> {
        decode::<ClaimsDto>(
            token,
            &DecodingKey::from_secret(settings.secret.expose().as_bytes())?,
            &Validation::default(),
        )
        .map(|data| data.claims)
    }

    pub fn user() -> Option<UserModel> {
        CURRENT_USER.try_with(|u| u.clone()).ok()
    }

    // pub fn check() -> bool {
    //     Self::user().is_some()
    // }

    pub fn id() -> Option<i32> {
        Self::user().map(|u| u.id)
    }

    pub async fn login<R, F>(user: UserModel, fut: F) -> R
    where
        F: std::future::Future<Output = R>,
    {
        CURRENT_USER.scope(user, fut).await
    }
}
