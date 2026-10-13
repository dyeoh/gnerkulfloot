//! "Sign in with Google / Apple / GitHub", plus the options a login screen
//! needs to know which buttons to show. See `auth::sign_in` for the flow.

use axum::{
    Form, Json,
    extract::{Path, Query, State},
    response::Redirect,
};
use serde::{Deserialize, Serialize};
use utoipa_axum::{router::OpenApiRouter, routes};

use super::auth::SessionResponse;
use crate::{
    auth::sign_in::{self, CallbackParams},
    error::AppError,
    http::docs::{BadRequest, NotFound, RateLimited, Unauthorized},
    state::AppState,
};

pub fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(login_options))
        .routes(routes!(sign_in_callback, sign_in_callback_form))
}

/// Starting a sign-in and trading its code; mounted behind the strict "auth" rate limit.
pub fn credential_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(sign_in))
        .routes(routes!(complete_sign_in))
}

#[derive(Serialize, utoipa::ToSchema)]
struct AuthOptions {
    /// Whether shoppers can register and log in. When false, checkout is guest-only
    /// and only staff log in.
    customer_accounts: bool,
    /// "Sign in with …" buttons to show, in a stable order.
    sign_in_with: Vec<SignInOption>,
}

#[derive(Serialize, utoipa::ToSchema)]
struct SignInOption {
    /// Goes in the sign-in URL: `/v1/auth/sign-in/{id}`.
    #[schema(example = "google")]
    id: String,
    /// For the button: "Sign in with {name}".
    #[schema(example = "Google")]
    name: String,
}

/// Login options
///
/// What a login screen should offer: whether customers have accounts at all,
/// and which "Sign in with …" buttons to show.
#[utoipa::path(
    get,
    path = "/auth/options",
    tag = "auth",
    responses((status = 200, description = "The shop's login options", body = AuthOptions)),
)]
async fn login_options(State(state): State<AppState>) -> Json<AuthOptions> {
    Json(AuthOptions {
        customer_accounts: state.config.auth.customer_accounts,
        sign_in_with: state
            .sign_in
            .iter()
            .map(|(id, adapter)| SignInOption {
                id: id.clone(),
                name: adapter.name().to_owned(),
            })
            .collect(),
    })
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct StartParams {
    /// A page on your storefront or admin to come back to. Its origin must be
    /// in `server.cors_origins`. It receives `?code=` on success or `?error=`
    /// on failure (`cancelled`, `email_not_verified`, `no_account`,
    /// `customer_accounts_disabled` or `failed`).
    #[param(example = "https://shop.example/signed-in")]
    return_to: String,
}

/// Sign in with a provider
///
/// Send the browser here (a link or `location.href`, not `fetch`). It goes on
/// to the provider and, once the person has signed in there, comes back to
/// `return_to` with a one-time `code` for
/// [`POST /auth/sign-in/complete`](#tag/auth/POST/v1/auth/sign-in/complete).
#[utoipa::path(
    get,
    path = "/auth/sign-in/{provider}",
    tag = "auth",
    params(("provider" = String, Path, description = "An id from `GET /auth/options`"), StartParams),
    responses(
        (status = 303, description = "Off to the provider's sign-in page"),
        (status = 400, response = BadRequest),
        (status = 404, response = NotFound),
        (status = 429, response = RateLimited),
    ),
)]
async fn sign_in(
    State(state): State<AppState>,
    Path(provider): Path<String>,
    Query(params): Query<StartParams>,
) -> Result<Redirect, AppError> {
    let url = sign_in::start(&state.db, &state.sign_in, &state.config, &provider, &params.return_to).await?;
    Ok(Redirect::to(&url))
}

/// Provider callback
///
/// Where providers send the browser back to. Not for calling directly: register
/// `{server.public_url}/v1/auth/sign-in/{provider}/callback` with the provider.
#[utoipa::path(
    get,
    path = "/auth/sign-in/{provider}/callback",
    tag = "auth",
    params(("provider" = String, Path), CallbackParams),
    responses(
        (status = 303, description = "Back to the storefront's `return_to`, with `?code=` or `?error=`"),
        (status = 400, response = BadRequest),
        (status = 404, response = NotFound),
    ),
)]
async fn sign_in_callback(
    State(state): State<AppState>,
    Path(provider): Path<String>,
    Query(params): Query<CallbackParams>,
) -> Result<Redirect, AppError> {
    finish(&state, &provider, params).await
}

/// Provider callback (form post)
///
/// The same callback for providers that return with a form POST, as Apple
/// does when asked for the email address.
#[utoipa::path(
    post,
    path = "/auth/sign-in/{provider}/callback",
    tag = "auth",
    params(("provider" = String, Path)),
    request_body(content = CallbackParams, content_type = "application/x-www-form-urlencoded"),
    responses(
        (status = 303, description = "Back to the storefront's `return_to`, with `?code=` or `?error=`"),
        (status = 400, response = BadRequest),
        (status = 404, response = NotFound),
    ),
)]
async fn sign_in_callback_form(
    State(state): State<AppState>,
    Path(provider): Path<String>,
    Form(params): Form<CallbackParams>,
) -> Result<Redirect, AppError> {
    finish(&state, &provider, params).await
}

async fn finish(state: &AppState, provider: &str, params: CallbackParams) -> Result<Redirect, AppError> {
    let url = sign_in::finish(&state.db, &state.sign_in, &state.config, provider, params).await?;
    Ok(Redirect::to(&url))
}

#[derive(Deserialize, utoipa::ToSchema)]
struct CompleteSignIn {
    /// The `code` your `return_to` page received.
    code: String,
}

/// Finish signing in
///
/// Trades the one-time `code` from the sign-in redirect for a session, exactly
/// like logging in with a password. Each code works once, within two minutes.
#[utoipa::path(
    post,
    path = "/auth/sign-in/complete",
    tag = "auth",
    request_body = CompleteSignIn,
    responses(
        (status = 200, description = "Logged in", body = SessionResponse),
        (status = 401, response = Unauthorized),
        (status = 429, response = RateLimited),
    ),
)]
async fn complete_sign_in(
    State(state): State<AppState>,
    Json(body): Json<CompleteSignIn>,
) -> Result<Json<SessionResponse>, AppError> {
    let logged_in = sign_in::complete(&state.db, &state.config.auth, &body.code).await?;
    Ok(Json(logged_in.into()))
}
