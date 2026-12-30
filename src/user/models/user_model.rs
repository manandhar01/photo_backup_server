use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct UserModel {
    pub id: i32,
    pub uuid: Uuid,

    pub email: String,
    pub username: String,
    pub password_hash: Option<String>,

    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub deleted_at: Option<DateTime<Utc>>,
    pub created_by: Option<i32>,
    pub updated_by: Option<i32>,

    /// Tokens carry it. Raising it ends every one given out before.
    pub session_version: i32,
    /// When a code sent to `email` was right; until then the address proves nothing.
    pub email_verified_at: Option<DateTime<Utc>>,
    pub google_sub: Option<String>,
    pub google_email: Option<String>,
}
