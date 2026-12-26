//! Checkout: pricing a basket ([`quote`]), placing orders that hold stock
//! ([`orders`], [`inventory`]), and releasing that stock when an unpaid order
//! expires or is cancelled.
//!
//! Prices, shipping and tax always come from the server. A client sends only
//! SKU ids, quantities, an address and a chosen shipping option; placing an
//! order re-runs the quote, so a tampered client can't change what it pays.

pub mod inventory;
pub mod orders;
pub mod quote;

use std::sync::Arc;

use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::{
    config::{CheckoutConfig, ShopConfig, TaxConfig},
    error::AppError,
    money::MoneyError,
    regions::UnknownState,
    shipping::{DestinationError, ShippingAdapter, ShippingError},
};

/// What pricing a basket depends on besides the database: the config sections
/// it reads and the shipping adapters it asks for options. Borrowed, so
/// handlers build one per request from shared state at no cost.
pub struct Pricing<'a> {
    /// For the default currency when a request doesn't name one.
    pub shop: &'a ShopConfig,
    /// Order limits: lines, quantities, unpaid orders per client.
    pub checkout: &'a CheckoutConfig,
    /// The fallback tax rate and whether shelf prices include tax.
    pub tax: &'a TaxConfig,
    /// Every shipping adapter configured; the shipping settings decide which
    /// of them checkout asks.
    pub shipping: &'a [Arc<dyn ShippingAdapter>],
}

/// Why a quote, order or order change was refused. Converts into an
/// [`AppError`]: the variants a storefront must act on become `Rejected`
/// problems with a stable `code` (named on each variant).
#[derive(Debug, thiserror::Error)]
pub enum CheckoutError {
    /// The request is malformed; the message says which field and why (400).
    #[error("{0}")]
    InvalidInput(String),
    /// The address's state isn't one of its country's (`GET /v1/regions`
    /// lists them). Code `unknown_state` (422).
    #[error(transparent)]
    UnknownState(#[from] UnknownState),
    /// The SKU doesn't exist, isn't for sale, or has no price in the order currency.
    /// Code `unavailable` (409).
    #[error("item {sku_id} isn't available in this currency")]
    Unavailable {
        /// The SKU that can't be bought.
        sku_id: Uuid,
    },
    /// Not enough stock left for a line. Code `out_of_stock` (409).
    #[error("item {sku_id} is out of stock ({available} left)")]
    OutOfStock {
        /// The SKU that ran short.
        sku_id: Uuid,
        /// How many are left now, so the storefront can offer that many.
        available: i32,
    },
    /// More of one SKU than an order may take (`skus.max_per_order`).
    /// Code `over_order_limit` (422).
    #[error("one order can have at most {max} of item {sku_id}")]
    OverOrderLimit {
        /// The SKU over its limit.
        sku_id: Uuid,
        /// The most one order may take.
        max: i32,
    },
    /// This client already has `checkout.max_unpaid_per_client` orders awaiting payment.
    /// Code `too_many_unpaid` (429).
    #[error("you already have {max} orders awaiting payment: pay or cancel one first")]
    TooManyUnpaid {
        /// The configured limit.
        max: i64,
    },
    /// No shipping method covers the address in this currency.
    /// Code `shipping_unavailable` (422).
    #[error("we don't ship to that address in this currency")]
    ShippingUnavailable,
    /// The chosen `shipping_option_id` isn't among this basket's options (it
    /// may have changed since the quote). Code `unknown_shipping_option` (422).
    #[error("that shipping option isn't available for this order")]
    UnknownShippingOption,
    /// The `Idempotency-Key` was used before for a different request.
    /// Code `idempotency_key_reused` (422).
    #[error("this Idempotency-Key was already used for a different request")]
    IdempotencyMismatch,
    /// No such order, or the caller may not see it (404).
    #[error("not found")]
    NotFound,
    /// The order isn't in a status that allows this; the message says which
    /// status it's in (409).
    #[error("{0}")]
    InvalidState(String),
    /// A total overflowed or mixed currencies (400).
    #[error("order total is too large")]
    Money(#[from] MoneyError),
    /// A shipping adapter failed; logged, and a generic 500 for the client.
    #[error(transparent)]
    Shipping(#[from] ShippingError),
    /// The database failed; logged, and a generic 500 for the client.
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

impl From<CheckoutError> for AppError {
    fn from(err: CheckoutError) -> Self {
        let rejected = |status, extra: serde_json::Value, err: &CheckoutError| AppError::Rejected {
            status,
            detail: err.to_string(),
            extra: extra.as_object().cloned().unwrap_or_default(),
        };
        match err {
            CheckoutError::Unavailable { sku_id } => rejected(
                StatusCode::CONFLICT,
                json!({"code": "unavailable", "sku_id": sku_id}),
                &err,
            ),
            CheckoutError::OutOfStock { sku_id, available } => rejected(
                StatusCode::CONFLICT,
                json!({"code": "out_of_stock", "sku_id": sku_id, "available": available}),
                &err,
            ),
            CheckoutError::OverOrderLimit { sku_id, max } => rejected(
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"code": "over_order_limit", "sku_id": sku_id, "max": max}),
                &err,
            ),
            CheckoutError::TooManyUnpaid { max } => rejected(
                StatusCode::TOO_MANY_REQUESTS,
                json!({"code": "too_many_unpaid", "max": max}),
                &err,
            ),
            CheckoutError::ShippingUnavailable => rejected(
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"code": "shipping_unavailable"}),
                &err,
            ),
            CheckoutError::UnknownShippingOption => rejected(
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"code": "unknown_shipping_option"}),
                &err,
            ),
            CheckoutError::IdempotencyMismatch => rejected(
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"code": "idempotency_key_reused"}),
                &err,
            ),
            CheckoutError::InvalidInput(msg) => AppError::BadRequest(msg),
            CheckoutError::UnknownState(e) => e.into(),
            CheckoutError::InvalidState(msg) => AppError::Conflict(msg),
            CheckoutError::NotFound => AppError::NotFound,
            CheckoutError::Money(_) => AppError::BadRequest(err.to_string()),
            CheckoutError::Shipping(e) => AppError::Internal(e.into()),
            CheckoutError::Database(e) => e.into(),
        }
    }
}

impl From<DestinationError> for CheckoutError {
    fn from(err: DestinationError) -> Self {
        match err {
            DestinationError::Country => CheckoutError::InvalidInput(err.to_string()),
            DestinationError::State(e) => CheckoutError::UnknownState(e),
        }
    }
}

/// A full delivery address.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
pub struct Address {
    /// Who receives the parcel (or collects the order). Required.
    pub name: String,
    /// Required for delivery; leave out when picking up.
    #[serde(default)]
    pub line1: String,
    /// Optional second address line.
    #[serde(default)]
    pub line2: String,
    /// Required for delivery.
    #[serde(default)]
    pub city: String,
    /// State or region, by name (e.g. `Selangor`). Shipping rates and tax
    /// rules can depend on it. For a country listed by `GET /v1/regions` it
    /// must be one of its states; elsewhere anything goes.
    #[serde(default)]
    pub state: String,
    /// Required for delivery. Shipping rates and tax rules can match on its
    /// beginning.
    #[serde(default)]
    pub postcode: String,
    /// ISO 3166-1 alpha-2, e.g. `MY`.
    #[serde(default)]
    pub country: String,
    /// For the courier, or to hand over a collected order. Required for
    /// pickup orders.
    #[serde(default)]
    pub phone: String,
}

impl Address {
    /// Trims everything, uppercases the country, and checks required fields.
    /// Use it on every address a client sends for delivery, before pricing.
    ///
    /// # Errors
    /// `InvalidInput` naming the field when `name`, `line1`, `city` or
    /// `postcode` is empty, a field is over 200 characters, or the country
    /// isn't a two-letter code; `UnknownState` when the country has a state
    /// list and `state` isn't on it.
    pub fn normalized(&self) -> Result<Address, CheckoutError> {
        let t = |s: &str| s.trim().to_owned();
        let a = Address {
            name: t(&self.name),
            line1: t(&self.line1),
            line2: t(&self.line2),
            city: t(&self.city),
            state: t(&self.state),
            postcode: t(&self.postcode),
            country: self.country.trim().to_ascii_uppercase(),
            phone: t(&self.phone),
        };
        for (field, value) in [
            ("name", &a.name),
            ("line1", &a.line1),
            ("city", &a.city),
            ("postcode", &a.postcode),
        ] {
            if value.is_empty() {
                return Err(CheckoutError::InvalidInput(format!(
                    "shipping_address.{field} is required"
                )));
            }
        }
        let fields = [&a.name, &a.line1, &a.line2, &a.city, &a.state, &a.postcode, &a.phone];
        if fields.iter().any(|f| f.chars().count() > 200) {
            return Err(CheckoutError::InvalidInput(
                "address fields are limited to 200 characters".into(),
            ));
        }
        a.destination().normalized()?;
        Ok(a)
    }

    /// Trims everything for an order the shopper collects: only a name and a
    /// phone number are needed, to hand it over. An empty country becomes
    /// `MY`.
    ///
    /// # Errors
    /// `InvalidInput` when `name` or `phone` is empty, or a field is over 200
    /// characters.
    pub fn normalized_for_pickup(&self) -> Result<Address, CheckoutError> {
        let t = |s: &str| s.trim().to_owned();
        let country = self.country.trim().to_ascii_uppercase();
        let a = Address {
            name: t(&self.name),
            line1: t(&self.line1),
            line2: t(&self.line2),
            city: t(&self.city),
            state: t(&self.state),
            postcode: t(&self.postcode),
            country: if country.is_empty() { "MY".into() } else { country },
            phone: t(&self.phone),
        };
        for (field, value) in [("name", &a.name), ("phone", &a.phone)] {
            if value.is_empty() {
                return Err(CheckoutError::InvalidInput(format!(
                    "shipping_address.{field} is required, to hand the order over"
                )));
            }
        }
        let fields = [&a.name, &a.line1, &a.line2, &a.city, &a.state, &a.postcode, &a.phone];
        if fields.iter().any(|f| f.chars().count() > 200) {
            return Err(CheckoutError::InvalidInput(
                "address fields are limited to 200 characters".into(),
            ));
        }
        Ok(a)
    }

    /// The parts of the address that shipping rates and tax rules match on.
    #[must_use]
    pub fn destination(&self) -> crate::shipping::Destination {
        crate::shipping::Destination {
            country: self.country.clone(),
            state: self.state.clone(),
            postcode: self.postcode.clone(),
        }
    }
}
