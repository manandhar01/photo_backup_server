use axum::{
    extract::State,
    http::{header, HeaderMap, HeaderValue, Method},
    routing::get,
    Router,
};
use mainstay::health::Health;
use sqlx::{postgres::PgPoolOptions, PgPool};
use std::{
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio_util::task::TaskTracker;
use tower_http::cors::CorsLayer;

use crate::album::routes::album_routes;
use crate::auth::{
    routes::auth_routes,
    services::{AttemptLimits, RefreshTokenService},
};
use crate::backup::services::{BackupConfig, BackupService};
use crate::config::{Settings, TokenSettings};
use crate::device::routes::device_routes;
use crate::errors::app_error::AppError;
use crate::media::routes::{media_file_routes, media_routes};
use crate::media::services::{
    CaptureDateService, CleanupService, DateQueue, FinishService, LocationService, PlaybackQueue,
    PlaybackService, SimilarService, ThumbnailService, TrashService, UploadFinisher,
};
use crate::storage::{routes::storage_routes, services::IntegrityService};
use crate::test::routes::test_routes;
use crate::user::{models::UserModel, routes::user_routes};
use crate::utility::request_limits::{self, ANSWER_WITHIN, LONGEST_PAUSE};

#[derive(Debug, Clone)]
pub struct AppState {
    pub db: PgPool,
    pub tokens: TokenSettings,
    pub upload_dir: PathBuf,
    pub max_chunk_bytes: usize,
    /// Days trashed media is kept before it is deleted for good.
    pub trash_retention_days: u32,
    /// Uploads are refused when they would leave less free space than this.
    pub min_free_bytes: u64,
    /// Time between scheduled integrity scans; `None` turns them off.
    pub integrity_scan_interval: Option<Duration>,
    /// For clock times recorded without a zone (DEFAULT_TIMEZONE).
    pub timezone: chrono_tz::Tz,
    /// `None` when BACKUP_DIR is not set.
    pub backup: Option<BackupConfig>,
    /// Wakes the background video converter (see PlaybackService).
    pub playback: PlaybackQueue,
    /// Wakes the capture date worker (see CaptureDateService).
    pub dates: DateQueue,
    /// Uploads being finished (see FinishService).
    pub uploads: UploadFinisher,
    /// Lowercase emails of admin accounts (ADMIN_EMAILS).
    pub admin_emails: Vec<String>,
    /// Reverse proxies whose `X-Forwarded-For` is believed (TRUSTED_PROXIES).
    pub trusted_proxies: Vec<IpAddr>,
    /// Whether anyone may register, not only the first account (ALLOW_REGISTRATION).
    pub allow_registration: bool,
    /// Ordinary requests being worked on (see `request_limits`).
    pub changes: TaskTracker,
    /// Attempts to sign in and to register.
    pub attempts: Arc<AttemptLimits>,
}

impl AppState {
    /// The address a request comes from: the visitor's, not that of a trusted proxy.
    pub fn client_ip(&self, headers: &HeaderMap, peer: SocketAddr) -> IpAddr {
        mainstay::client_ip::resolve(headers, Some(peer.ip()), &self.trusted_proxies)
            .unwrap_or(peer.ip())
    }

    pub fn is_admin(&self, user: &UserModel) -> bool {
        self.is_admin_email(&user.email)
    }

    pub fn is_admin_email(&self, email: &str) -> bool {
        // ASCII only: other letters can lower-case to these, and would let someone else in.
        self.admin_emails.contains(&email.to_ascii_lowercase())
    }

    pub fn ensure_admin(&self, user: &UserModel) -> Result<(), AppError> {
        if self.is_admin(user) {
            Ok(())
        } else {
            Err(AppError::Forbidden("This is for the admin only".into()))
        }
    }
}

/// Brings the database up to date, creating the tables in an empty one. The same as
/// `sqlx migrate run`, and it carries on where that left off. Refuses a database that a newer
/// version of the server has already changed.
pub async fn migrate(pool: &sqlx::PgPool) -> Result<(), sqlx::migrate::MigrateError> {
    sqlx::migrate!().run(pool).await
}

/// The router, and the work to wait for when the server stops.
pub async fn create_app(settings: Settings) -> (Router, TaskTracker) {
    let pool = match PgPoolOptions::new()
        .max_connections(10)
        // The default, 30 s, is as long as the phone app waits: it would never get the answer.
        .acquire_timeout(std::time::Duration::from_secs(10))
        .connect(settings.database_url.expose())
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

    if let Err(e) = migrate(&pool).await {
        tracing::error!("Could not update the database, so the server didn't start: {e}");
        std::process::exit(1)
    }

    let state = Arc::new(AppState {
        db: pool,
        tokens: settings.tokens,
        upload_dir: settings.upload_dir,
        max_chunk_bytes: settings.max_chunk_bytes,
        trash_retention_days: settings.trash_retention_days,
        min_free_bytes: settings.min_free_bytes,
        integrity_scan_interval: settings.integrity_scan_interval,
        timezone: settings.timezone,
        backup: settings.backup,
        playback: PlaybackQueue::default(),
        dates: DateQueue::default(),
        uploads: UploadFinisher::default(),
        admin_emails: settings.admin_emails,
        trusted_proxies: settings.trusted_proxies,
        allow_registration: settings.allow_registration,
        changes: TaskTracker::new(),
        attempts: Default::default(),
    });
    if state.admin_emails.is_empty() {
        tracing::info!("ADMIN_EMAILS is not set: nobody can see the family backup overview");
    }

    // Must run before a scan can start, or a scan stopped by the last
    // shutdown would block new ones forever.
    match IntegrityService::mark_interrupted(&state.db).await {
        Ok(0) => {}
        Ok(n) => tracing::warn!("Marked {n} interrupted integrity scan(s) as failed"),
        Err(e) => tracing::error!("Could not reset interrupted integrity scans: {e}"),
    }
    match BackupService::mark_interrupted(&state.db).await {
        Ok(0) => {}
        Ok(n) => tracing::warn!("Marked {n} interrupted backup(s) as failed"),
        Err(e) => tracing::error!("Could not reset interrupted backups: {e}"),
    }

    // Started here rather than in build_router so tests don't spawn them.
    RefreshTokenService::spawn_cleanup(state.db.clone());
    CleanupService::spawn_upload_temp_sweeper(state.upload_dir.clone(), settings.upload_temp_ttl);
    FinishService::spawn_worker(state.clone());
    ThumbnailService::spawn_upgrade(state.db.clone(), state.upload_dir.clone());
    LocationService::spawn_backfill(state.db.clone());
    CaptureDateService::spawn_worker(state.db.clone(), state.dates.clone(), state.timezone);
    SimilarService::spawn_backfill(state.db.clone(), state.upload_dir.clone());
    if settings.video_conversion {
        PlaybackService::spawn_worker(
            state.db.clone(),
            state.upload_dir.clone(),
            state.playback.clone(),
        );
    } else {
        tracing::info!("VIDEO_CONVERSION is off: videos are streamed as stored");
    }
    TrashService::spawn_purger(
        state.db.clone(),
        state.upload_dir.clone(),
        state.trash_retention_days,
    );
    if let Some(interval) = state.integrity_scan_interval {
        IntegrityService::spawn_scheduler(state.db.clone(), state.upload_dir.clone(), interval);
    }
    match &state.backup {
        Some(config) => {
            tracing::info!("Backups go to {}", config.dir.display());
            if let Some(interval) = config.interval {
                BackupService::spawn_scheduler(
                    state.db.clone(),
                    state.upload_dir.clone(),
                    config.clone(),
                    interval,
                );
            }
        }
        None => tracing::warn!("BACKUP_DIR is not set: the server is not backing itself up"),
    }

    let changes = state.changes.clone();
    let router = build_router(state).layer(cors_layer(settings.frontend_origins));
    (router, changes)
}

pub fn build_router(state: Arc<AppState>) -> Router {
    let ordinary = test_routes()
        .merge(auth_routes(state.clone()))
        .merge(user_routes(state.clone()))
        .merge(media_routes(state.clone()))
        .merge(album_routes(state.clone()))
        .merge(device_routes(state.clone()))
        .merge(storage_routes(state.clone()));
    let files = media_file_routes(state.clone());

    request_limits::ordinary(ordinary, state.changes.clone(), ANSWER_WITHIN)
        .merge(request_limits::files(files, LONGEST_PAUSE))
        .merge(
            Router::new()
                .route("/health", get(health))
                .with_state(state),
        )
        .fallback(async || AppError::NotFound("Not found".into()))
        .method_not_allowed_fallback(async || AppError::MethodNotAllowed)
}

/// For monitoring: 200, or 503 when the database doesn't answer within 2 seconds.
async fn health(State(state): State<Arc<AppState>>) -> Health {
    mainstay::health::check(&state.db).await
}

pub(crate) fn cors_layer(origins: Vec<HeaderValue>) -> CorsLayer {
    if origins.is_empty() {
        tracing::warn!("FRONTEND_ORIGIN is not set; CORS allows any origin");
        return CorsLayer::very_permissive();
    }

    // Headers are listed explicitly: browsers never let a "*" allow-list cover
    // Authorization, so every authenticated request would fail its preflight.
    CorsLayer::new()
        .allow_origin(origins)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE, header::RANGE])
        .expose_headers([
            header::CONTENT_RANGE,
            header::ACCEPT_RANGES,
            header::CONTENT_LENGTH,
        ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request, routing::post};
    use tower::ServiceExt;

    #[tokio::test]
    async fn allow_list_cors_permits_authorized_requests() {
        let origins = ["http://localhost:3000", "https://photos.example.com"];

        let app = Router::new()
            .route("/media/list", post(|| async { "ok" }))
            .layer(cors_layer(origins.map(HeaderValue::from_static).into()));

        let preflight = Request::builder()
            .method(Method::OPTIONS)
            .uri("/media/list")
            .header(header::ORIGIN, "https://photos.example.com")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
            .header(
                header::ACCESS_CONTROL_REQUEST_HEADERS,
                "authorization,content-type",
            )
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(preflight).await.unwrap();
        let headers = res.headers();

        assert_eq!(
            headers[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "https://photos.example.com"
        );
        let allowed = headers[header::ACCESS_CONTROL_ALLOW_HEADERS]
            .to_str()
            .unwrap()
            .to_lowercase();
        assert!(allowed.contains("authorization"), "{allowed}");
        assert!(allowed.contains("content-type"), "{allowed}");

        let other = Request::builder()
            .method(Method::OPTIONS)
            .uri("/media/list")
            .header(header::ORIGIN, "https://evil.example.com")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
            .body(Body::empty())
            .unwrap();
        let res = app.oneshot(other).await.unwrap();
        assert!(res
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none());
    }
}
