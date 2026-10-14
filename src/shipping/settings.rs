//! The shop's shipping settings: which methods checkout offers, where parcels
//! leave from, the box baskets are quoted in, and the markup on courier
//! prices. Admin-managed, one row.

use iso_currency::Currency;
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;

use super::subdivisions;
use crate::{error::DataError, money::Money};

/// Where parcels leave from. Couriers price from the postcode and subdivision;
/// the rest goes on the label.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
pub struct Origin {
    pub name: String,
    pub phone: String,
    pub address_1: String,
    #[serde(default)]
    pub address_2: String,
    pub city: String,
    #[schema(example = "93000")]
    pub postcode: String,
    /// ISO 3166-2, e.g. `MY-13` for Sarawak.
    #[schema(example = "MY-13")]
    pub subdivision: String,
    #[schema(example = "MY")]
    pub country: String,
}

/// The box a basket is quoted in, in centimetres.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash, utoipa::ToSchema)]
pub struct Parcel {
    pub length_cm: i32,
    pub width_cm: i32,
    pub height_cm: i32,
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
    /// Collected from the shop.
    Pickup,
}

impl ShippingMethod {
    /// The id of the adapter behind it, as in option ids (`flat_rate:…`).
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
    Dropoff,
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
    /// The price a shopper pays for a courier price.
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

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
pub struct ShippingSettings {
    /// The methods checkout offers. Flat rates and EasyParcel can both be on,
    /// in which case shoppers see both sets of options.
    pub methods: Vec<ShippingMethod>,
    pub origin: Origin,
    pub parcel: Parcel,
    pub service_method: ServiceMethod,
    /// How many courier options checkout shows, cheapest first.
    pub max_options: i32,
    /// EasyParcel courier ids to offer (e.g. `EP-CR0DF`); empty offers every courier.
    pub couriers: Vec<String>,
    pub markup: Markup,
}

impl ShippingSettings {
    /// Whether there's a ship-from address couriers can price from.
    pub fn has_origin(&self) -> bool {
        !self.origin.postcode.is_empty() && !self.origin.subdivision.is_empty()
    }

    /// Whether checkout offers `method`.
    pub fn offers(&self, method: ShippingMethod) -> bool {
        self.methods.contains(&method)
    }

    fn validate(&self, easyparcel_available: bool) -> Result<(), DataError> {
        let bad = |m: &str| Err(DataError::InvalidInput(m.into()));
        if self.offers(ShippingMethod::Easyparcel) && !easyparcel_available {
            return bad("EasyParcel isn't set up on this server: add [shipping.easyparcel] to its config first");
        }
        let o = &self.origin;
        if o.country != "MY" {
            return bad("origin.country must be MY: EasyParcel ships from Malaysia");
        }
        if !o.postcode.is_empty() && !(o.postcode.len() == 5 && o.postcode.chars().all(|c| c.is_ascii_digit())) {
            return bad("origin.postcode must be 5 digits");
        }
        if !o.subdivision.is_empty() && !subdivisions::is_malaysian(&o.subdivision) {
            return bad("origin.subdivision must be a Malaysian state code, MY-01 to MY-16");
        }
        let p = self.parcel;
        if [p.length_cm, p.width_cm, p.height_cm]
            .iter()
            .any(|d| !(1..=300).contains(d))
        {
            return bad("parcel sizes must be between 1 and 300 cm");
        }
        if !(1..=20).contains(&self.max_options) {
            return bad("max_options must be between 1 and 20");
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

/// The current settings.
pub async fn load(conn: &mut PgConnection) -> Result<ShippingSettings, sqlx::Error> {
    let r = sqlx::query!(
        r#"SELECT methods, origin_name, origin_phone, origin_address_1, origin_address_2, origin_city, origin_postcode,
                  origin_subdivision, origin_country, parcel_length_cm, parcel_width_cm, parcel_height_cm,
                  service_method AS "service_method: ServiceMethod", max_options, couriers,
                  markup_bp, markup_fixed_amount, round_up_to_amount, markup_currency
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
        parcel: Parcel {
            length_cm: r.parcel_length_cm,
            width_cm: r.parcel_width_cm,
            height_cm: r.parcel_height_cm,
        },
        service_method: r.service_method,
        max_options: r.max_options,
        couriers: r.couriers,
        markup: Markup {
            percent_bp: r.markup_bp,
            fixed: Money::new(r.markup_fixed_amount, currency),
            round_up_to: Money::new(r.round_up_to_amount, currency),
        },
    })
}

/// Replaces the settings. `easyparcel_available`: whether this server has
/// EasyParcel configured, without which it can't be switched on.
///
/// # Errors
/// `InvalidInput` for an unusable origin, box or markup, or a method this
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
    s.validate(easyparcel_available)?;
    let methods: Vec<&str> = s.methods.iter().map(|m| m.id()).collect();
    sqlx::query!(
        "UPDATE shipping_settings SET
           origin_name = $1, origin_phone = $2, origin_address_1 = $3, origin_address_2 = $4, origin_city = $5,
           origin_postcode = $6, origin_subdivision = $7, origin_country = $8,
           parcel_length_cm = $9, parcel_width_cm = $10, parcel_height_cm = $11, service_method = $12,
           max_options = $13, couriers = $14, markup_bp = $15, markup_fixed_amount = $16,
           round_up_to_amount = $17, markup_currency = $18, methods = $19, updated_at = now()",
        s.origin.name.trim(),
        s.origin.phone.trim(),
        s.origin.address_1.trim(),
        s.origin.address_2.trim(),
        s.origin.city.trim(),
        s.origin.postcode,
        s.origin.subdivision,
        s.origin.country,
        s.parcel.length_cm,
        s.parcel.width_cm,
        s.parcel.height_cm,
        s.service_method as ServiceMethod,
        s.max_options,
        &s.couriers,
        s.markup.percent_bp,
        s.markup.fixed.amount,
        s.markup.round_up_to.amount,
        s.markup.fixed.currency.code(),
        &methods as &[&str],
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
