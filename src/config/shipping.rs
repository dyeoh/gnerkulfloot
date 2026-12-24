//! The `[shipping]` section: which carrier integrations admins can switch on.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// What the server can ship with. Which methods checkout actually offers is
/// a shipping setting admins switch (`/v1/admin/shipping/settings`).
/// Not `Debug`: `easyparcel` holds secrets.
#[derive(Clone, Default, Deserialize, JsonSchema, Serialize)]
#[serde(default)]
pub struct ShippingConfig {
    /// Makes EasyParcel available for admins to switch on.
    pub easyparcel: Option<EasyParcelConfig>,
    /// No longer used: methods are switched in the admin. Read only so startup
    /// can say so.
    #[serde(skip_serializing)]
    pub adapters: Option<Vec<String>>,
}

/// An app registered in EasyParcel's Developer Hub. Which EasyParcel account
/// (sandbox or live) it acts for is chosen when an admin connects it.
#[derive(Clone, Deserialize, JsonSchema, Serialize)]
pub struct EasyParcelConfig {
    /// The app's client id from EasyParcel's Developer Hub.
    pub client_id: String,
    /// The app's client secret. Keep it in an env var.
    pub client_secret: String,
    /// 32 random bytes, base64: encrypts the EasyParcel tokens kept in the
    /// database, so a database leak alone doesn't hand out wallet access.
    /// Generate one with `openssl rand -base64 32`.
    pub token_key: String,
    /// How long checkout waits for live prices before showing the other options without them.
    #[serde(default = "default_easyparcel_timeout")]
    pub quote_timeout_secs: u64,
    /// Overrides EasyParcel's address; only for tests.
    #[serde(default)]
    pub api_base: Option<String>,
}

fn default_easyparcel_timeout() -> u64 {
    5
}
