//! Customer registration, login, logout and email confirmation. Staff and
//! admins log in here too.

use axum::{Json, extract::State, http::StatusCode};
use serde::{Deserialize, Serialize};
use utoipa_axum::{router::OpenApiRouter, routes};

use crate::{
    auth::{
        self, LoggedIn, User,
        extract::{BearerToken, CurrentUser},
        session::{self, NewSession},
        verify,
    },
    error::{AppError, Problem},
    http::docs::{BadRequest, RateLimited, Unauthorized},
    state::AppState,
};

/// Routes that take passwords or one-time tokens, or send email; mounted
/// behind the strict "auth" rate limit.
pub fn credential_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(register))
        .routes(routes!(login))
        .routes(routes!(verify_email))
        .routes(routes!(resend_verification))
}

pub fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new().routes(routes!(logout)).routes(routes!(me))
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct Credentials {
    #[schema(example = "shopper@example.com")]
    pub email: String,
    #[schema(format = Password)]
    pub password: String,
}

/// Returned by every endpoint that logs someone in.
#[derive(Serialize, utoipa::ToSchema)]
pub struct SessionResponse {
    pub user: User,
    #[serde(flatten)]
    pub session: NewSession,
}

impl From<LoggedIn> for SessionResponse {
    fn from(l: LoggedIn) -> Self {
        Self {
            user: l.user,
            session: l.session,
        }
    }
}

/// Register a customer account
///
/// Creates a customer account and logs it in. Optional: guests can buy
/// without one. Answers 403 `customer_accounts_disabled` unless the shop has
/// turned customer accounts on (see `GET /auth/options`).
#[utoipa::path(
    post,
    path = "/auth/register",
    tag = "auth",
    request_body = Credentials,
    responses(
        (status = 201, description = "Registered and logged in", body = SessionResponse),
        (status = 400, response = BadRequest),
        (status = 403, description = "Customer accounts are turned off",
            body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "That email already has an account",
            body = Problem, content_type = "application/problem+json"),
        (status = 429, response = RateLimited),
    ),
)]
async fn register(
    State(state): State<AppState>,
    Json(body): Json<Credentials>,
) -> Result<(StatusCode, Json<SessionResponse>), AppError> {
    let logged_in = auth::register(&state.db, &state.config.auth, &body.email, body.password).await?;
    Ok((StatusCode::CREATED, Json(logged_in.into())))
}

/// Log in
///
/// For customers, staff and admins alike. Send the returned `token` on later
/// requests as `Authorization: Bearer <token>`. Several wrong passwords in a
/// row lock the account for a while, whatever IP they come from; a locked
/// account answers 429 with `Retry-After`. While customer accounts are off,
/// customers get 403 `customer_accounts_disabled`.
#[utoipa::path(
    post,
    path = "/auth/login",
    tag = "auth",
    request_body = Credentials,
    responses(
        (status = 200, description = "Logged in", body = SessionResponse),
        (status = 401, response = Unauthorized),
        (status = 403, description = "Customer accounts are turned off",
            body = Problem, content_type = "application/problem+json"),
        (status = 429, response = RateLimited),
    ),
)]
async fn login(
    State(state): State<AppState>,
    Json(body): Json<Credentials>,
) -> Result<Json<SessionResponse>, AppError> {
    let logged_in = auth::login(&state.db, &state.config.auth, &body.email, body.password).await?;
    Ok(Json(logged_in.into()))
}

/// Log out
///
/// Ends the session whose token is sent.
#[utoipa::path(
    post,
    path = "/auth/logout",
    tag = "auth",
    security(("bearer" = [])),
    responses(
        (status = 204, description = "Logged out"),
        (status = 401, response = Unauthorized),
    ),
)]
async fn logout(State(state): State<AppState>, BearerToken(token): BearerToken) -> Result<StatusCode, AppError> {
    session::revoke(&state.db, &token).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The logged-in user, and whether their email is confirmed.
#[derive(Serialize, utoipa::ToSchema)]
pub struct Me {
    #[serde(flatten)]
    pub user: User,
    /// False until the customer opens the link we emailed. Until then, guest
    /// orders placed with this email don't show up in the account.
    pub email_verified: bool,
}

/// Who am I
#[utoipa::path(
    get,
    path = "/auth/me",
    tag = "auth",
    security(("bearer" = [])),
    responses(
        (status = 200, description = "The logged-in user", body = Me),
        (status = 401, response = Unauthorized),
    ),
)]
async fn me(State(state): State<AppState>, CurrentUser(user): CurrentUser) -> Result<Json<Me>, AppError> {
    let email_verified = verify::is_verified(&mut *state.db.acquire().await?, user.id).await?;
    Ok(Json(Me { user, email_verified }))
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct VerifyEmail {
    /// The `token` from the link in the confirmation email.
    pub token: String,
}

/// Confirm an email address
///
/// Opens the link from the confirmation email: the account's email counts as
/// verified, and guest orders placed with it join the account. No login
/// needed, since the link may be opened on another device. Using a link uses up
/// every link sent to that account.
///
/// Answers 400 with `code` `verification_expired` for a link past its expiry
/// (offer to send a new one), or `invalid_token` for an unknown or used one.
#[utoipa::path(
    post,
    path = "/auth/verify-email",
    tag = "auth",
    request_body = VerifyEmail,
    responses(
        (status = 204, description = "Email confirmed"),
        (status = 400, description = "`verification_expired` or `invalid_token`",
            body = Problem, content_type = "application/problem+json"),
        (status = 429, response = RateLimited),
    ),
)]
async fn verify_email(State(state): State<AppState>, Json(body): Json<VerifyEmail>) -> Result<StatusCode, AppError> {
    verify::confirm(&state.db, &body.token).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Send a new confirmation link
///
/// Emails the logged-in user another link to confirm their address. Does
/// nothing if it's already confirmed. Links already sent keep working until
/// they expire.
#[utoipa::path(
    post,
    path = "/auth/verify-email/resend",
    tag = "auth",
    security(("bearer" = [])),
    responses(
        (status = 202, description = "A new link is on its way, unless the email is already confirmed"),
        (status = 401, response = Unauthorized),
        (status = 429, response = RateLimited),
    ),
)]
async fn resend_verification(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
) -> Result<StatusCode, AppError> {
    auth::resend_verification(&state.db, user.id).await?;
    Ok(StatusCode::ACCEPTED)
}
