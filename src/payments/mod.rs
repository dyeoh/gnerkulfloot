//! Online payments: the `PaymentAdapter` trait, and what happens when a
//! provider says money arrived.
//!
//! An order is only ever marked paid by (a) the payment provider, confirmed
//! through its authenticated API, or (b) a staff member. Redirects back from a
//! checkout page prove nothing and are never trusted.

mod hitpay;

use std::sync::Arc;

use async_trait::async_trait;
use axum::http::{HeaderMap, StatusCode};
use iso_currency::Currency;
use serde::Serialize;
use serde_json::json;
use sqlx::{PgConnection, PgPool};
use time::OffsetDateTime;
use uuid::Uuid;

pub use hitpay::Hitpay;

use crate::{
    auth::User,
    checkout::{
        CheckoutError, inventory,
        orders::{self, OrderStatus},
        quote::LineInput,
    },
    config::PaymentsConfig,
    error::AppError,
    jobs::{self, Job},
    mail::OrderEmail,
    money::Money,
};

/// Pending payments older than this are re-checked with the provider, in case
/// its webhook never arrived.
const RECONCILE_AFTER_SECS: i32 = 120;
const RECONCILE_BATCH: i64 = 20;

/// What we ask a provider to collect.
#[derive(Clone, Debug)]
pub struct PaymentRequest {
    /// Our order, for the provider's reference field.
    pub order_id: Uuid,
    /// The order number the shopper sees, for the provider's description.
    pub order_number: i64,
    /// The order's whole total, in its currency.
    pub amount: Money,
    /// The shopper's email, for the provider's receipt.
    pub email: String,
    /// The shopper's name, from the shipping address.
    pub name: String,
    /// Minutes until the order expires; the provider's request should expire too.
    pub expires_in_minutes: i64,
}

/// A payment the provider has opened for us.
#[derive(Clone, Debug)]
pub struct CreatedPayment {
    /// The provider's id for it.
    pub provider_ref: String,
    /// Hosted checkout page to send the shopper to.
    pub checkout_url: Option<String>,
    /// A QR payload (e.g. DuitNow EMV string) the storefront can render itself.
    pub qr_code: Option<String>,
}

/// Where a payment stands at the provider, in the terms we act on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteState {
    /// Not paid yet; nothing changes.
    Pending,
    /// The money arrived: the order is settled (or flagged for review).
    Succeeded,
    /// It won't be paid (failed, cancelled, expired at the provider).
    Failed,
}

/// A payment's state according to the provider's own API.
#[derive(Clone, Debug)]
pub struct RemoteStatus {
    /// Paid, not yet, or never.
    pub state: RemoteState,
    /// What the provider says was (or will be) collected, compared with what
    /// we asked for before an order is marked paid.
    pub amount: Money,
}

/// A failure talking to a payment provider.
#[derive(Debug, thiserror::Error)]
pub enum PaymentError {
    /// A webhook whose signature is missing or doesn't match. 401.
    #[error("webhook signature is missing or wrong")]
    InvalidSignature,
    /// The provider answered, but with an error or something we can't read.
    #[error("payment provider error: {0}")]
    Provider(String),
    /// The provider couldn't be reached, or the request failed.
    #[error("payment provider unreachable: {0}")]
    Http(#[from] reqwest::Error),
}

/// A payment gateway. Implementations are named after the vendor and chosen
/// with `[payments] adapter`; see AGENTS.md for how payments are confirmed.
#[async_trait]
pub trait PaymentAdapter: Send + Sync {
    /// Short id used in URLs (`/v1/payments/{id}/webhook`) and stored on payments.
    fn id(&self) -> &'static str;

    /// Opens a payment with the provider.
    async fn create(&self, req: &PaymentRequest) -> Result<CreatedPayment, PaymentError>;

    /// Checks a webhook really came from the provider and returns the
    /// provider's id for the payment it concerns (`None` for genuine webhooks
    /// about something else). Never trust the rest of the body: call
    /// `fetch_status` for the facts.
    ///
    /// # Errors
    /// `InvalidSignature` unless the webhook is provably from the provider.
    fn verify_webhook(&self, headers: &HeaderMap, body: &[u8]) -> Result<Option<String>, PaymentError>;

    /// Asks the provider's API for the payment's current state.
    async fn fetch_status(&self, provider_ref: &str, currency: Currency) -> Result<RemoteStatus, PaymentError>;
}

/// Builds the adapter selected in config, if any.
///
/// # Errors
/// If the adapter's HTTP client can't be built (no usable TLS backend).
pub fn from_config(cfg: &PaymentsConfig) -> Result<Option<Arc<dyn PaymentAdapter>>, reqwest::Error> {
    Ok(match cfg {
        PaymentsConfig::None => None,
        PaymentsConfig::Hitpay(c) => Some(Arc::new(Hitpay::new(c.clone())?)),
    })
}

/// Errors from starting or settling payments.
#[derive(Debug, thiserror::Error)]
pub enum PayError {
    /// No payment adapter is configured. 422 with code `payments_disabled`.
    #[error("online payments aren't set up for this shop")]
    Disabled,
    /// The order can't take this payment (not awaiting payment, already
    /// paid…); the message says why. 409 with code `order_not_payable`.
    #[error("{0}")]
    NotPayable(String),
    /// Staff tried to mark a lapsed order paid, but its stock has sold out
    /// since it was released, so there's nothing to fill it with. 409 with
    /// code `stock_sold_out`. Only manual marking says this; money arriving
    /// online for such an order flags it for review instead.
    #[error(
        "This order lapsed and its stock has since sold out, so it can't be marked paid. \
         Restock the items, or cancel and refund."
    )]
    StockSoldOut,
    /// The provider failed. A bad webhook signature is 401; anything else is
    /// logged and answered 502 with code `payment_provider_error`.
    #[error(transparent)]
    Provider(#[from] PaymentError),
    /// From the order itself, e.g. `NotFound`, or stock that can't be held
    /// again; answered as checkout errors are.
    #[error(transparent)]
    Checkout(#[from] CheckoutError),
    /// A stored payment's currency isn't one we know: corrupt data, or a
    /// code the `iso_currency` crate has since dropped. Our bug, not the
    /// shopper's, so it's a 500; the order is flagged for staff when this is
    /// found.
    #[error("payment {payment_id} is stored in an unknown currency {code:?}")]
    UnknownCurrency {
        /// The payment with the unreadable currency.
        payment_id: Uuid,
        /// The stored code, as it is in the database.
        code: String,
    },
    /// The database failed. 500.
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

impl From<PayError> for AppError {
    fn from(err: PayError) -> Self {
        let rejected = |status, code: &str, err: &PayError| AppError::Rejected {
            status,
            detail: err.to_string(),
            extra: json!({"code": code}).as_object().cloned().unwrap_or_default(),
        };
        match err {
            PayError::Disabled => rejected(StatusCode::UNPROCESSABLE_ENTITY, "payments_disabled", &err),
            PayError::NotPayable(_) => rejected(StatusCode::CONFLICT, "order_not_payable", &err),
            PayError::StockSoldOut => rejected(StatusCode::CONFLICT, "stock_sold_out", &err),
            PayError::Provider(PaymentError::InvalidSignature) => AppError::Unauthorized,
            PayError::Provider(ref e) => {
                tracing::error!(error = %e, "payment provider call failed");
                rejected(StatusCode::BAD_GATEWAY, "payment_provider_error", &err)
            }
            PayError::Checkout(e) => e.into(),
            PayError::UnknownCurrency { .. } => AppError::Internal(anyhow::anyhow!(err.to_string())),
            PayError::Database(e) => e.into(),
        }
    }
}

/// One attempt to pay for an order online.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PaymentView {
    /// The payment's id.
    pub id: Uuid,
    /// Which gateway took it, e.g. `hitpay`.
    pub adapter: String,
    /// `pending`, `succeeded` or `failed`. A payment leaves `pending` once.
    pub status: String,
    /// What was asked for: the order's total when the payment was started.
    pub amount: Money,
    /// The gateway's hosted page; send the shopper here to pay.
    pub checkout_url: Option<String>,
    /// A QR payload (e.g. a DuitNow string) to render instead, if the
    /// gateway gave one.
    pub qr_code: Option<String>,
    /// When the payment was started, RFC 3339.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// When the gateway confirmed it, RFC 3339; null until it succeeds.
    #[serde(with = "time::serde::rfc3339::option")]
    pub completed_at: Option<OffsetDateTime>,
}

/// Payments made towards an order, newest first.
///
/// # Errors
/// Only database errors.
pub async fn for_order(db: &PgPool, order_id: Uuid) -> Result<Vec<PaymentView>, sqlx::Error> {
    let rows = sqlx::query!(
        "SELECT id, adapter, status, requested_amount, currency, checkout_url, qr_code, created_at, completed_at
         FROM payments WHERE order_id = $1 ORDER BY created_at DESC",
        order_id
    )
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|r| {
            Some(PaymentView {
                amount: Money::new(r.requested_amount, Currency::from_code(r.currency.trim())?),
                id: r.id,
                adapter: r.adapter,
                status: r.status,
                checkout_url: r.checkout_url,
                qr_code: r.qr_code,
                created_at: r.created_at,
                completed_at: r.completed_at,
            })
        })
        .collect())
}

/// Starts paying for an order, or returns the payment already in progress for
/// it, so a shopper pressing "Pay" twice gets one checkout, not two.
///
/// # Errors
/// `Disabled` without a payment adapter, `NotPayable` once the order is no
/// longer awaiting payment, `NotFound` (via `Checkout`) for callers who can't
/// see the order.
pub async fn start(
    db: &PgPool,
    adapter: Option<&dyn PaymentAdapter>,
    order_id: Uuid,
    token: Option<&str>,
    user: Option<&User>,
) -> Result<PaymentView, PayError> {
    let adapter = adapter.ok_or(PayError::Disabled)?;
    let order = orders::view(db, order_id, token, user).await?;

    let mut tx = db.begin().await?;
    // Lock the order so two "Pay" presses can't open two provider checkouts.
    let row = sqlx::query!(
        r#"SELECT status AS "status: OrderStatus", expires_at FROM orders WHERE id = $1 FOR UPDATE"#,
        order_id
    )
    .fetch_one(&mut *tx)
    .await?;
    let minutes_left = (row.expires_at - OffsetDateTime::now_utc()).whole_minutes();
    if row.status != OrderStatus::PendingPayment || minutes_left < 1 {
        return Err(PayError::NotPayable("this order is no longer awaiting payment".into()));
    }

    let existing = sqlx::query_scalar!(
        "SELECT id FROM payments WHERE order_id = $1 AND adapter = $2 AND status = 'pending'
           AND requested_amount = $3 ORDER BY created_at DESC LIMIT 1",
        order_id,
        adapter.id(),
        order.total.amount
    )
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(id) = existing {
        tx.commit().await?;
        return find(db, id).await;
    }

    let created = adapter
        .create(&PaymentRequest {
            order_id,
            order_number: order.number,
            amount: order.total,
            email: order.email.clone(),
            name: order.shipping_address.name.clone(),
            expires_in_minutes: minutes_left,
        })
        .await?;
    let id = Uuid::now_v7();
    sqlx::query!(
        "INSERT INTO payments (id, order_id, adapter, provider_ref, status, requested_amount, currency, checkout_url, qr_code)
         VALUES ($1, $2, $3, $4, 'pending', $5, $6, $7, $8)",
        id,
        order_id,
        adapter.id(),
        created.provider_ref,
        order.total.amount,
        order.total.currency.code(),
        created.checkout_url,
        created.qr_code,
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    tracing::info!(order_id = %order_id, payment_id = %id, adapter = adapter.id(), "payment started");
    find(db, id).await
}

async fn find(db: &PgPool, payment_id: Uuid) -> Result<PaymentView, PayError> {
    let order_id = sqlx::query_scalar!("SELECT order_id FROM payments WHERE id = $1", payment_id)
        .fetch_one(db)
        .await?;
    for_order(db, order_id)
        .await?
        .into_iter()
        .find(|p| p.id == payment_id)
        .ok_or(PayError::Checkout(CheckoutError::NotFound))
}

/// Handles a provider webhook: checks it's genuine, records it, then asks the
/// provider's API what actually happened and applies that.
///
/// # Errors
/// `InvalidSignature` (→ 401) for forged or corrupted webhooks, and whatever
/// `refresh` returns for the payment it's about.
pub async fn handle_webhook(
    db: &PgPool,
    adapter: Option<&dyn PaymentAdapter>,
    adapter_id: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<(), PayError> {
    let adapter = adapter
        .filter(|a| a.id() == adapter_id)
        .ok_or(PayError::Checkout(CheckoutError::NotFound))?;
    let Some(provider_ref) = adapter.verify_webhook(headers, body)? else {
        return Ok(());
    };
    let payment_id = sqlx::query_scalar!(
        "SELECT id FROM payments WHERE adapter = $1 AND provider_ref = $2",
        adapter.id(),
        provider_ref
    )
    .fetch_optional(db)
    .await?;
    let payload = serde_json::from_slice(body).unwrap_or_else(|_| json!({"unparseable": true}));
    sqlx::query!(
        "INSERT INTO payment_events (id, adapter, payment_id, payload) VALUES ($1, $2, $3, $4)",
        Uuid::now_v7(),
        adapter.id(),
        payment_id,
        payload
    )
    .execute(db)
    .await?;
    if let Some(id) = payment_id {
        refresh(db, adapter, id).await
    } else {
        tracing::warn!(adapter = adapter.id(), %provider_ref, "webhook for a payment we don't know; ignored");
        Ok(())
    }
}

/// Re-reads a payment's state from its provider and applies it. Does nothing
/// for a payment made through an adapter that's no longer configured.
///
/// # Errors
/// `Provider` when the provider can't be asked, `Database` (including an
/// unknown `payment_id`), and `UnknownCurrency` when the payment's stored
/// currency can't be read. The provider isn't asked then, and the order is
/// flagged for review the first time this is found, so callers that retry
/// (`reconcile`, `check`, the provider re-sending its webhook) don't need to
/// report it again.
pub async fn refresh(db: &PgPool, adapter: &dyn PaymentAdapter, payment_id: Uuid) -> Result<(), PayError> {
    let p = sqlx::query!(
        "SELECT order_id, adapter, provider_ref, currency FROM payments WHERE id = $1",
        payment_id
    )
    .fetch_one(db)
    .await?;
    if p.adapter != adapter.id() {
        return Ok(()); // taken by an adapter that's no longer configured
    }
    let Some(currency) = Currency::from_code(p.currency.trim()) else {
        // The payment stays `pending`: we can't say it failed, since the
        // money may well have arrived, and a new status would need a
        // migration for a case that only bad data reaches. So it stays in
        // reconciliation's queue (for its three days), and the flag is what
        // gets it to a person. Flagging only once keeps the retries from
        // rewriting the order or logging an error on every pass.
        let reason = format!(
            "payment {payment_id} is stored in an unknown currency {:?}: check it with the provider by hand",
            p.currency
        );
        if flag_once(db, p.order_id, &reason).await? {
            tracing::error!(%payment_id, order_id = %p.order_id, currency = %p.currency, "payment has an unknown currency; order flagged for review");
        }
        return Err(PayError::UnknownCurrency {
            payment_id,
            code: p.currency,
        });
    };
    let remote = adapter.fetch_status(&p.provider_ref, currency).await?;
    apply(db, payment_id, &remote).await
}

/// Applies a provider's verdict. Idempotent: a payment only leaves `pending`
/// once, so repeated webhooks and reconciliation passes change nothing.
async fn apply(db: &PgPool, payment_id: Uuid, remote: &RemoteStatus) -> Result<(), PayError> {
    let mut tx = db.begin().await?;
    let p = sqlx::query!(
        "SELECT status, order_id, adapter, requested_amount, currency FROM payments WHERE id = $1 FOR UPDATE",
        payment_id
    )
    .fetch_one(&mut *tx)
    .await?;
    if p.status != "pending" {
        return Ok(());
    }
    match remote.state {
        RemoteState::Pending => return Ok(()),
        RemoteState::Failed => {
            sqlx::query!(
                "UPDATE payments SET status = 'failed', updated_at = now() WHERE id = $1",
                payment_id
            )
            .execute(&mut *tx)
            .await?;
        }
        RemoteState::Succeeded => {
            sqlx::query!(
                "UPDATE payments SET status = 'succeeded', completed_at = now(), updated_at = now() WHERE id = $1",
                payment_id
            )
            .execute(&mut *tx)
            .await?;
            let requested = Money::new(p.requested_amount, remote.amount.currency);
            if remote.amount != requested || !p.currency.trim().eq_ignore_ascii_case(remote.amount.currency.code()) {
                // Money arrived, but not what we asked for: a person decides.
                flag(
                    &mut tx,
                    p.order_id,
                    &format!("received {} but asked for {}", remote.amount, requested),
                )
                .await?;
            } else if let Some(reason) = settle(&mut tx, p.order_id, &p.adapter).await?.review_reason() {
                // The money is real and no one is watching this request, so
                // the order waits for a person rather than being refused.
                flag(&mut tx, p.order_id, reason).await?;
            }
            tracing::info!(payment_id = %payment_id, order_id = %p.order_id, "payment succeeded");
        }
    }
    tx.commit().await?;
    Ok(())
}

async fn flag(conn: &mut PgConnection, order_id: Uuid, reason: &str) -> Result<(), sqlx::Error> {
    tracing::warn!(%order_id, reason, "order needs review");
    sqlx::query!(
        "UPDATE orders SET review_reason = $2, updated_at = now() WHERE id = $1",
        order_id,
        reason
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Adds `reason` to an order's review reasons unless it's already there, and
/// says whether it was added. Unlike `flag`, it keeps any reason already set,
/// so a problem found on every retry is reported once without hiding an
/// earlier, unrelated one.
async fn flag_once(db: &PgPool, order_id: Uuid, reason: &str) -> Result<bool, sqlx::Error> {
    let updated = sqlx::query!(
        "UPDATE orders
         SET review_reason = CASE WHEN review_reason IS NULL THEN $2 ELSE review_reason || '; ' || $2 END,
             updated_at = now()
         WHERE id = $1 AND strpos(coalesce(review_reason, ''), $2) = 0",
        order_id,
        reason
    )
    .execute(db)
    .await?;
    Ok(updated.rows_affected() == 1)
}

/// What [`settle`] did with an order whose money has arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Settlement {
    /// The order is now paid.
    Paid,
    /// The order had lapsed and its stock has sold out since; it's unchanged.
    SoldOut,
    /// The order was already paid; this is a second payment, and it's unchanged.
    PaidTwice,
}

impl Settlement {
    /// Why a person needs to look at the order, if it wasn't paid.
    fn review_reason(self) -> Option<&'static str> {
        match self {
            Settlement::Paid => None,
            Settlement::SoldOut => {
                Some("paid after the order lapsed, and its stock has since sold out: refund or restock")
            }
            Settlement::PaidTwice => Some("paid more than once: refund the extra payment"),
        }
    }
}

/// Marks an order paid now that its money has arrived, and says what
/// happened. It never flags the order: each caller decides what an unpaid
/// outcome means, since money that arrived online can't be refused but a
/// person marking it paid can be told at once.
///
/// - Awaiting payment: paid.
/// - Expired or cancelled (its stock was released): try to hold the stock
///   again. If it's still there the order is paid as normal; if not, it's
///   left as it is and this returns `SoldOut`.
/// - Already paid: left as it is, `PaidTwice`.
async fn settle(conn: &mut PgConnection, order_id: Uuid, via: &str) -> Result<Settlement, PayError> {
    let status = sqlx::query_scalar!(
        r#"SELECT status AS "status: OrderStatus" FROM orders WHERE id = $1 FOR UPDATE"#,
        order_id
    )
    .fetch_one(&mut *conn)
    .await?;
    match status {
        OrderStatus::PendingPayment => {}
        OrderStatus::Expired | OrderStatus::Cancelled => {
            let lines: Vec<LineInput> =
                sqlx::query!("SELECT sku_id, quantity FROM order_lines WHERE order_id = $1", order_id)
                    .fetch_all(&mut *conn)
                    .await?
                    .into_iter()
                    .map(|l| LineInput {
                        sku_id: l.sku_id,
                        quantity: l.quantity,
                    })
                    .collect();
            // A savepoint, so a partial hold (first line held, second sold
            // out) is undone without losing the payment update.
            let mut savepoint = sqlx::Acquire::begin(&mut *conn).await?;
            match inventory::hold(&mut savepoint, &lines).await {
                Ok(()) => savepoint.commit().await?,
                Err(CheckoutError::OutOfStock { .. }) => {
                    savepoint.rollback().await?;
                    return Ok(Settlement::SoldOut);
                }
                Err(e) => return Err(e.into()),
            }
        }
        OrderStatus::Paid | OrderStatus::ReadyForPickup | OrderStatus::Fulfilled => {
            return Ok(Settlement::PaidTwice);
        }
    }
    sqlx::query!(
        "UPDATE orders SET status = 'paid', paid_at = now(), paid_via = $2, cancelled_at = NULL, updated_at = now()
         WHERE id = $1",
        order_id,
        via
    )
    .execute(&mut *conn)
    .await?;
    jobs::enqueue(
        conn,
        &Job::OrderEmail {
            order_id,
            email: OrderEmail::Paid,
        },
    )
    .await?;
    Ok(Settlement::Paid)
}

/// Staff confirm an order was paid outside the shop (cash, bank transfer…).
/// Follows the same rules as an online payment, including re-holding stock
/// for a lapsed order.
///
/// # Errors
/// `Checkout(NotFound)` for an unknown order, `NotPayable` once it's already
/// paid, and `StockSoldOut` for a lapsed (expired or cancelled) order whose
/// stock has sold out since. In every error case nothing changes: the order
/// keeps its status and isn't flagged for review.
pub async fn mark_paid_manually(db: &PgPool, order_id: Uuid) -> Result<(), PayError> {
    let mut tx = db.begin().await?;
    // Locked, so two people marking it paid at once can't both get past this
    // check: the second would be recorded as a second payment to refund.
    let status = sqlx::query_scalar!(
        r#"SELECT status AS "status: OrderStatus" FROM orders WHERE id = $1 FOR UPDATE"#,
        order_id
    )
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(PayError::Checkout(CheckoutError::NotFound))?;
    if matches!(
        status,
        OrderStatus::Paid | OrderStatus::ReadyForPickup | OrderStatus::Fulfilled
    ) {
        return Err(PayError::NotPayable("this order is already paid".into()));
    }
    match settle(&mut tx, order_id, "manual").await? {
        Settlement::Paid => {}
        // Refused rather than flagged, and the transaction is dropped
        // (rolled back) with nothing written. The person who asked hears
        // why straight away and still holds the cash, so a review flag
        // would only repeat what they were told, and would linger as a
        // to-do after they restock or cancel.
        Settlement::SoldOut => return Err(PayError::StockSoldOut),
        // Unreachable while the row lock above is held; kept as an error,
        // not a flag, for the same reason.
        Settlement::PaidTwice => return Err(PayError::NotPayable("this order is already paid".into())),
    }
    tx.commit().await?;
    Ok(())
}

/// How long an on-demand check waits before asking the provider about the
/// same payment again, however often the order page polls.
const CHECK_INTERVAL_SECS: i32 = 3;

/// Asks the provider about an order's pending payments right now, for a
/// shopper back from the payment page: they shouldn't wait for the webhook,
/// or for reconciliation's two minutes.
///
/// Safe to expose to shoppers: like a webhook, it only triggers a lookup of
/// the payment's real state through the provider's API; nothing the shopper
/// sends is trusted. Each payment is checked at most once every
/// `CHECK_INTERVAL_SECS`, and the claim is atomic, so polling tabs can't flood
/// the provider. Provider errors are logged and left to reconciliation, so the
/// caller can still show the order.
///
/// # Errors
/// Only database errors.
pub async fn check(db: &PgPool, adapter: Option<&dyn PaymentAdapter>, order_id: Uuid) -> Result<(), sqlx::Error> {
    let Some(adapter) = adapter else {
        return Ok(());
    };
    // Touching updated_at is the claim, and also moves the payment to the
    // back of reconciliation's queue.
    let due = sqlx::query_scalar!(
        "UPDATE payments SET updated_at = now()
         WHERE order_id = $1 AND status = 'pending'
           AND updated_at < now() - make_interval(secs => $2)
         RETURNING id",
        order_id,
        f64::from(CHECK_INTERVAL_SECS)
    )
    .fetch_all(db)
    .await?;
    for id in due {
        match refresh(db, adapter, id).await {
            // Reported once, when `refresh` flagged the order.
            Ok(()) | Err(PayError::UnknownCurrency { .. }) => {}
            Err(e) => {
                tracing::warn!(payment_id = %id, error = %e, "checking payment failed; reconciliation will retry");
            }
        }
    }
    Ok(())
}

/// Re-checks pending payments whose webhook may have been lost. Returns how
/// many were checked. Does nothing without a payment adapter.
///
/// # Errors
/// Only database errors; a provider failing on one payment is logged and
/// retried on a later pass. A payment whose currency can't be read is
/// flagged for review once (see `refresh`) and then skipped quietly.
pub async fn reconcile(db: &PgPool, adapter: Option<&dyn PaymentAdapter>) -> Result<usize, sqlx::Error> {
    let Some(adapter) = adapter else {
        return Ok(0);
    };
    let due = sqlx::query_scalar!(
        "SELECT id FROM payments
         WHERE status = 'pending'
           AND created_at < now() - make_interval(secs => $1)
           AND created_at > now() - interval '3 days'
         ORDER BY updated_at LIMIT $2",
        f64::from(RECONCILE_AFTER_SECS),
        RECONCILE_BATCH
    )
    .fetch_all(db)
    .await?;
    for id in &due {
        // Touch first, so a payment the provider keeps failing on moves to the
        // back of the queue instead of blocking the batch.
        sqlx::query!("UPDATE payments SET updated_at = now() WHERE id = $1", id)
            .execute(db)
            .await?;
        match refresh(db, adapter, *id).await {
            // Reported once, when `refresh` flagged the order.
            Ok(()) | Err(PayError::UnknownCurrency { .. }) => {}
            Err(e) => tracing::warn!(payment_id = %id, error = %e, "reconciling payment failed; will retry"),
        }
    }
    Ok(due.len())
}
