//! The `[tax]` section: the fallback rate when no tax rule matches.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Tax fallback when no tax rule matches the destination.
#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
#[serde(default)]
pub struct TaxConfig {
    /// True when shelf prices already include tax (common for consumer shops),
    /// false when tax is added on top at checkout.
    pub prices_include_tax: bool,
    /// Hundredths of a percent: 6% = 600. Zero for shops not registered for tax.
    pub default_rate_bp: i32,
    /// Label shown on orders, e.g. "SST" or "GST".
    pub default_name: String,
    /// How tax is rounded to the currency's minor unit: `half_up` (default)
    /// or `half_even`.
    pub rounding: crate::money::Rounding,
}

impl Default for TaxConfig {
    fn default() -> Self {
        Self {
            prices_include_tax: false,
            default_rate_bp: 0,
            default_name: "Tax".into(),
            rounding: crate::money::Rounding::HalfUp,
        }
    }
}
