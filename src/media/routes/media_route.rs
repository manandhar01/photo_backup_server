use axum::{
    extract::DefaultBodyLimit,
    middleware,
    routing::{delete, get, post},
    Router,
};
use std::sync::Arc;

use crate::app::AppState;
use crate::auth::middlewares::auth_middleware;
use crate::media::handlers::{
    check_hashes, delete_media, delete_media_permanently, dismiss_similar, download_chunk,
    download_zip, empty_trash, favorite_media, get_media_detail, get_media_list,
    get_media_timeline, get_on_this_day, get_places, get_preview, get_similar, get_thumbnail,
    get_trash_list, post_device_details, prepare_zip, restore_media, rotate_media, stream_media,
    unfavorite_media, upload_chunk,
};

/// Routes that send or receive files; see `request_limits`.
pub fn media_file_routes(app_state: Arc<AppState>) -> Router {
    Router::new()
        .route(
            "/media",
            // Chunk size limit plus headroom for the other multipart fields.
            post(upload_chunk).layer(DefaultBodyLimit::max(app_state.max_chunk_bytes + 64 * 1024)),
        )
        .route("/media/zip/{token}", get(download_zip))
        .route("/media/{id}/download", post(download_chunk))
        .route("/media/{id}/thumbnail", get(get_thumbnail))
        .route("/media/{id}/preview", get(get_preview))
        .route("/media/{id}/stream", get(stream_media))
        .layer(middleware::from_fn_with_state(
            app_state.clone(),
            auth_middleware,
        ))
        .with_state(app_state)
}

pub fn media_routes(app_state: Arc<AppState>) -> Router {
    Router::new()
        .route("/media/list", post(get_media_list))
        .route("/media/timeline", post(get_media_timeline))
        .route("/media/on-this-day", post(get_on_this_day))
        .route("/media/places", post(get_places))
        .route("/media/similar", post(get_similar))
        .route("/media/similar/dismiss", post(dismiss_similar))
        .route("/media/zip", post(prepare_zip))
        .route("/media/check-hashes", post(check_hashes))
        .route("/media/device-details", post(post_device_details))
        .route("/media/trash/list", post(get_trash_list))
        .route("/media/trash", delete(empty_trash))
        .route("/media/{id}/restore", post(restore_media))
        .route(
            "/media/{id}/favorite",
            post(favorite_media).delete(unfavorite_media),
        )
        .route("/media/{id}/rotate", post(rotate_media))
        .route("/media/{id}/permanent", delete(delete_media_permanently))
        .route("/media/{id}", get(get_media_detail).delete(delete_media))
        .layer(middleware::from_fn_with_state(
            app_state.clone(),
            auth_middleware,
        ))
        .with_state(app_state)
}
