//! The `[rate_limit]` section: request budgets per client and tier.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Request rate limits per client IP. Each tier allows `burst` requests at once,
/// refilling at `per_minute`.
#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
#[serde(default)]
pub struct RateLimitConfig {
    /// Default true. Off only behind something else that limits requests.
    pub enabled: bool,
    /// Every request.
    pub global: Quota,
    /// Login, registration and first-time setup: the endpoints worth brute-forcing.
    pub auth: Quota,
    /// Placing orders. Each order holds stock, so this stops a script from
    /// tying up a product's whole stock with orders it never pays for.
    pub orders: Quota,
    /// Quoting a basket. Anyone can, and packing a basket into parcels is CPU
    /// work, so it's kept well under the global budget.
    pub quotes: Quota,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            global: Quota {
                per_minute: 300,
                burst: 100,
            },
            auth: Quota {
                per_minute: 10,
                burst: 5,
            },
            orders: Quota {
                per_minute: 10,
                burst: 5,
            },
            quotes: Quota {
                per_minute: 60,
                burst: 20,
            },
        }
    }
}

/// One rate-limit tier: `{ per_minute = 10, burst = 5 }`.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, Serialize, PartialEq, Eq)]
pub struct Quota {
    /// Sustained rate: requests a client earns back per minute.
    pub per_minute: u32,
    /// Requests a fresh client may make at once before the rate applies.
    pub burst: u32,
}
