use sqlx::PgPool;

use crate::auth::{dtos::LoginActivityDto, models::LoginActivityModel};

pub struct LoginActivityService {}

impl LoginActivityService {
    /// Records it. A failure is only logged: the sign-in itself doesn't depend on it.
    pub async fn record(pool: &PgPool, activity: LoginActivityDto) {
        if let Err(e) = Self::create_log(pool, activity).await {
            tracing::error!(
                "Failed to save login activity: {}",
                mainstay::cause::of_database(&e)
            );
        }
    }

    pub async fn create_log(
        pool: &PgPool,
        activity: LoginActivityDto,
    ) -> Result<LoginActivityModel, sqlx::Error> {
        let record = sqlx::query_as!(
            LoginActivityModel,
            r#"insert into login_activity (user_id, email, success, ip_address, user_agent) values ($1, $2, $3, $4, $5) returning *"#,
            activity.user_id,
            activity.email,
            activity.success,
            activity.ip_address,
            activity.user_agent,
        )
        .fetch_one(pool)
        .await?;

        Ok(record)
    }
}
