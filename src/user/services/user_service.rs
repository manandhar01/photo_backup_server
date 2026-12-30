use chrono::Utc;
use mainstay::cause;
use sqlx::{PgConnection, PgExecutor, PgPool, PgTransaction};
use std::path::{Path, PathBuf};

use crate::auth::services::AuthService;
use crate::errors::app_error::AppError;
use crate::user::models::UserModel;

pub struct UserService {}

impl UserService {
    /// Whether any account ever had a password, deleted ones included. The accounts the
    /// migrations make have none. Others asking wait until this transaction ends, so of several
    /// first registrations sent together only one finds no account yet.
    pub async fn any_registered(tx: &mut PgTransaction<'_>) -> sqlx::Result<bool> {
        // Any number will do, as long as nothing else locks it.
        sqlx::query("select pg_advisory_xact_lock(7236501)")
            .execute(&mut **tx)
            .await?;
        sqlx::query_scalar!(
            r#"select exists(select 1 from sys_users where password_hash is not null) as "any!""#
        )
        .fetch_one(&mut **tx)
        .await
    }

    pub async fn create_user(
        db: impl PgExecutor<'_>,
        email: &str,
        username: &str,
        password: &str,
    ) -> Result<UserModel, sqlx::Error> {
        let actor_id = AuthService::id();
        let now = Utc::now();

        let user = sqlx::query_as!(
            UserModel,
            r#"insert into sys_users (email, username, password_hash, created_at, updated_at, created_by, updated_by) values ($1, $2, $3, $4, $4, $5, $5) returning *"#,
            email,
            username,
            password,
            now,
            actor_id,
        )
        .fetch_one(db)
        .await?;

        Ok(user)
    }

    /// The live account with this email, whatever its letter case.
    pub async fn find_user_by_email(pool: &PgPool, email: &str) -> sqlx::Result<Option<UserModel>> {
        sqlx::query_as!(
            UserModel,
            r#"select * from sys_users where lower(email) = lower($1) and deleted_at is null"#,
            email
        )
        .fetch_optional(pool)
        .await
    }

    pub async fn find_user_by_id(pool: &PgPool, user_id: i32) -> sqlx::Result<Option<UserModel>> {
        sqlx::query_as!(
            UserModel,
            r#"select * from sys_users where id = $1 and deleted_at is null"#,
            user_id
        )
        .fetch_optional(pool)
        .await
    }

    /// The live account, with its row locked until the transaction ends. Everything that changes
    /// how somebody signs in takes turns by this.
    pub async fn lock(conn: &mut PgConnection, user_id: i32) -> sqlx::Result<Option<UserModel>> {
        sqlx::query_as!(
            UserModel,
            r#"select * from sys_users where id = $1 and deleted_at is null for update"#,
            user_id
        )
        .fetch_optional(conn)
        .await
    }

    /// Ends every sign-in of the account, access tokens included, and a password reset that
    /// waits. Returns the account as it is now: tokens made from that work.
    pub async fn end_sign_ins(conn: &mut PgConnection, user_id: i32) -> sqlx::Result<UserModel> {
        sqlx::query!(
            r#"delete from sys_password_resets where user_id = $1"#,
            user_id
        )
        .execute(&mut *conn)
        .await?;
        sqlx::query_as!(
            UserModel,
            r#"update sys_users set session_version = session_version + 1, updated_at = now()
               where id = $1 returning *"#,
            user_id
        )
        .fetch_one(conn)
        .await
    }

    /// Gives the account an address that a code has shown to be its owner's.
    pub async fn set_email(
        conn: &mut PgConnection,
        user_id: i32,
        email: &str,
    ) -> sqlx::Result<UserModel> {
        sqlx::query_as!(
            UserModel,
            r#"update sys_users set email = $2, email_verified_at = now(), updated_at = now()
               where id = $1 returning *"#,
            user_id,
            email
        )
        .fetch_one(conn)
        .await
    }

    pub async fn set_password(
        conn: &mut PgConnection,
        user_id: i32,
        hash: &str,
    ) -> sqlx::Result<()> {
        sqlx::query!(
            r#"update sys_users set password_hash = $2 where id = $1"#,
            user_id,
            hash
        )
        .execute(conn)
        .await?;
        Ok(())
    }

    /// Whether an account still has a password stored by a version that used bcrypt.
    pub async fn any_bcrypt_password(pool: &PgPool) -> sqlx::Result<bool> {
        sqlx::query_scalar!(
            r#"select exists(
                   select 1 from sys_users where deleted_at is null and password_hash like '$2%'
               ) as "any!""#
        )
        .fetch_one(pool)
        .await
    }

    /// Stores `new` in place of `old`. Returns false if the password was changed meanwhile.
    pub async fn replace_password(
        pool: &PgPool,
        user_id: i32,
        old: &str,
        new: &str,
    ) -> sqlx::Result<bool> {
        let result = sqlx::query!(
            r#"update sys_users set password_hash = $3, updated_at = now() where id = $1 and password_hash = $2"#,
            user_id,
            old,
            new
        )
        .execute(pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Whose upload folder `uuid` names, deleted accounts included.
    pub async fn find_owner(pool: &PgPool, uuid: uuid::Uuid) -> sqlx::Result<Option<UserModel>> {
        sqlx::query_as!(
            UserModel,
            r#"select * from sys_users where uuid = $1"#,
            uuid
        )
        .fetch_optional(pool)
        .await
    }

    /// Its Google account can be connected to another one then.
    pub async fn delete_user(
        conn: &mut PgConnection,
        user_id: i32,
    ) -> sqlx::Result<Option<UserModel>> {
        let actor_id = AuthService::id();
        let now = Utc::now();

        sqlx::query_as!(
            UserModel,
            r#"update sys_users set deleted_at = $1, updated_at = $1, updated_by = $2,
                   google_sub = null, google_email = null
               where id = $3 and deleted_at is null returning *"#,
            now,
            actor_id,
            user_id
        )
        .fetch_optional(conn)
        .await
    }

    pub fn user_dir(upload_dir: &Path, user: &UserModel) -> PathBuf {
        upload_dir.join(user.uuid.to_string())
    }

    pub async fn create_user_directory(
        upload_dir: &Path,
        user: &UserModel,
    ) -> Result<PathBuf, AppError> {
        let user_dir = Self::user_dir(upload_dir, user);

        tokio::fs::create_dir_all(&user_dir).await.map_err(|e| {
            tracing::error!("Failed to create user directory: {}", cause::of(&e.into()));
            AppError::InternalServerError("Failed to create user directory")
        })?;

        Ok(user_dir)
    }
}
