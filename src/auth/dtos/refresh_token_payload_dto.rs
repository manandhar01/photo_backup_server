use crate::auth::dtos::ClaimsDto;

/// The refresh token a request came with, already validated.
#[derive(Clone)]
pub struct RefreshTokenPayloadDto {
    pub token: String,
    pub claims: ClaimsDto,
}
