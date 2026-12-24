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
    shipping::{ShippingAdapter, ShippingError},
};

/// What pricing a basket depends on besides the database: the config sections
/// it reads and the shipping adapters it asks for options. Borrowed, so
/// handlers build one per request from shared state at no cost.
pub struct Pricing<'a> {
    pub shop: &'a ShopConfig,
    pub checkout: &'a CheckoutConfig,
    pub tax: &'a TaxConfig,
    pub shipping: &'a [Arc<dyn ShippingAdapter>],
}

#[derive(Debug, thiserror::Error)]
pub enum CheckoutError {
    #[error("{0}")]
    InvalidInput(String),
    /// The SKU doesn't exist, isn't for sale, or has no price in the order currency.
    #[error("item {sku_id} isn't available in this currency")]
    Unavailable { sku_id: Uuid },
    #[error("item {sku_id} is out of stock ({available} left)")]
    OutOfStock { sku_id: Uuid, available: i32 },
    /// More of one SKU than an order may take (`skus.max_per_order`).
    #[error("one order can have at most {max} of item {sku_id}")]
    OverOrderLimit { sku_id: Uuid, max: i32 },
    /// This client already has `checkout.max_unpaid_per_client` orders awaiting payment.
    #[error("you already have {max} orders awaiting payment: pay or cancel one first")]
    TooManyUnpaid { max: i64 },
    #[error("we don't ship to that address in this currency")]
    ShippingUnavailable,
    #[error("that shipping option isn't available for this order")]
    UnknownShippingOption,
    #[error("this Idempotency-Key was already used for a different request")]
    IdempotencyMismatch,
    #[error("not found")]
    NotFound,
    #[error("{0}")]
    InvalidState(String),
    #[error("order total is too large")]
    Money(#[from] MoneyError),
    #[error(transparent)]
    Shipping(#[from] ShippingError),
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
            CheckoutError::InvalidState(msg) => AppError::Conflict(msg),
            CheckoutError::NotFound => AppError::NotFound,
            CheckoutError::Money(_) => AppError::BadRequest(err.to_string()),
            CheckoutError::Shipping(e) => AppError::Internal(e.into()),
            CheckoutError::Database(e) => e.into(),
        }
    }
}

/// A full delivery address.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
pub struct Address {
    pub name: String,
    /// Required for delivery; leave out when picking up.
    #[serde(default)]
    pub line1: String,
    #[serde(default)]
    pub line2: String,
    #[serde(default)]
    pub city: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub postcode: String,
    /// ISO 3166-1 alpha-2, e.g. `MY`.
    #[serde(default)]
    pub country: String,
    #[serde(default)]
    pub phone: String,
}

impl Address {
    /// Trims everything, uppercases the country, and checks required fields.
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
        a.destination().normalized().map_err(CheckoutError::InvalidInput)?;
        Ok(a)
    }

    /// Trims everything for an order the shopper collects: only a name and a
    /// phone number are needed, to hand it over.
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

    #[must_use]
    pub fn destination(&self) -> crate::shipping::Destination {
        crate::shipping::Destination {
            country: self.country.clone(),
            state: self.state.clone(),
            postcode: self.postcode.clone(),
        }
    }
}
