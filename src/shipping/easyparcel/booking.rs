//! Booking an order's parcel with EasyParcel, which charges the shop's
//! EasyParcel wallet, and cancelling it, which refunds the wallet.
//!
//! Booking moves money, so it only ever happens when staff ask (never as a
//! job), and never twice: a `booking` row is written before EasyParcel is
//! called, and the database allows only one live shipment per order. If
//! EasyParcel's answer is lost (a timeout, a crash), the row stays `booking`
//! and the tracking sweep finds out from EasyParcel what happened; nobody books
//! again in the meantime.

use iso_currency::Currency;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::{Date, Duration, OffsetDateTime, UtcOffset, format_description::well_known::Iso8601};
use uuid::Uuid;

use super::{
    EasyParcel, EasyParcelError,
    quote::{self, Route, amount},
};
use crate::{
    checkout::{
        CheckoutError,
        orders::{self, OrderStatus, OrderView},
    },
    jobs::{self, Job},
    mail::OrderEmail,
    money::Money,
    shipping::{
        Destination, ShipmentRequest,
        settings::{self, Origin, ShippingSettings},
    },
};

/// What staff choose when booking.
#[derive(Debug, Default, Deserialize, utoipa::ToSchema)]
pub struct BookRequest {
    /// The EasyParcel service, e.g. `EP-CS050`. Defaults to the one the shopper
    /// chose at checkout; required when they chose another adapter's option.
    pub service_id: Option<String>,
    /// When the courier collects or the parcel is dropped off, `YYYY-MM-DD`.
    /// Defaults to tomorrow (Malaysian time).
    #[schema(example = "2026-10-16")]
    pub collection_date: Option<String>,
}

/// A service staff can book for an order, at what EasyParcel charges.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ServiceQuote {
    pub service_id: String,
    /// e.g. "J&T Express (3 days)".
    pub name: String,
    pub courier_name: String,
    pub pickup: bool,
    /// What booking it charges the wallet.
    pub cost: Money,
    /// Whether the shopper chose it at checkout.
    pub chosen_at_checkout: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum BookingError {
    #[error("only paid orders can be shipped; this one is {0}")]
    NotPaid(String),
    #[error("this order already has a shipment; cancel it first")]
    AlreadyBooked,
    #[error("there's no shipment to cancel")]
    NoShipment,
    #[error("this order is being picked up from the shop, so there's nothing to ship")]
    NotShippable,
    #[error("choose a service_id: the shopper didn't pick an EasyParcel option")]
    ServiceRequired,
    #[error(
        "set the full ship-from address (name, phone, address, city, postcode, state) in the shipping settings first"
    )]
    OriginIncomplete,
    #[error("collection_date must be a date like 2026-10-16, today or later")]
    BadDate,
    #[error("the EasyParcel wallet doesn't have enough credit: {0}")]
    InsufficientBalance(String),
    /// Sent, but EasyParcel's answer never arrived. It may have been booked.
    #[error("EasyParcel didn't confirm the booking ({0}); it may still have gone through, so it's being checked")]
    Unconfirmed(String),
    #[error(transparent)]
    EasyParcel(#[from] EasyParcelError),
    #[error(transparent)]
    Checkout(#[from] CheckoutError),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

impl From<BookingError> for crate::error::AppError {
    fn from(err: BookingError) -> Self {
        use axum::http::StatusCode;
        let rejected = |status, code: &str, err: &BookingError| crate::error::AppError::Rejected {
            status,
            detail: err.to_string(),
            extra: json!({ "code": code }).as_object().cloned().unwrap_or_default(),
        };
        match err {
            BookingError::NotPaid(_) => rejected(StatusCode::CONFLICT, "not_paid", &err),
            BookingError::AlreadyBooked => rejected(StatusCode::CONFLICT, "already_booked", &err),
            BookingError::NoShipment => rejected(StatusCode::CONFLICT, "no_shipment", &err),
            BookingError::NotShippable => rejected(StatusCode::CONFLICT, "not_shippable", &err),
            BookingError::ServiceRequired => rejected(StatusCode::BAD_REQUEST, "service_required", &err),
            BookingError::OriginIncomplete => rejected(StatusCode::CONFLICT, "origin_incomplete", &err),
            BookingError::BadDate => rejected(StatusCode::BAD_REQUEST, "invalid_collection_date", &err),
            BookingError::InsufficientBalance(_) => rejected(StatusCode::CONFLICT, "insufficient_balance", &err),
            BookingError::Unconfirmed(_) => rejected(StatusCode::BAD_GATEWAY, "booking_unconfirmed", &err),
            BookingError::EasyParcel(e) => e.into(),
            BookingError::Checkout(e) => e.into(),
            BookingError::Database(e) => e.into(),
        }
    }
}

/// What EasyParcel confirmed about a booking.
pub(super) struct Booked {
    pub carrier_order_number: Option<String>,
    pub shipment_number: Option<String>,
    pub courier_name: String,
    pub awb_number: Option<String>,
    pub awb_url: Option<String>,
    pub tracking_url: Option<String>,
    /// Unknown when a lost answer is recovered from EasyParcel's shipment details.
    pub cost: Option<Money>,
}

#[derive(Deserialize)]
struct SubmitResult {
    #[serde(default)]
    order_details: Option<CarrierOrder>,
    #[serde(default)]
    shipments: Vec<Submitted>,
}

#[derive(Deserialize)]
struct CarrierOrder {
    order_number: Option<String>,
}

#[derive(Deserialize)]
struct Submitted {
    status: String,
    shipment_number: Option<String>,
    courier: Option<String>,
    awb_number: Option<String>,
    awb_url: Option<String>,
    tracking_url: Option<String>,
    pricing_breakdown: Option<Paid>,
    #[serde(default)]
    errors: Value,
    message: Option<String>,
}

#[derive(Deserialize)]
struct Paid {
    currency_code: String,
    total_paid_amount: Value,
}

/// EasyParcel's reasons for refusing, however it sent them.
fn reasons(s: &Submitted) -> String {
    let listed = match &s.errors {
        Value::Array(items) => items
            .iter()
            .map(|e| e.as_str().map_or_else(|| e.to_string(), str::to_owned))
            .collect::<Vec<_>>()
            .join("; "),
        Value::Object(map) => map.values().map(Value::to_string).collect::<Vec<_>>().join("; "),
        Value::String(s) => s.clone(),
        _ => String::new(),
    };
    if listed.is_empty() {
        s.message.clone().unwrap_or_else(|| s.status.clone())
    } else {
        listed
    }
}

/// A phone number as EasyParcel wants it: country code and the rest, digits only.
/// Malaysian numbers written locally ("012-345 6789") get the 60 prefix.
fn phone(raw: &str) -> (String, String) {
    let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
    if let Some(rest) = digits.strip_prefix("60") {
        ("60".into(), rest.into())
    } else if let Some(rest) = digits.strip_prefix('0') {
        ("60".into(), rest.into())
    } else {
        ("60".into(), digits)
    }
}

fn origin_complete(o: &Origin) -> bool {
    [&o.name, &o.phone, &o.address_1, &o.city, &o.postcode, &o.subdivision]
        .iter()
        .all(|f| !f.trim().is_empty())
}

/// Tomorrow in Malaysia (UTC+8).
fn tomorrow() -> Date {
    let myt = UtcOffset::from_hms(8, 0, 0).expect("valid offset");
    (OffsetDateTime::now_utc().to_offset(myt) + Duration::days(1)).date()
}

/// What the order's parcel weighs, from its SKUs' weights now.
async fn order_weight_g(conn: &mut sqlx::PgConnection, order_id: Uuid) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar!(
        r#"SELECT COALESCE(SUM(s.weight_g::BIGINT * l.quantity), 0)::BIGINT AS "grams!"
           FROM order_lines l JOIN skus s ON s.id = l.sku_id WHERE l.order_id = $1"#,
        order_id
    )
    .fetch_one(conn)
    .await
}

impl EasyParcel {
    fn route_for_order(&self, settings: &ShippingSettings, order: &OrderView, weight_g: i64) -> Option<Route> {
        let a = &order.shipping_address;
        let req = ShipmentRequest {
            currency: Currency::MYR,
            destination: Destination {
                country: a.country.clone(),
                state: a.state.to_uppercase(),
                postcode: a.postcode.clone(),
            },
            weight_g,
            subtotal: order.subtotal,
        };
        EasyParcel::route_for(settings, &req)
    }

    /// The services staff can book for a paid order, cheapest first, at cost.
    pub async fn quotes_for_order(&self, order_id: Uuid) -> Result<Vec<ServiceQuote>, BookingError> {
        let mut conn = self.db.acquire().await?;
        let order = orders::load(&mut conn, order_id).await?;
        if order.shipping.is_pickup() {
            return Err(BookingError::NotShippable);
        }
        let mut settings = settings::load(&mut conn).await?;
        let weight_g = order_weight_g(&mut conn, order_id).await?;
        // Not held across the call to EasyParcel.
        drop(conn);
        let Some(route) = self.route_for_order(&settings, &order, weight_g) else {
            return Ok(Vec::new());
        };
        let quotes = self.quotations(&route).await?;
        // Staff see every service the settings allow, at what it costs the shop.
        settings.max_options = 20;
        settings.markup = settings::Markup {
            percent_bp: 0,
            fixed: Money::zero(Currency::MYR),
            round_up_to: Money::zero(Currency::MYR),
        };
        let chosen = order.shipping.id.strip_prefix("easyparcel:");
        Ok(quote::select(&settings, &quotes)?
            .into_iter()
            .map(|(q, cost)| ServiceQuote {
                chosen_at_checkout: chosen == Some(q.courier.service_id.as_str()),
                name: q.display_name(),
                service_id: q.courier.service_id,
                courier_name: q.courier.courier_name,
                pickup: q.courier.is_pickup,
                cost,
            })
            .collect())
    }

    /// Books the parcel for a paid order and marks the order sent.
    ///
    /// # Errors
    /// See [`BookingError`]. On `Unconfirmed`, the shipment stays `booking`
    /// until the sweep learns from EasyParcel whether it went through.
    pub async fn book(
        &self,
        order_id: Uuid,
        req: BookRequest,
        idempotency_key: Option<&str>,
        staff_id: Uuid,
    ) -> Result<(), BookingError> {
        let mut conn = self.db.acquire().await?;
        if let Some(key) = idempotency_key {
            let seen = sqlx::query_scalar!(
                "SELECT id FROM shipments WHERE order_id = $1 AND idempotency_key = $2",
                order_id,
                key
            )
            .fetch_optional(&mut *conn)
            .await?;
            if seen.is_some() {
                // A retry of a booking already made (or being made): nothing more to do.
                return Ok(());
            }
        }
        let order = orders::load(&mut conn, order_id).await?;
        if order.shipping.is_pickup() {
            return Err(BookingError::NotShippable);
        }
        if order.status != OrderStatus::Paid {
            let status = serde_json::to_value(order.status)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned));
            return Err(BookingError::NotPaid(status.unwrap_or_default()));
        }
        let settings = settings::load(&mut conn).await?;
        if !origin_complete(&settings.origin) {
            return Err(BookingError::OriginIncomplete);
        }
        let service_id = req
            .service_id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| order.shipping.id.strip_prefix("easyparcel:").map(str::to_owned))
            .ok_or(BookingError::ServiceRequired)?;
        let collection_date = match req.collection_date.as_deref() {
            Some(d) => Date::parse(d, &Iso8601::DATE).map_err(|_| BookingError::BadDate)?,
            None => tomorrow(),
        };
        if collection_date < tomorrow() - Duration::days(1) {
            return Err(BookingError::BadDate);
        }
        // The name shoppers saw, when it's the service they chose.
        let service_name = if order.shipping.id == format!("easyparcel:{service_id}") {
            order.shipping.name.clone()
        } else {
            String::new()
        };
        let weight_g = order_weight_g(&mut conn, order_id).await?.max(100);

        // Written before EasyParcel is asked, so a second booking is refused
        // by the database even while this one is in flight.
        let shipment_id = Uuid::now_v7();
        let inserted = sqlx::query!(
            "INSERT INTO shipments (id, order_id, adapter, service_id, service_name, status, idempotency_key, collection_date, booked_by)
             VALUES ($1, $2, 'easyparcel', $3, $4, 'booking', $5, $6, $7)",
            shipment_id,
            order_id,
            service_id,
            service_name,
            idempotency_key,
            collection_date,
            staff_id,
        )
        .execute(&mut *conn)
        .await;
        match inserted {
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => return Err(BookingError::AlreadyBooked),
            other => other?,
        };
        drop(conn);

        let body = submit_body(&settings, &order, &service_id, collection_date, weight_g);
        let answer = self
            .call::<Vec<SubmitResult>>(reqwest::Method::POST, "/shipment/submit_orders", Some(&body))
            .await;
        let result = match answer {
            Ok(results) => results,
            // Refused before anything was booked: the login, or EasyParcel said no.
            Err(e @ (EasyParcelError::NotConnected | EasyParcelError::Reconnect | EasyParcelError::Rejected(_))) => {
                self.fail(shipment_id, &e.to_string()).await?;
                return Err(refusal(e));
            }
            Err(e) => return Err(BookingError::Unconfirmed(e.to_string())),
        };
        let order_number = result
            .first()
            .and_then(|r| r.order_details.as_ref())
            .and_then(|o| o.order_number.clone());
        let Some(s) = result.into_iter().next().and_then(|r| r.shipments.into_iter().next()) else {
            return Err(BookingError::Unconfirmed("no shipment in EasyParcel's answer".into()));
        };
        if s.status != "success" {
            let why = reasons(&s);
            self.fail(shipment_id, &why).await?;
            return Err(refusal(EasyParcelError::Rejected(why)));
        }
        let cost = s
            .pricing_breakdown
            .as_ref()
            .and_then(|p| Currency::from_code(&p.currency_code).map(|c| (p, c)))
            .map(|(p, c)| amount(&p.total_paid_amount, c))
            .transpose()?;
        self.record_booked(
            shipment_id,
            order_id,
            Booked {
                carrier_order_number: order_number,
                shipment_number: s.shipment_number,
                courier_name: s.courier.unwrap_or_default(),
                awb_number: s.awb_number,
                awb_url: s.awb_url,
                tracking_url: s.tracking_url,
                cost,
            },
        )
        .await?;
        tracing::info!(order_id = %order_id, shipment_id = %shipment_id, "EasyParcel shipment booked");
        Ok(())
    }

    /// Records a booking EasyParcel confirmed: the shipment is booked, the
    /// order sent, and the shopper emailed once there's a tracking number.
    pub(super) async fn record_booked(&self, shipment_id: Uuid, order_id: Uuid, b: Booked) -> Result<(), sqlx::Error> {
        let mut tx = self.db.begin().await?;
        sqlx::query!(
            "UPDATE shipments SET status = 'booked', carrier_order_number = $2, shipment_number = $3, courier_name = $4,
               awb_number = $5, awb_url = $6, tracking_url = $7, cost_amount = $8, cost_currency = $9,
               booked_at = now(), next_check_at = now() + interval '30 minutes', updated_at = now()
             WHERE id = $1",
            shipment_id,
            b.carrier_order_number,
            b.shipment_number,
            b.courier_name,
            b.awb_number,
            b.awb_url,
            b.tracking_url,
            b.cost.map(|c| c.amount),
            b.cost.map(|c| c.currency.code()),
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query!(
            "UPDATE orders SET status = 'fulfilled', fulfilled_at = now(), updated_at = now() WHERE id = $1 AND status = 'paid'",
            order_id
        )
        .execute(&mut *tx)
        .await?;
        if b.awb_number.is_some() {
            jobs::enqueue(
                &mut tx,
                &Job::OrderEmail {
                    order_id,
                    email: OrderEmail::Shipped,
                },
            )
            .await?;
        }
        tx.commit().await
    }

    async fn fail(&self, shipment_id: Uuid, why: &str) -> Result<(), sqlx::Error> {
        sqlx::query!(
            "UPDATE shipments SET status = 'failed', failure = $2, updated_at = now() WHERE id = $1",
            shipment_id,
            why
        )
        .execute(&self.db)
        .await?;
        Ok(())
    }

    /// Cancels the order's booked shipment. EasyParcel refunds the wallet, and
    /// the order goes back to paid, ready to book again.
    ///
    /// # Errors
    /// `NoShipment` without a booked one; `EasyParcel(Rejected)` when EasyParcel
    /// won't (already collected, or past its 7-day window).
    pub async fn cancel(&self, order_id: Uuid) -> Result<(), BookingError> {
        let row = sqlx::query!(
            "SELECT id, shipment_number FROM shipments WHERE order_id = $1 AND status = 'booked'",
            order_id
        )
        .fetch_optional(&self.db)
        .await?
        .ok_or(BookingError::NoShipment)?;
        let number = row.shipment_number.ok_or(BookingError::NoShipment)?;
        #[derive(Deserialize)]
        struct Cancelled {
            status: String,
            message: Option<String>,
        }
        let results: Vec<Cancelled> = self
            .call(
                reqwest::Method::POST,
                "/shipment/cancel",
                Some(&json!({"cancel_list": [{"shipment_number": number}]})),
            )
            .await?;
        let result = results
            .into_iter()
            .next()
            .ok_or_else(|| EasyParcelError::Unavailable("no answer about the cancellation".into()))?;
        if result.status != "success" {
            return Err(EasyParcelError::Rejected(result.message.unwrap_or(result.status)).into());
        }
        let mut tx = self.db.begin().await?;
        sqlx::query!(
            "UPDATE shipments SET status = 'cancelled', next_check_at = NULL, updated_at = now() WHERE id = $1",
            row.id
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query!(
            "UPDATE orders SET status = 'paid', fulfilled_at = NULL, updated_at = now() WHERE id = $1 AND status = 'fulfilled'",
            order_id
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        tracing::info!(order_id = %order_id, shipment = %number, "EasyParcel shipment cancelled");
        Ok(())
    }
}

/// EasyParcel's "no" as a booking error: an empty wallet gets its own code.
fn refusal(e: EasyParcelError) -> BookingError {
    match e {
        EasyParcelError::Rejected(m)
            if ["balance", "credit", "insufficient"]
                .iter()
                .any(|w| m.to_lowercase().contains(w)) =>
        {
            BookingError::InsufficientBalance(m)
        }
        other => other.into(),
    }
}

fn submit_body(settings: &ShippingSettings, order: &OrderView, service_id: &str, date: Date, weight_g: i64) -> Value {
    let p = settings.parcel;
    let kg = |g: i64| g as f64 / 1000.0;
    let units: i64 = order.lines.iter().map(|l| i64::from(l.quantity)).sum::<i64>().max(1);
    let o = &settings.origin;
    let a = &order.shipping_address;
    let (sender_cc, sender_phone) = phone(&o.phone);
    let (receiver_cc, receiver_phone) = phone(&a.phone);
    let items: Vec<Value> = order
        .lines
        .iter()
        .map(|l| {
            let content = if l.sku_name.is_empty() {
                l.product_name.clone()
            } else {
                format!("{} ({})", l.product_name, l.sku_name)
            };
            json!({
                "content": content,
                // Per unit: the parcel's weight spread over its units.
                "weight": kg(weight_g / units).max(0.01),
                "length": p.length_cm, "width": p.width_cm, "height": p.height_cm,
                "currency_code": l.unit_price.currency.code(),
                "value": l.unit_price.to_decimal_string().parse::<f64>().unwrap_or(0.0),
                "quantity": l.quantity,
            })
        })
        .collect();
    json!({"shipment": [{
        "service_id": service_id,
        "collection_date": date.to_string(),
        // Our order id, so a lost answer can be matched up later.
        "reference": order.id.to_string(),
        "weight": kg(weight_g),
        "length": p.length_cm, "width": p.width_cm, "height": p.height_cm,
        "item": items,
        "sender": {
            "name": o.name, "phone_number_country_code": sender_cc, "phone_number": sender_phone,
            "address_1": o.address_1, "address_2": o.address_2, "postcode": o.postcode, "city": o.city,
            "country_code": o.country,
        },
        "receiver": {
            "name": a.name, "phone_number_country_code": receiver_cc, "phone_number": receiver_phone,
            "address_1": a.line1, "address_2": a.line2, "postcode": a.postcode, "city": a.city,
            "country_code": a.country,
        },
        // No paid extras: the shop sends its own tracking emails.
        "feature": {},
    }]})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phones_split_into_country_code_and_number() {
        assert_eq!(phone("+60 12-345 6789"), ("60".into(), "123456789".into()));
        assert_eq!(phone("012-345 6789"), ("60".into(), "123456789".into()));
        assert_eq!(phone("082 123456"), ("60".into(), "82123456".into()));
    }
}
