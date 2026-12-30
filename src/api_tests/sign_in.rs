//! Ending sign-ins, email codes, new passwords and Google.

use super::*;
use crate::auth::services::RefreshTokenService;
use crate::user::{models::UserModel, services::UserService};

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
