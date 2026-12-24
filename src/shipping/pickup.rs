//! The `pickup` adapter: shoppers collect their order from the shop's pickup
//! point, for free. Offered wherever the shopper is, and without an address;
//! where and when to collect comes from the shipping settings.

use async_trait::async_trait;
use sqlx::PgPool;

use super::{ShipmentRequest, ShippingAdapter, ShippingError, ShippingOption, settings};
use crate::money::Money;

/// The id of the one option this adapter offers.
pub const OPTION_ID: &str = "pickup:shop";

/// The pickup adapter. Offers [`OPTION_ID`] once the pickup point in the
/// shipping settings is complete.
pub struct Pickup {
    db: PgPool,
}

impl Pickup {
    /// An adapter reading the pickup point from the shipping settings in `db`.
    #[must_use]
    pub fn new(db: PgPool) -> Self {
        Self { db }
    }
}

#[async_trait]
impl ShippingAdapter for Pickup {
    fn id(&self) -> &'static str {
        "pickup"
    }

    async fn quote(&self, req: &ShipmentRequest) -> Result<Vec<ShippingOption>, ShippingError> {
        let point = settings::load(&mut *self.db.acquire().await?).await?.pickup;
        if !point.is_complete() {
            return Ok(Vec::new());
        }
        Ok(vec![ShippingOption {
            id: OPTION_ID.into(),
            adapter: self.id().into(),
            name: format!("Pick up at {}", point.name),
            price: Money::zero(req.currency),
            // Snapshotted with the order, so moving the pickup point later
            // doesn't rewrite where past orders said to collect.
            details: Some(point.details()),
            parcels: Vec::new(),
            check_parcels: false,
        }])
    }
}
