//! The `[auth]` section: passwords, sessions, customer accounts, and the
//! "Sign in with …" providers under `[auth.sign_in_with.<id>]`.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Login and session behaviour. Not `Debug`: `sign_in_with` holds client secrets.
#[derive(Clone, Deserialize, JsonSchema, Serialize)]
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
#[derive(Clone, Deserialize, JsonSchema, Serialize)]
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
#[derive(Clone, Deserialize, JsonSchema, Serialize)]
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
#[derive(Clone, Deserialize, JsonSchema, Serialize)]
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
#[derive(Clone, Deserialize, JsonSchema, Serialize)]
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
