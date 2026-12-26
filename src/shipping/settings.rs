//! The shop's shipping settings: which methods checkout offers, where parcels
//! leave from, where shoppers pick up, and the markup on courier prices. Admin-managed, one row.

use iso_currency::Currency;
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;

use crate::{error::DataError, money::Money, regions};

/// Where parcels leave from. Couriers price from the postcode and subdivision;
/// the rest goes on the label.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
pub struct Origin {
    /// Sender's name on the label: the shop or a person.
    pub name: String,
    /// Sender's phone, for the courier, e.g. `+60 12-345 6789`.
    pub phone: String,
    /// First address line.
    pub address_1: String,
    /// Second address line; may be empty.
    #[serde(default)]
    pub address_2: String,
    /// Town or city.
    pub city: String,
    /// Five digits. Couriers price from it.
    #[schema(example = "93000")]
    pub postcode: String,
    /// ISO 3166-2, e.g. `MY-13` for Sarawak.
    #[schema(example = "MY-13")]
    pub subdivision: String,
    /// Must be `MY`: EasyParcel ships from Malaysia.
    #[schema(example = "MY")]
    pub country: String,
}

/// Where shoppers pick up their orders, and when.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
pub struct PickupPoint {
    /// e.g. "Flootshop Padungan".
    pub name: String,
    /// First address line.
    pub address_1: String,
    /// Second address line; may be empty.
    #[serde(default)]
    pub address_2: String,
    /// Town or city.
    pub city: String,
    /// As shoppers write it, e.g. "Sarawak": tax rules for pickup orders match it.
    #[serde(default)]
    pub state: String,
    /// Postal code, shown with the city.
    pub postcode: String,
    /// Two-letter ISO country code.
    #[schema(example = "MY")]
    pub country: String,
    /// Opening hours, shown to shoppers, e.g. "Mon–Sat 10am–6pm".
    #[serde(default)]
    pub hours: String,
}

impl PickupPoint {
    /// Whether there's enough address for shoppers to find it.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        [&self.name, &self.address_1, &self.city, &self.postcode, &self.country]
            .iter()
            .all(|f| !f.trim().is_empty())
    }

    /// One line for shoppers: "1 Jalan Padungan, 93000 Kuching · Mon–Sat 10am–6pm".
    #[must_use]
    pub fn details(&self) -> String {
        let town = format!("{} {}", self.postcode.trim(), self.city.trim());
        let place = [self.address_1.trim(), self.address_2.trim(), town.trim()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(", ");
        match self.hours.trim() {
            "" => place,
            hours => format!("{place} · {hours}"),
        }
    }

    /// Its address as a destination, for tax on pickup orders.
    #[must_use]
    pub fn destination(&self) -> crate::shipping::Destination {
        // In the form tax rules are stored in, so "Pulau Pinang" finds the
        // PENANG rule. Settings saved before states were checked may hold a
        // name the table doesn't know; that keeps matching as it always did.
        let state = regions::canonical_state(&self.country, &self.state).unwrap_or_else(|_| self.state.to_uppercase());
        crate::shipping::Destination {
            country: self.country.clone(),
            state,
            postcode: self.postcode.clone(),
        }
    }
}

/// A way shoppers can get their order, switched on and off by admins. Each is
/// a shipping adapter, named by its id.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ShippingMethod {
    /// The shop's own rates by delivery area (`/v1/admin/shipping/zones`).
    FlatRate,
    /// Live courier prices from EasyParcel; needs `[shipping.easyparcel]`.
    Easyparcel,
    /// Collected from the shop's pickup point; free, no address needed.
    Pickup,
}

impl ShippingMethod {
    /// The id of the adapter behind it, as in option ids (`flat_rate:…`).
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            ShippingMethod::FlatRate => "flat_rate",
            ShippingMethod::Easyparcel => "easyparcel",
            ShippingMethod::Pickup => "pickup",
        }
    }

    fn from_id(id: &str) -> Option<Self> {
        [
            ShippingMethod::FlatRate,
            ShippingMethod::Easyparcel,
            ShippingMethod::Pickup,
        ]
        .into_iter()
        .find(|m| m.id() == id)
    }
}

/// Whether the courier collects parcels, or the shop drops them off.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, sqlx::Type, utoipa::ToSchema)]
#[sqlx(type_name = "text", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum ServiceMethod {
    /// Staff take parcels to the courier's drop-off point.
    Dropoff,
    /// The courier collects parcels from the origin address.
    Pickup,
}

/// What shoppers pay on top of the courier's price.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
pub struct Markup {
    /// Percentage in hundredths: 1000 is +10%.
    pub percent_bp: i32,
    /// Added after the percentage.
    pub fixed: Money,
    /// Rounds the result up to a multiple of this (100 sen = whole ringgit); 0 leaves it.
    pub round_up_to: Money,
}

impl Markup {
    /// The price a shopper pays for a courier price: the percentage first
    /// (rounded half up), then `fixed`, then rounded up to `round_up_to`.
    ///
    /// # Errors
    /// `CurrencyMismatch` if `courier` isn't in the markup's currency (MYR),
    /// `Overflow` if the result doesn't fit.
    pub fn apply(&self, courier: Money) -> Result<Money, crate::money::MoneyError> {
        let marked = courier
            .apply_rate(
                10_000 + i64::from(self.percent_bp),
                10_000,
                crate::money::Rounding::HalfUp,
            )?
            .checked_add(self.fixed)?;
        marked.round_up_to(self.round_up_to.amount)
    }
}

/// The shop's shipping settings, edited by admins as a whole.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
pub struct ShippingSettings {
    /// The methods checkout offers. Flat rates and EasyParcel can both be on,
    /// in which case shoppers see both sets of options.
    pub methods: Vec<ShippingMethod>,
    /// Where parcels leave from, for couriers.
    pub origin: Origin,
    /// Where shoppers collect orders, for the `pickup` method.
    #[serde(default)]
    pub pickup: PickupPoint,
    /// Whether couriers collect parcels or the shop drops them off; asked
    /// for when pricing and booking with couriers.
    pub service_method: ServiceMethod,
    /// How many courier options checkout shows, cheapest first.
    pub max_options: i32,
    /// EasyParcel courier ids to offer (e.g. `EP-CR0DF`); empty offers every courier.
    pub couriers: Vec<String>,
    /// Added to courier prices before shoppers see them. Amounts in MYR.
    pub markup: Markup,
    /// The heaviest parcel to pack, in grams, packaging included. Heavier
    /// orders are split; something heavier on its own is sent as it is.
    #[serde(default = "default_max_parcel_weight_g")]
    #[schema(default = 30000, minimum = 1000, maximum = 70000)]
    pub max_parcel_weight_g: i32,
    /// An order needing more parcels than this is marked for staff to check
    /// before they book it.
    #[serde(default = "default_check_parcels_over")]
    #[schema(default = 10, minimum = 1, maximum = 100)]
    pub check_parcels_over: i32,
    /// Room for wrapping, in mm, added to every side of things that need a
    /// box before they're packed: 10 packs a 100 mm mug as 120 mm.
    #[serde(default = "default_wrap_allowance_mm")]
    #[schema(default = 10, minimum = 0, maximum = 100)]
    pub wrap_allowance_mm: i32,
}

fn default_max_parcel_weight_g() -> i32 {
    crate::shipping::packing::DEFAULT_MAX_PARCEL_G
}

fn default_check_parcels_over() -> i32 {
    10
}

fn default_wrap_allowance_mm() -> i32 {
    10
}

impl ShippingSettings {
    /// Whether there's a ship-from address couriers can price from.
    #[must_use]
    pub fn has_origin(&self) -> bool {
        !self.origin.postcode.is_empty() && !self.origin.subdivision.is_empty()
    }

    /// Whether checkout offers `method`.
    #[must_use]
    pub fn offers(&self, method: ShippingMethod) -> bool {
        self.methods.contains(&method)
    }

    fn validate(&self, easyparcel_available: bool) -> Result<(), DataError> {
        let bad = |m: &str| Err(DataError::InvalidInput(m.into()));
        if self.offers(ShippingMethod::Easyparcel) && !easyparcel_available {
            return bad("EasyParcel isn't set up on this server: add [shipping.easyparcel] to its config first");
        }
        if self.offers(ShippingMethod::Pickup) && !self.pickup.is_complete() {
            return bad("set the pickup point's name, address, city, postcode and country before offering pickup");
        }
        let p = &self.pickup;
        if p.country.len() != 2 || !p.country.chars().all(|c| c.is_ascii_uppercase()) {
            return bad("pickup.country must be a two-letter code, e.g. MY");
        }
        if [
            &p.name,
            &p.address_1,
            &p.address_2,
            &p.city,
            &p.state,
            &p.postcode,
            &p.hours,
        ]
        .iter()
        .any(|f| f.chars().count() > 200)
        {
            return bad("pickup fields are limited to 200 characters");
        }
        let o = &self.origin;
        if o.country != "MY" {
            return bad("origin.country must be MY: EasyParcel ships from Malaysia");
        }
        if !o.postcode.is_empty() && (o.postcode.len() != 5 || !o.postcode.chars().all(|c| c.is_ascii_digit())) {
            return bad("origin.postcode must be 5 digits");
        }
        if !o.subdivision.is_empty() && !regions::is_malaysian(&o.subdivision) {
            return bad("origin.subdivision must be a Malaysian state code, MY-01 to MY-16");
        }
        if !(1..=20).contains(&self.max_options) {
            return bad("max_options must be between 1 and 20");
        }
        if !(1000..=70_000).contains(&self.max_parcel_weight_g) {
            return bad("max_parcel_weight_g must be between 1000 and 70000");
        }
        if !(1..=100).contains(&self.check_parcels_over) {
            return bad("check_parcels_over must be between 1 and 100");
        }
        if !(0..=100).contains(&self.wrap_allowance_mm) {
            return bad("wrap_allowance_mm must be between 0 and 100");
        }
        let m = self.markup;
        if !(0..=10_000).contains(&m.percent_bp) {
            return bad("markup.percent_bp must be between 0 and 10000");
        }
        if m.fixed.amount < 0 || m.round_up_to.amount < 0 {
            return bad("markup amounts can't be negative");
        }
        if m.fixed.currency != Currency::MYR || m.round_up_to.currency != Currency::MYR {
            return bad("markup amounts must be in MYR, like EasyParcel's prices");
        }
        Ok(())
    }
}

/// The current settings. The row always exists (a migration creates it).
///
/// # Errors
/// Only database errors.
pub async fn load(conn: &mut PgConnection) -> Result<ShippingSettings, sqlx::Error> {
    let r = sqlx::query!(
        r#"SELECT methods, origin_name, origin_phone, origin_address_1, origin_address_2, origin_city, origin_postcode,
                  origin_subdivision, origin_country,
                  service_method AS "service_method: ServiceMethod", max_options, couriers,
                  markup_bp, markup_fixed_amount, round_up_to_amount, markup_currency,
                  pickup_name, pickup_address_1, pickup_address_2, pickup_city, pickup_state, pickup_postcode,
                  pickup_country, pickup_hours, max_parcel_weight_g, check_parcels_over, wrap_allowance_mm
           FROM shipping_settings"#
    )
    .fetch_one(conn)
    .await?;
    let currency = Currency::from_code(r.markup_currency.trim()).unwrap_or(Currency::MYR);
    Ok(ShippingSettings {
        // Unknown ids can't be stored (a CHECK), so nothing is dropped here.
        methods: r.methods.iter().filter_map(|m| ShippingMethod::from_id(m)).collect(),
        origin: Origin {
            name: r.origin_name,
            phone: r.origin_phone,
            address_1: r.origin_address_1,
            address_2: r.origin_address_2,
            city: r.origin_city,
            postcode: r.origin_postcode,
            subdivision: r.origin_subdivision,
            country: r.origin_country,
        },
        pickup: PickupPoint {
            name: r.pickup_name,
            address_1: r.pickup_address_1,
            address_2: r.pickup_address_2,
            city: r.pickup_city,
            state: r.pickup_state,
            postcode: r.pickup_postcode,
            country: r.pickup_country,
            hours: r.pickup_hours,
        },
        service_method: r.service_method,
        max_options: r.max_options,
        couriers: r.couriers,
        markup: Markup {
            percent_bp: r.markup_bp,
            fixed: Money::new(r.markup_fixed_amount, currency),
            round_up_to: Money::new(r.round_up_to_amount, currency),
        },
        max_parcel_weight_g: r.max_parcel_weight_g,
        check_parcels_over: r.check_parcels_over,
        wrap_allowance_mm: r.wrap_allowance_mm,
    })
}

/// Replaces the settings. `easyparcel_available`: whether this server has
/// EasyParcel configured, without which it can't be switched on.
///
/// # Errors
/// `InvalidInput` for an unusable origin or markup, or a method this
/// server can't offer.
pub async fn save(
    conn: &mut PgConnection,
    mut s: ShippingSettings,
    easyparcel_available: bool,
) -> Result<ShippingSettings, DataError> {
    s.methods.sort_by_key(|m| *m as u8);
    s.methods.dedup();
    s.origin.postcode = s.origin.postcode.trim().to_owned();
    s.origin.subdivision = s.origin.subdivision.trim().to_uppercase();
    s.origin.country = s.origin.country.trim().to_uppercase();
    s.couriers.retain(|c| !c.trim().is_empty());
    s.pickup.country = s.pickup.country.trim().to_uppercase();
    if s.pickup.country.is_empty() {
        s.pickup.country = "MY".into();
    }
    s.validate(easyparcel_available)?;
    let methods: Vec<&str> = s.methods.iter().map(|m| m.id()).collect();
    sqlx::query!(
        "UPDATE shipping_settings SET
           origin_name = $1, origin_phone = $2, origin_address_1 = $3, origin_address_2 = $4, origin_city = $5,
           origin_postcode = $6, origin_subdivision = $7, origin_country = $8,
           service_method = $9, max_options = $10, couriers = $11, markup_bp = $12, markup_fixed_amount = $13,
           round_up_to_amount = $14, markup_currency = $15, methods = $16,
           pickup_name = $17, pickup_address_1 = $18, pickup_address_2 = $19, pickup_city = $20,
           pickup_state = $21, pickup_postcode = $22, pickup_country = $23, pickup_hours = $24,
           max_parcel_weight_g = $25, check_parcels_over = $26, wrap_allowance_mm = $27, updated_at = now()",
        s.origin.name.trim(),
        s.origin.phone.trim(),
        s.origin.address_1.trim(),
        s.origin.address_2.trim(),
        s.origin.city.trim(),
        s.origin.postcode,
        s.origin.subdivision,
        s.origin.country,
        s.service_method as ServiceMethod,
        s.max_options,
        &s.couriers,
        s.markup.percent_bp,
        s.markup.fixed.amount,
        s.markup.round_up_to.amount,
        s.markup.fixed.currency.code(),
        &methods as &[&str],
        s.pickup.name.trim(),
        s.pickup.address_1.trim(),
        s.pickup.address_2.trim(),
        s.pickup.city.trim(),
        s.pickup.state.trim(),
        s.pickup.postcode.trim(),
        s.pickup.country,
        s.pickup.hours.trim(),
        s.max_parcel_weight_g,
        s.check_parcels_over,
        s.wrap_allowance_mm,
    )
    .execute(&mut *conn)
    .await?;
    Ok(load(conn).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markup_adds_a_percentage_then_a_fixed_amount_then_rounds_up() {
        let myr = |a| Money::new(a, Currency::MYR);
        let none = Markup {
            percent_bp: 0,
            fixed: myr(0),
            round_up_to: myr(0),
        };
        assert_eq!(
            none.apply(myr(1512)).unwrap(),
            myr(1512),
            "no markup is the courier price"
        );
        let m = Markup {
            percent_bp: 1000,
            fixed: myr(100),
            round_up_to: myr(100),
        };
        // 15.12 + 10% = 16.632 → 16.63, + 1.00 = 17.63, up to 18.00.
        assert_eq!(m.apply(myr(1512)).unwrap(), myr(1800));
    }
}
