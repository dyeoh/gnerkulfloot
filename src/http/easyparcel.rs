//! Connecting the shop's EasyParcel account. See `shipping::easyparcel`.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
    response::Redirect,
};
use serde::{Deserialize, Serialize};
use utoipa_axum::{router::OpenApiRouter, routes};

use crate::{
    auth::extract::{AdminUser, StaffUser},
    error::{AppError, Problem},
    http::docs::{BadRequest, Forbidden, RateLimited, Unauthorized},
    money::Money,
    shipping::{
        EasyParcel,
        easyparcel::{
            account::{CallbackParams, Connection},
            quote::CourierChoice,
        },
    },
    state::AppState,
};

pub fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(get_easyparcel, disconnect_easyparcel))
        .routes(routes!(connect_easyparcel))
        .routes(routes!(list_easyparcel_couriers))
        .routes(routes!(easyparcel_webhook))
}

/// EasyParcel's callback; mounted behind the strict "auth" rate limit, since it trades a one-time code.
pub fn credential_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new().routes(routes!(easyparcel_callback))
}

fn configured(state: &AppState) -> Result<&Arc<EasyParcel>, AppError> {
    state.easyparcel.as_ref().ok_or_else(|| AppError::Rejected {
        status: StatusCode::CONFLICT,
        detail: "EasyParcel isn't set up: add [shipping.easyparcel] to the config".into(),
        extra: serde_json::json!({"code": "easyparcel_not_configured"})
            .as_object()
            .cloned()
            .unwrap_or_default(),
    })
}

#[derive(Serialize, utoipa::ToSchema)]
struct EasyParcelStatus {
    /// Whether `[shipping.easyparcel]` is in the config at all.
    configured: bool,
    /// `null` until an admin connects an account.
    connection: Option<Connection>,
    /// Wallet credit, when connected and EasyParcel answers. Bookings are paid from it.
    wallet: Option<Vec<Money>>,
    /// What went wrong asking EasyParcel, e.g. the login expired and needs reconnecting.
    problem: Option<String>,
}

/// EasyParcel connection
///
/// Whether EasyParcel is set up and connected, and the wallet balance.
#[utoipa::path(
    get,
    path = "/admin/shipping/easyparcel",
    tag = "admin-shipping",
    security(("bearer" = [])),
    responses(
        (status = 200, description = "The connection", body = EasyParcelStatus),
        (status = 401, response = Unauthorized),
        (status = 403, response = Forbidden),
    ),
)]
async fn get_easyparcel(State(state): State<AppState>, _admin: AdminUser) -> Result<Json<EasyParcelStatus>, AppError> {
    let Some(ep) = &state.easyparcel else {
        return Ok(Json(EasyParcelStatus {
            configured: false,
            connection: None,
            wallet: None,
            problem: None,
        }));
    };
    let connection = ep.connection().await?;
    let (wallet, problem) = if connection.is_some() {
        match ep.wallet().await {
            Ok(w) => (Some(w), None),
            Err(e) => (None, Some(e.to_string())),
        }
    } else {
        (None, None)
    };
    Ok(Json(EasyParcelStatus {
        configured: true,
        connection,
        wallet,
        problem,
    }))
}

#[derive(Deserialize, utoipa::ToSchema)]
struct ConnectRequest {
    /// Where to come back to afterwards, on an origin in `server.cors_origins`.
    /// Gets `?easyparcel=connected`, or `?easyparcel=error&reason=cancelled|failed`.
    #[schema(example = "https://admin.example.com/settings")]
    return_to: String,
}

#[derive(Serialize, utoipa::ToSchema)]
struct ConnectResponse {
    /// Send the browser here to log in at EasyParcel.
    authorize_url: String,
}

/// Connect EasyParcel
///
/// Starts connecting the shop's EasyParcel account: send the browser to
/// `authorize_url`, where the admin logs in with the sandbox or live account
/// to use. Connecting again replaces the current account.
#[utoipa::path(
    post,
    path = "/admin/shipping/easyparcel/connect",
    tag = "admin-shipping",
    security(("bearer" = [])),
    request_body = ConnectRequest,
    responses(
        (status = 200, description = "Where to send the browser", body = ConnectResponse),
        (status = 400, response = BadRequest),
        (status = 401, response = Unauthorized),
        (status = 403, response = Forbidden),
        (status = 409, description = "`easyparcel_not_configured`", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn connect_easyparcel(
    State(state): State<AppState>,
    AdminUser(admin): AdminUser,
    Json(body): Json<ConnectRequest>,
) -> Result<Json<ConnectResponse>, AppError> {
    let authorize_url = configured(&state)?
        .start_connect(admin.id, &body.return_to, &state.config.server.cors_origins)
        .await?;
    Ok(Json(ConnectResponse { authorize_url }))
}

/// Disconnect EasyParcel
///
/// Forgets the connected account. Shipments already booked stay booked at EasyParcel.
#[utoipa::path(
    delete,
    path = "/admin/shipping/easyparcel",
    tag = "admin-shipping",
    security(("bearer" = [])),
    responses(
        (status = 204, description = "Disconnected"),
        (status = 401, response = Unauthorized),
        (status = 403, response = Forbidden),
        (status = 409, description = "`easyparcel_not_configured`", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn disconnect_easyparcel(State(state): State<AppState>, _admin: AdminUser) -> Result<StatusCode, AppError> {
    configured(&state)?.disconnect().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// EasyParcel callback
///
/// Where EasyParcel sends the admin back to. Not for calling directly:
/// register `{server.public_url}/v1/shipping/easyparcel/callback` as the
/// redirect URI of your app in EasyParcel's Developer Hub.
#[utoipa::path(
    get,
    path = "/shipping/easyparcel/callback",
    tag = "shipping",
    params(CallbackParams),
    responses(
        (status = 303, description = "Back to `return_to`, with `?easyparcel=connected` or `?easyparcel=error`"),
        (status = 400, response = BadRequest),
        (status = 429, response = RateLimited),
    ),
)]
async fn easyparcel_callback(
    State(state): State<AppState>,
    Query(params): Query<CallbackParams>,
) -> Result<Redirect, AppError> {
    let url = configured(&state)?.finish_connect(params).await?;
    Ok(Redirect::to(&url))
}

/// EasyParcel webhook
///
/// Register `{server.public_url}/v1/shipping/easyparcel/webhook` in your app's
/// Webhook settings in EasyParcel's Developer Hub, for the shipment status,
/// AWB and tracking topics. EasyParcel doesn't sign webhooks, so this only
/// makes the shop ask EasyParcel about that shipment within a minute; nothing
/// in the body is trusted. Always answers 200. Without it, shipments are still
/// checked every half hour.
#[utoipa::path(
    post,
    path = "/shipping/easyparcel/webhook",
    tag = "shipping",
    request_body(content = Object, description = "EasyParcel's event; only `shipment_number` / `awb_number` are read"),
    responses((status = 200, description = "Noted")),
)]
async fn easyparcel_webhook(
    State(state): State<AppState>,
    body: Option<Json<serde_json::Value>>,
) -> Result<StatusCode, AppError> {
    if let (Some(ep), Some(Json(body))) = (&state.easyparcel, body) {
        ep.webhook_hint(&body).await?;
    }
    Ok(StatusCode::OK)
}

/// Couriers to choose from
///
/// The couriers EasyParcel offers from the ship-from address (to Kuala Lumpur
/// and within its own state), for choosing which ones checkout shows: put
/// their `courier_id`s in `couriers` in the shipping settings. Needs the
/// ship-from postcode and state (`origin_incomplete`) and a connected account.
#[utoipa::path(
    get,
    path = "/admin/shipping/easyparcel/couriers",
    tag = "admin-shipping",
    security(("bearer" = [])),
    responses(
        (status = 200, description = "Couriers by name", body = Vec<CourierChoice>),
        (status = 401, response = Unauthorized),
        (status = 403, response = Forbidden),
        (status = 409, description = "`easyparcel_not_configured`, `easyparcel_not_connected` or `origin_incomplete`",
            body = Problem, content_type = "application/problem+json"),
        (status = 502, description = "`easyparcel_unavailable`", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn list_easyparcel_couriers(
    State(state): State<AppState>,
    _: StaffUser,
) -> Result<Json<Vec<CourierChoice>>, AppError> {
    Ok(Json(configured(&state)?.couriers().await?))
}
