//! Axum extractors for authentication. Put one in a handler's arguments and
//! the handler only runs for callers who qualify:
//!
//! - [`CurrentUser`]: any logged-in account (401 otherwise, and for customers
//!   while customer accounts are off)
//! - [`StaffUser`]: admin or staff (403 for customers)
//! - [`AdminUser`]: admin only
//! - [`OptionalUser`]: the user if a token is sent (guests allowed), 401 for a bad token
//! - [`BearerToken`]: the raw token, for logout

use axum::{
    extract::FromRequestParts,
    http::{header, request::Parts},
};

use super::{Role, User, session};
use crate::{error::AppError, state::AppState};

/// The token from `Authorization: Bearer <token>`, unchecked. For logout,
/// which needs the token itself rather than its user. Rejects with 401 when
/// the header is missing or isn't a bearer token.
pub struct BearerToken(pub String);

impl<S: Send + Sync> FromRequestParts<S> for BearerToken {
    type Rejection = AppError;

    // Reading a header needs no waiting, so the answer is ready at once.
    fn from_request_parts(parts: &mut Parts, _: &S) -> impl Future<Output = Result<Self, AppError>> + Send {
        std::future::ready(
            parts
                .headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
                .map(|t| BearerToken(t.trim().to_owned()))
                .ok_or(AppError::Unauthorized),
        )
    }
}

/// Any logged-in account, whatever its role. Rejects with 401 for a missing,
/// unknown or expired token, and for a customer while customer accounts are
/// off.
pub struct CurrentUser(pub User);

impl FromRequestParts<AppState> for CurrentUser {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, AppError> {
        let BearerToken(token) = BearerToken::from_request_parts(parts, state).await?;
        let user = session::lookup(&state.db, &token)
            .await?
            .ok_or(AppError::Unauthorized)?;
        // Sessions from before customer accounts were switched off stop working too.
        if user.role == Role::Customer && !state.config.auth.customer_accounts {
            return Err(AppError::Unauthorized);
        }
        Ok(CurrentUser(user))
    }
}

/// For endpoints guests can use too, like checkout. No `Authorization`
/// header means a guest; a header with a bad or expired token is still a 401,
/// so a client never silently loses its login.
pub struct OptionalUser(pub Option<User>);

impl FromRequestParts<AppState> for OptionalUser {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, AppError> {
        if !parts.headers.contains_key(header::AUTHORIZATION) {
            return Ok(OptionalUser(None));
        }
        let CurrentUser(user) = CurrentUser::from_request_parts(parts, state).await?;
        Ok(OptionalUser(Some(user)))
    }
}

/// An admin or staff account: what the admin API asks for. 401 as for
/// [`CurrentUser`], and 403 for a customer.
pub struct StaffUser(pub User);

impl FromRequestParts<AppState> for StaffUser {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, AppError> {
        let CurrentUser(user) = CurrentUser::from_request_parts(parts, state).await?;
        match user.role {
            Role::Admin | Role::Staff => Ok(StaffUser(user)),
            Role::Customer => Err(AppError::Forbidden),
        }
    }
}

/// An admin only, for managing other accounts. 401 as for [`CurrentUser`],
/// and 403 for staff and customers.
pub struct AdminUser(pub User);

impl FromRequestParts<AppState> for AdminUser {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, AppError> {
        let CurrentUser(user) = CurrentUser::from_request_parts(parts, state).await?;
        match user.role {
            Role::Admin => Ok(AdminUser(user)),
            _ => Err(AppError::Forbidden),
        }
    }
}
