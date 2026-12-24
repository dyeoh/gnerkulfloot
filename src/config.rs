//! Typed configuration, loaded from an optional TOML file and overridden by
//! `GNK__SECTION__KEY` environment variables. Adapter sections select their
//! implementation with an `adapter` key; those sections are added as each
//! adapter lands.

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::{Path, PathBuf},
};

use figment::{
    Figment,
    providers::{Env, Format, Serialized, Toml},
};
use ipnet::IpNet;
use iso_currency::Currency;
use serde::{Deserialize, Serialize};

/// Root configuration for one gnerkulfloot instance.
///
/// Build one with [`Config::load`]. Every section but `[database]` may be left
/// out, and then takes its defaults; `database.url` has no default.
#[derive(Clone, Deserialize, Serialize)]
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

/// HTTP server behaviour.
#[derive(Clone, Debug, Deserialize, Serialize)]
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
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LogFormat {
    /// Human-readable, for local development.
    Text,
    /// One JSON object per line, for log shippers in production.
    Json,
}

/// Postgres connection settings. Deliberately not `Debug`: the URL holds a password.
#[derive(Clone, Deserialize, Serialize)]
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

/// Shop-wide defaults.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct ShopConfig {
    /// Shown in email subjects and bodies. Default `"gnerkulfloot"`.
    pub name: String,
    /// Currency used when a request doesn't ask for one. Any ISO 4217 code.
    /// Default `USD`.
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

/// Login and session behaviour. Not `Debug`: `sign_in_with` holds client secrets.
#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct AuthConfig {
    /// How long a login stays valid.
    /// Default 720 (30 days).
    pub session_ttl_hours: i64,
    /// Fewest characters a new password may have. Default 10. Length is the
    /// only rule; there are no composition rules.
    pub min_password_length: usize,
    /// Consecutive wrong passwords before an account is locked for a while.
    /// Default 5.
    pub max_failed_logins: i32,
    /// How long a locked account stays locked. Default 15.
    pub lockout_minutes: i64,
    /// Let shoppers register and log in. Off means guest checkout only; staff
    /// and admin logins work either way.
    pub customer_accounts: bool,
    /// The storefront page that confirms an email address; `{token}` is
    /// replaced. Without it, password accounts can't confirm their email and so
    /// never see the guest orders placed with it.
    pub verify_email_url: Option<String>,
    /// How long a confirmation link works. At least 1.
    pub verify_email_ttl_hours: i64,
    /// "Sign in with …" options, keyed by an id of your choosing (`google`),
    /// which appears in URLs. Leave empty to switch the feature off.
    pub sign_in_with: BTreeMap<String, SignInConfig>,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            session_ttl_hours: 24 * 30,
            min_password_length: 10,
            max_failed_logins: 5,
            lockout_minutes: 15,
            customer_accounts: false,
            verify_email_url: None,
            verify_email_ttl_hours: 24,
            sign_in_with: BTreeMap::new(),
        }
    }
}

/// One "Sign in with …" option, picked with `adapter`. Not `Debug`: holds secrets.
#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "adapter", rename_all = "snake_case")]
pub enum SignInConfig {
    /// Any OpenID Connect provider: Google, Microsoft, Keycloak, Auth0…
    Oidc(OidcConfig),
    /// Sign in with Apple. OpenID Connect, but with a client secret signed by
    /// your own key instead of a fixed one.
    Apple(AppleConfig),
    /// GitHub, which speaks plain OAuth 2 rather than OpenID Connect.
    Github(GithubConfig),
}

/// `adapter = "oidc"` under `[auth.sign_in_with.<id>]`: any OpenID Connect
/// provider. Register `<public_url>/v1/auth/sign-in/<id>/callback` as the
/// redirect URI with the provider.
#[derive(Clone, Deserialize, Serialize)]
pub struct OidcConfig {
    /// Shown on the button, e.g. "Google".
    pub name: String,
    /// e.g. `https://accounts.google.com`. Endpoints and keys are discovered from it.
    pub issuer: String,
    /// The client (application) id the provider issued.
    pub client_id: String,
    /// The client secret the provider issued. Keep it in an env var.
    pub client_secret: String,
}

/// `adapter = "apple"` under `[auth.sign_in_with.<id>]`. The client secret
/// is signed with `private_key` for each sign-in, so there's none to copy.
#[derive(Clone, Deserialize, Serialize)]
pub struct AppleConfig {
    /// Shown on the button. Default `"Apple"`.
    #[serde(default = "default_apple_name")]
    pub name: String,
    /// The Services ID (e.g. `com.example.shop.web`), not the App ID.
    pub client_id: String,
    /// Your Apple developer Team ID.
    pub team_id: String,
    /// The ID of the "Sign in with Apple" key.
    pub key_id: String,
    /// That key's `.p8` file contents (`-----BEGIN PRIVATE KEY-----…`).
    pub private_key: String,
    /// Overrides Apple's issuer address; only for tests.
    #[serde(default)]
    pub issuer: Option<String>,
}

fn default_apple_name() -> String {
    "Apple".into()
}

/// `adapter = "github"` under `[auth.sign_in_with.<id>]`: a GitHub OAuth app,
/// with `<public_url>/v1/auth/sign-in/<id>/callback` as its callback URL.
#[derive(Clone, Deserialize, Serialize)]
pub struct GithubConfig {
    /// Shown on the button. Default `"GitHub"`.
    #[serde(default = "default_github_name")]
    pub name: String,
    /// The OAuth app's client id.
    pub client_id: String,
    /// The OAuth app's client secret. Keep it in an env var.
    pub client_secret: String,
    /// Override GitHub's addresses; only for tests.
    #[serde(default)]
    pub web_base: Option<String>,
    /// Overrides GitHub's API address; only for tests.
    #[serde(default)]
    pub api_base: Option<String>,
}

fn default_github_name() -> String {
    "GitHub".into()
}

/// First-time setup. Not `Debug`: it may hold the setup token.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct SetupConfig {
    /// Use this setup token instead of a generated one. Handy for automated
    /// deployments; otherwise leave unset and read the token from the logs.
    pub token: Option<String>,
}

/// Request rate limits per client IP. Each tier allows `burst` requests at once,
/// refilling at `per_minute`.
#[derive(Clone, Debug, Deserialize, Serialize)]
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
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Quota {
    /// Sustained rate: requests a client earns back per minute.
    pub per_minute: u32,
    /// Requests a fresh client may make at once before the rate applies.
    pub burst: u32,
}

/// Where uploaded images are stored, picked with `adapter`. Not `Debug`: holds keys.
#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "adapter", rename_all = "snake_case")]
pub enum StorageConfig {
    /// A directory on this server, served by the app at `/media`. Fine for one
    /// instance; with several, use `s3` so every instance sees every image.
    Local {
        /// Directory the images are written to. Default `media`, relative to
        /// the working directory. Must be writable, and kept across restarts.
        #[serde(default = "default_media_path")]
        path: PathBuf,
        /// Where browsers fetch files from. Make it absolute (`https://api.example.com/media`)
        /// when the storefront runs on another domain.
        #[serde(default = "default_media_url")]
        public_base_url: String,
    },
    /// Any S3-compatible bucket: AWS S3, Cloudflare R2, DigitalOcean Spaces, MinIO.
    S3 {
        /// The bucket's name.
        bucket: String,
        /// `auto` for R2; the datacenter (e.g. `sgp1`) for DO Spaces.
        region: String,
        /// Leave unset for AWS. R2: `https://<account>.r2.cloudflarestorage.com`.
        /// Spaces: `https://<region>.digitaloceanspaces.com`.
        endpoint: Option<String>,
        /// Access key with read and write rights on the bucket.
        access_key_id: String,
        /// The access key's secret. Keep it in an env var.
        secret_access_key: String,
        /// Public URL of the bucket or its CDN; image URLs are built from it.
        public_base_url: String,
        /// Needed for MinIO over plain http in development.
        #[serde(default)]
        allow_http: bool,
    },
}

fn default_media_path() -> PathBuf {
    PathBuf::from("media")
}

fn default_media_url() -> String {
    "/media".into()
}

impl Default for StorageConfig {
    fn default() -> Self {
        StorageConfig::Local {
            path: default_media_path(),
            public_base_url: default_media_url(),
        }
    }
}

/// Checkout and order behaviour.
#[derive(Clone, Debug, Deserialize, Serialize)]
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

/// Tax fallback when no tax rule matches the destination.
#[derive(Clone, Debug, Deserialize, Serialize)]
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

/// What the server can ship with. Which methods checkout actually offers is
/// a shipping setting admins switch (`/v1/admin/shipping/settings`).
/// Not `Debug`: `easyparcel` holds secrets.
#[derive(Clone, Default, Deserialize, Serialize)]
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
#[derive(Clone, Deserialize, Serialize)]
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

/// How shoppers pay online, picked with `adapter`. Not `Debug`: holds secrets.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(tag = "adapter", rename_all = "snake_case")]
pub enum PaymentsConfig {
    /// No online payments: orders wait until staff mark them paid (cash, bank
    /// transfer…).
    #[default]
    None,
    /// HitPay hosted checkout: DuitNow QR, Touch 'n Go, cards and more,
    /// confirmed automatically by signed webhook.
    Hitpay(HitpayConfig),
}

/// `[payments] adapter = "hitpay"`: HitPay's keys and options.
#[derive(Clone, Deserialize, Serialize)]
pub struct HitpayConfig {
    /// From the HitPay dashboard: Settings → API Keys.
    pub api_key: String,
    /// The salt of the webhook endpoint registered under Developers → Webhooks
    /// (not the API key's salt).
    pub webhook_salt: String,
    /// Required, no default: forgetting to switch it in either direction
    /// either takes fake payments in production or real money in testing.
    pub sandbox: bool,
    /// Limit the methods offered, e.g. `["duitnow", "touch_n_go", "card"]`.
    /// Empty offers everything enabled in the HitPay dashboard.
    #[serde(default)]
    pub payment_methods: Vec<String>,
    /// Where HitPay sends the shopper after paying. `{order_id}` is replaced.
    /// Only for the shopper's convenience: orders are marked paid by webhook.
    pub return_url: Option<String>,
    /// Overrides the API address; only for tests.
    #[serde(default)]
    pub api_base: Option<String>,
}

/// Outgoing email.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct MailConfig {
    /// Order and account emails. (Marketing gets its own transport later, so
    /// bulk mail can't hurt the reputation of the address orders come from.)
    pub transactional: MailTransportConfig,
}

/// How one kind of email is sent, picked with `adapter`. Not `Debug`: holds a password.
#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "adapter", rename_all = "snake_case")]
pub enum MailTransportConfig {
    /// Writes emails to the log instead of sending them. For development.
    Log {
        /// The sender written in the log. Default `"Shop <shop@localhost>"`.
        #[serde(default = "default_from")]
        from: String,
    },
    /// Any SMTP server: Google Workspace, Amazon SES, Mailgun, Brevo, your own…
    Smtp {
        /// The SMTP server's hostname, e.g. `smtp.gmail.com`.
        host: String,
        /// Default 587. Use 465 with `security = "tls"`.
        #[serde(default = "default_smtp_port")]
        port: u16,
        /// Login name. Without both `username` and `password`, mail is sent
        /// without logging in.
        username: Option<String>,
        /// Login password. Keep it in an env var.
        password: Option<String>,
        /// `starttls` (default), `tls` or `none`. See [`SmtpSecurity`].
        #[serde(default)]
        security: SmtpSecurity,
        /// e.g. `"Kuih Shop <orders@example.com>"`.
        from: String,
        /// Where replies go, if not to `from`.
        reply_to: Option<String>,
        /// How long one email may take to send, connecting included, before
        /// it counts as failed and is retried.
        #[serde(default = "default_smtp_timeout_secs")]
        timeout_secs: u64,
    },
}

/// How the SMTP connection is encrypted (`security`).
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SmtpSecurity {
    /// Plain connection upgraded to TLS (port 587). What most providers expect.
    #[default]
    Starttls,
    /// TLS from the first byte (port 465).
    Tls,
    /// No encryption. Only for a local test server such as Mailpit.
    None,
}

fn default_from() -> String {
    "Shop <shop@localhost>".into()
}

fn default_smtp_port() -> u16 {
    587
}

fn default_smtp_timeout_secs() -> u64 {
    30
}

impl Default for MailTransportConfig {
    fn default() -> Self {
        MailTransportConfig::Log { from: default_from() }
    }
}

impl Config {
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
