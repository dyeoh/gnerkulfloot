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
pub mod packagings;
pub mod packing;
pub mod parcels;
pub mod pickup;
pub mod settings;
pub mod shipments;
pub mod suggest;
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

use crate::{
    config::ShippingConfig,
    error::DataError,
    money::Money,
    regions::{self, UnknownState},
};

/// Where a parcel is going, as much as rate lookup needs.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
pub struct Destination {
    /// ISO 3166-1 alpha-2, e.g. `MY`.
    pub country: String,
    /// State or province, e.g. `Sabah`. For a country listed by
    /// `GET /v1/regions` it must be one of its states (by name, any case, or
    /// a common alternative name such as `Pulau Pinang`); empty means the
    /// whole country.
    #[serde(default)]
    pub state: String,
    /// Postal code; some carriers price by it.
    #[serde(default)]
    pub postcode: String,
}

/// Why a [`Destination`] can't be used. Both messages are fit to show the
/// person who typed it.
#[derive(Debug, thiserror::Error)]
pub enum DestinationError {
    /// The country isn't two ASCII letters.
    #[error("country must be a two-letter ISO code, e.g. MY")]
    Country,
    /// The state isn't one of its country's.
    #[error(transparent)]
    State(#[from] UnknownState),
}

impl From<DestinationError> for DataError {
    fn from(err: DestinationError) -> Self {
        match err {
            DestinationError::Country => DataError::InvalidInput(err.to_string()),
            DestinationError::State(e) => DataError::UnknownState(e),
        }
    }
}

impl Destination {
    /// Trims and uppercases, checks the country code looks right, and puts a
    /// known state in its one stored form (see [`regions::canonical_state`]).
    /// Compare destinations only in this form.
    ///
    /// ```
    /// use gnerkulfloot::shipping::Destination;
    ///
    /// let d = Destination { country: "my".into(), state: "Pulau Pinang".into(), postcode: "10200".into() };
    /// assert_eq!(d.normalized().unwrap().state, "PENANG");
    /// ```
    ///
    /// # Errors
    /// [`DestinationError::Country`] when `country` isn't two ASCII letters,
    /// [`DestinationError::State`] when the country has a state list and
    /// `state` isn't on it.
    pub fn normalized(&self) -> Result<Destination, DestinationError> {
        let country = self.country.trim().to_ascii_uppercase();
        if country.len() != 2 || !country.chars().all(|c| c.is_ascii_alphabetic()) {
            return Err(DestinationError::Country);
        }
        Ok(Destination {
            state: regions::canonical_state(&country, &self.state)?,
            country,
            postcode: self.postcode.trim().to_uppercase(),
        })
    }
}

/// How big something is, in millimetres: an item as sold, a box, a parcel.
///
/// Which side is which matters only for display: packing turns things to fit.
/// Check input with [`Size::validate`].
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord, utoipa::ToSchema)]
pub struct Size {
    /// Length in millimetres.
    pub length_mm: i32,
    /// Width in millimetres.
    pub width_mm: i32,
    /// Height in millimetres.
    pub height_mm: i32,
}

/// Grams as kilograms, for couriers' APIs and reports, which use kg.
///
/// ```
/// assert_eq!(gnerkulfloot::shipping::kilograms(1250), 1.25);
/// ```
#[must_use]
pub fn kilograms(grams: i64) -> f64 {
    // Exact for any weight under 2^53 g (nine billion tonnes).
    #[expect(clippy::cast_precision_loss, reason = "parcel weights are far below 2^53 g")]
    let grams = grams as f64;
    grams / 1000.0
}

impl Size {
    /// Nothing measures more than this; anything bigger is a typo.
    pub const MAX_MM: i32 = 3000;

    /// A size from its three sides in millimetres. Doesn't validate.
    #[must_use]
    pub const fn new(length_mm: i32, width_mm: i32, height_mm: i32) -> Self {
        Size {
            length_mm,
            width_mm,
            height_mm,
        }
    }

    /// Checks every side is between 1 mm and [`Self::MAX_MM`].
    ///
    /// # Errors
    /// A sentence saying what's wrong, naming `what`.
    pub fn validate(&self, what: &str) -> Result<(), String> {
        if [self.length_mm, self.width_mm, self.height_mm]
            .iter()
            .all(|d| (1..=Self::MAX_MM).contains(d))
        {
            Ok(())
        } else {
            Err(format!("{what} sides must be between 1 and {} mm", Self::MAX_MM))
        }
    }

    /// Volume in cubic millimetres; i64, so the largest valid size can't overflow.
    #[must_use]
    pub fn volume_mm3(&self) -> i64 {
        i64::from(self.length_mm) * i64::from(self.width_mm) * i64::from(self.height_mm)
    }

    /// What couriers charge a parcel this size as, in grams, if it's heavier
    /// than it actually weighs: L × W × H in cm ÷ 5000, in kg.
    #[must_use]
    pub fn volumetric_weight_g(&self) -> i64 {
        // cm³ / 5000 kg = mm³ / 5_000_000 kg = mm³ / 5_000 g, rounded up.
        (self.volume_mm3() + 4_999) / 5_000
    }
}

/// What an adapter needs to price a shipment.
#[derive(Clone, Debug)]
pub struct ShipmentRequest {
    /// The order's currency; options must be priced in it.
    pub currency: Currency,
    /// Where it's going, already [`Destination::normalized`].
    pub destination: Destination,
    /// What the items weigh together, for rates by weight.
    pub weight_g: i64,
    /// Order subtotal, for free-shipping thresholds.
    pub subtotal: Money,
    /// The ways the items can be packed ([`packing::plans`]). An adapter that
    /// prices parcels picks one per option and says which in its `parcels`.
    pub plans: Vec<packing::Plan>,
}

/// One way to ship an order, with its price.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
pub struct ShippingOption {
    /// Stable id the client sends back to choose this option.
    pub id: String,
    /// Which adapter offered it: `flat_rate`, `easyparcel` or `pickup`.
    pub adapter: String,
    /// Shown to the shopper, e.g. "J&T Express (3 days)".
    pub name: String,
    /// What the shopper pays for shipping, in the order's currency.
    pub price: Money,
    /// More for the shopper, e.g. where and when to pick up.
    #[serde(default)]
    pub details: Option<String>,
    /// The parcels it's priced for, and what goes in each. Empty for pickup.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parcels: Vec<packing::Parcel>,
    /// A big order, or one in more parcels than the shop's
    /// `check_parcels_over`: staff check its parcels before booking, and may
    /// change them. A storefront can say so.
    #[serde(default)]
    pub check_parcels: bool,
}

impl ShippingOption {
    /// Whether the shopper collects it, so there's nothing to deliver.
    #[must_use]
    pub fn is_pickup(&self) -> bool {
        self.adapter == "pickup"
    }
}

/// Why an adapter couldn't quote.
#[derive(Debug, thiserror::Error)]
pub enum ShippingError {
    /// Reading rates or settings failed.
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    /// The carrier couldn't be reached or refused; the message says which.
    #[error("shipping provider error: {0}")]
    Provider(String),
}

/// A way of shipping orders: our own flat rates, a carrier, or pickup.
///
/// Implement it for a new carrier, then build it in [`from_config`]
/// (AGENTS.md, "Adapters behind traits"). Option ids must start with
/// `id()` and a colon, so checkout can find an option again by its id.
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
/// cheapest first. A delivery whose adapter doesn't price parcels (flat rates)
/// goes in the packing most likely cheapest.
///
/// # Errors
/// The first adapter's error stops the whole quote.
pub async fn quote_all(
    adapters: &[Arc<dyn ShippingAdapter>],
    methods: &[ShippingMethod],
    req: &ShipmentRequest,
) -> Result<Vec<ShippingOption>, ShippingError> {
    let mut options = Vec::new();
    for adapter in adapters.iter().filter(|a| methods.iter().any(|m| m.id() == a.id())) {
        options.extend(adapter.quote(req).await?);
    }
    let guess = packing::best_guess(&req.plans)
        .map(|p| p.parcels.clone())
        .unwrap_or_default();
    for o in options.iter_mut().filter(|o| !o.is_pickup() && o.parcels.is_empty()) {
        o.parcels.clone_from(&guess);
    }
    options.sort_by(|a, b| a.price.amount.cmp(&b.price.amount).then_with(|| a.name.cmp(&b.name)));
    Ok(options)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volumetric_weight_is_cubic_cm_over_5000() {
        assert_eq!(Size::new(300, 200, 150).volumetric_weight_g(), 1800);
        assert_eq!(Size::new(1, 1, 1).volumetric_weight_g(), 1, "rounded up");
        assert!(Size::new(1, 1, 1).validate("box").is_ok());
        assert!(Size::new(0, 1, 1).validate("box").is_err());
        assert!(Size::new(1, 1, Size::MAX_MM + 1).validate("box").is_err());
    }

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
        assert!(matches!(bad.normalized(), Err(DestinationError::Country)));
        let typo = Destination {
            country: "MY".into(),
            state: "Selangr".into(),
            postcode: String::new(),
        };
        assert!(matches!(typo.normalized(), Err(DestinationError::State(_))));
        let elsewhere = Destination {
            country: "sg".into(),
            state: " anywhere ".into(),
            postcode: String::new(),
        };
        assert_eq!(elsewhere.normalized().unwrap().state, "ANYWHERE");
    }
}
