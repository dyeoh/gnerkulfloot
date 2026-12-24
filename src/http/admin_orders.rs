//! Order management for staff.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use serde::Serialize;
use utoipa_axum::{router::OpenApiRouter, routes};
use uuid::Uuid;

use crate::{
    auth::extract::StaffUser,
    catalog::storefront::Page,
    checkout::orders::{self, ListQuery, OrderSummary, OrderView},
    error::{AppError, Problem},
    http::docs::{BadRequest, Forbidden, NotFound, Unauthorized},
    payments::{self, PaymentView},
    shipping::{
        EasyParcel,
        easyparcel::booking::{BookRequest, ServiceQuote},
        parcels::{self, Added, NewParcel, ParcelPatch},
        shipments::{self, AdminShipment},
    },
    state::AppState,
};

const IDEMPOTENCY_KEY: HeaderName = HeaderName::from_static("idempotency-key");

pub fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(list_orders))
        .routes(routes!(get_order))
        .routes(routes!(cancel_order))
        .routes(routes!(mark_order_paid))
        .routes(routes!(fulfil_order))
        .routes(routes!(mark_order_ready))
        .routes(routes!(shipment_quotes))
        .routes(routes!(book_shipment))
        .routes(routes!(cancel_shipment))
        .routes(routes!(add_parcel))
        .routes(routes!(update_parcel, remove_parcel))
}

/// An order as staff see it: with its payments and any reason it needs attention.
#[derive(Serialize, utoipa::ToSchema)]
struct AdminOrder {
    #[serde(flatten)]
    order: OrderView,
    /// Set when the order needs a person, e.g. paid after its stock sold out.
    review_reason: Option<String>,
    payments: Vec<PaymentView>,
    /// Every carrier booking for it, newest first, with labels and costs.
    shipments: Vec<AdminShipment>,
}

async fn admin_order(state: &AppState, id: Uuid) -> Result<AdminOrder, AppError> {
    let mut conn = state.db.acquire().await?;
    Ok(AdminOrder {
        order: orders::load(&mut conn, id).await?,
        review_reason: orders::review_reason(&state.db, id).await?,
        payments: payments::for_order(&state.db, id).await?,
        shipments: shipments::for_order(&mut conn, id).await?,
    })
}

fn easyparcel(state: &AppState) -> Result<&Arc<EasyParcel>, AppError> {
    state.easyparcel.as_ref().ok_or_else(|| AppError::Rejected {
        status: StatusCode::CONFLICT,
        detail: "EasyParcel isn't set up: add [shipping.easyparcel] to the config".into(),
        extra: serde_json::json!({"code": "easyparcel_not_configured"})
            .as_object()
            .cloned()
            .unwrap_or_default(),
    })
}

/// List orders
///
/// All orders, newest first. Filter with `needs_review=true` for the ones a
/// person has to resolve.
#[utoipa::path(
    get,
    path = "/admin/orders",
    tag = "admin-orders",
    params(ListQuery),
    security(("bearer" = [])),
    responses(
        (status = 200, description = "A page of orders", body = Page<OrderSummary>),
        (status = 401, response = Unauthorized),
        (status = 403, response = Forbidden),
    ),
)]
async fn list_orders(
    State(state): State<AppState>,
    _: StaffUser,
    Query(q): Query<ListQuery>,
) -> Result<Json<Page<OrderSummary>>, AppError> {
    Ok(Json(orders::list(&state.db, q, None).await?))
}

/// Get an order
///
/// The order with its payments and, if it needs attention, why.
#[utoipa::path(
    get,
    path = "/admin/orders/{id}",
    operation_id = "admin_get_order",
    tag = "admin-orders",
    params(("id" = Uuid, Path, description = "Order id")),
    security(("bearer" = [])),
    responses(
        (status = 200, description = "The order", body = AdminOrder),
        (status = 401, response = Unauthorized),
        (status = 403, response = Forbidden),
        (status = 404, response = NotFound),
    ),
)]
async fn get_order(
    State(state): State<AppState>,
    _: StaffUser,
    Path(id): Path<Uuid>,
) -> Result<Json<AdminOrder>, AppError> {
    Ok(Json(admin_order(&state, id).await?))
}

/// Cancel an order
///
/// Cancels an order that hasn't been paid and puts its stock back.
#[utoipa::path(
    post,
    path = "/admin/orders/{id}/cancel",
    tag = "admin-orders",
    params(("id" = Uuid, Path, description = "Order id")),
    security(("bearer" = [])),
    responses(
        (status = 200, description = "The cancelled order", body = OrderView),
        (status = 401, response = Unauthorized),
        (status = 403, response = Forbidden),
        (status = 404, response = NotFound),
        (status = 409, description = "Only orders awaiting payment can be cancelled",
            body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn cancel_order(
    State(state): State<AppState>,
    StaffUser(user): StaffUser,
    Path(id): Path<Uuid>,
) -> Result<Json<OrderView>, AppError> {
    let order = orders::cancel(&state.db, id).await?;
    tracing::info!(order_id = %id, by = %user.id, "order cancelled");
    Ok(Json(order))
}

/// Mark an order paid
///
/// For payments taken outside the shop (cash, bank transfer). Online payments
/// are confirmed by the provider and never need this. An expired or cancelled
/// order tries to hold its stock again; if that stock has sold out, this
/// answers 409 `stock_sold_out` and the order is left as it was: restock the
/// items and try again, or cancel and refund.
#[utoipa::path(
    post,
    path = "/admin/orders/{id}/mark-paid",
    tag = "admin-orders",
    params(("id" = Uuid, Path, description = "Order id")),
    security(("bearer" = [])),
    responses(
        (status = 200, description = "The order, now paid", body = AdminOrder),
        (status = 401, response = Unauthorized),
        (status = 403, response = Forbidden),
        (status = 404, response = NotFound),
        (status = 409, description = "`order_not_payable`: it's already paid. \
            `stock_sold_out`: it lapsed and its stock has sold out since; nothing changed",
            body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn mark_order_paid(
    State(state): State<AppState>,
    StaffUser(user): StaffUser,
    Path(id): Path<Uuid>,
) -> Result<Json<AdminOrder>, AppError> {
    payments::mark_paid_manually(&state.db, id).await?;
    tracing::info!(order_id = %id, by = %user.id, "order marked paid by staff");
    Ok(Json(admin_order(&state, id).await?))
}

/// Mark an order sent
///
/// Records that a paid order has been packed and sent to the customer.
#[utoipa::path(
    post,
    path = "/admin/orders/{id}/fulfil",
    tag = "admin-orders",
    params(("id" = Uuid, Path, description = "Order id")),
    security(("bearer" = [])),
    responses(
        (status = 200, description = "The sent order", body = OrderView),
        (status = 401, response = Unauthorized),
        (status = 403, response = Forbidden),
        (status = 404, response = NotFound),
        (status = 409, description = "Only paid orders can be marked sent",
            body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn fulfil_order(
    State(state): State<AppState>,
    StaffUser(user): StaffUser,
    Path(id): Path<Uuid>,
) -> Result<Json<OrderView>, AppError> {
    let order = orders::fulfil(&state.db, id).await?;
    tracing::info!(order_id = %id, by = %user.id, "order marked sent");
    Ok(Json(order))
}

/// Mark a pickup order ready
///
/// For a paid order the customer picks up: it's packed and waiting. The
/// customer is emailed where and when to collect it (once, however many times
/// this is called). Mark it collected afterwards with `POST …/fulfil`.
#[utoipa::path(
    post,
    path = "/admin/orders/{id}/ready",
    tag = "admin-orders",
    params(("id" = Uuid, Path, description = "Order id")),
    security(("bearer" = [])),
    responses(
        (status = 200, description = "The order, now ready_for_pickup", body = AdminOrder),
        (status = 401, response = Unauthorized),
        (status = 403, response = Forbidden),
        (status = 404, response = NotFound),
        (status = 409, description = "It isn't a paid pickup order",
            body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn mark_order_ready(
    State(state): State<AppState>,
    StaffUser(user): StaffUser,
    Path(id): Path<Uuid>,
) -> Result<Json<AdminOrder>, AppError> {
    orders::mark_ready(&state.db, id).await?;
    tracing::info!(order_id = %id, by = %user.id, "order marked ready to collect");
    Ok(Json(admin_order(&state, id).await?))
}

/// Courier services for an order
///
/// The EasyParcel services the shipping settings allow for this order's
/// address and weight, cheapest first, at what booking would charge the
/// wallet. `chosen_at_checkout` marks the shopper's pick.
#[utoipa::path(
    get,
    path = "/admin/orders/{id}/shipment/quotes",
    tag = "admin-orders",
    params(("id" = Uuid, Path, description = "Order id")),
    security(("bearer" = [])),
    responses(
        (status = 200, description = "Services, cheapest first; empty when EasyParcel can't ship there", body = Vec<ServiceQuote>),
        (status = 401, response = Unauthorized),
        (status = 403, response = Forbidden),
        (status = 404, response = NotFound),
        (status = 409, description = "`easyparcel_not_configured` or `easyparcel_not_connected`",
            body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn shipment_quotes(
    State(state): State<AppState>,
    _: StaffUser,
    Path(id): Path<Uuid>,
) -> Result<Json<Vec<ServiceQuote>>, AppError> {
    Ok(Json(easyparcel(&state)?.quotes_for_order(id).await?))
}

/// Book a shipment
///
/// Books the parcel for a paid order with EasyParcel, **charging the shop's
/// EasyParcel wallet**, and marks the order sent. The answer has the label
/// (`shipments[0].label_url`) and tracking number; the shopper is emailed the
/// tracking. An order has at most one live shipment, so a repeat (or a second
/// person booking at once) gets `already_booked` instead of a second charge.
/// Send an `Idempotency-Key` to retry safely after a timeout.
///
/// Errors (`code`): `not_paid`, `already_booked`, `not_shippable` (a pickup order), `service_required`,
/// `origin_incomplete`, `invalid_collection_date`, `insufficient_balance`,
/// `easyparcel_rejected` (EasyParcel's reason in `detail`),
/// `booking_unconfirmed` (EasyParcel's answer was lost; it's being checked, don't
/// book elsewhere), `easyparcel_not_configured`, `easyparcel_not_connected`.
#[utoipa::path(
    post,
    path = "/admin/orders/{id}/shipment",
    tag = "admin-orders",
    params(("id" = Uuid, Path, description = "Order id"),
        ("Idempotency-Key" = Option<String>, Header, description = "Unique per booking attempt; a repeat does nothing")),
    request_body = BookRequest,
    security(("bearer" = [])),
    responses(
        (status = 201, description = "Booked: the order with its shipment", body = AdminOrder),
        (status = 400, description = "`service_required` or `invalid_collection_date`",
            body = Problem, content_type = "application/problem+json"),
        (status = 401, response = Unauthorized),
        (status = 403, response = Forbidden),
        (status = 404, response = NotFound),
        (status = 409, description = "`not_paid`, `already_booked`, `not_shippable`, `origin_incomplete`, `insufficient_balance`, `easyparcel_not_configured` or `easyparcel_not_connected`",
            body = Problem, content_type = "application/problem+json"),
        (status = 502, description = "`easyparcel_rejected`, `easyparcel_unavailable` or `booking_unconfirmed`",
            body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn book_shipment(
    State(state): State<AppState>,
    StaffUser(user): StaffUser,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<BookRequest>,
) -> Result<(StatusCode, Json<AdminOrder>), AppError> {
    let key = headers
        .get(&IDEMPOTENCY_KEY)
        .map(|v| v.to_str())
        .transpose()
        .map_err(|_| AppError::BadRequest("Idempotency-Key must be ASCII".into()))?;
    easyparcel(&state)?.book(id, body, key, user.id).await?;
    tracing::info!(order_id = %id, by = %user.id, "shipment booked by staff");
    Ok((StatusCode::CREATED, Json(admin_order(&state, id).await?)))
}

/// Cancel a shipment
///
/// Cancels the order's booked EasyParcel shipment. EasyParcel refunds the
/// wallet, and the order goes back to paid, ready to book again. EasyParcel
/// refuses (`easyparcel_rejected`) once the courier has the parcel, or more
/// than 7 days after the collection date.
#[utoipa::path(
    post,
    path = "/admin/orders/{id}/shipment/cancel",
    tag = "admin-orders",
    params(("id" = Uuid, Path, description = "Order id")),
    security(("bearer" = [])),
    responses(
        (status = 200, description = "Cancelled: the order, paid again", body = AdminOrder),
        (status = 401, response = Unauthorized),
        (status = 403, response = Forbidden),
        (status = 404, response = NotFound),
        (status = 409, description = "`no_shipment`, `easyparcel_not_configured` or `easyparcel_not_connected`",
            body = Problem, content_type = "application/problem+json"),
        (status = 502, description = "`easyparcel_rejected` or `easyparcel_unavailable`",
            body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn cancel_shipment(
    State(state): State<AppState>,
    StaffUser(user): StaffUser,
    Path(id): Path<Uuid>,
) -> Result<Json<AdminOrder>, AppError> {
    easyparcel(&state)?.cancel(id).await?;
    tracing::info!(order_id = %id, by = %user.id, "shipment cancelled by staff");
    Ok(Json(admin_order(&state, id).await?))
}

/// Add a parcel
///
/// For when an order goes in more parcels than checkout planned. Only before
/// it's sent.
///
/// Send an `Idempotency-Key` header (e.g. a UUID made when staff press
/// "Add parcel") so a retry after a network error can't add the parcel twice.
/// A repeat adds nothing and answers with the order as it is now, with
/// `Idempotent-Replayed: true`. Without the header, every request adds a
/// parcel.
#[utoipa::path(
    post,
    path = "/admin/orders/{id}/parcels",
    tag = "admin-orders",
    params(("id" = Uuid, Path, description = "Order id"),
        ("Idempotency-Key" = Option<String>, Header,
            description = "Unique per parcel added; a repeat adds nothing")),
    request_body = NewParcel,
    security(("bearer" = [])),
    responses(
        (status = 201, description = "The order with the parcel added (or already added, for a repeat)",
            body = AdminOrder,
            headers(("Idempotent-Replayed" = String, description = "`true` when this is a repeat"))),
        (status = 400, response = BadRequest),
        (status = 401, response = Unauthorized),
        (status = 403, response = Forbidden),
        (status = 404, response = NotFound),
        (status = 409, description = "The order's already sent",
            body = Problem, content_type = "application/problem+json"),
        (status = 422, description = "`idempotency_key_reused` (the key was used for a different parcel or order)",
            body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn add_parcel(
    State(state): State<AppState>,
    StaffUser(user): StaffUser,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<NewParcel>,
) -> Result<Response, AppError> {
    let key = headers
        .get(&IDEMPOTENCY_KEY)
        .map(|v| v.to_str())
        .transpose()
        .map_err(|_| AppError::BadRequest("Idempotency-Key must be ASCII".into()))?;
    Ok(match parcels::add(&state.db, id, body, key).await? {
        Added::Created(parcel_id) => {
            tracing::info!(order_id = %id, parcel_id = %parcel_id, by = %user.id, "parcel added by staff");
            (StatusCode::CREATED, Json(admin_order(&state, id).await?)).into_response()
        }
        // The order as it is now, not as it was: staff act on what they see.
        Added::Replayed(_) => (
            StatusCode::CREATED,
            [(
                HeaderName::from_static("idempotent-replayed"),
                HeaderValue::from_static("true"),
            )],
            Json(admin_order(&state, id).await?),
        )
            .into_response(),
    })
}

/// Change a parcel
///
/// Its size, weight, contents or what it's packed in, as it really is on the
/// day. Only while it isn't booked.
#[utoipa::path(
    patch,
    path = "/admin/orders/{id}/parcels/{parcel_id}",
    tag = "admin-orders",
    params(("id" = Uuid, Path, description = "Order id"), ("parcel_id" = Uuid, Path, description = "Parcel id")),
    request_body = ParcelPatch,
    security(("bearer" = [])),
    responses(
        (status = 200, description = "The order with the parcel changed", body = AdminOrder),
        (status = 400, response = BadRequest),
        (status = 401, response = Unauthorized),
        (status = 403, response = Forbidden),
        (status = 404, response = NotFound),
        (status = 409, description = "The parcel's booked, or the order's sent",
            body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn update_parcel(
    State(state): State<AppState>,
    StaffUser(user): StaffUser,
    Path((id, parcel_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<ParcelPatch>,
) -> Result<Json<AdminOrder>, AppError> {
    parcels::update(&state.db, id, parcel_id, body).await?;
    tracing::info!(order_id = %id, parcel_id = %parcel_id, by = %user.id, "parcel changed by staff");
    Ok(Json(admin_order(&state, id).await?))
}

/// Remove a parcel
///
/// For when an order goes in fewer parcels than checkout planned. Only for a
/// parcel that's never been booked.
#[utoipa::path(
    delete,
    path = "/admin/orders/{id}/parcels/{parcel_id}",
    tag = "admin-orders",
    params(("id" = Uuid, Path, description = "Order id"), ("parcel_id" = Uuid, Path, description = "Parcel id")),
    security(("bearer" = [])),
    responses(
        (status = 200, description = "The order without the parcel", body = AdminOrder),
        (status = 401, response = Unauthorized),
        (status = 403, response = Forbidden),
        (status = 404, response = NotFound),
        (status = 409, description = "The parcel's been booked, or the order's sent",
            body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn remove_parcel(
    State(state): State<AppState>,
    StaffUser(user): StaffUser,
    Path((id, parcel_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<AdminOrder>, AppError> {
    parcels::remove(&state.db, id, parcel_id).await?;
    tracing::info!(order_id = %id, parcel_id = %parcel_id, by = %user.id, "parcel removed by staff");
    Ok(Json(admin_order(&state, id).await?))
}
