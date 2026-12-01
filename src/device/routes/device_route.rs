use axum::{
    middleware,
    routing::{get, post},
    Router,
};
use std::sync::Arc;

use crate::app::AppState;
use crate::auth::middlewares::auth_middleware;
use crate::device::handlers::{get_backup_overview, report_device};

pub fn device_routes(app_state: Arc<AppState>) -> Router {
    Router::new()
        .route("/devices/report", post(report_device))
        .route("/admin/backups", get(get_backup_overview))
        .layer(middleware::from_fn_with_state(
            app_state.clone(),
            auth_middleware,
        ))
        .with_state(app_state)
}
