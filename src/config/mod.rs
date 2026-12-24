//! Typed configuration, loaded from an optional TOML file and overridden by
//! `GNK__SECTION__KEY` environment variables. Adapter sections select their
//! implementation with an `adapter` key; those sections are added as each
//! adapter lands.
//!
//! Each section of the file (`[server]`, `[auth]`, …) is a type in its own
//! submodule; they're all re-exported here, so code names them
//! `config::ServerConfig` and so on.

use std::path::Path;

use figment::{
    Figment,
    providers::{Env, Format, Serialized, Toml},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

mod auth;
mod checkout;
mod database;
mod mail;
mod payments;
mod rate_limit;
mod server;
mod setup;
mod shipping;
mod shop;
mod storage;
mod tax;

pub use auth::{AppleConfig, AuthConfig, GithubConfig, OidcConfig, SignInConfig};
pub use checkout::CheckoutConfig;
pub use database::DatabaseConfig;
pub use mail::{MailConfig, MailTransportConfig, SmtpSecurity};
pub use payments::{HitpayConfig, PaymentsConfig};
pub use rate_limit::{Quota, RateLimitConfig};
pub use server::{LogFormat, ServerConfig};
pub use setup::SetupConfig;
pub use shipping::{EasyParcelConfig, ShippingConfig};
pub use shop::ShopConfig;
pub use storage::StorageConfig;
pub use tax::TaxConfig;

/// Root configuration for one gnerkulfloot instance.
///
/// Build one with [`Config::load`]. Every section but `[database]` may be left
/// out, and then takes its defaults; `database.url` has no default.
#[derive(Clone, Deserialize, JsonSchema, Serialize)]
pub struct Config {
    /// `[server]`: listening address, limits, CORS and proxies.
    #[serde(default)]
    pub server: ServerConfig,
    /// `[database]`: required, for `database.url`.
    pub database: DatabaseConfig,
    /// `[shop]`: the shop's name and default currency.
    #[serde(default)]
    pub shop: ShopConfig,
    /// `[auth]`: passwords, sessions, customer accounts and "Sign in with …".
    #[serde(default)]
    pub auth: AuthConfig,
    /// `[setup]`: first-time setup.
    #[serde(default)]
    pub setup: SetupConfig,
    /// `[rate_limit]`: request budgets per client.
    #[serde(default)]
    pub rate_limit: RateLimitConfig,
    /// `[storage]`: where product images go. Local disk unless set.
    #[serde(default)]
    pub storage: StorageConfig,
    /// `[checkout]`: order limits and how long unpaid orders hold stock.
    #[serde(default)]
    pub checkout: CheckoutConfig,
    /// `[tax]`: the fallback when no tax rule matches.
    #[serde(default)]
    pub tax: TaxConfig,
    /// `[shipping]`: carrier integrations the admin can switch on.
    #[serde(default)]
    pub shipping: ShippingConfig,
    /// `[payments]`: the online payment adapter, if any.
    #[serde(default)]
    pub payments: PaymentsConfig,
    /// `[mail]`: how emails are sent.
    #[serde(default)]
    pub mail: MailConfig,
}

impl Config {
    /// The config's JSON Schema: every section and key, its type, and its
    /// default. Made from the types, so it describes this build, not a
    /// deployment, and holds no secrets (no secret has a default).
    /// `api/config.json` is this, and the semver gate compares it between
    /// versions.
    ///
    /// ```
    /// let schema = gnerkulfloot::config::Config::schema();
    /// assert_eq!(schema["required"], serde_json::json!(["database"]));
    /// ```
    #[must_use]
    pub fn schema() -> serde_json::Value {
        schemars::schema_for!(Config).to_value()
    }

    /// Loads defaults, then the TOML file at `path` if it exists, then `GNK__*` env vars.
    ///
    /// # Errors
    /// Fails when a value has the wrong type or a required key (such as
    /// `database.url`) is missing from every source.
    pub fn load(path: &Path) -> Result<Self, Box<figment::Error>> {
        Figment::from(Serialized::default("server", ServerConfig::default()))
            // Lets a deployment set a single storage key (e.g. GNK__STORAGE__PATH)
            // without also having to say `adapter = "local"`.
            .merge(Serialized::default("storage.adapter", "local"))
            .merge(Toml::file(path))
            .merge(Env::prefixed("GNK__").split("__"))
            .extract()
            .map_err(Box::new)
    }
}

#[cfg(test)]
mod tests {
    use iso_currency::Currency;

    use super::*;

    #[test]
    #[expect(
        clippy::result_large_err,
        reason = "figment::Jail's closure signature is fixed by the crate"
    )]
    fn env_overrides_nested_keys() {
        figment::Jail::expect_with(|jail| {
            jail.set_env("GNK__DATABASE__URL", "postgres://x");
            jail.set_env("GNK__SERVER__BIND", "127.0.0.1:9000");
            jail.set_env("GNK__SHOP__DEFAULT_CURRENCY", "MYR");
            let cfg = Config::load(Path::new("missing.toml")).unwrap();
            assert_eq!(cfg.database.url, "postgres://x");
            assert_eq!(cfg.server.bind.port(), 9000);
            assert_eq!(cfg.shop.default_currency, Currency::MYR);
            Ok(())
        });
    }

    #[test]
    #[expect(
        clippy::result_large_err,
        reason = "figment::Jail's closure signature is fixed by the crate"
    )]
    fn storage_adapter_defaults_to_local_when_only_some_keys_are_set() {
        figment::Jail::expect_with(|jail| {
            jail.set_env("GNK__DATABASE__URL", "postgres://x");
            jail.set_env("GNK__STORAGE__PATH", "/data/media");
            let cfg = Config::load(Path::new("missing.toml")).unwrap();
            assert!(matches!(cfg.storage, StorageConfig::Local { ref path, .. } if path == Path::new("/data/media")));
            Ok(())
        });
    }

    #[test]
    #[expect(
        clippy::result_large_err,
        reason = "figment::Jail's closure signature is fixed by the crate"
    )]
    fn sign_in_providers_can_come_from_env() {
        figment::Jail::expect_with(|jail| {
            jail.set_env("GNK__DATABASE__URL", "postgres://x");
            jail.set_env("GNK__AUTH__CUSTOMER_ACCOUNTS", "true");
            for (k, v) in [
                ("ADAPTER", "oidc"),
                ("NAME", "Google"),
                ("ISSUER", "https://accounts.google.com"),
                ("CLIENT_ID", "id"),
                ("CLIENT_SECRET", "secret"),
            ] {
                jail.set_env(format!("GNK__AUTH__SIGN_IN_WITH__GOOGLE__{k}"), v);
            }
            let cfg = Config::load(Path::new("missing.toml")).unwrap();
            assert!(cfg.auth.customer_accounts);
            assert!(matches!(
                cfg.auth.sign_in_with.get("google"),
                Some(SignInConfig::Oidc(c)) if c.issuer == "https://accounts.google.com"
            ));
            assert_eq!(cfg.auth.session_ttl_hours, 720, "other auth defaults survive");
            Ok(())
        });
    }

    #[test]
    fn example_config_parses() {
        let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("gnerkulfloot.example.toml");
        let cfg = Config::load(&example).unwrap();
        assert!(!cfg.auth.customer_accounts);
        assert!(cfg.auth.sign_in_with.is_empty());
    }

    #[test]
    #[expect(
        clippy::result_large_err,
        reason = "figment::Jail's closure signature is fixed by the crate"
    )]
    fn storage_can_switch_to_s3_from_env() {
        figment::Jail::expect_with(|jail| {
            jail.set_env("GNK__DATABASE__URL", "postgres://x");
            jail.set_env("GNK__STORAGE__PATH", "/data/media"); // left over from the image; ignored
            for (k, v) in [
                ("ADAPTER", "s3"),
                ("BUCKET", "media"),
                ("REGION", "auto"),
                ("ACCESS_KEY_ID", "k"),
                ("SECRET_ACCESS_KEY", "s"),
                ("PUBLIC_BASE_URL", "https://cdn.example.com"),
            ] {
                jail.set_env(format!("GNK__STORAGE__{k}"), v);
            }
            let cfg = Config::load(Path::new("missing.toml")).unwrap();
            assert!(matches!(cfg.storage, StorageConfig::S3 { ref bucket, .. } if bucket == "media"));
            Ok(())
        });
    }
}
