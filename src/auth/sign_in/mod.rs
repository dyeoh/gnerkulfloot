//! "Sign in with Google / Apple / GitHub": logging in through another account
//! the shopper or staff member already has.
//!
//! The flow, all through the browser:
//! 1. [`start`]: the storefront sends the browser to `/v1/auth/sign-in/{id}`,
//!    which remembers the attempt and redirects to the provider.
//! 2. [`finish`]: the provider sends the browser back to our callback. We check
//!    who they are with the provider, find or link the account, and redirect to
//!    the storefront with a one-time `code`.
//! 3. [`complete`]: the storefront trades the code for a normal session.
//!
//! The session token never travels in a URL, where browser history, logs and
//! `Referer` headers could leak it. `state` ties the callback to the attempt,
//! PKCE ties the provider's code to it, and `nonce` ties the ID token to it.

mod apple;
mod github;
mod oidc;

use std::{collections::BTreeMap, sync::Arc};

use anyhow::Context;
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::Url;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

pub use github::Github;
pub use oidc::Oidc;

use super::{AuthError, LoggedIn, Role, User, session, users, verify};
use crate::{
    config::{AuthConfig, Config, SignInConfig},
    error::AppError,
};

/// How long someone has to finish signing in at the provider.
const ATTEMPT_TTL_MINUTES: i64 = 10;
/// How long the storefront has to trade a code for a session.
const CODE_TTL_SECS: i64 = 120;

/// Who the provider says signed in.
#[derive(Clone, Debug)]
pub struct ExternalIdentity {
    /// The provider's stable id for the account. Emails can change; this can't.
    pub subject: String,
    pub email: Option<String>,
    /// Whether the provider has confirmed the person controls `email`.
    pub email_verified: bool,
}

/// What a provider needs to build the address we send the browser to.
pub struct AuthorizeRequest<'a> {
    pub redirect_uri: &'a str,
    pub state: &'a str,
    pub nonce: &'a str,
    pub code_challenge: &'a str,
}

/// One way of signing in. Implementations are named after the protocol or
/// vendor and chosen with `adapter` in config.
#[async_trait]
pub trait SignInAdapter: Send + Sync {
    /// Shown on the button, e.g. "Google".
    fn name(&self) -> &str;

    /// The provider's page to send the browser to.
    async fn authorize_url(&self, req: &AuthorizeRequest<'_>) -> Result<String, ProviderError>;

    /// Trades the code the provider sent back for the identity behind it.
    async fn identify(
        &self,
        redirect_uri: &str,
        code: &str,
        code_verifier: &str,
        nonce: &str,
    ) -> Result<ExternalIdentity, ProviderError>;
}

/// Something went wrong talking to a provider. Logged, never shown to users.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ProviderError(pub String);

impl From<reqwest::Error> for ProviderError {
    fn from(err: reqwest::Error) -> Self {
        ProviderError(err.to_string())
    }
}

impl From<jsonwebtoken::errors::Error> for ProviderError {
    fn from(err: jsonwebtoken::errors::Error) -> Self {
        ProviderError(format!("invalid ID token: {err}"))
    }
}

pub type SignInAdapters = BTreeMap<String, Arc<dyn SignInAdapter>>;

/// Builds the configured adapters.
///
/// # Errors
/// Fails on a bad provider id, a missing `server.public_url`, or an Apple key
/// that can't be read.
pub fn from_config(config: &Config) -> anyhow::Result<SignInAdapters> {
    let providers = &config.auth.sign_in_with;
    if !providers.is_empty() && config.server.public_url.is_none() {
        anyhow::bail!("auth.sign_in_with needs server.public_url, so providers know where to send people back");
    }
    providers
        .iter()
        .map(|(id, cfg)| {
            anyhow::ensure!(
                !id.is_empty()
                    && id
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_'),
                "auth.sign_in_with.{id}: ids may only use a-z, 0-9, - and _"
            );
            let adapter: Arc<dyn SignInAdapter> = match cfg {
                SignInConfig::Oidc(c) => Arc::new(Oidc::new(c)),
                SignInConfig::Apple(c) => Arc::new(apple::new(c).with_context(|| format!("auth.sign_in_with.{id}"))?),
                SignInConfig::Github(c) => Arc::new(Github::new(c)),
            };
            Ok((id.clone(), adapter))
        })
        .collect()
}

/// Why a sign-in didn't work. The storefront receives `code()` as `?error=`.
#[derive(Debug, thiserror::Error)]
pub enum SignInError {
    #[error("no such sign-in option")]
    UnknownProvider,
    #[error("return_to must be an address on one of the shop's own sites (server.cors_origins)")]
    BadReturnTo,
    #[error("this sign-in has expired or was already used, please start again")]
    ExpiredAttempt,
    #[error("this sign-in code has expired or was already used")]
    InvalidCode,
    #[error("sign-in was cancelled")]
    Cancelled,
    #[error("the provider hasn't confirmed this email address")]
    EmailNotVerified,
    #[error("there's no account for this email address")]
    NoAccount,
    #[error("customer accounts are turned off; checkout works without one")]
    CustomerAccountsDisabled,
    #[error(transparent)]
    Provider(#[from] ProviderError),
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

impl SignInError {
    /// Stable code for the storefront to branch on.
    pub fn code(&self) -> &'static str {
        match self {
            SignInError::UnknownProvider => "unknown_provider",
            SignInError::BadReturnTo => "bad_return_to",
            SignInError::ExpiredAttempt => "expired",
            SignInError::InvalidCode => "invalid_code",
            SignInError::Cancelled => "cancelled",
            SignInError::EmailNotVerified => "email_not_verified",
            SignInError::NoAccount => "no_account",
            SignInError::CustomerAccountsDisabled => "customer_accounts_disabled",
            SignInError::Provider(_) | SignInError::Auth(_) | SignInError::Database(_) => "failed",
        }
    }
}

impl From<SignInError> for AppError {
    fn from(err: SignInError) -> Self {
        match err {
            SignInError::UnknownProvider => AppError::NotFound,
            SignInError::BadReturnTo | SignInError::ExpiredAttempt => AppError::BadRequest(err.to_string()),
            SignInError::InvalidCode => AppError::Unauthorized,
            SignInError::CustomerAccountsDisabled => super::customer_accounts_disabled(),
            SignInError::Auth(e) => e.into(),
            SignInError::Database(e) => e.into(),
            other => AppError::Internal(anyhow::anyhow!(other.to_string())),
        }
    }
}

/// Where the provider sends the browser back to, for provider `id`.
pub fn callback_url(public_url: &str, id: &str) -> String {
    format!("{}/v1/auth/sign-in/{id}/callback", public_url.trim_end_matches('/'))
}

/// Checks `return_to` is on one of our own sites (`server.cors_origins`), so a
/// redirect flow can't be used to bounce people, and whatever one-time code
/// they carry, to someone else's. `None` when it isn't.
pub(crate) fn check_return_to(return_to: &str, allowed_origins: &[String]) -> Option<Url> {
    let url = Url::parse(return_to).ok()?;
    let origin = url.origin().ascii_serialization();
    let allowed = allowed_origins.iter().any(|o| {
        Url::parse(o)
            .map(|o| o.origin().ascii_serialization() == origin)
            .unwrap_or(false)
    });
    (allowed && url.origin().is_tuple()).then_some(url)
}

fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Step 1: remembers the attempt and returns the provider page to send the browser to.
pub async fn start(
    db: &PgPool,
    adapters: &SignInAdapters,
    config: &Config,
    provider: &str,
    return_to: &str,
) -> Result<String, SignInError> {
    let adapter = adapters.get(provider).ok_or(SignInError::UnknownProvider)?;
    let return_to = check_return_to(return_to, &config.server.cors_origins).ok_or(SignInError::BadReturnTo)?;
    let public_url = config
        .server
        .public_url
        .as_deref()
        .ok_or(SignInError::UnknownProvider)?;
    let (state, nonce, verifier) = (
        session::random_token(),
        session::random_token(),
        session::random_token(),
    );
    sqlx::query!(
        "INSERT INTO sign_in_attempts (state_hash, provider, code_verifier, nonce, return_to, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6)",
        session::hash_token(&state),
        provider,
        verifier,
        nonce,
        return_to.as_str(),
        OffsetDateTime::now_utc() + Duration::minutes(ATTEMPT_TTL_MINUTES),
    )
    .execute(db)
    .await?;
    Ok(adapter
        .authorize_url(&AuthorizeRequest {
            redirect_uri: &callback_url(public_url, provider),
            state: &state,
            nonce: &nonce,
            code_challenge: &pkce_challenge(&verifier),
        })
        .await?)
}

/// What the provider sends back to the callback.
#[derive(Debug, Default, serde::Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct CallbackParams {
    pub state: Option<String>,
    pub code: Option<String>,
    /// Set instead of `code` when the person cancelled or the provider refused.
    pub error: Option<String>,
}

/// Step 2: finishes the attempt. Returns where to send the browser: the
/// storefront's `return_to` with `?code=` on success or `?error=` on failure.
///
/// # Errors
/// Only when the attempt itself is unknown or expired, since then there's no
/// `return_to` to send the browser back to.
pub async fn finish(
    db: &PgPool,
    adapters: &SignInAdapters,
    config: &Config,
    provider: &str,
    params: CallbackParams,
) -> Result<String, SignInError> {
    let adapter = adapters.get(provider).ok_or(SignInError::UnknownProvider)?;
    let state = params.state.as_deref().ok_or(SignInError::ExpiredAttempt)?;
    // Deleting it makes each attempt single-use, even under concurrent callbacks.
    let attempt = sqlx::query!(
        "DELETE FROM sign_in_attempts WHERE state_hash = $1 AND provider = $2 AND expires_at > now()
         RETURNING code_verifier, nonce, return_to",
        session::hash_token(state),
        provider,
    )
    .fetch_optional(db)
    .await?
    .ok_or(SignInError::ExpiredAttempt)?;
    let mut return_to = Url::parse(&attempt.return_to).map_err(|_| SignInError::ExpiredAttempt)?;

    let outcome = async {
        if params.error.is_some() {
            return Err(SignInError::Cancelled);
        }
        let code = params.code.as_deref().ok_or(SignInError::Cancelled)?;
        let public_url = config
            .server
            .public_url
            .as_deref()
            .ok_or(SignInError::UnknownProvider)?;
        let identity = adapter
            .identify(
                &callback_url(public_url, provider),
                code,
                &attempt.code_verifier,
                &attempt.nonce,
            )
            .await?;
        let user = resolve_user(db, &config.auth, provider, &identity).await?;
        issue_code(db, user.id).await
    }
    .await;

    match outcome {
        Ok(code) => {
            return_to.query_pairs_mut().append_pair("code", &code);
        }
        Err(err) => {
            match &err {
                SignInError::Provider(_) | SignInError::Auth(_) | SignInError::Database(_) => {
                    tracing::error!(provider, error = %err, "sign-in failed");
                }
                _ => tracing::info!(provider, reason = err.code(), "sign-in refused"),
            }
            return_to.query_pairs_mut().append_pair("error", err.code());
        }
    }
    Ok(return_to.into())
}

/// Finds the account for an external identity, linking or creating it as needed:
/// a known identity → its account; a verified email that has an account → link
/// it; otherwise a new customer account, if customer accounts are on.
async fn resolve_user(
    db: &PgPool,
    cfg: &AuthConfig,
    provider: &str,
    identity: &ExternalIdentity,
) -> Result<User, SignInError> {
    let allowed = |user: User| {
        if user.role == Role::Customer && !cfg.customer_accounts {
            Err(SignInError::CustomerAccountsDisabled)
        } else {
            Ok(user)
        }
    };

    let linked = sqlx::query_as!(
        User,
        r#"SELECT u.id, u.email, u.role AS "role: Role", u.created_at
           FROM user_identities i JOIN users u ON u.id = i.user_id
           WHERE i.provider = $1 AND i.subject = $2"#,
        provider,
        identity.subject,
    )
    .fetch_optional(db)
    .await?;
    if let Some(user) = linked {
        return allowed(user);
    }

    // Linking by email is only safe when the provider vouches for the address:
    // otherwise anyone could add a victim's email to their own provider account.
    let email = match &identity.email {
        Some(email) if identity.email_verified => {
            users::normalize_email(email).map_err(|_| SignInError::EmailNotVerified)?
        }
        _ => return Err(SignInError::EmailNotVerified),
    };

    let mut tx = db.begin().await?;
    let existing = sqlx::query_as!(
        User,
        r#"SELECT id, email, role AS "role: Role", created_at FROM users WHERE email = $1"#,
        email
    )
    .fetch_optional(&mut *tx)
    .await?;
    let user = match existing {
        Some(user) => allowed(user)?,
        None if cfg.customer_accounts => users::create(&mut tx, &email, None, Role::Customer).await?,
        None => return Err(SignInError::NoAccount),
    };
    sqlx::query!(
        "INSERT INTO user_identities (provider, subject, user_id, email) VALUES ($1, $2, $3, $4)
         ON CONFLICT (provider, subject) DO NOTHING",
        provider,
        identity.subject,
        user.id,
        email,
    )
    .execute(&mut *tx)
    .await?;
    // The provider vouched for this address, which is the account's: that's
    // as good as a confirmation link.
    verify::mark_verified(&mut tx, user.id).await?;
    tx.commit().await?;
    tracing::info!(provider, user_id = %user.id, "linked sign-in to account");
    Ok(user)
}

async fn issue_code(db: &PgPool, user_id: Uuid) -> Result<String, SignInError> {
    let code = session::random_token();
    sqlx::query!(
        "INSERT INTO sign_in_codes (code_hash, user_id, expires_at) VALUES ($1, $2, $3)",
        session::hash_token(&code),
        user_id,
        OffsetDateTime::now_utc() + Duration::seconds(CODE_TTL_SECS),
    )
    .execute(db)
    .await?;
    Ok(code)
}

/// Step 3: trades a one-time code for a session.
pub async fn complete(db: &PgPool, cfg: &AuthConfig, code: &str) -> Result<LoggedIn, SignInError> {
    let mut tx = db.begin().await?;
    let user = sqlx::query_as!(
        User,
        r#"WITH used AS (
               DELETE FROM sign_in_codes WHERE code_hash = $1 AND expires_at > now() RETURNING user_id
           )
           SELECT u.id, u.email, u.role AS "role: Role", u.created_at
           FROM used JOIN users u ON u.id = used.user_id"#,
        session::hash_token(code),
    )
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(SignInError::InvalidCode)?;
    if user.role == Role::Customer && !cfg.customer_accounts {
        return Err(SignInError::CustomerAccountsDisabled);
    }
    let session = session::create(&mut tx, user.id, cfg.session_ttl_hours).await?;
    verify::claim_guest_orders(&mut tx, user.id).await?;
    tx.commit().await?;
    Ok(LoggedIn { user, session })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn return_to_must_be_one_of_our_origins() {
        let ours = vec!["https://shop.example".to_owned(), "http://localhost:4321/".to_owned()];
        for ok in [
            "https://shop.example/account?x=1",
            "https://shop.example:443/",
            "http://localhost:4321/signed-in",
        ] {
            assert!(check_return_to(ok, &ours).is_some(), "{ok} should be allowed");
        }
        for bad in [
            "https://evil.example/",
            "https://shop.example.evil.example/",
            "http://shop.example/",
            "http://localhost:4322/",
            "/relative",
            "javascript:alert(1)",
        ] {
            assert!(check_return_to(bad, &ours).is_none(), "{bad} should be refused");
        }
    }

    #[test]
    fn pkce_challenge_matches_rfc_7636_example() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }
}
