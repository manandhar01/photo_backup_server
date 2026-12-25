use core::net::SocketAddr;
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

mod album;
#[cfg(test)]
mod api_tests;
mod app;
mod auth;
mod backup;
mod config;
mod device;
mod errors;
mod media;
mod storage;
mod test;
mod user;
mod utility;

use crate::{app::create_app, config::Settings};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::new("info"))
        .init();

    let settings = match Settings::from_env() {
        Ok(settings) => settings,
        Err(e) => {
            tracing::error!("The server didn't start: {e}");
            std::process::exit(1)
        }
    };
    let port = settings.port;
    let app = create_app(settings).await;

    let listener = TcpListener::bind(("0.0.0.0", port)).await.unwrap();

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .unwrap();
}
