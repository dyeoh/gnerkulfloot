//! The `[shop]` section: the shop's name and default currency.

use iso_currency::Currency;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Shop-wide defaults.
#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
#[serde(default)]
pub struct ShopConfig {
    /// Shown in email subjects and bodies. Default `"gnerkulfloot"`.
    pub name: String,
    /// Currency used when a request doesn't ask for one. Any ISO 4217 code.
    /// Default `USD`.
    #[schemars(with = "String")]
    pub default_currency: Currency,
}

impl Default for ShopConfig {
    fn default() -> Self {
        Self {
            name: "gnerkulfloot".into(),
            default_currency: Currency::USD,
        }
    }
}
