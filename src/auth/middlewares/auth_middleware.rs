use axum::{
    extract::{Request, State},
    http::HeaderMap,
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::sync::Arc;

use crate::app::AppState;
use crate::auth::{dtos::ClaimsDto, services::AuthService};
use crate::errors::app_error::AppError;
use crate::user::{models::UserModel, services::UserService};

/// Whether a route takes the access token or the refresh token.
#[derive(PartialEq)]
pub enum TokenKind {
    Access,
    Refresh,
}

/// The token in `headers`, what it says, and whose it is. `Unauthorized` makes clients forget
/// their tokens, so it is only for a bad token or a deleted user, never for a failing database.
pub async fn check_token(
    state: &AppState,
    headers: &HeaderMap,
    kind: TokenKind,
) -> Result<(String, ClaimsDto, UserModel), AppError> {
    let refused = || AppError::Unauthorized("Invalid credentials".into());

    let token = headers
        .get("Authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .ok_or_else(refused)?;
    let claims = AuthService::validate_token(&state.tokens, token).map_err(|_| refused())?;
    if claims.refresh != (kind == TokenKind::Refresh) {
        return Err(refused());
    }
    let user = UserService::find_user_by_id(&state.db, claims.sub)
        .await
        .map_err(AppError::unavailable)?
        .ok_or_else(refused)?;
    if claims.ver != user.session_version {
        return Err(refused());
    }

    Ok((token.to_string(), claims, user))
}

pub async fn auth_middleware(
    State(state): State<Arc<AppState>>,
    mut req: Request,
    next: Next,
) -> Response {
    match check_token(&state, req.headers(), TokenKind::Access).await {
        Ok((_, _, user)) => {
            req.extensions_mut().insert(user.clone());
            AuthService::login(user, next.run(req)).await
        }
        Err(e) => e.into_response(),
    }
}
