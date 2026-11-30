use axum::{
    middleware,
    routing::{get, post},
    Router,
};
use std::sync::Arc;

use crate::app::AppState;
use crate::auth::middlewares::auth_middleware;
use crate::storage::handlers::{get_storage_status, start_backup, start_integrity_scan};

pub fn storage_routes(app_state: Arc<AppState>) -> Router {
    Router::new()
        .route("/storage/status", get(get_storage_status))
        .route("/storage/scan", post(start_integrity_scan))
        .route("/storage/backup", post(start_backup))
        .layer(middleware::from_fn_with_state(
            app_state.clone(),
            auth_middleware,
        ))
        .with_state(app_state)
}
