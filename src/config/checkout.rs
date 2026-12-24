//! The `[checkout]` section: order limits and how long unpaid orders hold stock.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Checkout and order behaviour.
#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
#[serde(default)]
pub struct CheckoutConfig {
    /// How long an unpaid order holds its stock before it expires. Generous by
    /// default because payments are confirmed by hand until an automatic payment
    /// adapter is set up; lower it (e.g. to 30) once confirmation is automatic.
    pub payment_window_minutes: i64,
    /// Most different items (SKUs) in one basket. Default 100.
    pub max_lines: usize,
    /// Most of one item in one basket, after repeated lines are added
    /// together. Default 999. A SKU's own `max_per_order` may be lower.
    pub max_quantity: i32,
    /// How many orders awaiting payment one client (an IP address, or an IPv6
    /// /64) may hold at once, so nobody can tie up stock with orders they never
    /// pay for. Staff placing orders aren't counted.
    pub max_unpaid_per_client: i64,
}

impl Default for CheckoutConfig {
    fn default() -> Self {
        Self {
            payment_window_minutes: 24 * 60,
            max_lines: 100,
            max_quantity: 999,
            max_unpaid_per_client: 3,
        }
    }
}
