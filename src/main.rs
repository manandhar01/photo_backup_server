use mainstay::serve::{Server, Stop};
use std::{io, process::ExitCode, time::Duration};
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

use crate::{app::create_app, config::Settings, utility::request_limits};

/// How long an idle connection is kept, and a request's headers may take. Longer than reverse
/// proxies keep theirs (up to 2 minutes), so they never send on one that is being closed.
const KEEP_CONNECTIONS: Duration = Duration::from_secs(130);

// Stopping: all of it within the 10 seconds after which Docker ends the process.
const OPEN_REQUESTS: Duration = Duration::from_secs(5);
const UNFINISHED_CHANGES: Duration = Duration::from_secs(3);
const THE_REST: Duration = Duration::from_millis(500);

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::new("info"))
        .init();

    let result = tokio::runtime::Runtime::new()
        .map_err(|e| e.to_string())
        .and_then(|runtime| {
            let result = runtime.block_on(run());
            // Otherwise the end would wait for work on files, however long that takes.
            runtime.shutdown_timeout(THE_REST);
            result
        });
    match result {
        Ok(()) => {
            tracing::info!("The server has stopped");
            ExitCode::SUCCESS
        }
        Err(e) => {
            tracing::error!("The server didn't start: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), String> {
    let settings = Settings::from_env()?;
    let port = settings.port;
    let (app, changes) = create_app(settings).await;

    let cant_listen = |e: io::Error| format!("can't listen on port {port}: {e}");
    let listener = TcpListener::bind(("0.0.0.0", port))
        .await
        .map_err(cant_listen)?;
    let stop = Stop::on_signal().map_err(|e| e.to_string())?;
    tracing::info!("Listening on port {port}");

    Server::new(listener, app)
        .header_timeout(KEEP_CONNECTIONS)
        .drain(OPEN_REQUESTS)
        .run(stop)
        .await
        .map_err(|e| e.to_string())?;
    request_limits::finish(changes, UNFINISHED_CHANGES).await;
    Ok(())
}
