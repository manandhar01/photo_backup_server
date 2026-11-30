use axum::{
    http::{HeaderValue, Method},
    Router,
};
use sqlx::{postgres::PgPoolOptions, PgPool};
use std::{path::PathBuf, sync::Arc};
use tower_http::cors::{Any, CorsLayer};

use crate::auth::routes::auth_routes;
use crate::config::{get_frontend_origins, get_upload_dir};
use crate::media::routes::media_routes;
use crate::test::routes::test_routes;
use crate::user::routes::user_routes;

#[derive(Debug, Clone)]
pub struct AppState {
    pub db: PgPool,
    pub upload_dir: PathBuf,
}

pub async fn create_app() -> Router {
    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = match PgPoolOptions::new()
        .max_connections(10)
        .connect(&database_url)
        .await
    {
        Ok(pool) => {
            tracing::info!("Connection to the database is successful");
            pool
        }
        Err(err) => {
            tracing::error!("Failed to connect to the database: {err}");
            std::process::exit(1)
        }
    };

    let state = Arc::new(AppState {
        db: pool,
        upload_dir: get_upload_dir(),
    });

    build_router(state).layer(cors_layer())
}

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .merge(test_routes())
        .merge(auth_routes(state.clone()))
        .merge(user_routes(state.clone()))
        .merge(media_routes(state))
}

fn cors_layer() -> CorsLayer {
    let origins: Vec<HeaderValue> = get_frontend_origins()
        .iter()
        .filter_map(|origin| match origin.parse() {
            Ok(value) => Some(value),
            Err(_) => {
                tracing::warn!("Ignoring invalid FRONTEND_ORIGIN entry: {origin}");
                None
            }
        })
        .collect();

    if origins.is_empty() {
        tracing::warn!("FRONTEND_ORIGIN is not set; CORS allows any origin");
        return CorsLayer::very_permissive();
    }

    CorsLayer::new()
        .allow_origin(origins)
        .allow_methods([Method::GET, Method::POST, Method::DELETE, Method::OPTIONS])
        .allow_headers(Any)
}
