use axum::{
    Router, middleware,
    routing::{delete, get, post},
};
use std::sync::Arc;

use crate::app::AppState;
use crate::auth::middlewares::auth_middleware;
use crate::user::handlers::{
    ask_for_code, change_password, confirm_email, delete_user, get_self, get_user_by_id,
    get_user_by_uuid,
};

pub fn user_routes(app_state: Arc<AppState>) -> Router {
    Router::new()
        .route("/user/self", get(get_self))
        .route("/user/self/email-code", post(ask_for_code))
        .route("/user/self/email", post(confirm_email))
        .route("/user/self/password", post(change_password))
        .route("/user/id/{id}", get(get_user_by_id))
        .route("/user/uuid/{uuid}", get(get_user_by_uuid))
        .route("/user/id/{id}", delete(delete_user))
        .layer(middleware::from_fn_with_state(
            app_state.clone(),
            auth_middleware,
        ))
        .with_state(app_state)
}
