//! The `[database]` section: the Postgres connection. The only section with
//! a required key (`url`).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Postgres connection settings. Deliberately not `Debug`: the URL holds a password.
#[derive(Clone, Deserialize, JsonSchema, Serialize)]
pub struct DatabaseConfig {
    /// `postgres://user:password@host:5432/dbname`. Required; usually set
    /// as `GNK__DATABASE__URL` so the password stays out of the file.
    pub url: String,
    /// Most connections this instance opens at once. Default 20. Multiply by
    /// the number of instances to stay under Postgres's `max_connections`.
    #[serde(default = "default_max_connections")]
    pub max_connections: u32,
}

fn default_max_connections() -> u32 {
    20
}
