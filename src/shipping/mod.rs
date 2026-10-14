//! Shipping: the `ShippingAdapter` trait every carrier integration
//! implements, and the address types checkout uses.
//!
//! Checkout asks every enabled adapter for options and merges them. Option ids
//! are prefixed with the adapter's id (`flat_rate:…`), so an order can be
//! re-quoted and its chosen option found again without trusting the client's
//! price.

pub mod compare;
pub mod easyparcel;
mod flat_rate;
pub mod pickup;
pub mod settings;
pub mod shipments;
pub mod subdivisions;
pub mod zones;

use std::sync::Arc;

use async_trait::async_trait;
use iso_currency::Currency;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

pub use easyparcel::EasyParcel;
pub use flat_rate::FlatRate;
pub use pickup::Pickup;
pub use settings::ShippingMethod;

use crate::{config::ShippingConfig, money::Money};

/// Where a parcel is going, as much as rate lookup needs.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
pub struct Destination {
    /// ISO 3166-1 alpha-2, e.g. `MY`.
    pub country: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub postcode: String,
}

impl Destination {
    /// Uppercases and trims, and checks the country code looks right.
    pub fn normalized(&self) -> Result<Destination, String> {
        let country = self.country.trim().to_ascii_uppercase();
        if country.len() != 2 || !country.chars().all(|c| c.is_ascii_alphabetic()) {
            return Err("country must be a two-letter ISO code, e.g. MY".into());
        }
        Ok(Destination {
            country,
            state: self.state.trim().to_uppercase(),
            postcode: self.postcode.trim().to_uppercase(),
        })
    }
}

/// What an adapter needs to price a shipment.
#[derive(Clone, Debug)]
pub struct ShipmentRequest {
    pub currency: Currency,
    pub destination: Destination,
    pub weight_g: i64,
    /// Order subtotal, for free-shipping thresholds.
    pub subtotal: Money,
}

/// One way to ship an order, with its price.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
pub struct ShippingOption {
    /// Stable id the client sends back to choose this option.
    pub id: String,
    pub adapter: String,
    pub name: String,
    pub price: Money,
    /// More for the shopper, e.g. where and when to pick up.
    #[serde(default)]
    pub details: Option<String>,
}

impl ShippingOption {
    /// Whether the shopper collects it, so there's nothing to deliver.
    pub fn is_pickup(&self) -> bool {
        self.adapter == "pickup"
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ShippingError {
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error("shipping provider error: {0}")]
    Provider(String),
}

#[async_trait]
pub trait ShippingAdapter: Send + Sync {
    /// Short id, used as the prefix of this adapter's option ids.
    fn id(&self) -> &'static str;

    /// Options for this shipment, empty when the adapter can't ship it
    /// (destination not covered, no rate in this currency, too heavy).
    async fn quote(&self, req: &ShipmentRequest) -> Result<Vec<ShippingOption>, ShippingError>;
}

/// What shipping config sets up.
pub struct Shipping {
    /// `None` unless `[shipping.easyparcel]` is configured.
    pub easyparcel: Option<Arc<EasyParcel>>,
    /// Every adapter this server can use; checkout asks the ones switched on.
    pub adapters: Vec<Arc<dyn ShippingAdapter>>,
}

/// Builds every adapter this server can use: flat rates and pickup always,
/// EasyParcel when its section is configured. Which of them checkout asks is the
/// `methods` shipping setting.
///
/// # Errors
/// Fails if EasyParcel's `token_key` is bad.
pub fn from_config(cfg: &ShippingConfig, db: &PgPool, public_url: Option<&str>) -> anyhow::Result<Shipping> {
    let easyparcel = cfg
        .easyparcel
        .clone()
        .map(|c| EasyParcel::new(db.clone(), c, public_url).map(Arc::new))
        .transpose()?;
    let mut adapters: Vec<Arc<dyn ShippingAdapter>> =
        vec![Arc::new(FlatRate::new(db.clone())), Arc::new(Pickup::new(db.clone()))];
    if let Some(ep) = &easyparcel {
        adapters.push(ep.clone());
    }
    Ok(Shipping { easyparcel, adapters })
}

/// Asks the adapters for the switched-on `methods` and merges their options,
/// cheapest first.
pub async fn quote_all(
    adapters: &[Arc<dyn ShippingAdapter>],
    methods: &[ShippingMethod],
    req: &ShipmentRequest,
) -> Result<Vec<ShippingOption>, ShippingError> {
    let mut options = Vec::new();
    for adapter in adapters.iter().filter(|a| methods.iter().any(|m| m.id() == a.id())) {
        options.extend(adapter.quote(req).await?);
    }
    options.sort_by(|a, b| a.price.amount.cmp(&b.price.amount).then_with(|| a.name.cmp(&b.name)));
    Ok(options)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destinations_normalize() {
        let d = Destination {
            country: " my ".into(),
            state: "sabah".into(),
            postcode: "88000 ".into(),
        };
        let n = d.normalized().unwrap();
        assert_eq!(
            (n.country.as_str(), n.state.as_str(), n.postcode.as_str()),
            ("MY", "SABAH", "88000")
        );
        let bad = Destination {
            country: "Malaysia".into(),
            state: String::new(),
            postcode: String::new(),
        };
        assert!(bad.normalized().is_err());
    }
}
