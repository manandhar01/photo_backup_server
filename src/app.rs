use axum::{
    Router,
    extract::State,
    http::{HeaderMap, HeaderValue, Method, header},
    routing::get,
};
use mainstay::{cause, health::Health, serve::Stop};
use sqlx::{PgPool, migrate::MigrateError, postgres::PgPoolOptions};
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
    services::{AttemptLimits, PhoneCodes},
};
use crate::backup::services::BackupConfig;
use crate::config::{Settings, TokenSettings};
use crate::device::routes::device_routes;
use crate::email::Email;
use crate::errors::app_error::AppError;
use crate::media::routes::{media_file_routes, media_routes};
use crate::media::services::{DateQueue, PlaybackQueue, UploadFinisher};
use crate::storage::routes::storage_routes;
use crate::storage::services::{Folder, FolderService, Mark};
use crate::test::routes::test_routes;
use crate::user::{dtos::UserResponseDto, models::UserModel, routes::user_routes};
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
    /// How long the chunks of an unfinished upload are kept.
    pub upload_temp_ttl: Duration,
    /// Whether videos get browser-friendly copies (VIDEO_CONVERSION).
    pub video_conversion: bool,
    /// Set when the server begins to stop: background work ends then.
    pub stop: Stop,
    /// What the server waits for before it ends: ordinary requests being worked on (see
    /// `request_limits`), uploads being finished, and scans and backups started by hand.
    pub changes: TaskTracker,
    /// Attempts to sign in and to register.
    pub attempts: Arc<AttemptLimits>,
    pub email: Email,
    /// `None` when GOOGLE_CLIENT_ID is not set.
    pub google: Option<Google>,
    /// The web app's address: the first one in FRONTEND_ORIGIN.
    pub web_app: Option<String>,
    /// Sign-ins on their way from a phone's browser to the phone app.
    pub phone_codes: Arc<PhoneCodes>,
}

/// Checks what Google says about who signs in. Clones share it.
#[derive(Clone)]
pub struct Google(pub Arc<mainstay::google::Google>);

impl std::ops::Deref for Google {
    type Target = mainstay::google::Google;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::fmt::Debug for Google {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Google")
    }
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

    /// An account as its owner sees it.
    pub fn describe(&self, user: UserModel) -> UserResponseDto {
        let is_admin = self.is_admin(&user);
        UserResponseDto {
            is_admin,
            ..user.into()
        }
    }

    pub fn ensure_admin(&self, user: &UserModel) -> Result<(), AppError> {
        if self.is_admin(user) {
            Ok(())
        } else {
            Err(AppError::Forbidden("This is for the admin only".into()))
        }
    }
}

impl AppState {
    /// Before anything is written to or removed from `upload_dir`: is its disk there?
    pub async fn check_uploads(&self) -> Result<Mark, AppError> {
        FolderService::check(&self.db, Folder::Uploads, &self.upload_dir).await
    }
}

/// Brings the database up to date, creating the tables in an empty one. The same as
/// `sqlx migrate run`, and it carries on where that left off. Refuses a database that a newer
/// version of the server has already changed.
pub async fn migrate(pool: &sqlx::PgPool) -> Result<(), MigrateError> {
    sqlx::migrate!().run(pool).await
}

/// Connects to the database and brings it up to date.
pub async fn connect(settings: &Settings) -> Result<sqlx::PgPool, String> {
    let pool = PgPoolOptions::new()
        .max_connections(10)
        // The default, 30 s, is as long as the phone app waits: it would never get the answer.
        .acquire_timeout(std::time::Duration::from_secs(10))
        .connect(settings.database_url.expose())
        .await
        .map_err(|e| format!("can't connect to the database: {}", cause::of_database(&e)))?;
    tracing::info!("Connection to the database is successful");
    migrate(&pool).await.map_err(update_failed)?;
    Ok(pool)
}

/// Why the database couldn't be updated, for the log.
pub(crate) fn update_failed(e: MigrateError) -> String {
    const WHAT: &str = "can't update the database";
    // A migration's own `RAISE EXCEPTION`: it tells the owner what to do, and names only ids.
    // `cause::of` leaves such a text out.
    if let MigrateError::ExecuteMigration(sqlx::Error::Database(raised), version) = &e
        && raised.code().as_deref() == Some("P0001")
    {
        return format!("{WHAT}: migration {version}: {}", raised.message());
    }
    cause::of(&anyhow::Error::new(e).context(WHAT))
}

/// Connects to the database, brings it up to date and builds the router.
pub async fn create_app(settings: Settings, stop: Stop) -> Result<(Router, Arc<AppState>), String> {
    let pool = connect(&settings).await?;
    let email = Email::new(pool.clone(), &settings.mail)?;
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
        upload_temp_ttl: settings.upload_temp_ttl,
        video_conversion: settings.video_conversion,
        stop,
        changes: TaskTracker::new(),
        attempts: Default::default(),
        email,
        google: settings
            .google_client_id
            .and_then(|id| mainstay::google::Google::new(&id))
            .map(|google| Google(Arc::new(google))),
        web_app: settings
            .frontend_origins
            .first()
            .and_then(|origin| origin.to_str().ok())
            .map(Into::into),
        phone_codes: Default::default(),
    });
    if state.admin_emails.is_empty() {
        tracing::info!("ADMIN_EMAILS is not set: nobody can see the family backup overview");
    }

    let router = build_router(state.clone()).layer(cors_layer(settings.frontend_origins));
    Ok((router, state))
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

    let router = request_limits::ordinary(ordinary, state.changes.clone(), ANSWER_WITHIN)
        .merge(request_limits::files(files, LONGEST_PAUSE))
        .merge(
            Router::new()
                .route("/api/health", get(health))
                .with_state(state),
        )
        .fallback(async || AppError::NotFound("Not found".into()))
        .method_not_allowed_fallback(async || AppError::MethodNotAllowed);
    // Around everything, so that refusals and files have them too.
    mainstay::web::Headers::new().apply(router)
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
        assert!(
            res.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none()
        );
    }
}
