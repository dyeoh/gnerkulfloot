//! Live courier prices: EasyParcel's quotations for a basket, filtered and
//! marked up as the shop's settings say, offered at checkout.
//!
//! Checkout re-quotes on every address change, so answers are cached for a few
//! minutes per route. A slow or failing EasyParcel never blocks checkout: it
//! just offers no EasyParcel options, and the other adapters' still show.

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use iso_currency::Currency;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{EasyParcel, EasyParcelError};
use crate::{
    money::Money,
    shipping::{
        ShipmentRequest, ShippingAdapter, ShippingError, ShippingOption,
        settings::{self, Parcel, ServiceMethod, ShippingSettings},
        subdivisions,
    },
};

const CACHE_TTL: Duration = Duration::from_secs(300);
/// Couriers won't price nothing; an empty basket ships as 100 g.
const MIN_WEIGHT_G: i64 = 100;

/// One courier service EasyParcel offers for a route, as it answers.
#[derive(Clone, Debug, Deserialize)]
pub struct Quotation {
    pub courier: Courier,
    pub pricing: Pricing,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Courier {
    /// What booking asks for, e.g. `EP-CS050`.
    pub service_id: String,
    /// e.g. "J&T Express (Drop-Off) (From Point to Door)".
    pub service_name: String,
    /// e.g. `EP-CR0DF`, for the shop's courier allowlist.
    pub courier_id: String,
    /// The courier's company name, e.g. "J&T Express (Malaysia) Sdn. Bhd.".
    pub courier_name: String,
    /// JSON in a string: `{"type":"days","value":"3"}`.
    #[serde(default)]
    pub delivery_duration: Option<String>,
    #[serde(default)]
    pub is_pickup: bool,
    #[serde(default)]
    pub is_dropoff: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Pricing {
    pub currency: String,
    /// Shipping, SST and EasyParcel's optional extras (SMS and email tracking…).
    pub total_amount: Value,
    /// Shipping alone, and its SST: what a booking without extras is charged.
    #[serde(default)]
    pub shipment_price: Option<Value>,
    #[serde(default)]
    pub shipment_tax: Option<Value>,
}

/// A JSON amount as `Money`, from its text, never through a float.
pub(super) fn amount(value: &Value, currency: Currency) -> Result<Money, EasyParcelError> {
    let text = match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    Money::parse_decimal(&text, currency).map_err(|e| EasyParcelError::Unavailable(e.to_string()))
}

impl Quotation {
    /// What EasyParcel charges for it.
    ///
    /// We book without EasyParcel's extras (the shop sends its own emails), so
    /// that's shipping plus SST, not `total_amount`.
    pub fn price(&self) -> Result<Money, EasyParcelError> {
        let currency = Currency::from_code(&self.pricing.currency)
            .ok_or_else(|| EasyParcelError::Unavailable(format!("unknown currency {}", self.pricing.currency)))?;
        match (&self.pricing.shipment_price, &self.pricing.shipment_tax) {
            (Some(price), Some(tax)) => amount(price, currency)?
                .checked_add(amount(tax, currency)?)
                .map_err(|e| EasyParcelError::Unavailable(e.to_string())),
            _ => amount(&self.pricing.total_amount, currency),
        }
    }

    /// A name for shoppers: "J&T Express (3 days)".
    pub fn display_name(&self) -> String {
        let service = &self.courier.service_name;
        let name = service.split(" (").next().unwrap_or(service).trim();
        let days = self
            .courier
            .delivery_duration
            .as_deref()
            .and_then(|d| serde_json::from_str::<Value>(d).ok())
            .filter(|d| d["type"] == "days")
            .and_then(|d| {
                d["value"]
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| d["value"].as_u64().map(|n| n.to_string()))
            });
        match days.as_deref() {
            Some("1") => format!("{name} (1 day)"),
            Some(n) => format!("{name} ({n} days)"),
            None => name.to_owned(),
        }
    }

    /// Pickup services that only collect several parcels at once, e.g. "(Pick Up
    /// with min 3 parcel(s))". EasyParcel only says so in the name.
    fn needs_several_parcels(&self) -> bool {
        let name = self.courier.service_name.to_lowercase();
        name.contains("min ") && name.contains("parcel")
    }
}

/// A route and box to price, and the cache key for its answer.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Route {
    pub origin_postcode: String,
    pub origin_subdivision: String,
    pub postcode: String,
    pub subdivision: String,
    pub weight_g: i64,
    pub parcel: Parcel,
}

/// A courier admins can choose to offer at checkout.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, utoipa::ToSchema)]
pub struct CourierChoice {
    /// What `couriers` in the shipping settings takes, e.g. `EP-CR0AL`.
    pub courier_id: String,
    /// e.g. "J&T Express".
    pub name: String,
}

/// Recent answers by route.
#[derive(Default)]
pub(super) struct Cache(Mutex<HashMap<Route, (Instant, Vec<Quotation>)>>);

impl Cache {
    fn get(&self, route: &Route) -> Option<Vec<Quotation>> {
        let map = self.0.lock().expect("quote cache lock");
        map.get(route)
            .filter(|(at, _)| at.elapsed() < CACHE_TTL)
            .map(|(_, q)| q.clone())
    }

    fn put(&self, route: Route, quotes: Vec<Quotation>) {
        let mut map = self.0.lock().expect("quote cache lock");
        if map.len() > 1000 {
            map.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
        }
        map.insert(route, (Instant::now(), quotes));
    }
}

/// The services the settings allow, cheapest first, with the shopper's price.
///
/// # Errors
/// If EasyParcel's prices can't be read or the markup overflows.
pub fn select(settings: &ShippingSettings, quotes: &[Quotation]) -> Result<Vec<(Quotation, Money)>, EasyParcelError> {
    let mut picked = Vec::new();
    for q in quotes {
        let method_ok = match settings.service_method {
            ServiceMethod::Dropoff => q.courier.is_dropoff,
            ServiceMethod::Pickup => q.courier.is_pickup && !q.needs_several_parcels(),
        };
        let courier_ok = settings.couriers.is_empty() || settings.couriers.contains(&q.courier.courier_id);
        if method_ok && courier_ok {
            let price = settings
                .markup
                .apply(q.price()?)
                .map_err(|e| EasyParcelError::Unavailable(e.to_string()))?;
            picked.push((q.clone(), price));
        }
    }
    picked.sort_by(|a, b| {
        a.1.amount
            .cmp(&b.1.amount)
            .then_with(|| a.0.courier.service_name.cmp(&b.0.courier.service_name))
    });
    picked.truncate(usize::try_from(settings.max_options).unwrap_or(3));
    Ok(picked)
}

impl EasyParcel {
    /// Every service EasyParcel offers for `route`, cached for a few minutes.
    pub async fn quotations(&self, route: &Route) -> Result<Vec<Quotation>, EasyParcelError> {
        if let Some(hit) = self.cache.get(route) {
            return Ok(hit);
        }
        #[derive(Deserialize)]
        struct Result {
            status: String,
            #[serde(default)]
            quotations: Vec<Quotation>,
            #[serde(default)]
            message: Option<String>,
        }
        let weight_kg = route.weight_g.max(MIN_WEIGHT_G) as f64 / 1000.0;
        let body = json!({"shipment": [{
            "sender": {"postcode": route.origin_postcode, "subdivision_code": route.origin_subdivision, "country": "MY"},
            "receiver": {"postcode": route.postcode, "subdivision_code": route.subdivision, "country": "MY"},
            "weight": weight_kg,
            "length": route.parcel.length_cm, "width": route.parcel.width_cm, "height": route.parcel.height_cm,
        }]});
        let results: Vec<Result> = self
            .call(reqwest::Method::POST, "/shipment/quotations", Some(&body))
            .await?;
        let result = results
            .into_iter()
            .next()
            .ok_or_else(|| EasyParcelError::Unavailable("no quotation result".into()))?;
        if result.status != "success" {
            return Err(EasyParcelError::Rejected(result.message.unwrap_or(result.status)));
        }
        self.cache.put(route.clone(), result.quotations.clone());
        Ok(result.quotations)
    }

    /// The route for a shipment, if EasyParcel can price it: MYR, within
    /// Malaysia, a known state, and a ship-from address set.
    pub fn route_for(settings: &ShippingSettings, req: &ShipmentRequest) -> Option<Route> {
        if req.currency != Currency::MYR || req.destination.country != "MY" || !settings.has_origin() {
            return None;
        }
        let subdivision = subdivisions::malaysia(&req.destination.state)?;
        let postcode = req.destination.postcode.trim();
        if postcode.len() != 5 || !postcode.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        Some(Route {
            origin_postcode: settings.origin.postcode.clone(),
            origin_subdivision: settings.origin.subdivision.clone(),
            postcode: postcode.to_owned(),
            subdivision: subdivision.to_owned(),
            weight_g: req.weight_g,
            parcel: settings.parcel,
        })
    }

    /// The couriers EasyParcel offers from the ship-from address: to Kuala
    /// Lumpur and within its own state, 1 kg in the default box. For admins
    /// choosing which to offer; the settings' own courier filter isn't applied.
    ///
    /// # Errors
    /// `NoOrigin` without a ship-from postcode and state.
    pub async fn couriers(&self) -> Result<Vec<CourierChoice>, EasyParcelError> {
        let settings = settings::load(&mut *self.db.acquire().await?).await?;
        if !settings.has_origin() {
            return Err(EasyParcelError::NoOrigin);
        }
        let route = |postcode: &str, subdivision: &str| Route {
            origin_postcode: settings.origin.postcode.clone(),
            origin_subdivision: settings.origin.subdivision.clone(),
            postcode: postcode.to_owned(),
            subdivision: subdivision.to_owned(),
            weight_g: 1000,
            parcel: settings.parcel,
        };
        let mut found: Vec<CourierChoice> = Vec::new();
        for r in [
            route("50450", "MY-14"),
            route(&settings.origin.postcode, &settings.origin.subdivision),
        ] {
            for q in self.quotations(&r).await? {
                let name = q
                    .courier
                    .service_name
                    .split(" (")
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_owned();
                match found.iter_mut().find(|c| c.courier_id == q.courier.courier_id) {
                    // Services of one courier, e.g. "City-Link Express - Hamper": keep the plain name.
                    Some(c) if name.len() < c.name.len() => c.name = name,
                    Some(_) => {}
                    None => found.push(CourierChoice {
                        courier_id: q.courier.courier_id,
                        name,
                    }),
                }
            }
        }
        found.sort_by_key(|c| c.name.to_lowercase());
        Ok(found)
    }

    async fn options(&self, req: &ShipmentRequest) -> Result<Vec<ShippingOption>, EasyParcelError> {
        let settings = settings::load(&mut *self.db.acquire().await?).await?;
        let Some(route) = Self::route_for(&settings, req) else {
            return Ok(Vec::new());
        };
        let wait = Duration::from_secs(self.cfg.quote_timeout_secs.max(1));
        let quotes = tokio::time::timeout(wait, self.quotations(&route))
            .await
            .map_err(|_| EasyParcelError::Unavailable("timed out".into()))??;
        Ok(select(&settings, &quotes)?
            .into_iter()
            .map(|(q, price)| ShippingOption {
                id: format!("easyparcel:{}", q.courier.service_id),
                adapter: "easyparcel".into(),
                name: q.display_name(),
                price,
                details: None,
            })
            .collect())
    }
}

#[async_trait]
impl ShippingAdapter for EasyParcel {
    fn id(&self) -> &'static str {
        "easyparcel"
    }

    async fn quote(&self, req: &ShipmentRequest) -> Result<Vec<ShippingOption>, ShippingError> {
        match self.options(req).await {
            Ok(options) => Ok(options),
            Err(EasyParcelError::NotConnected) => Ok(Vec::new()),
            Err(EasyParcelError::Database(e)) => Err(e.into()),
            Err(e) => {
                // Checkout carries on with the other adapters' options.
                tracing::warn!(error = %e, "no EasyParcel prices for this quote");
                Ok(Vec::new())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quotation(service_name: &str, duration: &str) -> Quotation {
        serde_json::from_value(json!({
            "courier": {"service_id": "EP-1", "service_name": service_name, "courier_id": "EP-CR1",
                        "courier_name": "Co", "delivery_duration": duration, "is_pickup": true, "is_dropoff": false},
            "pricing": {"currency": "MYR", "total_amount": 17.35, "shipment_price": 15.8, "shipment_tax": 0.95},
        }))
        .unwrap()
    }

    #[test]
    fn names_and_prices_read_well() {
        let q = quotation(
            "J&T Express (Drop-Off) (From Point to Door)",
            r#"{"type":"days","value":"3"}"#,
        );
        assert_eq!(q.display_name(), "J&T Express (3 days)");
        assert_eq!(
            q.price().unwrap(),
            Money::new(1675, Currency::MYR),
            "shipping + SST, no extras"
        );
        assert_eq!(quotation("Pos MELPlus (Pick Up)", "").display_name(), "Pos MELPlus");
        assert!(quotation("DHLeC (Pick Up with min 3 parcel(s)) (From Door to Door)", "").needs_several_parcels());
    }
}
