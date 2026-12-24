//! The `[setup]` section: first-time setup.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// First-time setup. Not `Debug`: it may hold the setup token.
#[derive(Clone, Default, Deserialize, JsonSchema, Serialize)]
#[serde(default)]
pub struct SetupConfig {
    /// Use this setup token instead of a generated one. Handy for automated
    /// deployments; otherwise leave unset and read the token from the logs.
    pub token: Option<String>,
}
