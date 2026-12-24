//! Placing, viewing, cancelling and expiring orders.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use iso_currency::Currency;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{FromRow, PgConnection, PgPool, Postgres, QueryBuilder};
use subtle::ConstantTimeEq;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::{
    Address, CheckoutError, Pricing, inventory,
    quote::{self, LineInput, QuoteRequest},
};
use crate::{
    auth::{Role, User, session::random_bytes, users},
    catalog::storefront::{Page, paging},
    jobs::{self, Job},
    mail::OrderEmail,
    money::Money,
    shipping::{
        ShippingOption,
        parcels::{self, OrderParcel},
        pickup,
        shipments::ShipmentView,
    },
};

const IDEMPOTENCY_SCOPE: &str = "orders";
/// Expired orders are released in batches so one sweep never holds locks for long.
const EXPIRE_BATCH: i64 = 100;

/// Where an order is in its life. Stored as text in `orders.status` and sent
/// in JSON with these `snake_case` names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, sqlx::Type, utoipa::ToSchema)]
#[sqlx(type_name = "text", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum OrderStatus {
    /// Placed and holding stock until paid or `expires_at`.
    PendingPayment,
    /// Paid, by the payment provider's confirmation or by staff; waiting to be
    /// sent or collected.
    Paid,
    /// A pickup order the shop has ready; the customer's been told to come.
    ReadyForPickup,
    /// Sent to the customer, or collected for a pickup order.
    Fulfilled,
    /// Cancelled before payment; its stock went back on sale.
    Cancelled,
    /// Not paid in time; its stock went back on sale.
    Expired,
}

impl OrderStatus {
    /// The status as it's stored and sent in JSON, e.g. `"pending_payment"`,
    /// for messages that name it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PendingPayment => "pending_payment",
            Self::Paid => "paid",
            Self::ReadyForPickup => "ready_for_pickup",
            Self::Fulfilled => "fulfilled",
            Self::Cancelled => "cancelled",
            Self::Expired => "expired",
        }
    }
}

/// What a client sends to place an order. Serialized as-is to fingerprint
/// the request for idempotency, so field order matters only to that hash.
#[derive(Clone, Debug, Serialize, Deserialize, utoipa::ToSchema)]
pub struct NewOrder {
    /// ISO 4217 code; defaults to the shop's currency.
    #[schema(value_type = Option<String>, example = "MYR")]
    pub currency: Option<Currency>,
    /// Where order emails go. Required; stored lower-cased.
    pub email: String,
    /// What to buy. Prices are worked out on the server; none are sent.
    pub lines: Vec<LineInput>,
    /// Where to deliver. For pickup (`pickup:shop`) only `name` and `phone`
    /// are needed.
    pub shipping_address: Address,
    /// An option `id` from a quote for this basket and address. Left out, the
    /// cheapest delivery is used, or pickup when that's all there is.
    pub shipping_option_id: Option<String>,
    /// Optional note for the shop, up to 1000 characters.
    #[serde(default)]
    pub notes: String,
}

/// An order as its customer (or staff) sees it, with the prices, shipping
/// and tax fixed when it was placed.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct OrderView {
    /// Use with `GET /v1/orders/{id}`, sending the `X-Order-Token` as a guest.
    pub id: Uuid,
    /// A short, increasing number to show customers and staff ("#1042").
    pub number: i64,
    /// Where the order is now; see `expires_at`, `paid_at` and the other times.
    pub status: OrderStatus,
    /// Where order emails go.
    pub email: String,
    /// ISO 4217 code every amount on the order is in.
    #[schema(value_type = String)]
    pub currency: Currency,
    /// What was bought, at the prices charged.
    pub lines: Vec<OrderLineView>,
    /// The lines added up, before shipping (and tax added on top).
    pub subtotal: Money,
    /// The shipping option chosen at checkout, with its price.
    pub shipping: ShippingOption,
    /// The tax rate applied and the tax the order carries.
    pub tax: OrderTax,
    /// What the customer pays.
    pub total: Money,
    /// As entered, trimmed.
    pub shipping_address: Address,
    /// The customer's note to the shop; may be empty.
    pub notes: String,
    /// How it was paid: a payment adapter id, or `manual` when staff marked it.
    pub paid_via: Option<String>,
    /// While `pending_payment`: when the order lapses and its stock is released
    /// if still unpaid.
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
    /// When payment was confirmed; `null` until then.
    #[serde(with = "time::serde::rfc3339::option")]
    pub paid_at: Option<OffsetDateTime>,
    /// When it was cancelled; `null` unless it was.
    #[serde(with = "time::serde::rfc3339::option")]
    pub cancelled_at: Option<OffsetDateTime>,
    /// When staff said a pickup order was ready to collect.
    #[serde(with = "time::serde::rfc3339::option")]
    pub ready_at: Option<OffsetDateTime>,
    /// When staff marked it sent (or, for pickup, collected).
    #[serde(with = "time::serde::rfc3339::option")]
    pub fulfilled_at: Option<OffsetDateTime>,
    /// When it was placed.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// The first parcel booked with a carrier, once there is one: courier and
    /// tracking. Every parcel's are in `parcels`.
    pub shipment: Option<ShipmentView>,
    /// What it's sent in, as chosen at checkout, each with its courier and
    /// tracking once booked. Empty for pickup.
    pub parcels: Vec<OrderParcel>,
}

/// One line of an order. Names, codes and prices are copied when the order
/// is placed, so later catalog edits don't change it.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct OrderLineView {
    /// The SKU bought.
    pub sku_id: Uuid,
    /// Its product.
    pub product_id: Uuid,
    /// The product's name when the order was placed.
    pub product_name: String,
    /// The SKU's code when the order was placed.
    pub sku_code: String,
    /// The variant's name when the order was placed; may be empty.
    pub sku_name: String,
    /// How many were bought.
    pub quantity: i32,
    /// Price of one, as charged.
    pub unit_price: Money,
    /// `unit_price` × `quantity`.
    pub subtotal: Money,
    /// Tax on this line; already in `subtotal` when prices include tax.
    pub tax: Money,
}

/// The tax applied to an order, fixed when it was placed.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct OrderTax {
    /// Label to show, e.g. "SST".
    pub name: String,
    /// Hundredths of a percent: 6% is 600.
    pub rate_bp: i32,
    /// Whether the prices already include `amount` (so it isn't added on top).
    pub prices_include_tax: bool,
    /// Tax on the lines plus, where the rule says so, on shipping.
    pub amount: Money,
}

/// The response to placing an order. `access_token` lets a guest view the
/// order later; it is only ever shown here.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PlacedOrder {
    /// The order as placed.
    pub order: OrderView,
    /// The guest's key to this order: send it as `X-Order-Token` to view or pay
    /// for it. Keep it; it can't be fetched again.
    pub access_token: String,
}

/// Whether a placed-order response is new or a replay of an earlier request
/// with the same Idempotency-Key.
pub enum Placement {
    /// A new order; the value is the response body to send.
    Created(Value),
    /// The response stored for the earlier request with this key, to send again.
    Replayed(Value),
}

fn hash_token(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

fn validate_idempotency_key(key: &str) -> Result<(), CheckoutError> {
    if key.is_empty() || key.len() > 255 || !key.is_ascii() {
        return Err(CheckoutError::InvalidInput(
            "Idempotency-Key must be 1–255 ASCII characters".into(),
        ));
    }
    Ok(())
}

/// Places an order: prices it, holds its stock and records it, all in one
/// transaction.
///
/// With an `idempotency_key`, a repeat of the same request returns the
/// original response instead of placing a second order, even when both
/// arrive at once: the second waits on the first's key row, then replays it.
///
/// # Errors
/// `OutOfStock` / `Unavailable` for a problem line, `ShippingUnavailable` when
/// nothing ships to the address, `IdempotencyMismatch` when a key is reused
/// for a different request.
#[expect(
    clippy::too_many_lines,
    reason = "one use case, one transaction: its steps share it and read best in order"
)]
pub async fn place(
    db: &PgPool,
    pricing: &Pricing<'_>,
    req: NewOrder,
    customer_id: Option<Uuid>,
    idempotency_key: Option<&str>,
    client: Option<&[u8]>,
) -> Result<Placement, CheckoutError> {
    if let Some(key) = idempotency_key {
        validate_idempotency_key(key)?;
    }
    let request_hash = Sha256::digest(crate::db::json_bytes(&req)?).to_vec();

    // Fast path for retries: replay before re-pricing, so a retry still gets
    // its original order even if, say, a product was archived since.
    if let Some(key) = idempotency_key
        && let Some(replay) = find_replay(&mut *db.acquire().await?, key, &request_hash).await?
    {
        return Ok(Placement::Replayed(replay));
    }

    let email = users::normalize_email(&req.email).map_err(|e| CheckoutError::InvalidInput(e.to_string()))?;
    // A shopper collecting the order only gives a name and phone.
    let picking_up = req.shipping_option_id.as_deref() == Some(pickup::OPTION_ID);
    let address = if picking_up {
        req.shipping_address.normalized_for_pickup()?
    } else {
        req.shipping_address.normalized()?
    };
    let notes = req.notes.trim().to_owned();
    if notes.chars().count() > 1000 {
        return Err(CheckoutError::InvalidInput(
            "notes are limited to 1000 characters".into(),
        ));
    }

    let quote = quote::quote(
        db,
        pricing,
        QuoteRequest {
            currency: req.currency,
            lines: req.lines.clone(),
            destination: (!picking_up).then(|| address.destination()),
            shipping_option_id: req.shipping_option_id.clone(),
        },
    )
    .await?;
    let mut shipping = quote.shipping.clone().ok_or(CheckoutError::ShippingUnavailable)?;
    // Kept as rows of their own, so staff can book and change them one by one.
    let chosen_parcels = std::mem::take(&mut shipping.parcels);

    let mut tx = db.begin().await?;

    if let Some(key) = idempotency_key {
        // If another request with this key is in flight, this insert waits for
        // it to finish, then finds its committed row and replays it.
        let claimed = sqlx::query_scalar!(
            "INSERT INTO idempotency_keys (scope, key, request_hash, response_body)
             VALUES ($1, $2, $3, 'null') ON CONFLICT DO NOTHING RETURNING key",
            IDEMPOTENCY_SCOPE,
            key,
            request_hash,
        )
        .fetch_optional(&mut *tx)
        .await?;
        if claimed.is_none() {
            let replay = find_replay(&mut tx, key, &request_hash).await?;
            return Ok(Placement::Replayed(replay.ok_or(CheckoutError::IdempotencyMismatch)?));
        }
    }

    if let Some(client) = client {
        // One order per client at a time, so two placed at once can't both
        // slip in under the limit.
        let key = client
            .get(..8)
            .and_then(|b| b.try_into().ok())
            .map_or(0, i64::from_be_bytes);
        sqlx::query!("SELECT pg_advisory_xact_lock($1)", key)
            .execute(&mut *tx)
            .await?;
        let unpaid = sqlx::query_scalar!(
            r#"SELECT count(*) AS "n!" FROM orders WHERE client_hash = $1 AND status = 'pending_payment'"#,
            client
        )
        .fetch_one(&mut *tx)
        .await?;
        let max = pricing.checkout.max_unpaid_per_client;
        if unpaid >= max {
            return Err(CheckoutError::TooManyUnpaid { max });
        }
    }

    let lines: Vec<LineInput> = quote
        .lines
        .iter()
        .map(|l| LineInput {
            sku_id: l.sku_id,
            quantity: l.quantity,
        })
        .collect();
    inventory::hold(&mut tx, &lines).await?;

    let access_token = format!("ord_{}", URL_SAFE_NO_PAD.encode(random_bytes::<24>()));
    let id = Uuid::now_v7();
    let expires_at = OffsetDateTime::now_utc() + Duration::minutes(pricing.checkout.payment_window_minutes);
    let shipping_amount = shipping.price.amount;

    sqlx::query!(
        "INSERT INTO orders (id, status, email, customer_id, currency, subtotal_amount, shipping_amount,
                             tax_amount, total_amount, prices_include_tax, tax_name, tax_rate_bp,
                             shipping_option, shipping_address, notes, access_token_hash, expires_at, client_hash)
         VALUES ($1, 'pending_payment', $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)",
        id,
        email,
        customer_id,
        quote.currency.code(),
        quote.subtotal.amount,
        shipping_amount,
        quote.tax.amount.amount,
        quote.total.amount,
        quote.tax.prices_include_tax,
        quote.tax.name,
        quote.tax.rate_bp,
        crate::db::json(&shipping)?,
        crate::db::json(&address)?,
        notes,
        hash_token(&access_token),
        expires_at,
        client,
    )
    .execute(&mut *tx)
    .await?;

    for (position, l) in quote.lines.iter().enumerate() {
        sqlx::query!(
            "INSERT INTO order_lines (id, order_id, sku_id, product_id, product_name, sku_code, sku_name,
                                      quantity, unit_amount, subtotal_amount, tax_amount, position)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
            Uuid::now_v7(),
            id,
            l.sku_id,
            l.product_id,
            l.product_name,
            l.sku_code,
            l.sku_name,
            l.quantity,
            l.unit_price.amount,
            l.subtotal.amount,
            l.tax.amount,
            i32::try_from(position).unwrap_or(i32::MAX),
        )
        .execute(&mut *tx)
        .await?;
    }
    parcels::save(&mut tx, id, &chosen_parcels).await?;

    // Queued in this transaction: sent only if the order commits, and not lost
    // if the server stops right after.
    jobs::enqueue(
        &mut tx,
        &Job::OrderEmail {
            order_id: id,
            email: OrderEmail::Placed,
        },
    )
    .await?;

    let order = load(&mut tx, id).await?;
    let body = crate::db::json(&PlacedOrder { order, access_token })?;
    if let Some(key) = idempotency_key {
        sqlx::query!(
            "UPDATE idempotency_keys SET response_body = $3 WHERE scope = $1 AND key = $2",
            IDEMPOTENCY_SCOPE,
            key,
            body
        )
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    tracing::info!(order_id = %id, total = %quote.total, "order placed");
    Ok(Placement::Created(body))
}

/// The stored response for a completed request with this key, if any.
///
/// # Errors
/// `IdempotencyMismatch` if the key was used for a different request.
async fn find_replay(conn: &mut PgConnection, key: &str, request_hash: &[u8]) -> Result<Option<Value>, CheckoutError> {
    let prior = sqlx::query!(
        "SELECT request_hash, response_body FROM idempotency_keys WHERE scope = $1 AND key = $2",
        IDEMPOTENCY_SCOPE,
        key
    )
    .fetch_optional(conn)
    .await?;
    match prior {
        None => Ok(None),
        Some(p) if p.request_hash != request_hash => Err(CheckoutError::IdempotencyMismatch),
        Some(p) => Ok(Some(p.response_body)),
    }
}

/// Loads an order with its lines.
/// For code that already knows the caller may see it: no access check here
/// (see [`view`]).
///
/// # Errors
/// `NotFound` for an unknown id; `InvalidState` if a stored currency,
/// shipping option or address can't be read back; database errors.
pub async fn load(conn: &mut PgConnection, id: Uuid) -> Result<OrderView, CheckoutError> {
    let o = sqlx::query!(
        r#"SELECT id, number, status AS "status: OrderStatus", email, currency, subtotal_amount, shipping_amount,
                  tax_amount, total_amount, prices_include_tax, tax_name, tax_rate_bp, shipping_option,
                  shipping_address, notes, paid_via, expires_at, paid_at, cancelled_at, ready_at, fulfilled_at, created_at
           FROM orders WHERE id = $1"#,
        id
    )
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(CheckoutError::NotFound)?;
    let currency = Currency::from_code(&o.currency)
        .ok_or_else(|| CheckoutError::InvalidState(format!("order has unknown currency {}", o.currency)))?;
    let m = |amount| Money::new(amount, currency);

    let lines = sqlx::query!(
        "SELECT sku_id, product_id, product_name, sku_code, sku_name, quantity, unit_amount, subtotal_amount, tax_amount
         FROM order_lines WHERE order_id = $1 ORDER BY position",
        id
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|l| OrderLineView {
        sku_id: l.sku_id,
        product_id: l.product_id,
        product_name: l.product_name,
        sku_code: l.sku_code,
        sku_name: l.sku_name,
        quantity: l.quantity,
        unit_price: m(l.unit_amount),
        subtotal: m(l.subtotal_amount),
        tax: m(l.tax_amount),
    })
    .collect();

    let parcels = parcels::for_order(&mut *conn, id).await?;
    let shipment = parcels.iter().find_map(|p| p.shipment.clone());
    let corrupt = |what: &str| CheckoutError::InvalidState(format!("order {id} has an unreadable {what}"));
    Ok(OrderView {
        id: o.id,
        number: o.number,
        status: o.status,
        email: o.email,
        currency,
        lines,
        subtotal: m(o.subtotal_amount),
        shipping: serde_json::from_value(o.shipping_option).map_err(|_| corrupt("shipping option"))?,
        tax: OrderTax {
            name: o.tax_name,
            rate_bp: o.tax_rate_bp,
            prices_include_tax: o.prices_include_tax,
            amount: m(o.tax_amount),
        },
        total: m(o.total_amount),
        shipping_address: serde_json::from_value(o.shipping_address).map_err(|_| corrupt("address"))?,
        notes: o.notes,
        paid_via: o.paid_via,
        expires_at: o.expires_at,
        paid_at: o.paid_at,
        cancelled_at: o.cancelled_at,
        ready_at: o.ready_at,
        fulfilled_at: o.fulfilled_at,
        created_at: o.created_at,
        shipment,
        parcels,
    })
}

/// Why staff need to look at this order, if they do.
/// `None` when nothing needs a person, or the order doesn't exist.
///
/// # Errors
/// The database error if it can't be read.
pub async fn review_reason(db: &PgPool, id: Uuid) -> Result<Option<String>, sqlx::Error> {
    Ok(
        sqlx::query_scalar!("SELECT review_reason FROM orders WHERE id = $1", id)
            .fetch_optional(db)
            .await?
            .flatten(),
    )
}

/// Loads an order for someone who presented an access token and/or is logged in.
/// Anyone not allowed to see it gets `NotFound`, so order ids can't be probed.
/// Staff and admins see every order; a customer sees their own; anyone with
/// the order's access token sees that one.
///
/// # Errors
/// `NotFound` as above; otherwise as [`load`].
pub async fn view(db: &PgPool, id: Uuid, token: Option<&str>, user: Option<&User>) -> Result<OrderView, CheckoutError> {
    let access = sqlx::query!("SELECT customer_id, access_token_hash FROM orders WHERE id = $1", id)
        .fetch_optional(db)
        .await?
        .ok_or(CheckoutError::NotFound)?;
    let token_ok = token.is_some_and(|t| bool::from(hash_token(t).ct_eq(&access.access_token_hash)));
    let user_ok = user.is_some_and(|u| matches!(u.role, Role::Admin | Role::Staff) || access.customer_id == Some(u.id));
    if !(token_ok || user_ok) {
        return Err(CheckoutError::NotFound);
    }
    load(&mut *db.acquire().await?, id).await
}

/// Cancels an unpaid order and puts its stock back.
///
/// # Errors
/// `InvalidState` if the order is no longer awaiting payment.
pub async fn cancel(db: &PgPool, id: Uuid) -> Result<OrderView, CheckoutError> {
    let mut tx = db.begin().await?;
    let status = sqlx::query_scalar!(
        r#"SELECT status AS "status: OrderStatus" FROM orders WHERE id = $1 FOR UPDATE"#,
        id
    )
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(CheckoutError::NotFound)?;
    if status != OrderStatus::PendingPayment {
        return Err(CheckoutError::InvalidState(format!(
            "only orders awaiting payment can be cancelled; this one is {}",
            status.as_str()
        )));
    }
    inventory::release(&mut tx, &[id]).await?;
    sqlx::query!(
        "UPDATE orders SET status = 'cancelled', cancelled_at = now(), updated_at = now() WHERE id = $1",
        id
    )
    .execute(&mut *tx)
    .await?;
    let order = load(&mut tx, id).await?;
    tx.commit().await?;
    Ok(order)
}

/// Marks a paid order as sent to the customer, or a pickup order as collected.
///
/// # Errors
/// `InvalidState` if the order isn't paid or ready to collect (or was already sent).
pub async fn fulfil(db: &PgPool, id: Uuid) -> Result<OrderView, CheckoutError> {
    let mut tx = db.begin().await?;
    let status = sqlx::query_scalar!(
        r#"SELECT status AS "status: OrderStatus" FROM orders WHERE id = $1 FOR UPDATE"#,
        id
    )
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(CheckoutError::NotFound)?;
    if !matches!(status, OrderStatus::Paid | OrderStatus::ReadyForPickup) {
        return Err(CheckoutError::InvalidState(format!(
            "only paid orders can be marked sent; this one is {}",
            status.as_str()
        )));
    }
    sqlx::query!(
        "UPDATE orders SET status = 'fulfilled', fulfilled_at = now(), updated_at = now() WHERE id = $1",
        id
    )
    .execute(&mut *tx)
    .await?;
    let order = load(&mut tx, id).await?;
    tx.commit().await?;
    Ok(order)
}

/// Marks a paid pickup order ready to collect, and emails the customer.
///
/// # Errors
/// `InvalidState` unless it's a paid pickup order.
pub async fn mark_ready(db: &PgPool, id: Uuid) -> Result<OrderView, CheckoutError> {
    let mut tx = db.begin().await?;
    let row = sqlx::query!(
        r#"SELECT status AS "status: OrderStatus", shipping_option->>'adapter' AS adapter FROM orders WHERE id = $1 FOR UPDATE"#,
        id
    )
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(CheckoutError::NotFound)?;
    if row.adapter.as_deref() != Some("pickup") {
        return Err(CheckoutError::InvalidState(
            "only pickup orders can be ready to collect; mark a delivery sent instead".into(),
        ));
    }
    if row.status != OrderStatus::Paid {
        return Err(CheckoutError::InvalidState(format!(
            "only paid orders can be ready to collect; this one is {}",
            row.status.as_str()
        )));
    }
    sqlx::query!(
        "UPDATE orders SET status = 'ready_for_pickup', ready_at = now(), updated_at = now() WHERE id = $1",
        id
    )
    .execute(&mut *tx)
    .await?;
    // Deduplicated per order, so the customer is told once.
    jobs::enqueue(
        &mut tx,
        &Job::OrderEmail {
            order_id: id,
            email: OrderEmail::ReadyForPickup,
        },
    )
    .await?;
    let order = load(&mut tx, id).await?;
    tx.commit().await?;
    Ok(order)
}

/// Expires unpaid orders past their payment window and puts their stock back.
/// Safe to run on every instance at once: each order is claimed by exactly one
/// sweep (`SKIP LOCKED`). Returns how many orders were expired.
/// # Errors
/// The database error if a batch can't be expired; batches already done
/// stay done.
pub async fn expire_due(db: &PgPool) -> Result<u64, sqlx::Error> {
    let mut total = 0;
    loop {
        let mut tx = db.begin().await?;
        let ids = sqlx::query_scalar!(
            "SELECT id FROM orders WHERE status = 'pending_payment' AND expires_at <= now()
             ORDER BY expires_at LIMIT $1 FOR UPDATE SKIP LOCKED",
            EXPIRE_BATCH
        )
        .fetch_all(&mut *tx)
        .await?;
        if ids.is_empty() {
            return Ok(total);
        }
        inventory::release(&mut tx, &ids).await?;
        sqlx::query!(
            "UPDATE orders SET status = 'expired', updated_at = now() WHERE id = ANY($1)",
            &ids
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        total += ids.len() as u64;
        if i64::try_from(ids.len()).unwrap_or(i64::MAX) < EXPIRE_BATCH {
            return Ok(total);
        }
    }
}

/// One row in an order list.
#[derive(Debug, Serialize, FromRow)]
pub struct OrderSummaryRow {
    /// The order's id.
    pub id: Uuid,
    /// The number shown to customers and staff.
    pub number: i64,
    /// Where the order is now.
    pub status: OrderStatus,
    /// The customer's email.
    pub email: String,
    /// ISO 4217 code, as stored.
    pub currency: String,
    /// Minor units of `currency`.
    pub total_amount: i64,
    /// Units across all lines.
    pub item_count: i64,
    /// When it was placed.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// One order in a list: enough for a row in an order table.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct OrderSummary {
    /// Fetch the whole order with this.
    pub id: Uuid,
    /// The number shown to customers and staff.
    pub number: i64,
    /// Where the order is now.
    pub status: OrderStatus,
    /// The customer's email.
    pub email: String,
    /// What the customer pays; `null` only if the stored currency is no longer
    /// known.
    pub total: Option<Money>,
    /// Units across all lines.
    pub item_count: i64,
    /// When it was placed, RFC 3339.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

impl From<OrderSummaryRow> for OrderSummary {
    fn from(r: OrderSummaryRow) -> Self {
        Self {
            total: Currency::from_code(r.currency.trim()).map(|c| Money::new(r.total_amount, c)),
            id: r.id,
            number: r.number,
            status: r.status,
            email: r.email,
            item_count: r.item_count,
            created_at: r.created_at,
        }
    }
}

/// Filters and paging for order lists.
#[derive(Deserialize, Default, utoipa::IntoParams)]
pub struct ListQuery {
    /// Only orders with this status.
    #[param(inline)]
    pub status: Option<OrderStatus>,
    /// Matches an order number exactly, or part of an email address.
    pub q: Option<String>,
    /// Only orders a person needs to look at (e.g. paid after their stock sold out).
    #[serde(default)]
    pub needs_review: bool,
    /// 1-based page number.
    #[param(minimum = 1, default = 1)]
    pub page: Option<u32>,
    /// Orders per page, 1–100.
    #[param(minimum = 1, maximum = 100, default = 24)]
    pub per_page: Option<u32>,
}

/// Lists orders newest first, optionally for one customer only.
/// # Errors
/// The database error if the list can't be read.
pub async fn list(db: &PgPool, q: ListQuery, customer_id: Option<Uuid>) -> Result<Page<OrderSummary>, sqlx::Error> {
    let (page, per_page) = paging(q.page, q.per_page);
    let mut sql = QueryBuilder::<Postgres>::new(
        "SELECT o.id, o.number, o.status, o.email, o.currency, o.total_amount, o.created_at,
                (SELECT COALESCE(SUM(quantity), 0) FROM order_lines l WHERE l.order_id = o.id)::bigint AS item_count
         FROM orders o WHERE true",
    );
    if let Some(customer) = customer_id {
        sql.push(" AND o.customer_id = ").push_bind(customer);
    }
    if let Some(status) = q.status {
        sql.push(" AND o.status = ").push_bind(status);
    }
    if q.needs_review {
        sql.push(" AND o.review_reason IS NOT NULL");
    }
    if let Some(term) = q.q.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        match term.trim_start_matches('#').parse::<i64>() {
            Ok(number) => sql.push(" AND o.number = ").push_bind(number),
            Err(_) => sql
                .push(" AND o.email ILIKE ")
                .push_bind(crate::catalog::storefront::like_pattern(&term.to_lowercase())),
        };
    }
    sql.push(" ORDER BY o.created_at DESC, o.id LIMIT ")
        .push_bind(i64::from(per_page) + 1)
        .push(" OFFSET ")
        .push_bind(i64::from((page - 1) * per_page));
    let rows = sql.build_query_as::<OrderSummaryRow>().fetch_all(db).await?;
    Ok(Page::new(rows.into_iter().map(Into::into).collect(), page, per_page))
}

#[cfg(test)]
mod tests {
    use super::OrderStatus;

    /// `as_str` is written out by hand, so it must keep agreeing with the
    /// names serde (and so the database and the API) use.
    #[test]
    fn status_names_match_serde() {
        for status in [
            OrderStatus::PendingPayment,
            OrderStatus::Paid,
            OrderStatus::ReadyForPickup,
            OrderStatus::Fulfilled,
            OrderStatus::Cancelled,
            OrderStatus::Expired,
        ] {
            assert_eq!(serde_json::to_value(status).unwrap(), status.as_str());
        }
    }
}
