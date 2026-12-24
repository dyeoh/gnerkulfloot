//! The `oidc` adapter: any OpenID Connect provider (Google, Microsoft,
//! Keycloak…), configured from its issuer's discovery document.
//!
//! The provider's endpoints and signing keys are fetched on first use and
//! cached, so a provider being down never stops the shop from starting. Keys
//! are fetched again when a token names one we haven't seen (providers rotate
//! them), at most once a minute.

use std::{
    sync::{Arc, PoisonError, RwLock},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Validation, jwk::JwkSet};
use reqwest::Url;
use serde::{Deserialize, Deserializer};

use super::{AuthorizeRequest, ExternalIdentity, ProviderError, SignInAdapter};
use crate::config::OidcConfig;

const JWKS_REFRESH_INTERVAL: Duration = Duration::from_secs(60);

/// Asymmetric algorithms only: a token signed with a shared secret (`HS256`)
/// could have been made by anyone who knows our client secret.
const ALLOWED_ALGORITHMS: &[Algorithm] = &[
    Algorithm::RS256,
    Algorithm::RS384,
    Algorithm::RS512,
    Algorithm::PS256,
    Algorithm::PS384,
    Algorithm::PS512,
    Algorithm::ES256,
    Algorithm::ES384,
    Algorithm::EdDSA,
];

/// How we prove to the provider that we're the registered client.
pub(super) enum ClientSecret {
    Fixed(String),
    /// A short-lived JWT signed with our key, made fresh for each request (Apple).
    Signed(Box<dyn Fn() -> Result<String, ProviderError> + Send + Sync>),
}

/// Any OpenID Connect provider (Google, Microsoft, Keycloak…), and Apple
/// with a signed client secret. Endpoints and signing keys are discovered
/// from the issuer on first use and cached, so a provider that's down at
/// startup doesn't stop the server.
pub struct Oidc {
    name: String,
    issuer: String,
    client_id: String,
    client_secret: ClientSecret,
    /// Added to the authorize URL, e.g. Apple's `response_mode=form_post`.
    extra_params: Vec<(&'static str, &'static str)>,
    /// Apple doesn't support PKCE; `state` and `nonce` still protect the flow.
    pkce: bool,
    http: reqwest::Client,
    discovery: RwLock<Option<Arc<Discovery>>>,
    keys: RwLock<Option<(Arc<JwkSet>, Instant)>>,
}

#[derive(Deserialize)]
struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
}

#[derive(Deserialize)]
struct TokenResponse {
    id_token: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct IdClaims {
    sub: String,
    email: Option<String>,
    #[serde(default, deserialize_with = "bool_or_string")]
    email_verified: bool,
    nonce: Option<String>,
}

/// Apple sends `email_verified` as the string `"true"`; everyone else as a bool.
fn bool_or_string<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Flag {
        Bool(bool),
        Text(String),
    }
    Ok(match Option::<Flag>::deserialize(d)? {
        Some(Flag::Bool(b)) => b,
        Some(Flag::Text(s)) => s == "true",
        None => false,
    })
}

impl Oidc {
    /// Sets up the adapter from its `auth.sign_in_with` entry.
    ///
    /// # Errors
    /// If the HTTP client can't be built (no usable TLS backend).
    pub fn new(cfg: &OidcConfig) -> Result<Self, reqwest::Error> {
        Self::build(
            &cfg.name,
            &cfg.issuer,
            &cfg.client_id,
            ClientSecret::Fixed(cfg.client_secret.clone()),
        )
    }

    pub(super) fn build(
        name: &str,
        issuer: &str,
        client_id: &str,
        client_secret: ClientSecret,
    ) -> Result<Self, reqwest::Error> {
        Ok(Self {
            name: name.to_owned(),
            issuer: issuer.trim_end_matches('/').to_owned(),
            client_id: client_id.to_owned(),
            client_secret,
            extra_params: Vec::new(),
            pkce: true,
            http: http_client()?,
            discovery: RwLock::new(None),
            keys: RwLock::new(None),
        })
    }

    pub(super) fn with_params(mut self, params: &[(&'static str, &'static str)], pkce: bool) -> Self {
        self.extra_params = params.to_vec();
        self.pkce = pkce;
        self
    }

    async fn discovery(&self) -> Result<Arc<Discovery>, ProviderError> {
        if let Some(d) = self.discovery.read().unwrap_or_else(PoisonError::into_inner).clone() {
            return Ok(d);
        }
        let url = format!("{}/.well-known/openid-configuration", self.issuer);
        let doc: Discovery = self.http.get(&url).send().await?.error_for_status()?.json().await?;
        // Required by the spec, and stops a tampered document pointing us elsewhere.
        if doc.issuer.trim_end_matches('/') != self.issuer {
            return Err(ProviderError(format!(
                "discovery document at {url} is for issuer {}",
                doc.issuer
            )));
        }
        let doc = Arc::new(doc);
        *self.discovery.write().unwrap_or_else(PoisonError::into_inner) = Some(doc.clone());
        Ok(doc)
    }

    /// The signing key `kid`, fetching the provider's keys again if it's new to us.
    async fn key(&self, jwks_uri: &str, kid: Option<&str>) -> Result<DecodingKey, ProviderError> {
        let find = |set: &JwkSet| match kid {
            Some(kid) => set.find(kid).cloned(),
            None if set.keys.len() == 1 => set.keys.first().cloned(),
            None => None,
        };
        let cached = self.keys.read().unwrap_or_else(PoisonError::into_inner).clone();
        if let Some((set, _)) = &cached
            && let Some(jwk) = find(set)
        {
            return Ok(DecodingKey::from_jwk(&jwk)?);
        }
        if let Some((_, fetched)) = &cached
            && fetched.elapsed() < JWKS_REFRESH_INTERVAL
        {
            return Err(ProviderError("ID token signed with an unknown key".into()));
        }
        let set: Arc<JwkSet> = Arc::new(self.http.get(jwks_uri).send().await?.error_for_status()?.json().await?);
        *self.keys.write().unwrap_or_else(PoisonError::into_inner) = Some((set.clone(), Instant::now()));
        let jwk = find(&set).ok_or_else(|| ProviderError("ID token signed with an unknown key".into()))?;
        Ok(DecodingKey::from_jwk(&jwk)?)
    }

    fn secret(&self) -> Result<String, ProviderError> {
        match &self.client_secret {
            ClientSecret::Fixed(s) => Ok(s.clone()),
            ClientSecret::Signed(make) => make(),
        }
    }

    async fn verify(&self, discovery: &Discovery, id_token: &str, nonce: &str) -> Result<IdClaims, ProviderError> {
        let header = jsonwebtoken::decode_header(id_token)?;
        if !ALLOWED_ALGORITHMS.contains(&header.alg) {
            return Err(ProviderError(format!("ID token uses {:?}", header.alg)));
        }
        let key = self.key(&discovery.jwks_uri, header.kid.as_deref()).await?;
        let mut validation = Validation::new(header.alg);
        validation.set_audience(&[&self.client_id]);
        // Google's tokens may name the issuer without its scheme.
        let bare = discovery.issuer.trim_start_matches("https://");
        validation.set_issuer(&[discovery.issuer.as_str(), bare]);
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        let claims = jsonwebtoken::decode::<IdClaims>(id_token, &key, &validation)?.claims;
        if claims.nonce.as_deref() != Some(nonce) {
            return Err(ProviderError("ID token nonce doesn't match this sign-in".into()));
        }
        Ok(claims)
    }
}

pub(super) fn http_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent("gnerkulfloot")
        .build()
}

/// A PKCS#8 EC private key, as Apple's `.p8` files are. Accepts `\n` escapes,
/// for keys pasted into a single-line environment variable.
pub(super) fn ec_key(pem: &str) -> Result<EncodingKey, jsonwebtoken::errors::Error> {
    EncodingKey::from_ec_pem(pem.replace("\\n", "\n").as_bytes())
}

#[async_trait]
impl SignInAdapter for Oidc {
    fn name(&self) -> &str {
        &self.name
    }

    async fn authorize_url(&self, req: &AuthorizeRequest<'_>) -> Result<String, ProviderError> {
        let discovery = self.discovery().await?;
        let mut params = vec![
            ("response_type", "code"),
            ("client_id", self.client_id.as_str()),
            ("redirect_uri", req.redirect_uri),
            ("scope", "openid email"),
            ("state", req.state),
            ("nonce", req.nonce),
        ];
        if self.pkce {
            params.extend([
                ("code_challenge", req.code_challenge),
                ("code_challenge_method", "S256"),
            ]);
        }
        params.extend(self.extra_params.iter().copied());
        let url = Url::parse_with_params(&discovery.authorization_endpoint, &params)
            .map_err(|e| ProviderError(format!("bad authorization_endpoint: {e}")))?;
        Ok(url.into())
    }

    async fn identify(
        &self,
        redirect_uri: &str,
        code: &str,
        code_verifier: &str,
        nonce: &str,
    ) -> Result<ExternalIdentity, ProviderError> {
        let discovery = self.discovery().await?;
        let secret = self.secret()?;
        let mut form = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("client_id", self.client_id.as_str()),
            ("client_secret", secret.as_str()),
        ];
        if self.pkce {
            form.push(("code_verifier", code_verifier));
        }
        let res = self.http.post(&discovery.token_endpoint).form(&form).send().await?;
        let status = res.status();
        let body: TokenResponse = res.json().await?;
        let id_token = match (body.id_token, body.error) {
            (Some(token), None) if status.is_success() => token,
            (_, error) => {
                return Err(ProviderError(format!(
                    "token endpoint answered {status}: {}",
                    error.unwrap_or_default()
                )));
            }
        };
        let claims = self.verify(&discovery, &id_token, nonce).await?;
        Ok(ExternalIdentity {
            subject: claims.sub,
            email: claims.email,
            email_verified: claims.email_verified,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn email_verified_accepts_bools_and_apples_strings() {
        let parse = |json: &str| serde_json::from_str::<IdClaims>(json).unwrap().email_verified;
        assert!(parse(r#"{"sub": "1", "email_verified": true}"#));
        assert!(parse(r#"{"sub": "1", "email_verified": "true"}"#));
        assert!(!parse(r#"{"sub": "1", "email_verified": "false"}"#));
        assert!(!parse(r#"{"sub": "1", "email_verified": false}"#));
        assert!(!parse(r#"{"sub": "1"}"#));
    }
}
