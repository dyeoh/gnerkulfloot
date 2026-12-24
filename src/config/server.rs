//! The `[server]` section: where the HTTP server listens, its limits, CORS,
//! trusted proxies and log format.

use std::net::SocketAddr;

use ipnet::IpNet;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// HTTP server behaviour.
#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
#[serde(default)]
pub struct ServerConfig {
    /// Address and port to listen on. Default `0.0.0.0:8080`.
    pub bind: SocketAddr,
    /// `text` (default) or `json`. See [`LogFormat`].
    pub log_format: LogFormat,
    /// Requests running longer than this are cut off with 408.
    pub request_timeout_secs: u64,
    /// Upper bound on any request body, and the limit for image uploads, the
    /// largest legitimate bodies.
    pub body_limit_bytes: usize,
    /// The limit for every other body (JSON). Much smaller, so floods of big
    /// bodies cost little to turn away.
    pub json_body_limit_bytes: usize,
    /// Browser origins allowed to call the API (your storefront). Empty means no CORS.
    pub cors_origins: Vec<String>,
    /// Run pending migrations on startup. Safe with many instances: sqlx takes an advisory lock.
    pub migrate_on_start: bool,
    /// Proxies/load balancers whose `X-Forwarded-For` header we believe, as CIDRs
    /// (e.g. `10.0.0.0/8`). Anyone else could forge the header to dodge rate limits.
    #[schemars(with = "Vec<String>")]
    pub trusted_proxies: Vec<IpNet>,
    /// Serve the OpenAPI spec at `/openapi.json` and a browsable reference at `/docs`.
    pub api_docs: bool,
    /// Where browsers reach this API, e.g. `https://api.example.com`. Needed for
    /// sign-in with Google/Apple/GitHub: providers send people back to it.
    pub public_url: Option<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([0, 0, 0, 0], 8080)),
            log_format: LogFormat::Text,
            request_timeout_secs: 30,
            body_limit_bytes: 10 * 1024 * 1024,
            json_body_limit_bytes: 64 * 1024,
            cors_origins: Vec::new(),
            migrate_on_start: true,
            trusted_proxies: Vec::new(),
            api_docs: true,
            public_url: None,
        }
    }
}

/// How log lines are written (`server.log_format`).
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LogFormat {
    /// Human-readable, for local development.
    Text,
    /// One JSON object per line, for log shippers in production.
    Json,
}
