use axum::{
    Router, middleware,
    routing::{get, post},
};
use std::sync::Arc;

use crate::app::AppState;
use crate::auth::{
    handlers::{
        forgot_password, google_for_phone, google_sign_in, login, logout, phone_tokens,
        refresh_tokens, register, reset_code, reset_password, verify, ways,
    },
    middlewares::{auth_middleware, refresh_token_middleware},
};

pub fn auth_routes(app_state: Arc<AppState>) -> Router {
    let verify_route =
        Router::new()
            .route("/auth/verify", get(verify))
            .layer(middleware::from_fn_with_state(
                app_state.clone(),
                auth_middleware,
            ));

    let refresh_tokens_route = Router::new()
        .route("/auth/refresh-tokens", post(refresh_tokens))
        .route("/auth/logout", post(logout))
        .layer(middleware::from_fn_with_state(
            app_state.clone(),
            refresh_token_middleware,
        ));

    let other_routes = Router::new()
        .route("/auth/login", post(login))
        .route("/auth/register", post(register))
        .route("/auth/ways", get(ways))
        .route("/auth/forgot-password", post(forgot_password))
        .route("/auth/reset-code", post(reset_code))
        .route("/auth/reset-password", post(reset_password))
        .route("/auth/google", post(google_sign_in))
        .route("/auth/google/phone", post(google_for_phone))
        .route("/auth/google/phone/tokens", post(phone_tokens));

    other_routes
        .merge(verify_route)
        .merge(refresh_tokens_route)
        .with_state(app_state)
}
