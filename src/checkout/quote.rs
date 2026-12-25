//! Pricing a basket: line prices, shipping options, tax and the total.
//! Quoting is read-only; it never holds stock.

use std::{collections::HashMap, sync::LazyLock};

use iso_currency::Currency;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use super::{CheckoutError, Pricing};
use crate::{
    catalog::products::Packing,
    money::Money,
    shipping::{
        self, Destination, ShipmentRequest, ShippingMethod, ShippingOption, Size, packagings, packing, pickup, settings,
    },
    tax::{self, TaxRate},
};

/// One permit per core for packing. Anyone can ask for a quote, and packing
/// shares tokio's blocking threads with password hashing and image
/// processing: past this many at once, quotes wait their turn instead of
/// crowding those out. The request timeout bounds the wait.
static PACKING: LazyLock<tokio::sync::Semaphore> = LazyLock::new(|| {
    tokio::sync::Semaphore::new(std::thread::available_parallelism().map_or(2, std::num::NonZeroUsize::get))
});

/// One line of a basket: a SKU and how many.
#[derive(Clone, Debug, Serialize, Deserialize, utoipa::ToSchema)]
pub struct LineInput {
    /// The SKU (variant) to buy.
    pub sku_id: Uuid,
    /// How many, at least 1. Repeated SKUs are added together.
    pub quantity: i32,
}

/// A basket to price. Send ids and quantities only: prices always come from
/// the server.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct QuoteRequest {
    /// ISO 4217 code; defaults to the shop's currency.
    #[schema(value_type = Option<String>, example = "MYR")]
    pub currency: Option<Currency>,
    /// What's in the basket. At least one line; limits on lines and quantities
    /// come from the `checkout` config.
    pub lines: Vec<LineInput>,
    /// Where it's going. Leave it out (before the shopper has typed an
    /// address) to see only pickup, if the shop offers it.
    #[serde(default)]
    pub destination: Option<Destination>,
    /// Picks a shipping option from a previous quote. Otherwise the cheapest
    /// delivery, or pickup when it's all there is. Picking up (`pickup:shop`)
    /// taxes the order where it's collected.
    pub shipping_option_id: Option<String>,
}

/// A priced basket: its lines, the shipping options for the destination,
/// tax and the total. Nothing is held: prices and stock are checked again
/// when the order is placed.
#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
pub struct Quote {
    /// ISO 4217 code every amount in the quote is in.
    #[schema(value_type = String)]
    pub currency: Currency,
    /// The basket, with repeated SKUs merged, in the order first sent.
    pub lines: Vec<QuoteLine>,
    /// The lines added up, before shipping (and before tax added on top).
    pub subtotal: Money,
    /// Total weight of the items in grams, packaging not included.
    pub weight_g: i64,
    /// Every way this basket can reach the destination, from each shipping
    /// method the shop offers. Empty when nothing ships there.
    pub shipping_options: Vec<ShippingOption>,
    /// The chosen (or cheapest) option. `None` when nothing ships there.
    pub shipping: Option<ShippingOption>,
    /// The tax rate that applies and how much tax the order carries.
    pub tax: TaxSummary,
    /// What the shopper pays: subtotal, the chosen shipping, and tax unless
    /// prices already include it.
    pub total: Money,
}

/// One priced line of a quote.
#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
pub struct QuoteLine {
    /// The SKU (variant) priced.
    pub sku_id: Uuid,
    /// The product the SKU belongs to.
    pub product_id: Uuid,
    /// The product's name as shoppers see it.
    pub product_name: String,
    /// The shop's code for the SKU, e.g. `BKR-RED-M`.
    pub sku_code: String,
    /// The variant's own name, e.g. "Red, M"; empty for a product with one variant.
    pub sku_name: String,
    /// How many, with repeats of the SKU merged.
    pub quantity: i32,
    /// Price of one, in the quote's currency.
    pub unit_price: Money,
    /// `unit_price` × `quantity`.
    pub subtotal: Money,
    /// Tax on this line, rounded per line. Already part of `subtotal` when
    /// prices include tax.
    pub tax: Money,
    /// Whether this quantity is in stock right now. Not a promise: stock is
    /// only held once the order is placed.
    pub in_stock: bool,
}

/// The tax applied to a quote or order.
#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
pub struct TaxSummary {
    /// Label to show, e.g. "SST".
    pub name: String,
    /// Hundredths of a percent: 6% is 600.
    pub rate_bp: i32,
    /// Whether the prices shown already include the tax (so `amount` is not
    /// added to the total).
    pub prices_include_tax: bool,
    /// Tax on the lines plus, where the rule says so, on shipping. Already
    /// part of the prices when `prices_include_tax` is true.
    pub amount: Money,
    /// Whether shipping is taxed too. Internal: not sent to clients.
    #[serde(skip)]
    pub applies_to_shipping: bool,
}

/// Merges repeated SKUs and checks quantities, keeping first-seen order.
pub(crate) fn merge_lines(
    lines: &[LineInput],
    max_lines: usize,
    max_qty: i32,
) -> Result<Vec<LineInput>, CheckoutError> {
    if lines.is_empty() {
        return Err(CheckoutError::InvalidInput("add at least one item".into()));
    }
    let mut merged: Vec<LineInput> = Vec::new();
    for line in lines {
        if line.quantity < 1 {
            return Err(CheckoutError::InvalidInput("quantities must be at least 1".into()));
        }
        match merged.iter_mut().find(|m| m.sku_id == line.sku_id) {
            Some(m) => m.quantity = m.quantity.saturating_add(line.quantity),
            None => merged.push(line.clone()),
        }
    }
    if merged.len() > max_lines {
        return Err(CheckoutError::InvalidInput(format!(
            "at most {max_lines} different items per order"
        )));
    }
    if merged.iter().any(|m| m.quantity > max_qty) {
        return Err(CheckoutError::InvalidInput(format!(
            "at most {max_qty} of one item per order"
        )));
    }
    Ok(merged)
}

/// Prices a basket for a destination.
///
/// # Errors
/// `Unavailable` for a SKU that isn't for sale in this currency,
/// `OverOrderLimit` for more of one than an order may take,
/// `UnknownShippingOption` if the chosen option doesn't apply,
/// `UnknownState` for a destination state its country doesn't have.
#[expect(
    clippy::too_many_lines,
    reason = "lines, then shipping, then tax, in order; split up, each part would take a dozen of the others' values"
)]
pub async fn quote(db: &PgPool, pricing: &Pricing<'_>, req: QuoteRequest) -> Result<Quote, CheckoutError> {
    let currency = req.currency.unwrap_or(pricing.shop.default_currency);
    let lines = merge_lines(&req.lines, pricing.checkout.max_lines, pricing.checkout.max_quantity)?;
    let destination = req
        .destination
        .as_ref()
        .map(|d| d.normalized().map_err(CheckoutError::from))
        .transpose()?;
    let settings = settings::load(&mut *db.acquire().await?).await?;
    let pickup = settings.pickup.destination();
    // Collected orders are taxed where they're sold, not where the shopper lives.
    let tax_destination = match &destination {
        Some(d) if req.shipping_option_id.as_deref() != Some(pickup::OPTION_ID) => d.clone(),
        _ => pickup.clone(),
    };
    // Without an address only pickup can be offered.
    let methods: Vec<ShippingMethod> = match destination {
        Some(_) => settings.methods.clone(),
        None => settings
            .methods
            .iter()
            .copied()
            .filter(|m| *m == ShippingMethod::Pickup)
            .collect(),
    };
    let destination = destination.unwrap_or(pickup);

    let ids: Vec<Uuid> = lines.iter().map(|l| l.sku_id).collect();
    let rows = sqlx::query!(
        r#"SELECT s.id, s.code, s.name, s.stock_available, s.weight_g, s.length_mm, s.width_mm, s.height_mm,
                  s.max_per_order,
                  p.id AS product_id, p.name AS product_name, p.packing AS "packing: Packing",
                  sp.price_amount AS "price_amount?"
           FROM skus s
           JOIN products p ON p.id = s.product_id
           LEFT JOIN sku_prices sp ON sp.sku_id = s.id AND sp.price_currency = $2
           WHERE s.id = ANY($1) AND s.active AND p.status = 'active'"#,
        &ids,
        currency.code()
    )
    .fetch_all(db)
    .await?;
    let by_id: HashMap<Uuid, _> = rows.into_iter().map(|r| (r.id, r)).collect();

    let rate = tax::resolve(db, pricing.tax, &tax_destination).await?;
    let inclusive = pricing.tax.prices_include_tax;

    let mut quote_lines = Vec::with_capacity(lines.len());
    let mut weight_g: i64 = 0;
    let mut items = Vec::new();
    for line in &lines {
        let row = by_id
            .get(&line.sku_id)
            .ok_or(CheckoutError::Unavailable { sku_id: line.sku_id })?;
        if let Some(max) = row.max_per_order
            && line.quantity > max
        {
            return Err(CheckoutError::OverOrderLimit {
                sku_id: line.sku_id,
                max,
            });
        }
        let price = row
            .price_amount
            .ok_or(CheckoutError::Unavailable { sku_id: line.sku_id })?;
        let unit_price = Money::new(price, currency);
        let subtotal = unit_price.times(i64::from(line.quantity))?;
        weight_g += i64::from(row.weight_g) * i64::from(line.quantity);
        let size = match (row.length_mm, row.width_mm, row.height_mm) {
            (Some(l), Some(w), Some(h)) => Some(Size::new(l, w, h)),
            _ => None,
        };
        let name = if row.name.is_empty() {
            row.product_name.clone()
        } else {
            format!("{} ({})", row.product_name, row.name)
        };
        for _ in 0..line.quantity {
            items.push(packing::Item {
                sku_id: row.id,
                name: name.clone(),
                packing: row.packing,
                size,
                weight_g: row.weight_g,
            });
        }
        quote_lines.push(QuoteLine {
            sku_id: row.id,
            product_id: row.product_id,
            product_name: row.product_name.clone(),
            sku_code: row.code.clone(),
            sku_name: row.name.clone(),
            quantity: line.quantity,
            unit_price,
            tax: tax::tax_on(subtotal, rate.rate_bp, inclusive, pricing.tax.rounding)?,
            subtotal,
            in_stock: row.stock_available >= line.quantity,
        });
    }
    let subtotal = Money::sum(currency, quote_lines.iter().map(|l| l.subtotal))?;

    // Pickup needs no parcels; anything else is priced as it'll be packed.
    let units = items.len();
    let plans = if methods.iter().any(|m| *m != ShippingMethod::Pickup) {
        let packagings = packagings::active(&mut *db.acquire().await?).await?;
        let max_parcel_g = settings.max_parcel_weight_g;
        packing::wrap(&mut items, settings.wrap_allowance_mm);
        // `PACKING` is never closed, so this always waits for a permit; if it
        // were closed, packing unthrottled beats refusing every quote.
        let _permit = PACKING.acquire().await.ok();
        // Packing is CPU work; keep it off the threads serving requests.
        tokio::task::spawn_blocking(move || packing::plans(&items, &packagings, max_parcel_g))
            .await
            .map_err(|e| shipping::ShippingError::Provider(format!("packing failed: {e}")))?
    } else {
        Vec::new()
    };
    let shipment = ShipmentRequest {
        currency,
        destination,
        weight_g,
        subtotal,
        plans,
    };
    let mut shipping_options = shipping::quote_all(pricing.shipping, &methods, &shipment).await?;
    // Packed in batches, or in many parcels: staff look before booking.
    for o in shipping_options.iter_mut().filter(|o| !o.is_pickup()) {
        o.check_parcels = units > packing::MAX_PACKED_UNITS
            || o.parcels.len() > usize::try_from(settings.check_parcels_over).unwrap_or(usize::MAX);
    }
    let shipping = match &req.shipping_option_id {
        Some(id) => Some(
            shipping_options
                .iter()
                .find(|o| &o.id == id)
                .cloned()
                .ok_or(CheckoutError::UnknownShippingOption)?,
        ),
        // An address means delivery: free pickup isn't the default, only a choice.
        None => shipping_options
            .iter()
            .find(|o| !o.is_pickup())
            .or_else(|| shipping_options.first())
            .cloned(),
    };

    totals(
        currency,
        quote_lines,
        subtotal,
        weight_g,
        shipping_options,
        shipping,
        rate,
        inclusive,
        pricing.tax.rounding,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "each is one finished piece of the quote; a struct built only to call this would just rename them"
)]
fn totals(
    currency: Currency,
    lines: Vec<QuoteLine>,
    subtotal: Money,
    weight_g: i64,
    shipping_options: Vec<ShippingOption>,
    shipping: Option<ShippingOption>,
    rate: TaxRate,
    inclusive: bool,
    rounding: crate::money::Rounding,
) -> Result<Quote, CheckoutError> {
    let shipping_price = shipping.as_ref().map_or(Money::zero(currency), |s| s.price);
    let shipping_tax = if rate.applies_to_shipping {
        tax::tax_on(shipping_price, rate.rate_bp, inclusive, rounding)?
    } else {
        Money::zero(currency)
    };
    let tax_amount = Money::sum(currency, lines.iter().map(|l| l.tax))?.checked_add(shipping_tax)?;
    let mut total = subtotal.checked_add(shipping_price)?;
    if !inclusive {
        total = total.checked_add(tax_amount)?;
    }
    Ok(Quote {
        currency,
        lines,
        subtotal,
        weight_g,
        shipping_options,
        shipping,
        tax: TaxSummary {
            name: rate.name,
            rate_bp: rate.rate_bp,
            prices_include_tax: inclusive,
            amount: tax_amount,
            applies_to_shipping: rate.applies_to_shipping,
        },
        total,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(q: i32) -> LineInput {
        LineInput {
            sku_id: Uuid::nil(),
            quantity: q,
        }
    }

    #[test]
    fn merges_repeated_skus_and_checks_limits() {
        let other = Uuid::from_u128(7);
        let merged = merge_lines(
            &[
                line(2),
                LineInput {
                    sku_id: other,
                    quantity: 1,
                },
                line(3),
            ],
            10,
            10,
        )
        .unwrap();
        assert_eq!(merged.len(), 2);
        assert_eq!((merged[0].sku_id, merged[0].quantity), (Uuid::nil(), 5));
        assert!(merge_lines(&[], 10, 10).is_err());
        assert!(merge_lines(&[line(0)], 10, 10).is_err());
        assert!(merge_lines(&[line(6), line(6)], 10, 10).is_err());
    }
}
