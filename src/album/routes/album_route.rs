use axum::{
    middleware,
    routing::{get, post},
    Router,
};
use std::sync::Arc;

use crate::album::handlers::{
    add_album_media, create_album, delete_album, get_album, get_album_media, get_album_timeline,
    list_albums, remove_album_media, update_album,
};
use crate::app::AppState;
use crate::auth::middlewares::auth_middleware;

pub fn album_routes(app_state: Arc<AppState>) -> Router {
    Router::new()
        .route("/albums", get(list_albums).post(create_album))
        .route(
            "/albums/{id}",
            get(get_album).patch(update_album).delete(delete_album),
        )
        .route("/albums/{id}/media", post(add_album_media))
        .route("/albums/{id}/media/list", post(get_album_media))
        .route("/albums/{id}/media/timeline", post(get_album_timeline))
        .route("/albums/{id}/media/remove", post(remove_album_media))
        .layer(middleware::from_fn_with_state(
            app_state.clone(),
            auth_middleware,
        ))
        .with_state(app_state)
}
