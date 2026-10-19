//! The parcels an order goes in. They're chosen at checkout (the packing its
//! shipping option was priced for), kept with the order, and each is booked
//! with a carrier on its own.

use serde::Serialize;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{
    Size,
    packing::{Parcel, ParcelKind, ParcelLine},
    shipments::{self, ShipmentView},
};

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
