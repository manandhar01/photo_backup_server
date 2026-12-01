use core::net::SocketAddr;
use dotenvy::dotenv;
use std::env;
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

use crate::app::create_app;

#[tokio::main]
async fn main() {
    dotenv().ok();

    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::new("info"))
        .init();

    let app = create_app().await;

    let port = env::var("PORT").unwrap_or_else(|_| "3000".to_string());
    let addr = format!("0.0.0.0:{port}");

    let listener = TcpListener::bind(&addr).await.unwrap();

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .unwrap();
}
