//! Following EasyParcel shipments until they're delivered, and finding out
//! what happened to bookings whose answer was lost.
//!
//! The worker's sweep asks EasyParcel about booked shipments every half hour
//! (sooner when a webhook says something changed) and records the tracking
//! status and its history. EasyParcel's webhooks carry no signature, so a
//! webhook only moves a shipment's next check forward: what's recorded always
//! comes from asking EasyParcel's API, never from the webhook's body.

use serde::Deserialize;
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

use super::{EasyParcel, EasyParcelError, booking::Booked};
use crate::{
    jobs::{self, Job},
    mail::OrderEmail,
};

/// Asked about per pass, at most; EasyParcel's tracking takes up to 100 AWBs.
const BATCH: i64 = 100;
const CANCELLED: i32 = 0;
const DELIVERED: i32 = 5;
/// Cancelled, delivered, returned: nothing more will happen.
const FINAL: [i32; 3] = [CANCELLED, DELIVERED, 6];

#[derive(Deserialize)]
struct Tracking {
    #[serde(default)]
    results: Vec<Tracked>,
}

#[derive(Deserialize)]
struct Tracked {
    status: String,
    awb_number: Option<String>,
    latest_shipment_status_code: Option<i32>,
    latest_tracking_status: Option<String>,
    latest_event_date: Option<String>,
    #[serde(default)]
    status_log: Vec<Event>,
}

#[derive(Deserialize)]
#[expect(clippy::struct_field_names, reason = "the fields are EasyParcel's JSON names")]
struct Event {
    event_date: Option<String>,
    shipment_status_code: Option<i32>,
    tracking_status: Option<String>,
    location: Option<String>,
}

#[derive(Deserialize)]
#[expect(clippy::struct_field_names, reason = "the fields are EasyParcel's JSON names")]
struct Details {
    shipment_number: Option<String>,
    order_number: Option<String>,
    shipment_details: ShipmentDetails,
    #[serde(default)]
    courier: Option<Value>,
}

#[derive(Deserialize)]
struct ShipmentDetails {
    shipment_status_code: Option<i32>,
    shipment_status: Option<String>,
    awb_number: Option<String>,
    awb_url: Option<String>,
    tracking_url: Option<String>,
    reference: Option<String>,
}

fn when(text: Option<&str>) -> Option<OffsetDateTime> {
    text.and_then(|t| OffsetDateTime::parse(t, &Rfc3339).ok())
}

impl EasyParcel {
    /// One tracking pass. Returns how many shipments EasyParcel was asked about.
    ///
    /// # Errors
    /// Database errors; EasyParcel being unreachable just leaves the shipments
    /// for the next pass.
    pub async fn refresh_due(&self) -> Result<usize, EasyParcelError> {
        self.resolve_unconfirmed().await?;
        // Claimed by pushing the next check out, so other instances skip them.
        let due = sqlx::query!(
            "UPDATE shipments SET next_check_at = now() + interval '30 minutes'
             WHERE id IN (
                 SELECT id FROM shipments
                 WHERE adapter = 'easyparcel' AND status = 'booked' AND next_check_at <= now()
                 ORDER BY next_check_at LIMIT $1
                 FOR UPDATE SKIP LOCKED
             )
             RETURNING id, order_id, shipment_number, awb_number",
            BATCH
        )
        .fetch_all(&self.db)
        .await?;
        if due.is_empty() {
            return Ok(0);
        }

        // No tracking number yet: the shipment's details may have one now.
        for s in due.iter().filter(|s| s.awb_number.is_none()) {
            let Some(number) = &s.shipment_number else { continue };
            match self.details(number).await {
                Ok(Some(d)) => {
                    let sd = &d.shipment_details;
                    if let Some(awb) = &sd.awb_number {
                        self.record_awb(s.id, s.order_id, awb, sd.awb_url.as_deref(), sd.tracking_url.as_deref())
                            .await?;
                    }
                    if let (Some(code), Some(status)) = (sd.shipment_status_code, &sd.shipment_status) {
                        self.record_status(s.id, code, status, None, &[]).await?;
                    }
                }
                Ok(None) => tracing::warn!(shipment = %number, "EasyParcel doesn't know this shipment"),
                Err(EasyParcelError::Database(e)) => return Err(e.into()),
                Err(e) => tracing::warn!(error = %e, "couldn't ask EasyParcel about a shipment"),
            }
        }

        let awbs: Vec<&str> = due.iter().filter_map(|s| s.awb_number.as_deref()).collect();
        if !awbs.is_empty() {
            match self
                .call::<Tracking>(
                    reqwest::Method::POST,
                    "/shipment/tracking_status",
                    Some(&json!({"awb_numbers": awbs})),
                )
                .await
            {
                Ok(tracking) => {
                    for t in tracking.results.iter().filter(|t| t.status == "success") {
                        let Some(s) = due
                            .iter()
                            .find(|s| s.awb_number.is_some() && s.awb_number == t.awb_number)
                        else {
                            continue;
                        };
                        let (Some(code), Some(status)) = (t.latest_shipment_status_code, &t.latest_tracking_status)
                        else {
                            continue;
                        };
                        self.record_status(s.id, code, status, when(t.latest_event_date.as_deref()), &t.status_log)
                            .await?;
                    }
                }
                Err(EasyParcelError::Database(e)) => return Err(e.into()),
                Err(e) => tracing::warn!(error = %e, "couldn't get tracking from EasyParcel"),
            }
        }
        Ok(due.len())
    }

    async fn details(&self, shipment_number: &str) -> Result<Option<Details>, EasyParcelError> {
        match self
            .call::<Vec<Details>>(
                reqwest::Method::POST,
                "/shipment/details",
                Some(&json!({"shipment_number": shipment_number})),
            )
            .await
        {
            Ok(found) => Ok(found.into_iter().next()),
            // EasyParcel answers "No Order with shipment_number … found" as a refusal.
            Err(EasyParcelError::Rejected(m)) if m.to_lowercase().contains("found") => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Stores a newly assigned tracking number, and emails the shopper the first time.
    async fn record_awb(
        &self,
        shipment_id: Uuid,
        order_id: Uuid,
        awb: &str,
        awb_url: Option<&str>,
        tracking_url: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.db.begin().await?;
        let first = sqlx::query_scalar!(
            "UPDATE shipments SET awb_number = $2, awb_url = COALESCE($3, awb_url),
               tracking_url = COALESCE($4, tracking_url), updated_at = now()
             WHERE id = $1 AND awb_number IS NULL RETURNING id",
            shipment_id,
            awb,
            awb_url,
            tracking_url,
        )
        .fetch_optional(&mut *tx)
        .await?;
        if first.is_some() {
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

    /// Records the latest tracking status and its history. Harmless to repeat.
    ///
    /// A shipment EasyParcel says is cancelled is cancelled here too, and its
    /// order goes back to paid, as [`EasyParcel::cancel`] does. That covers a
    /// cancellation whose answer was lost: EasyParcel refunded the parcel, and
    /// without this it would stay `booked` and could never be booked again.
    async fn record_status(
        &self,
        shipment_id: Uuid,
        code: i32,
        status: &str,
        at: Option<OffsetDateTime>,
        log: &[Event],
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.db.begin().await?;
        sqlx::query!(
            "UPDATE shipments SET tracking_status_code = $2, tracking_status = $3,
               delivered_at = CASE WHEN $2::INTEGER = $4::INTEGER THEN COALESCE(delivered_at, $5, now()) ELSE delivered_at END,
               next_check_at = CASE WHEN $2::INTEGER = ANY($6::INTEGER[]) THEN NULL ELSE next_check_at END,
               updated_at = now()
             WHERE id = $1",
            shipment_id,
            code,
            status,
            DELIVERED,
            at,
            &FINAL[..],
        )
        .execute(&mut *tx)
        .await?;
        for e in log {
            let (Some(code), Some(status), Some(at)) = (
                e.shipment_status_code,
                &e.tracking_status,
                when(e.event_date.as_deref()),
            ) else {
                continue;
            };
            sqlx::query!(
                "INSERT INTO shipment_events (shipment_id, status_code, status, occurred_at, location)
                 VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
                shipment_id,
                code,
                status,
                at,
                e.location,
            )
            .execute(&mut *tx)
            .await?;
        }
        if code == CANCELLED {
            let order_id = sqlx::query_scalar!(
                "UPDATE shipments SET status = 'cancelled', updated_at = now()
                 WHERE id = $1 AND status = 'booked' RETURNING order_id",
                shipment_id
            )
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(order_id) = order_id {
                super::booking::reopen_if_unsent(&mut tx, order_id).await?;
                tracing::info!(order_id = %order_id, "EasyParcel says a shipment was cancelled");
            }
        }
        tx.commit().await
    }

    /// Bookings whose answer was lost stay `booking`. After five minutes, look
    /// for them among EasyParcel's recent shipments, by our shipment's id in
    /// `reference`. Found: booked. Not found after half an hour, in a pass
    /// where every recent shipment could be read: failed, so staff can book
    /// again.
    async fn resolve_unconfirmed(&self) -> Result<(), EasyParcelError> {
        #[derive(Deserialize)]
        struct Listed {
            shipment_number: String,
        }
        let stuck = sqlx::query!(
            "UPDATE shipments SET updated_at = now()
             WHERE id IN (
                 SELECT id FROM shipments
                 WHERE adapter = 'easyparcel' AND status = 'booking' AND updated_at < now() - interval '5 minutes'
                 LIMIT 20 FOR UPDATE SKIP LOCKED
             )
             RETURNING id, order_id, created_at",
        )
        .fetch_all(&self.db)
        .await?;
        if stuck.is_empty() {
            return Ok(());
        }
        // EasyParcel's list ignores filters and doesn't include the reference, so
        // look at the recent shipments we don't already know.
        let listed: Vec<Listed> = match self
            .call(reqwest::Method::POST, "/shipment/list", Some(&json!({})))
            .await
        {
            Ok(l) => l,
            Err(EasyParcelError::Database(e)) => return Err(e.into()),
            Err(e) => {
                tracing::warn!(error = %e, "couldn't list EasyParcel shipments");
                return Ok(());
            }
        };
        let numbers: Vec<String> = listed.into_iter().map(|l| l.shipment_number).collect();
        let known = sqlx::query_scalar!(
            r#"SELECT shipment_number AS "n!" FROM shipments WHERE shipment_number = ANY($1)"#,
            &numbers
        )
        .fetch_all(&self.db)
        .await?;
        let mut found = Vec::new();
        // Whether every unknown shipment could be read. If one couldn't, it may
        // be the booking we're looking for, so "not found" proves nothing yet.
        let mut looked_at_all = true;
        for number in numbers.iter().filter(|n| !known.contains(n)) {
            match self.details(number).await {
                Ok(Some(d)) => found.push(d),
                Ok(None) => {}
                Err(EasyParcelError::Database(e)) => return Err(e.into()),
                Err(e) => {
                    tracing::warn!(error = %e, shipment_number = %number, "couldn't read an EasyParcel shipment");
                    looked_at_all = false;
                }
            }
        }
        for s in stuck {
            let reference = s.id.to_string();
            match found
                .iter()
                .find(|d| d.shipment_details.reference.as_deref() == Some(&reference))
            {
                Some(d) => {
                    let sd = &d.shipment_details;
                    let courier = d
                        .courier
                        .as_ref()
                        .and_then(|c| c["courier_name"].as_str())
                        .unwrap_or_default()
                        .to_owned();
                    self.record_booked(
                        s.id,
                        s.order_id,
                        Booked {
                            carrier_order_number: d.order_number.clone(),
                            shipment_number: d.shipment_number.clone(),
                            courier_name: courier,
                            awb_number: sd.awb_number.clone(),
                            awb_url: sd.awb_url.clone(),
                            tracking_url: sd.tracking_url.clone(),
                            cost: None,
                        },
                    )
                    .await?;
                    tracing::info!(order_id = %s.order_id, "found a booking whose answer was lost");
                }
                // Failing a booking lets staff book the parcel again, which pays
                // for it again. Only do it after a pass that saw everything.
                None if looked_at_all && OffsetDateTime::now_utc() - s.created_at > time::Duration::minutes(30) => {
                    sqlx::query!(
                        "UPDATE shipments SET status = 'failed', failure = $2, updated_at = now() WHERE id = $1 AND status = 'booking'",
                        s.id,
                        "EasyParcel has no record of this booking",
                    )
                    .execute(&self.db)
                    .await?;
                    tracing::warn!(order_id = %s.order_id, "a booking whose answer was lost never reached EasyParcel");
                }
                None => {}
            }
        }
        Ok(())
    }

    /// A webhook said a shipment changed: check it on the next pass. The body
    /// is only used to find the shipment, since EasyParcel doesn't sign it.
    /// A body naming no shipment we know is ignored.
    ///
    /// # Errors
    /// Only database errors.
    pub async fn webhook_hint(&self, body: &Value) -> Result<(), sqlx::Error> {
        let field = |k: &str| {
            body.get(k)
                .or_else(|| body.get("data").and_then(|d| d.get(k)))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        let (number, awb) = (field("shipment_number"), field("awb_number"));
        if number.is_none() && awb.is_none() {
            return Ok(());
        }
        sqlx::query!(
            "UPDATE shipments SET next_check_at = now()
             WHERE adapter = 'easyparcel' AND status = 'booked' AND next_check_at IS NOT NULL
               AND (shipment_number = $1 OR awb_number = $2)",
            number,
            awb,
        )
        .execute(&self.db)
        .await?;
        Ok(())
    }
}
