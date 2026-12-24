//! An order's parcels as booked with a carrier: the record of what was
//! booked, what it cost, its label and where it is. Each parcel is booked on
//! its own. Shoppers see the courier and
//! tracking; staff also see the label and the cost.

use std::collections::HashMap;

use iso_currency::Currency;
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::money::Money;

/// Mirrors the `shipments.status` check constraint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, sqlx::Type, utoipa::ToSchema)]
#[sqlx(type_name = "text", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum ShipmentStatus {
    /// Asked the carrier; its answer isn't recorded yet, and the booking may
    /// have gone through. Resolved by asking the carrier, never by booking again.
    Booking,
    /// The carrier took it: it has a shipment number, and usually a label.
    Booked,
    /// The carrier refused; booking again is fine.
    Failed,
    /// Cancelled with the carrier, which refunded it; the parcel can be
    /// booked again.
    Cancelled,
}

/// A booked parcel's courier and tracking, as the shopper sees it.
#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
pub struct ShipmentView {
    /// e.g. "J&T Express".
    pub courier: String,
    /// The tracking (AWB) number, once the carrier has assigned one.
    pub tracking_number: Option<String>,
    /// The carrier's tracking page.
    pub tracking_url: Option<String>,
    /// The latest tracking status, e.g. "Delivery In Transit".
    pub status: Option<String>,
    /// When the carrier reported it delivered; null until then.
    #[serde(with = "time::serde::rfc3339::option")]
    pub delivered_at: Option<OffsetDateTime>,
    /// Where it's been, oldest first.
    pub events: Vec<ShipmentEvent>,
}

/// One step in a shipment's tracking history.
#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
pub struct ShipmentEvent {
    /// e.g. "Collected", "Delivery In Transit".
    pub status: String,
    /// Where it happened, when the carrier says, e.g. "Kuching Hub".
    pub location: Option<String>,
    /// When it happened, as the carrier reported it.
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
}

/// A shipment as staff see it: every attempt, with the label and the cost.
#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
pub struct AdminShipment {
    /// Our id for this booking attempt; also sent to the carrier as its
    /// reference.
    pub id: Uuid,
    /// The parcel it's for, one of the order's `parcels`.
    pub parcel_id: Uuid,
    /// The carrier integration it was booked through, e.g. `easyparcel`.
    pub adapter: String,
    /// Where the booking stands.
    pub status: ShipmentStatus,
    /// The carrier's id for the service chosen.
    pub service_id: String,
    /// The service as the carrier names it, e.g. "J&T Express (Pick-up)".
    pub service_name: String,
    /// The courier company, e.g. "J&T Express".
    pub courier_name: String,
    /// The carrier's reason, when it refused.
    pub failure: Option<String>,
    /// The carrier's id for the booking, once booked; what cancelling and
    /// support use.
    pub shipment_number: Option<String>,
    /// The tracking (AWB) number on the label, once assigned.
    pub tracking_number: Option<String>,
    /// The printable label (PDF).
    pub label_url: Option<String>,
    /// The carrier's tracking page.
    pub tracking_url: Option<String>,
    /// What the carrier charged.
    pub cost: Option<Money>,
    /// `YYYY-MM-DD`.
    #[schema(example = "2026-10-16")]
    pub collection_date: String,
    /// The carrier's code for the latest tracking status.
    pub tracking_status_code: Option<i32>,
    /// The latest tracking status in words, e.g. "Delivery In Transit".
    pub tracking_status: Option<String>,
    /// When the carrier reported it delivered.
    #[serde(with = "time::serde::rfc3339::option")]
    pub delivered_at: Option<OffsetDateTime>,
    /// Email of the staff member who booked it.
    pub booked_by: Option<String>,
    /// When the carrier confirmed the booking.
    #[serde(with = "time::serde::rfc3339::option")]
    pub booked_at: Option<OffsetDateTime>,
    /// When the booking was asked for.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// Every shipment for an order, newest first, failed and cancelled ones
/// included, for staff.
///
/// # Errors
/// Only database errors.
pub async fn for_order(conn: &mut PgConnection, order_id: Uuid) -> Result<Vec<AdminShipment>, sqlx::Error> {
    let rows = sqlx::query!(
        r#"SELECT s.id, s.parcel_id, s.adapter, s.status AS "status: ShipmentStatus", s.service_id, s.service_name, s.courier_name,
                  s.failure, s.shipment_number, s.awb_number, s.awb_url, s.tracking_url, s.cost_amount, s.cost_currency,
                  s.collection_date, s.tracking_status_code, s.tracking_status, s.delivered_at, u.email AS "booked_by?",
                  s.booked_at, s.created_at
           FROM shipments s LEFT JOIN users u ON u.id = s.booked_by
           WHERE s.order_id = $1 ORDER BY s.created_at DESC"#,
        order_id
    )
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| AdminShipment {
            id: r.id,
            parcel_id: r.parcel_id,
            adapter: r.adapter,
            status: r.status,
            service_id: r.service_id,
            service_name: r.service_name,
            courier_name: r.courier_name,
            failure: r.failure,
            shipment_number: r.shipment_number,
            tracking_number: r.awb_number,
            label_url: r.awb_url,
            tracking_url: r.tracking_url,
            cost: r
                .cost_amount
                .zip(r.cost_currency.as_deref().and_then(|c| Currency::from_code(c.trim())))
                .map(|(a, c)| Money::new(a, c)),
            collection_date: r.collection_date.to_string(),
            tracking_status_code: r.tracking_status_code,
            tracking_status: r.tracking_status,
            delivered_at: r.delivered_at,
            booked_by: r.booked_by,
            booked_at: r.booked_at,
            created_at: r.created_at,
        })
        .collect())
}

/// The order's booked shipments, as the shopper sees them, by parcel id.
/// Parcels not booked yet are missing from the map.
///
/// # Errors
/// Only database errors.
pub async fn booked(conn: &mut PgConnection, order_id: Uuid) -> Result<HashMap<Uuid, ShipmentView>, sqlx::Error> {
    let rows = sqlx::query!(
        r#"SELECT id, parcel_id, CASE WHEN service_name <> '' THEN service_name ELSE courier_name END AS "courier!",
                  awb_number, tracking_url, tracking_status, delivered_at
           FROM shipments WHERE order_id = $1 AND status = 'booked'"#,
        order_id
    )
    .fetch_all(&mut *conn)
    .await?;
    let ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
    let events = sqlx::query!(
        r#"SELECT shipment_id, status, location, occurred_at FROM shipment_events
           WHERE shipment_id = ANY($1) ORDER BY occurred_at, status_code"#,
        &ids
    )
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|s| {
            let view = ShipmentView {
                courier: s.courier,
                tracking_number: s.awb_number,
                tracking_url: s.tracking_url,
                status: s.tracking_status,
                delivered_at: s.delivered_at,
                events: events
                    .iter()
                    .filter(|e| e.shipment_id == s.id)
                    .map(|e| ShipmentEvent {
                        status: e.status.clone(),
                        location: e.location.clone(),
                        at: e.occurred_at,
                    })
                    .collect(),
            };
            (s.parcel_id, view)
        })
        .collect())
}
