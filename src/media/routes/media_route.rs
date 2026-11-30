use axum::{
    extract::DefaultBodyLimit,
    middleware,
    routing::{get, post},
    Router,
};
use std::sync::Arc;

use crate::app::AppState;
use crate::auth::middlewares::auth_middleware;
use crate::config::get_max_chunk_bytes;
use crate::media::handlers::{
    check_hashes, delete_media, download_chunk, get_media_detail, get_media_list, get_preview,
    get_thumbnail, stream_media, upload_chunk,
};

pub fn media_routes(app_state: Arc<AppState>) -> Router {
    Router::new()
        .route(
            "/media",
            // Chunk size limit plus headroom for the other multipart fields.
            post(upload_chunk).layer(DefaultBodyLimit::max(get_max_chunk_bytes() + 64 * 1024)),
        )
        .route("/media/list", post(get_media_list))
        .route("/media/check-hashes", post(check_hashes))
        .route("/media/{id}/download", post(download_chunk))
        .route("/media/{id}/thumbnail", get(get_thumbnail))
        .route("/media/{id}/preview", get(get_preview))
        .route("/media/{id}/stream", get(stream_media))
        .route("/media/{id}", get(get_media_detail).delete(delete_media))
        .layer(middleware::from_fn_with_state(
            app_state.clone(),
            auth_middleware,
        ))
        .with_state(app_state)
}
