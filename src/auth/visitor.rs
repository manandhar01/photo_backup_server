use axum::{
    extract::{ConnectInfo, FromRequestParts},
    http::{header, request::Parts},
};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use crate::app::AppState;
use crate::errors::app_error::AppError;

/// Who sends a request, for the limits and the record of sign-ins.
#[derive(Debug, Clone)]
pub struct Visitor {
    pub ip: IpAddr,
    pub user_agent: Option<String>,
}

impl FromRequestParts<Arc<AppState>> for Visitor {
    type Rejection = AppError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, AppError> {
        let ConnectInfo(peer) = ConnectInfo::<SocketAddr>::from_request_parts(parts, state)
            .await
            .map_err(|_| AppError::internal())?;
        let user_agent = parts.headers.get(header::USER_AGENT);
        Ok(Self {
            ip: state.client_ip(&parts.headers, peer),
            user_agent: user_agent.and_then(|v| v.to_str().ok()).map(Into::into),
        })
    }
}
