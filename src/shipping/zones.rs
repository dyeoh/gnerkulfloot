//! Admin management of the flat-rate adapter's zones and rates.

use std::collections::HashMap;

use iso_currency::Currency;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::{
    catalog::{double_option, require_name},
    error::DataError,
};

/// A place a zone covers: a whole country, or one state of it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
pub struct Region {
    /// ISO 3166-1 alpha-2, e.g. `MY`.
    pub country: String,
    /// Empty for the whole country. Matched against the shopper's state,
    /// ignoring case, e.g. `Sabah`. For a country listed by
    /// `GET /v1/regions` it must be one of its states, and is stored as its
    /// name there, uppercased.
    #[serde(default)]
    pub state: String,
}

/// A named group of regions sharing flat rates, e.g. "East Malaysia".
///
/// A destination uses the zones naming its state if any do, and otherwise
/// the zones covering its whole country.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Zone {
    /// The zone's id, for editing it and adding rates.
    pub id: Uuid,
    /// Staff-facing name; shoppers see the rates' names.
    pub name: String,
    /// The places it covers, by country, then state.
    pub regions: Vec<Region>,
    /// Its rates, in display order.
    pub rates: Vec<Rate>,
}

/// One flat-rate shipping option in a zone, offered at checkout for
/// baskets in its currency and weight range.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Rate {
    /// The rate's id. Checkout options from it have the id `flat_rate:<id>`.
    pub id: Uuid,
    /// The zone it belongs to.
    pub zone_id: Uuid,
    /// Shown to shoppers as the option's name, e.g. "Standard (3-5 days)".
    pub name: String,
    /// ISO 4217 code. Only baskets in this currency are offered the rate.
    #[schema(value_type = String)]
    pub currency: Currency,
    /// Price in minor units of `currency` (800 is RM8.00).
    pub amount: i64,
    /// Applies to parcels from this weight, in grams.
    pub min_weight_g: i32,
    /// Up to this weight in grams; no upper limit when null.
    pub max_weight_g: Option<i32>,
    /// Free when the subtotal reaches this, in minor units.
    pub free_over_amount: Option<i64>,
    /// Inactive rates are kept but never offered.
    pub active: bool,
    /// Sort order at checkout, lowest first (then cheapest first).
    pub position: i32,
}

/// A new zone.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct ZoneInput {
    /// Staff-facing name; can't be blank.
    pub name: String,
    /// At least one. Countries are two-letter ISO codes; duplicates are dropped.
    pub regions: Vec<Region>,
}

/// Changes to a zone. Fields left out stay as they are.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct ZonePatch {
    /// New name; can't be blank.
    pub name: Option<String>,
    /// Replaces all regions when present.
    pub regions: Option<Vec<Region>>,
}

/// A new rate in a zone.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct NewRate {
    /// Shown to shoppers as the option's name; can't be blank.
    pub name: String,
    /// ISO 4217 code of `amount` and `free_over_amount`.
    #[schema(value_type = String)]
    pub currency: Currency,
    /// Price in minor units of `currency` (800 is RM8.00).
    pub amount: i64,
    /// Applies to parcels from this weight, in grams.
    #[serde(default)]
    pub min_weight_g: i32,
    /// Up to this weight in grams; no upper limit when null.
    pub max_weight_g: Option<i32>,
    /// Free when the subtotal reaches this, in minor units.
    pub free_over_amount: Option<i64>,
    /// Offered at checkout. Default true.
    #[serde(default = "yes")]
    #[schema(default = true)]
    pub active: bool,
    /// Sort order at checkout, lowest first. Default 0.
    #[serde(default)]
    pub position: i32,
}

fn yes() -> bool {
    true
}

/// Changes to a rate. Fields left out stay as they are; the currency can't
/// change.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct RatePatch {
    /// New name; can't be blank.
    pub name: Option<String>,
    /// Minor units of the rate's currency.
    pub amount: Option<i64>,
    /// Lowest weight it applies to, in grams.
    pub min_weight_g: Option<i32>,
    /// `null` removes the upper limit; leave it out to keep it.
    #[serde(default, deserialize_with = "double_option")]
    pub max_weight_g: Option<Option<i32>>,
    /// `null` removes free shipping; leave it out to keep it.
    #[serde(default, deserialize_with = "double_option")]
    pub free_over_amount: Option<Option<i64>>,
    /// Offer it at checkout or not.
    pub active: Option<bool>,
    /// Sort order at checkout, lowest first.
    pub position: Option<i32>,
}

fn invalid(msg: &str) -> DataError {
    DataError::InvalidInput(msg.into())
}

fn normalize_regions(regions: &[Region]) -> Result<Vec<Region>, DataError> {
    if regions.is_empty() {
        return Err(invalid("a zone needs at least one region"));
    }
    regions
        .iter()
        .map(|r| {
            let country = r.country.trim().to_ascii_uppercase();
            if country.len() != 2 || !country.chars().all(|c| c.is_ascii_alphabetic()) {
                return Err(invalid("region country must be a two-letter ISO code, e.g. MY"));
            }
            // The same form checkout compares in, so a typo is refused here
            // instead of leaving a zone no address ever matches.
            Ok(Region {
                state: crate::regions::canonical_state(&country, &r.state)?,
                country,
            })
        })
        .collect()
}

fn validate_rate(amount: i64, min: i32, max: Option<i32>, free_over: Option<i64>) -> Result<(), DataError> {
    if amount < 0 || free_over.is_some_and(|f| f < 0) {
        return Err(invalid("amounts can't be negative"));
    }
    if min < 0 || max.is_some_and(|m| m < min) {
        return Err(invalid("weight range is invalid"));
    }
    Ok(())
}

/// Every zone with its regions and rates (active or not), by name.
///
/// # Errors
/// Only database errors.
pub async fn list(db: &PgPool) -> Result<Vec<Zone>, sqlx::Error> {
    let zones = sqlx::query!("SELECT id, name FROM shipping_zones ORDER BY name")
        .fetch_all(db)
        .await?;
    let mut regions: HashMap<Uuid, Vec<Region>> = HashMap::new();
    for r in sqlx::query!("SELECT zone_id, country, state FROM shipping_zone_regions ORDER BY country, state")
        .fetch_all(db)
        .await?
    {
        regions.entry(r.zone_id).or_default().push(Region {
            country: r.country,
            state: r.state,
        });
    }
    let mut rates: HashMap<Uuid, Vec<Rate>> = HashMap::new();
    for r in load_rates(db, None).await? {
        rates.entry(r.zone_id).or_default().push(r);
    }
    Ok(zones
        .into_iter()
        .map(|z| Zone {
            regions: regions.remove(&z.id).unwrap_or_default(),
            rates: rates.remove(&z.id).unwrap_or_default(),
            id: z.id,
            name: z.name,
        })
        .collect())
}

/// One zone with its regions and rates.
///
/// # Errors
/// `NotFound` for an unknown id.
pub async fn get(db: &PgPool, id: Uuid) -> Result<Zone, DataError> {
    list(db)
        .await?
        .into_iter()
        .find(|z| z.id == id)
        .ok_or(DataError::NotFound)
}

/// Creates a zone with no rates yet; add them with [`create_rate`].
///
/// # Errors
/// `InvalidInput` for a blank name, no regions, or a country that isn't a
/// two-letter code; `UnknownState` for a state its country doesn't have.
pub async fn create(db: &PgPool, input: ZoneInput) -> Result<Zone, DataError> {
    let name = require_name_data(&input.name)?;
    let regions = normalize_regions(&input.regions)?;
    let mut tx = db.begin().await?;
    let id = Uuid::now_v7();
    sqlx::query!("INSERT INTO shipping_zones (id, name) VALUES ($1, $2)", id, name)
        .execute(&mut *tx)
        .await?;
    replace_regions(&mut tx, id, &regions).await?;
    tx.commit().await?;
    get(db, id).await
}

/// Renames a zone or replaces its regions.
///
/// # Errors
/// `NotFound` for an unknown id; `InvalidInput` as for [`create`].
pub async fn update(db: &PgPool, id: Uuid, patch: ZonePatch) -> Result<Zone, DataError> {
    let name = patch.name.as_deref().map(require_name_data).transpose()?;
    let regions = patch.regions.as_deref().map(normalize_regions).transpose()?;
    let mut tx = db.begin().await?;
    let updated = sqlx::query!(
        "UPDATE shipping_zones SET name = COALESCE($2, name), updated_at = now() WHERE id = $1",
        id,
        name
    )
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() == 0 {
        return Err(DataError::NotFound);
    }
    if let Some(regions) = regions {
        replace_regions(&mut tx, id, &regions).await?;
    }
    tx.commit().await?;
    get(db, id).await
}

async fn replace_regions(conn: &mut PgConnection, zone_id: Uuid, regions: &[Region]) -> Result<(), sqlx::Error> {
    sqlx::query!("DELETE FROM shipping_zone_regions WHERE zone_id = $1", zone_id)
        .execute(&mut *conn)
        .await?;
    for r in regions {
        sqlx::query!(
            "INSERT INTO shipping_zone_regions (zone_id, country, state) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
            zone_id,
            r.country,
            r.state
        )
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Deletes a zone, its regions and its rates. Orders already placed keep
/// the shipping they were quoted.
///
/// # Errors
/// `NotFound` for an unknown id.
pub async fn delete(db: &PgPool, id: Uuid) -> Result<(), DataError> {
    let deleted = sqlx::query!("DELETE FROM shipping_zones WHERE id = $1", id)
        .execute(db)
        .await?;
    if deleted.rows_affected() == 0 {
        return Err(DataError::NotFound);
    }
    Ok(())
}

/// Adds a rate to a zone.
///
/// # Errors
/// `NotFound` for an unknown zone; `InvalidInput` for a blank name, a
/// negative amount or threshold, or a weight range that's negative or ends
/// before it starts.
pub async fn create_rate(db: &PgPool, zone_id: Uuid, r: NewRate) -> Result<Rate, DataError> {
    let name = require_name_data(&r.name)?;
    validate_rate(r.amount, r.min_weight_g, r.max_weight_g, r.free_over_amount)?;
    let zone_exists = sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM shipping_zones WHERE id = $1) AS "e!""#,
        zone_id
    )
    .fetch_one(db)
    .await?;
    if !zone_exists {
        return Err(DataError::NotFound);
    }
    let id = Uuid::now_v7();
    sqlx::query!(
        "INSERT INTO shipping_rates
             (id, zone_id, name, price_currency, price_amount, min_weight_g, max_weight_g, free_over_amount, active, position)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        id,
        zone_id,
        name,
        r.currency.code(),
        r.amount,
        r.min_weight_g,
        r.max_weight_g,
        r.free_over_amount,
        r.active,
        r.position,
    )
    .execute(db)
    .await?;
    get_rate(db, id).await
}

/// Changes a rate. The result is checked as a whole, so a patch can't leave
/// the weight range inverted.
///
/// # Errors
/// `NotFound` for an unknown rate; `InvalidInput` as for [`create_rate`].
pub async fn update_rate(db: &PgPool, id: Uuid, p: RatePatch) -> Result<Rate, DataError> {
    let current = get_rate(db, id).await?;
    let name = p.name.as_deref().map(require_name_data).transpose()?;
    let max = p.max_weight_g.unwrap_or(current.max_weight_g);
    let free_over = p.free_over_amount.unwrap_or(current.free_over_amount);
    validate_rate(
        p.amount.unwrap_or(current.amount),
        p.min_weight_g.unwrap_or(current.min_weight_g),
        max,
        free_over,
    )?;
    sqlx::query!(
        "UPDATE shipping_rates SET
             name             = COALESCE($2, name),
             price_amount     = COALESCE($3, price_amount),
             min_weight_g     = COALESCE($4, min_weight_g),
             max_weight_g     = $5,
             free_over_amount = $6,
             active           = COALESCE($7, active),
             position         = COALESCE($8, position),
             updated_at       = now()
         WHERE id = $1",
        id,
        name,
        p.amount,
        p.min_weight_g,
        max,
        free_over,
        p.active,
        p.position,
    )
    .execute(db)
    .await?;
    get_rate(db, id).await
}

/// Deletes a rate. To stop offering it but keep it, set `active` false instead.
///
/// # Errors
/// `NotFound` for an unknown rate.
pub async fn delete_rate(db: &PgPool, id: Uuid) -> Result<(), DataError> {
    let deleted = sqlx::query!("DELETE FROM shipping_rates WHERE id = $1", id)
        .execute(db)
        .await?;
    if deleted.rows_affected() == 0 {
        return Err(DataError::NotFound);
    }
    Ok(())
}

async fn get_rate(db: &PgPool, id: Uuid) -> Result<Rate, DataError> {
    load_rates(db, Some(id)).await?.pop().ok_or(DataError::NotFound)
}

async fn load_rates(db: &PgPool, id: Option<Uuid>) -> Result<Vec<Rate>, sqlx::Error> {
    let rows = sqlx::query!(
        "SELECT id, zone_id, name, price_currency, price_amount, min_weight_g, max_weight_g, free_over_amount, active, position
         FROM shipping_rates WHERE ($1::uuid IS NULL OR id = $1) ORDER BY position, price_amount",
        id
    )
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|r| {
            Some(Rate {
                currency: Currency::from_code(&r.price_currency)?,
                id: r.id,
                zone_id: r.zone_id,
                name: r.name,
                amount: r.price_amount,
                min_weight_g: r.min_weight_g,
                max_weight_g: r.max_weight_g,
                free_over_amount: r.free_over_amount,
                active: r.active,
                position: r.position,
            })
        })
        .collect())
}

fn require_name_data(name: &str) -> Result<String, DataError> {
    require_name(name).map_err(|e| DataError::InvalidInput(e.to_string()))
}
