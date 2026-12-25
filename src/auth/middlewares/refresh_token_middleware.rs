use axum::{
    extract::{Request, State},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::sync::Arc;

use crate::app::AppState;
use crate::auth::{
    dtos::RefreshTokenPayloadDto,
    middlewares::{check_token, TokenKind},
    services::AuthService,
};

pub async fn refresh_token_middleware(
    State(state): State<Arc<AppState>>,
    mut req: Request,
    next: Next,
) -> Response {
    match check_token(&state, req.headers(), TokenKind::Refresh).await {
        Ok((token, claims, user)) => {
            req.extensions_mut().insert(user.clone());
            req.extensions_mut()
                .insert(RefreshTokenPayloadDto { token, claims });
            AuthService::login(user, next.run(req)).await
        }
        Err(e) => e.into_response(),
    }
}
