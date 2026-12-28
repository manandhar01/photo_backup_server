use mainstay::{
    cause,
    serve::{Server, Stop},
};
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
mod workers;

use crate::{
    app::{connect, create_app},
    config::Settings,
    errors::app_error::AppError,
    storage::services::{Folder, FolderService},
    utility::request_limits,
};

/// How long an idle connection is kept, and a request's headers may take. Longer than reverse
/// proxies keep theirs (up to 2 minutes), so they never send on one that is being closed.
const KEEP_CONNECTIONS: Duration = Duration::from_secs(130);

// Stopping: all of it within the 10 seconds after which Docker ends the process.
const OPEN_REQUESTS: Duration = Duration::from_secs(5);
const UNFINISHED_WORK: Duration = Duration::from_secs(3);
const THE_REST: Duration = Duration::from_millis(500);

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::new("info"))
        .init();

    let result = tokio::runtime::Runtime::new()
        .map_err(|e| cause::of(&e.into()))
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
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if !arguments.is_empty() {
        return accept_folder(&settings, &arguments)
            .await
            .map_err(|e| format!("{e}. Nothing was changed"));
    }
    let port = settings.port;
    let stop = Stop::on_signal().map_err(|e| cause::of(&e.into()))?;
    let (app, state) = tokio::select! {
        biased;
        () = stop.stopped() => return Ok(()),
        created = create_app(settings, stop.clone()) => created?,
    };

    let cant_listen =
        |e: io::Error| format!("can't listen on port {port}: {}", cause::of(&e.into()));
    let listener = TcpListener::bind(("0.0.0.0", port))
        .await
        .map_err(cant_listen)?;
    // Not before the port is ours: another server may be running, with work of its own.
    let workers = workers::start(&state).await;
    tracing::info!("Listening on port {port}");

    let served = Server::new(listener, app)
        .header_timeout(KEEP_CONNECTIONS)
        .drain(OPEN_REQUESTS)
        .run(stop.clone())
        .await;
    // Background work ends at the signal; this is for a server that ended by itself.
    stop.stop();
    tokio::join!(
        request_limits::finish(state.changes.clone(), UNFINISHED_WORK),
        workers.stop(UNFINISHED_WORK),
    );
    served.map_err(|e| cause::of(&e.into()))
}

/// `accept-folder uploads` or `accept-folder backups`: the owner says that the disk mounted there
/// now is the right one.
async fn accept_folder(settings: &Settings, arguments: &[String]) -> Result<(), String> {
    let folder = match arguments {
        [command, name] if command == "accept-folder" => Folder::from_name(name),
        _ => None,
    };
    let folder = folder.ok_or("unknown arguments. There is only: accept-folder uploads|backups")?;
    let dir = match folder {
        Folder::Uploads => &settings.upload_dir,
        Folder::Backups => &settings.backup.as_ref().ok_or("BACKUP_DIR is not set")?.dir,
    };
    let pool = connect(settings).await?;
    FolderService::accept(&pool, folder, dir)
        .await
        .map_err(|e| match e {
            AppError::BadRequest(reason) | AppError::ServiceUnavailable(reason) => reason,
            e => e.for_log(),
        })
}
