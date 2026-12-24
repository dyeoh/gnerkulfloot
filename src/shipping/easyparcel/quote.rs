//! Live courier prices: EasyParcel's quotations for a basket, filtered and
//! marked up as the shop's settings say, offered at checkout.
//!
//! A basket can be packed a few ways (`shipping::packing::plans`), each one or more
//! parcels. Every distinct parcel is priced in one request, each service is
//! offered at its cheapest packing, and the option says which parcels that is.
//!
//! Checkout re-quotes on every address change, so answers are cached for a few
//! minutes per route and parcel. A slow or failing EasyParcel never blocks checkout: it
//! just offers no EasyParcel options, and the other adapters' still show.

use std::{
    collections::HashMap,
    sync::{Mutex, PoisonError},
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
        packing::{Parcel, Plan},
        settings::{self, ServiceMethod, ShippingSettings},
        subdivisions,
    },
};

const CACHE_TTL: Duration = Duration::from_secs(300);
/// Couriers won't price nothing; a parcel weighs at least 100 g.
const MIN_WEIGHT_G: i64 = 100;
/// What the courier list is priced with: 1 kg in a small box.
const SAMPLE: Measures = Measures {
    weight_g: 1000,
    length_cm: 20,
    width_cm: 15,
    height_cm: 10,
};

/// One courier service EasyParcel offers for a route, as it answers.
#[derive(Clone, Debug, Deserialize)]
pub struct Quotation {
    /// The service and the courier behind it.
    pub courier: Courier,
    /// What it costs; read it with [`Quotation::price`].
    pub pricing: Pricing,
}

/// A courier service in a quotation, as EasyParcel describes it.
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
    /// The courier collects from the shop (`service_method = "pickup"`).
    #[serde(default)]
    pub is_pickup: bool,
    /// The shop drops parcels off (`service_method = "dropoff"`).
    #[serde(default)]
    pub is_dropoff: bool,
}

/// A quotation's price, as EasyParcel sends it: amounts are JSON numbers or
/// strings, so read them with [`Quotation::price`], never as floats.
#[derive(Clone, Debug, Deserialize)]
pub struct Pricing {
    /// ISO 4217 code; MYR in practice.
    pub currency: String,
    /// Shipping, SST and EasyParcel's optional extras (SMS and email tracking…).
    pub total_amount: Value,
    /// Shipping alone, and its SST: what a booking without extras is charged.
    #[serde(default)]
    pub shipment_price: Option<Value>,
    /// The SST on `shipment_price`.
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
    /// that's shipping plus SST, not `total_amount`. When EasyParcel leaves
    /// those out, `total_amount` is the best there is.
    ///
    /// # Errors
    /// `Unavailable` for an unknown currency or an amount that isn't a
    /// decimal number.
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
    #[must_use]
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

/// Where parcels go from and to, as EasyParcel prices them.
///
/// Build it with [`EasyParcel::route_for`], which checks EasyParcel can
/// price the destination at all.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Route {
    /// The shop's ship-from postcode.
    pub origin_postcode: String,
    /// The ship-from state, as an ISO 3166-2 code, e.g. `MY-13`.
    pub origin_subdivision: String,
    /// The destination postcode.
    pub postcode: String,
    /// The destination state, as an ISO 3166-2 code.
    pub subdivision: String,
}

/// A parcel as EasyParcel is told about it: whole centimetres, rounded up,
/// and at least 100 g.
///
/// Two parcels with the same measures get the same prices, so quotes are
/// asked for and cached per distinct measures.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Measures {
    /// Grams, at least 100.
    pub weight_g: i64,
    /// Whole centimetres, rounded up, at least 1.
    pub length_cm: i32,
    /// Whole centimetres, rounded up, at least 1.
    pub width_cm: i32,
    /// Whole centimetres, rounded up, at least 1.
    pub height_cm: i32,
}

impl Measures {
    /// A parcel's measures as EasyParcel is told them: its actual weight
    /// and its outside size.
    #[must_use]
    pub fn of(parcel: &Parcel) -> Self {
        let cm = |mm: i32| ((mm + 9) / 10).max(1);
        Measures {
            weight_g: i64::from(parcel.weight_g).max(MIN_WEIGHT_G),
            length_cm: cm(parcel.size.length_mm),
            width_cm: cm(parcel.size.width_mm),
            height_cm: cm(parcel.size.height_mm),
        }
    }

    pub(super) fn json(&self) -> Value {
        json!({
            "weight": crate::shipping::kilograms(self.weight_g),
            "length": self.length_cm, "width": self.width_cm, "height": self.height_cm,
        })
    }
}

/// A courier admins can choose to offer at checkout.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, utoipa::ToSchema)]
pub struct CourierChoice {
    /// What `couriers` in the shipping settings takes, e.g. `EP-CR0AL`.
    pub courier_id: String,
    /// e.g. "J&T Express".
    pub name: String,
}

/// A route and a parcel on it: what an answer is cached by.
type CacheKey = (Route, Measures);

/// Recent answers by route and parcel.
#[derive(Default)]
pub(super) struct Cache(Mutex<HashMap<CacheKey, (Instant, Vec<Quotation>)>>);

impl Cache {
    fn get(&self, key: &CacheKey) -> Option<Vec<Quotation>> {
        let map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        map.get(key)
            .filter(|(at, _)| at.elapsed() < CACHE_TTL)
            .map(|(_, q)| q.clone())
    }

    fn put(&self, key: CacheKey, quotes: Vec<Quotation>) {
        let mut map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if map.len() > 1000 {
            map.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
        }
        map.insert(key, (Instant::now(), quotes));
    }
}

/// A service's price for a whole plan: every parcel's, added up. `None` if
/// it can't carry one of them.
fn plan_price(service_id: &str, parcels: &[&[Quotation]]) -> Result<Option<(Quotation, Money)>, EasyParcelError> {
    let mut first: Option<Quotation> = None;
    let mut total: Option<Money> = None;
    for quotes in parcels {
        let Some(q) = quotes.iter().find(|q| q.courier.service_id == service_id) else {
            return Ok(None);
        };
        let price = q.price()?;
        total = Some(match total {
            None => price,
            Some(t) => t
                .checked_add(price)
                .map_err(|e| EasyParcelError::Unavailable(e.to_string()))?,
        });
        first.get_or_insert_with(|| q.clone());
    }
    Ok(first.zip(total))
}

/// For each service, the cheapest of `plans` it can carry every parcel of
/// (then the fewest parcels), with that plan's index and the whole plan's
/// price as its own. `quotes` are the services for each of `distinct`.
fn cheapest(
    plans: &[Plan],
    distinct: &[Measures],
    quotes: &[Vec<Quotation>],
) -> Result<Vec<(Quotation, usize)>, EasyParcelError> {
    let of = |p: &Parcel| -> Option<&[Quotation]> {
        let at = distinct.iter().position(|m| *m == Measures::of(p))?;
        quotes.get(at).map(Vec::as_slice)
    };
    let mut best: Vec<(Quotation, Money, usize)> = Vec::new();
    for (n, plan) in plans.iter().enumerate() {
        // Every parcel of every plan was priced; a plan with one that wasn't
        // can't be offered, so it's skipped rather than trusted.
        let Some(parcels) = plan.parcels.iter().map(of).collect::<Option<Vec<&[Quotation]>>>() else {
            continue;
        };
        let Some(first) = parcels.first() else { continue };
        for service in first.iter().map(|q| q.courier.service_id.clone()) {
            let Some((q, price)) = plan_price(&service, &parcels)? else {
                continue;
            };
            let better = |(_, p, m): &(Quotation, Money, usize)| {
                (price.amount, plan.parcels.len()) < (p.amount, plans[*m].parcels.len())
            };
            match best.iter_mut().find(|(b, ..)| b.courier.service_id == service) {
                Some(b) if better(b) => *b = (q, price, n),
                Some(_) => {}
                None => best.push((q, price, n)),
            }
        }
    }
    Ok(best
        .into_iter()
        .map(|(mut q, price, n)| {
            q.pricing.total_amount = Value::String(price.to_decimal_string());
            q.pricing.shipment_price = None;
            q.pricing.shipment_tax = None;
            (q, n)
        })
        .collect())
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
    /// Every service EasyParcel offers for each of `parcels` on `route`, in
    /// the same order, cached for a few minutes. The ones not cached are
    /// asked about in one request. A parcel EasyParcel won't carry (too big,
    /// say) gets no services.
    ///
    /// # Errors
    /// EasyParcel failing, or refusing every parcel.
    pub async fn quotations(
        &self,
        route: &Route,
        parcels: &[Measures],
    ) -> Result<Vec<Vec<Quotation>>, EasyParcelError> {
        #[derive(Deserialize)]
        struct Result {
            status: String,
            #[serde(default)]
            quotations: Vec<Quotation>,
            #[serde(default)]
            message: Option<String>,
        }
        let mut asking: Vec<Measures> = Vec::new();
        for m in parcels {
            if self.cache.get(&(route.clone(), *m)).is_none() && !asking.contains(m) {
                asking.push(*m);
            }
        }
        let mut answered: HashMap<Measures, Vec<Quotation>> = HashMap::new();
        if !asking.is_empty() {
            let shipments: Vec<Value> = asking
                .iter()
                .map(|m| {
                    let mut s = serde_json::Map::new();
                    s.insert(
                        "sender".into(),
                        json!({"postcode": route.origin_postcode, "subdivision_code": route.origin_subdivision, "country": "MY"}),
                    );
                    s.insert(
                        "receiver".into(),
                        json!({"postcode": route.postcode, "subdivision_code": route.subdivision, "country": "MY"}),
                    );
                    s.extend(m.json().as_object().cloned().unwrap_or_default());
                    Value::Object(s)
                })
                .collect();
            let results: Vec<Result> = self
                .call(
                    reqwest::Method::POST,
                    "/shipment/quotations",
                    Some(&json!({"shipment": shipments})),
                )
                .await?;
            if results.len() != asking.len() {
                return Err(EasyParcelError::Unavailable(format!(
                    "{} quotation results for {} parcels",
                    results.len(),
                    asking.len()
                )));
            }
            let mut refusal = None;
            for (m, result) in asking.iter().zip(results) {
                if result.status == "success" {
                    self.cache.put((route.clone(), *m), result.quotations.clone());
                    answered.insert(*m, result.quotations);
                } else {
                    tracing::info!(parcel = ?m, reason = ?result.message, "EasyParcel won't price a parcel");
                    refusal = Some(result.message.unwrap_or(result.status));
                    answered.insert(*m, Vec::new());
                }
            }
            if let Some(why) = refusal
                && answered.values().all(Vec::is_empty)
                && parcels.iter().all(|m| asking.contains(m))
            {
                return Err(EasyParcelError::Rejected(why));
            }
        }
        Ok(parcels
            .iter()
            .map(|m| {
                answered
                    .get(m)
                    .cloned()
                    .or_else(|| self.cache.get(&(route.clone(), *m)))
                    .unwrap_or_default()
            })
            .collect())
    }

    /// Each service that can carry every parcel of one of `plans`, priced for
    /// the cheapest of those (then the fewest parcels), with that plan's
    /// index. The quotation's price is the whole plan's.
    ///
    /// # Errors
    /// As [`Self::quotations`].
    pub async fn price_plans(&self, route: &Route, plans: &[Plan]) -> Result<Vec<(Quotation, usize)>, EasyParcelError> {
        let mut distinct: Vec<Measures> = Vec::new();
        for p in plans.iter().flat_map(|p| &p.parcels) {
            let m = Measures::of(p);
            if !distinct.contains(&m) {
                distinct.push(m);
            }
        }
        let quotes = self.quotations(route, &distinct).await?;
        cheapest(plans, &distinct, &quotes)
    }

    /// The route for a shipment, if EasyParcel can price it: MYR, within
    /// Malaysia, a known state, and a ship-from address set.
    #[must_use]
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
        })
    }

    /// The couriers EasyParcel offers from the ship-from address: to Kuala
    /// Lumpur and within its own state, 1 kg in a small box. For admins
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
        };
        let mut found: Vec<CourierChoice> = Vec::new();
        for r in [
            route("50450", "MY-14"),
            route(&settings.origin.postcode, &settings.origin.subdivision),
        ] {
            for q in self.quotations(&r, &[SAMPLE]).await?.into_iter().flatten() {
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
        let priced = tokio::time::timeout(wait, self.price_plans(&route, &req.plans))
            .await
            .map_err(|_| EasyParcelError::Unavailable("timed out".into()))??;
        let quotes: Vec<Quotation> = priced.iter().map(|(q, _)| q.clone()).collect();
        Ok(select(&settings, &quotes)?
            .into_iter()
            .map(|(q, price)| {
                let plan = priced
                    .iter()
                    .find(|(p, _)| p.courier.service_id == q.courier.service_id)
                    .map_or(0, |(_, n)| *n);
                ShippingOption {
                    id: format!("easyparcel:{}", q.courier.service_id),
                    adapter: "easyparcel".into(),
                    name: q.display_name(),
                    price,
                    details: None,
                    parcels: req.plans[plan].parcels.clone(),
                    check_parcels: false,
                }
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

    fn priced(service_id: &str, amount: &str) -> Quotation {
        serde_json::from_value(json!({
            "courier": {"service_id": service_id, "service_name": service_id, "courier_id": "EP-CR1",
                        "courier_name": "Co", "is_pickup": false, "is_dropoff": true},
            "pricing": {"currency": "MYR", "total_amount": amount},
        }))
        .unwrap()
    }

    fn parcel(length_mm: i32) -> Parcel {
        Parcel {
            kind: crate::shipping::packing::ParcelKind::Box,
            packaging_id: None,
            name: "Box".into(),
            size: crate::shipping::Size::new(length_mm, 100, 100),
            weight_g: 500,
            contents: Vec::new(),
        }
    }

    #[test]
    fn each_service_gets_its_cheapest_packing() {
        let (one, two, three) = (parcel(500), parcel(300), parcel(200));
        let plans = [
            Plan {
                parcels: vec![one.clone()],
            },
            Plan {
                parcels: vec![two.clone(), three.clone()],
            },
        ];
        let distinct = [one, two, three].map(|p| Measures::of(&p));
        let quotes = vec![
            // One big parcel.
            vec![
                priced("A", "20.00"),
                priced("B", "10.00"),
                priced("D", "9.00"),
                priced("E", "10.00"),
            ],
            // Two small ones.
            vec![
                priced("A", "8.00"),
                priced("B", "8.00"),
                priced("C", "5.00"),
                priced("D", "1.00"),
                priced("E", "5.00"),
            ],
            vec![
                priced("A", "8.00"),
                priced("B", "8.00"),
                priced("C", "5.00"),
                priced("E", "5.00"),
            ],
        ];
        let mut got: Vec<(String, String, usize)> = cheapest(&plans, &distinct, &quotes)
            .unwrap()
            .into_iter()
            .map(|(q, plan)| {
                (
                    q.courier.service_id.clone(),
                    q.price().unwrap().to_decimal_string(),
                    plan,
                )
            })
            .collect();
        got.sort();
        let want = [
            ("A", "16.00", 1),
            ("B", "10.00", 0),
            // Only takes small parcels.
            ("C", "10.00", 1),
            // Can't take the third parcel, so only the one big one.
            ("D", "9.00", 0),
            // The same price either way: fewer parcels.
            ("E", "10.00", 0),
        ]
        .map(|(s, p, n)| (s.to_owned(), p.to_owned(), n));
        assert_eq!(got, want);
    }

    #[test]
    fn parcels_are_sent_in_whole_centimetres_and_at_least_100_g() {
        let mut p = parcel(301);
        p.weight_g = 20;
        let m = Measures::of(&p);
        assert_eq!((m.length_cm, m.width_cm, m.weight_g), (31, 10, 100));
        p.size = crate::shipping::Size::new(1, 1, 1);
        assert_eq!(Measures::of(&p).height_cm, 1);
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
