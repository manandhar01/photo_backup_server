//! Ending sign-ins, email codes, new passwords and Google.

use super::*;
use crate::auth::services::RefreshTokenService;
use crate::user::{models::UserModel, services::UserService};
use mainstay::{
    mail::{Encryption, MailConfig},
    serve::Stop,
};
use mainstay_test::mail_server::{How, MailServer, PASSWORD, USER};

impl TestApp {
    async fn verifies(&self, access: &str) -> bool {
        let res = self
            .request(Method::GET, "/auth/verify", Some(access), None, &[])
            .await;
        match res.status {
            StatusCode::OK => true,
            StatusCode::UNAUTHORIZED => false,
            other => panic!("{other}: {:?}", res.json()),
        }
    }

    async fn sign_in(&self, name: &str) -> (String, String) {
        let email = format!("{name}@example.com");
        tokens(&self.try_login(&email, "correct horse").await)
    }

    async fn account(&self, name: &str) -> UserModel {
        let id = id_of(&self.db, name).await;
        let found = UserService::find_user_by_id(&self.db, id).await;
        found.unwrap().unwrap()
    }

    async fn end_sign_ins(&self, name: &str) -> UserModel {
        let id = id_of(&self.db, name).await;
        let mut conn = self.db.acquire().await.unwrap();
        UserService::end_sign_ins(&mut conn, id).await.unwrap()
    }
}

/// The access and the refresh token of an answer.
fn tokens(res: &TestResponse) -> (String, String) {
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json());
    let body = res.json();
    let token = |name: &str| body[name].as_str().unwrap().to_string();
    (token("access_token"), token("refresh_token"))
}

// ---------------------------------------------------------------- ending every sign-in

#[sqlx::test(migrations = "./migrations")]
async fn tokens_from_before_the_update_keep_working(pool: PgPool) {
    let app = test_app(pool.clone());
    app.user("alice").await;
    let alice = id_of(&pool, "alice").await;
    let exp = chrono::Utc::now().timestamp() + 1000;
    let claims = json!({
        "sub": alice, "exp": exp, "refresh": false, "jti": uuid::Uuid::new_v4().to_string(),
    });
    let key = jsonwebtoken::EncodingKey::from_secret(b"test-secret").unwrap();
    let access = jsonwebtoken::encode(&jsonwebtoken::Header::default(), &claims, &key).unwrap();
    assert!(app.verifies(&access).await);

    let refresh = old_refresh_token(alice, exp);
    let new = app.next_token(&refresh).await;
    app.logout(&new).await;
    assert!(app.is_refused(&new).await);
    // Until the account's sign-ins are ended.
    let unused = old_refresh_token(alice, exp);
    app.end_sign_ins("alice").await;
    assert!(!app.verifies(&access).await);
    assert!(app.is_refused(&unused).await);
}

#[sqlx::test(migrations = "./migrations")]
async fn ending_the_sign_ins_of_an_account_ends_every_token(pool: PgPool) {
    let app = test_app(pool);
    let (phone, phone_refresh) = app.user("alice").await;
    let (web, web_refresh) = app.sign_in("alice").await;
    let (bob, bob_refresh) = app.user("bob").await;
    // A sign-in that is under way holds the account as it was.
    let before = app.account("alice").await;

    app.end_sign_ins("alice").await;
    let late = RefreshTokenService::sign_in(&app.state.tokens, &before).unwrap();
    for access in [&phone, &web, &late.access_token] {
        assert!(!app.verifies(access).await);
    }
    for refresh in [&phone_refresh, &web_refresh, &late.refresh_token] {
        assert!(app.is_refused(refresh).await);
    }

    let (access, refresh) = app.sign_in("alice").await;
    assert!(app.verifies(&access).await);
    app.next_token(&app.next_token(&refresh).await).await;
    assert!(app.verifies(&bob).await);
    app.next_token(&bob_refresh).await;
}

#[sqlx::test(migrations = false)]
async fn the_update_keeps_every_account_and_goes_back(pool: PgPool) {
    const BEFORE: i64 = 20261230090000;
    let migrator = sqlx::migrate!();
    migrator.run_to(BEFORE, &pool).await.unwrap();
    let password = crate::auth::services::PasswordService::hash("correct horse")
        .await
        .unwrap();
    sqlx::query(
        "insert into sys_users (email, username, password_hash)
         values ('Alice@example.com', 'alice', $1)",
    )
    .bind(&password)
    .execute(&pool)
    .await
    .unwrap();

    migrator.run(&pool).await.unwrap();
    let app = test_app(pool.clone());
    let alice = app.account("alice").await;
    assert_eq!(alice.email, "Alice@example.com");
    assert_eq!(alice.session_version, 0);
    assert!(alice.email_verified_at.is_none() && alice.google_sub.is_none());
    app.sign_in("alice").await;

    migrator.undo(&pool, BEFORE).await.unwrap();
    assert_eq!(stored_password(&pool, "alice").await, password);
}

#[sqlx::test(migrations = "./migrations")]
async fn the_shared_tables_are_mainstays(pool: PgPool) {
    use mainstay_test::table::assert_same;

    assert_same(&pool, "sys_email_codes", mainstay::codes::SQL).await;
    assert_same(&pool, "sys_email_outbox", mainstay::outbox::SQL).await;
}

// ---------------------------------------------------------------- email

const ALICE: &str = "alice@example.com";
const NEW: &str = "battery staple";

/// Settings for the stand-in mail server.
fn mail_settings(server: &MailServer) -> MailConfig {
    let mut config = MailConfig::default();
    config.main.host = Some("127.0.0.1".into());
    config.main.port = server.port;
    config.main.encryption = Encryption::None;
    config.main.user = Some(USER.into());
    config.main.password = Some(Secret::new(PASSWORD));
    config.main.from = Some("Photos <photos@example.com>".into());
    config
}

/// With a mail server that emails can be queued for. Nothing listens there.
fn app_with_mail(pool: PgPool) -> TestApp {
    let mut config = MailConfig::default();
    config.main.host = Some("127.0.0.1".into());
    config.main.port = 9;
    config.main.encryption = Encryption::None;
    config.main.from = Some("photos@example.com".into());
    test_app(pool.clone()).with(|state| state.email = Email::new(pool, &config).unwrap())
}

impl TestApp {
    fn with(mut self, change: impl FnOnce(&mut AppState)) -> Self {
        let mut state = (*self.state).clone();
        change(&mut state);
        self.state = Arc::new(state);
        self.router = build_router(self.state.clone())
            .layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 4000))));
        self
    }

    async fn post(&self, uri: &str, token: Option<&str>, body: Value) -> TestResponse {
        self.request(Method::POST, uri, token, Some(body), &[])
            .await
    }

    /// The code that waits to be sent to `to`, once it is there.
    async fn code(&self, to: &str) -> String {
        for _ in 0..200 {
            let code: Option<String> = sqlx::query_scalar(
                "select payload->'Code'->>'code' from sys_email_outbox
                 where to_address = $1 and kind like 'code-%' and payload is not null
                 order by id desc limit 1",
            )
            .bind(to)
            .fetch_optional(&self.db)
            .await
            .unwrap();
            if let Some(code) = code {
                return code;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("no code for {to}");
    }

    /// What was queued, codes left out, as "kind to".
    async fn notices(&self) -> Vec<String> {
        sqlx::query_scalar(
            "select kind || ' ' || to_address from sys_email_outbox
             where kind not like 'code-%' order by id",
        )
        .fetch_all(&self.db)
        .await
        .unwrap()
    }

    /// As if the last codes had been asked for a while ago.
    async fn time_passes(&self) {
        sqlx::query("update sys_email_codes set sent_at = sent_at - interval '2 minutes'")
            .execute(&self.db)
            .await
            .unwrap();
    }

    async fn ask_to_confirm(&self, token: &str, email: &str) -> TestResponse {
        let body = json!({"email": email, "password": "correct horse"});
        self.post("/user/self/email-code", Some(token), body).await
    }

    async fn confirm(&self, token: &str, email: &str) -> TestResponse {
        let res = self.ask_to_confirm(token, email).await;
        assert_eq!(res.status, StatusCode::NO_CONTENT, "{:?}", res.json());
        let body = json!({"email": email, "code": self.code(email).await});
        self.post("/user/self/email", Some(token), body).await
    }

    /// An account whose email is confirmed.
    async fn confirmed(&self, name: &str) -> (String, String) {
        let (access, refresh) = self.user(name).await;
        let res = self.confirm(&access, &format!("{name}@example.com")).await;
        assert_eq!(res.status, StatusCode::OK, "{:?}", res.json());
        (access, refresh)
    }

    async fn forgot(&self, email: &str) -> StatusCode {
        // Codes from before, so that the new one is the only one there.
        sqlx::query("update sys_email_outbox set payload = null, gave_up_at = now() where payload is not null")
            .execute(&self.db)
            .await
            .unwrap();
        let body = json!({"email": email});
        self.post("/auth/forgot-password", None, body).await.status
    }

    async fn reset_code(&self, email: &str, code: &str) -> TestResponse {
        let body = json!({"email": email, "code": code});
        self.post("/auth/reset-code", None, body).await
    }

    /// Asks for a code and types it: what the new password can be set with.
    async fn reset_token(&self, email: &str) -> String {
        assert_eq!(self.forgot(email).await, StatusCode::NO_CONTENT);
        let res = self.reset_code(email, &self.code(email).await).await;
        assert_eq!(res.status, StatusCode::OK, "{:?}", res.json());
        res.json()["token"].as_str().unwrap().into()
    }

    async fn reset(&self, token: &str, password: &str) -> TestResponse {
        let body = json!({"token": token, "password": password});
        self.post("/auth/reset-password", None, body).await
    }
}

fn wrong(code: &str) -> String {
    format!("{:06}", (code.parse::<u32>().unwrap() + 1) % 1_000_000)
}

fn says(res: &TestResponse, status: u16, message: &str) {
    assert_eq!(res.status.as_u16(), status, "{:?}", res.json());
    assert_eq!(res.json()["message"], message);
}

const WRONG_CODE: &str = "That code isn't right, or it's no longer valid. Ask for a new one.";
const TOO_LATE: &str = "This took too long, or something changed meanwhile. Ask for a new code.";
const WRONG_PASSWORD: &str = "Your current password isn't right.";

#[sqlx::test(migrations = "./migrations")]
async fn without_a_mail_server_everything_else_works(pool: PgPool) {
    let app = test_app(pool.clone());
    let (alice, _) = app.user("alice").await;
    let res = app
        .request(Method::GET, "/auth/ways", None, None, &[])
        .await;
    assert_eq!(res.json(), json!({"email": false, "google": null}));

    assert_eq!(app.forgot(ALICE).await, StatusCode::NOT_FOUND);
    let res = app.ask_to_confirm(&alice, ALICE).await;
    says(&res, 404, "Email isn't set up on this server.");
    // Changing the password needs no email.
    let body = json!({"current": "correct horse", "password": NEW});
    let res = app.post("/user/self/password", Some(&alice), body).await;
    tokens(&res);
    assert_eq!(count(&pool, "sys_email_outbox").await, 0);

    let app = app_with_mail(pool);
    let res = app
        .request(Method::GET, "/auth/ways", None, None, &[])
        .await;
    assert_eq!(res.json()["email"], true);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_code_confirms_an_email(pool: PgPool) {
    let app = app_with_mail(pool.clone());
    let (alice, _) = app.user("alice").await;
    let me = app
        .request(Method::GET, "/user/self", Some(&alice), None, &[])
        .await
        .json();
    assert_eq!(me["email_confirmed"], false);
    assert_eq!(me["google_email"], Value::Null);
    // What the clients have always read is still there.
    for field in ["id", "uuid", "email", "username", "is_admin", "created_at"] {
        assert!(!me[field].is_null(), "{field}");
    }

    // The password first.
    let body = json!({"email": ALICE, "password": "wrong"});
    let res = app.post("/user/self/email-code", Some(&alice), body).await;
    says(&res, 400, WRONG_PASSWORD);
    assert_eq!(count(&pool, "sys_email_outbox").await, 0);
    let res = app.ask_to_confirm(&alice, "not an address").await;
    says(&res, 400, "A valid email is required");

    let res = app.ask_to_confirm(&alice, " Alice@Example.com ").await;
    assert_eq!(res.status, StatusCode::NO_CONTENT, "{:?}", res.json());
    let code = app.code(ALICE).await;
    // For somebody whose answer got lost: there is a code to type.
    let res = app.ask_to_confirm(&alice, ALICE).await;
    assert_eq!(res.status, StatusCode::CONFLICT);

    let body = json!({"email": ALICE, "code": wrong(&code)});
    let res = app.post("/user/self/email", Some(&alice), body).await;
    says(&res, 400, WRONG_CODE);
    assert!(app.verifies(&alice).await);
    let body = json!({"email": ALICE, "code": code});
    let res = app
        .post("/user/self/email", Some(&alice), body.clone())
        .await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json());
    assert_eq!(res.json()["email_confirmed"], true);
    // Only once.
    let res = app.post("/user/self/email", Some(&alice), body).await;
    says(&res, 400, WRONG_CODE);
    let res = app.ask_to_confirm(&alice, ALICE).await;
    says(&res, 400, "That's your email already.");
    assert!(app.verifies(&alice).await);
    assert!(app.notices().await.is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn changing_the_email_tells_the_old_address(pool: PgPool) {
    let app = app_with_mail(pool.clone());
    let (alice, _) = app.confirmed("alice").await;
    app.user("bob").await;

    // Only who reads the address learns that it is taken.
    let res = app.confirm(&alice, "bob@example.com").await;
    says(&res, 409, "Another account uses that email.");
    assert_eq!(app.account("alice").await.email, ALICE);

    let res = app.confirm(&alice, "alice@new.example.com").await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json());
    assert_eq!(app.notices().await, ["email-changed alice@example.com"]);
    assert_eq!(
        app.login_status("alice@new.example.com").await,
        StatusCode::OK
    );
    assert_eq!(app.login_status(ALICE).await, StatusCode::UNAUTHORIZED);
    // Whoever reads a listed address may have its rights.
    let res = app.confirm(&alice, "admin@example.com").await;
    assert_eq!(res.json()["is_admin"], true, "{:?}", res.json());

    // One that was never confirmed may be a stranger's: nothing is sent there.
    let (bob, _) = app.sign_in("bob").await;
    let before = app.notices().await.len();
    let res = app.confirm(&bob, "bob@new.example.com").await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(app.notices().await.len(), before);
}

#[sqlx::test(migrations = "./migrations")]
async fn a_forgotten_password(pool: PgPool) {
    let app = app_with_mail(pool.clone());
    let (phone, phone_refresh) = app.confirmed("alice").await;
    sqlx::query("update sys_users set google_sub = '1', google_email = 'x@gmail.com' where username = 'alice'")
        .execute(&pool)
        .await
        .unwrap();

    assert_eq!(
        app.forgot("ALICE@example.com").await,
        StatusCode::NO_CONTENT
    );
    let code = app.code(ALICE).await;
    says(&app.reset_code(ALICE, &wrong(&code)).await, 400, WRONG_CODE);
    let res = app.reset_code(ALICE, &code).await;
    let token = res.json()["token"].as_str().unwrap().to_string();
    // By itself it changes nothing.
    assert!(app.verifies(&phone).await);
    assert_eq!(app.login_status(ALICE).await, StatusCode::OK);

    says(
        &app.reset(&token, "short").await,
        400,
        "Password must be at least 8 characters",
    );
    let (access, refresh) = tokens(&app.reset(&token, NEW).await);
    assert!(app.verifies(&access).await);
    app.next_token(&refresh).await;
    assert!(!app.verifies(&phone).await && app.is_refused(&phone_refresh).await);
    assert_eq!(app.login_status(ALICE).await, StatusCode::UNAUTHORIZED);
    assert_eq!(app.try_login(ALICE, NEW).await.status, StatusCode::OK);
    let alice = app.account("alice").await;
    assert!(alice.google_sub.is_none() && alice.google_email.is_none());
    assert_eq!(app.notices().await, ["password-reset alice@example.com"]);
    says(&app.reset(&token, "another one").await, 400, TOO_LATE);
}

#[sqlx::test(migrations = "./migrations")]
async fn who_cant_reset_a_password_looks_like_nobody(pool: PgPool) {
    let app = app_with_mail(pool.clone());
    // The address of a stranger, typed by mistake: they must not get in.
    app.user("alice").await;
    let (gone, _) = app.confirmed("gone").await;
    let id = id_of(&pool, "gone").await;
    let uri = format!("/user/id/{id}");
    assert_eq!(
        app.status(Method::DELETE, &uri, &gone).await,
        StatusCode::OK
    );
    let before = count(&pool, "sys_email_outbox").await;

    let refused = [
        ALICE,
        "gone@example.com",
        "nobody@example.com",
        "superuser@system.com",
    ];
    for email in refused {
        assert_eq!(app.forgot(email).await, StatusCode::NO_CONTENT, "{email}");
        // More often than an account's tries allow.
        for _ in 0..6 {
            says(&app.reset_code(email, "123456").await, 400, WRONG_CODE);
        }
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(count(&pool, "sys_email_outbox").await, before);

    // The same words when an account's tries are used up.
    app.confirmed("bob").await;
    app.forgot("bob@example.com").await;
    let code = app.code("bob@example.com").await;
    for _ in 0..5 {
        let res = app.reset_code("bob@example.com", &wrong(&code)).await;
        says(&res, 400, WRONG_CODE);
    }
    says(
        &app.reset_code("bob@example.com", &code).await,
        400,
        WRONG_CODE,
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn a_checked_code_doesnt_stay_good(pool: PgPool) {
    let app = app_with_mail(pool.clone());
    let (alice, _) = app.confirmed("alice").await;

    let token = app.reset_token(ALICE).await;
    sqlx::query("update sys_password_resets set expires_at = now()")
        .execute(&pool)
        .await
        .unwrap();
    says(&app.reset(&token, NEW).await, 400, TOO_LATE);

    app.time_passes().await;
    let token = app.reset_token(ALICE).await;
    app.confirm(&alice, "alice@new.example.com").await;
    says(&app.reset(&token, NEW).await, 400, TOO_LATE);

    let token = app.reset_token("alice@new.example.com").await;
    let body = json!({"current": "correct horse", "password": NEW});
    tokens(&app.post("/user/self/password", Some(&alice), body).await);
    says(&app.reset(&token, "another one").await, 400, TOO_LATE);

    // Twice at the same moment: once.
    app.time_passes().await;
    let token = app.reset_token("alice@new.example.com").await;
    let (a, b) = tokio::join!(
        app.reset(&token, "first one"),
        app.reset(&token, "second one")
    );
    let ok = [a, b].iter().filter(|r| r.status == StatusCode::OK).count();
    assert_eq!(ok, 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn changing_the_password_signs_the_others_out(pool: PgPool) {
    let app = app_with_mail(pool.clone());
    let (phone, phone_refresh) = app.confirmed("alice").await;
    let (web, _) = app.sign_in("alice").await;
    sqlx::query("update sys_users set google_sub = '1', google_email = 'x@gmail.com' where username = 'alice'")
        .execute(&pool)
        .await
        .unwrap();
    let change = async |current: &str, new: &str| {
        let body = json!({"current": current, "password": new});
        app.post("/user/self/password", Some(&web), body).await
    };

    says(&change("wrong", NEW).await, 400, WRONG_PASSWORD);
    let short = change("correct horse", "short").await;
    says(&short, 400, "Password must be at least 8 characters");
    assert!(app.verifies(&phone).await && app.verifies(&web).await);

    let (access, _) = tokens(&change("correct horse", NEW).await);
    assert!(app.verifies(&access).await);
    assert!(!app.verifies(&web).await && !app.verifies(&phone).await);
    assert!(app.is_refused(&phone_refresh).await);
    assert!(app.account("alice").await.google_sub.is_some());
    assert_eq!(app.notices().await, ["password-changed alice@example.com"]);
}

/// A thief who is signed in must be out once the owner has set a new password, whatever they
/// were doing at that moment.
#[sqlx::test(migrations = "./migrations")]
async fn what_overlaps_with_a_new_password_is_refused(pool: PgPool) {
    let app = Arc::new(app_with_mail(pool.clone()));
    let (thief, _) = app.confirmed("alice").await;
    app.ask_to_confirm(&thief, "thief@example.com").await;
    let code = app.code("thief@example.com").await;

    // The new password is being saved.
    let mut tx = pool.begin().await.unwrap();
    let id = id_of(&pool, "alice").await;
    UserService::lock(&mut tx, id).await.unwrap().unwrap();
    let waiting: Vec<_> = [
        (
            "/user/self/email",
            json!({"email": "thief@example.com", "code": code}),
        ),
        (
            "/user/self/password",
            json!({"current": "correct horse", "password": "stolen now"}),
        ),
    ]
    .into_iter()
    .map(|(uri, body)| {
        let (app, thief) = (app.clone(), thief.clone());
        tokio::spawn(async move { app.post(uri, Some(&thief), body).await.status })
    })
    .collect();
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    assert!(waiting.iter().all(|w| !w.is_finished()));
    UserService::end_sign_ins(&mut tx, id).await.unwrap();
    tx.commit().await.unwrap();
    for answer in waiting {
        assert_eq!(answer.await.unwrap(), StatusCode::UNAUTHORIZED);
    }
    assert_eq!(app.account("alice").await.email, ALICE);
    assert_eq!(app.login_status(ALICE).await, StatusCode::OK);
}

#[sqlx::test(migrations = "./migrations")]
async fn asking_for_codes_and_guessing_are_limited(pool: PgPool) {
    let app = app_with_mail(pool.clone());
    let (alice, _) = app.confirmed("alice").await;

    // One was used to confirm.
    for n in 0..29 {
        let status = app.forgot(&format!("nobody{n}@example.com")).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{n}");
    }
    let body = json!({"email": ALICE});
    let res = app.post("/auth/forgot-password", None, body).await;
    assert!(is_too_many(&res));
    // Asking doesn't keep anybody from signing in, and wrong codes count as wrong passwords do.
    assert_eq!(app.login_status(ALICE).await, StatusCode::OK);
    for n in 0..30 {
        let email = format!("nobody{n}@example.com");
        says(&app.reset_code(&email, "123456").await, 400, WRONG_CODE);
    }
    assert!(is_too_many(&app.reset_code(ALICE, "123456").await));
    assert!(app.verifies(&alice).await);
}

#[sqlx::test(migrations = "./migrations")]
async fn wrong_current_passwords_are_limited(pool: PgPool) {
    let app = app_with_mail(pool);
    let (alice, _) = app.user("alice").await;
    let body = json!({"current": "wrong", "password": NEW});
    for _ in 0..10 {
        let res = app
            .post("/user/self/password", Some(&alice), body.clone())
            .await;
        says(&res, 400, WRONG_PASSWORD);
    }
    let res = app.ask_to_confirm(&alice, ALICE).await;
    assert!(is_too_many(&res));
    assert!(app.verifies(&alice).await);
}

#[sqlx::test(migrations = "./migrations")]
async fn only_so_many_codes_go_to_one_address_in_a_day(pool: PgPool) {
    let app = app_with_mail(pool.clone());
    let (alice, _) = app.user("alice").await;
    for n in 0..10 {
        let res = app.ask_to_confirm(&alice, ALICE).await;
        assert_eq!(res.status, StatusCode::NO_CONTENT, "{n}: {:?}", res.json());
        app.time_passes().await;
    }
    let res = app.ask_to_confirm(&alice, ALICE).await;
    says(
        &res,
        400,
        "Too many codes were sent today. Try again tomorrow.",
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn emails_are_sent_and_their_content_is_gone(pool: PgPool) {
    logged();
    let server = MailServer::start(How::Works).await;
    let app = test_app(pool.clone());
    let email = Email::new(pool.clone(), &mail_settings(&server)).unwrap();
    let app = app.with(|state| state.email = email);
    app.user("privat-4711").await;
    let to = "privat-4711@example.com";
    let (access, _) = app.sign_in("privat-4711").await;
    app.ask_to_confirm(&access, to).await;
    let code = app.code(to).await;

    let pass = app.state.email.send_due(&Stop::new()).await.unwrap();
    assert_eq!((pass.sent, pass.failed), (1, 0));
    let sent = server.emails();
    assert_eq!(sent[0].to, to);
    let subject = format!("Subject: {code} is your Photo Backup email code");
    assert!(sent[0].raw.contains(&subject), "{}", sent[0].raw);
    let left: i64 =
        sqlx::query_scalar("select count(*) from sys_email_outbox where payload is not null")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(left, 0);
    let log = logged();
    assert!(!log.contains("privat-4711") && !log.contains(&code));
}

#[sqlx::test(migrations = "./migrations")]
async fn the_owner_can_set_a_password_on_the_server(pool: PgPool) {
    use crate::auth::services::ResetService;

    let app = test_app(pool.clone());
    let (phone, _) = app.user("alice").await;
    sqlx::query("update sys_users set google_sub = '1', google_email = 'x@gmail.com' where username = 'alice'")
        .execute(&pool)
        .await
        .unwrap();
    for email in ["nobody@example.com", "superuser@system.com"] {
        let error = ResetService::by_owner(&pool, email, NEW).await.unwrap_err();
        assert_eq!(error, "no account has this email");
    }
    let error = ResetService::by_owner(&pool, ALICE, "short").await;
    assert_eq!(error.unwrap_err(), "Password must be at least 8 characters");
    assert!(app.verifies(&phone).await);

    ResetService::by_owner(&pool, "Alice@example.com", NEW)
        .await
        .unwrap();
    assert!(!app.verifies(&phone).await);
    assert_eq!(app.try_login(ALICE, NEW).await.status, StatusCode::OK);
    assert!(app.account("alice").await.google_sub.is_none());
}

#[test]
fn what_an_email_address_is() {
    use crate::email::normalize;

    assert_eq!(normalize(" Ram@Gmail.COM ").unwrap(), "ram@gmail.com");
    for bad in [
        "",
        "ram",
        "@a.co",
        "ram@",
        "ram@gmail",
        "a b@c.co",
        "a@b@c.co",
        "a@b..co",
        "é@b.co",
    ] {
        assert!(normalize(bad).is_err(), "{bad}");
    }
}

// ---------------------------------------------------------------- Google

const CLIENT: &str = "test.apps.googleusercontent.com";

fn app_with_google(pool: PgPool) -> TestApp {
    let google = mainstay::google::Google::with_keys(CLIENT, mainstay_test::google::JWKS).unwrap();
    app_with_mail(pool).with(|state| {
        state.google = Some(crate::app::Google(Arc::new(google)));
        state.web_app = Some("https://photos.example.com".into());
    })
}

/// What Google signs for somebody.
fn signed(sub: &str, email: &str) -> String {
    mainstay_test::google::token(CLIENT, json!({"sub": sub, "email": email}))
}

impl TestApp {
    async fn google(&self, credential: &str) -> TestResponse {
        let body = json!({"credential": credential});
        self.post("/auth/google", None, body).await
    }

    async fn connect(&self, token: &str, credential: &str, password: &str) -> TestResponse {
        let body = json!({"credential": credential, "password": password});
        self.post("/user/self/google", Some(token), body).await
    }

    async fn disconnect(&self, token: &str) -> TestResponse {
        self.request(Method::DELETE, "/user/self/google", Some(token), None, &[])
            .await
    }

    /// An account with a confirmed address at Gmail.
    async fn at_gmail(&self, name: &str) -> (String, String) {
        let (access, refresh) = self.user(name).await;
        let res = self.confirm(&access, &format!("{name}@gmail.com")).await;
        assert_eq!(res.status, StatusCode::OK, "{:?}", res.json());
        (access, refresh)
    }
}

const UNKNOWN: &str = "No account uses this Google account. Sign in with your password and \
                       connect it under Account.";

#[sqlx::test(migrations = "./migrations")]
async fn a_confirmed_gmail_address_connects_by_itself(pool: PgPool) {
    let app = app_with_google(pool.clone());
    let res = app
        .request(Method::GET, "/auth/ways", None, None, &[])
        .await;
    let google = json!({"client_id": CLIENT, "web_app": "https://photos.example.com"});
    assert_eq!(res.json()["google"], google);

    let (phone, _) = app.at_gmail("alice").await;
    let (access, refresh) = tokens(&app.google(&signed("1", "Alice@gmail.com")).await);
    assert!(app.verifies(&access).await && app.verifies(&phone).await);
    app.next_token(&refresh).await;
    assert_eq!(app.notices().await, ["google-connected alice@gmail.com"]);
    let me = app
        .request(Method::GET, "/user/self", Some(&access), None, &[])
        .await;
    assert!(!me.json().to_string().contains("google_sub"));

    // From then on by Google's id, whatever the address is by now.
    tokens(&app.google(&signed("1", "other@example.com")).await);
    assert_eq!(app.notices().await.len(), 1);
    // Somebody else who has the address now, or another of theirs: the link stays.
    tokens(&app.google(&signed("2", "alice@gmail.com")).await);
    assert_eq!(app.account("alice").await.google_sub.as_deref(), Some("1"));
}

#[sqlx::test(migrations = "./migrations")]
async fn what_doesnt_connect_by_itself_looks_like_nobody(pool: PgPool) {
    let app = app_with_google(pool.clone());
    app.user("alice").await;
    // Typed in and never confirmed: it may be somebody else's.
    sqlx::query("update sys_users set email = 'alice@gmail.com' where username = 'alice'")
        .execute(&pool)
        .await
        .unwrap();
    app.confirmed("bob").await;
    let (gone, _) = app.at_gmail("gone").await;
    tokens(&app.google(&signed("9", "gone@gmail.com")).await);
    let uri = format!("/user/id/{}", id_of(&pool, "gone").await);
    assert_eq!(
        app.status(Method::DELETE, &uri, &gone).await,
        StatusCode::OK
    );

    for (sub, email) in [
        ("1", "alice@gmail.com"),
        // Google checked it once, and doesn't run it.
        ("2", "bob@example.com"),
        ("9", "gone@gmail.com"),
        ("4", "nobody@gmail.com"),
    ] {
        says(&app.google(&signed(sub, email)).await, 403, UNKNOWN);
    }
    assert!(app.account("alice").await.google_sub.is_none());
    assert!(app.account("bob").await.google_sub.is_none());
}

#[sqlx::test(migrations = "./migrations")]
async fn bad_google_tokens_are_refused_and_counted(pool: PgPool) {
    let app = app_with_google(pool.clone());
    app.at_gmail("alice").await;
    let refused = "Google sign-in didn't work. Try again.";
    let other = mainstay_test::google::token("other.apps.googleusercontent.com", json!({}));
    says(&app.google(&other).await, 400, refused);
    let good = signed("1", "alice@gmail.com");
    for _ in 0..29 {
        says(&app.google(&good[..good.len() - 9]).await, 400, refused);
    }
    assert!(is_too_many(&app.google(&good).await));
}

#[sqlx::test(migrations = "./migrations")]
async fn google_can_be_off_or_away(pool: PgPool) {
    let app = app_with_google(pool.clone());
    let (alice, _) = app.at_gmail("alice").await;
    tokens(&app.google(&signed("1", "alice@gmail.com")).await);

    let app = app.with(|state| state.google = None);
    let off = "Google sign-in isn't set up on this server.";
    says(&app.google(&signed("1", "a@gmail.com")).await, 404, off);
    let res = app.connect(&alice, "x", "correct horse").await;
    says(&res, 404, off);
    // Taking it away works all the same.
    let (access, _) = tokens(&app.disconnect(&alice).await);
    assert!(app.account("alice").await.google_sub.is_none());
    assert!(app.verifies(&access).await);
}

#[sqlx::test(migrations = "./migrations")]
async fn two_first_sign_ins_with_google_at_once(pool: PgPool) {
    let app = app_with_google(pool);
    app.at_gmail("alice").await;
    let credential = signed("1", "alice@gmail.com");
    let (a, b) = tokio::join!(app.google(&credential), app.google(&credential));
    for res in [&a, &b] {
        tokens(res);
    }
    assert_eq!(app.notices().await.len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn connecting_and_disconnecting_google(pool: PgPool) {
    let app = app_with_google(pool.clone());
    let (alice, _) = app.confirmed("alice").await;
    let (phone, phone_refresh) = app.sign_in("alice").await;
    let (bob, _) = app.confirmed("bob").await;
    let credential = signed("1", "alice@outlook.com");

    let res = app.connect(&alice, &credential, "wrong").await;
    says(&res, 400, WRONG_PASSWORD);
    let res = app.connect(&alice, "rubbish", "correct horse").await;
    says(&res, 400, "Google sign-in didn't work. Try again.");
    assert!(app.account("alice").await.google_sub.is_none());

    // Twice: the first answer got lost.
    for _ in 0..2 {
        let res = app.connect(&alice, &credential, "correct horse").await;
        assert_eq!(res.status, StatusCode::OK, "{:?}", res.json());
        assert_eq!(res.json()["google_email"], "alice@outlook.com");
    }
    assert_eq!(app.notices().await, ["google-connected alice@example.com"]);
    let second = signed("2", "second@gmail.com");
    let res = app.connect(&alice, &second, "correct horse").await;
    let already = "A Google account is connected already. Disconnect it first.";
    says(&res, 409, already);
    let res = app.connect(&bob, &credential, "correct horse").await;
    let elsewhere = "That Google account is connected to another account.";
    says(&res, 409, elsewhere);

    let (by_google, _) = tokens(&app.google(&credential).await);
    let (access, _) = tokens(&app.disconnect(&alice).await);
    assert!(app.verifies(&access).await);
    for ended in [&alice, &phone, &by_google] {
        assert!(!app.verifies(ended).await);
    }
    assert!(app.is_refused(&phone_refresh).await);
    says(&app.google(&credential).await, 403, UNKNOWN);
    assert_eq!(app.login_status(ALICE).await, StatusCode::OK);

    // Nothing is connected any more: nobody is signed out.
    tokens(&app.disconnect(&access).await);
    assert!(app.verifies(&access).await);
    assert_eq!(app.notices().await.len(), 2);
}

#[sqlx::test(migrations = "./migrations")]
async fn two_accounts_connect_the_same_google_account_at_once(pool: PgPool) {
    let app = app_with_google(pool);
    let (alice, _) = app.user("alice").await;
    let (bob, _) = app.user("bob").await;
    let credential = signed("1", "x@gmail.com");
    let (a, b) = tokio::join!(
        app.connect(&alice, &credential, "correct horse"),
        app.connect(&bob, &credential, "correct horse")
    );
    let mut statuses = [a.status.as_u16(), b.status.as_u16()];
    statuses.sort();
    assert_eq!(statuses, [200, 409]);
}

#[sqlx::test(migrations = "./migrations")]
async fn the_last_way_in_stays(pool: PgPool) {
    let app = app_with_google(pool.clone());
    let (alice, _) = app.at_gmail("alice").await;
    tokens(&app.google(&signed("1", "alice@gmail.com")).await);
    sqlx::query("update sys_users set password_hash = null where username = 'alice'")
        .execute(&pool)
        .await
        .unwrap();
    let res = app.disconnect(&alice).await;
    let first = "Set a password first, so you can still sign in.";
    says(&res, 409, first);
    assert!(app.verifies(&alice).await);
}

/// Whoever knew the old password connected their own Google account.
#[sqlx::test(migrations = "./migrations")]
async fn google_during_a_new_password_is_refused(pool: PgPool) {
    let app = Arc::new(app_with_google(pool.clone()));
    let (alice, _) = app.confirmed("alice").await;
    let thief = signed("1", "thief@gmail.com");
    app.connect(&alice, &thief, "correct horse").await;

    let mut tx = pool.begin().await.unwrap();
    let id = id_of(&pool, "alice").await;
    UserService::lock(&mut tx, id).await.unwrap().unwrap();
    let signing_in = {
        let (app, thief) = (app.clone(), thief.clone());
        tokio::spawn(async move { app.google(&thief).await.status })
    };
    let connecting = {
        let (app, alice, thief) = (app.clone(), alice.clone(), thief.clone());
        tokio::spawn(async move { app.connect(&alice, &thief, "correct horse").await.status })
    };
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    assert!(!signing_in.is_finished() && !connecting.is_finished());
    crate::auth::services::GoogleService::disconnect(&mut tx, id)
        .await
        .unwrap();
    UserService::end_sign_ins(&mut tx, id).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(signing_in.await.unwrap(), StatusCode::FORBIDDEN);
    assert_eq!(connecting.await.unwrap(), StatusCode::UNAUTHORIZED);
    assert!(app.account("alice").await.google_sub.is_none());
}

// ---------------------------------------------------------------- Google on a phone

#[sqlx::test(migrations = "./migrations")]
async fn a_phone_finishes_a_sign_in_from_its_browser(pool: PgPool) {
    let app = app_with_google(pool.clone());
    let (alice, _) = app.at_gmail("alice").await;
    let again = "This sign-in didn't finish. Try again.";
    let credential = signed("1", "alice@gmail.com");
    let challenge = sha256_hex(b"the phone's secret");
    let ask = async |credential: &str, challenge: &str| {
        let body = json!({"credential": credential, "challenge": challenge});
        app.post("/auth/google/phone", None, body).await
    };
    let give = async || {
        let res = ask(&credential, &challenge).await;
        assert_eq!(res.status, StatusCode::OK, "{:?}", res.json());
        assert!(res.json()["access_token"].is_null());
        res.json()["code"].as_str().unwrap().to_string()
    };
    let take = async |code: &str, verifier: &str| {
        let body = json!({"code": code, "verifier": verifier});
        app.post("/auth/google/phone/tokens", None, body).await
    };

    // Before the token is looked at.
    says(&ask("rubbish", "too short").await, 400, again);
    says(
        &ask(&signed("3", "b@gmail.com"), &challenge).await,
        403,
        UNKNOWN,
    );

    let code = give().await;
    let (access, refresh) = tokens(&take(&code, "the phone's secret").await);
    assert!(app.verifies(&access).await);
    app.next_token(&refresh).await;
    says(&take(&code, "the phone's secret").await, 400, again);
    let code = give().await;
    says(&take(&code, "another app's").await, 400, again);
    says(&take(&code, "the phone's secret").await, 400, again);

    // A new password in between, or no account any more.
    let code = give().await;
    app.end_sign_ins("alice").await;
    says(&take(&code, "the phone's secret").await, 400, again);
    assert!(!app.verifies(&alice).await);
    let code = give().await;
    let (alice, _) = tokens(&app.google(&credential).await);
    let uri = format!("/user/id/{}", id_of(&pool, "alice").await);
    assert_eq!(
        app.status(Method::DELETE, &uri, &alice).await,
        StatusCode::OK
    );
    says(&take(&code, "the phone's secret").await, 400, again);
}

/// For trying the clients by hand, without Google and without sending emails:
/// `BY_HAND=4010 cargo test by_hand -- --ignored --nocapture`, then ctrl-c. It has a database and
/// a folder of its own. `/by-hand/google?sub=1&email=a@gmail.com&nonce=…` answers what Google would
/// sign, and `/by-hand/code?email=…` the newest code for an address.
#[sqlx::test(migrations = "./migrations")]
#[ignore = "runs until it is stopped"]
async fn by_hand(pool: PgPool) {
    use axum::{extract::Query, routing::get};
    use std::collections::HashMap;

    let port: u16 = std::env::var("BY_HAND").unwrap().parse().unwrap();
    let app = app_with_google(pool.clone()).with(|state| {
        state.web_app = Some("http://localhost:3001".into());
    });
    app.at_gmail("gmail").await;
    app.confirmed("alice").await;
    app.user("new").await;
    type Asked = Query<HashMap<String, String>>;
    let google = async |Query(asked): Asked| mainstay_test::google::token(CLIENT, json!(asked));
    let code = async move |Query(asked): Asked| {
        let sql = "select payload->'Code'->>'code' from sys_email_outbox
                   where to_address = $1 and payload is not null order by id desc limit 1";
        let found: Option<String> = sqlx::query_scalar(sql)
            .bind(&asked["email"])
            .fetch_optional(&pool)
            .await
            .unwrap()
            .flatten();
        found.unwrap_or_default()
    };
    let router = build_router(app.state.clone())
        .merge(
            Router::new()
                .route("/by-hand/google", get(google))
                .route("/by-hand/code", get(code)),
        )
        .layer(crate::app::cors_layer(Vec::new()));
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port))
        .await
        .unwrap();
    println!(
        "http://localhost:{port}, accounts gmail@gmail.com, alice@example.com and new@example.com"
    );
    let service = router.into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, service).await.unwrap();
}

#[sqlx::test(migrations = "./migrations")]
async fn a_deleted_account_lets_go_of_its_google_account(pool: PgPool) {
    let app = app_with_google(pool.clone());
    let (alice, _) = app.user("alice").await;
    let (bob, _) = app.user("bob").await;
    let credential = signed("1", "x@gmail.com");
    let res = app.connect(&alice, &credential, "correct horse").await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json());
    let uri = format!("/user/id/{}", id_of(&pool, "alice").await);
    assert_eq!(
        app.status(Method::DELETE, &uri, &alice).await,
        StatusCode::OK
    );
    let res = app.connect(&bob, &credential, "correct horse").await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json());
}
