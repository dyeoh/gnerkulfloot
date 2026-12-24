//! `gnerkulfloot shipping compare`: the shop's flat rates next to what
//! EasyParcel's couriers charge, for a grid of destinations and weights. For
//! choosing between flat rates, live prices or a markup on real numbers.
//!
//! Each weight is priced as one unmeasured item, so it goes in the smallest
//! flyer that takes it.

use std::fmt::Write;

use iso_currency::Currency;
use sqlx::PgPool;

use super::{
    Destination, EasyParcel, FlatRate, ShipmentRequest, ShippingAdapter,
    easyparcel::{EasyParcelError, quote},
    packagings, packing, settings,
};
use crate::{catalog::products::Packing, money::Money};

/// A destination to price, e.g. Kuala Lumpur.
#[derive(Clone, Debug)]
pub struct Place {
    /// Shown in the report's first column.
    pub label: String,
    /// The destination's postcode.
    pub postcode: String,
    /// A state name as checkout sends it, e.g. "Kuala Lumpur".
    pub state: String,
}

/// Capital cities and a few large towns, West and East.
#[must_use]
pub fn default_places() -> Vec<Place> {
    [
        ("Kuala Lumpur", "50450", "Kuala Lumpur"),
        ("Johor Bahru", "80000", "Johor"),
        ("George Town", "10200", "Penang"),
        ("Kota Bharu", "15000", "Kelantan"),
        ("Kota Kinabalu", "88000", "Sabah"),
        ("Kuching", "93050", "Sarawak"),
        ("Miri", "98000", "Sarawak"),
    ]
    .into_iter()
    .map(|(label, postcode, state)| Place {
        label: label.into(),
        postcode: postcode.into(),
        state: state.into(),
    })
    .collect()
}

/// One destination and weight.
#[derive(Debug)]
pub struct Row {
    /// The place's label.
    pub place: String,
    /// The parcel weight priced, in grams.
    pub weight_g: i64,
    /// The cheapest flat rate, with its name.
    pub flat: Option<(String, Money)>,
    /// The cheapest EasyParcel service the settings allow, at EasyParcel's price.
    pub courier: Option<(String, Money)>,
    /// What checkout would charge for it, after the markup.
    pub checkout: Option<Money>,
    /// Why EasyParcel has no price here, if it hasn't.
    pub problem: Option<String>,
}

/// Prices every place at every weight.
///
/// # Errors
/// Only if the database fails; EasyParcel problems are reported per row.
pub async fn compare(
    db: &PgPool,
    easyparcel: &EasyParcel,
    places: &[Place],
    weights_g: &[i64],
) -> Result<Vec<Row>, sqlx::Error> {
    let settings = settings::load(&mut *db.acquire().await?).await?;
    let packagings = packagings::active(&mut *db.acquire().await?).await?;
    let flat_rate = FlatRate::new(db.clone());
    let mut rows = Vec::new();
    for place in places {
        for &weight_g in weights_g {
            let item = packing::Item {
                sku_id: uuid::Uuid::nil(),
                name: "Parcel".into(),
                packing: Packing::Satchel,
                size: None,
                weight_g: i32::try_from(weight_g).unwrap_or(i32::MAX),
            };
            let plans: Vec<_> =
                packing::best_guess(&packing::plans(&[item], &packagings, settings.max_parcel_weight_g))
                    .into_iter()
                    .cloned()
                    .collect();
            let req = ShipmentRequest {
                currency: Currency::MYR,
                destination: Destination {
                    country: "MY".into(),
                    state: place.state.to_uppercase(),
                    postcode: place.postcode.clone(),
                },
                weight_g,
                // No free-shipping threshold: compare the rates themselves.
                subtotal: Money::zero(Currency::MYR),
                plans,
            };
            let flat = flat_rate
                .quote(&req)
                .await
                .map_err(|e| match e {
                    super::ShippingError::Database(e) => e,
                    other @ super::ShippingError::Provider(_) => sqlx::Error::Protocol(other.to_string()),
                })?
                .into_iter()
                .min_by_key(|o| o.price.amount)
                .map(|o| (o.name, o.price));
            let mut row = Row {
                place: place.label.clone(),
                weight_g,
                flat,
                courier: None,
                checkout: None,
                problem: None,
            };
            match EasyParcel::route_for(&settings, &req) {
                None if !settings.has_origin() => {
                    row.problem = Some("no ship-from address in the shipping settings".into());
                }
                None => row.problem = Some("EasyParcel can't price this destination".into()),
                Some(route) => match easyparcel
                    .price_plans(&route, &req.plans)
                    .await
                    .and_then(|q| quote::select(&settings, &q.into_iter().map(|(q, _)| q).collect::<Vec<_>>()))
                {
                    Ok(picked) => match picked.into_iter().next() {
                        Some((q, checkout)) => {
                            row.courier = Some((
                                q.display_name(),
                                q.price().map_err(|e| sqlx::Error::Protocol(e.to_string()))?,
                            ));
                            row.checkout = Some(checkout);
                        }
                        None => row.problem = Some("no courier service matches the settings".into()),
                    },
                    Err(EasyParcelError::Database(e)) => return Err(e),
                    Err(e) => row.problem = Some(e.to_string()),
                },
            }
            rows.push(row);
        }
    }
    Ok(rows)
}

/// A plain-text table of the rows.
#[must_use]
pub fn render(rows: &[Row]) -> String {
    let money = |m: &Option<Money>| m.map_or("—".to_owned(), |m| m.to_decimal_string());
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{:<14} {:>6}  {:<28} {:>8}  {:<26} {:>8}  {:>8}  {:>9}",
        "To", "kg", "Cheapest flat rate", "RM", "Cheapest courier", "RM", "Checkout", "Flat − EP"
    );
    for r in rows {
        let (flat_name, flat) = r.flat.clone().map_or(("none".to_owned(), None), |(n, p)| (n, Some(p)));
        let (courier_name, courier) = r
            .courier
            .clone()
            .map_or((r.problem.clone().unwrap_or_default(), None), |(n, p)| (n, Some(p)));
        let gap = match (flat, courier) {
            (Some(f), Some(c)) => f.checked_sub(c).ok(),
            _ => None,
        };
        let _ = writeln!(
            out,
            "{:<14} {:>6.1}  {:<28} {:>8}  {:<26} {:>8}  {:>8}  {:>9}",
            r.place,
            super::kilograms(r.weight_g),
            truncate(&flat_name, 28),
            money(&flat),
            truncate(&courier_name, 26),
            money(&courier),
            money(&r.checkout),
            money(&gap),
        );
    }
    out
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_owned()
    } else {
        format!("{}…", s.chars().take(n - 1).collect::<String>())
    }
}
