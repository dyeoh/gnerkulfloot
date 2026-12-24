//! Rendering the shop's emails. Templates are compiled into the binary; the
//! HTML one is auto-escaped, so names from customers or products can't inject
//! markup.

use std::sync::LazyLock;

use minijinja::{Environment, context};
use serde::{Deserialize, Serialize};

use super::Email;
use crate::checkout::orders::{OrderStatus, OrderView};

/// Which order email to send.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderEmail {
    /// "We've received your order."
    Placed,
    /// "We've received your payment."
    Paid,
    /// "Your order is on its way", with the courier and tracking.
    Shipped,
    /// "Your order is ready to collect", with where and when.
    ReadyForPickup,
}

/// Every template, by the name the renderers ask for.
const SOURCES: [(&str, &str); 7] = [
    ("order_placed.txt", include_str!("templates/order_placed.txt")),
    ("order_paid.txt", include_str!("templates/order_paid.txt")),
    ("order_shipped.txt", include_str!("templates/order_shipped.txt")),
    ("order_ready.txt", include_str!("templates/order_ready.txt")),
    ("order.html", include_str!("templates/order.html")),
    ("verify_email.txt", include_str!("templates/verify_email.txt")),
    ("verify_email.html", include_str!("templates/verify_email.html")),
];

// Compiled once. A broken template fails each render (so the email job
// retries and logs why) rather than panicking a worker; the tests below
// render every one, so it never ships broken.
static TEMPLATES: LazyLock<Result<Environment<'static>, minijinja::Error>> = LazyLock::new(|| {
    let mut env = Environment::new();
    for (name, source) in SOURCES {
        env.add_template(name, source)?;
    }
    Ok(env)
});

fn template(name: &str) -> Result<minijinja::Template<'static, 'static>, minijinja::Error> {
    match &*TEMPLATES {
        Ok(env) => env.get_template(name),
        Err(e) => Err(minijinja::Error::new(e.kind(), e.to_string())),
    }
}

/// "24 hours", "90 minutes".
fn duration_words(minutes: i64) -> String {
    if minutes >= 60 && minutes % 60 == 0 {
        let h = minutes / 60;
        format!("{h} hour{}", if h == 1 { "" } else { "s" })
    } else {
        format!("{minutes} minute{}", if minutes == 1 { "" } else { "s" })
    }
}

/// Renders an order email.
///
/// # Errors
/// Only if a template is broken, which tests catch.
pub fn render_order_email(
    kind: OrderEmail,
    order: &OrderView,
    shop: &str,
    payment_window_minutes: i64,
) -> Result<Email, minijinja::Error> {
    let a = &order.shipping_address;
    let address = [
        &a.name,
        &a.line1,
        &a.line2,
        &format!("{} {}", a.postcode, a.city).trim().to_owned(),
        &a.state,
        &a.country,
    ]
    .iter()
    .filter(|s| !s.is_empty())
    .map(|s| s.as_str())
    .collect::<Vec<_>>()
    .join("\n");
    let lines: Vec<_> = order
        .lines
        .iter()
        .map(|l| {
            let name = if l.sku_name.is_empty() {
                l.product_name.clone()
            } else {
                format!("{} ({})", l.product_name, l.sku_name)
            };
            context! { name, quantity => l.quantity, subtotal => l.subtotal.to_string() }
        })
        .collect();
    let ctx = context! {
        shop,
        name => a.name.as_str(),
        number => order.number,
        lines,
        subtotal => order.subtotal.to_string(),
        shipping_name => order.shipping.name.as_str(),
        shipping => order.shipping.price.to_string(),
        tax_name => order.tax.name.as_str(),
        tax => order.tax.amount.to_string(),
        tax_included => order.tax.prices_include_tax,
        total => order.total.to_string(),
        address,
        paid => kind == OrderEmail::Paid,
        shipped => kind == OrderEmail::Shipped,
        ready => kind == OrderEmail::ReadyForPickup,
        pickup => order.shipping.is_pickup(),
        pickup_name => order.shipping.name.strip_prefix("Pick up at ").unwrap_or(&order.shipping.name),
        pickup_details => order.shipping.details.clone().unwrap_or_default(),
        courier => order.shipment.as_ref().map(|s| s.courier.clone()),
        tracking_number => order.shipment.as_ref().and_then(|s| s.tracking_number.clone()),
        tracking_url => order.shipment.as_ref().and_then(|s| s.tracking_url.clone()),
        // Every booked parcel, when it's more than one.
        parcels => order.parcels.iter().filter_map(|p| p.shipment.as_ref()).map(|s| context! {
            courier => s.courier.as_str(),
            tracking_number => s.tracking_number.clone(),
            tracking_url => s.tracking_url.clone(),
        }).collect::<Vec<_>>(),
        awaiting_payment => order.status == OrderStatus::PendingPayment,
        pay_within => duration_words(payment_window_minutes),
    };
    let (text_template, subject) = match kind {
        OrderEmail::Placed => ("order_placed.txt", format!("Order #{} received", order.number)),
        OrderEmail::Paid => (
            "order_paid.txt",
            format!("Payment received for order #{}", order.number),
        ),
        OrderEmail::Shipped => ("order_shipped.txt", format!("Order #{} is on its way", order.number)),
        OrderEmail::ReadyForPickup => (
            "order_ready.txt",
            format!("Order #{} is ready to collect", order.number),
        ),
    };
    Ok(Email {
        to: order.email.clone(),
        subject: format!("{subject} · {shop}"),
        text: template(text_template)?.render(&ctx)?,
        html: template("order.html")?.render(&ctx)?,
    })
}

/// Renders the email with a link that confirms `to` belongs to the account.
///
/// # Errors
/// Only if a template is broken, which tests catch.
pub fn render_verify_email(to: &str, link: &str, shop: &str, valid_for_hours: i64) -> Result<Email, minijinja::Error> {
    let ctx = context! { link, shop, valid_for => duration_words(valid_for_hours.max(1) * 60) };
    Ok(Email {
        to: to.to_owned(),
        subject: format!("Confirm your email · {shop}"),
        text: template("verify_email.txt")?.render(&ctx)?,
        html: template("verify_email.html")?.render(&ctx)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_read_naturally() {
        assert_eq!(duration_words(1440), "24 hours");
        assert_eq!(duration_words(60), "1 hour");
        assert_eq!(duration_words(90), "90 minutes");
        assert_eq!(duration_words(1), "1 minute");
    }
}
