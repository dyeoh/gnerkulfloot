//! The parcels an order goes in. They're chosen at checkout (the packing its
//! shipping option was priced for), kept with the order, and each is booked
//! with a carrier on its own. Until a parcel is booked, staff can change it,
//! add another or take one away: what's packed on the day wins.

use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{
    Size,
    packing::{Parcel, ParcelKind, ParcelLine},
    shipments::{self, ShipmentView},
};
use crate::{
    catalog::{double_option, require_name},
    error::DataError,
};

/// Heavier than any courier takes; anything more is a typo.
const MAX_WEIGHT_G: i32 = 1_000_000;

/// One of an order's parcels, with its booked shipment once there is one.
#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
pub struct OrderParcel {
    pub id: Uuid,
    #[serde(flatten)]
    pub parcel: Parcel,
    /// The courier and tracking, once it's booked.
    pub shipment: Option<ShipmentView>,
}

/// Keeps the parcels chosen for a new order, in order.
pub async fn save(conn: &mut PgConnection, order_id: Uuid, parcels: &[Parcel]) -> Result<(), sqlx::Error> {
    for (position, p) in parcels.iter().enumerate() {
        sqlx::query!(
            "INSERT INTO order_parcels (id, order_id, position, kind, packaging_id, name, length_mm, width_mm, height_mm,
                                        weight_g, contents)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
            Uuid::now_v7(),
            order_id,
            i32::try_from(position).unwrap_or(i32::MAX),
            p.kind as ParcelKind,
            p.packaging_id,
            p.name,
            p.size.length_mm,
            p.size.width_mm,
            p.size.height_mm,
            p.weight_g,
            serde_json::to_value(&p.contents).expect("parcel contents serialize"),
        )
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// The order's parcels, in order, without their shipments.
pub async fn load(conn: &mut PgConnection, order_id: Uuid) -> Result<Vec<(Uuid, Parcel)>, sqlx::Error> {
    let rows = sqlx::query!(
        r#"SELECT id, kind AS "kind: ParcelKind", packaging_id, name, length_mm, width_mm, height_mm, weight_g, contents
           FROM order_parcels WHERE order_id = $1 ORDER BY position"#,
        order_id
    )
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            (
                r.id,
                Parcel {
                    kind: r.kind,
                    packaging_id: r.packaging_id,
                    name: r.name,
                    size: Size::new(r.length_mm, r.width_mm, r.height_mm),
                    weight_g: r.weight_g,
                    // Written by `save` only, so always readable.
                    contents: serde_json::from_value::<Vec<ParcelLine>>(r.contents).unwrap_or_default(),
                },
            )
        })
        .collect())
}

/// The order's parcels, in order, each with its booked shipment.
pub async fn for_order(conn: &mut PgConnection, order_id: Uuid) -> Result<Vec<OrderParcel>, sqlx::Error> {
    let parcels = load(&mut *conn, order_id).await?;
    let mut booked = shipments::booked(conn, order_id).await?;
    Ok(parcels
        .into_iter()
        .map(|(id, parcel)| OrderParcel {
            id,
            parcel,
            shipment: booked.remove(&id),
        })
        .collect())
}

/// A parcel staff add to an order.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct NewParcel {
    /// Defaults to `box`.
    #[serde(default)]
    pub kind: Option<ParcelKind>,
    /// One of the shop's flyers or boxes, if it's one.
    #[serde(default)]
    pub packaging_id: Option<Uuid>,
    /// e.g. "Box M".
    pub name: String,
    /// Outside, as the courier will measure it.
    pub size: Size,
    /// Everything in it, packaging included.
    pub weight_g: i32,
    /// What's in it: SKUs from the order.
    #[serde(default)]
    pub contents: Vec<ParcelLine>,
}

/// Partial update of a parcel not yet booked.
#[derive(Debug, Default, Deserialize, utoipa::ToSchema)]
pub struct ParcelPatch {
    pub kind: Option<ParcelKind>,
    /// `null` when it's not one of the shop's flyers or boxes any more.
    #[serde(default, deserialize_with = "double_option")]
    pub packaging_id: Option<Option<Uuid>>,
    pub name: Option<String>,
    pub size: Option<Size>,
    pub weight_g: Option<i32>,
    pub contents: Option<Vec<ParcelLine>>,
}

fn invalid(msg: impl Into<String>) -> DataError {
    DataError::InvalidInput(msg.into())
}

/// Checks a parcel and tidies its contents: one line per SKU, every SKU on
/// the order.
async fn checked(conn: &mut PgConnection, order_id: Uuid, mut p: Parcel) -> Result<Parcel, DataError> {
    p.name = require_name(&p.name).map_err(|e| invalid(e.to_string()))?;
    p.size.validate("parcel").map_err(invalid)?;
    if !(0..=MAX_WEIGHT_G).contains(&p.weight_g) {
        return Err(invalid(format!("weight_g must be between 0 and {MAX_WEIGHT_G}")));
    }
    let on_order = sqlx::query_scalar!("SELECT sku_id FROM order_lines WHERE order_id = $1", order_id)
        .fetch_all(&mut *conn)
        .await?;
    let mut lines: Vec<ParcelLine> = Vec::new();
    for line in p.contents {
        if line.quantity < 1 {
            return Err(invalid("contents quantities must be at least 1"));
        }
        if !on_order.contains(&line.sku_id) {
            return Err(invalid(format!("{} isn't on this order", line.sku_id)));
        }
        match lines.iter_mut().find(|l| l.sku_id == line.sku_id) {
            Some(l) => l.quantity = l.quantity.saturating_add(line.quantity),
            None => lines.push(line),
        }
    }
    p.contents = lines;
    // Measured from outside, longest side first, like the packer's.
    let mut d = [p.size.length_mm, p.size.width_mm, p.size.height_mm];
    d.sort_unstable_by(|a, b| b.cmp(a));
    p.size = Size::new(d[0], d[1], d[2]);
    Ok(p)
}

/// Locks the order and checks its parcels can still change.
async fn lock_order(conn: &mut PgConnection, order_id: Uuid) -> Result<(), DataError> {
    let status = sqlx::query_scalar!("SELECT status FROM orders WHERE id = $1 FOR UPDATE", order_id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(DataError::NotFound)?;
    if !["pending_payment", "paid"].contains(&status.as_str()) {
        return Err(DataError::Conflict(
            "parcels can only change before the order is sent".into(),
        ));
    }
    Ok(())
}

/// Locks a parcel of the order and checks nothing is booked or being booked for it.
async fn lock_unbooked(conn: &mut PgConnection, order_id: Uuid, parcel_id: Uuid) -> Result<Parcel, DataError> {
    sqlx::query_scalar!(
        "SELECT id FROM order_parcels WHERE id = $1 AND order_id = $2 FOR UPDATE",
        parcel_id,
        order_id
    )
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(DataError::NotFound)?;
    let live = sqlx::query_scalar!(
        "SELECT id FROM shipments WHERE parcel_id = $1 AND status IN ('booking', 'booked')",
        parcel_id
    )
    .fetch_optional(&mut *conn)
    .await?;
    if live.is_some() {
        return Err(DataError::Conflict(
            "this parcel is booked; cancel the booking first".into(),
        ));
    }
    load(conn, order_id)
        .await?
        .into_iter()
        .find(|(id, _)| *id == parcel_id)
        .map(|(_, p)| p)
        .ok_or(DataError::NotFound)
}

fn packaging_missing(e: sqlx::Error) -> DataError {
    match e {
        sqlx::Error::Database(d) if d.is_foreign_key_violation() => invalid("packaging_id isn't one of the shop's"),
        other => other.into(),
    }
}

/// Adds a parcel to an order that hasn't been sent.
///
/// # Errors
/// `NotFound` for an unknown order, `Conflict` once it's sent, `InvalidInput`
/// for a bad size or weight, or contents not on the order.
pub async fn add(db: &PgPool, order_id: Uuid, new: NewParcel) -> Result<Uuid, DataError> {
    let mut tx = db.begin().await?;
    lock_order(&mut tx, order_id).await?;
    let parcel = checked(
        &mut tx,
        order_id,
        Parcel {
            kind: new.kind.unwrap_or(ParcelKind::Box),
            packaging_id: new.packaging_id,
            name: new.name,
            size: new.size,
            weight_g: new.weight_g,
            contents: new.contents,
        },
    )
    .await?;
    let id = Uuid::now_v7();
    sqlx::query!(
        "INSERT INTO order_parcels (id, order_id, position, kind, packaging_id, name, length_mm, width_mm, height_mm,
                                    weight_g, contents)
         VALUES ($1, $2, (SELECT COALESCE(MAX(position) + 1, 0) FROM order_parcels WHERE order_id = $2),
                 $3, $4, $5, $6, $7, $8, $9, $10)",
        id,
        order_id,
        parcel.kind as ParcelKind,
        parcel.packaging_id,
        parcel.name,
        parcel.size.length_mm,
        parcel.size.width_mm,
        parcel.size.height_mm,
        parcel.weight_g,
        serde_json::to_value(&parcel.contents).expect("parcel contents serialize"),
    )
    .execute(&mut *tx)
    .await
    .map_err(packaging_missing)?;
    tx.commit().await?;
    Ok(id)
}

/// Changes a parcel that isn't booked.
///
/// # Errors
/// As [`add`], and `Conflict` while it's booked.
pub async fn update(db: &PgPool, order_id: Uuid, parcel_id: Uuid, patch: ParcelPatch) -> Result<(), DataError> {
    let mut tx = db.begin().await?;
    lock_order(&mut tx, order_id).await?;
    let mut p = lock_unbooked(&mut tx, order_id, parcel_id).await?;
    if let Some(kind) = patch.kind {
        p.kind = kind;
    }
    if let Some(packaging_id) = patch.packaging_id {
        p.packaging_id = packaging_id;
    }
    if let Some(name) = patch.name {
        p.name = name;
    }
    if let Some(size) = patch.size {
        p.size = size;
    }
    if let Some(weight_g) = patch.weight_g {
        p.weight_g = weight_g;
    }
    if let Some(contents) = patch.contents {
        p.contents = contents;
    }
    let p = checked(&mut tx, order_id, p).await?;
    sqlx::query!(
        "UPDATE order_parcels SET kind = $2, packaging_id = $3, name = $4, length_mm = $5, width_mm = $6,
           height_mm = $7, weight_g = $8, contents = $9, updated_at = now()
         WHERE id = $1",
        parcel_id,
        p.kind as ParcelKind,
        p.packaging_id,
        p.name,
        p.size.length_mm,
        p.size.width_mm,
        p.size.height_mm,
        p.weight_g,
        serde_json::to_value(&p.contents).expect("parcel contents serialize"),
    )
    .execute(&mut *tx)
    .await
    .map_err(packaging_missing)?;
    tx.commit().await?;
    Ok(())
}

/// Takes away a parcel that has never been booked.
///
/// # Errors
/// `NotFound`, or `Conflict` once it's sent or has been booked (its
/// bookings, even cancelled ones, are kept: change it instead).
pub async fn remove(db: &PgPool, order_id: Uuid, parcel_id: Uuid) -> Result<(), DataError> {
    let mut tx = db.begin().await?;
    lock_order(&mut tx, order_id).await?;
    lock_unbooked(&mut tx, order_id, parcel_id).await?;
    let booked_before = sqlx::query_scalar!("SELECT id FROM shipments WHERE parcel_id = $1 LIMIT 1", parcel_id)
        .fetch_optional(&mut *tx)
        .await?;
    if booked_before.is_some() {
        return Err(DataError::Conflict(
            "this parcel has been booked before, so its record stays; change it instead".into(),
        ));
    }
    sqlx::query!("DELETE FROM order_parcels WHERE id = $1", parcel_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}
