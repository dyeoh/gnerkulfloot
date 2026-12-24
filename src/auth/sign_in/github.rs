//! The `github` adapter: an OAuth app on GitHub.
//!
//! GitHub speaks plain OAuth 2, not OpenID Connect, so there's no ID token to
//! verify: we ask its API who the access token belongs to instead. The answer
//! comes straight from GitHub over TLS, so it needs no signature.

use async_trait::async_trait;
use reqwest::Url;
use serde::Deserialize;

use super::{AuthorizeRequest, ExternalIdentity, ProviderError, SignInAdapter, oidc::http_client};
use crate::config::GithubConfig;

const WEB: &str = "https://github.com";
const API: &str = "https://api.github.com";

/// "Sign in with GitHub". GitHub speaks plain OAuth 2, not OpenID Connect,
/// so the identity comes from its API: the user id as the subject, and the
/// primary email with whether GitHub has verified it.
pub struct Github {
    name: String,
    client_id: String,
    client_secret: String,
    web_base: String,
    api_base: String,
    http: reqwest::Client,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct GithubUser {
    id: u64,
}

#[derive(Deserialize)]
struct GithubEmail {
    email: String,
    primary: bool,
    verified: bool,
}

impl Github {
    /// Sets up the adapter from its `auth.sign_in_with` entry.
    ///
    /// # Errors
    /// If the HTTP client can't be built (no usable TLS backend).
    pub fn new(cfg: &GithubConfig) -> Result<Self, reqwest::Error> {
        let base = |b: &Option<String>, default: &str| b.as_deref().unwrap_or(default).trim_end_matches('/').to_owned();
        Ok(Self {
            name: cfg.name.clone(),
            client_id: cfg.client_id.clone(),
            client_secret: cfg.client_secret.clone(),
            web_base: base(&cfg.web_base, WEB),
            api_base: base(&cfg.api_base, API),
            http: http_client()?,
        })
    }

    fn api(&self, path: &str, token: &str) -> reqwest::RequestBuilder {
        self.http
            .get(format!("{}{path}", self.api_base))
            .bearer_auth(token)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
    }
}

#[async_trait]
impl SignInAdapter for Github {
    fn name(&self) -> &str {
        &self.name
    }

    async fn authorize_url(&self, req: &AuthorizeRequest<'_>) -> Result<String, ProviderError> {
        let url = Url::parse_with_params(
            &format!("{}/login/oauth/authorize", self.web_base),
            [
                ("client_id", self.client_id.as_str()),
                ("redirect_uri", req.redirect_uri),
                ("scope", "user:email"),
                ("state", req.state),
                ("code_challenge", req.code_challenge),
                ("code_challenge_method", "S256"),
            ],
        )
        .map_err(|e| ProviderError(format!("bad GitHub address: {e}")))?;
        Ok(url.into())
    }

    async fn identify(
        &self,
        redirect_uri: &str,
        code: &str,
        code_verifier: &str,
        _nonce: &str,
    ) -> Result<ExternalIdentity, ProviderError> {
        let res = self
            .http
            .post(format!("{}/login/oauth/access_token", self.web_base))
            .header("Accept", "application/json")
            .form(&[
                ("client_id", self.client_id.as_str()),
                ("client_secret", self.client_secret.as_str()),
                ("code", code),
                ("redirect_uri", redirect_uri),
                ("code_verifier", code_verifier),
            ])
            .send()
            .await?;
        // GitHub reports a bad code as 200 with an `error` field.
        let body: TokenResponse = res.error_for_status()?.json().await?;
        let token = match (body.access_token, body.error) {
            (Some(token), None) => token,
            (_, error) => {
                return Err(ProviderError(format!(
                    "GitHub refused the code: {}",
                    error.unwrap_or_default()
                )));
            }
        };

        let user: GithubUser = self
            .api("/user", &token)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let emails: Vec<GithubEmail> = self
            .api("/user/emails", &token)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let primary = emails.into_iter().find(|e| e.primary);
        Ok(ExternalIdentity {
            subject: user.id.to_string(),
            email_verified: primary.as_ref().is_some_and(|e| e.verified),
            email: primary.map(|e| e.email),
        })
    }
}
