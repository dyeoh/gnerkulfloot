//! SKUs: the buyable variants of a product, with their prices and stock.
//!
//! Stock is only ever changed by relative adjustments (`+5`, `-2`), never set
//! to an absolute number. `stock_available` already has units held by unpaid
//! orders taken off, so "set stock to 10 after a recount" would silently
//! release those holds and oversell.

use std::collections::{HashMap, HashSet};

use iso_currency::Currency;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{CatalogError, double_option, map_unique};
use crate::shipping::Size;

/// A SKU's price in one currency, in minor units.
#[derive(Clone, Debug, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SkuPrice {
    /// ISO 4217 code. A SKU has at most one price per currency.
    #[schema(value_type = String)]
    pub currency: Currency,
    /// Minor units of `currency` (1990 is RM19.90).
    pub amount: i64,
    /// Optional "was" price, shown struck through.
    pub compare_at_amount: Option<i64>,
}

/// A buyable variant of a product, as staff see it: code, stock, shipping
/// measurements and every price.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Sku {
    /// The id orders and baskets refer to (`sku_id`).
    pub id: Uuid,
    /// The product this is a variant of.
    pub product_id: Uuid,
    /// The shop's own stock code; unique across the shop, no spaces.
    pub code: String,
    /// What tells this variant apart, e.g. "Red, M"; empty when the product has
    /// only one.
    pub name: String,
    /// Free-form JSON object of option values, e.g. `{"colour": "red"}`.
    #[schema(value_type = Object)]
    pub options: Value,
    /// Units for sale now, with units held by unpaid orders already taken off.
    pub stock_available: i32,
    /// The most one order may take; `null` for no limit.
    pub max_per_order: Option<i32>,
    /// Weight in grams.
    pub weight_g: i32,
    /// As sold, in its own box if it has one. `null` until measured; until
    /// then it's packed as if it took no room.
    pub size: Option<Size>,
    /// Inactive SKUs are kept but can't be bought.
    pub active: bool,
    /// Sort order among the product's SKUs, lowest first.
    pub position: i32,
    /// One price per currency it's sold in; no price means not sold in that currency.
    pub prices: Vec<SkuPrice>,
}

/// A SKU to add to a product.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct NewSku {
    /// The shop's own stock code: 1–64 characters, no spaces, unique across the shop.
    pub code: String,
    /// What tells this variant apart, e.g. "Red, M". Optional.
    #[serde(default)]
    pub name: String,
    /// JSON object of option values. Defaults to `{}`.
    #[serde(default = "empty_object")]
    #[schema(value_type = Object)]
    pub options: Value,
    /// Opening stock.
    #[serde(default)]
    pub stock_available: i32,
    /// The most one order may take, so nobody can hold it all with an order
    /// they never pay for. Leave out for no limit.
    #[serde(default)]
    pub max_per_order: Option<i32>,
    /// Weight in grams, for shipping rates.
    #[serde(default)]
    pub weight_g: i32,
    /// As sold, in its own box if it has one, for working out parcels.
    #[serde(default)]
    pub size: Option<Size>,
    /// Whether it can be bought. Defaults to true.
    #[serde(default = "yes")]
    #[schema(default = true)]
    pub active: bool,
    /// Sort order among the product's SKUs, lowest first. Defaults to 0.
    #[serde(default)]
    pub position: i32,
    /// Prices, at most one per currency, none negative. Without a price in a
    /// currency, the SKU isn't sold in it.
    #[serde(default)]
    pub prices: Vec<SkuPrice>,
}

fn empty_object() -> Value {
    Value::Object(serde_json::Map::new())
}

fn yes() -> bool {
    true
}

/// Partial update. Stock isn't here on purpose; see the module docs.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct SkuPatch {
    /// New stock code: 1–64 characters, no spaces, unique across the shop.
    pub code: Option<String>,
    /// New variant name.
    pub name: Option<String>,
    /// Replaces the option values; must be a JSON object.
    #[schema(value_type = Option<Object>)]
    pub options: Option<Value>,
    /// Weight in grams, not negative.
    pub weight_g: Option<i32>,
    /// `null` clears it; leave it out to keep it.
    #[serde(default, deserialize_with = "double_option")]
    pub max_per_order: Option<Option<i32>>,
    /// `null` clears it; leave it out to keep it.
    #[serde(default, deserialize_with = "double_option")]
    pub size: Option<Option<Size>>,
    /// Whether it can be bought.
    pub active: Option<bool>,
    /// Sort order among the product's SKUs.
    pub position: Option<i32>,
    /// Replaces all prices when present.
    pub prices: Option<Vec<SkuPrice>>,
}

fn validate_code(code: &str) -> Result<String, CatalogError> {
    let code = code.trim();
    if code.is_empty() || code.len() > 64 || code.chars().any(char::is_whitespace) {
        return Err(CatalogError::InvalidInput(
            "SKU code must be 1–64 characters with no spaces".into(),
        ));
    }
    Ok(code.to_owned())
}

fn validate_prices(prices: &[SkuPrice]) -> Result<(), CatalogError> {
    let mut seen = HashSet::new();
    for p in prices {
        if !seen.insert(p.currency) {
            return Err(CatalogError::InvalidInput(format!(
                "{} is priced twice",
                p.currency.code()
            )));
        }
        if p.amount < 0 || p.compare_at_amount.is_some_and(|c| c < 0) {
            return Err(CatalogError::InvalidInput("prices can't be negative".into()));
        }
    }
    Ok(())
}

fn validate_options(options: &Value) -> Result<(), CatalogError> {
    if options.is_object() {
        Ok(())
    } else {
        Err(CatalogError::InvalidInput("options must be a JSON object".into()))
    }
}

fn validate_size(size: Option<&Size>) -> Result<(), CatalogError> {
    size.map_or(Ok(()), |s| s.validate("size").map_err(CatalogError::InvalidInput))
}

fn validate_max_per_order(max: Option<i32>) -> Result<(), CatalogError> {
    if max.is_some_and(|m| m < 1) {
        return Err(CatalogError::InvalidInput("max_per_order must be at least 1".into()));
    }
    Ok(())
}

fn validate_non_negative(field: &str, value: i32) -> Result<(), CatalogError> {
    if value < 0 {
        return Err(CatalogError::InvalidInput(format!("{field} can't be negative")));
    }
    Ok(())
}

/// Adds a SKU to product `product_id`, with its opening stock and prices.
///
/// # Errors
/// `InvalidInput` for a bad code, options that aren't an object, a currency
/// priced twice, a negative price, stock or weight, a `max_per_order` below 1
/// or an implausible size; `NotFound` for an unknown product; `SkuCodeTaken`
/// if another SKU has the code.
pub async fn create(db: &PgPool, product_id: Uuid, new: NewSku) -> Result<Sku, CatalogError> {
    let code = validate_code(&new.code)?;
    validate_options(&new.options)?;
    validate_prices(&new.prices)?;
    validate_non_negative("stock_available", new.stock_available)?;
    validate_non_negative("weight_g", new.weight_g)?;
    validate_max_per_order(new.max_per_order)?;
    validate_size(new.size.as_ref())?;

    let mut tx = db.begin().await?;
    let product_exists = sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM products WHERE id = $1) AS "e!""#,
        product_id
    )
    .fetch_one(&mut *tx)
    .await?;
    if !product_exists {
        return Err(CatalogError::NotFound);
    }
    let id = Uuid::now_v7();
    sqlx::query!(
        "INSERT INTO skus (id, product_id, code, name, options, stock_available, weight_g, active, position,
                           length_mm, width_mm, height_mm, max_per_order)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
        id,
        product_id,
        code,
        new.name.trim(),
        new.options,
        new.stock_available,
        new.weight_g,
        new.active,
        new.position,
        new.size.map(|s| s.length_mm),
        new.size.map(|s| s.width_mm),
        new.size.map(|s| s.height_mm),
        new.max_per_order,
    )
    .execute(&mut *tx)
    .await
    .map_err(map_unique)?;
    replace_prices(&mut tx, id, &new.prices).await?;
    tx.commit().await?;
    get(db, id).await
}

/// Applies a partial update. Stock can't be set here: use [`adjust_stock`].
/// `prices`, when given, replaces every price.
///
/// # Errors
/// As [`create`]'s validation, plus `NotFound` for an unknown SKU and
/// `SkuCodeTaken` for a code another SKU has.
pub async fn update(db: &PgPool, id: Uuid, patch: SkuPatch) -> Result<Sku, CatalogError> {
    let code = patch.code.as_deref().map(validate_code).transpose()?;
    if let Some(options) = &patch.options {
        validate_options(options)?;
    }
    if let Some(prices) = &patch.prices {
        validate_prices(prices)?;
    }
    if let Some(w) = patch.weight_g {
        validate_non_negative("weight_g", w)?;
    }
    if let Some(size) = &patch.size {
        validate_size(size.as_ref())?;
    }
    if let Some(max) = patch.max_per_order {
        validate_max_per_order(max)?;
    }
    let size = patch.size.flatten();

    let mut tx = db.begin().await?;
    let updated = sqlx::query!(
        "UPDATE skus SET
             code       = COALESCE($2, code),
             name       = COALESCE($3, name),
             options    = COALESCE($4, options),
             weight_g   = COALESCE($5, weight_g),
             active     = COALESCE($6, active),
             position   = COALESCE($7, position),
             length_mm  = CASE WHEN $8 THEN $9 ELSE length_mm END,
             width_mm   = CASE WHEN $8 THEN $10 ELSE width_mm END,
             height_mm  = CASE WHEN $8 THEN $11 ELSE height_mm END,
             max_per_order = CASE WHEN $12 THEN $13 ELSE max_per_order END,
             updated_at = now()
         WHERE id = $1",
        id,
        code,
        patch.name.as_deref().map(str::trim),
        patch.options,
        patch.weight_g,
        patch.active,
        patch.position,
        patch.size.is_some(),
        size.map(|s| s.length_mm),
        size.map(|s| s.width_mm),
        size.map(|s| s.height_mm),
        patch.max_per_order.is_some(),
        patch.max_per_order.flatten(),
    )
    .execute(&mut *tx)
    .await
    .map_err(map_unique)?;
    if updated.rows_affected() == 0 {
        return Err(CatalogError::NotFound);
    }
    if let Some(prices) = &patch.prices {
        replace_prices(&mut tx, id, prices).await?;
    }
    tx.commit().await?;
    get(db, id).await
}

async fn replace_prices(conn: &mut PgConnection, sku_id: Uuid, prices: &[SkuPrice]) -> Result<(), sqlx::Error> {
    sqlx::query!("DELETE FROM sku_prices WHERE sku_id = $1", sku_id)
        .execute(&mut *conn)
        .await?;
    for p in prices {
        sqlx::query!(
            "INSERT INTO sku_prices (sku_id, price_currency, price_amount, compare_at_amount) VALUES ($1, $2, $3, $4)",
            sku_id,
            p.currency.code(),
            p.amount,
            p.compare_at_amount,
        )
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Adds `delta` units to stock (negative to remove), atomically.
///
/// # Errors
/// `InsufficientStock` if removing more than is available, `NotFound` for an unknown SKU.
pub async fn adjust_stock(db: &PgPool, id: Uuid, delta: i32) -> Result<i32, CatalogError> {
    // The WHERE clause makes check-and-update a single atomic step, so two
    // concurrent adjustments can never take stock below zero.
    let new_level = sqlx::query_scalar!(
        "UPDATE skus SET stock_available = stock_available + $2, updated_at = now()
         WHERE id = $1 AND stock_available + $2 >= 0
         RETURNING stock_available",
        id,
        delta
    )
    .fetch_optional(db)
    .await?;
    if let Some(level) = new_level {
        return Ok(level);
    }
    let available = sqlx::query_scalar!("SELECT stock_available FROM skus WHERE id = $1", id)
        .fetch_optional(db)
        .await?
        .ok_or(CatalogError::NotFound)?;
    Err(CatalogError::InsufficientStock { available })
}

/// One SKU with its prices.
///
/// # Errors
/// `NotFound` for an unknown id; the database error if it can't be read.
pub async fn get(db: &PgPool, id: Uuid) -> Result<Sku, CatalogError> {
    let mut skus = load(db, LoadBy::Sku(id)).await?;
    skus.pop().ok_or(CatalogError::NotFound)
}

/// Every SKU of a product, by `position`, with their prices. Empty for an
/// unknown product.
///
/// # Errors
/// The database error if they can't be read.
pub async fn for_product(db: &PgPool, product_id: Uuid) -> Result<Vec<Sku>, sqlx::Error> {
    load(db, LoadBy::Product(product_id)).await
}

enum LoadBy {
    Sku(Uuid),
    Product(Uuid),
}

async fn load(db: &PgPool, by: LoadBy) -> Result<Vec<Sku>, sqlx::Error> {
    let (sku_id, product_id) = match by {
        LoadBy::Sku(id) => (Some(id), None),
        LoadBy::Product(id) => (None, Some(id)),
    };
    let rows = sqlx::query!(
        "SELECT id, product_id, code, name, options, stock_available, weight_g, active, position,
                length_mm, width_mm, height_mm, max_per_order
         FROM skus
         WHERE ($1::uuid IS NULL OR id = $1) AND ($2::uuid IS NULL OR product_id = $2)
         ORDER BY position, created_at",
        sku_id,
        product_id
    )
    .fetch_all(db)
    .await?;
    let ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
    let mut prices: HashMap<Uuid, Vec<SkuPrice>> = HashMap::new();
    for p in sqlx::query!(
        "SELECT sku_id, price_currency, price_amount, compare_at_amount FROM sku_prices
         WHERE sku_id = ANY($1) ORDER BY price_currency",
        &ids
    )
    .fetch_all(db)
    .await?
    {
        // Only codes we wrote ourselves are stored, so an unknown one means a manual edit; skip it.
        if let Some(currency) = Currency::from_code(&p.price_currency) {
            prices.entry(p.sku_id).or_default().push(SkuPrice {
                currency,
                amount: p.price_amount,
                compare_at_amount: p.compare_at_amount,
            });
        }
    }
    Ok(rows
        .into_iter()
        .map(|r| Sku {
            prices: prices.remove(&r.id).unwrap_or_default(),
            id: r.id,
            product_id: r.product_id,
            code: r.code,
            name: r.name,
            options: r.options,
            stock_available: r.stock_available,
            max_per_order: r.max_per_order,
            weight_g: r.weight_g,
            size: match (r.length_mm, r.width_mm, r.height_mm) {
                (Some(l), Some(w), Some(h)) => Some(Size::new(l, w, h)),
                _ => None,
            },
            active: r.active,
            position: r.position,
        })
        .collect())
}
