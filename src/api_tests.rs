//! End-to-end tests against the real router and a throwaway Postgres database.
//!
//! `#[sqlx::test]` creates a fresh database per test (from `DATABASE_URL`) and runs
//! `./migrations` on it. Uploaded files go to a per-test temp directory.

use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    extract::connect_info::MockConnectInfo,
    http::{HeaderMap, Method, Request, StatusCode, header},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{net::SocketAddr, path::Path, sync::Arc};
use tempfile::TempDir;
use tower::ServiceExt;

use crate::app::{AppState, build_router};
use crate::backup::services::{BackupConfig, PgAddress};
use crate::config::TokenSettings;
use crate::email::Email;
use crate::media::services::RENAMED_ZONES;
use mainstay::secret::Secret;

mod sign_in;

struct TestApp {
    router: Router,
    upload_dir: TempDir,
    db: PgPool,
    state: Arc<AppState>,
}

struct TestResponse {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

impl TestResponse {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

/// Sets a capture date (a clock time, read as UTC) the way the date worker
/// would; `NULL` clears it so the upload time stands in. Binds: media id, time.
const SET_TAKEN: &str = "update media_metadata
     set taken_at_local = $2::timestamp,
         taken_at = $2::timestamp at time zone 'UTC',
         taken_at_source = case when $2 is null then null else 'exif' end
     where media_id = $1";

fn test_app(pool: PgPool) -> TestApp {
    test_app_with_min_free(pool, 0)
}

/// `min_free_bytes`: uploads are refused when they'd leave less free space.
fn test_app_with_min_free(pool: PgPool, min_free_bytes: u64) -> TestApp {
    build_test_app(pool, min_free_bytes, None)
}

/// `backup`: given the upload dir, the backup settings to use.
fn build_test_app(
    pool: PgPool,
    min_free_bytes: u64,
    backup: Option<&dyn Fn(&Path) -> BackupConfig>,
) -> TestApp {
    let upload_dir = tempfile::tempdir().expect("temp dir");
    let state = Arc::new(AppState {
        db: pool.clone(),
        upload_dir: upload_dir.path().to_path_buf(),
        trash_retention_days: 30,
        min_free_bytes,
        integrity_scan_interval: None,
        backup: backup.map(|make| make(upload_dir.path())),
        playback: Default::default(),
        dates: Default::default(),
        uploads: Default::default(),
        // Accounts named "admin" (admin@example.com) are admins in tests.
        admin_emails: vec!["admin@example.com".into()],
        trusted_proxies: Vec::new(),
        allow_registration: true,
        tokens: TokenSettings {
            secret: Secret::new("test-secret"),
            access_seconds: 3600,
            refresh_seconds: 90 * 24 * 3600,
        },
        max_chunk_bytes: 16 * 1024 * 1024,
        timezone: chrono_tz::UTC,
        upload_temp_ttl: std::time::Duration::from_secs(24 * 3600),
        video_conversion: true,
        stop: mainstay::serve::Stop::new(),
        changes: Default::default(),
        attempts: Default::default(),
        email: Email::new(pool.clone(), &Default::default()).unwrap(),
        google: None,
        web_app: None,
        phone_codes: Default::default(),
    });

    let router = build_router(state.clone())
        .layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 4000))));

    TestApp {
        router,
        upload_dir,
        db: pool,
        state,
    }
}

impl TestApp {
    async fn send(&self, request: Request<Body>) -> TestResponse {
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();

        TestResponse {
            status,
            headers,
            body,
        }
    }

    async fn request(
        &self,
        method: Method,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
        extra_headers: &[(&str, &str)],
    ) -> TestResponse {
        let mut builder = Request::builder().method(method).uri(uri);

        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }

        for (name, value) in extra_headers {
            builder = builder.header(*name, *value);
        }

        let body = match body {
            Some(json) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::from(json.to_string())
            }
            None => Body::empty(),
        };

        self.send(builder.body(body).unwrap()).await
    }

    async fn register(&self, name: &str, password: &str) -> TestResponse {
        self.request(
            Method::POST,
            "/auth/register",
            None,
            Some(json!({
                "email": format!("{name}@example.com"),
                "username": name,
                "password": password,
            })),
            &[],
        )
        .await
    }

    /// The access token of the "admin" account (an admin in tests), made on first use. Its
    /// address can't be registered once there are other accounts, so it gets it afterwards.
    async fn admin(&self) -> String {
        let _ = self.register("admin-to-be", "correct horse").await;
        sqlx::query(
            "update sys_users set email = 'admin@example.com', username = 'admin'
             where username = 'admin-to-be'
               and not exists (select 1 from sys_users where username = 'admin')",
        )
        .execute(&self.state.db)
        .await
        .unwrap();
        let res = self
            .request(
                Method::POST,
                "/auth/login",
                None,
                Some(json!({"email": "admin@example.com", "password": "correct horse"})),
                &[],
            )
            .await;
        assert_eq!(res.status, StatusCode::OK, "admin login: {:?}", res.json());
        res.json()["access_token"].as_str().unwrap().to_string()
    }

    /// Registers and logs in; returns (access_token, refresh_token).
    async fn user(&self, name: &str) -> (String, String) {
        let res = self.register(name, "correct horse").await;
        assert_eq!(res.status, StatusCode::OK, "register: {:?}", res.json());

        let res = self
            .request(
                Method::POST,
                "/auth/login",
                None,
                Some(json!({"email": format!("{name}@example.com"), "password": "correct horse"})),
                &[],
            )
            .await;
        assert_eq!(res.status, StatusCode::OK, "login: {:?}", res.json());

        let body = res.json();
        (
            body["access_token"].as_str().unwrap().to_string(),
            body["refresh_token"].as_str().unwrap().to_string(),
        )
    }

    async fn upload_chunk(
        &self,
        token: &str,
        file_name: &str,
        chunk_number: usize,
        total_chunks: usize,
        data: &[u8],
    ) -> TestResponse {
        self.upload_chunk_with_id(token, file_name, None, chunk_number, total_chunks, data)
            .await
    }

    async fn upload_chunk_with_id(
        &self,
        token: &str,
        file_name: &str,
        upload_id: Option<&str>,
        chunk_number: usize,
        total_chunks: usize,
        data: &[u8],
    ) -> TestResponse {
        self.upload_chunk_with_fields(
            token,
            file_name,
            upload_id,
            chunk_number,
            total_chunks,
            data,
            &[],
        )
        .await
    }

    /// Like `upload_chunk_with_id`, plus `extra` form fields (e.g. lastModified).
    #[allow(clippy::too_many_arguments)]
    async fn upload_chunk_with_fields(
        &self,
        token: &str,
        file_name: &str,
        upload_id: Option<&str>,
        chunk_number: usize,
        total_chunks: usize,
        data: &[u8],
        extra: &[(&str, &str)],
    ) -> TestResponse {
        let boundary = "test-boundary-7MA4YWxkTrZu0gW";
        let mut body = Vec::new();

        let mut fields = vec![
            ("fileName", file_name.to_string()),
            ("chunkNumber", chunk_number.to_string()),
            ("totalChunks", total_chunks.to_string()),
        ];
        if let Some(id) = upload_id {
            fields.push(("uploadId", id.to_string()));
        }
        fields.extend(extra.iter().map(|(k, v)| (*k, v.to_string())));

        for (name, value) in fields {
            body.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
                )
                .as_bytes(),
            );
        }

        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"chunk\"; filename=\"blob\"\r\nContent-Type: application/octet-stream\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(data);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let request = Request::builder()
            .method(Method::POST)
            .uri("/media")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap();

        self.send(request).await
    }

    /// Uploads `data` split into `parts` chunks, sending them in reverse order.
    async fn upload_file(&self, token: &str, file_name: &str, data: &[u8], parts: usize) {
        let chunk_len = data.len().div_ceil(parts);
        let chunks: Vec<&[u8]> = data.chunks(chunk_len).collect();
        assert_eq!(chunks.len(), parts);

        for (i, chunk) in chunks.iter().enumerate().rev() {
            let res = self.upload_chunk(token, file_name, i, parts, chunk).await;
            assert_eq!(res.status, StatusCode::OK, "chunk {i}: {:?}", res.json());
        }
    }

    async fn list(&self, token: &str) -> Value {
        let res = self
            .request(
                Method::POST,
                "/media/list",
                Some(token),
                Some(json!({})),
                &[],
            )
            .await;
        assert_eq!(res.status, StatusCode::OK, "list: {:?}", res.json());
        res.json()
    }

    async fn first_media_id(&self, token: &str) -> i64 {
        self.list(token).await["data"][0]["id"].as_i64().unwrap()
    }

    async fn trash(&self, token: &str) -> Value {
        let res = self
            .request(
                Method::POST,
                "/media/trash/list",
                Some(token),
                Some(json!({})),
                &[],
            )
            .await;
        assert_eq!(res.status, StatusCode::OK, "trash: {:?}", res.json());
        res.json()
    }

    /// Sends a request with no body and returns its status.
    async fn status(&self, method: Method, uri: &str, token: &str) -> StatusCode {
        self.request(method, uri, Some(token), None, &[])
            .await
            .status
    }
}

fn png_bytes() -> Vec<u8> {
    let img = image::RgbImage::from_fn(64, 48, |x, y| image::Rgb([x as u8 * 4, y as u8 * 5, 128]));
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

/// Without the server's own marker files.
fn files_under(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                found.extend(files_under(&path));
            } else if !path.ends_with(UPLOADS_MARKER) && !path.ends_with(BACKUP_MARKER) {
                found.push(path);
            }
        }
    }
    found
}

// ---------------------------------------------------------------- auth

#[sqlx::test(migrations = "./migrations")]
async fn register_login_and_self(pool: PgPool) {
    let app = test_app(pool);
    let (access, _) = app.user("alice").await;

    let res = app
        .request(Method::GET, "/user/self", Some(&access), None, &[])
        .await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.json()["username"], "alice");
}

impl TestApp {
    async fn login_status(&self, email: &str) -> StatusCode {
        let body = json!({"email": email, "password": "correct horse"});
        self.request(Method::POST, "/auth/login", None, Some(body), &[])
            .await
            .status
    }

    async fn register_as(&self, email: &str, username: &str) -> TestResponse {
        let body = json!({"email": email, "username": username, "password": "correct horse"});
        self.request(Method::POST, "/auth/register", None, Some(body), &[])
            .await
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn an_email_means_one_account_in_any_letter_case(pool: PgPool) {
    let app = test_app(pool);
    let res = app.register_as("Al.ice_1@Example.com", "alice").await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.json()["email"], "Al.ice_1@Example.com", "kept as typed");

    for email in [
        "Al.ice_1@Example.com",
        "al.ice_1@example.com",
        "AL.ICE_1@EXAMPLE.COM",
    ] {
        assert_eq!(app.login_status(email).await, StatusCode::OK, "{email}");
    }
    // Every character stands for itself.
    for email in [
        "al.iceX1@example.com",
        "%",
        "al%",
        "____________________",
        "al.ice\\_1@example.com",
    ] {
        let status = app.login_status(email).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{email}");
    }
    assert_eq!(
        app.register_as("al.iceX1@example.com", "x").await.status,
        StatusCode::OK
    );
    assert_eq!(
        app.login_status("al.ice_1@example.com").await,
        StatusCode::OK
    );
    assert_eq!(
        app.login_status("al._ce_1@example.com").await,
        StatusCode::UNAUTHORIZED
    );

    let res = app.register_as("al.ice_1@example.COM", "other").await;
    assert_eq!(res.status, StatusCode::CONFLICT);
    assert_eq!(res.json()["message"], "Email or username already in use");
}

#[sqlx::test(migrations = "./migrations")]
async fn only_the_listed_email_makes_an_admin(pool: PgPool) {
    let app = test_app(pool.clone());
    app.user("alice").await;
    let mut user =
        crate::user::services::UserService::find_user_by_id(&pool, id_of(&pool, "alice").await)
            .await
            .unwrap()
            .unwrap();
    let mut state = (*app.state).clone();
    state.admin_emails = vec!["kim@example.com".into()];

    for (email, admin) in [
        ("kim@example.com", true),
        ("KIM@Example.com", true),
        // The Kelvin sign, which lower-cases to a plain "k".
        ("\u{212a}im@example.com", false),
        ("tim@example.com", false),
    ] {
        user.email = email.into();
        assert_eq!(state.is_admin(&user), admin, "{email}");
    }
}

#[sqlx::test(migrations = false)]
async fn accounts_differing_only_in_case_stop_the_migration(pool: PgPool) {
    sqlx::migrate!()
        .run_to(20261226090000, &pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into users (email, username) values
         ('sam@example.com', 'a'), ('Sam@example.com', 'b'), ('other@example.com', 'c')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let [a, b] = ["a", "b"].map(|name| {
        sqlx::query_scalar::<_, i32>("select id from users where username = $1").bind(name)
    });
    let (a, b) = (
        a.fetch_one(&pool).await.unwrap(),
        b.fetch_one(&pool).await.unwrap(),
    );
    let users = count(&pool, "users").await;

    let error = crate::app::migrate(&pool).await.unwrap_err().to_string();
    assert!(error.contains(&format!("{a}, {b}")), "{error}");
    assert!(error.contains("letter case"), "{error}");
    assert!(!error.contains("sam@"), "no emails in the log: {error}");
    assert_eq!(count(&pool, "users").await, users);

    // Once one of them is changed, it goes on.
    sqlx::query("update users set email = 'sam2@example.com' where username = 'b'")
        .execute(&pool)
        .await
        .unwrap();
    crate::app::migrate(&pool).await.unwrap();
}

#[sqlx::test(migrations = "./migrations")]
async fn register_rejects_duplicates_and_bad_input(pool: PgPool) {
    let app = test_app(pool);
    app.user("alice").await;

    let res = app.register("alice", "another password").await;
    assert_eq!(res.status, StatusCode::CONFLICT);

    let res = app.register("bob", "short").await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);
}

#[sqlx::test(migrations = "./migrations")]
async fn wrong_password_is_unauthorized(pool: PgPool) {
    let app = test_app(pool);
    app.user("alice").await;

    let res = app
        .request(
            Method::POST,
            "/auth/login",
            None,
            Some(json!({"email": "alice@example.com", "password": "wrong password"})),
            &[],
        )
        .await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);
}

impl TestApp {
    async fn refresh(&self, token: &str) -> TestResponse {
        self.request(Method::POST, "/auth/refresh-tokens", Some(token), None, &[])
            .await
    }

    /// Refreshes and returns the new refresh token.
    async fn next_token(&self, token: &str) -> String {
        let res = self.refresh(token).await;
        assert_eq!(res.status, StatusCode::OK, "{:?}", res.json());
        res.json()["refresh_token"].as_str().unwrap().to_string()
    }

    async fn is_refused(&self, token: &str) -> bool {
        self.refresh(token).await.status == StatusCode::UNAUTHORIZED
    }

    async fn logout(&self, token: &str) {
        let res = self
            .request(Method::POST, "/auth/logout", Some(token), None, &[])
            .await;
        assert_eq!(res.status, StatusCode::NO_CONTENT);
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn a_refresh_token_works_until_its_replacement_is_used(pool: PgPool) {
    let app = test_app(pool);
    let (_, first) = app.user("alice").await;

    // The answer got lost, twice: the phone still has the old token.
    let lost = app.next_token(&first).await;
    app.next_token(&first).await;
    let second = app.next_token(&first).await;
    assert!(second != first && second != lost);

    // Using the replacement ends the one before it, and only that.
    let third = app.next_token(&second).await;
    assert!(app.is_refused(&first).await);
    let third_again = app.next_token(&second).await;
    app.next_token(&third).await;
    assert!(app.is_refused(&second).await);
    app.next_token(&third_again).await;
}

#[sqlx::test(migrations = "./migrations")]
async fn refreshing_twice_at_the_same_moment_signs_nobody_out(pool: PgPool) {
    let app = test_app(pool);
    let (_, mut token) = app.user("alice").await;

    // The phone app and its background task; either may save its answer last.
    for round in 0..10 {
        let (app_answer, task_answer) =
            tokio::join!(app.next_token(&token), app.next_token(&token));
        let (app_next, task_next) =
            tokio::join!(app.next_token(&app_answer), app.next_token(&task_answer));
        token = if round % 2 == 0 { app_next } else { task_next };
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn logout_ends_the_whole_sign_in_and_no_other(pool: PgPool) {
    let app = test_app(pool);
    let (_, first) = app.user("alice").await;
    let credentials = json!({"email": "alice@example.com", "password": "correct horse"});
    let res = app
        .request(Method::POST, "/auth/login", None, Some(credentials), &[])
        .await;
    let other_device = res.json()["refresh_token"].as_str().unwrap().to_string();

    // Two lines from one sign-in.
    let (one, two) = (app.next_token(&first).await, app.next_token(&first).await);
    let one_next = app.next_token(&one).await;
    let two_next = app.next_token(&two).await;

    app.logout(&one_next).await;
    for token in [&first, &one, &one_next, &two, &two_next] {
        assert!(app.is_refused(token).await);
    }
    app.next_token(&other_device).await;
}

/// A refresh token as versions before sign-in ids made them.
fn old_refresh_token(user_id: i32, exp: i64) -> String {
    let claims = json!({
        "sub": user_id, "exp": exp, "refresh": true, "jti": uuid::Uuid::new_v4().to_string(),
    });
    let key = jsonwebtoken::EncodingKey::from_secret(b"test-secret").unwrap();
    jsonwebtoken::encode(&jsonwebtoken::Header::default(), &claims, &key).unwrap()
}

async fn id_of(pool: &PgPool, username: &str) -> i32 {
    sqlx::query_scalar("select id from sys_users where username = $1")
        .bind(username)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrations = "./migrations")]
async fn tokens_from_before_sign_in_ids_keep_working(pool: PgPool) {
    let app = test_app(pool.clone());
    app.user("alice").await;
    let alice = id_of(&pool, "alice").await;
    let exp = chrono::Utc::now().timestamp() + 1000;

    let old = old_refresh_token(alice, exp);
    let lost = app.next_token(&old).await;
    let new = app.next_token(&old).await;
    let newer = app.next_token(&new).await;
    assert!(app.is_refused(&old).await);
    app.next_token(&newer).await;
    app.logout(&newer).await;
    for token in [&old, &lost, &new, &newer] {
        assert!(app.is_refused(token).await);
    }

    // Logging out with one that was never exchanged.
    let old = old_refresh_token(alice, exp);
    app.logout(&old).await;
    assert!(app.is_refused(&old).await);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_broken_database_is_not_a_bad_sign_in(pool: PgPool) {
    let app = test_app(pool.clone());
    let (access, refresh) = app.user("alice").await;
    let credentials = json!({"email": "alice@example.com", "password": "correct horse"});
    pool.close().await;

    for (method, uri, token, body) in [
        (Method::GET, "/auth/verify", Some(&access), None),
        (Method::POST, "/auth/refresh-tokens", Some(&refresh), None),
        (Method::POST, "/auth/logout", Some(&refresh), None),
        (Method::POST, "/auth/login", None, Some(credentials)),
    ] {
        let res = app
            .request(method, uri, token.map(|t| t.as_str()), body, &[])
            .await;
        assert_eq!(res.status, StatusCode::SERVICE_UNAVAILABLE, "{uri}");
        assert_eq!(res.json()["status"], 503);
        assert!(res.json()["message"].is_string());
    }
    // A bad token is still a bad token.
    assert!(app.is_refused("rubbish").await);
}

#[sqlx::test(migrations = false)]
async fn used_tokens_are_hashed_and_stay_refused(pool: PgPool) {
    // Before the migration that hashes them.
    let migrator = sqlx::migrate!();
    migrator.run_to(20261214090000, &pool).await.unwrap();
    let user: i32 = sqlx::query_scalar(
        "insert into users (email, username, password) values ('a@example.com', 'a', '')
         returning id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let now = chrono::Utc::now().timestamp();
    let (used, unused) = (
        old_refresh_token(user, now + 1000),
        old_refresh_token(user, now + 1001),
    );
    sqlx::query(
        "insert into refresh_tokens (user_id, refresh_token, expires_at)
         values ($1, $2, now() + interval '1 hour'), ($1, 'expired', now() - interval '3 days')",
    )
    .bind(user)
    .bind(&used)
    .execute(&pool)
    .await
    .unwrap();

    migrator.run(&pool).await.unwrap();
    let app = test_app(pool.clone());
    assert!(app.is_refused(&used).await);
    let new = app.next_token(&unused).await;
    app.next_token(&new).await;
    let stored: String = sqlx::query_scalar("select string_agg(t::text, ' ') from ended_tokens t")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(stored.contains(&sha256_hex(used.as_bytes())), "{stored}");
    for token in [&used, &unused, &new] {
        assert!(!stored.contains(token.as_str()), "{stored}");
    }

    // The clean-up removes only what has expired.
    let before = count(&pool, "ended_tokens").await;
    let removed = crate::auth::services::RefreshTokenService::delete_expired(&pool)
        .await
        .unwrap();
    assert_eq!(removed, 1);
    assert_eq!(count(&pool, "ended_tokens").await, before - 1);
    assert!(app.is_refused(&used).await);
}

/// The tables `users` and `refresh_tokens` got other names.
#[sqlx::test(migrations = false)]
async fn the_new_table_names_keep_every_account_signed_in(pool: PgPool) {
    const BEFORE: i64 = 20261229090000;
    let migrator = sqlx::migrate!();
    migrator.run_to(BEFORE, &pool).await.unwrap();
    let password = crate::auth::services::PasswordService::hash("correct horse")
        .await
        .unwrap();
    let alice: i32 = sqlx::query_scalar(
        "insert into users (email, username, password) values ('alice@example.com', 'alice', $1)
         returning id",
    )
    .bind(&password)
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into devices (user_id, device_key, name, platform) values ($1, 'k', 'Phone', 'ios')",
    )
    .bind(alice)
    .execute(&pool)
    .await
    .unwrap();
    let exp = chrono::Utc::now().timestamp() + 1000;
    let (ended, unused) = (
        old_refresh_token(alice, exp),
        old_refresh_token(alice, exp + 1),
    );
    sqlx::query("insert into refresh_tokens (user_id, token_hash, expires_at) values ($1, $2, now() + interval '1 hour')")
        .bind(alice)
        .bind(sha256_hex(ended.as_bytes()))
        .execute(&pool)
        .await
        .unwrap();
    let users = count(&pool, "users").await;

    migrator.run(&pool).await.unwrap();
    assert_eq!(count(&pool, "sys_users").await, users);
    assert_eq!(count(&pool, "ended_tokens").await, 1);
    let app = test_app(pool.clone());
    let res = app.try_login("alice@example.com", "correct horse").await;
    assert_eq!(res.status, StatusCode::OK);
    app.next_token(&unused).await;
    assert!(app.is_refused(&ended).await);
    let owner: i32 = sqlx::query_scalar(
        "select u.id from devices d join sys_users u on u.id = d.user_id where d.device_key = 'k'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(owner, alice);

    // And back.
    migrator.undo(&pool, BEFORE).await.unwrap();
    assert_eq!(count(&pool, "users").await, users);
    assert_eq!(count(&pool, "refresh_tokens").await, 1);
    let stored: String = sqlx::query_scalar("select password from users where id = $1")
        .bind(alice)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, password);
}

#[sqlx::test(migrations = "./migrations")]
async fn token_kinds_are_not_interchangeable(pool: PgPool) {
    let app = test_app(pool);
    let (access, refresh) = app.user("alice").await;

    let res = app
        .request(
            Method::POST,
            "/auth/refresh-tokens",
            Some(&access),
            None,
            &[],
        )
        .await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);

    let res = app
        .request(Method::GET, "/user/self", Some(&refresh), None, &[])
        .await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);
}

// ---------------------------------------------------------------- media

#[sqlx::test(migrations = "./migrations")]
async fn chunked_upload_assembles_file_and_lists_per_user(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;
    let (bob, _) = app.user("bob").await;

    let data: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
    app.upload_file(&alice, "notes.bin", &data, 3).await;

    let alice_list = app.list(&alice).await;
    assert_eq!(alice_list["pagination"]["total"], 1);
    assert_eq!(alice_list["data"].as_array().unwrap().len(), 1);

    let bob_list = app.list(&bob).await;
    assert_eq!(bob_list["pagination"]["total"], 0);
    assert!(bob_list["data"].as_array().unwrap().is_empty());

    let filepath = alice_list["data"][0]["filepath"].as_str().unwrap();
    assert_eq!(std::fs::read(filepath).unwrap(), data);

    // Temp chunks are cleaned up after assembly.
    let leftovers: Vec<_> = files_under(app.upload_dir.path())
        .into_iter()
        .filter(|p| p.to_string_lossy().contains("/temp/"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[sqlx::test(migrations = "./migrations")]
async fn upload_rejects_invalid_chunk_numbers(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;

    let res = app.upload_chunk(&alice, "a.bin", 3, 3, b"data").await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);

    let res = app.upload_chunk(&alice, "a.bin", 0, 0, b"data").await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);
}

#[sqlx::test(migrations = "./migrations")]
async fn upload_file_name_cannot_escape_user_dir(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;

    // Two chunks so the first request leaves a temp dir behind for inspection.
    let res = app
        .upload_chunk(&alice, "../../../escaped", 0, 2, b"first")
        .await;
    assert_eq!(res.status, StatusCode::OK);

    let root = app.upload_dir.path();
    let parent = root.parent().unwrap();
    assert!(!parent.join("escaped").exists());

    let res = app
        .upload_chunk(&alice, "../../../escaped", 1, 2, b"second")
        .await;
    assert_eq!(res.status, StatusCode::OK);

    for path in files_under(root) {
        assert!(path.starts_with(root), "{path:?} escaped {root:?}");
    }
    assert!(!parent.join("escaped").exists());

    let list = app.list(&alice).await;
    let stored = list["data"][0]["filename"].as_str().unwrap();
    assert!(!stored.contains('/'), "{stored}");
}

#[sqlx::test(migrations = "./migrations")]
async fn other_users_media_is_not_found(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;
    let (bob, _) = app.user("bob").await;

    app.upload_file(&alice, "photo.png", &png_bytes(), 1).await;
    let id = app.first_media_id(&alice).await;

    let cases = [
        (Method::GET, format!("/media/{id}"), None),
        (Method::GET, format!("/media/{id}/thumbnail"), None),
        (Method::GET, format!("/media/{id}/stream"), None),
        (
            Method::POST,
            format!("/media/{id}/download"),
            Some(json!({"chunk_size": 10, "offset": 0})),
        ),
    ];

    for (method, uri, body) in cases {
        let owner = app
            .request(method.clone(), &uri, Some(&alice), body.clone(), &[])
            .await;
        assert!(
            owner.status.is_success(),
            "{method} {uri} owner: {}",
            owner.status
        );

        let other = app
            .request(method.clone(), &uri, Some(&bob), body, &[])
            .await;
        assert_eq!(
            other.status,
            StatusCode::NOT_FOUND,
            "{method} {uri} other user"
        );
    }

    let missing = app
        .request(Method::GET, "/media/999999", Some(&alice), None, &[])
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[sqlx::test(migrations = "./migrations")]
async fn every_answer_has_the_security_headers(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;
    app.upload_file(&alice, "photo.png", &png_bytes(), 2).await;
    let id = app.first_media_id(&alice).await;
    let file = format!("/media/{id}/stream?original=true");

    for (method, uri, token, status) in [
        (Method::GET, "/api/health", None, StatusCode::OK),
        (Method::GET, &file, Some(alice.as_str()), StatusCode::OK),
        (Method::GET, &file, None, StatusCode::UNAUTHORIZED),
        (Method::GET, "/no-such-route", None, StatusCode::NOT_FOUND),
        (
            Method::PUT,
            "/api/health",
            None,
            StatusCode::METHOD_NOT_ALLOWED,
        ),
    ] {
        let res = app.request(method, uri, token, None, &[]).await;
        assert_eq!(res.status, status, "{uri}");
        let header = |name: &str| {
            let value = res.headers.get(name);
            value.map_or("", |value| value.to_str().unwrap())
        };
        assert_eq!(header("x-frame-options"), "DENY", "{uri}");
        assert_eq!(header("x-content-type-options"), "nosniff", "{uri}");
        assert_eq!(
            header("referrer-policy"),
            "strict-origin-when-cross-origin",
            "{uri}"
        );
        let policy = header("content-security-policy");
        assert!(policy.contains("frame-ancestors 'none'"), "{uri}: {policy}");
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn photo_upload_has_metadata_and_webp_thumbnail(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;

    app.upload_file(&alice, "photo.png", &png_bytes(), 2).await;
    let id = app.first_media_id(&alice).await;

    let detail = app
        .request(
            Method::GET,
            &format!("/media/{id}"),
            Some(&alice),
            None,
            &[],
        )
        .await;
    assert_eq!(detail.status, StatusCode::OK);
    let detail = detail.json();
    assert_eq!(detail["media_type"], "Photo");
    assert_eq!(detail["metadata"]["mime_type"], "image/png");
    assert_eq!(detail["metadata"]["width"], 64);
    assert_eq!(detail["metadata"]["original_filename"], "photo.png");

    let thumb = app
        .request(
            Method::GET,
            &format!("/media/{id}/thumbnail"),
            Some(&alice),
            None,
            &[],
        )
        .await;
    assert_eq!(thumb.status, StatusCode::OK);
    assert_eq!(thumb.headers[header::CONTENT_TYPE], "image/webp");
    assert_eq!(&thumb.body[8..12], b"WEBP");
}

#[sqlx::test(migrations = "./migrations")]
async fn download_chunk_is_bounded(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;

    let data: Vec<u8> = (0..1000u32).map(|i| (i % 256) as u8).collect();
    app.upload_file(&alice, "data.bin", &data, 1).await;
    let id = app.first_media_id(&alice).await;
    let uri = format!("/media/{id}/download");

    let res = app
        .request(
            Method::POST,
            &uri,
            Some(&alice),
            Some(json!({"chunk_size": 100, "offset": 950})),
            &[],
        )
        .await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(&res.body[..], &data[950..]);
    assert_eq!(res.headers[header::CONTENT_RANGE], "bytes 950-999/1000");

    let res = app
        .request(
            Method::POST,
            &uri,
            Some(&alice),
            Some(json!({"chunk_size": 100, "offset": 1000})),
            &[],
        )
        .await;
    assert_eq!(res.status, StatusCode::NO_CONTENT);

    let res = app
        .request(
            Method::POST,
            &uri,
            Some(&alice),
            Some(json!({"chunk_size": 1usize << 40, "offset": 0})),
            &[],
        )
        .await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);
}

#[sqlx::test(migrations = "./migrations")]
async fn stream_honours_ranges(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;

    let data: Vec<u8> = (0..1000u32).map(|i| (i % 256) as u8).collect();
    app.upload_file(&alice, "clip.bin", &data, 1).await;
    let id = app.first_media_id(&alice).await;
    let uri = format!("/media/{id}/stream");

    let full = app
        .request(Method::GET, &uri, Some(&alice), None, &[])
        .await;
    assert_eq!(full.status, StatusCode::OK);
    assert_eq!(&full.body[..], &data[..]);

    let open = app
        .request(
            Method::GET,
            &uri,
            Some(&alice),
            None,
            &[("range", "bytes=0-")],
        )
        .await;
    assert_eq!(open.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(open.body.len(), 1000);

    let head = app
        .request(
            Method::GET,
            &uri,
            Some(&alice),
            None,
            &[("range", "bytes=0-99")],
        )
        .await;
    assert_eq!(head.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(&head.body[..], &data[..100]);
    assert_eq!(head.headers[header::CONTENT_RANGE], "bytes 0-99/1000");

    let tail = app
        .request(
            Method::GET,
            &uri,
            Some(&alice),
            None,
            &[("range", "bytes=-10")],
        )
        .await;
    assert_eq!(tail.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(&tail.body[..], &data[990..]);

    let beyond = app
        .request(
            Method::GET,
            &uri,
            Some(&alice),
            None,
            &[("range", "bytes=5000-")],
        )
        .await;
    assert_eq!(beyond.status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(beyond.headers[header::CONTENT_RANGE], "bytes */1000");
}

#[sqlx::test(migrations = "./migrations")]
async fn list_validates_pagination(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;

    for body in [
        json!({"limit": 0}),
        json!({"limit": 1000}),
        json!({"offset": -1}),
    ] {
        let res = app
            .request(
                Method::POST,
                "/media/list",
                Some(&alice),
                Some(body.clone()),
                &[],
            )
            .await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{body}");
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn oversized_chunk_is_payload_too_large(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;

    let too_big = vec![0u8; app.state.max_chunk_bytes + 128 * 1024];
    let res = app.upload_chunk(&alice, "huge.bin", 0, 1, &too_big).await;
    assert_eq!(res.status, StatusCode::PAYLOAD_TOO_LARGE);
}

fn ffmpeg_available() -> bool {
    std::process::Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success())
}

#[sqlx::test(migrations = "./migrations")]
async fn video_upload_has_metadata_thumbnail_and_stream(pool: PgPool) {
    if !ffmpeg_available() {
        eprintln!("skipping: ffmpeg not on PATH");
        return;
    }

    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;

    let clip = app.upload_dir.path().join("source.mp4");
    let status = std::process::Command::new("ffmpeg")
        .args(["-y", "-hide_banner", "-loglevel", "error"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=25",
            "-t",
            "3",
        ])
        .args(["-pix_fmt", "yuv420p"])
        .arg(&clip)
        .status()
        .unwrap();
    assert!(status.success());
    let data = std::fs::read(&clip).unwrap();
    std::fs::remove_file(&clip).unwrap();

    app.upload_file(&alice, "clip.mp4", &data, 3).await;
    let id = app.first_media_id(&alice).await;

    // Generated during upload, before any thumbnail request.
    let thumbs: Vec<_> = files_under(app.upload_dir.path())
        .into_iter()
        .filter(|p| p.to_string_lossy().contains("/thumbnails/"))
        .collect();
    assert_eq!(thumbs.len(), 1, "{thumbs:?}");

    let detail = app
        .request(
            Method::GET,
            &format!("/media/{id}"),
            Some(&alice),
            None,
            &[],
        )
        .await
        .json();
    assert_eq!(detail["media_type"], "Video");
    assert_eq!(detail["metadata"]["width"], 320);
    assert_eq!(detail["metadata"]["height"], 240);
    assert_eq!(
        detail["metadata"]["duration"].as_f64().unwrap().round(),
        3.0
    );

    // Delete it to force on-demand regeneration.
    std::fs::remove_file(&thumbs[0]).unwrap();
    let thumb = app
        .request(
            Method::GET,
            &format!("/media/{id}/thumbnail"),
            Some(&alice),
            None,
            &[],
        )
        .await;
    assert_eq!(thumb.status, StatusCode::OK);
    assert_eq!(thumb.headers[header::CONTENT_TYPE], "image/webp");
    assert_eq!(&thumb.body[8..12], b"WEBP");

    let part = app
        .request(
            Method::GET,
            &format!("/media/{id}/stream"),
            Some(&alice),
            None,
            &[("range", "bytes=0-1023")],
        )
        .await;
    assert_eq!(part.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(part.headers[header::CONTENT_TYPE], "video/mp4");
    assert_eq!(&part.body[..], &data[..1024]);
}

// ---------------------------------------------------------------- users

#[sqlx::test(migrations = "./migrations")]
async fn users_can_only_see_and_delete_themselves(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;
    let (bob, _) = app.user("bob").await;

    let me = app
        .request(Method::GET, "/user/self", Some(&alice), None, &[])
        .await
        .json();
    let alice_id = me["id"].as_i64().unwrap();
    let alice_uuid = me["uuid"].as_str().unwrap().to_string();

    // Own account by id and uuid.
    let res = app
        .request(
            Method::GET,
            &format!("/user/id/{alice_id}"),
            Some(&alice),
            None,
            &[],
        )
        .await;
    assert_eq!(res.status, StatusCode::OK);
    let res = app
        .request(
            Method::GET,
            &format!("/user/uuid/{alice_uuid}"),
            Some(&alice),
            None,
            &[],
        )
        .await;
    assert_eq!(res.status, StatusCode::OK);

    // Someone else's account, and the seeded system users, are 404.
    for uri in [
        format!("/user/id/{alice_id}"),
        format!("/user/uuid/{alice_uuid}"),
        "/user/id/1".to_string(),
    ] {
        let res = app.request(Method::GET, &uri, Some(&bob), None, &[]).await;
        assert_eq!(res.status, StatusCode::NOT_FOUND, "GET {uri}");
    }

    let res = app
        .request(
            Method::DELETE,
            &format!("/user/id/{alice_id}"),
            Some(&bob),
            None,
            &[],
        )
        .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);

    // Alice is untouched by Bob's attempt.
    let res = app
        .request(Method::GET, "/user/self", Some(&alice), None, &[])
        .await;
    assert_eq!(res.status, StatusCode::OK);

    // Alice can delete her own account; her token stops working afterwards.
    let res = app
        .request(
            Method::DELETE,
            &format!("/user/id/{alice_id}"),
            Some(&alice),
            None,
            &[],
        )
        .await;
    assert_eq!(res.status, StatusCode::OK);
    assert!(!res.json()["deleted_at"].is_null());

    let res = app
        .request(Method::GET, "/user/self", Some(&alice), None, &[])
        .await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);
}

// ---------------------------------------------------------------- delete / logout / dedup

fn stored_media_files(root: &Path) -> Vec<std::path::PathBuf> {
    files_under(root)
        .into_iter()
        .filter(|p| {
            let s = p.to_string_lossy();
            !s.contains("/temp/") && !s.contains("/thumbnails/")
        })
        .collect()
}

fn thumbnail_files(root: &Path) -> Vec<std::path::PathBuf> {
    files_under(root)
        .into_iter()
        .filter(|p| p.to_string_lossy().contains("/thumbnails/"))
        .collect()
}

#[sqlx::test(migrations = "./migrations")]
async fn delete_moves_media_to_trash_and_restore_brings_it_back(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;
    let (bob, _) = app.user("bob").await;

    app.upload_file(&alice, "photo.png", &png_bytes(), 1).await;
    let id = app.first_media_id(&alice).await;

    let uri = format!("/media/{id}");
    assert_eq!(
        app.status(Method::DELETE, &uri, &bob).await,
        StatusCode::NOT_FOUND,
        "other user"
    );
    assert_eq!(
        app.status(Method::DELETE, &uri, &alice).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        app.status(Method::DELETE, &uri, &alice).await,
        StatusCode::NO_CONTENT,
        "trashing again is a no-op"
    );

    // Gone from the library, but the files are kept.
    assert_eq!(app.list(&alice).await["pagination"]["total"], 0);
    assert_eq!(stored_media_files(app.upload_dir.path()).len(), 1);
    assert_eq!(thumbnail_files(app.upload_dir.path()).len(), 1);

    let trash = app.trash(&alice).await;
    assert_eq!(trash["pagination"]["total"], 1);
    assert_eq!(trash["retention_days"], 30);
    assert_eq!(trash["data"][0]["id"].as_i64(), Some(id));
    assert!(trash["data"][0]["trashed_at"].is_string());
    assert_eq!(trash["data"][0]["media_metadata"]["mime_type"], "image/png");
    assert_eq!(app.trash(&bob).await["pagination"]["total"], 0);

    // Trashed media can still be viewed, so the trash can show it.
    let detail = app
        .request(Method::GET, &uri, Some(&alice), None, &[])
        .await;
    assert_eq!(detail.status, StatusCode::OK);
    assert!(detail.json()["trashed_at"].is_string());
    for kind in ["thumbnail", "preview", "stream"] {
        assert_eq!(
            app.status(Method::GET, &format!("{uri}/{kind}"), &alice)
                .await,
            StatusCode::OK,
            "{kind}"
        );
    }

    let restore = format!("{uri}/restore");
    assert_eq!(
        app.status(Method::POST, &restore, &bob).await,
        StatusCode::NOT_FOUND,
        "other user"
    );
    assert_eq!(
        app.status(Method::POST, &restore, &alice).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        app.status(Method::POST, &restore, &alice).await,
        StatusCode::NO_CONTENT,
        "restoring live media is a no-op"
    );

    assert_eq!(app.first_media_id(&alice).await, id);
    assert_eq!(app.trash(&alice).await["pagination"]["total"], 0);
    let detail = app
        .request(Method::GET, &uri, Some(&alice), None, &[])
        .await;
    assert_eq!(detail.json()["trashed_at"], Value::Null);
}

#[sqlx::test(migrations = "./migrations")]
async fn permanent_delete_only_applies_to_trashed_media(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;
    let (bob, _) = app.user("bob").await;

    app.upload_file(&alice, "photo.png", &png_bytes(), 1).await;
    let id = app.first_media_id(&alice).await;
    let uri = format!("/media/{id}");
    let permanent = format!("{uri}/permanent");

    assert_eq!(
        app.status(Method::DELETE, &permanent, &alice).await,
        StatusCode::CONFLICT,
        "live media must be trashed first"
    );
    assert_eq!(stored_media_files(app.upload_dir.path()).len(), 1);

    assert_eq!(
        app.status(Method::DELETE, &uri, &alice).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        app.status(Method::DELETE, &permanent, &bob).await,
        StatusCode::NOT_FOUND,
        "other user"
    );
    assert_eq!(
        app.status(Method::DELETE, &permanent, &alice).await,
        StatusCode::NO_CONTENT
    );

    assert!(stored_media_files(app.upload_dir.path()).is_empty());
    assert!(thumbnail_files(app.upload_dir.path()).is_empty());
    assert_eq!(app.trash(&alice).await["pagination"]["total"], 0);

    for (method, uri) in [
        (Method::GET, uri.clone()),
        (Method::GET, format!("{uri}/stream")),
        (Method::DELETE, uri.clone()),
        (Method::POST, format!("{uri}/restore")),
        (Method::DELETE, permanent.clone()),
    ] {
        assert_eq!(
            app.status(method.clone(), &uri, &alice).await,
            StatusCode::NOT_FOUND,
            "{method} {uri}"
        );
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn empty_trash_deletes_only_the_callers_trash(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;
    let (bob, _) = app.user("bob").await;

    let mut alice_ids = Vec::new();
    for seed in 1..=3 {
        let res = app
            .upload_chunk(&alice, &format!("a{seed}.png"), 0, 1, &png_variant(seed))
            .await;
        alice_ids.push(res.json()["media_id"].as_i64().unwrap());
    }
    let bob_id = app
        .upload_chunk(&bob, "b.png", 0, 1, &png_variant(9))
        .await
        .json()["media_id"]
        .as_i64()
        .unwrap();

    // Alice trashes two of three; Bob trashes his only file.
    for id in &alice_ids[..2] {
        app.status(Method::DELETE, &format!("/media/{id}"), &alice)
            .await;
    }
    app.status(Method::DELETE, &format!("/media/{bob_id}"), &bob)
        .await;

    let res = app
        .request(Method::DELETE, "/media/trash", Some(&alice), None, &[])
        .await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.json()["deleted"], 2);

    assert_eq!(app.trash(&alice).await["pagination"]["total"], 0);
    assert_eq!(app.list(&alice).await["pagination"]["total"], 1);
    assert_eq!(app.trash(&bob).await["pagination"]["total"], 1);
    // Alice's kept file and Bob's trashed file remain.
    assert_eq!(stored_media_files(app.upload_dir.path()).len(), 2);

    let res = app
        .request(Method::DELETE, "/media/trash", Some(&alice), None, &[])
        .await;
    assert_eq!(res.json()["deleted"], 0, "already empty");
}

#[sqlx::test(migrations = "./migrations")]
async fn expired_trash_is_purged(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;

    let mut ids = Vec::new();
    for seed in 1..=3 {
        let res = app
            .upload_chunk(&alice, &format!("p{seed}.png"), 0, 1, &png_variant(seed))
            .await;
        ids.push(res.json()["media_id"].as_i64().unwrap() as i32);
    }
    let (old, recent, live) = (ids[0], ids[1], ids[2]);

    for id in [old, recent] {
        app.status(Method::DELETE, &format!("/media/{id}"), &alice)
            .await;
    }
    sqlx::query("update media set trashed_at = now() - interval '31 days' where id = $1")
        .bind(old)
        .execute(&app.db)
        .await
        .unwrap();

    let cutoff = chrono::Utc::now() - chrono::Duration::days(30);
    let purged = crate::media::services::TrashService::purge_trashed_before(&app.db, cutoff)
        .await
        .unwrap();
    assert_eq!(purged, 1);
    let cleaned = crate::media::services::TrashService::remove_leftover_files(&app.state)
        .await
        .unwrap();
    assert_eq!(cleaned, 1);

    let trash = app.trash(&alice).await;
    assert_eq!(trash["pagination"]["total"], 1);
    assert_eq!(trash["data"][0]["id"].as_i64(), Some(recent as i64));
    assert_eq!(app.first_media_id(&alice).await, live as i64);
    assert_eq!(stored_media_files(app.upload_dir.path()).len(), 2);
    assert_eq!(thumbnail_files(app.upload_dir.path()).len(), 2);
    assert_eq!(
        app.status(Method::GET, &format!("/media/{old}"), &alice)
            .await,
        StatusCode::NOT_FOUND
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn logout_revokes_the_refresh_token(pool: PgPool) {
    let app = test_app(pool);
    let (access, refresh) = app.user("alice").await;

    let res = app
        .request(Method::POST, "/auth/logout", Some(&access), None, &[])
        .await;
    assert_eq!(
        res.status,
        StatusCode::UNAUTHORIZED,
        "needs the refresh token"
    );

    let res = app
        .request(Method::POST, "/auth/logout", Some(&refresh), None, &[])
        .await;
    assert_eq!(res.status, StatusCode::NO_CONTENT);

    let res = app
        .request(
            Method::POST,
            "/auth/refresh-tokens",
            Some(&refresh),
            None,
            &[],
        )
        .await;
    assert_eq!(
        res.status,
        StatusCode::UNAUTHORIZED,
        "revoked token refreshed"
    );

    let res = app
        .request(Method::POST, "/auth/logout", Some(&refresh), None, &[])
        .await;
    assert_eq!(res.status, StatusCode::NO_CONTENT, "logout is idempotent");
}

#[sqlx::test(migrations = "./migrations")]
async fn duplicate_uploads_are_not_stored_twice(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;
    let (bob, _) = app.user("bob").await;
    let png = png_bytes();

    let first = app.upload_chunk(&alice, "photo.png", 0, 1, &png).await;
    assert_eq!(first.status, StatusCode::OK);
    let first = first.json();
    assert_eq!(first["duplicate"], false);
    let original_id = first["media_id"].as_i64().unwrap();

    // Same bytes, different name, sent in two chunks.
    let half = png.len() / 2;
    let part = app
        .upload_chunk(&alice, "copy of photo.png", 1, 2, &png[half..])
        .await;
    assert_eq!(part.json()["media_id"], Value::Null, "not complete yet");
    let second = app
        .upload_chunk(&alice, "copy of photo.png", 0, 2, &png[..half])
        .await
        .json();
    assert_eq!(second["duplicate"], true);
    assert_eq!(second["message"], "Already backed up");
    assert_eq!(second["media_id"].as_i64(), Some(original_id));

    assert_eq!(app.list(&alice).await["pagination"]["total"], 1);
    assert_eq!(stored_media_files(app.upload_dir.path()).len(), 1);

    // Another user's identical file is theirs to keep.
    let other = app.upload_chunk(&bob, "photo.png", 0, 1, &png).await.json();
    assert_eq!(other["duplicate"], false);

    // Uploading a trashed file again takes it out of the trash.
    let uri = format!("/media/{original_id}");
    assert_eq!(
        app.status(Method::DELETE, &uri, &alice).await,
        StatusCode::NO_CONTENT
    );
    let again = app
        .upload_chunk(&alice, "photo.png", 0, 1, &png)
        .await
        .json();
    assert_eq!(again["duplicate"], true);
    assert_eq!(again["restored"], true);
    assert_eq!(again["message"], "Restored from trash");
    assert_eq!(again["media_id"].as_i64(), Some(original_id));
    assert_eq!(app.list(&alice).await["pagination"]["total"], 1);
    assert_eq!(app.trash(&alice).await["pagination"]["total"], 0);
    assert_eq!(
        stored_media_files(app.upload_dir.path()).len(),
        2,
        "alice + bob"
    );

    // Once permanently deleted, the same file is stored again as new media.
    assert_eq!(
        app.status(Method::DELETE, &uri, &alice).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        app.status(Method::DELETE, &format!("{uri}/permanent"), &alice)
            .await,
        StatusCode::NO_CONTENT
    );
    let fresh = app
        .upload_chunk(&alice, "photo.png", 0, 1, &png)
        .await
        .json();
    assert_eq!(fresh["duplicate"], false);
    assert_eq!(fresh["restored"], false);
    assert_ne!(fresh["media_id"].as_i64(), Some(original_id));
}

// ---------------------------------------------------------------- sorting

fn png_variant(seed: u8) -> Vec<u8> {
    let img = image::RgbImage::from_fn(32, 32, |x, y| image::Rgb([seed, x as u8 * 8, y as u8 * 8]));
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

#[sqlx::test(migrations = "./migrations")]
async fn list_sorts_by_date_taken_or_upload(pool: PgPool) {
    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;

    let mut ids = Vec::new();
    for (i, name) in ["a.png", "b.png", "c.png"].iter().enumerate() {
        let res = app
            .upload_chunk(&alice, name, 0, 1, &png_variant(i as u8 * 50))
            .await
            .json();
        ids.push(res["media_id"].as_i64().unwrap() as i32);
    }
    let (a, b, c) = (ids[0], ids[1], ids[2]);

    // a taken in 2020, b has no capture date (falls back to upload time), c in 2010.
    for (id, taken) in [
        (a, Some("2020-06-01 12:00:00")),
        (b, None),
        (c, Some("2010-01-01 08:00:00")),
    ] {
        sqlx::query(SET_TAKEN)
            .bind(id)
            .bind(taken)
            .execute(&pool)
            .await
            .unwrap();
    }

    let order = |body: Value| -> Vec<i32> {
        body["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_i64().unwrap() as i32)
            .collect()
    };

    let list = |sort: Option<&str>| {
        let body = match sort {
            Some(s) => json!({ "sort": s }),
            None => json!({}),
        };
        let app = &app;
        let alice = alice.clone();
        async move {
            let res = app
                .request(Method::POST, "/media/list", Some(&alice), Some(body), &[])
                .await;
            assert_eq!(res.status, StatusCode::OK);
            res.json()
        }
    };

    assert_eq!(
        order(list(None).await),
        vec![b, a, c],
        "default is date taken"
    );
    assert_eq!(order(list(Some("taken")).await), vec![b, a, c]);
    assert_eq!(order(list(Some("uploaded")).await), vec![c, b, a]);

    // Pagination follows the same order.
    let page2 = app
        .request(
            Method::POST,
            "/media/list",
            Some(&alice),
            Some(json!({"limit": 2, "offset": 2})),
            &[],
        )
        .await
        .json();
    assert_eq!(order(page2), vec![c]);

    let bad = app
        .request(
            Method::POST,
            "/media/list",
            Some(&alice),
            Some(json!({"sort": "random"})),
            &[],
        )
        .await;
    assert!(bad.status.is_client_error(), "{}", bad.status);
}

// ---------------------------------------------------------------- upload ids

#[sqlx::test(migrations = "./migrations")]
async fn concurrent_same_name_uploads_with_ids_do_not_mix(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;

    // Two different files that share a name and chunk count, e.g. IMG_0001.jpg
    // from two phones, uploaded at the same time with interleaved chunks.
    let first = png_variant(10);
    let second = png_variant(200);
    let (f_half, s_half) = (first.len() / 2, second.len() / 2);

    let steps = [
        ("phone-a", 0, &first[..f_half]),
        ("phone-b", 0, &second[..s_half]),
        ("phone-a", 1, &first[f_half..]),
        ("phone-b", 1, &second[s_half..]),
    ];

    let mut completed = Vec::new();
    for (id, chunk, data) in steps {
        let res = app
            .upload_chunk_with_id(&alice, "IMG_0001.png", Some(id), chunk, 2, data)
            .await;
        assert_eq!(
            res.status,
            StatusCode::OK,
            "{id} chunk {chunk}: {:?}",
            res.json()
        );
        if let Some(media_id) = res.json()["media_id"].as_i64() {
            completed.push((id, media_id));
        }
    }

    assert_eq!(completed.len(), 2, "both uploads complete: {completed:?}");

    let list = app.list(&alice).await;
    assert_eq!(list["pagination"]["total"], 2);

    for (id, expected) in [("phone-a", &first), ("phone-b", &second)] {
        let media_id = completed.iter().find(|(c, _)| *c == id).unwrap().1;
        let item = list["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"].as_i64() == Some(media_id))
            .unwrap();
        let stored = std::fs::read(item["filepath"].as_str().unwrap()).unwrap();
        assert_eq!(&stored, expected, "{id} stored intact");
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn invalid_upload_id_is_rejected(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;

    for bad in ["../etc", "has space", "", &"x".repeat(129)] {
        let res = app
            .upload_chunk_with_id(&alice, "a.png", Some(bad), 0, 1, &png_variant(1))
            .await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "uploadId {bad:?}");
    }
}

// ---------------------------------------------------------------- iPhone formats

/// A 64x48 JPEG whose EXIF says "rotate 90° clockwise to display" (orientation 6),
/// as phones write for portrait shots.
fn jpeg_with_orientation_6() -> Vec<u8> {
    let img = image::RgbImage::from_fn(64, 48, |x, _| image::Rgb([x as u8 * 4, 0, 0]));
    let mut jpeg = std::io::Cursor::new(Vec::new());
    img.write_to(&mut jpeg, image::ImageFormat::Jpeg).unwrap();
    let jpeg = jpeg.into_inner();

    // Little-endian TIFF with one IFD0 entry: Orientation (0x0112), SHORT, 1, value 6.
    let mut tiff = b"II*\0".to_vec();
    tiff.extend(8u32.to_le_bytes());
    tiff.extend(1u16.to_le_bytes());
    tiff.extend(0x0112u16.to_le_bytes());
    tiff.extend(3u16.to_le_bytes());
    tiff.extend(1u32.to_le_bytes());
    tiff.extend(6u32.to_le_bytes());
    tiff.extend(0u32.to_le_bytes());

    let mut app1 = b"Exif\0\0".to_vec();
    app1.extend(tiff);

    let mut out = jpeg[..2].to_vec(); // SOI
    out.extend([0xFF, 0xE1]);
    out.extend(((app1.len() + 2) as u16).to_be_bytes());
    out.extend(app1);
    out.extend(&jpeg[2..]);
    out
}

#[sqlx::test(migrations = "./migrations")]
async fn portrait_jpeg_thumbnail_is_upright_and_preview_is_original(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;
    let jpeg = jpeg_with_orientation_6();

    let id = app
        .upload_chunk(&alice, "portrait.jpg", 0, 1, &jpeg)
        .await
        .json()["media_id"]
        .as_i64()
        .unwrap();

    let thumb = app
        .request(
            Method::GET,
            &format!("/media/{id}/thumbnail"),
            Some(&alice),
            None,
            &[],
        )
        .await;
    assert_eq!(thumb.status, StatusCode::OK);
    let thumb = image::load_from_memory(&thumb.body).unwrap();
    assert!(
        thumb.height() > thumb.width(),
        "stored 64x48 with orientation 6 must display as portrait, got {}x{}",
        thumb.width(),
        thumb.height()
    );

    // Browsers display JPEG (and honour EXIF orientation) themselves.
    let preview = app
        .request(
            Method::GET,
            &format!("/media/{id}/preview"),
            Some(&alice),
            None,
            &[],
        )
        .await;
    assert_eq!(preview.status, StatusCode::OK);
    assert_eq!(preview.headers[header::CONTENT_TYPE], "image/jpeg");
    assert_eq!(&preview.body[..], &jpeg[..]);
}

#[sqlx::test(migrations = "./migrations")]
async fn heic_photo_gets_metadata_thumbnail_and_jpeg_preview(pool: PgPool) {
    if !ffmpeg_available() {
        eprintln!("skipping: ffmpeg not on PATH");
        return;
    }

    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;
    let heic = std::fs::read("tests/fixtures/iphone_grid_1024x768.heic").unwrap();

    let id = app
        .upload_chunk(&alice, "IMG_0001.HEIC", 0, 1, &heic)
        .await
        .json()["media_id"]
        .as_i64()
        .unwrap();

    let detail = app
        .request(
            Method::GET,
            &format!("/media/{id}"),
            Some(&alice),
            None,
            &[],
        )
        .await
        .json();
    assert_eq!(detail["media_type"], "Photo");
    assert_eq!(detail["metadata"]["mime_type"], "image/heif");
    assert_eq!(detail["metadata"]["width"], 1024);
    assert_eq!(detail["metadata"]["height"], 768);
    // The camera's clock time; the file has no time zone, so the moment
    // depends on DEFAULT_TIMEZONE.
    assert_eq!(detail["metadata"]["taken_at_local"], "2024-08-17T19:05:00");
    assert_eq!(detail["metadata"]["taken_at_source"], "exif_local");
    assert!(detail["metadata"]["taken_at"].is_string());

    // The preview was made at upload time, not on first request.
    let previews: Vec<_> = files_under(app.upload_dir.path())
        .into_iter()
        .filter(|p| p.to_string_lossy().contains("/previews/"))
        .collect();
    assert_eq!(previews.len(), 1, "{previews:?}");

    let thumb = app
        .request(
            Method::GET,
            &format!("/media/{id}/thumbnail"),
            Some(&alice),
            None,
            &[],
        )
        .await;
    assert_eq!(thumb.status, StatusCode::OK);
    let thumb = image::load_from_memory(&thumb.body).unwrap();
    assert_eq!(
        (thumb.width(), thumb.height()),
        (400, 300),
        "whole grid, not one tile"
    );

    let preview = app
        .request(
            Method::GET,
            &format!("/media/{id}/preview"),
            Some(&alice),
            None,
            &[],
        )
        .await;
    assert_eq!(preview.status, StatusCode::OK);
    assert_eq!(preview.headers[header::CONTENT_TYPE], "image/jpeg");
    let decoded =
        image::load_from_memory_with_format(&preview.body, image::ImageFormat::Jpeg).unwrap();
    assert_eq!((decoded.width(), decoded.height()), (1024, 768));

    // The original is still downloadable unchanged.
    let original = app
        .request(
            Method::GET,
            &format!("/media/{id}/stream"),
            Some(&alice),
            None,
            &[],
        )
        .await;
    assert_eq!(&original.body[..], &heic[..]);

    // Trashing keeps the preview; deleting permanently removes it too.
    let has_preview = |app: &TestApp| {
        files_under(app.upload_dir.path())
            .iter()
            .any(|p| p.to_string_lossy().contains("/previews/"))
    };
    let uri = format!("/media/{id}");
    assert_eq!(
        app.status(Method::DELETE, &uri, &alice).await,
        StatusCode::NO_CONTENT
    );
    assert!(has_preview(&app));
    assert_eq!(
        app.status(Method::DELETE, &format!("{uri}/permanent"), &alice)
            .await,
        StatusCode::NO_CONTENT
    );
    assert!(
        files_under(app.upload_dir.path())
            .iter()
            .all(|p| !p.to_string_lossy().contains("/previews/"))
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn preview_is_only_for_photos(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;
    let (bob, _) = app.user("bob").await;

    let id = app
        .upload_chunk(&alice, "notes.bin", 0, 1, b"not an image")
        .await
        .json()["media_id"]
        .as_i64()
        .unwrap();
    let res = app
        .request(
            Method::GET,
            &format!("/media/{id}/preview"),
            Some(&alice),
            None,
            &[],
        )
        .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);

    let photo = app
        .upload_chunk(&alice, "p.png", 0, 1, &png_variant(3))
        .await
        .json()["media_id"]
        .as_i64()
        .unwrap();
    let res = app
        .request(
            Method::GET,
            &format!("/media/{photo}/preview"),
            Some(&bob),
            None,
            &[],
        )
        .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND, "other user");
}

// ---------------------------------------------------------------- check-hashes

fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    crate::utility::hex::to_hex(&Sha256::digest(data))
}

#[sqlx::test(migrations = "./migrations")]
async fn check_hashes_reports_only_the_callers_live_media(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;
    let (bob, _) = app.user("bob").await;

    let kept = png_variant(1);
    let deleted = png_variant(2);
    let never_uploaded = png_variant(3);

    let kept_id = app
        .upload_chunk(&alice, "kept.png", 0, 1, &kept)
        .await
        .json()["media_id"]
        .as_i64()
        .unwrap();
    let deleted_id = app
        .upload_chunk(&alice, "gone.png", 0, 1, &deleted)
        .await
        .json()["media_id"]
        .as_i64()
        .unwrap();
    let res = app
        .request(
            Method::DELETE,
            &format!("/media/{deleted_id}"),
            Some(&alice),
            None,
            &[],
        )
        .await;
    assert_eq!(res.status, StatusCode::NO_CONTENT);

    let hashes = json!({ "hashes": [
        sha256_hex(&kept),
        sha256_hex(&deleted),
        sha256_hex(&never_uploaded),
        sha256_hex(&kept),
    ]});

    let res = app
        .request(
            Method::POST,
            "/media/check-hashes",
            Some(&alice),
            Some(hashes.clone()),
            &[],
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json());
    assert_eq!(
        res.json()["existing"],
        json!([{ "hash": sha256_hex(&kept), "media_id": kept_id }])
    );

    // Bob has none of Alice's files.
    let res = app
        .request(
            Method::POST,
            "/media/check-hashes",
            Some(&bob),
            Some(hashes),
            &[],
        )
        .await;
    assert_eq!(res.json()["existing"], json!([]));

    let res = app
        .request(
            Method::POST,
            "/media/check-hashes",
            Some(&alice),
            Some(json!({ "hashes": [] })),
            &[],
        )
        .await;
    assert_eq!(res.json()["existing"], json!([]));
}

#[sqlx::test(migrations = "./migrations")]
async fn check_hashes_can_report_what_the_user_removed(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;
    let (bob, _) = app.user("bob").await;

    let upload = |token: String, name: &'static str, data: Vec<u8>| {
        let app = &app;
        async move {
            app.upload_chunk(&token, name, 0, 1, &data).await.json()["media_id"]
                .as_i64()
                .unwrap()
        }
    };
    let (kept, trashed, purged, twin, unknown) = (
        png_variant(11),
        png_variant(12),
        png_variant(13),
        png_variant(14),
        png_variant(15),
    );
    let kept_id = upload(alice.clone(), "kept.png", kept.clone()).await;
    let trashed_id = upload(alice.clone(), "trashed.png", trashed.clone()).await;
    let purged_id = upload(alice.clone(), "purged.png", purged.clone()).await;
    let twin_id = upload(alice.clone(), "twin.png", twin.clone()).await;
    upload(bob.clone(), "bobs.png", unknown.clone()).await;

    for id in [trashed_id, purged_id, twin_id] {
        assert_eq!(
            app.status(Method::DELETE, &format!("/media/{id}"), &alice)
                .await,
            StatusCode::NO_CONTENT
        );
    }
    assert_eq!(
        app.status(
            Method::DELETE,
            &format!("/media/{purged_id}/permanent"),
            &alice
        )
        .await,
        StatusCode::NO_CONTENT
    );
    // The twin is trashed, but an identical file is still live: not removed.
    // (Uploading it again would restore the trashed one, so it's re-added
    // through the database instead.)
    let twin_again = sqlx::query_scalar!(
        "insert into media (user_id, filename, filepath, media_type)
         select user_id, 'twin2.png', filepath, media_type from media where id = $1
         returning id",
        twin_id as i32
    )
    .fetch_one(&app.db)
    .await
    .unwrap();
    sqlx::query!(
        "insert into media_metadata (media_id, hash, mime_type)
         select $1, hash, mime_type from media_metadata where media_id = $2",
        twin_again,
        twin_id as i32
    )
    .execute(&app.db)
    .await
    .unwrap();

    let all = [&kept, &trashed, &purged, &twin, &unknown].map(|d| sha256_hex(d));
    let check = |body: Value| {
        let app = &app;
        let alice = alice.clone();
        async move {
            let res = app
                .request(
                    Method::POST,
                    "/media/check-hashes",
                    Some(&alice),
                    Some(body),
                    &[],
                )
                .await;
            assert_eq!(res.status, StatusCode::OK, "{:?}", res.json());
            res.json()
        }
    };

    // Without the flag the response is as before: no `removed` at all.
    let plain = check(json!({ "hashes": all })).await;
    assert!(plain.get("removed").is_none(), "{plain}");

    let res = check(json!({ "hashes": all, "include_removed": true })).await;
    let mut expected_removed = vec![sha256_hex(&trashed), sha256_hex(&purged)];
    expected_removed.sort();
    assert_eq!(res["removed"], json!(expected_removed));
    let existing: Vec<_> = res["existing"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["media_id"].as_i64().unwrap())
        .collect();
    assert_eq!(existing.len(), 2, "{res}");
    assert!(existing.contains(&kept_id));
    assert!(existing.contains(&(twin_again as i64)));

    // Restoring takes it off the removed list.
    assert_eq!(
        app.status(
            Method::POST,
            &format!("/media/{trashed_id}/restore"),
            &alice
        )
        .await,
        StatusCode::NO_CONTENT
    );
    let res = check(json!({ "hashes": all, "include_removed": true })).await;
    assert_eq!(res["removed"], json!([sha256_hex(&purged)]));
}

#[sqlx::test(migrations = "./migrations")]
async fn check_hashes_validates_input(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;

    let upper = sha256_hex(b"x").to_uppercase();
    let too_many: Vec<String> = (0..501)
        .map(|i| sha256_hex(&[i as u8, (i >> 8) as u8]))
        .collect();

    for body in [
        json!({ "hashes": ["abc"] }),
        json!({ "hashes": [upper] }),
        json!({ "hashes": ["'; drop table media; --"] }),
        json!({ "hashes": too_many }),
    ] {
        let res = app
            .request(
                Method::POST,
                "/media/check-hashes",
                Some(&alice),
                Some(body),
                &[],
            )
            .await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST);
    }

    let res = app
        .request(
            Method::POST,
            "/media/check-hashes",
            None,
            Some(json!({ "hashes": [] })),
            &[],
        )
        .await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);
}

// ---------------------------------------------------------------- storage

impl TestApp {
    async fn storage_status(&self, token: &str) -> Value {
        let res = self
            .request(Method::GET, "/storage/status", Some(token), None, &[])
            .await;
        assert_eq!(res.status, StatusCode::OK, "status: {:?}", res.json());
        res.json()
    }

    /// Starts a scan (as the admin) and waits for it to finish; returns the
    /// final status as `token`'s user sees it.
    async fn scan(&self, token: &str) -> Value {
        let admin = self.admin().await;
        let res = self
            .request(Method::POST, "/storage/scan", Some(&admin), None, &[])
            .await;
        assert_eq!(res.status, StatusCode::ACCEPTED, "scan: {:?}", res.json());
        let scan_id = res.json()["scan_id"].clone();

        for _ in 0..200 {
            let status = self.storage_status(token).await;
            if status["scan"]["running"].is_null() && status["scan"]["last"]["id"] == scan_id {
                return status;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("scan {scan_id} did not finish");
    }

    async fn stored_path(&self, media_id: i64) -> std::path::PathBuf {
        sqlx::query_scalar::<_, String>("select filepath from media where id = $1")
            .bind(media_id as i32)
            .fetch_one(&self.db)
            .await
            .unwrap()
            .into()
    }

    async fn upload_one(&self, token: &str, name: &str, data: &[u8]) -> Value {
        let res = self.upload_chunk(token, name, 0, 1, data).await;
        assert_eq!(res.status, StatusCode::OK, "{name}: {:?}", res.json());
        res.json()
    }
}

fn set_age(path: &Path, age: std::time::Duration) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - age)
        .unwrap();
}

#[sqlx::test(migrations = "./migrations")]
async fn integrity_scan_finds_damaged_files_and_reupload_repairs_them(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;
    let (bob, _) = app.user("bob").await;

    let (ok, damaged, missing, trashed) = (
        png_variant(1),
        png_variant(2),
        png_variant(3),
        png_variant(4),
    );
    let ok_id = app.upload_one(&alice, "ok.png", &ok).await["media_id"]
        .as_i64()
        .unwrap();
    let damaged_id = app.upload_one(&alice, "damaged.png", &damaged).await["media_id"]
        .as_i64()
        .unwrap();
    let missing_id = app.upload_one(&alice, "missing.png", &missing).await["media_id"]
        .as_i64()
        .unwrap();
    let trashed_id = app.upload_one(&alice, "trashed.png", &trashed).await["media_id"]
        .as_i64()
        .unwrap();
    app.upload_one(&bob, "bob.png", &png_variant(5)).await;
    assert_eq!(
        app.status(Method::DELETE, &format!("/media/{trashed_id}"), &alice)
            .await,
        StatusCode::NO_CONTENT
    );

    // Same size, one byte flipped: only the checksum can tell.
    let damaged_path = app.stored_path(damaged_id).await;
    let mut bytes = std::fs::read(&damaged_path).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    std::fs::write(&damaged_path, &bytes).unwrap();
    std::fs::remove_file(app.stored_path(missing_id).await).unwrap();
    std::fs::remove_file(app.stored_path(trashed_id).await).unwrap();

    let alice_dir = app.stored_path(ok_id).await.parent().unwrap().to_path_buf();
    let orphan = alice_dir.join("left-behind.jpg");
    std::fs::write(&orphan, b"stray").unwrap();
    set_age(&orphan, std::time::Duration::from_secs(2 * 60 * 60));
    // Too new to be an orphan (it could be an upload in progress), and hidden.
    std::fs::write(alice_dir.join("just-written.jpg"), b"new").unwrap();
    std::fs::write(alice_dir.join(".DS_Store"), b"mac").unwrap();
    set_age(
        &alice_dir.join(".DS_Store"),
        std::time::Duration::from_secs(2 * 60 * 60),
    );

    // Before any scan: no results, and nothing is reported.
    let status = app.storage_status(&alice).await;
    assert!(status["scan"]["last"].is_null(), "{status}");
    assert_eq!(status["issues"]["items"], json!([]));
    assert_eq!(status["library"]["items"], 4);
    assert!(
        status["disk"]["total_bytes"].as_u64().unwrap() > 0,
        "{status}"
    );

    // Only one scan at a time; a scan left running by a crash is cleared at startup.
    sqlx::query("insert into integrity_scans default values")
        .execute(&app.db)
        .await
        .unwrap();
    let admin = app.admin().await;
    assert_eq!(
        app.status(Method::POST, "/storage/scan", &admin).await,
        StatusCode::CONFLICT
    );
    let reset = crate::storage::services::IntegrityService::mark_interrupted(&app.db)
        .await
        .unwrap();
    assert_eq!(reset, 1);

    let status = app.scan(&alice).await;
    let scan = &status["scan"]["last"];
    assert_eq!(scan["status"], "completed", "{status}");
    assert_eq!(scan["total"], 5, "every user's media is checked");
    assert_eq!(scan["checked"], 5);
    assert_eq!(status["scan"]["last_completed_at"], scan["finished_at"]);

    let issues = &status["issues"];
    assert_eq!(issues["missing"], 2, "{issues}");
    assert_eq!(issues["corrupted"], 1, "{issues}");
    assert_eq!(issues["orphan"], 1, "{issues}");
    let summary: Vec<(String, Value, String, bool)> = issues["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            (
                i["kind"].as_str().unwrap().to_string(),
                i["media_id"].clone(),
                i["name"].as_str().unwrap().to_string(),
                i["in_trash"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (
                "corrupted".into(),
                json!(damaged_id),
                "damaged.png".into(),
                false
            ),
            (
                "missing".into(),
                json!(missing_id),
                "missing.png".into(),
                false
            ),
            (
                "missing".into(),
                json!(trashed_id),
                "trashed.png".into(),
                true
            ),
            (
                "orphan".into(),
                Value::Null,
                "left-behind.jpg".into(),
                false
            ),
        ]
    );
    let detail = issues["items"][0]["detail"].as_str().unwrap();
    assert!(detail.contains("checksum"), "{detail}");
    let paths = serde_json::to_string(issues).unwrap();
    assert!(
        !paths.contains(&*alice_dir.to_string_lossy()),
        "server paths stay private"
    );

    // Bob's files are fine and he never sees Alice's.
    let bob_status = app.storage_status(&bob).await;
    assert_eq!(bob_status["issues"]["items"], json!([]));
    assert_eq!(bob_status["issues"]["missing"], 0);

    // Bulk upload must not skip the damaged files as "already backed up".
    let res = app
        .request(
            Method::POST,
            "/media/check-hashes",
            Some(&alice),
            Some(
                json!({ "hashes": [sha256_hex(&ok), sha256_hex(&damaged), sha256_hex(&missing)] }),
            ),
            &[],
        )
        .await;
    assert_eq!(
        res.json()["existing"],
        json!([{ "hash": sha256_hex(&ok), "media_id": ok_id }])
    );

    // Uploading the same files again repairs them in place.
    let res = app.upload_one(&alice, "damaged again.png", &damaged).await;
    assert_eq!(res["media_id"], json!(damaged_id));
    assert_eq!(res["duplicate"], true);
    assert_eq!(res["repaired"], true, "{res}");
    assert_eq!(res["message"], "Repaired the stored copy");
    assert_eq!(std::fs::read(&damaged_path).unwrap(), damaged);

    let res = app.upload_one(&alice, "missing.png", &missing).await;
    assert_eq!(res["repaired"], true, "{res}");
    assert_eq!(
        std::fs::read(app.stored_path(missing_id).await).unwrap(),
        missing
    );

    let res = app.upload_one(&alice, "trashed.png", &trashed).await;
    assert_eq!(res["repaired"], true, "{res}");
    assert_eq!(res["restored"], true, "{res}");

    let res = app.upload_one(&alice, "ok.png", &ok).await;
    assert_eq!(res["repaired"], false);
    assert_eq!(res["message"], "Already backed up");

    // The repaired items drop off the report straight away.
    let status = app.storage_status(&alice).await;
    assert_eq!(status["issues"]["missing"], 0, "{status}");
    assert_eq!(status["issues"]["corrupted"], 0, "{status}");
    assert_eq!(status["issues"]["orphan"], 1);

    // Thumbnails still work for the repaired files.
    assert_eq!(
        app.status(
            Method::GET,
            &format!("/media/{damaged_id}/thumbnail"),
            &alice
        )
        .await,
        StatusCode::OK
    );

    // A fresh scan agrees; the stray file is reported until someone removes it.
    let status = app.scan(&alice).await;
    assert_eq!(status["issues"]["missing"], 0, "{status}");
    assert_eq!(status["issues"]["corrupted"], 0);
    assert_eq!(status["issues"]["orphan"], 1);
    let scans: i64 = sqlx::query_scalar("select count(distinct scan_id) from integrity_issues")
        .fetch_one(&app.db)
        .await
        .unwrap();
    assert_eq!(scans, 1, "only the latest scan's issues are kept");
}

#[sqlx::test(migrations = "./migrations")]
async fn permanently_deleted_media_is_not_reported(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;

    let id = app.upload_one(&alice, "a.png", &png_variant(1)).await["media_id"]
        .as_i64()
        .unwrap();
    std::fs::remove_file(app.stored_path(id).await).unwrap();
    assert_eq!(app.scan(&alice).await["issues"]["missing"], 1);

    app.status(Method::DELETE, &format!("/media/{id}"), &alice)
        .await;
    assert_eq!(
        app.status(Method::DELETE, &format!("/media/{id}/permanent"), &alice)
            .await,
        StatusCode::NO_CONTENT
    );

    let status = app.storage_status(&alice).await;
    assert_eq!(status["issues"]["missing"], 0, "{status}");
    assert_eq!(status["issues"]["items"], json!([]));
}

#[sqlx::test(migrations = "./migrations")]
async fn uploads_are_refused_when_the_disk_is_nearly_full(pool: PgPool) {
    let app = test_app_with_min_free(pool, u64::MAX / 2);
    let (alice, _) = app.user("alice").await;

    let res = app.upload_chunk(&alice, "a.png", 0, 1, &png_bytes()).await;
    assert_eq!(
        res.status,
        StatusCode::INSUFFICIENT_STORAGE,
        "{:?}",
        res.json()
    );
    assert!(
        res.json()["message"]
            .as_str()
            .unwrap()
            .contains("storage space"),
        "{:?}",
        res.json()
    );
    assert!(files_under(app.upload_dir.path()).is_empty());

    let status = app.storage_status(&alice).await;
    assert_eq!(status["disk"]["uploads_blocked"], true, "{status}");
}

// ---------------------------------------------------------------- favourites & albums

impl TestApp {
    async fn json(
        &self,
        method: Method,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> TestResponse {
        self.request(method, uri, Some(token), body, &[]).await
    }

    /// Ids from a media list response, in order.
    fn ids(list: &Value) -> Vec<i64> {
        list["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_i64().unwrap())
            .collect()
    }

    async fn favourites(&self, token: &str) -> Vec<i64> {
        Self::ids(
            &self
                .list_with(token, "/media/list", json!({ "favorites": true }))
                .await,
        )
    }

    async fn list_with(&self, token: &str, uri: &str, body: Value) -> Value {
        let res = self.json(Method::POST, uri, token, Some(body)).await;
        assert_eq!(res.status, StatusCode::OK, "{uri}: {:?}", res.json());
        res.json()
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn favourites_can_be_set_filtered_and_cleared(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;
    let (bob, _) = app.user("bob").await;

    let a = app.upload_one(&alice, "a.png", &png_variant(1)).await["media_id"]
        .as_i64()
        .unwrap();
    let b = app.upload_one(&alice, "b.png", &png_variant(2)).await["media_id"]
        .as_i64()
        .unwrap();

    assert_eq!(app.favourites(&alice).await, Vec::<i64>::new());

    let uri = format!("/media/{a}/favorite");
    assert_eq!(
        app.status(Method::POST, &uri, &alice).await,
        StatusCode::NO_CONTENT
    );
    let first = app
        .json(Method::GET, &format!("/media/{a}"), &alice, None)
        .await
        .json()["favorited_at"]
        .clone();
    assert!(first.is_string(), "{first}");

    // Idempotent: favouriting again keeps the original time.
    assert_eq!(
        app.status(Method::POST, &uri, &alice).await,
        StatusCode::NO_CONTENT
    );
    let detail = app
        .json(Method::GET, &format!("/media/{a}"), &alice, None)
        .await
        .json();
    assert_eq!(detail["favorited_at"], first);

    assert_eq!(app.favourites(&alice).await, vec![a]);
    let all = app.list_with(&alice, "/media/list", json!({})).await;
    assert_eq!(all["pagination"]["total"], 2);
    let listed_a = all["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == a)
        .unwrap();
    assert!(listed_a["favorited_at"].is_string());
    let fav_list = app
        .list_with(&alice, "/media/list", json!({ "favorites": true }))
        .await;
    assert_eq!(fav_list["pagination"]["total"], 1);

    // Someone else's media is not found, and isn't changed.
    assert_eq!(
        app.status(Method::POST, &format!("/media/{b}/favorite"), &bob)
            .await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(app.favourites(&alice).await, vec![a]);

    // Trashed favourites leave the favourites view and come back on restore.
    app.status(Method::DELETE, &format!("/media/{a}"), &alice)
        .await;
    assert_eq!(app.favourites(&alice).await, Vec::<i64>::new());
    app.status(Method::POST, &format!("/media/{a}/restore"), &alice)
        .await;
    assert_eq!(app.favourites(&alice).await, vec![a]);

    assert_eq!(
        app.status(Method::DELETE, &uri, &alice).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        app.status(Method::DELETE, &uri, &alice).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(app.favourites(&alice).await, Vec::<i64>::new());
    assert_eq!(
        app.status(Method::POST, "/media/999999/favorite", &alice)
            .await,
        StatusCode::NOT_FOUND
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn albums_group_media_without_owning_it(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;
    let (bob, _) = app.user("bob").await;

    let mut ids = Vec::new();
    for i in 1..=3 {
        ids.push(
            app.upload_one(&alice, &format!("{i}.png"), &png_variant(i))
                .await["media_id"]
                .as_i64()
                .unwrap(),
        );
    }
    let bobs = app.upload_one(&bob, "bob.png", &png_variant(9)).await["media_id"]
        .as_i64()
        .unwrap();
    let (one, two, three) = (ids[0], ids[1], ids[2]);

    // Create: names are trimmed and validated.
    let res = app
        .json(
            Method::POST,
            "/albums",
            &alice,
            Some(json!({ "name": "  Holiday " })),
        )
        .await;
    assert_eq!(res.status, StatusCode::CREATED, "{:?}", res.json());
    let album = res.json();
    assert_eq!(album["name"], "Holiday");
    assert_eq!(album["item_count"], 0);
    assert!(album["cover_media_id"].is_null());
    let id = album["id"].as_i64().unwrap();
    for bad in ["", "   ", &"x".repeat(101)] {
        let res = app
            .json(
                Method::POST,
                "/albums",
                &alice,
                Some(json!({ "name": bad })),
            )
            .await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{bad:?}");
    }

    // Add: only Alice's library media counts; repeats are ignored.
    let media_uri = format!("/albums/{id}/media");
    let res = app
        .json(
            Method::POST,
            &media_uri,
            &alice,
            Some(json!({ "media_ids": [one, two, bobs, 999999] })),
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json());
    assert_eq!(res.json()["added"], 2);
    let res = app
        .json(
            Method::POST,
            &media_uri,
            &alice,
            Some(json!({ "media_ids": [two, three] })),
        )
        .await;
    assert_eq!(res.json()["added"], 1);
    let res = app
        .json(
            Method::POST,
            &media_uri,
            &alice,
            Some(json!({ "media_ids": [] })),
        )
        .await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);

    let list_uri = format!("/albums/{id}/media/list");
    let items = app
        .list_with(&alice, &list_uri, json!({ "sort": "uploaded" }))
        .await;
    assert_eq!(TestApp::ids(&items), vec![three, two, one]);
    assert_eq!(items["pagination"]["total"], 3);
    let page = app
        .list_with(
            &alice,
            &list_uri,
            json!({ "sort": "uploaded", "limit": 1, "offset": 1 }),
        )
        .await;
    assert_eq!(TestApp::ids(&page), vec![two]);

    // The cover defaults to the newest addition, and can be chosen.
    let album = app
        .json(Method::GET, &format!("/albums/{id}"), &alice, None)
        .await
        .json();
    assert_eq!(album["item_count"], 3);
    assert_eq!(album["cover_media_id"], three);
    assert_eq!(album["cover_chosen"], false);

    let album_uri = format!("/albums/{id}");
    let res = app
        .json(
            Method::PATCH,
            &album_uri,
            &alice,
            Some(json!({ "name": "Summer", "cover_media_id": one })),
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json());
    assert_eq!(res.json()["name"], "Summer");
    assert_eq!(res.json()["cover_media_id"], one);
    assert_eq!(res.json()["cover_chosen"], true);
    let res = app
        .json(
            Method::PATCH,
            &album_uri,
            &alice,
            Some(json!({ "cover_media_id": bobs })),
        )
        .await;
    assert_eq!(
        res.status,
        StatusCode::BAD_REQUEST,
        "cover must be in the album"
    );

    // Detail lists the albums an item is in.
    let detail = app
        .json(Method::GET, &format!("/media/{one}"), &alice, None)
        .await
        .json();
    assert_eq!(detail["albums"], json!([{ "id": id, "name": "Summer" }]));

    // Trashed items drop out (and stop being the cover) until restored.
    app.status(Method::DELETE, &format!("/media/{one}"), &alice)
        .await;
    let album = app.json(Method::GET, &album_uri, &alice, None).await.json();
    assert_eq!(album["item_count"], 2);
    assert_eq!(album["cover_media_id"], three);
    assert_eq!(
        TestApp::ids(
            &app.list_with(&alice, &list_uri, json!({ "sort": "uploaded" }))
                .await
        ),
        vec![three, two]
    );
    app.status(Method::POST, &format!("/media/{one}/restore"), &alice)
        .await;
    let album = app.json(Method::GET, &album_uri, &alice, None).await.json();
    assert_eq!(album["item_count"], 3);
    assert_eq!(album["cover_media_id"], one);

    // Favourites filter works inside an album too.
    app.status(Method::POST, &format!("/media/{two}/favorite"), &alice)
        .await;
    let favs = app
        .list_with(&alice, &list_uri, json!({ "favorites": true }))
        .await;
    assert_eq!(TestApp::ids(&favs), vec![two]);

    // Remove takes items out of the album, not the library.
    let res = app
        .json(
            Method::POST,
            &format!("/albums/{id}/media/remove"),
            &alice,
            Some(json!({ "media_ids": [one, 999999] })),
        )
        .await;
    assert_eq!(res.json()["removed"], 1);
    let album = app.json(Method::GET, &album_uri, &alice, None).await.json();
    assert_eq!(album["item_count"], 2);
    assert_eq!(album["cover_chosen"], false, "a removed cover falls back");
    assert_eq!(app.list(&alice).await["pagination"]["total"], 3);

    // Bob can't see or change Alice's album.
    for (method, uri, body) in [
        (Method::GET, album_uri.clone(), None),
        (
            Method::PATCH,
            album_uri.clone(),
            Some(json!({ "name": "Mine" })),
        ),
        (Method::DELETE, album_uri.clone(), None),
        (Method::POST, list_uri.clone(), Some(json!({}))),
        (
            Method::POST,
            media_uri.clone(),
            Some(json!({ "media_ids": [bobs] })),
        ),
        (
            Method::POST,
            format!("/albums/{id}/media/remove"),
            Some(json!({ "media_ids": [two] })),
        ),
    ] {
        let res = app.json(method.clone(), &uri, &bob, body).await;
        assert_eq!(res.status, StatusCode::NOT_FOUND, "{method} {uri}");
    }
    let res = app.json(Method::GET, "/albums", &bob, None).await;
    assert_eq!(res.json()["data"], json!([]));

    // Most recently changed albums come first.
    let res = app
        .json(
            Method::POST,
            "/albums",
            &alice,
            Some(json!({ "name": "Later" })),
        )
        .await;
    let later = res.json()["id"].as_i64().unwrap();
    let names: Vec<i64> = app.json(Method::GET, "/albums", &alice, None).await.json()["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_i64().unwrap())
        .collect();
    assert_eq!(names, vec![later, id]);

    // Deleting the album keeps its media; permanently deleted media leaves albums.
    app.status(Method::DELETE, &format!("/media/{three}"), &alice)
        .await;
    app.status(Method::DELETE, &format!("/media/{three}/permanent"), &alice)
        .await;
    let album = app.json(Method::GET, &album_uri, &alice, None).await.json();
    assert_eq!(album["item_count"], 1);

    assert_eq!(
        app.status(Method::DELETE, &album_uri, &alice).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        app.status(Method::GET, &album_uri, &alice).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(app.list(&alice).await["pagination"]["total"], 2);
    let detail = app
        .json(Method::GET, &format!("/media/{two}"), &alice, None)
        .await
        .json();
    assert_eq!(detail["albums"], json!([]));
}

// ---------------------------------------------------------------- backups

fn backup_config(dir: &Path, database_url: String, pg_dump: &str) -> BackupConfig {
    BackupConfig {
        dir: dir.to_path_buf(),
        interval: None,
        keep_dumps: 2,
        keep_removed_days: 30,
        pg_dump: pg_dump.into(),
        database_url: Secret::new(database_url),
    }
}

/// DATABASE_URL pointed at another database on the same server.
fn database_url_for(database: &str) -> String {
    let base = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let (url, query) = match base.split_once('?') {
        Some((url, query)) => (url.to_string(), format!("?{query}")),
        None => (base.clone(), String::new()),
    };
    let (server, _) = url.rsplit_once('/').expect("database in DATABASE_URL");
    format!("{server}/{database}{query}")
}

/// A pg_dump newer than the server writes settings (e.g. PostgreSQL 17's
/// `transaction_timeout`) that an older server rejects; pg_restore reports
/// them and carries on. Everything else in the dump still loads.
fn only_newer_dump_settings_failed(stderr: &str) -> bool {
    let errors: Vec<&str> = stderr.lines().filter(|l| l.contains("error:")).collect();
    !errors.is_empty()
        && errors
            .iter()
            .all(|l| l.contains("unrecognized configuration parameter"))
}

async fn current_database(pool: &PgPool) -> String {
    sqlx::query_scalar("select current_database()")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// pg_dump and pg_restore exist and can talk to the test server (a client
/// older than the server can't).
async fn pg_tools_usable(pool: &PgPool) -> bool {
    let url = database_url_for(&current_database(pool).await);
    let dump = std::process::Command::new("pg_dump")
        .args(["--schema-only", "--table=users", "--dbname", &url])
        .output();
    let restore = std::process::Command::new("pg_restore")
        .arg("--version")
        .output();
    matches!((dump, restore), (Ok(d), Ok(r)) if d.status.success() && r.status.success())
}

impl TestApp {
    /// Starts a backup (as the admin) and waits for it; returns the final
    /// storage status as `token`'s user sees it.
    async fn backup(&self, token: &str) -> Value {
        let admin = self.admin().await;
        let res = self
            .request(Method::POST, "/storage/backup", Some(&admin), None, &[])
            .await;
        assert_eq!(res.status, StatusCode::ACCEPTED, "backup: {:?}", res.json());
        let id = res.json()["backup_id"].clone();

        for _ in 0..400 {
            let status = self.storage_status(token).await;
            let backup = &status["backup"];
            if backup["running"].is_null() && backup["last"]["id"] == id {
                return status;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("backup {id} did not finish");
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn backup_reports_when_it_is_off_or_failing(pool: PgPool) {
    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;

    let status = app.storage_status(&alice).await;
    assert_eq!(status["backup"]["configured"], false, "{status}");
    assert_eq!(status["backup"]["overdue"], false);
    let admin = app.admin().await;
    let res = app
        .request(Method::POST, "/storage/backup", Some(&admin), None, &[])
        .await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);

    // Another server, with another folder.
    sqlx::query("delete from storage_folders")
        .execute(&pool)
        .await
        .unwrap();
    // A broken pg_dump fails the run with a readable reason, and nothing is copied.
    let backup_dir = tempfile::tempdir().unwrap();
    let dir = backup_dir.path().to_path_buf();
    let make =
        move |_: &Path| backup_config(&dir, "postgres://unused".into(), "/nonexistent/pg_dump");
    let app = build_test_app(pool, 0, Some(&make));
    let (bob, _) = app.user("bob").await;
    app.upload_one(&bob, "a.png", &png_variant(1)).await;

    let status = app.backup(&bob).await;
    let last = &status["backup"]["last"];
    assert_eq!(last["status"], "failed", "{status}");
    let error = last["error"].as_str().unwrap();
    assert!(error.contains("pg_dump"), "{error}");
    assert!(
        !error.contains("unused"),
        "the connection string isn't shown: {error}"
    );
    assert!(status["backup"]["last_success_at"].is_null());
    assert!(!backup_dir.path().join("files").exists());
}

#[cfg(unix)]
#[sqlx::test(migrations = "./migrations")]
async fn backup_keeps_the_database_password_to_itself(pool: PgPool) {
    use std::os::unix::fs::PermissionsExt;

    // A pg_dump that notes how it was called, and fails repeating all of it.
    let tools = tempfile::tempdir().unwrap();
    let (pg_dump, seen) = (tools.path().join("pg_dump"), tools.path().join("seen"));
    let script = format!(
        "#!/bin/sh\necho \"$@\" | tee '{}' >&2\nexit 1\n",
        seen.display()
    );
    std::fs::write(&pg_dump, script).unwrap();
    std::fs::set_permissions(&pg_dump, std::fs::Permissions::from_mode(0o755)).unwrap();

    let dir = tools.path().join("backup");
    let make = move |_: &Path| {
        let url = "postgres://me:hunter22@db.invalid/photos?schema=public";
        backup_config(&dir, url.into(), pg_dump.to_str().unwrap())
    };
    let app = build_test_app(pool, 0, Some(&make));
    let (bob, _) = app.user("bob").await;

    let status = app.backup(&bob).await;
    assert_eq!(status["backup"]["last"]["status"], "failed", "{status}");
    assert!(!status.to_string().contains("hunter22"), "{status}");
    let arguments = std::fs::read_to_string(&seen).unwrap();
    assert!(arguments.contains("db.invalid"), "{arguments}");
    assert!(!arguments.contains("hunter22"), "{arguments}");
}

#[sqlx::test(migrations = "./migrations")]
async fn backup_copies_database_and_files_and_can_be_restored(pool: PgPool) {
    if !pg_tools_usable(&pool).await {
        eprintln!("skipping: pg_dump/pg_restore not usable against the test server");
        return;
    }

    let database = current_database(&pool).await;
    let backup_dir = tempfile::tempdir().unwrap();
    let dir = backup_dir.path().to_path_buf();
    // The format in env.example; the PostgreSQL tools refuse `schema`.
    let example_format = |database: &str| {
        let url = database_url_for(database);
        let and = if url.contains('?') { '&' } else { '?' };
        format!("{url}{and}schema=public")
    };
    let url = example_format(&database);
    let make = move |_: &Path| backup_config(&dir, url.clone(), "pg_dump");
    let app = build_test_app(pool.clone(), 0, Some(&make));
    let (alice, _) = app.user("alice").await;

    let keep = app.upload_one(&alice, "keep.png", &png_variant(1)).await["media_id"]
        .as_i64()
        .unwrap();
    let gone = app.upload_one(&alice, "gone.png", &png_variant(2)).await["media_id"]
        .as_i64()
        .unwrap();
    let keep_path = app.stored_path(keep).await;
    let gone_path = app.stored_path(gone).await;
    let rel = |p: &Path| p.strip_prefix(app.upload_dir.path()).unwrap().to_path_buf();

    let status = app.backup(&alice).await;
    let backup = &status["backup"];
    assert_eq!(backup["last"]["status"], "completed", "{status}");
    assert!(
        backup["last"]["files_copied"].as_i64().unwrap() >= 2,
        "{status}"
    );
    assert_eq!(backup["configured"], true);
    assert!(backup["last_success_at"].is_string());

    let files = backup_dir.path().join("files");
    assert_eq!(
        std::fs::read(files.join(rel(&keep_path))).unwrap(),
        png_variant(1)
    );
    assert_eq!(
        std::fs::read(files.join(rel(&gone_path))).unwrap(),
        png_variant(2)
    );
    assert!(backup_dir.path().join("RESTORE.txt").exists());
    let dumps: Vec<_> = std::fs::read_dir(backup_dir.path().join("db"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(dumps.len(), 1, "{dumps:?}");

    // Restore drill: the dump loads into an empty database with every row.
    // Postgres cuts names at 63 bytes, and sqlx's test names are long, so
    // "<name>_restore" could truncate back to the test database's own name.
    let suffix = &database[database.len().saturating_sub(40)..];
    let restored = format!("restore_{suffix}");
    // Database names can't be bound parameters; this one is built from the
    // test database's own name, not from input.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        r#"create database "{restored}""#
    )))
    .execute(&pool)
    .await
    .unwrap();
    let mut restore = tokio::process::Command::new("pg_restore");
    PgAddress::parse(&example_format(&restored))
        .unwrap()
        .apply(&mut restore);
    let out = restore
        .arg("--no-owner")
        .arg(&dumps[0])
        .output()
        .await
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() || only_newer_dump_settings_failed(&stderr),
        "{stderr}"
    );
    let copy = PgPool::connect(&database_url_for(&restored)).await.unwrap();
    let rows: Vec<(i32, String)> =
        sqlx::query_as("select m.id, mm.hash from media m join media_metadata mm on mm.media_id = m.id order by m.id")
            .fetch_all(&copy)
            .await
            .unwrap();
    copy.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        r#"drop database "{restored}""#
    )))
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![
            (keep as i32, sha256_hex(&png_variant(1))),
            (gone as i32, sha256_hex(&png_variant(2))),
        ]
    );

    // Nothing new: nothing copied. A file deleted for good moves to removed/.
    app.status(Method::DELETE, &format!("/media/{gone}"), &alice)
        .await;
    app.status(Method::DELETE, &format!("/media/{gone}/permanent"), &alice)
        .await;
    let status = app.backup(&alice).await;
    let last = &status["backup"]["last"];
    assert_eq!(last["status"], "completed", "{status}");
    assert_eq!(last["files_copied"], 0, "{status}");
    assert!(last["files_removed"].as_i64().unwrap() >= 1, "{status}");
    assert!(!files.join(rel(&gone_path)).exists());
    let removed: Vec<_> = files_under(&backup_dir.path().join("removed"));
    assert!(
        removed.iter().any(|p| p.ends_with(rel(&gone_path))),
        "{removed:?}"
    );
    assert!(files.join(rel(&keep_path)).exists());

    // Old dumps are pruned to keep_dumps (2).
    app.backup(&alice).await;
    app.backup(&alice).await;
    assert_eq!(
        std::fs::read_dir(backup_dir.path().join("db"))
            .unwrap()
            .count(),
        2
    );
}

// ---------------------------------------------------------------- thumbnails

fn is_lossy_webp(data: &[u8]) -> bool {
    data.len() > 16 && &data[0..4] == b"RIFF" && &data[8..16] == b"WEBPVP8 "
}

#[sqlx::test(migrations = "./migrations")]
async fn old_lossless_thumbnails_are_converted(pool: PgPool) {
    use crate::media::services::ThumbnailService;
    use image::GenericImageView;

    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;
    let id = app.upload_one(&alice, "small.png", &png_bytes()).await["media_id"]
        .as_i64()
        .unwrap();
    let uri = format!("/media/{id}/thumbnail");

    // New thumbnails are lossy, and a 64x48 photo isn't enlarged to 400px.
    let res = app
        .request(Method::GET, &uri, Some(&alice), None, &[])
        .await;
    assert_eq!(res.status, StatusCode::OK);
    assert!(is_lossy_webp(&res.body));
    let decoded = image::load_from_memory(&res.body).unwrap();
    assert_eq!(decoded.dimensions(), (64, 48));

    let thumbs = thumbnail_files(app.upload_dir.path());
    assert_eq!(thumbs.len(), 1, "{thumbs:?}");
    let thumb = thumbs[0].clone();
    let make_old = || {
        image::load_from_memory(&png_bytes())
            .unwrap()
            .resize(400, 400, image::imageops::FilterType::Lanczos3)
            .save_with_format(&thumb, image::ImageFormat::WebP)
            .unwrap();
        assert!(ThumbnailService::is_lossless_webp(&thumb));
    };

    // An old lossless thumbnail is converted when requested...
    make_old();
    let res = app
        .request(Method::GET, &uri, Some(&alice), None, &[])
        .await;
    assert!(is_lossy_webp(&res.body));
    assert!(!ThumbnailService::is_lossless_webp(&thumb));

    // ...or by the startup pass, which skips ones already converted.
    make_old();
    let converted = ThumbnailService::upgrade_lossless(&app.db, app.upload_dir.path())
        .await
        .unwrap();
    assert_eq!(converted, 1);
    assert!(!ThumbnailService::is_lossless_webp(&thumb));
    let again = ThumbnailService::upgrade_lossless(&app.db, app.upload_dir.path())
        .await
        .unwrap();
    assert_eq!(again, 0);

    // Without the original it can't be converted: the old one is still served.
    make_old();
    let old = std::fs::read(&thumb).unwrap();
    std::fs::remove_file(app.stored_path(id).await).unwrap();
    let res = app
        .request(Method::GET, &uri, Some(&alice), None, &[])
        .await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.body.to_vec(), old);
}

// ---------------------------------------------------------------- timeline

#[sqlx::test(migrations = "./migrations")]
async fn timeline_lists_months_with_list_offsets(pool: PgPool) {
    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;
    let (bob, _) = app.user("bob").await;

    let timeline = |uri: String, token: String, body: Value| {
        let app = &app;
        async move {
            let res = app.json(Method::POST, &uri, &token, Some(body)).await;
            assert_eq!(res.status, StatusCode::OK, "{uri}: {:?}", res.json());
            res.json()["months"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| {
                    (
                        m["year"].as_i64().unwrap(),
                        m["month"].as_i64().unwrap(),
                        m["count"].as_i64().unwrap(),
                        m["offset"].as_i64().unwrap(),
                    )
                })
                .collect::<Vec<_>>()
        }
    };

    // Nothing uploaded yet.
    assert!(
        timeline("/media/timeline".into(), alice.clone(), json!({}))
            .await
            .is_empty()
    );

    let mut ids = Vec::new();
    for i in 1..=4u8 {
        ids.push(
            app.upload_one(&alice, &format!("{i}.png"), &png_variant(i * 40))
                .await["media_id"]
                .as_i64()
                .unwrap() as i32,
        );
    }
    let (p1, p2, p3, p4) = (ids[0], ids[1], ids[2], ids[3]);

    // p4 has no capture date and was uploaded on 31 Jan 20:00 UTC, which is
    // already 1 Feb in Kathmandu (UTC+5:45).
    for (id, taken, uploaded) in [
        (p1, Some("2024-03-10 12:00:00"), "2025-05-01 10:00:00+00"),
        (p2, Some("2024-03-02 12:00:00"), "2025-05-02 10:00:00+00"),
        (p3, Some("2023-12-31 23:30:00"), "2025-04-15 10:00:00+00"),
        (p4, None, "2024-01-31 20:00:00+00"),
    ] {
        sqlx::query(SET_TAKEN)
            .bind(id)
            .bind(taken)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("update media set created_at = $2::timestamptz where id = $1")
            .bind(id)
            .bind(uploaded)
            .execute(&pool)
            .await
            .unwrap();
    }

    // Default: date taken, UTC. List order is p1, p2, p4, p3.
    let list = app
        .json(Method::POST, "/media/list", &alice, Some(json!({})))
        .await
        .json();
    assert_eq!(
        TestApp::ids(&list),
        [p1, p2, p4, p3].map(i64::from).to_vec()
    );
    assert_eq!(
        timeline("/media/timeline".into(), alice.clone(), json!({})).await,
        vec![(2024, 3, 2, 0), (2024, 1, 1, 2), (2023, 12, 1, 3)]
    );

    // Upload times are bucketed in the client's zone; taken_at is not shifted.
    assert_eq!(
        timeline(
            "/media/timeline".into(),
            alice.clone(),
            json!({ "tz": "Asia/Kathmandu" })
        )
        .await,
        vec![(2024, 3, 2, 0), (2024, 2, 1, 2), (2023, 12, 1, 3)]
    );

    // Browsers still send old names, which PostgreSQL on Debian doesn't know.
    assert_eq!(
        timeline(
            "/media/timeline".into(),
            alice.clone(),
            json!({ "tz": "Asia/Katmandu" })
        )
        .await,
        vec![(2024, 3, 2, 0), (2024, 2, 1, 2), (2023, 12, 1, 3)]
    );
    for (old, new) in RENAMED_ZONES {
        for tz in [old, new] {
            timeline("/media/timeline".into(), alice.clone(), json!({ "tz": tz })).await;
        }
    }

    // Upload order: p2, p1, p3, p4.
    assert_eq!(
        timeline(
            "/media/timeline".into(),
            alice.clone(),
            json!({ "sort": "uploaded" })
        )
        .await,
        vec![(2025, 5, 2, 0), (2025, 4, 1, 2), (2024, 1, 1, 3)]
    );

    // Each offset starts /media/list at that month's first item.
    for (offset, first) in [(0, p2), (2, p3), (3, p4)] {
        let page = app
            .json(
                Method::POST,
                "/media/list",
                &alice,
                Some(json!({ "sort": "uploaded", "limit": 1, "offset": offset })),
            )
            .await
            .json();
        assert_eq!(TestApp::ids(&page), vec![i64::from(first)]);
    }

    // Favourites only.
    for id in [p3, p4] {
        assert_eq!(
            app.status(Method::POST, &format!("/media/{id}/favorite"), &alice)
                .await,
            StatusCode::NO_CONTENT
        );
    }
    assert_eq!(
        timeline(
            "/media/timeline".into(),
            alice.clone(),
            json!({ "favorites": true })
        )
        .await,
        vec![(2024, 1, 1, 0), (2023, 12, 1, 1)]
    );

    // Trashed media drops out.
    assert_eq!(
        app.status(Method::DELETE, &format!("/media/{p2}"), &alice)
            .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        timeline("/media/timeline".into(), alice.clone(), json!({})).await,
        vec![(2024, 3, 1, 0), (2024, 1, 1, 1), (2023, 12, 1, 2)]
    );

    // Albums, and only your own.
    let album = app
        .json(
            Method::POST,
            "/albums",
            &alice,
            Some(json!({ "name": "Trip" })),
        )
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    let res = app
        .json(
            Method::POST,
            &format!("/albums/{album}/media"),
            &alice,
            Some(json!({ "media_ids": [p1, p3] })),
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json());
    let album_uri = format!("/albums/{album}/media/timeline");
    assert_eq!(
        timeline(album_uri.clone(), alice.clone(), json!({})).await,
        vec![(2024, 3, 1, 0), (2023, 12, 1, 1)]
    );
    let res = app
        .json(Method::POST, &album_uri, &bob, Some(json!({})))
        .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);

    // Bob sees none of Alice's months.
    assert!(
        timeline("/media/timeline".into(), bob.clone(), json!({}))
            .await
            .is_empty()
    );

    // Bad input.
    for body in [json!({ "tz": "Mars/Olympus" }), json!({ "tz": "" })] {
        let res = app
            .json(Method::POST, "/media/timeline", &alice, Some(body.clone()))
            .await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{body}");
    }
    let res = app
        .json(
            Method::POST,
            "/media/timeline",
            &alice,
            Some(json!({ "sort": "random" })),
        )
        .await;
    assert!(res.status.is_client_error(), "{}", res.status);
    assert_eq!(
        app.request(Method::POST, "/media/timeline", None, Some(json!({})), &[])
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
}

// ---------------------------------------------------------------- filters

#[sqlx::test(migrations = "./migrations")]
async fn list_filters_by_type_and_text(pool: PgPool) {
    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;

    let mut ids = Vec::new();
    for (i, name) in ["Beach_Day.png", "garden.png", "snow 100%.png"]
        .iter()
        .enumerate()
    {
        ids.push(
            app.upload_one(&alice, name, &png_variant(i as u8 * 70 + 5))
                .await["media_id"]
                .as_i64()
                .unwrap(),
        );
    }
    let (beach, garden, snow) = (ids[0], ids[1], ids[2]);

    // garden is a "video", snow was shot on a Canon.
    sqlx::query("update media set media_type = 2 where id = $1")
        .bind(garden as i32)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "update media_metadata set camera_make = 'Canon', camera_model = 'EOS R6' where media_id = $1",
    )
    .bind(snow as i32)
    .execute(&pool)
    .await
    .unwrap();

    let list = |body: Value| {
        let app = &app;
        let alice = alice.clone();
        async move {
            let res = app
                .json(Method::POST, "/media/list", &alice, Some(body.clone()))
                .await;
            assert_eq!(res.status, StatusCode::OK, "{body}: {:?}", res.json());
            let json = res.json();
            let mut ids = TestApp::ids(&json);
            ids.sort();
            assert_eq!(
                json["pagination"]["total"].as_i64().unwrap(),
                ids.len() as i64,
                "{body}: total"
            );
            ids
        }
    };

    assert_eq!(list(json!({})).await, vec![beach, garden, snow]);
    assert_eq!(
        list(json!({ "media_type": "photo" })).await,
        vec![beach, snow]
    );
    assert_eq!(list(json!({ "media_type": "video" })).await, vec![garden]);

    // Case-insensitive; every word must match somewhere.
    assert_eq!(list(json!({ "q": "beach" })).await, vec![beach]);
    assert_eq!(list(json!({ "q": "  DAY  " })).await, vec![beach]);
    assert_eq!(list(json!({ "q": "canon r6" })).await, vec![snow]);
    assert_eq!(list(json!({ "q": "canon beach" })).await, Vec::<i64>::new());
    assert_eq!(list(json!({ "q": "" })).await, vec![beach, garden, snow]);
    assert_eq!(
        list(json!({ "q": "png", "media_type": "photo" })).await,
        vec![beach, snow]
    );

    // LIKE wildcards are literal.
    assert_eq!(list(json!({ "q": "%" })).await, vec![snow]);
    assert_eq!(list(json!({ "q": "_" })).await, vec![beach]);
    assert_eq!(list(json!({ "q": "b%h" })).await, Vec::<i64>::new());

    // The timeline counts the same items.
    let res = app
        .json(
            Method::POST,
            "/media/timeline",
            &alice,
            Some(json!({ "media_type": "photo", "q": "png" })),
        )
        .await;
    assert_eq!(res.status, StatusCode::OK);
    let counted: i64 = res.json()["months"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["count"].as_i64().unwrap())
        .sum();
    assert_eq!(counted, 2);

    // Bad input.
    for (uri, body) in [
        ("/media/list", json!({ "q": "x".repeat(101) })),
        ("/media/timeline", json!({ "q": "x".repeat(101) })),
    ] {
        let res = app.json(Method::POST, uri, &alice, Some(body)).await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{uri}");
    }
    let res = app
        .json(
            Method::POST,
            "/media/list",
            &alice,
            Some(json!({ "media_type": "audio" })),
        )
        .await;
    assert!(res.status.is_client_error(), "{}", res.status);
}

// ---------------------------------------------------------------- on this day

#[sqlx::test(migrations = "./migrations")]
async fn on_this_day_lists_earlier_years(pool: PgPool) {
    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;
    let (bob, _) = app.user("bob").await;

    let taken = [
        Some("2023-12-01 10:00:00"), // a
        Some("2023-12-01 08:00:00"), // b: same year, earlier
        Some("2020-12-01 23:59:00"), // c
        Some("2026-12-01 09:00:00"), // d: this year
        Some("2022-12-02 00:00:00"), // e: another day
        None,                        // f: no capture date (uploaded today)
        Some("2021-12-01 12:00:00"), // g: trashed
        Some("2024-02-29 12:00:00"), // h: leap day
    ];
    let mut ids = Vec::new();
    for (i, when) in taken.iter().enumerate() {
        let id = app
            .upload_one(&alice, &format!("{i}.png"), &png_variant(i as u8 * 25 + 3))
            .await["media_id"]
            .as_i64()
            .unwrap();
        sqlx::query(SET_TAKEN)
            .bind(id as i32)
            .bind(when)
            .execute(&pool)
            .await
            .unwrap();
        ids.push(id);
    }
    let (a, b, c, g, h) = (ids[0], ids[1], ids[2], ids[6], ids[7]);
    assert_eq!(
        app.status(Method::DELETE, &format!("/media/{g}"), &alice)
            .await,
        StatusCode::NO_CONTENT
    );

    let on = |token: String, date: &'static str| {
        let app = &app;
        async move {
            let res = app
                .json(
                    Method::POST,
                    "/media/on-this-day",
                    &token,
                    Some(json!({ "date": date })),
                )
                .await;
            assert_eq!(res.status, StatusCode::OK, "{date}: {:?}", res.json());
            res.json()["years"]
                .as_array()
                .unwrap()
                .iter()
                .map(|y| {
                    (
                        y["year"].as_i64().unwrap(),
                        y["years_ago"].as_i64().unwrap(),
                        y["total"].as_i64().unwrap(),
                        TestApp::ids(&json!({ "data": y["items"] })),
                    )
                })
                .collect::<Vec<_>>()
        }
    };

    assert_eq!(
        on(alice.clone(), "2026-12-01").await,
        vec![(2023, 3, 2, vec![b, a]), (2020, 6, 1, vec![c])]
    );
    assert!(on(bob.clone(), "2026-12-01").await.is_empty());
    assert!(on(alice.clone(), "2026-07-04").await.is_empty());

    // 29 February shows on 28 February in years without one.
    assert_eq!(
        on(alice.clone(), "2027-02-28").await,
        vec![(2024, 3, 1, vec![h])]
    );
    assert!(on(alice.clone(), "2028-02-28").await.is_empty());
    assert_eq!(
        on(alice.clone(), "2028-02-29").await,
        vec![(2024, 4, 1, vec![h])]
    );

    // At most 12 items per year, but the total counts them all.
    for i in 0..13u8 {
        let id = app
            .upload_one(&alice, &format!("june{i}.png"), &png_variant(200 + i))
            .await["media_id"]
            .as_i64()
            .unwrap();
        sqlx::query(
            "update media_metadata
             set taken_at_local = '2019-06-15 08:00'::timestamp + $2 * interval '1 minute',
                 taken_at = ('2019-06-15 08:00'::timestamp + $2 * interval '1 minute') at time zone 'UTC',
                 taken_at_source = 'exif'
             where media_id = $1",
        )
        .bind(id as i32)
        .bind(i as i32)
        .execute(&pool)
        .await
        .unwrap();
    }
    let june = on(alice.clone(), "2026-06-15").await;
    assert_eq!(june.len(), 1);
    assert_eq!((june[0].0, june[0].2, june[0].3.len()), (2019, 13, 12));

    for body in [
        json!({}),
        json!({ "date": "2026-13-01" }),
        json!({ "date": "yesterday" }),
    ] {
        let res = app
            .json(
                Method::POST,
                "/media/on-this-day",
                &alice,
                Some(body.clone()),
            )
            .await;
        assert!(res.status.is_client_error(), "{body}: {}", res.status);
    }
}

// ---------------------------------------------------------------- places

/// Degrees as EXIF degrees/minutes/seconds rationals.
fn dms(degrees: f64) -> exif::Value {
    let d = degrees.abs();
    let whole = d.trunc();
    let minutes = ((d - whole) * 60.0).trunc();
    let seconds = ((d - whole) * 60.0 - minutes) * 60.0;
    exif::Value::Rational(vec![
        (whole as u32, 1).into(),
        (minutes as u32, 1).into(),
        ((seconds * 10_000.0).round() as u32, 10_000).into(),
    ])
}

/// A small JPEG whose EXIF puts it at `lat`, `lon` (and was taken in 2024).
fn jpeg_at(lat: f64, lon: f64, seed: u8) -> Vec<u8> {
    use exif::{Field, In, Tag, Value};

    let img = image::RgbImage::from_fn(48, 32, |x, y| image::Rgb([seed, x as u8 * 5, y as u8 * 7]));
    let mut jpeg = std::io::Cursor::new(Vec::new());
    img.write_to(&mut jpeg, image::ImageFormat::Jpeg).unwrap();
    let jpeg = jpeg.into_inner();

    let field = |tag, value| Field {
        tag,
        ifd_num: In::PRIMARY,
        value,
    };
    let fields = [
        field(
            Tag::GPSLatitudeRef,
            Value::Ascii(vec![if lat < 0.0 {
                b"S".to_vec()
            } else {
                b"N".to_vec()
            }]),
        ),
        field(Tag::GPSLatitude, dms(lat)),
        field(
            Tag::GPSLongitudeRef,
            Value::Ascii(vec![if lon < 0.0 {
                b"W".to_vec()
            } else {
                b"E".to_vec()
            }]),
        ),
        field(Tag::GPSLongitude, dms(lon)),
        field(
            Tag::DateTimeOriginal,
            Value::Ascii(vec![b"2024:05:04 10:00:00".to_vec()]),
        ),
    ];
    let mut writer = exif::experimental::Writer::new();
    for f in &fields {
        writer.push_field(f);
    }
    let mut tiff = std::io::Cursor::new(Vec::new());
    writer.write(&mut tiff, false).unwrap();
    let tiff = tiff.into_inner();

    // APP1 "Exif" segment straight after the JPEG's SOI marker.
    let mut out = jpeg[..2].to_vec();
    out.extend_from_slice(&[0xFF, 0xE1]);
    out.extend_from_slice(&((2 + 6 + tiff.len()) as u16).to_be_bytes());
    out.extend_from_slice(b"Exif\0\0");
    out.extend_from_slice(&tiff);
    out.extend_from_slice(&jpeg[2..]);
    out
}

/// Writes a GPS-tagged JPEG for turning into the HEIC fixture with sips.
#[test]
#[ignore]
fn write_gps_jpeg_for_fixture() {
    let path = std::env::var("GPS_JPEG_OUT").expect("GPS_JPEG_OUT");
    std::fs::write(path, jpeg_at(48.8584, 2.2945, 90)).unwrap();
}

/// A short clip made by ffmpeg with `metadata` (e.g. a location tag).
fn video_with_metadata(ext: &str, metadata: &[&str]) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let clip = dir.path().join(format!("clip.{ext}"));
    let status = std::process::Command::new("ffmpeg")
        .args(["-loglevel", "error", "-f", "lavfi"])
        .args(["-i", "testsrc=size=160x120:rate=10", "-t", "1"])
        .args(["-pix_fmt", "yuv420p"])
        .args(metadata)
        .arg(&clip)
        .status()
        .unwrap();
    assert!(status.success());
    std::fs::read(&clip).unwrap()
}

#[sqlx::test(migrations = "./migrations")]
async fn places_reads_locations_and_filters_by_area(pool: PgPool) {
    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;
    let (bob, _) = app.user("bob").await;

    let upload = |name: &'static str, data: Vec<u8>| {
        let app = &app;
        let alice = alice.clone();
        async move {
            app.upload_one(&alice, name, &data).await["media_id"]
                .as_i64()
                .unwrap()
        }
    };
    let kathmandu = upload("kathmandu.jpg", jpeg_at(27.7172, 85.3240, 10)).await;
    let sydney = upload("sydney.jpg", jpeg_at(-33.8568, 151.2153, 20)).await;
    let nowhere = upload("nowhere.png", png_variant(30)).await;
    let paris = upload(
        "paris.heic",
        std::fs::read("tests/fixtures/iphone_gps_paris.heic").unwrap(),
    )
    .await;
    let videos = ffmpeg_available();
    let (mut tokyo, mut london) = (None, None);
    if videos {
        // Android/ffmpeg style, and the key iPhones write.
        tokyo = Some(
            upload(
                "tokyo.mp4",
                video_with_metadata("mp4", &["-metadata", "location=+35.6586+139.7454/"]),
            )
            .await,
        );
        london = Some(
            upload(
                "london.mov",
                video_with_metadata(
                    "mov",
                    &[
                        "-movflags",
                        "use_metadata_tags",
                        "-metadata",
                        "com.apple.quicktime.location.ISO6709=+51.5007-000.1246+010.000/",
                    ],
                ),
            )
            .await,
        );
    } else {
        eprintln!("ffmpeg not found; skipping video locations");
    }

    let near = |a: f64, b: f64| (a - b).abs() < 1e-4;
    let points = |token: String, body: Value| {
        let app = &app;
        async move {
            let res = app
                .json(Method::POST, "/media/places", &token, Some(body))
                .await;
            assert_eq!(res.status, StatusCode::OK, "{:?}", res.json());
            res.json()["points"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| {
                    (
                        p["id"].as_i64().unwrap(),
                        p["lat"].as_f64().unwrap(),
                        p["lng"].as_f64().unwrap(),
                    )
                })
                .collect::<Vec<_>>()
        }
    };

    let all = points(alice.clone(), json!({})).await;
    let at = |id: i64| all.iter().find(|p| p.0 == id).map(|p| (p.1, p.2));
    let mut expected = vec![
        (kathmandu, 27.7172, 85.3240),
        (sydney, -33.8568, 151.2153),
        (paris, 48.8584, 2.2945),
    ];
    if let (Some(t), Some(l)) = (tokyo, london) {
        expected.push((t, 35.6586, 139.7454));
        expected.push((l, 51.5007, -0.1246));
    }
    assert_eq!(all.len(), expected.len(), "{all:?}");
    for (id, lat, lng) in expected {
        let (got_lat, got_lng) = at(id).unwrap_or_else(|| panic!("{id} missing: {all:?}"));
        assert!(
            near(got_lat, lat) && near(got_lng, lng),
            "{id}: {got_lat},{got_lng}"
        );
    }
    assert!(at(nowhere).is_none());
    assert!(points(bob.clone(), json!({})).await.is_empty());
    assert_eq!(
        points(alice.clone(), json!({ "q": "sydney" })).await.len(),
        1
    );

    // Details carry the location.
    let detail = app
        .request(
            Method::GET,
            &format!("/media/{paris}"),
            Some(&alice),
            None,
            &[],
        )
        .await
        .json();
    assert!(near(
        detail["metadata"]["latitude"].as_f64().unwrap(),
        48.8584
    ));
    assert!(detail["metadata"].get("location_checked_at").is_none());

    // The list (and its total) narrowed to a map area.
    let in_area = |bounds: Value| {
        let app = &app;
        let alice = alice.clone();
        async move {
            let res = app
                .json(
                    Method::POST,
                    "/media/list",
                    &alice,
                    Some(json!({ "bounds": bounds })),
                )
                .await;
            assert_eq!(res.status, StatusCode::OK, "{:?}", res.json());
            let body = res.json();
            let mut ids = TestApp::ids(&body);
            ids.sort();
            assert_eq!(
                body["pagination"]["total"].as_i64().unwrap(),
                ids.len() as i64
            );
            ids
        }
    };
    assert_eq!(
        in_area(json!({ "south": 20, "west": 80, "north": 30, "east": 90 })).await,
        vec![kathmandu]
    );
    // Across the 180th meridian: 150°E eastwards to 170°W takes in Sydney
    // (151°E) but not Tokyo (139°E).
    assert_eq!(
        in_area(json!({ "south": -60, "west": 150, "north": 60, "east": -170 })).await,
        vec![sydney]
    );
    assert!(
        in_area(json!({ "south": -1, "west": -1, "north": 1, "east": 1 }))
            .await
            .is_empty()
    );
    let timeline = app
        .json(
            Method::POST,
            "/media/timeline",
            &alice,
            Some(json!({ "bounds": { "south": 20, "west": 80, "north": 30, "east": 90 } })),
        )
        .await
        .json();
    assert_eq!(timeline["months"][0]["count"], 1);

    for bounds in [
        json!({ "south": 10, "west": 0, "north": 5, "east": 10 }),
        json!({ "south": -95, "west": 0, "north": 5, "east": 10 }),
        json!({ "south": 0, "west": 0, "north": 5, "east": 190 }),
        json!({ "south": 0, "west": 0 }),
    ] {
        let res = app
            .json(
                Method::POST,
                "/media/list",
                &alice,
                Some(json!({ "bounds": bounds })),
            )
            .await;
        assert!(res.status.is_client_error(), "{bounds}: {}", res.status);
    }

    // Media from before locations were read gets them from the backfill.
    sqlx::query(
        "update media_metadata set latitude = null, longitude = null, location_checked_at = null",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert!(points(alice.clone(), json!({})).await.is_empty());
    let checked = crate::media::services::LocationService::backfill(&pool, app.upload_dir.path())
        .await
        .unwrap();
    assert_eq!(checked, if videos { 6 } else { 4 });
    assert_eq!(points(alice.clone(), json!({})).await.len(), all.len());
    assert_eq!(
        crate::media::services::LocationService::backfill(&pool, app.upload_dir.path())
            .await
            .unwrap(),
        0,
        "checked rows are not read again"
    );
}

// ---------------------------------------------------------------- zip downloads

/// `(name, contents)` of each file in a zip, in order.
fn unzip(bytes: &[u8]) -> Vec<(String, Vec<u8>)> {
    use std::io::Read;
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    (0..archive.len())
        .map(|i| {
            let mut file = archive.by_index(i).unwrap();
            let mut data = Vec::new();
            file.read_to_end(&mut data).unwrap();
            (file.name().unwrap().to_string(), data)
        })
        .collect()
}

#[sqlx::test(migrations = "./migrations")]
async fn zip_downloads_selections_and_albums(pool: PgPool) {
    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;
    let (bob, _) = app.user("bob").await;

    // Two different photos that were both called beach.png, and a third.
    let (one, two, three) = (png_variant(11), png_variant(22), png_variant(33));
    let a = app.upload_one(&alice, "beach.png", &one).await["media_id"]
        .as_i64()
        .unwrap();
    let b = app.upload_one(&alice, "beach.png", &two).await["media_id"]
        .as_i64()
        .unwrap();
    let c = app.upload_one(&alice, "sunset.png", &three).await["media_id"]
        .as_i64()
        .unwrap();

    let prepare = |token: String, body: Value| {
        let app = &app;
        async move {
            app.json(Method::POST, "/media/zip", &token, Some(body))
                .await
        }
    };
    let fetch = |token: String, zip_token: String| {
        let app = &app;
        async move {
            app.request(
                Method::GET,
                &format!("/media/zip/{zip_token}"),
                Some(&token),
                None,
                &[],
            )
            .await
        }
    };

    // A selection keeps its order; same names get " (2)".
    let res = prepare(alice.clone(), json!({ "media_ids": [c, a, b, a, 999999] })).await;
    assert_eq!(res.status, StatusCode::CREATED, "{:?}", res.json());
    let prepared = res.json();
    assert_eq!(prepared["count"], 3);
    let filename = prepared["filename"].as_str().unwrap().to_string();
    assert!(
        filename.starts_with("Photos ") && filename.ends_with(".zip"),
        "{filename}"
    );
    let token = prepared["token"].as_str().unwrap().to_string();

    let res = fetch(alice.clone(), token.clone()).await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.headers[header::CONTENT_TYPE], "application/zip");
    let disposition = res.headers[header::CONTENT_DISPOSITION].to_str().unwrap();
    assert!(
        disposition.starts_with("attachment;") && disposition.contains(".zip"),
        "{disposition}"
    );
    assert_eq!(
        unzip(&res.body),
        vec![
            ("sunset.png".to_string(), three.clone()),
            ("beach.png".to_string(), one.clone()),
            ("beach (2).png".to_string(), two.clone()),
        ]
    );
    // Fetching again works until it expires (e.g. a retried download).
    assert_eq!(
        fetch(alice.clone(), token.clone()).await.status,
        StatusCode::OK
    );

    // Only the owner can fetch it, or zip their media.
    assert_eq!(
        fetch(bob.clone(), token.clone()).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        fetch(alice.clone(), "nope".into()).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        prepare(bob.clone(), json!({ "media_ids": [a] }))
            .await
            .status,
        StatusCode::NOT_FOUND
    );

    // An album, by name, oldest first; trashed items are left out.
    let album = app
        .json(
            Method::POST,
            "/albums",
            &alice,
            Some(json!({ "name": "Trip: Pokhara" })),
        )
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    app.json(
        Method::POST,
        &format!("/albums/{album}/media"),
        &alice,
        Some(json!({ "media_ids": [a, b, c] })),
    )
    .await;
    for (id, taken) in [
        (a, "2024-01-02 00:00:00"),
        (b, "2024-01-01 00:00:00"),
        (c, "2024-01-03 00:00:00"),
    ] {
        sqlx::query(SET_TAKEN)
            .bind(id as i32)
            .bind(taken)
            .execute(&pool)
            .await
            .unwrap();
    }
    assert_eq!(
        app.status(Method::DELETE, &format!("/media/{c}"), &alice)
            .await,
        StatusCode::NO_CONTENT
    );
    let prepared = prepare(alice.clone(), json!({ "album_id": album }))
        .await
        .json();
    assert_eq!(prepared["filename"], "Trip_ Pokhara.zip");
    assert_eq!(prepared["count"], 2);
    let res = fetch(alice.clone(), prepared["token"].as_str().unwrap().into()).await;
    let names: Vec<String> = unzip(&res.body).into_iter().map(|e| e.0).collect();
    assert_eq!(names, ["beach.png", "beach (2).png"]);
    let disposition = res.headers[header::CONTENT_DISPOSITION].to_str().unwrap();
    assert!(
        disposition.contains("filename*=UTF-8''Trip_%20Pokhara.zip"),
        "{disposition}"
    );
    assert_eq!(
        prepare(bob.clone(), json!({ "album_id": album }))
            .await
            .status,
        StatusCode::NOT_FOUND
    );

    // A trashed item can still be zipped by id (the trash can download it).
    let prepared = prepare(alice.clone(), json!({ "media_ids": [c], "name": "x/y" }))
        .await
        .json();
    assert_eq!(prepared["filename"], "x_y.zip");

    // An original missing from disk is listed instead of failing the zip.
    let stored: String = sqlx::query_scalar("select filepath from media where id = $1")
        .bind(a as i32)
        .fetch_one(&pool)
        .await
        .unwrap();
    std::fs::remove_file(&stored).unwrap();
    let prepared = prepare(alice.clone(), json!({ "media_ids": [a, b] }))
        .await
        .json();
    let files = unzip(
        &fetch(alice.clone(), prepared["token"].as_str().unwrap().into())
            .await
            .body,
    );
    assert_eq!(files[0], ("beach (2).png".to_string(), two));
    assert_eq!(files[1].0, "MISSING FILES.txt");
    assert!(String::from_utf8_lossy(&files[1].1).contains("beach.png"));

    for body in [
        json!({ "media_ids": [] }),
        json!({}),
        json!({ "media_ids": [a], "album_id": album }),
    ] {
        assert_eq!(
            prepare(alice.clone(), body.clone()).await.status,
            StatusCode::BAD_REQUEST,
            "{body}"
        );
    }
}

// ---------------------------------------------------------------- rotation

#[sqlx::test(migrations = "./migrations")]
async fn rotating_turns_thumbnails_and_previews_not_originals(pool: PgPool) {
    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;
    let (bob, _) = app.user("bob").await;

    // 64×48, with a red top-left corner to follow around.
    let mut img = image::RgbImage::from_fn(64, 48, |_, _| image::Rgb([0, 0, 255]));
    for x in 0..8 {
        for y in 0..8 {
            img.put_pixel(x, y, image::Rgb([255, 0, 0]));
        }
    }
    let mut original = std::io::Cursor::new(Vec::new());
    img.write_to(&mut original, image::ImageFormat::Png)
        .unwrap();
    let original = original.into_inner();
    let id = app.upload_one(&alice, "corner.png", &original).await["media_id"]
        .as_i64()
        .unwrap();

    let get = |kind: &'static str| {
        let app = &app;
        let alice = alice.clone();
        async move {
            let res = app
                .request(
                    Method::GET,
                    &format!("/media/{id}/{kind}"),
                    Some(&alice),
                    None,
                    &[],
                )
                .await;
            assert_eq!(res.status, StatusCode::OK, "{kind}");
            res.body.to_vec()
        }
    };
    let rotate = |token: String, by: i64| {
        let app = &app;
        async move {
            app.json(
                Method::POST,
                &format!("/media/{id}/rotate"),
                &token,
                Some(json!({ "by": by })),
            )
            .await
        }
    };
    // Size, and whether the red corner is at the top-right (as a 90° turn puts it).
    let look = |bytes: Vec<u8>| {
        let img = image::load_from_memory(&bytes).unwrap().to_rgb8();
        let top_right = img.get_pixel(img.width() - 2, 1);
        (
            img.width(),
            img.height(),
            top_right[0] > 200 && top_right[2] < 80,
        )
    };

    assert_eq!(look(get("thumbnail").await), (64, 48, false));
    assert_eq!(get("preview").await, original, "unrotated: the original");

    let res = rotate(alice.clone(), 90).await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json());
    assert_eq!(res.json()["rotation"], 90);
    assert_eq!(look(get("thumbnail").await), (48, 64, true));
    assert_eq!(look(get("preview").await), (48, 64, true));
    assert_eq!(
        get("stream").await,
        original,
        "the original is never changed"
    );

    // Lists and details say how it's turned.
    assert_eq!(app.list(&alice).await["data"][0]["rotation"], 90);
    let detail = app
        .request(
            Method::GET,
            &format!("/media/{id}"),
            Some(&alice),
            None,
            &[],
        )
        .await
        .json();
    assert_eq!(detail["rotation"], 90);

    // And so does an album it's the cover of.
    let album = app
        .json(
            Method::POST,
            "/albums",
            &alice,
            Some(json!({ "name": "A" })),
        )
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    app.json(
        Method::POST,
        &format!("/albums/{album}/media"),
        &alice,
        Some(json!({ "media_ids": [id] })),
    )
    .await;
    let res = app
        .request(
            Method::GET,
            &format!("/albums/{album}"),
            Some(&alice),
            None,
            &[],
        )
        .await
        .json();
    assert_eq!(
        (
            res["cover_media_id"].as_i64(),
            res["cover_rotation"].as_i64()
        ),
        (Some(id), Some(90))
    );

    // Turning wraps around; back at 0 the original is served again.
    assert_eq!(rotate(alice.clone(), 180).await.json()["rotation"], 270);
    assert_eq!(rotate(alice.clone(), 90).await.json()["rotation"], 0);
    assert_eq!(get("preview").await, original);
    assert_eq!(rotate(alice.clone(), -90).await.json()["rotation"], 270);
    assert_eq!(look(get("thumbnail").await).0, 48);

    // Not someone else's, not by odd angles, not videos.
    assert_eq!(rotate(bob.clone(), 90).await.status, StatusCode::NOT_FOUND);
    for by in [0, 45, 360] {
        assert_eq!(
            rotate(alice.clone(), by).await.status,
            StatusCode::BAD_REQUEST,
            "{by}"
        );
    }
    let video = app.upload_one(&alice, "clip.png", &png_variant(5)).await["media_id"]
        .as_i64()
        .unwrap();
    sqlx::query("update media set media_type = 2 where id = $1")
        .bind(video as i32)
        .execute(&pool)
        .await
        .unwrap();
    let res = app
        .json(
            Method::POST,
            &format!("/media/{video}/rotate"),
            &alice,
            Some(json!({ "by": 90 })),
        )
        .await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);

    // Deleting it for good removes every rotated preview too.
    get("preview").await; // the 270° one
    let previews = |root: &Path| {
        files_under(root)
            .into_iter()
            .filter(|p| p.to_string_lossy().contains("/previews/"))
            .count()
    };
    assert!(
        previews(app.upload_dir.path()) >= 2,
        "90° and 270° previews were made"
    );
    assert_eq!(
        app.status(Method::DELETE, &format!("/media/{id}"), &alice)
            .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        app.status(Method::DELETE, &format!("/media/{id}/permanent"), &alice)
            .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(previews(app.upload_dir.path()), 0);
}

// ---------------------------------------------------------------- similar photos

fn encode(img: &image::DynamicImage, format: image::ImageFormat) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, format).unwrap();
    out.into_inner()
}

#[sqlx::test(migrations = "./migrations")]
async fn similar_photos_are_grouped_and_can_be_dismissed(pool: PgPool) {
    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;
    let (bob, _) = app.user("bob").await;

    // Blocky scenes with detail in every direction, like a real photo
    // (a smooth gradient would count as featureless).
    let blocks = |a: u32, b: u32| {
        image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(400, 300, move |x, y| {
            let v = ((x / 50 * a + y / 50 * b) % 256) as u8;
            image::Rgb([v, v / 2 + 40, 255 - v])
        }))
    };
    let scene = blocks(73, 151);
    // A smaller JPEG copy, and the same scene with a small mark on it.
    let smaller = scene.resize(200, 150, image::imageops::FilterType::Lanczos3);
    let mut marked = scene.to_rgb8();
    for x in 10..30 {
        for y in 10..30 {
            marked.put_pixel(x, y, image::Rgb([255, 255, 255]));
        }
    }
    let other = blocks(197, 31);

    let upload = |name: &'static str, data: Vec<u8>| {
        let app = &app;
        let alice = alice.clone();
        async move {
            app.upload_one(&alice, name, &data).await["media_id"]
                .as_i64()
                .unwrap()
        }
    };
    let original = upload("scene.png", encode(&scene, image::ImageFormat::Png)).await;
    let copy = upload(
        "scene-small.jpg",
        encode(&smaller, image::ImageFormat::Jpeg),
    )
    .await;
    let edited = upload(
        "scene-marked.png",
        encode(
            &image::DynamicImage::ImageRgb8(marked),
            image::ImageFormat::Png,
        ),
    )
    .await;
    let unrelated = upload("other.png", encode(&other, image::ImageFormat::Png)).await;

    let similar = |token: String, body: Value| {
        let app = &app;
        async move {
            let res = app
                .json(Method::POST, "/media/similar", &token, Some(body))
                .await;
            assert_eq!(res.status, StatusCode::OK, "{:?}", res.json());
            res.json()
        }
    };
    let ids = |group: &Value| {
        let mut ids: Vec<i64> = group["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["id"].as_i64().unwrap())
            .collect();
        ids.sort();
        ids
    };

    // Hashed at upload: nothing pending; the three versions form a group.
    let body = similar(alice.clone(), json!({})).await;
    assert_eq!(body["pending"], 0);
    assert_eq!(body["checked"], 4);
    let groups = body["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 1, "{body}");
    assert_eq!(ids(&groups[0]), vec![original, copy, edited]);
    assert!(!ids(&groups[0]).contains(&unrelated));
    // A full-size one is suggested (not the small copy), and listed first.
    let keep = groups[0]["suggested_keep"].as_i64().unwrap();
    assert!(keep == original || keep == edited, "{keep}");
    assert_eq!(groups[0]["items"][0]["id"], keep);
    assert_eq!(groups[0]["items"][2]["id"], copy, "smallest last");
    assert!(
        similar(bob.clone(), json!({})).await["groups"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // Photos stored before hashing get hashed by the background pass, upright
    // even when the user has turned them.
    let res = app
        .json(
            Method::POST,
            &format!("/media/{copy}/rotate"),
            &alice,
            Some(json!({ "by": 90 })),
        )
        .await;
    assert_eq!(res.status, StatusCode::OK);
    sqlx::query("update media_metadata set dhash = null, dhash_checked_at = null")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(similar(alice.clone(), json!({})).await["pending"], 4);
    let hashed = crate::media::services::SimilarService::backfill(&pool, app.upload_dir.path())
        .await
        .unwrap();
    assert_eq!(hashed, 4);
    let body = similar(alice.clone(), json!({})).await;
    assert_eq!(ids(&body["groups"][0]), vec![original, copy, edited]);

    // Trashed photos drop out of groups.
    assert_eq!(
        app.status(Method::DELETE, &format!("/media/{edited}"), &alice)
            .await,
        StatusCode::NO_CONTENT
    );
    let body = similar(alice.clone(), json!({})).await;
    assert_eq!(ids(&body["groups"][0]), vec![original, copy]);

    // "Not similar" keeps them apart from then on.
    let dismiss = |token: String, media_ids: Value| {
        let app = &app;
        async move {
            app.json(
                Method::POST,
                "/media/similar/dismiss",
                &token,
                Some(json!({ "media_ids": media_ids })),
            )
            .await
            .status
        }
    };
    assert_eq!(
        dismiss(bob.clone(), json!([original, copy])).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        dismiss(alice.clone(), json!([original])).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        dismiss(alice.clone(), json!([original, copy])).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        dismiss(alice.clone(), json!([copy, original])).await,
        StatusCode::NO_CONTENT
    );
    assert!(
        similar(alice.clone(), json!({})).await["groups"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // A looser match still respects it; a stricter one is allowed; too loose isn't.
    assert!(
        similar(alice.clone(), json!({ "max_distance": 16 })).await["groups"]
            .as_array()
            .unwrap()
            .iter()
            .all(|g| !(ids(g).contains(&original) && ids(g).contains(&copy)))
    );
    similar(alice.clone(), json!({ "max_distance": 0 })).await;
    let res = app
        .json(
            Method::POST,
            "/media/similar",
            &alice,
            Some(json!({ "max_distance": 17 })),
        )
        .await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);
}

// ---------------------------------------------------------------- video playback copies

/// A 2-second clip from ffmpeg: `encode` picks codec/pixel format, `rotation`
/// adds an iPhone-style display rotation, `ext` picks the container.
fn clip(ext: &str, encode: &[&str], rotation: Option<&str>) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join(format!("plain.{ext}"));
    let status = std::process::Command::new("ffmpeg")
        .args(["-y", "-hide_banner", "-loglevel", "error"])
        .args(["-f", "lavfi", "-i", "testsrc=size=320x240:rate=25"])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=44100"])
        .args(["-t", "2", "-shortest"])
        .args(encode)
        .args(["-c:a", "aac"])
        .arg(&plain)
        .status()
        .unwrap();
    assert!(status.success());
    let Some(rotation) = rotation else {
        return std::fs::read(&plain).unwrap();
    };
    let rotated = dir.path().join(format!("rotated.{ext}"));
    let status = std::process::Command::new("ffmpeg")
        .args(["-y", "-hide_banner", "-loglevel", "error"])
        .args(["-display_rotation", rotation, "-i"])
        .arg(&plain)
        .args(["-c", "copy"])
        .arg(&rotated)
        .status()
        .unwrap();
    assert!(status.success());
    std::fs::read(&rotated).unwrap()
}

/// `codec_name,width,height` of each stream in `data`, via ffprobe.
fn probe_streams(data: &[u8]) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("probe.bin");
    std::fs::write(&path, data).unwrap();
    let out = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_name,width,height",
        ])
        .args(["-of", "csv=p=0"])
        .arg(&path)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim_end_matches(',').to_string())
        .collect()
}

fn x265_available() -> bool {
    std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .output()
        .is_ok_and(|o| {
            let out = String::from_utf8_lossy(&o.stdout);
            out.contains("libx265") && out.contains("libx264")
        })
}

#[sqlx::test(migrations = "./migrations")]
async fn hevc_videos_get_a_browser_friendly_copy(pool: PgPool) {
    if !x265_available() {
        eprintln!("skipping: ffmpeg without libx264/libx265");
        return;
    }
    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;
    let (bob, _) = app.user("bob").await;

    // What an iPhone records: 10-bit HEVC in a .mov, portrait by rotation tag.
    let iphone = clip(
        "mov",
        &[
            "-c:v",
            "libx265",
            "-x265-params",
            "log-level=none",
            "-pix_fmt",
            "yuv420p10le",
            "-tag:v",
            "hvc1",
        ],
        Some("90"),
    );
    let hevc = app.upload_one(&alice, "IMG_0001.MOV", &iphone).await["media_id"]
        .as_i64()
        .unwrap();
    let h264_mov = app
        .upload_one(
            &alice,
            "old.mov",
            &clip("mov", &["-c:v", "libx264", "-pix_fmt", "yuv420p"], None),
        )
        .await["media_id"]
        .as_i64()
        .unwrap();
    let mp4 = app
        .upload_one(
            &alice,
            "android.mp4",
            &clip("mp4", &["-c:v", "libx264", "-pix_fmt", "yuv420p"], None),
        )
        .await["media_id"]
        .as_i64()
        .unwrap();
    let trashed = app
        .upload_one(
            &alice,
            "trashed.mov",
            &clip(
                "mov",
                &["-c:v", "libx264", "-pix_fmt", "yuv420p"],
                Some("180"),
            ),
        )
        .await["media_id"]
        .as_i64()
        .unwrap();
    assert_eq!(
        app.status(Method::DELETE, &format!("/media/{trashed}"), &alice)
            .await,
        StatusCode::NO_CONTENT
    );

    let playback = |id: i64| {
        let app = &app;
        let alice = alice.clone();
        async move {
            app.json(Method::GET, &format!("/media/{id}"), &alice, None)
                .await
                .json()["metadata"]["playback"]
                .clone()
        }
    };
    let stream = |id: i64,
                  query: &'static str,
                  token: String,
                  headers: Vec<(&'static str, &'static str)>| {
        let app = &app;
        async move {
            app.request(
                Method::GET,
                &format!("/media/{id}/stream{query}"),
                Some(&token),
                None,
                &headers,
            )
            .await
        }
    };

    // Not converted yet: the original is streamed.
    assert_eq!(playback(hevc).await, Value::Null);
    let res = stream(hevc, "", alice.clone(), vec![]).await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.headers[header::CONTENT_TYPE], "video/quicktime");
    assert_eq!(res.body.len(), iphone.len());

    // Trashed videos are skipped.
    let checked = crate::media::services::PlaybackService::run_pending(
        &pool,
        app.upload_dir.path(),
        &app.state.stop,
    )
    .await
    .unwrap();
    assert_eq!(checked, 3);

    assert_eq!(playback(hevc).await, "converted");
    assert_eq!(playback(h264_mov).await, "converted");
    assert_eq!(playback(mp4).await, "original");
    assert_eq!(playback(trashed).await, Value::Null);

    // The copy is H.264 + AAC MP4, turned upright.
    let res = stream(hevc, "", alice.clone(), vec![]).await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.headers[header::CONTENT_TYPE], "video/mp4");
    assert_eq!(res.headers[header::ACCEPT_RANGES], "bytes");
    assert_eq!(&res.body[4..8], b"ftyp");
    assert_eq!(probe_streams(&res.body), ["h264,240,320", "aac"]);
    let copy_len = res.body.len();

    // Range requests work on the copy (browsers seek with them).
    let res = stream(hevc, "", alice.clone(), vec![("range", "bytes=0-99")]).await;
    assert_eq!(res.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        res.headers[header::CONTENT_RANGE],
        format!("bytes 0-99/{copy_len}")
    );
    assert_eq!(res.body.len(), 100);

    // The original is still there on request, untouched.
    let res = stream(hevc, "?original=true", alice.clone(), vec![]).await;
    assert_eq!(res.headers[header::CONTENT_TYPE], "video/quicktime");
    assert_eq!(res.body, iphone);
    let detail = app
        .json(Method::GET, &format!("/media/{hevc}"), &alice, None)
        .await
        .json();
    assert_eq!(detail["metadata"]["video_codec"], "hevc");

    // H.264 .mov is only repackaged: same picture size, rotation kept.
    let res = stream(h264_mov, "", alice.clone(), vec![]).await;
    assert_eq!(res.headers[header::CONTENT_TYPE], "video/mp4");
    assert_eq!(probe_streams(&res.body), ["h264,320,240", "aac"]);

    // Plays as stored: no copy.
    let res = stream(mp4, "", alice.clone(), vec![]).await;
    assert_eq!(res.headers[header::CONTENT_TYPE], "video/mp4");
    let copies = || {
        files_under(app.upload_dir.path())
            .into_iter()
            .filter(|p| p.extension().is_some_and(|e| e == "mp4"))
            .filter(|p| p.to_string_lossy().contains("/previews/"))
            .count()
    };
    assert_eq!(copies(), 2);

    // Someone else's video stays private.
    let res = stream(hevc, "", bob.clone(), vec![]).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);

    // A restored video is converted on the next pass.
    assert_eq!(
        app.status(Method::POST, &format!("/media/{trashed}/restore"), &alice)
            .await,
        StatusCode::NO_CONTENT
    );
    crate::media::services::PlaybackService::run_pending(
        &pool,
        app.upload_dir.path(),
        &app.state.stop,
    )
    .await
    .unwrap();
    assert_eq!(playback(trashed).await, "converted");
    assert_eq!(copies(), 3);

    // A missing copy is remade rather than breaking playback.
    let hevc_copy = files_under(app.upload_dir.path())
        .into_iter()
        .find(|p| {
            p.to_string_lossy().contains("/previews/") && p.to_string_lossy().contains("IMG_0001")
        })
        .unwrap();
    std::fs::remove_file(&hevc_copy).unwrap();
    let res = stream(hevc, "", alice.clone(), vec![]).await;
    assert_eq!(res.headers[header::CONTENT_TYPE], "video/quicktime");
    assert_eq!(playback(hevc).await, Value::Null);
    crate::media::services::PlaybackService::run_pending(
        &pool,
        app.upload_dir.path(),
        &app.state.stop,
    )
    .await
    .unwrap();
    assert!(hevc_copy.exists());

    // Deleting for good removes the copy with the original.
    for id in [hevc, h264_mov, trashed] {
        assert_eq!(
            app.status(Method::DELETE, &format!("/media/{id}"), &alice)
                .await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            app.status(Method::DELETE, &format!("/media/{id}/permanent"), &alice)
                .await,
            StatusCode::NO_CONTENT
        );
    }
    assert_eq!(copies(), 0);
}

#[sqlx::test(migrations = "./migrations")]
async fn unreadable_videos_are_marked_failed_and_streamed_as_stored(pool: PgPool) {
    if !ffmpeg_available() {
        eprintln!("skipping: ffmpeg not on PATH");
        return;
    }
    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;

    // Sniffed as a video, but not one ffmpeg can read.
    let mut data = b"\x00\x00\x00\x14ftypqt  \x00\x00\x00\x00qt  ".to_vec();
    data.extend(std::iter::repeat_n(0u8, 2048));
    let id = app.upload_one(&alice, "broken.mov", &data).await["media_id"]
        .as_i64()
        .unwrap();
    let detail = app
        .json(Method::GET, &format!("/media/{id}"), &alice, None)
        .await
        .json();
    assert_eq!(detail["media_type"], "Video", "{detail}");

    crate::media::services::PlaybackService::run_pending(
        &pool,
        app.upload_dir.path(),
        &app.state.stop,
    )
    .await
    .unwrap();
    let detail = app
        .json(Method::GET, &format!("/media/{id}"), &alice, None)
        .await
        .json();
    assert_eq!(detail["metadata"]["playback"], "failed");

    let res = app
        .request(
            Method::GET,
            &format!("/media/{id}/stream"),
            Some(&alice),
            None,
            &[],
        )
        .await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.body, data);

    // A video whose original is missing (e.g. a disk not mounted yet) is
    // left unchecked and tried again later, not marked failed.
    let gone = app
        .upload_one(&alice, "gone.mp4", &video_with_metadata("mp4", &[]))
        .await["media_id"]
        .as_i64()
        .unwrap();
    let stored = sqlx::query_scalar!("select filepath from media where id = $1", gone as i32)
        .fetch_one(&pool)
        .await
        .unwrap();
    let parked = format!("{stored}.away");
    std::fs::rename(&stored, &parked).unwrap();
    crate::media::services::PlaybackService::run_pending(
        &pool,
        app.upload_dir.path(),
        &app.state.stop,
    )
    .await
    .unwrap();
    let detail = app
        .json(Method::GET, &format!("/media/{gone}"), &alice, None)
        .await
        .json();
    assert_eq!(detail["metadata"]["playback"], Value::Null);
    std::fs::rename(&parked, &stored).unwrap();
    crate::media::services::PlaybackService::run_pending(
        &pool,
        app.upload_dir.path(),
        &app.state.stop,
    )
    .await
    .unwrap();
    let detail = app
        .json(Method::GET, &format!("/media/{gone}"), &alice, None)
        .await
        .json();
    assert_eq!(detail["metadata"]["playback"], "original");

    // Not retried on every pass.
    let checked = crate::media::services::PlaybackService::run_pending(
        &pool,
        app.upload_dir.path(),
        &app.state.stop,
    )
    .await
    .unwrap();
    assert_eq!(checked, 0);
}

// ---------------------------------------------------------------- devices & admin

#[sqlx::test(migrations = "./migrations")]
async fn phones_report_backups_and_only_the_admin_sees_them(pool: PgPool) {
    let app = test_app(pool);
    let (admin, _) = app.user("admin").await;
    let (alice, _) = app.user("alice").await;
    let (bob, _) = app.user("bob").await;

    let report = |token: String, body: Value| {
        let app = &app;
        async move {
            app.request(
                Method::POST,
                "/devices/report",
                Some(&token),
                Some(body),
                &[],
            )
            .await
            .status
        }
    };

    // Alice's phone: a full backup yesterday, then a skipped attempt today.
    let yesterday = (chrono::Utc::now() - chrono::Duration::days(1)).to_rfc3339();
    assert_eq!(
        report(
            alice.clone(),
            json!({
                "device_key": "alice-phone", "name": "Alice's iPhone", "platform": "ios",
                "app_version": "1.0.0", "attempted_at": yesterday, "outcome": "complete",
                "backed_up": 120, "total": 120
            })
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        report(
            alice.clone(),
            json!({
                "device_key": "alice-phone", "name": "Alice's iPhone", "platform": "ios",
                "outcome": "skipped", "message": "Waiting for Wi-Fi"
            })
        )
        .await,
        StatusCode::NO_CONTENT
    );
    // A phone clock in the future isn't trusted.
    assert_eq!(
        report(
            bob.clone(),
            json!({
                "device_key": "bob-phone", "name": "Pixel 9", "platform": "android",
                "attempted_at": "2099-01-01T00:00:00Z", "outcome": "partial",
                "backed_up": 10, "total": 50
            })
        )
        .await,
        StatusCode::NO_CONTENT
    );
    // Bob using the same device key as Alice is a different phone.
    assert_eq!(
        report(
            bob.clone(),
            json!({
                "device_key": "alice-phone", "name": "Old tablet", "platform": "android",
                "outcome": "failed", "message": "Can't reach the server"
            })
        )
        .await,
        StatusCode::NO_CONTENT
    );
    app.upload_chunk(&alice, "a.png", 0, 1, &png_variant(21))
        .await;

    // Invalid reports.
    for bad in [
        json!({ "device_key": "", "name": "x", "platform": "ios", "outcome": "complete" }),
        json!({ "device_key": "k", "name": " ", "platform": "ios", "outcome": "complete" }),
        json!({ "device_key": "k", "name": "x", "platform": "windows", "outcome": "complete" }),
        json!({ "device_key": "k", "name": "x", "platform": "ios", "outcome": "great" }),
        json!({ "device_key": "k", "name": "x", "platform": "ios", "outcome": "complete", "total": -1 }),
    ] {
        let status = report(alice.clone(), bad.clone()).await;
        assert!(status.is_client_error(), "{bad}: {status}");
    }
    let res = app
        .request(Method::POST, "/devices/report", None, Some(json!({})), &[])
        .await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);

    // Only the admin sees the overview, and is told so by /user/self.
    for (token, admin_flag) in [(&alice, false), (&admin, true)] {
        let me = app
            .json(Method::GET, "/user/self", token, None)
            .await
            .json();
        assert_eq!(me["is_admin"], admin_flag);
    }
    let res = app.json(Method::GET, "/admin/backups", &alice, None).await;
    assert_eq!(res.status, StatusCode::FORBIDDEN);

    let res = app.json(Method::GET, "/admin/backups", &admin, None).await;
    assert_eq!(res.status, StatusCode::OK);
    let overview = res.json();
    assert_eq!(overview["stale_after_days"], 3);
    let users = overview["users"].as_array().unwrap();
    let names: Vec<_> = users
        .iter()
        .map(|u| u["username"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["admin", "alice", "bob"]);

    let alice_row = &users[1];
    assert_eq!(alice_row["library_count"], 1);
    assert!(alice_row["last_upload_at"].is_string());
    let phones = alice_row["devices"].as_array().unwrap();
    assert_eq!(phones.len(), 1);
    let phone = &phones[0];
    assert_eq!(phone["name"], "Alice's iPhone");
    assert_eq!(phone["app_version"], "1.0.0");
    // The skip didn't wipe the last complete backup or the counts.
    assert_eq!(phone["last_error"], "Waiting for Wi-Fi");
    assert_eq!(phone["backed_up"], 120);
    assert_eq!(phone["total"], 120);
    let complete =
        chrono::DateTime::parse_from_rfc3339(phone["last_complete_at"].as_str().unwrap()).unwrap();
    let attempt =
        chrono::DateTime::parse_from_rfc3339(phone["last_attempt_at"].as_str().unwrap()).unwrap();
    assert!(attempt > complete);

    let bob_phones = users[2]["devices"].as_array().unwrap();
    assert_eq!(bob_phones.len(), 2);
    let pixel = bob_phones.iter().find(|d| d["name"] == "Pixel 9").unwrap();
    assert!(pixel["last_complete_at"].is_null());
    assert_eq!(pixel["last_error"], "Didn't finish");
    let attempted =
        chrono::DateTime::parse_from_rfc3339(pixel["last_attempt_at"].as_str().unwrap()).unwrap();
    assert!(attempted.with_timezone(&chrono::Utc) <= chrono::Utc::now());
    // Device keys and other internals aren't exposed.
    assert!(pixel.get("device_key").is_none());
}

#[sqlx::test(migrations = "./migrations")]
async fn only_the_admin_starts_scans_and_backups(pool: PgPool) {
    let backup_dir = tempfile::tempdir().unwrap();
    let dir = backup_dir.path().to_path_buf();
    let make =
        move |_: &Path| backup_config(&dir, "postgres://unused".into(), "/nonexistent/pg_dump");
    let app = build_test_app(pool, 0, Some(&make));
    let (alice, _) = app.user("alice").await;

    for path in ["/storage/scan", "/storage/backup"] {
        let res = app
            .request(Method::POST, path, Some(&alice), None, &[])
            .await;
        assert_eq!(res.status, StatusCode::FORBIDDEN, "{path}");
        assert_eq!(res.json()["message"], "This is for the admin only");
    }
    // Nothing was started.
    let status = app.storage_status(&alice).await;
    assert!(status["scan"]["running"].is_null() && status["scan"]["last"].is_null());
    assert!(status["backup"]["running"].is_null() && status["backup"]["last"].is_null());

    // The admin can start both.
    let admin = app.admin().await;
    for path in ["/storage/scan", "/storage/backup"] {
        let res = app
            .request(Method::POST, path, Some(&admin), None, &[])
            .await;
        assert_eq!(res.status, StatusCode::ACCEPTED, "{path}: {:?}", res.json());
    }
}

// ---------------------------------------------------------------- live photos

/// A JPEG like an iPhone's Live Photo still: an Apple MakerNote with `id`.
fn live_still(id: &str, seed: u8) -> Vec<u8> {
    use exif::{Field, In, Tag, Value};

    let img = image::RgbImage::from_fn(40, 30, |x, y| image::Rgb([seed, x as u8 * 6, y as u8 * 8]));
    let mut jpeg = std::io::Cursor::new(Vec::new());
    img.write_to(&mut jpeg, image::ImageFormat::Jpeg).unwrap();
    let jpeg = jpeg.into_inner();

    let fields = [
        Field {
            tag: Tag::Make,
            ifd_num: In::PRIMARY,
            value: Value::Ascii(vec![b"Apple".to_vec()]),
        },
        Field {
            tag: Tag::MakerNote,
            ifd_num: In::PRIMARY,
            value: Value::Undefined(
                crate::media::services::makernote(&[(0x0001, "x"), (0x0011, id)]),
                0,
            ),
        },
    ];
    let mut writer = exif::experimental::Writer::new();
    for f in &fields {
        writer.push_field(f);
    }
    let mut tiff = std::io::Cursor::new(Vec::new());
    writer.write(&mut tiff, false).unwrap();
    let tiff = tiff.into_inner();

    let mut out = jpeg[..2].to_vec();
    out.extend_from_slice(&[0xFF, 0xE1]);
    out.extend_from_slice(&((2 + 6 + tiff.len()) as u16).to_be_bytes());
    out.extend_from_slice(b"Exif\0\0");
    out.extend_from_slice(&tiff);
    out.extend_from_slice(&jpeg[2..]);
    out
}

/// A clip like a Live Photo's: QuickTime with Apple's content identifier.
fn live_clip(id: &str, seed: u8) -> Vec<u8> {
    let tag = format!("com.apple.quicktime.content.identifier={id}");
    // The comment makes each clip's bytes (and hash) different.
    let comment = format!("comment=clip {seed}");
    video_with_metadata(
        "mov",
        &[
            "-movflags",
            "use_metadata_tags",
            "-metadata",
            &tag,
            "-metadata",
            &comment,
        ],
    )
}

#[sqlx::test(migrations = "./migrations")]
async fn live_photos_pair_with_their_clips(pool: PgPool) {
    if !ffmpeg_available() {
        eprintln!("skipping: ffmpeg not on PATH");
        return;
    }
    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;
    let (bob, _) = app.user("bob").await;
    let upload = |token: String, name: &'static str, data: Vec<u8>| {
        let app = &app;
        async move {
            app.upload_one(&token, name, &data).await["media_id"]
                .as_i64()
                .unwrap()
        }
    };
    let detail = |id: i64| {
        let app = &app;
        let alice = alice.clone();
        async move {
            app.json(Method::GET, &format!("/media/{id}"), &alice, None)
                .await
                .json()
        }
    };
    let list = |body: Value| {
        let app = &app;
        let alice = alice.clone();
        async move { app.list_with(&alice, "/media/list", body).await }
    };

    // Photo first, then its clip.
    let p1 = upload(alice.clone(), "IMG_0001.JPG", live_still("LIVE-ONE", 1)).await;
    let v1 = upload(alice.clone(), "IMG_0001.MOV", live_clip("LIVE-ONE", 1)).await;
    // Clip first, then its photo.
    let v2 = upload(alice.clone(), "IMG_0002.MOV", live_clip("LIVE-TWO", 2)).await;
    let p2 = upload(alice.clone(), "IMG_0002.JPG", live_still("LIVE-TWO", 2)).await;
    // A still whose clip never came, and Bob's clip with Alice's identifier.
    let alone = upload(alice.clone(), "IMG_0003.JPG", live_still("LIVE-THREE", 3)).await;
    let bobs = upload(bob.clone(), "IMG_0004.MOV", live_clip("LIVE-THREE", 4)).await;

    assert_eq!(detail(p1).await["live_video_id"], v1);
    assert_eq!(detail(p2).await["live_video_id"], v2);
    assert_eq!(detail(alone).await["live_video_id"], Value::Null);
    let res = app
        .json(Method::GET, &format!("/media/{bobs}"), &bob, None)
        .await;
    assert_eq!(res.json()["live_video_id"], Value::Null);

    // The library shows the stills, each knowing its clip; clips are hidden.
    let all = list(json!({ "limit": 50 })).await;
    let mut shown: Vec<(i64, Value)> = all["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["id"].as_i64().unwrap(), m["live_video_id"].clone()))
        .collect();
    shown.sort_by_key(|(id, _)| *id);
    assert_eq!(
        shown,
        vec![(p1, json!(v1)), (p2, json!(v2)), (alone, Value::Null)]
    );
    assert_eq!(all["pagination"]["total"], 3);
    let videos = list(json!({ "limit": 50, "media_type": "video" })).await;
    assert_eq!(videos["data"], json!([]), "{videos}");
    // The clip itself still streams (for playing the motion).
    let res = app
        .request(
            Method::GET,
            &format!("/media/{v1}/stream"),
            Some(&alice),
            None,
            &[],
        )
        .await;
    assert_eq!(res.status, StatusCode::OK);

    // A zip of the photo carries both files.
    let res = app
        .json(
            Method::POST,
            "/media/zip",
            &alice,
            Some(json!({ "media_ids": [p2] })),
        )
        .await;
    assert_eq!(res.status, StatusCode::CREATED, "{:?}", res.json());
    assert_eq!(res.json()["count"], 2);

    // The clip follows its photo into the trash and back.
    assert_eq!(
        app.status(Method::DELETE, &format!("/media/{p1}"), &alice)
            .await,
        StatusCode::NO_CONTENT
    );
    assert!(detail(v1).await["trashed_at"].is_string());
    let trash = app
        .list_with(&alice, "/media/trash/list", json!({ "limit": 50 }))
        .await;
    let ids: Vec<i64> = trash["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, vec![p1]);
    assert_eq!(trash["pagination"]["total"], 1);
    assert_eq!(
        app.status(Method::POST, &format!("/media/{p1}/restore"), &alice)
            .await,
        StatusCode::NO_CONTENT
    );
    assert!(detail(v1).await["trashed_at"].is_null());

    // Deleting the photo for good deletes the clip and its file too.
    let clip_path: String =
        sqlx::query_scalar!("select filepath from media where id = $1", v1 as i32)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(Path::new(&clip_path).exists());
    assert_eq!(
        app.status(Method::DELETE, &format!("/media/{p1}"), &alice)
            .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        app.status(Method::DELETE, &format!("/media/{p1}/permanent"), &alice)
            .await,
        StatusCode::NO_CONTENT
    );
    assert!(!Path::new(&clip_path).exists());
    let res = app
        .request(
            Method::GET,
            &format!("/media/{v1}"),
            Some(&alice),
            None,
            &[],
        )
        .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);

    // A clip uploaded after its photo was trashed lands in the trash with it.
    assert_eq!(
        app.status(Method::DELETE, &format!("/media/{alone}"), &alice)
            .await,
        StatusCode::NO_CONTENT
    );
    let late = upload(alice.clone(), "IMG_0003.MOV", live_clip("LIVE-THREE", 3)).await;
    assert!(detail(late).await["trashed_at"].is_string());
    assert_eq!(detail(alone).await["live_video_id"], late);
}

/// A JPEG whose EXIF says it was taken at `date` ("2024:01:02 05:00:00"),
/// with `offset` ("+05:45") as its time zone when given.
fn jpeg_taken(seed: u8, date: &str, offset: Option<&str>) -> Vec<u8> {
    use exif::{Field, In, Tag, Value};

    let img = image::RgbImage::from_fn(40, 30, |x, y| image::Rgb([seed, x as u8 * 6, y as u8 * 8]));
    let mut jpeg = std::io::Cursor::new(Vec::new());
    img.write_to(&mut jpeg, image::ImageFormat::Jpeg).unwrap();
    let jpeg = jpeg.into_inner();

    let ascii = |tag, text: &str| Field {
        tag,
        ifd_num: In::PRIMARY,
        value: Value::Ascii(vec![text.as_bytes().to_vec()]),
    };
    let mut fields = vec![ascii(Tag::DateTimeOriginal, date)];
    if let Some(offset) = offset {
        fields.push(ascii(Tag::OffsetTimeOriginal, offset));
    }
    let mut writer = exif::experimental::Writer::new();
    for f in &fields {
        writer.push_field(f);
    }
    let mut tiff = std::io::Cursor::new(Vec::new());
    writer.write(&mut tiff, false).unwrap();
    let tiff = tiff.into_inner();

    let mut out = jpeg[..2].to_vec();
    out.extend_from_slice(&[0xFF, 0xE1]);
    out.extend_from_slice(&((2 + 6 + tiff.len()) as u16).to_be_bytes());
    out.extend_from_slice(b"Exif\0\0");
    out.extend_from_slice(&tiff);
    out.extend_from_slice(&jpeg[2..]);
    out
}

#[sqlx::test(migrations = "./migrations")]
async fn capture_dates_order_by_moment_and_group_by_local_day(pool: PgPool) {
    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;
    let upload = |name: &'static str, data: Vec<u8>| {
        let app = &app;
        let alice = alice.clone();
        async move {
            app.upload_one(&alice, name, &data).await["media_id"]
                .as_i64()
                .unwrap()
        }
    };

    // 05:00 on 2 January in Kathmandu is 23:15 UTC on 1 January.
    let kathmandu = upload(
        "ktm.jpg",
        jpeg_taken(1, "2024:01:02 05:00:00", Some("+05:45")),
    )
    .await;
    // Ten minutes later, by the iPhone's local date tag.
    let video = if ffmpeg_available() {
        Some(
            upload(
                "ktm.mov",
                video_with_metadata(
                    "mov",
                    &[
                        "-movflags",
                        "use_metadata_tags",
                        "-metadata",
                        "com.apple.quicktime.creationdate=2024-01-02T05:10:00+0545",
                        "-metadata",
                        "creation_time=2024-01-01T23:25:00Z",
                    ],
                ),
            )
            .await,
        )
    } else {
        eprintln!("ffmpeg not found; skipping the video");
        None
    };
    // 23:30 on 1 January in London: later than both, but on the 1st.
    let london = upload(
        "london.jpg",
        jpeg_taken(2, "2024:01:01 23:30:00", Some("+00:00")),
    )
    .await;
    // No tags at all: the filename has the date.
    let screenshot = upload("Screenshot_20231231-120000.png", png_variant(3)).await;

    let detail = |id: i64| {
        let app = &app;
        let alice = alice.clone();
        async move {
            app.request(
                Method::GET,
                &format!("/media/{id}"),
                Some(&alice),
                None,
                &[],
            )
            .await
            .json()["metadata"]
                .clone()
        }
    };
    let k = detail(kathmandu).await;
    assert_eq!(k["taken_at"], "2024-01-01T23:15:00Z");
    assert_eq!(k["taken_at_local"], "2024-01-02T05:00:00");
    assert_eq!(k["taken_at_source"], "exif");
    let s = detail(screenshot).await;
    assert_eq!(s["taken_at_local"], "2023-12-31T12:00:00");
    assert_eq!(s["taken_at_source"], "filename");
    if let Some(video) = video {
        let v = detail(video).await;
        assert_eq!(v["taken_at"], "2024-01-01T23:25:00Z");
        assert_eq!(v["taken_at_local"], "2024-01-02T05:10:00");
        assert_eq!(v["taken_at_source"], "video");
    }

    // Newest moment first, whatever the time zone.
    let list = app
        .json(Method::POST, "/media/list", &alice, Some(json!({})))
        .await
        .json();
    let mut expected = vec![london];
    expected.extend(video);
    expected.extend([kathmandu, screenshot]);
    assert_eq!(TestApp::ids(&list), expected);

    // "On this day" goes by the local day: the London photo is on the 1st.
    let on_jan_2 = app
        .json(
            Method::POST,
            "/media/on-this-day",
            &alice,
            Some(json!({ "date": "2026-01-02" })),
        )
        .await
        .json();
    let mut ids: Vec<i64> = TestApp::ids(&json!({ "data": on_jan_2["years"][0]["items"] }));
    ids.sort();
    let mut want = vec![kathmandu];
    want.extend(video);
    want.sort();
    assert_eq!(ids, want);

    // The backfill works the same dates out again from the files...
    sqlx::query(
        "update media_metadata
         set taken_at = null, taken_at_local = null, taken_at_source = null,
             dates_checked_at = null",
    )
    .execute(&pool)
    .await
    .unwrap();
    let pending = 3 + video.is_some() as usize;
    assert_eq!(
        crate::media::services::CaptureDateService::run_pending(&pool, chrono_tz::UTC)
            .await
            .unwrap(),
        pending
    );
    let again = detail(kathmandu).await;
    for key in ["taken_at", "taken_at_local", "taken_at_source"] {
        assert_eq!(again[key], k[key], "{key}");
    }
    assert_eq!(detail(screenshot).await["taken_at_source"], "filename");

    // ...and leaves media whose file is missing for later, rather than
    // dating it without the file's own tags.
    let path: String = sqlx::query_scalar("select filepath from media where id = $1")
        .bind(kathmandu as i32)
        .fetch_one(&pool)
        .await
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    sqlx::query("update media_metadata set dates_checked_at = null")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        crate::media::services::CaptureDateService::run_pending(&pool, chrono_tz::UTC)
            .await
            .unwrap(),
        pending - 1
    );
    assert_eq!(detail(kathmandu).await["taken_at_source"], "exif");
}

#[sqlx::test(migrations = "./migrations")]
async fn phone_details_fill_in_dates_kinds_and_favourites(pool: PgPool) {
    use crate::media::services::CaptureDateService;

    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;
    let (bob, _) = app.user("bob").await;
    let id = |v: Value| v["media_id"].as_i64().unwrap();

    // No date of its own.
    let plain = id(app
        .upload_one(&alice, "photo.jpg", &jpeg_with_orientation_6())
        .await);
    // The camera's clock (20:00) but no time zone: Bangkok, UTC+7.
    let clock_only = id(app
        .upload_one(
            &alice,
            "bkk.jpg",
            &jpeg_taken(5, "2024:03:01 20:00:00", None),
        )
        .await);
    // Its own date with a time zone, which the phone can't override.
    let zoned = id(app
        .upload_one(
            &alice,
            "zoned.jpg",
            &jpeg_taken(6, "2024:03:01 20:00:00", Some("+07:00")),
        )
        .await);

    let ms = |s: &str| {
        chrono::DateTime::parse_from_rfc3339(s)
            .unwrap()
            .timestamp_millis()
    };
    let send = |token: String, items: Value| {
        let app = &app;
        async move {
            app.json(
                Method::POST,
                "/media/device-details",
                &token,
                Some(json!({ "items": items })),
            )
            .await
        }
    };

    let res = send(
        alice.clone(),
        json!([
            { "media_id": plain, "taken_at": ms("2022-07-07T07:07:07Z"),
              "subtypes": ["panorama", "nonsense"], "favorite": true },
            { "media_id": clock_only, "taken_at": ms("2024-03-01T13:00:04Z") },
            { "media_id": zoned, "taken_at": ms("2020-01-01T00:00:00Z") },
        ]),
    )
    .await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json());
    assert_eq!(res.json()["updated"], 3);

    // Someone else's media is skipped, and requests are bounded.
    assert_eq!(
        send(
            bob.clone(),
            json!([{ "media_id": plain, "favorite": true }])
        )
        .await
        .json()["updated"],
        0
    );
    let too_many: Vec<Value> = (0..501).map(|_| json!({ "media_id": plain })).collect();
    assert_eq!(
        send(alice.clone(), json!(too_many)).await.status,
        StatusCode::BAD_REQUEST
    );

    // The date worker picks the changes up.
    assert_eq!(
        CaptureDateService::run_pending(&pool, chrono_tz::UTC)
            .await
            .unwrap(),
        2
    );

    let detail = |id: i64| {
        let app = &app;
        let alice = alice.clone();
        async move {
            app.request(
                Method::GET,
                &format!("/media/{id}"),
                Some(&alice),
                None,
                &[],
            )
            .await
            .json()
        }
    };
    let p = detail(plain).await;
    assert_eq!(p["metadata"]["taken_at"], "2022-07-07T07:07:07Z");
    assert_eq!(p["metadata"]["taken_at_source"], "phone");
    assert_eq!(p["metadata"]["subtypes"], json!(["panorama"]));
    assert!(p["favorited_at"].is_string());

    let c = detail(clock_only).await["metadata"].clone();
    assert_eq!(c["taken_at"], "2024-03-01T13:00:00Z");
    assert_eq!(c["taken_at_local"], "2024-03-01T20:00:00");
    assert_eq!(c["taken_at_source"], "exif_local");

    let z = detail(zoned).await["metadata"].clone();
    assert_eq!(z["taken_at"], "2024-03-01T13:00:00Z");
    assert_eq!(z["taken_at_source"], "exif");

    // The phone's favourite only counts the first time.
    assert_eq!(
        app.status(Method::DELETE, &format!("/media/{plain}/favorite"), &alice)
            .await,
        StatusCode::NO_CONTENT
    );
    send(
        alice.clone(),
        json!([{ "media_id": plain, "favorite": true }]),
    )
    .await;
    assert!(detail(plain).await["favorited_at"].is_null());
}

#[sqlx::test(migrations = "./migrations")]
async fn screenshots_can_be_hidden_or_shown_alone(pool: PgPool) {
    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;
    let id = |v: Value| v["media_id"].as_i64().unwrap();

    let photo = id(app
        .upload_one(
            &alice,
            "beach.jpg",
            &jpeg_taken(7, "2024:05:05 10:00:00", None),
        )
        .await);
    let shot = id(app
        .upload_one(&alice, "Screenshot_20240506-090000.png", &png_variant(8))
        .await);
    // The browser's last-modified time dates a file with nothing else to go on.
    let res = app
        .upload_chunk_with_fields(
            &alice,
            "cat.jpg",
            None,
            0,
            1,
            &jpeg_with_orientation_6(),
            &[("lastModified", "1650000000000")],
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json());
    let cat = id(res.json());

    let ids = |body: Value| {
        let app = &app;
        let alice = alice.clone();
        async move {
            TestApp::ids(
                &app.json(Method::POST, "/media/list", &alice, Some(body))
                    .await
                    .json(),
            )
        }
    };
    assert_eq!(ids(json!({})).await, [shot, photo, cat]);
    assert_eq!(ids(json!({ "screenshots": "hide" })).await, [photo, cat]);
    assert_eq!(ids(json!({ "screenshots": "only" })).await, [shot]);

    let detail = app
        .request(
            Method::GET,
            &format!("/media/{cat}"),
            Some(&alice),
            None,
            &[],
        )
        .await
        .json();
    assert_eq!(detail["metadata"]["taken_at"], "2022-04-15T05:20:00Z");
    assert_eq!(detail["metadata"]["taken_at_source"], "browser");
    let detail = app
        .request(
            Method::GET,
            &format!("/media/{shot}"),
            Some(&alice),
            None,
            &[],
        )
        .await
        .json();
    assert_eq!(detail["metadata"]["subtypes"], json!(["screenshot"]));

    let months = app
        .json(
            Method::POST,
            "/media/timeline",
            &alice,
            Some(json!({ "screenshots": "hide" })),
        )
        .await
        .json();
    let total: i64 = months["months"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["count"].as_i64().unwrap())
        .sum();
    assert_eq!(total, 2);
}

#[sqlx::test(migrations = "./migrations")]
async fn thumbnail_size_is_the_shape_as_shown(pool: PgPool) {
    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;

    // Stored 64x48 with "rotate 90°" in its EXIF: shown as a 48x64 portrait.
    let id = app
        .upload_one(&alice, "portrait.jpg", &jpeg_with_orientation_6())
        .await["media_id"]
        .as_i64()
        .unwrap();
    let shape = || {
        let app = &app;
        let alice = alice.clone();
        async move {
            let list = app
                .json(Method::POST, "/media/list", &alice, Some(json!({})))
                .await
                .json();
            let meta = &list["data"][0]["media_metadata"];
            (meta["thumb_width"].clone(), meta["thumb_height"].clone())
        }
    };
    assert_eq!(shape().await, (json!(48), json!(64)));

    // A quarter turn by the user swaps it.
    let res = app
        .json(
            Method::POST,
            &format!("/media/{id}/rotate"),
            &alice,
            Some(json!({ "by": 90 })),
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json());
    assert_eq!(shape().await, (json!(64), json!(48)));

    // Sizes for thumbnails made before they were stored are read back.
    sqlx::query("update media_metadata set thumb_width = null, thumb_height = null")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        crate::media::services::ThumbnailService::backfill_sizes(&pool, app.upload_dir.path())
            .await
            .unwrap(),
        1
    );
    assert_eq!(shape().await, (json!(64), json!(48)));
}

#[sqlx::test(migrations = "./migrations")]
async fn re_reading_dates_never_drops_a_known_one(pool: PgPool) {
    use crate::media::services::CaptureDateService;

    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;
    // No date in the file or its name.
    let id = app.upload_one(&alice, "cat.png", &png_variant(42)).await["media_id"]
        .as_i64()
        .unwrap();

    // A date it got some other way (e.g. before dates were read this way).
    sqlx::query(SET_TAKEN)
        .bind(id as i32)
        .bind("2019-06-15 08:00:00")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("update media_metadata set dates_checked_at = null")
        .execute(&pool)
        .await
        .unwrap();

    assert_eq!(
        CaptureDateService::run_pending(&pool, chrono_tz::UTC)
            .await
            .unwrap(),
        1
    );
    let meta = app
        .request(
            Method::GET,
            &format!("/media/{id}"),
            Some(&alice),
            None,
            &[],
        )
        .await
        .json()["metadata"]
        .clone();
    assert_eq!(meta["taken_at_local"], "2019-06-15T08:00:00");
    assert_eq!(meta["taken_at_source"], "exif");
}

// ---------------------------------------------------------------- finishing uploads

/// `temp/` of the only user with a folder.
fn temp_dir(app: &TestApp) -> std::path::PathBuf {
    user_folder(app).join("temp")
}

fn user_folder(app: &TestApp) -> std::path::PathBuf {
    std::fs::read_dir(app.upload_dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.is_dir())
        .unwrap()
}

/// Makes every new row of `table` fail, as a broken database would.
async fn break_inserts(pool: &PgPool, table: &str) {
    let sql = format!("alter table {table} add constraint broken check (id < 0) not valid");
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap();
}

async fn mend_inserts(pool: &PgPool, table: &str) {
    let sql = format!("alter table {table} drop constraint broken");
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap();
}

async fn count(pool: &PgPool, table: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select count(*) from {table}")))
        .fetch_one(pool)
        .await
        .unwrap()
}

impl TestApp {
    /// Sends chunk `n` of `data` cut in two, with an upload id.
    async fn half(&self, token: &str, id: &str, n: usize, data: &[u8]) -> TestResponse {
        let (first, second) = data.split_at(data.len() / 2);
        let chunk = if n == 0 { first } else { second };
        self.upload_chunk_with_id(token, "x.png", Some(id), n, 2, chunk)
            .await
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn same_name_without_an_upload_id_never_loses_a_photo(pool: PgPool) {
    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;
    let mut ids = std::collections::HashSet::new();

    for seed in [1, 2] {
        let res = app
            .upload_chunk(&alice, "IMG_1.png", 0, 1, &png_variant(seed))
            .await;
        ids.insert(res.json()["media_id"].as_i64().unwrap());
    }
    assert_eq!(ids.len(), 2, "one after the other");

    for round in 0..10u8 {
        let (a, b) = (png_variant(10 + round * 2), png_variant(11 + round * 2));
        let (x, y) = tokio::join!(
            app.upload_chunk(&alice, "IMG_1.png", 0, 1, &a),
            app.upload_chunk(&alice, "IMG_1.png", 0, 1, &b),
        );
        for (res, sent) in [(x, &a), (y, &b)] {
            let id = res.json()["media_id"].as_i64().expect("stored");
            assert!(ids.insert(id), "round {round}: an answer for another photo");
            let path: String = sqlx::query_scalar("select filepath from media where id = $1")
                .bind(id as i32)
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(&std::fs::read(path).unwrap(), sent, "round {round}");
        }
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn a_failed_finish_keeps_the_chunks_and_a_retry_finishes(pool: PgPool) {
    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;
    let png = png_bytes();

    // The photo's row, and then its details: neither may be stored alone.
    for (seed, table) in [(0, "media"), (1, "media_metadata")] {
        let data = if seed == 0 {
            png.clone()
        } else {
            png_variant(seed)
        };
        let before = count(&pool, "media").await;
        break_inserts(&pool, table).await;
        app.half(&alice, table, 0, &data).await;
        let res = app.half(&alice, table, 1, &data).await;
        assert_eq!(res.status, StatusCode::INTERNAL_SERVER_ERROR, "{table}");
        assert_eq!(res.json()["media_id"], Value::Null);
        assert_eq!(
            count(&pool, "media").await,
            before,
            "{table}: half recorded"
        );
        mend_inserts(&pool, table).await;

        // Like the web page: only the chunk that failed is sent again.
        let res = app.half(&alice, table, 1, &data).await;
        assert_eq!(res.status, StatusCode::OK);
        assert!(res.json()["media_id"].is_i64(), "{table}: {:?}", res.json());
        assert_eq!(count(&pool, "media_metadata").await, before + 1);
    }
    assert_eq!(stored_media_files(app.upload_dir.path()).len(), 2);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_leftover_from_a_stopped_server_does_not_block_a_retry(pool: PgPool) {
    use crate::media::services::FileService;

    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;
    let png = png_bytes();
    app.half(&alice, "phone-1", 0, &png).await;

    // What an older version left when it was stopped while finishing.
    let key = FileService::upload_session_key("x.png", 2, Some("phone-1"));
    let old = temp_dir(&app).join(format!("{key}.assembling"));
    std::fs::create_dir(&old).unwrap();
    std::fs::write(old.join("chunk_0"), &png[..png.len() / 2]).unwrap();

    app.half(&alice, "phone-1", 0, &png).await;
    let res = app.half(&alice, "phone-1", 1, &png).await;
    assert!(res.json()["media_id"].is_i64(), "{:?}", res.json());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_finish_goes_on_when_the_phone_disconnects(pool: PgPool) {
    let app = Arc::new(test_app(pool.clone()));
    let (alice, _) = app.user("alice").await;
    let png = png_bytes();
    app.half(&alice, "phone-1", 0, &png).await;

    // Holds the finish at its first new row.
    let mut hold = pool.begin().await.unwrap();
    sqlx::query("lock table media in share row exclusive mode")
        .execute(&mut *hold)
        .await
        .unwrap();
    let request = {
        let (app, alice, png) = (app.clone(), alice.clone(), png.clone());
        tokio::spawn(async move { app.half(&alice, "phone-1", 1, &png).await })
    };
    // Its file is in place, so only the row is missing.
    while stored_media_files(app.upload_dir.path()).is_empty() {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    request.abort();
    let _ = request.await;
    hold.rollback().await.unwrap();

    for _ in 0..500 {
        if count(&pool, "media").await == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(count(&pool, "media").await, 1);
    let res = app.half(&alice, "phone-1", 1, &png).await;
    assert!(res.json()["media_id"].is_i64(), "{:?}", res.json());
    assert_eq!(count(&pool, "media").await, 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_lost_answer_is_given_again_only_while_the_photo_is_safe(pool: PgPool) {
    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;
    let png = png_bytes();
    let send_all = async || {
        app.half(&alice, "phone-1", 0, &png).await;
        app.half(&alice, "phone-1", 1, &png).await.json()
    };

    let first = send_all().await;
    let id = first["media_id"].as_i64().unwrap();
    // The answer was lost: the last chunk alone gets it again.
    let again = app.half(&alice, "phone-1", 1, &png).await.json();
    assert_eq!(again["media_id"].as_i64(), Some(id));
    assert_eq!(again["file_id"], first["file_id"]);
    // The same id with other bytes is another file.
    let other = app.half(&alice, "phone-1", 1, &png_variant(7)).await;
    assert_eq!(other.json()["media_id"], Value::Null);

    // In the trash: no answer for the chunk alone; sent whole, it is restored.
    let uri = format!("/media/{id}");
    app.status(Method::DELETE, &uri, &alice).await;
    let res = app.half(&alice, "phone-1", 1, &png).await.json();
    assert_eq!(res["media_id"], Value::Null, "trashed");
    let res = send_all().await;
    assert_eq!(res["media_id"].as_i64(), Some(id));
    assert_eq!(res["restored"], true);

    // Damaged: the same, and it is repaired.
    let path: String = sqlx::query_scalar("select filepath from media where id = $1")
        .bind(id as i32)
        .fetch_one(&pool)
        .await
        .unwrap();
    let mut damaged = png.clone();
    damaged[40] ^= 1;
    std::fs::write(&path, damaged).unwrap();
    let res = app.half(&alice, "phone-1", 1, &png).await.json();
    assert_eq!(res["media_id"], Value::Null, "damaged");
    let res = send_all().await;
    assert_eq!(res["media_id"].as_i64(), Some(id));
    assert_eq!(res["repaired"], true);
    assert_eq!(std::fs::read(&path).unwrap(), png);

    // Deleted for good: stored as a new photo.
    app.status(Method::DELETE, &uri, &alice).await;
    app.status(Method::DELETE, &format!("{uri}/permanent"), &alice)
        .await;
    let res = app.half(&alice, "phone-1", 1, &png).await.json();
    assert_eq!(res["media_id"], Value::Null, "deleted for good");
    let res = send_all().await;
    assert!(res["media_id"].is_i64());
    assert_ne!(res["media_id"].as_i64(), Some(id));
    assert_eq!(res["duplicate"], false);
}

#[sqlx::test(migrations = "./migrations")]
async fn the_same_photo_sent_many_times_at_once_is_stored_once(pool: PgPool) {
    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;
    let png = png_bytes();
    let send = |id: &'static str| app.upload_chunk_with_id(&alice, "x.png", Some(id), 0, 1, &png);

    let (a, b, c, d) = tokio::join!(send("a"), send("a"), send("b"), send("c"));
    let ids: std::collections::HashSet<_> = [a, b, c, d]
        .iter()
        .map(|r| r.json()["media_id"].as_i64().expect("stored"))
        .collect();
    assert_eq!(ids.len(), 1);
    assert_eq!(count(&pool, "media").await, 1);
    assert_eq!(stored_media_files(app.upload_dir.path()).len(), 1);
}

fn finish_folders(app: &TestApp) -> usize {
    std::fs::read_dir(temp_dir(app))
        .unwrap()
        .filter(|e| {
            let name = e.as_ref().unwrap().file_name();
            name.to_string_lossy().contains(".finish-")
        })
        .count()
}

#[sqlx::test(migrations = "./migrations")]
async fn complete_uploads_are_kept_and_finished_in_the_background(pool: PgPool) {
    use crate::media::services::{CleanupService, FinishService, UploadFinisher};
    use std::time::Duration;

    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;
    break_inserts(&pool, "media").await;
    let res = app.upload_chunk(&alice, "a.png", 0, 1, &png_bytes()).await;
    assert_eq!(res.status, StatusCode::INTERNAL_SERVER_ERROR);
    // Another that lacks a chunk.
    app.half(&alice, "phone-1", 0, &png_variant(1)).await;

    // The sweep deletes only the one that can't be finished.
    let swept = CleanupService::remove_stale_upload_temp(app.upload_dir.path(), Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(swept, 1);
    assert_eq!(finish_folders(&app), 1);

    // It has just failed, so it isn't tried at once, even though it would work now.
    mend_inserts(&pool, "media").await;
    let finish = async |state: &AppState| {
        FinishService::finish_leftovers(state, Duration::ZERO)
            .await
            .unwrap()
    };
    assert_eq!(finish(&app.state).await, 0);

    // After a restart it is.
    let mut restarted = (*app.state).clone();
    restarted.uploads = UploadFinisher::default();
    assert_eq!(finish(&restarted).await, 1);
    assert_eq!(app.list(&alice).await["pagination"]["total"], 1);
    assert_eq!(finish_folders(&app), 0);
    assert_eq!(finish(&restarted).await, 0);
}

#[sqlx::test(migrations = "./migrations")]
async fn stopping_after_the_rows_are_written_makes_no_second_copy(pool: PgPool) {
    use crate::media::services::FinishService;

    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;
    let png = png_bytes();
    let res = app.upload_chunk(&alice, "a.png", 0, 1, &png).await.json();

    // The folder as it was before its chunks were deleted.
    let dir = temp_dir(&app).join("0123.finish-4567");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("chunk_0"), &png).unwrap();
    let note = json!({
        "original_file_name": "a.png", "total_chunks": 1, "last_modified": null,
        "has_upload_id": false, "stored_name": res["file_id"],
    });
    std::fs::write(dir.join("note.json"), note.to_string()).unwrap();
    // And one stopped while they were being deleted.
    let half_gone = temp_dir(&app).join("0123.finish-89ab");
    std::fs::create_dir(&half_gone).unwrap();
    std::fs::write(half_gone.join("chunk_0"), &png).unwrap();

    let finished = FinishService::finish_leftovers(&app.state, std::time::Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(finished, 1);
    assert!(!dir.exists());
    assert_eq!(count(&pool, "media").await, 1);
    assert_eq!(stored_media_files(app.upload_dir.path()).len(), 1);
}

// ---------------------------------------------------------------- commits that land late

/// The connection of an earlier try is lost while it commits: the app gets an error, and
/// Postgres still saves the rows some time later. Here a transaction of the test's own is that
/// earlier try.
struct LateCommit {
    app: TestApp,
    token: String,
    user_id: i32,
    file: std::path::PathBuf,
    hash: String,
}

impl LateCommit {
    /// A photo whose file is in its place and whose chunks are kept, but without its rows.
    async fn new(pool: &PgPool) -> Self {
        use crate::media::services::FileService;

        let app = test_app(pool.clone());
        let (token, _) = app.user("alice").await;
        break_inserts(pool, "media").await;
        let res = app
            .upload_chunk_with_id(&token, "a.png", Some("late"), 0, 1, &png_bytes())
            .await;
        assert_eq!(res.status, StatusCode::INTERNAL_SERVER_ERROR);
        mend_inserts(pool, "media").await;
        let file = stored_media_files(app.upload_dir.path()).remove(0);
        let hash = FileService::generate_file_hash(&file).unwrap();
        let user_id = sqlx::query_scalar("select id from sys_users where username = 'alice'")
            .fetch_one(pool)
            .await
            .unwrap();
        LateCommit {
            app,
            token,
            user_id,
            file,
            hash,
        }
    }

    fn name(&self) -> String {
        let name = self.file.file_name().unwrap();
        name.to_string_lossy().into_owned()
    }

    /// The earlier try up to its commit.
    async fn earlier_try(&self, pool: &PgPool) -> (sqlx::PgTransaction<'static>, i32) {
        let mut tx = pool.begin().await.unwrap();
        // Written out, not from `content_lock`: a server and the next version must take the same.
        sqlx::query("select pg_advisory_xact_lock($1, $2)")
            .bind(self.user_id)
            .bind(u32::from_str_radix(&self.hash[..8], 16).unwrap() as i32)
            .execute(&mut *tx)
            .await
            .unwrap();
        let id = sqlx::query_scalar(
            "insert into media (user_id, filename, filepath, media_type)
             values ($1, $2, $3, 1) returning id",
        )
        .bind(self.user_id)
        .bind(self.name())
        .bind(self.file.to_string_lossy())
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        sqlx::query("insert into media_metadata (media_id, hash, size) values ($1, $2, $3)")
            .bind(id)
            .bind(&self.hash)
            .bind(png_bytes().len() as i64)
            .execute(&mut *tx)
            .await
            .unwrap();
        (tx, id)
    }

    /// The server after a restart, which tries at once.
    fn restarted(&self) -> AppState {
        AppState {
            uploads: Default::default(),
            ..(*self.app.state).clone()
        }
    }

    fn next_try(&self) -> tokio::task::JoinHandle<usize> {
        let state = self.restarted();
        tokio::spawn(async move {
            use crate::media::services::FinishService;
            FinishService::finish_leftovers(&state, std::time::Duration::ZERO)
                .await
                .unwrap()
        })
    }

    fn assert_file_is_whole(&self) {
        assert_eq!(std::fs::read(&self.file).ok(), Some(png_bytes()));
    }
}

/// Until `work` waits for a lock another transaction holds, or is done.
async fn waits_or_ends<T>(pool: &PgPool, work: &tokio::task::JoinHandle<T>) {
    while !work.is_finished() {
        let waits: bool = sqlx::query_scalar(
            "select exists(select 1 from pg_locks l join pg_database d on d.oid = l.database
                           where not l.granted and d.datname = current_database())",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if waits {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn a_commit_that_lands_during_the_next_try_keeps_its_file(pool: PgPool) {
    let late = LateCommit::new(&pool).await;
    let (mut earlier, id) = late.earlier_try(&pool).await;
    // The next try can look for the name, but for the hash only after the commit.
    sqlx::query("lock table media_metadata in access exclusive mode")
        .execute(&mut *earlier)
        .await
        .unwrap();

    let next = late.next_try();
    waits_or_ends(&pool, &next).await;
    earlier.commit().await.unwrap();
    assert_eq!(next.await.unwrap(), 1);

    late.assert_file_is_whole();
    assert_eq!(count(&pool, "media").await, 1);
    assert_eq!(finish_folders(&late.app), 0);
    // The answer a client gets that asks again.
    let done = files_under(late.app.upload_dir.path())
        .into_iter()
        .find(|p| p.extension().is_some_and(|e| e == "done"))
        .unwrap();
    let done: Value = serde_json::from_slice(&std::fs::read(done).unwrap()).unwrap();
    assert_eq!(done["result"]["media_id"], id, "{done}");
    assert_eq!(done["result"]["file_id"], late.name(), "{done}");
    assert_eq!(done["result"]["duplicate"], false, "{done}");
}

/// Passes connections on to the test database until they are cut. Postgres doesn't notice that
/// before the sender is dropped.
async fn wire(pool: &PgPool) -> (PgPool, tokio::sync::watch::Sender<bool>) {
    use tokio::net::{TcpListener, TcpStream};

    let options = (*pool.connect_options()).clone();
    let postgres = (options.get_host().to_string(), options.get_port());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (cut, is_cut) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        while let Ok((mut app, _)) = listener.accept().await {
            let (postgres, mut is_cut) = (postgres.clone(), is_cut.clone());
            tokio::spawn(async move {
                let mut server = TcpStream::connect(postgres).await.unwrap();
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut app, &mut server) => {}
                    () = async { drop(is_cut.wait_for(|cut| *cut).await) } => {
                        drop(app);
                        while is_cut.changed().await.is_ok() {}
                    }
                }
            });
        }
    });
    let through = sqlx::postgres::PgPoolOptions::new()
        .max_connections(3)
        .connect_with(options.host("127.0.0.1").port(port).application_name("cut"))
        .await
        .unwrap();
    (through, cut)
}

#[sqlx::test(migrations = "./migrations")]
async fn a_commit_whose_connection_is_lost_makes_no_second_row(pool: PgPool) {
    // Every commit of a photo takes two seconds.
    sqlx::raw_sql(
        "create function slow() returns trigger language plpgsql as
           'begin perform pg_sleep(2); return null; end';
         create constraint trigger slow after insert on media
           deferrable initially deferred for each row execute function slow();",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (through, cut) = wire(&pool).await;
    let app = test_app(through);
    let (alice, _) = app.user("alice").await;

    let png = png_bytes();
    let (res, ()) = tokio::join!(
        app.upload_chunk_with_id(&alice, "a.png", Some("late"), 0, 1, &png),
        async {
            let commits = "select exists(select 1 from pg_stat_activity
                                         where datname = current_database() and wait_event = 'PgSleep')";
            while !sqlx::query_scalar::<_, bool>(commits)
                .fetch_one(&pool)
                .await
                .unwrap()
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            cut.send(true).unwrap();
        }
    );
    assert_eq!(res.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(count(&pool, "media").await, 0, "not saved yet");

    let state = AppState {
        db: pool.clone(),
        uploads: Default::default(),
        ..(*app.state).clone()
    };
    let finished =
        crate::media::services::FinishService::finish_leftovers(&state, std::time::Duration::ZERO)
            .await
            .unwrap();
    assert_eq!(finished, 1);
    assert_eq!(count(&pool, "media").await, 1);
    let files = stored_media_files(app.upload_dir.path());
    assert_eq!(files.len(), 1);
    assert_eq!(std::fs::read(&files[0]).unwrap(), png);

    // The test database can only be removed without them.
    drop(cut);
    let others = "select count(*) from pg_stat_activity
                  where datname = current_database() and application_name = 'cut'";
    while sqlx::query_scalar::<_, i64>(others)
        .fetch_one(&pool)
        .await
        .unwrap()
        > 0
    {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

impl LateCommit {
    /// The photo is stored and deleted for good, but its file isn't removed yet. The same one
    /// sent again gets the same name.
    async fn delete_for_good(&self, pool: &PgPool) {
        let (first, id) = self.earlier_try(pool).await;
        first.commit().await.unwrap();
        sqlx::query("update media set trashed_at = now(), deleted_at = now()")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("insert into files_to_remove (media_id) values ($1)")
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }

    fn remove_files(&self) -> tokio::task::JoinHandle<Option<usize>> {
        let state = self.restarted();
        tokio::spawn(async move {
            use crate::media::services::TrashService;
            TrashService::remove_leftover_files(&state).await.ok()
        })
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn emptying_the_trash_keeps_the_file_of_a_commit_that_lands_late(pool: PgPool) {
    let late = LateCommit::new(&pool).await;
    late.delete_for_good(&pool).await;
    let (again, _) = late.earlier_try(&pool).await;

    let removal = late.remove_files();
    waits_or_ends(&pool, &removal).await;
    again.commit().await.unwrap();
    assert_eq!(removal.await.unwrap(), Some(1));
    late.assert_file_is_whole();
    assert_eq!(count(&pool, "files_to_remove").await, 0);
}

#[sqlx::test(migrations = "./migrations")]
async fn emptying_the_trash_removes_nothing_when_it_waits_too_long(pool: PgPool) {
    let late = LateCommit::new(&pool).await;
    late.delete_for_good(&pool).await;
    let (again, _) = late.earlier_try(&pool).await;

    assert_eq!(late.remove_files().await.unwrap(), None);
    late.assert_file_is_whole();
    assert_eq!(count(&pool, "files_to_remove").await, 1);

    // That one was never saved.
    again.rollback().await.unwrap();
    assert_eq!(late.remove_files().await.unwrap(), Some(1));
    assert!(!late.file.exists());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_try_that_waits_too_long_for_an_earlier_one_changes_nothing(pool: PgPool) {
    let late = LateCommit::new(&pool).await;
    let (earlier, _) = late.earlier_try(&pool).await;

    assert_eq!(late.next_try().await.unwrap(), 0);
    late.assert_file_is_whole();
    assert_eq!(finish_folders(&late.app), 1, "its chunks are kept");
    assert_eq!(count(&pool, "media").await, 0);

    // That one was never saved.
    earlier.rollback().await.unwrap();
    assert_eq!(late.next_try().await.unwrap(), 1);
    late.assert_file_is_whole();
    assert_eq!(finish_folders(&late.app), 0);
    assert_eq!(count(&pool, "media").await, 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_duplicate_removes_the_leftover_of_an_earlier_try(pool: PgPool) {
    let late = LateCommit::new(&pool).await;
    // Sent again as another upload, which is stored.
    late.app
        .upload_one(&late.token, "b.png", &png_bytes())
        .await;
    assert_eq!(stored_media_files(late.app.upload_dir.path()).len(), 2);

    assert_eq!(late.next_try().await.unwrap(), 1);
    assert!(!late.file.exists());
    assert_eq!(stored_media_files(late.app.upload_dir.path()).len(), 1);
    assert_eq!(count(&pool, "media").await, 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_file_that_a_row_points_to_is_no_leftover(pool: PgPool) {
    let late = LateCommit::new(&pool).await;
    late.app
        .upload_one(&late.token, "b.png", &png_bytes())
        .await;
    // Nothing makes such a row, but if there is one, its photo must stay.
    sqlx::query(
        "insert into media (user_id, filename, filepath, media_type, trashed_at)
         values ($1, 'other.png', $2, 1, now())",
    )
    .bind(late.user_id)
    .bind(late.file.to_string_lossy())
    .execute(&pool)
    .await
    .unwrap();

    assert_eq!(late.next_try().await.unwrap(), 1);
    late.assert_file_is_whole();
}

/// Whoever holds a lock on a photo's content must not wait for a second connection: with all of
/// them taken by others that do the same, nobody would go on.
#[sqlx::test(migrations = "./migrations")]
async fn one_connection_is_enough_to_store_repair_restore_and_remove(pool: PgPool) {
    let one = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(5))
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    let app = test_app(one);
    let (alice, _) = app.user("alice").await;
    let id = app.upload_one(&alice, "a.png", &png_bytes()).await["media_id"].clone();
    let uri = format!("/media/{id}");
    let file = stored_media_files(app.upload_dir.path()).remove(0);

    std::fs::write(&file, "damaged").unwrap();
    app.json(Method::DELETE, &uri, &alice, None).await;
    let res = app.upload_one(&alice, "a.png", &png_bytes()).await;
    assert_eq!(res["media_id"], id, "{res}");
    assert_eq!(
        (&res["repaired"], &res["restored"]),
        (&json!(true), &json!(true))
    );
    assert_eq!(std::fs::read(&file).unwrap(), png_bytes());

    app.json(Method::DELETE, &uri, &alice, None).await;
    app.json(Method::DELETE, &format!("{uri}/permanent"), &alice, None)
        .await;
    assert!(!file.exists());
}

#[sqlx::test(migrations = "./migrations")]
async fn uploads_that_wait_for_earlier_tries_leave_connections_for_others(pool: PgPool) {
    use sha2::Digest;

    let few = sqlx::postgres::PgPoolOptions::new()
        .max_connections(6)
        .acquire_timeout(std::time::Duration::from_secs(1))
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    let app = test_app(few);
    let (alice, _) = app.user("alice").await;
    let user_id: i32 = sqlx::query_scalar("select id from sys_users where username = 'alice'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let photos: Vec<_> = (0..8).map(png_variant).collect();
    let mut earlier = pool.begin().await.unwrap();
    for photo in &photos {
        let hash = sha2::Sha256::digest(photo);
        sqlx::query("select pg_advisory_xact_lock($1, $2)")
            .bind(user_id)
            .bind(i32::from_be_bytes(hash[..4].try_into().unwrap()))
            .execute(&mut *earlier)
            .await
            .unwrap();
    }

    let app = std::sync::Arc::new(app);
    let mut uploads = tokio::task::JoinSet::new();
    for photo in photos {
        let (app, alice) = (app.clone(), alice.clone());
        uploads.spawn(async move {
            let res = app.upload_chunk(&alice, "a.png", 0, 1, &photo).await;
            res.status
        });
    }
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    app.list(&alice).await;

    earlier.rollback().await.unwrap();
    let statuses = uploads.join_all().await;
    assert!(statuses.iter().all(|s| s.is_success()), "{statuses:?}");
    assert_eq!(count(&pool, "media").await, 8);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_finished_retry_clears_the_failed_try(pool: PgPool) {
    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;
    let png = png_bytes();
    break_inserts(&pool, "media").await;
    app.half(&alice, "phone-1", 0, &png).await;
    app.half(&alice, "phone-1", 1, &png).await;
    assert_eq!(finish_folders(&app), 1);
    mend_inserts(&pool, "media").await;

    // The phone sends the whole file again.
    app.half(&alice, "phone-1", 0, &png).await;
    let res = app.half(&alice, "phone-1", 1, &png).await.json();
    assert!(res["media_id"].is_i64());
    // Left behind, it would bring the photo back after it is deleted.
    assert_eq!(finish_folders(&app), 0);
    assert_eq!(count(&pool, "media").await, 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn photos_with_long_names_in_any_script_are_stored(pool: PgPool) {
    let app = test_app(pool);
    let (alice, _) = app.user("alice").await;
    // 80 letters, but 240 bytes: a name a phone on Linux can have.
    let name = format!("{}.png", "फ".repeat(80));

    let res = app
        .upload_chunk_with_id(&alice, &name, Some("a"), 0, 1, &png_bytes())
        .await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json());
    assert_eq!(stored_media_files(app.upload_dir.path()).len(), 1);
    assert_eq!(thumbnail_files(app.upload_dir.path()).len(), 1);
    for path in files_under(app.upload_dir.path()) {
        assert!(path.file_name().unwrap().len() <= 241, "{path:?}");
    }

    // The whole name is still what is shown.
    let id = res.json()["media_id"].clone();
    let detail = app
        .json(Method::GET, &format!("/media/{id}"), &alice, None)
        .await;
    assert!(detail.json().to_string().contains(&name));
}

// ---------------------------------------------------------------- migrations

#[sqlx::test(migrations = false)]
async fn the_server_creates_and_updates_its_tables(pool: PgPool) {
    use crate::app::migrate;

    // An empty database, and then one that is up to date.
    migrate(&pool).await.unwrap();
    migrate(&pool).await.unwrap();
    let files = std::fs::read_dir("migrations").unwrap();
    let ups = files
        .filter(|f| {
            let name = f.as_ref().unwrap().file_name();
            name.to_string_lossy().ends_with(".up.sql")
        })
        .count();
    assert_eq!(count(&pool, "_sqlx_migrations").await, ups as i64);
    let (alice, _) = test_app(pool.clone()).user("alice").await;
    assert!(!alice.is_empty());

    // A newer server has been here: this one doesn't know what it changed.
    sqlx::query(
        "insert into _sqlx_migrations (version, description, success, checksum, execution_time)
         values (99990101000000, 'from the future', true, '', 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let error = migrate(&pool).await.unwrap_err().to_string();
    assert!(error.contains("99990101000000"), "{error}");
}

// ---------------------------------------------------------------- sign-in limits

impl TestApp {
    async fn try_login(&self, email: &str, password: &str) -> TestResponse {
        let body = json!({"email": email, "password": password});
        self.request(Method::POST, "/auth/login", None, Some(body), &[])
            .await
    }
}

fn is_too_many(res: &TestResponse) -> bool {
    if res.status != StatusCode::TOO_MANY_REQUESTS {
        return false;
    }
    let wait: u64 = res.headers["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=900).contains(&wait), "{wait}");
    let body = res.json();
    assert_eq!(body["status"], 429);
    assert!(
        body["message"].as_str().unwrap().contains("minutes"),
        "{body}"
    );
    true
}

#[sqlx::test(migrations = "./migrations")]
async fn guessing_a_password_is_limited_per_email(pool: PgPool) {
    let app = Arc::new(test_app(pool));
    let (access, refresh) = app.user("alice").await;
    app.user("bob").await;

    // All at once: counted before the password is checked, so none slips through.
    let tries: Vec<_> = (0..14)
        .map(|n| {
            let app = app.clone();
            let email = ["alice@example.com", "ALICE@example.com"][n % 2];
            tokio::spawn(async move { app.try_login(email, "wrong").await })
        })
        .collect();
    let mut answers = Vec::new();
    for answer in tries {
        answers.push(answer.await.unwrap());
    }
    assert_eq!(answers.iter().filter(|r| is_too_many(r)).count(), 4);
    assert!(answers.iter().all(|r| r.status != StatusCode::OK));
    // Not even with the right password now.
    assert!(is_too_many(
        &app.try_login("alice@example.com", "correct horse").await
    ));

    // Others can sign in, and a device that is signed in notices nothing.
    assert_eq!(app.login_status("bob@example.com").await, StatusCode::OK);
    let res = app
        .request(Method::GET, "/auth/verify", Some(&access), None, &[])
        .await;
    assert_eq!(res.status, StatusCode::OK);
    let mut token = refresh;
    for _ in 0..40 {
        token = app.next_token(&token).await;
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn sign_ins_and_registrations_are_limited_per_visitor(pool: PgPool) {
    let app = test_app(pool);
    app.user("alice").await;

    for n in 0..30 {
        let res = app
            .try_login(&format!("nobody{n}@example.com"), "wrong")
            .await;
        assert_eq!(res.status, StatusCode::UNAUTHORIZED, "{n}");
    }
    assert!(is_too_many(
        &app.try_login("alice@example.com", "correct horse").await
    ));

    // Counted separately, and every one counts: one was used for alice.
    for n in 0..29 {
        let res = app.register(&format!("user{n}"), "correct horse").await;
        assert_eq!(res.status, StatusCode::OK, "{n}");
    }
    assert!(is_too_many(
        &app.register("one-more", "correct horse").await
    ));
}

#[sqlx::test(migrations = "./migrations")]
async fn signing_in_correctly_is_not_limited(pool: PgPool) {
    let app = test_app(pool);
    app.user("alice").await;
    for n in 0..35 {
        let status = app.login_status("alice@example.com").await;
        assert_eq!(status, StatusCode::OK, "{n}");
    }
}

/// "correct horse" as versions before Argon2 stored it.
const BCRYPT_CORRECT_HORSE: &str = "$2b$12$uJJdLq8oaEzUD7tWlOOMKuMnM6lVEdxo58831uW11id/7EHlgutb6";

async fn stored_password(pool: &PgPool, username: &str) -> String {
    sqlx::query_scalar("select password_hash from sys_users where username = $1")
        .bind(username)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrations = "./migrations")]
async fn old_passwords_work_and_are_stored_anew(pool: PgPool) {
    let app = test_app(pool.clone());
    app.user("alice").await;
    assert!(
        stored_password(&pool, "alice")
            .await
            .starts_with("$argon2id$")
    );
    sqlx::query("update sys_users set password_hash = $1 where username = 'alice'")
        .bind(BCRYPT_CORRECT_HORSE)
        .execute(&pool)
        .await
        .unwrap();

    let res = app.try_login("alice@example.com", "wrong").await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);
    assert_eq!(stored_password(&pool, "alice").await, BCRYPT_CORRECT_HORSE);

    assert_eq!(app.login_status("alice@example.com").await, StatusCode::OK);
    assert!(
        stored_password(&pool, "alice")
            .await
            .starts_with("$argon2id$")
    );
    assert_eq!(app.login_status("alice@example.com").await, StatusCode::OK);
    let res = app.try_login("alice@example.com", "wrong").await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);
}

#[sqlx::test(migrations = "./migrations")]
async fn the_time_taken_does_not_tell_who_has_an_account(pool: PgPool) {
    let app = test_app(pool.clone());
    app.user("new").await;
    app.user("old").await;
    sqlx::query("update sys_users set password_hash = $1 where username = 'old'")
        .bind(BCRYPT_CORRECT_HORSE)
        .execute(&pool)
        .await
        .unwrap();

    // 1 has no password; the last one has no account.
    let emails = [
        "new@example.com",
        "old@example.com",
        "superuser@system.com",
        "nobody@example.com",
    ];
    let mut fastest = [std::time::Duration::MAX; 4];
    for _ in 0..5 {
        for (email, best) in emails.iter().zip(&mut fastest) {
            let started = std::time::Instant::now();
            let res = app.try_login(email, "wrong").await;
            *best = started.elapsed().min(*best);
            assert_eq!(res.status, StatusCode::UNAUTHORIZED);
            assert_eq!(res.json()["message"], "Invalid credentials");
        }
    }
    let (least, most) = (fastest.iter().min().unwrap(), fastest.iter().max().unwrap());
    assert!(*most < *least * 2, "{fastest:?}");
}

#[sqlx::test(migrations = "./migrations")]
async fn only_a_trusted_proxy_says_who_the_visitor_is(pool: PgPool) {
    let app = test_app(pool.clone());
    let login = async |router: &Router, n: usize, from: &str| {
        let body = json!({"email": format!("nobody{n}@example.com"), "password": "wrong"});
        let request = Request::builder()
            .method(Method::POST)
            .uri("/auth/login")
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-forwarded-for", from)
            .body(Body::from(body.to_string()))
            .unwrap();
        router.clone().oneshot(request).await.unwrap().status()
    };
    let refused = StatusCode::TOO_MANY_REQUESTS;

    // Not trusted: a new made-up address each time doesn't help.
    for n in 0..30 {
        let from = format!("203.0.113.{n}");
        assert_ne!(login(&app.router, n, &from).await, refused);
    }
    assert_eq!(login(&app.router, 30, "203.0.113.99").await, refused);

    // Trusted: each visitor has its own count, and their address is what is recorded.
    let mut state = (*app.state).clone();
    state.trusted_proxies = vec!["127.0.0.1".parse().unwrap()];
    state.attempts = Default::default();
    let proxied = build_router(Arc::new(state))
        .layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 4000))));
    for n in 100..130 {
        assert_ne!(login(&proxied, n, "198.51.100.1").await, refused);
    }
    // What the visitor sent itself, on the left, doesn't count.
    let forged = login(&proxied, 130, "9.9.9.9, 198.51.100.1").await;
    assert_eq!(forged, refused);
    assert_ne!(login(&proxied, 131, "198.51.100.2").await, refused);
    let recorded: i64 =
        sqlx::query_scalar("select count(*) from login_activity where ip_address = '198.51.100.1'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(recorded, 30);
}

// ---------------------------------------------------------------- who may register

/// A server as it comes: registration closed, and `admin@example.com` an admin address.
fn closed_app(pool: PgPool) -> TestApp {
    let mut app = test_app(pool);
    let mut state = (*app.state).clone();
    state.allow_registration = false;
    app.state = Arc::new(state);
    app.router = build_router(app.state.clone())
        .layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 4000))));
    app
}

#[sqlx::test(migrations = "./migrations")]
async fn registration_is_closed_after_the_first_account(pool: PgPool) {
    let app = closed_app(pool.clone());
    // The accounts the migrations made have no password, and don't count.
    let res = app.register_as("First@example.com", "first").await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json());

    let users = count(&pool, "sys_users").await;
    // The last one is taken: the answer doesn't tell.
    for email in [
        "second@example.com",
        "admin@example.com",
        "first@example.com",
    ] {
        let res = app.register_as(email, "second").await;
        assert_eq!(res.status, StatusCode::FORBIDDEN, "{email}");
        let body = res.json();
        assert_eq!(body["status"], 403);
        assert_eq!(body["message"], "Registration is closed on this server");
    }
    assert_eq!(count(&pool, "sys_users").await, users);
    assert_eq!(app.login_status("first@example.com").await, StatusCode::OK);

    // Deleting that account doesn't open it again.
    sqlx::query("update sys_users set deleted_at = now() where username = 'first'")
        .execute(&pool)
        .await
        .unwrap();
    let res = app.register_as("second@example.com", "second").await;
    assert_eq!(res.status, StatusCode::FORBIDDEN);
}

#[sqlx::test(migrations = "./migrations")]
async fn an_admin_address_can_only_be_the_first_account(pool: PgPool) {
    // Even where anyone may register.
    let app = test_app(pool);
    app.user("someone").await;
    for email in ["admin@example.com", " ADMIN@example.com "] {
        let res = app.register_as(email, "me").await;
        assert_eq!(res.status, StatusCode::FORBIDDEN, "{email}");
        assert_eq!(
            res.json()["message"],
            "This email can't be registered on this server"
        );
    }
    app.user("someone-else").await;
}

#[sqlx::test(migrations = "./migrations")]
async fn the_first_account_can_be_the_admin(pool: PgPool) {
    let app = closed_app(pool);
    let res = app.register_as("admin@example.com", "me").await;
    assert_eq!(res.status, StatusCode::OK);
    let token = app.admin().await;
    let res = app
        .request(Method::GET, "/admin/backups", Some(&token), None, &[])
        .await;
    assert_eq!(res.status, StatusCode::OK);
}

#[sqlx::test(migrations = "./migrations")]
async fn only_one_of_many_first_registrations_wins(pool: PgPool) {
    let app = Arc::new(closed_app(pool));
    let tries: Vec<_> = (0..12)
        .map(|n| {
            let app = app.clone();
            tokio::spawn(async move {
                let name = format!("user{n}");
                app.register_as(&format!("{name}@example.com"), &name)
                    .await
                    .status
            })
        })
        .collect();
    let mut made = 0;
    for status in tries {
        match status.await.unwrap() {
            StatusCode::OK => made += 1,
            status => assert_eq!(status, StatusCode::FORBIDDEN),
        }
    }
    assert_eq!(made, 1);
}

// ---------------------------------------------------------------- error answers

impl TestApp {
    /// Sends `body` as it is, with this content type.
    async fn send_raw(&self, uri: &str, token: &str, kind: &str, body: &str) -> TestResponse {
        let request = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, kind)
            .body(Body::from(body.to_string()))
            .unwrap();
        self.send(request).await
    }
}

#[track_caller]
fn assert_error(res: &TestResponse, status: u16, code: &str, message: &str) {
    assert_eq!(res.status.as_u16(), status, "{message}");
    assert_eq!(res.headers[header::CONTENT_TYPE], "application/json");
    assert_eq!(
        res.json(),
        json!({"message": message, "status": status, "code": code})
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn every_refusal_says_why_as_json(pool: PgPool) {
    let app = test_app(pool);
    let (token, _) = app.user("alice").await;
    let json_type = "application/json";

    for (body, status, code, message) in [
        (
            "{not json",
            400,
            "BAD_REQUEST",
            "The request isn't valid JSON",
        ),
        ("", 400, "BAD_REQUEST", "The request isn't valid JSON"),
        ("{}", 422, "FORM_ERROR", "name is required"),
        (
            r#"{"name": 5}"#,
            422,
            "FORM_ERROR",
            "name has the wrong form",
        ),
    ] {
        let res = app.send_raw("/albums", &token, json_type, body).await;
        assert_error(&res, status, code, message);
    }
    // What was sent isn't repeated: it can be a password.
    let body = r#"{"email": "a@example.com", "password": 987654321}"#;
    let res = app.send_raw("/auth/login", &token, json_type, body).await;
    assert_error(&res, 422, "FORM_ERROR", "password has the wrong form");

    let res = app.send_raw("/albums", &token, "text/plain", "{}").await;
    let message = "Send the request with Content-Type: application/json";
    assert_error(&res, 415, "UNSUPPORTED_MEDIA_TYPE", message);

    let big = format!(r#"{{"name": "{}"}}"#, "x".repeat(3 * 1024 * 1024));
    let res = app.send_raw("/albums", &token, json_type, &big).await;
    assert_error(&res, 413, "PAYLOAD_TOO_LARGE", "The request is too large");

    let res = app.send_raw("/media", &token, json_type, "{}").await;
    assert_error(&res, 400, "BAD_REQUEST", "The upload isn't valid form data");

    let get = async |uri: &str| app.request(Method::GET, uri, Some(&token), None, &[]).await;
    let message = "The address isn't valid";
    assert_error(&get("/albums/abc").await, 400, "BAD_REQUEST", message);
    assert_error(&get("/no-such-thing").await, 404, "NOT_FOUND", "Not found");

    let res = app
        .request(Method::DELETE, "/auth/login", None, None, &[])
        .await;
    assert_error(&res, 405, "METHOD_NOT_ALLOWED", "Method not allowed");
    assert_eq!(res.headers[header::ALLOW], "POST");
}

#[sqlx::test(migrations = "./migrations")]
async fn error_answers_have_a_code(pool: PgPool) {
    let app = test_app(pool.clone());
    let (token, _) = app.user("alice").await;
    let get = async |uri: &str, token: Option<&str>| {
        app.request(Method::GET, uri, token, None, &[]).await
    };

    let res = app.try_login("alice@example.com", "wrong").await;
    assert_error(&res, 401, "UNAUTHORIZED", "Invalid credentials");
    let res = get("/admin/backups", Some(&token)).await;
    assert_error(&res, 403, "FORBIDDEN", "This is for the admin only");
    let res = get("/albums/123456", Some(&token)).await;
    assert_eq!(res.json()["code"], "NOT_FOUND");
    let res = app.register("alice", "correct horse").await;
    assert_eq!(res.json()["code"], "CONFLICT");
    for _ in 0..10 {
        app.try_login("alice@example.com", "wrong").await;
    }
    let res = app.try_login("alice@example.com", "wrong").await;
    assert_eq!(res.json()["code"], "TOO_MANY_REQUESTS");
    pool.close().await;
    let res = get("/auth/verify", Some(&token)).await;
    assert_eq!(res.json()["code"], "SERVICE_UNAVAILABLE");
}

// ---------------------------------------------------------------- requests cut off

#[sqlx::test(migrations = "./migrations")]
async fn emptying_the_trash_goes_on_when_the_client_leaves(pool: PgPool) {
    let app = test_app(pool.clone());
    let (token, _) = app.user("alice").await;
    let id = app
        .upload_chunk(&token, "a.png", 0, 1, &png_bytes())
        .await
        .json()["media_id"]
        .as_i64()
        .unwrap() as i32;
    let path: String = sqlx::query_scalar("select filepath from media where id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    let uri = format!("/media/{id}");
    app.request(Method::DELETE, &uri, Some(&token), None, &[])
        .await;

    // The request waits for this lock, and the client leaves meanwhile.
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("select 1 from media where id = $1 for update")
        .bind(id)
        .execute(&mut *lock)
        .await
        .unwrap();
    let request = app.request(Method::DELETE, "/media/trash", Some(&token), None, &[]);
    let left = tokio::time::timeout(std::time::Duration::from_millis(500), request).await;
    assert!(left.is_err(), "answered before the lock was released");
    lock.rollback().await.unwrap();

    for _ in 0..50 {
        if !Path::new(&path).exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let deleted: bool = sqlx::query_scalar("select deleted_at is not null from media where id=$1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(deleted, "the row");
    assert!(!Path::new(&path).exists(), "the file was left behind");
}

#[sqlx::test(migrations = "./migrations")]
async fn health_tells_whether_the_database_answers(pool: PgPool) {
    let app = test_app(pool.clone());
    let res = app
        .request(Method::GET, "/api/health", None, None, &[])
        .await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.json(), json!({"status": "ok", "database": true}));

    pool.close().await;
    let res = app
        .request(Method::GET, "/api/health", None, None, &[])
        .await;
    assert_eq!(res.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(res.json(), json!({"status": "down", "database": false}));
}

#[sqlx::test(migrations = "./migrations")]
async fn health_is_only_under_api(pool: PgPool) {
    let app = test_app(pool);
    let res = app.request(Method::GET, "/health", None, None, &[]).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    assert_eq!(
        res.json(),
        json!({"message": "Not found", "status": 404, "code": "NOT_FOUND"})
    );
}

/// A server that is told to stop, as `main` does it, with this much time.
async fn stop_within(app: &TestApp, limit: std::time::Duration) {
    app.state.stop.stop();
    let asked = std::time::Instant::now();
    crate::utility::request_limits::finish(app.state.changes.clone(), limit).await;
    assert!(asked.elapsed() < limit, "took {:?}", asked.elapsed());
}

#[sqlx::test(migrations = "./migrations")]
async fn stopping_ends_a_backup_and_its_pg_dump(pool: PgPool) {
    use std::{os::unix::fs::PermissionsExt, time::Duration};

    let backup_dir = tempfile::tempdir().unwrap();
    let dir = backup_dir.path().to_path_buf();
    // Stands in for a pg_dump with a lot to do.
    let program = dir.join("slow_dump");
    let pid_file = dir.join("pid");
    std::fs::write(
        &program,
        format!(
            "#!/bin/sh\necho $$ > '{}'\nexec sleep 60\n",
            pid_file.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let make =
        |_: &Path| backup_config(&dir, database_url_for("unused"), program.to_str().unwrap());
    let app = build_test_app(pool, 0, Some(&make));
    let admin = app.admin().await;

    // Left by a backup that was cut off earlier.
    let db_dir = dir.join("db");
    std::fs::create_dir_all(&db_dir).unwrap();
    let old = db_dir.join("photo_backup-20260101T000000.000Z.dump.part");
    std::fs::write(&old, "half").unwrap();
    let not_ours = db_dir.join("notes.part");
    std::fs::write(&not_ours, "mine").unwrap();

    assert_eq!(
        app.status(Method::POST, "/storage/backup", &admin).await,
        StatusCode::ACCEPTED
    );
    let mut pid = String::new();
    for _ in 0..400 {
        pid = std::fs::read_to_string(&pid_file).unwrap_or_default();
        if pid.ends_with('\n') {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let running = || {
        std::process::Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    };
    assert!(running(), "pg_dump started");
    assert!(!old.exists() && not_ours.exists());

    stop_within(&app, Duration::from_secs(3)).await;

    for _ in 0..40 {
        if !running() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!running(), "pg_dump outlived the backup");
    let status = app.storage_status(&admin).await;
    assert!(status["backup"]["running"].is_null(), "{status}");
    let last = &status["backup"]["last"];
    assert_eq!(last["status"], "failed", "{status}");
    assert!(
        last["error"].as_str().unwrap().starts_with("Interrupted"),
        "{status}"
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn stopping_ends_a_scan(pool: PgPool) {
    let app = test_app(pool);
    let admin = app.admin().await;
    app.state.stop.stop();
    assert_eq!(
        app.status(Method::POST, "/storage/scan", &admin).await,
        StatusCode::ACCEPTED
    );
    stop_within(&app, std::time::Duration::from_secs(3)).await;

    let status = app.storage_status(&admin).await;
    assert!(status["scan"]["running"].is_null(), "{status}");
    let last = &status["scan"]["last"];
    assert_eq!(last["status"], "failed", "{status}");
    assert!(
        last["error"].as_str().unwrap().starts_with("Interrupted"),
        "{status}"
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn a_conversion_cut_off_by_a_stop_is_done_again(pool: PgPool) {
    if !ffmpeg_available() {
        eprintln!("skipping: ffmpeg not on PATH");
        return;
    }
    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;
    // ffmpeg fails on this one, as it does when the signal reaches it too.
    let mut data = b"\x00\x00\x00\x14ftypqt  \x00\x00\x00\x00qt  ".to_vec();
    data.extend(std::iter::repeat_n(0u8, 2048));
    app.upload_one(&alice, "broken.mov", &data).await;

    app.state.stop.stop();
    crate::media::services::PlaybackService::run_pending(
        &pool,
        app.upload_dir.path(),
        &app.state.stop,
    )
    .await
    .unwrap();

    let playback = sqlx::query_scalar::<_, Option<String>>("select playback from media_metadata")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(playback, None, "to be tried again at the next start");
}

#[sqlx::test(migrations = "./migrations")]
async fn background_work_runs_and_stops_quickly(pool: PgPool) {
    use std::time::Duration;

    let app = test_app(pool.clone());
    // Cut off with the last server.
    sqlx::query("insert into integrity_scans default values")
        .execute(&pool)
        .await
        .unwrap();

    let workers = crate::workers::start(&app.state).await;
    let running: i64 =
        sqlx::query_scalar("select count(*) from integrity_scans where status = 'running'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(running, 0);

    app.state.stop.stop();
    let asked = std::time::Instant::now();
    let late = workers.stop(Duration::from_secs(3)).await;
    assert!(late.is_empty(), "{late:?}");
    assert!(asked.elapsed() < Duration::from_secs(2));
}

#[sqlx::test(migrations = "./migrations")]
async fn files_left_by_a_cut_off_deletion_are_removed_later(pool: PgPool) {
    use crate::media::services::TrashService;

    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;
    let mut ids = Vec::new();
    for seed in 1..=4 {
        let res = app
            .upload_chunk(&alice, &format!("p{seed}.png"), 0, 1, &png_variant(seed))
            .await;
        ids.push(res.json()["media_id"].as_i64().unwrap() as i32);
    }
    let (cut_off, back_again, trashed, live) = (ids[0], ids[1], ids[2], ids[3]);
    app.status(Method::DELETE, &format!("/media/{trashed}"), &alice)
        .await;
    let listed = async || {
        sqlx::query_scalar::<_, i32>("select media_id from files_to_remove order by 1")
            .fetch_all(&pool)
            .await
            .unwrap()
    };

    // Deleted for good, and then the server was cut off before it removed the files.
    for id in [cut_off, back_again] {
        sqlx::query("update media set trashed_at = now(), deleted_at = now() where id = $1")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("insert into files_to_remove values ($1)")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
    }
    // The upload of this one was tried again, which stored it under the same name.
    let kept: i32 = sqlx::query_scalar(
        "insert into media (user_id, filename, filepath, media_type)
         select user_id, filename, filepath, media_type from media where id = $1 returning id",
    )
    .bind(back_again)
    .fetch_one(&pool)
    .await
    .unwrap();

    // The disk isn't mounted: nothing is crossed off.
    let root = app.upload_dir.path();
    let (folder, away) = (user_folder(&app), tempfile::tempdir().unwrap());
    let elsewhere = away.path().join("folder");
    let gone = app.stored_path(cut_off as i64).await;
    std::fs::rename(&folder, &elsewhere).unwrap();
    let done = TrashService::remove_leftover_files(&app.state)
        .await
        .unwrap();
    assert_eq!(done, 1, "only the one that is in use, and so stays");
    assert_eq!(listed().await, [cut_off]);
    std::fs::rename(&elsewhere, &folder).unwrap();

    let done = TrashService::remove_leftover_files(&app.state)
        .await
        .unwrap();
    assert_eq!(done, 1);
    assert!(listed().await.is_empty());
    assert!(!gone.exists());
    for id in [kept, trashed, live] {
        assert!(app.stored_path(id as i64).await.exists(), "media {id}");
    }
    assert_eq!(stored_media_files(root).len(), 3);
    assert_eq!(thumbnail_files(root).len(), 3);

    // An ordinary deletion leaves nothing to do.
    let res = app
        .request(Method::DELETE, "/media/trash", Some(&alice), None, &[])
        .await;
    assert_eq!(res.json()["deleted"], 1);
    assert!(listed().await.is_empty());
    assert_eq!(stored_media_files(root).len(), 2);
}

/// Puts an empty folder in place of `dir`, like a mount folder without its disk, and later the
/// disk back. What was written meanwhile is what would have landed on the system disk.
struct Unplugged {
    dir: std::path::PathBuf,
    disk: std::path::PathBuf,
}

impl Unplugged {
    fn new(dir: &Path) -> Self {
        let disk = dir.with_extension("disk");
        std::fs::rename(dir, &disk).unwrap();
        std::fs::create_dir(dir).unwrap();
        Unplugged {
            dir: dir.to_path_buf(),
            disk,
        }
    }

    fn written(&self) -> usize {
        std::fs::read_dir(&self.dir).unwrap().count()
    }

    fn plug_in(self) {
        std::fs::remove_dir_all(&self.dir).unwrap();
        std::fs::rename(&self.disk, &self.dir).unwrap();
    }
}

/// A `pg_dump` that writes a small file.
fn quick_dump(dir: &Path) -> String {
    use std::os::unix::fs::PermissionsExt;
    let program = dir.join("quick_dump");
    std::fs::write(
        &program,
        "#!/bin/sh\nwhile [ $# -gt 0 ]; do [ \"$1\" = --file ] && echo dump > \"$2\"; shift; done\n",
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    program.to_string_lossy().into_owned()
}

const UPLOADS_MARKER: &str = ".photo-backup-uploads";
const BACKUP_MARKER: &str = ".photo-backup-backups";

#[sqlx::test(migrations = "./migrations")]
async fn a_new_install_sets_its_folders_up(pool: PgPool) {
    let outside = tempfile::tempdir().unwrap();
    let backups = outside.path().join("not/there/yet");
    let program = quick_dump(outside.path());
    let make = |_: &Path| backup_config(&backups, database_url_for("unused"), &program);
    let app = build_test_app(pool, 0, Some(&make));
    let workers = crate::workers::start(&app.state).await;
    app.state.stop.stop();
    workers.stop(std::time::Duration::from_secs(3)).await;

    assert!(app.upload_dir.path().join(UPLOADS_MARKER).exists());
    assert!(backups.join(BACKUP_MARKER).exists());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_missing_disk_refuses_uploads_until_it_is_back(pool: PgPool) {
    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;
    let first = app.upload_one(&alice, "a.png", &png_variant(1)).await;
    assert!(first["media_id"].is_i64(), "{first}");
    // Two chunks, the second of which comes while the disk is away.
    let movie = png_variant(2);
    let (head, tail) = movie.split_at(movie.len() / 2);
    let res = app.upload_chunk(&alice, "b.png", 0, 2, head).await;
    assert_eq!(res.status, StatusCode::OK);

    let away = Unplugged::new(app.upload_dir.path());
    for (name, number, total, data) in [
        ("c.png", 0, 1, png_variant(3)),
        ("b.png", 1, 2, tail.to_vec()),
    ] {
        let res = app.upload_chunk(&alice, name, number, total, &data).await;
        assert_eq!(res.status, StatusCode::SERVICE_UNAVAILABLE, "{name}");
        let body = res.json();
        assert_eq!(body["status"], 503, "{body}");
        assert!(body["media_id"].is_null(), "{body}");
    }
    assert_eq!(away.written(), 0, "nothing on the system disk");

    away.plug_in();
    let res = app.upload_chunk(&alice, "b.png", 1, 2, tail).await;
    assert!(res.json()["media_id"].is_i64(), "{:?}", res.json());
    let third = app.upload_one(&alice, "c.png", &png_variant(3)).await;
    assert!(third["media_id"].is_i64(), "{third}");
}

#[sqlx::test(migrations = "./migrations")]
async fn a_disk_missing_at_start_is_not_set_up_again(pool: PgPool) {
    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;
    app.upload_one(&alice, "a.png", &png_variant(1)).await;

    let away = Unplugged::new(app.upload_dir.path());
    let workers = crate::workers::start(&app.state).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    app.state.stop.stop();
    workers.stop(std::time::Duration::from_secs(3)).await;
    assert_eq!(away.written(), 0);
    away.plug_in();
}

#[sqlx::test(migrations = "./migrations")]
async fn a_missing_disk_changes_nothing_in_the_library(pool: PgPool) {
    use crate::media::services::{LocationService, SimilarService, TrashService};

    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;
    let keep = app.upload_one(&alice, "a.png", &png_variant(1)).await["media_id"].clone();
    let delete = app.upload_one(&alice, "b.png", &png_variant(2)).await["media_id"].clone();
    let status = app.scan(&alice).await;
    assert_eq!(status["scan"]["last"]["status"], "completed", "{status}");
    sqlx::query(
        "update media_metadata set location_checked_at = null, dhash_checked_at = null, dhash = null",
    )
    .execute(&pool)
    .await
    .unwrap();
    let deleted_file = app.stored_path(delete.as_i64().unwrap()).await;

    let away = Unplugged::new(app.upload_dir.path());
    // The user's folder on the system disk, from before there were markers.
    std::fs::create_dir(
        app.upload_dir
            .path()
            .join(deleted_file.parent().unwrap().file_name().unwrap()),
    )
    .unwrap();

    let status = app.scan(&alice).await;
    assert_eq!(status["scan"]["last"]["status"], "failed", "{status}");
    assert_eq!(status["issues"]["missing"], 0, "{status}");
    assert!(status["disk"].is_null(), "{status}");
    assert!(
        LocationService::backfill(&pool, app.upload_dir.path())
            .await
            .is_err()
    );
    assert!(
        SimilarService::backfill(&pool, app.upload_dir.path())
            .await
            .is_err()
    );
    for uri in [
        format!("/media/{delete}"),
        format!("/media/{delete}/permanent"),
    ] {
        assert_eq!(
            app.status(Method::DELETE, &uri, &alice).await,
            StatusCode::NO_CONTENT
        );
    }
    assert!(
        TrashService::remove_leftover_files(&app.state)
            .await
            .is_err()
    );
    let res = app
        .json(
            Method::POST,
            &format!("/media/{keep}/rotate"),
            &alice,
            Some(json!({"by": 90})),
        )
        .await;
    assert_eq!(res.status, StatusCode::SERVICE_UNAVAILABLE);

    away.plug_in();
    assert!(deleted_file.exists());
    assert_eq!(
        TrashService::remove_leftover_files(&app.state)
            .await
            .unwrap(),
        1
    );
    assert!(!deleted_file.exists());
    assert_eq!(
        LocationService::backfill(&pool, app.upload_dir.path())
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        SimilarService::backfill(&pool, app.upload_dir.path())
            .await
            .unwrap(),
        1
    );
    let status = app.scan(&alice).await;
    assert_eq!(status["scan"]["last"]["status"], "completed", "{status}");
    assert_eq!(
        status["issues"]["orphan"], 0,
        "the marker is no orphan: {status}"
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn a_backup_fails_while_a_disk_is_missing(pool: PgPool) {
    let outside = tempfile::tempdir().unwrap();
    let backups = outside.path().join("backups");
    let program = quick_dump(outside.path());
    let make = |_: &Path| backup_config(&backups, database_url_for("unused"), &program);
    let app = build_test_app(pool, 0, Some(&make));
    let (alice, _) = app.user("alice").await;
    app.upload_one(&alice, "a.png", &png_variant(1)).await;
    let status = app.backup(&alice).await;
    assert_eq!(status["backup"]["last"]["status"], "completed", "{status}");

    for dir in [backups.as_path(), app.upload_dir.path()] {
        let away = Unplugged::new(dir);
        let status = app.backup(&alice).await;
        let last = &status["backup"]["last"];
        assert_eq!(last["status"], "failed", "{status}");
        let error = last["error"].as_str().unwrap();
        assert!(error.contains("disk") && !error.contains('/'), "{error}");
        assert_eq!(away.written(), 0);
        away.plug_in();
    }
    let dumps = || std::fs::read_dir(backups.join("db")).unwrap().count();
    assert_eq!(dumps(), 1, "the failed ones changed nothing");
    let status = app.backup(&alice).await;
    assert_eq!(status["backup"]["last"]["status"], "completed", "{status}");
    assert_eq!(dumps(), 2);
}

#[sqlx::test(migrations = "./migrations")]
async fn an_existing_install_gets_its_markers_only_on_the_right_disk(pool: PgPool) {
    let outside = tempfile::tempdir().unwrap();
    let backups = outside.path().join("backups");
    let program = quick_dump(outside.path());
    let make = |_: &Path| backup_config(&backups, database_url_for("unused"), &program);
    let app = build_test_app(pool.clone(), 0, Some(&make));
    let (alice, _) = app.user("alice").await;
    app.upload_one(&alice, "a.png", &png_variant(1)).await;
    app.backup(&alice).await;
    // As an older version left it.
    sqlx::query("delete from storage_folders")
        .execute(&pool)
        .await
        .unwrap();
    std::fs::remove_file(app.upload_dir.path().join(UPLOADS_MARKER)).unwrap();
    std::fs::remove_file(backups.join(BACKUP_MARKER)).unwrap();

    // Updated while the disks weren't there.
    let (uploads_away, backups_away) = (
        Unplugged::new(app.upload_dir.path()),
        Unplugged::new(&backups),
    );
    let res = app
        .upload_chunk(&alice, "b.png", 0, 1, &png_variant(2))
        .await;
    assert_eq!(res.status, StatusCode::SERVICE_UNAVAILABLE);
    let status = app.backup(&alice).await;
    assert_eq!(status["backup"]["last"]["status"], "failed", "{status}");
    uploads_away.plug_in();
    let status = app.backup(&alice).await;
    assert_eq!(status["backup"]["last"]["status"], "failed", "{status}");
    assert_eq!(backups_away.written(), 0);
    backups_away.plug_in();

    let second = app.upload_one(&alice, "b.png", &png_variant(2)).await;
    assert!(second["media_id"].is_i64(), "{second}");
    let status = app.backup(&alice).await;
    assert_eq!(status["backup"]["last"]["status"], "completed", "{status}");
    assert!(app.upload_dir.path().join(UPLOADS_MARKER).exists());
    assert!(backups.join(BACKUP_MARKER).exists());
}

#[sqlx::test(migrations = "./migrations")]
async fn a_restored_install_works_without_more_steps(pool: PgPool) {
    let outside = tempfile::tempdir().unwrap();
    let backups = outside.path().join("backups");
    let program = quick_dump(outside.path());
    let make = |_: &Path| backup_config(&backups, database_url_for("unused"), &program);
    let app = build_test_app(pool, 0, Some(&make));
    let (alice, _) = app.user("alice").await;
    app.upload_one(&alice, "a.png", &png_variant(1)).await;
    app.backup(&alice).await;

    // A new disk, filled the way the restore steps say. The database is the one backed up.
    let away = Unplugged::new(app.upload_dir.path());
    let copied = std::process::Command::new("cp")
        .arg("-Rp")
        .arg(format!("{}/.", backups.join("files").display()))
        .arg(app.upload_dir.path())
        .status()
        .unwrap();
    assert!(copied.success());
    let second = app.upload_one(&alice, "b.png", &png_variant(2)).await;
    assert!(second["media_id"].is_i64(), "{second}");
    let status = app.scan(&alice).await;
    assert_eq!(status["issues"]["missing"], 0, "{status}");
    let status = app.backup(&alice).await;
    assert_eq!(status["backup"]["last"]["status"], "completed", "{status}");
    away.plug_in();
}

#[sqlx::test(migrations = "./migrations")]
async fn a_new_disk_can_be_accepted_on_purpose(pool: PgPool) {
    use crate::storage::services::{Folder, FolderService};

    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;
    app.upload_one(&alice, "a.png", &png_variant(1)).await;
    let dir = app.upload_dir.path();

    let nowhere = dir.join("not/there");
    assert!(
        FolderService::accept(&pool, Folder::Uploads, &nowhere)
            .await
            .is_err()
    );

    let old = Unplugged::new(dir);
    FolderService::accept(&pool, Folder::Uploads, dir)
        .await
        .unwrap();
    // The running server takes it from here, without a restart.
    let res = app.upload_one(&alice, "b.png", &png_variant(2)).await;
    assert!(res["media_id"].is_i64(), "{res}");

    // The old disk is no longer the right one.
    old.plug_in();
    let res = app
        .upload_chunk(&alice, "c.png", 0, 1, &png_variant(3))
        .await;
    assert_eq!(res.status, StatusCode::SERVICE_UNAVAILABLE);
}

/// Everything the tests have logged so far. They run side by side, so look for texts that only
/// one of them has.
fn logged() -> String {
    use std::sync::{LazyLock, Mutex};
    static LOG: LazyLock<Arc<Mutex<Vec<u8>>>> = LazyLock::new(|| {
        struct Shared(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Shared {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let log = Arc::new(Mutex::new(Vec::new()));
        let writer = log.clone();
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_env_filter("info,photo_backup_server=debug")
            .with_writer(move || Shared(writer.clone()))
            .init();
        log
    });
    String::from_utf8_lossy(&LOG.lock().unwrap()).into_owned()
}

/// The lines logged about one media item.
fn logged_about(media_id: &Value) -> String {
    let id = format!("media {media_id}");
    let is_about = |line: &&str| {
        line.split(&id)
            .skip(1)
            .any(|rest| !rest.starts_with(|c: char| c.is_ascii_digit()))
    };
    logged()
        .lines()
        .filter(is_about)
        .collect::<Vec<_>>()
        .join("\n")
}

#[sqlx::test(migrations = "./migrations")]
async fn unreadable_media_is_logged_by_id_and_not_by_name(pool: PgPool) {
    logged();
    let app = test_app(pool.clone());
    // An id no other test logs.
    sqlx::query("alter sequence media_id_seq restart with 7340001")
        .execute(&pool)
        .await
        .unwrap();
    let (alice, _) = app.user("alice").await;
    let broken_png = [&png_variant(1)[..40], b"nothing"].concat();
    let broken_mov = b"\x00\x00\x00\x14ftypqt  \x00\x00\x00\x00qt  nothing";
    let photo = app
        .upload_one(&alice, "Private-wedding.png", &broken_png)
        .await["media_id"]
        .clone();
    let video = app
        .upload_one(&alice, "Private-wedding.mov", broken_mov)
        .await["media_id"]
        .clone();

    for id in [&photo, &video] {
        let uri = format!("/media/{id}/thumbnail");
        let res = app
            .request(Method::GET, &uri, Some(&alice), None, &[])
            .await;
        assert_eq!(res.status, StatusCode::INTERNAL_SERVER_ERROR);
        let about = logged_about(id);
        assert!(about.contains("ffmpeg"), "{about}");
    }

    // Gone from the disk, and wanted in a zip.
    let path: String = sqlx::query_scalar("select filepath from media where media_type = 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    std::fs::remove_file(path).unwrap();
    let body = json!({"media_ids": [photo]});
    let res = app
        .request(Method::POST, "/media/zip", Some(&alice), Some(body), &[])
        .await;
    let uri = format!("/media/zip/{}", res.json()["token"].as_str().unwrap());
    let res = app
        .request(Method::GET, &uri, Some(&alice), None, &[])
        .await;
    assert_eq!(res.status, StatusCode::OK);
    let about = logged_about(&photo);
    assert!(about.contains("No such file"), "{about}");

    let log = logged();
    let named: Vec<_> = log
        .lines()
        .filter(|l| l.contains("Private-wedding"))
        .collect();
    assert!(named.is_empty(), "{named:#?}");
}

#[sqlx::test(migrations = "./migrations")]
async fn a_missing_disk_is_logged_by_its_setting_and_not_by_its_path(pool: PgPool) {
    use crate::storage::services::{DiskService, Folder, FolderService};

    logged();
    let outside = tempfile::tempdir().unwrap();
    let dir = outside.path().join("Private-disk");
    std::fs::create_dir(&dir).unwrap();
    FolderService::check(&pool, Folder::Uploads, &dir)
        .await
        .unwrap();
    let away = Unplugged::new(&dir);
    assert!(
        FolderService::check(&pool, Folder::Uploads, &dir)
            .await
            .is_err()
    );
    away.plug_in();
    // Not a folder, so nothing can be written there.
    let file = outside.path().join("Private-disk-file");
    std::fs::write(&file, "").unwrap();
    let refused = FolderService::accept(&pool, Folder::Uploads, &file.join("there")).await;
    let refused = format!("{:?}", refused.unwrap_err());
    assert!(!refused.contains("Private-disk"), "{refused}");
    assert!(refused.contains("UPLOAD_DIR"), "{refused}");
    assert!(
        FolderService::check(&pool, Folder::Backups, &file.join("there"))
            .await
            .is_err()
    );
    assert!(DiskService::ensure_space(&dir, 1, 1).is_ok());

    let log = logged();
    let named: Vec<_> = log.lines().filter(|l| l.contains("Private-disk")).collect();
    assert!(named.is_empty(), "{named:#?}");
    assert!(log.contains("The folder in UPLOAD_DIR isn't"), "{log}");
    assert!(log.contains("Can't write to the folder in BACKUP_DIR"));
}

#[cfg(unix)]
#[sqlx::test(migrations = "./migrations")]
async fn what_pg_dump_says_is_shown_but_not_logged(pool: PgPool) {
    use std::os::unix::fs::PermissionsExt;

    logged();
    let tools = tempfile::tempdir().unwrap();
    let pg_dump = tools.path().join("pg_dump");
    std::fs::write(
        &pg_dump,
        "#!/bin/sh\necho 'Private-album is broken' >&2\nexit 3\n",
    )
    .unwrap();
    std::fs::set_permissions(&pg_dump, std::fs::Permissions::from_mode(0o755)).unwrap();
    let dir = tools.path().join("backup");
    let make =
        move |_: &Path| backup_config(&dir, database_url_for("unused"), pg_dump.to_str().unwrap());
    let app = build_test_app(pool.clone(), 0, Some(&make));
    sqlx::query("alter sequence backup_runs_id_seq restart with 7340001")
        .execute(&pool)
        .await
        .unwrap();
    let (bob, _) = app.user("bob").await;

    let status = app.backup(&bob).await;
    assert_eq!(
        status["backup"]["last"]["error"],
        "Copying the database failed: Private-album is broken"
    );
    let log = logged();
    assert!(!log.contains("Private-album"), "{log}");
    let line = log
        .lines()
        .find(|l| l.contains("Backup 7340001 failed: "))
        .unwrap();
    assert!(line.contains("Copying the database failed"), "{line}");
    assert!(line.contains("exit status: 3"), "{line}");
}

#[sqlx::test(migrations = "./migrations")]
async fn a_failed_query_is_logged_without_its_values(pool: PgPool) {
    use crate::errors::app_error::AppError;

    logged();
    for to_answer in [AppError::from, AppError::unavailable] {
        let error = sqlx::query("select $1::text::int4")
            .bind("Private-value")
            .execute(&pool)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Private-value"), "{error}");
        to_answer(error);
    }
    let log = logged();
    assert!(!log.contains("Private-value"), "{log}");
    assert!(log.matches("code=22P02").count() >= 2, "{log}");
}

#[test]
fn a_failed_worker_is_logged_by_what_failed_and_not_by_other_texts() {
    use crate::errors::app_error::AppError;

    let told = |e| mainstay::cause::of(&crate::workers::described(e));
    assert_eq!(told(AppError::BadRequest("Private".into())), "BAD_REQUEST");
    assert_eq!(
        told(AppError::internal()),
        "INTERNAL_ERROR: Something went wrong"
    );
}

#[sqlx::test(migrations = false)]
async fn a_failed_update_says_what_to_do_but_no_value(pool: PgPool) {
    use sqlx::migrate::MigrateError;

    let failed = async |sql: &'static str| {
        let error = sqlx::raw_sql(sql).execute(&pool).await.unwrap_err();
        crate::app::update_failed(MigrateError::ExecuteMigration(error, 42))
    };
    let text = failed("select 'Private'::int4").await;
    assert_eq!(
        text,
        "can't update the database: migration 42 failed: database error code=22P02"
    );

    // Written by a migration, for the owner to read.
    let text = failed("do $$ begin raise exception 'Change these ids: 3, 4'; end $$").await;
    assert_eq!(
        text,
        "can't update the database: migration 42: Change these ids: 3, 4"
    );
    // From a newer version of the server.
    let text = crate::app::update_failed(MigrateError::VersionMissing(42));
    assert_eq!(
        text,
        "can't update the database: migration 42 was previously applied but is missing in the \
         resolved migrations"
    );
}
