use chrono::{DateTime, Utc};
use serde::Serialize;
use uuid::Uuid;

use crate::user::models::UserModel;

#[derive(Debug, Serialize)]
pub struct UserResponseDto {
    pub id: i32,
    pub uuid: Uuid,
    pub email: String,
    /// Whether a code sent to `email` was right.
    pub email_confirmed: bool,
    /// The connected Google account's address.
    pub google_email: Option<String>,
    pub username: String,
    /// Whether this account can see the admin pages (ADMIN_EMAILS).
    pub is_admin: bool,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub deleted_at: Option<DateTime<Utc>>,
    pub created_by: Option<i32>,
    pub updated_by: Option<i32>,
}

impl From<UserModel> for UserResponseDto {
    fn from(user: UserModel) -> Self {
        UserResponseDto {
            id: user.id,
            uuid: user.uuid,
            email: user.email,
            email_confirmed: user.email_verified_at.is_some(),
            google_email: user.google_email,
            username: user.username,
            is_admin: false,
            created_at: user.created_at,
            updated_at: user.updated_at,
            deleted_at: user.deleted_at,
            created_by: user.created_by,
            updated_by: user.updated_by,
        }
    }
}
