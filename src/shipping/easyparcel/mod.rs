//! The `easyparcel` adapter: live courier prices, booking and tracking through
//! EasyParcel's Open API (<https://easyparcel.github.io/OpenAPI>).
//!
//! EasyParcel only offers OAuth's authorization-code login, so an admin
//! connects the shop's EasyParcel account once (see [`account`]), and we keep
//! its tokens, encrypted, in the database. Whether that's a sandbox or a live
//! account is decided by which one they log in with. The section in config
//! makes the integration available; admins switch its prices at checkout on
//! with the `easyparcel` shipping method.

pub mod account;
pub mod booking;
pub mod quote;
pub mod tracking;

use aes_gcm::{
    Aes256Gcm, KeyInit, Nonce,
    aead::{Aead, Generate},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::de::DeserializeOwned;
use serde_json::Value;
use sqlx::PgPool;

use crate::config::EasyParcelConfig;

/// The API version we were written against; part of every path.
const API_VERSION: &str = "2026-09";
const DEFAULT_BASE: &str = "https://api.easyparcel.com";

/// What can go wrong talking to EasyParcel or managing its connection.
#[derive(Debug, thiserror::Error)]
pub enum EasyParcelError {
    /// No admin has connected an EasyParcel account yet.
    #[error("no EasyParcel account is connected")]
    NotConnected,
    /// The stored login no longer works (refused refresh, or `token_key`
    /// changed since connecting). An admin connects again to fix it.
    #[error("the EasyParcel login has expired; an admin needs to connect it again")]
    Reconnect,
    /// Connecting needs `server.public_url`, for EasyParcel's redirect.
    #[error("connecting EasyParcel needs server.public_url")]
    NoPublicUrl,
    /// Pricing needs the ship-from postcode and state.
    #[error("set the ship-from postcode and state in the shipping settings first")]
    NoOrigin,
    /// The admin app's `return_to` isn't on an origin in `server.cors_origins`.
    #[error("return_to must be on one of the shop's own sites (server.cors_origins)")]
    BadReturnTo,
    /// EasyParcel sent the browser back with an unknown or expired `state`.
    #[error("that connect attempt is unknown or has expired; start again")]
    ExpiredAttempt,
    /// EasyParcel answered, but said no. The message is EasyParcel's.
    #[error("EasyParcel: {0}")]
    Rejected(String),
    /// EasyParcel couldn't be reached, or answered with something we can't read.
    #[error("EasyParcel unavailable: {0}")]
    Unavailable(String),
    /// Reading or writing the stored account failed.
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

impl From<reqwest::Error> for EasyParcelError {
    fn from(e: reqwest::Error) -> Self {
        EasyParcelError::Unavailable(e.to_string())
    }
}

/// The EasyParcel integration: config, an HTTP client and the database that
/// holds the connected account. Cheap to share behind an `Arc`.
pub struct EasyParcel {
    db: PgPool,
    http: reqwest::Client,
    cfg: EasyParcelConfig,
    cipher: Aes256Gcm,
    base: String,
    /// Where EasyParcel sends the admin back after connecting; `None` without `server.public_url`.
    redirect_uri: Option<String>,
    cache: quote::Cache,
}

impl EasyParcel {
    /// # Errors
    /// Fails if `token_key` isn't 32 bytes of base64, so a bad key stops the
    /// app at startup instead of when someone tries to ship.
    pub fn new(db: PgPool, cfg: EasyParcelConfig, public_url: Option<&str>) -> anyhow::Result<Self> {
        let cipher = STANDARD
            .decode(cfg.token_key.trim())
            .ok()
            .and_then(|key| Aes256Gcm::new_from_slice(&key).ok())
            .ok_or_else(|| {
                anyhow::anyhow!("shipping.easyparcel.token_key must be 32 bytes of base64 (openssl rand -base64 32)")
            })?;
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .build()?;
        let base = cfg
            .api_base
            .clone()
            .unwrap_or_else(|| DEFAULT_BASE.to_owned())
            .trim_end_matches('/')
            .to_owned();
        let redirect_uri = public_url.map(callback_url);
        Ok(Self {
            db,
            http,
            cfg,
            cipher,
            base,
            redirect_uri,
            cache: quote::Cache::default(),
        })
    }

    fn encrypt(&self, plain: &str) -> Result<Vec<u8>, EasyParcelError> {
        let nonce = Nonce::generate();
        let mut out = nonce.to_vec();
        // AES-GCM only refuses plaintexts of many gigabytes; a token never is.
        // Reported as failing to encode the value for the database, which is
        // where it was going.
        let sealed = self
            .cipher
            .encrypt(&nonce, plain.as_bytes())
            .map_err(|_| sqlx::Error::Encode("couldn't encrypt an EasyParcel token".into()))?;
        out.extend(sealed);
        Ok(out)
    }

    fn decrypt(&self, sealed: &[u8]) -> Result<String, EasyParcelError> {
        // A wrong token_key (changed since connecting) lands here: reconnecting fixes it.
        let (nonce, body) = sealed.split_first_chunk::<12>().ok_or(EasyParcelError::Reconnect)?;
        let plain = self
            .cipher
            .decrypt(&Nonce::from(*nonce), body)
            .map_err(|_| EasyParcelError::Reconnect)?;
        String::from_utf8(plain).map_err(|_| EasyParcelError::Reconnect)
    }

    /// Calls an Open API endpoint (`path` after the version, e.g. `/wallet`)
    /// and returns its `data`. A rejected token is refreshed and the call
    /// retried once.
    async fn call<T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<T, EasyParcelError> {
        let url = format!("{}/open_api/{API_VERSION}{path}", self.base);
        let mut token = self.access_token().await?;
        for attempt in 0..2 {
            let mut req = self.http.request(method.clone(), &url).bearer_auth(&token);
            if let Some(body) = body {
                req = req.json(body);
            }
            let res = req.send().await?;
            if res.status() == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                token = self.refresh(true).await?;
                continue;
            }
            let status = res.status();
            let envelope: Value = res
                .json()
                .await
                .map_err(|e| EasyParcelError::Unavailable(format!("unreadable answer ({status}): {e}")))?;
            // EasyParcel sometimes answers HTTP 200 with the real status in the body.
            let inner = envelope
                .get("status_code")
                .and_then(Value::as_u64)
                .and_then(|c| reqwest::StatusCode::from_u16(u16::try_from(c).ok()?).ok())
                .unwrap_or(status);
            if status.is_server_error() || inner.is_server_error() {
                return Err(EasyParcelError::Unavailable(format!("{inner}: {}", message(&envelope))));
            }
            if !status.is_success() || !inner.is_success() {
                return Err(EasyParcelError::Rejected(message(&envelope)));
            }
            let data = envelope.get("data").cloned().unwrap_or(Value::Null);
            return serde_json::from_value(data)
                .map_err(|e| EasyParcelError::Unavailable(format!("unexpected answer from {path}: {e}")));
        }
        Err(EasyParcelError::Reconnect)
    }
}

/// Where EasyParcel sends the admin back to; register it in the Developer Hub.
#[must_use]
pub fn callback_url(public_url: &str) -> String {
    format!("{}/v1/shipping/easyparcel/callback", public_url.trim_end_matches('/'))
}

/// EasyParcel's own explanation from an error answer, as far as there is one.
fn message(envelope: &Value) -> String {
    ["message", "error_description", "error"]
        .iter()
        .find_map(|k| envelope.get(*k).and_then(Value::as_str))
        .unwrap_or("no explanation given")
        .to_owned()
}

impl From<EasyParcelError> for crate::error::AppError {
    fn from(err: EasyParcelError) -> Self {
        use axum::http::StatusCode;
        let rejected = |status, code: &str, err: &EasyParcelError| crate::error::AppError::Rejected {
            status,
            detail: err.to_string(),
            extra: serde_json::json!({ "code": code })
                .as_object()
                .cloned()
                .unwrap_or_default(),
        };
        match err {
            EasyParcelError::NotConnected => rejected(StatusCode::CONFLICT, "easyparcel_not_connected", &err),
            EasyParcelError::Reconnect => rejected(StatusCode::CONFLICT, "easyparcel_reconnect", &err),
            EasyParcelError::NoOrigin => rejected(StatusCode::CONFLICT, "origin_incomplete", &err),
            EasyParcelError::Rejected(_) => rejected(StatusCode::BAD_GATEWAY, "easyparcel_rejected", &err),
            EasyParcelError::Unavailable(_) => rejected(StatusCode::BAD_GATEWAY, "easyparcel_unavailable", &err),
            EasyParcelError::NoPublicUrl | EasyParcelError::BadReturnTo | EasyParcelError::ExpiredAttempt => {
                crate::error::AppError::BadRequest(err.to_string())
            }
            EasyParcelError::Database(e) => e.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sealed by `EasyParcel::encrypt` with aes-gcm 0.10.3 under the key
    /// `[7; 32]`: 12-byte nonce, then ciphertext and tag. Connected accounts
    /// keep their tokens in this form, so a crypto bump that can't open it
    /// would force every shop to reconnect EasyParcel.
    const SEALED: &str = "fAr8htsabw6wscX44c3kvjmZW3eCHhf9v5NxDjcNtYA0gk5k2AyOzkv8Dujz0AuhJL5e";

    fn adapter(key: [u8; 32]) -> EasyParcel {
        let cfg = EasyParcelConfig {
            client_id: "id".into(),
            client_secret: "secret".into(),
            token_key: STANDARD.encode(key),
            quote_timeout_secs: 5,
            api_base: None,
        };
        // Lazy, so these tests need no database: encryption never touches it.
        let db = PgPool::connect_lazy("postgres://localhost/unused").expect("valid URL");
        EasyParcel::new(db, cfg, None).expect("valid key")
    }

    #[tokio::test]
    async fn tokens_sealed_before_still_open() {
        let sealed = STANDARD.decode(SEALED).unwrap();
        assert_eq!(adapter([7; 32]).decrypt(&sealed).unwrap(), "ep-access-token-fixture");
    }

    #[tokio::test]
    async fn sealing_round_trips_and_needs_the_same_key() {
        let sealed = adapter([7; 32]).encrypt("token").unwrap();
        assert_eq!(adapter([7; 32]).decrypt(&sealed).unwrap(), "token");
        assert!(matches!(
            adapter([8; 32]).decrypt(&sealed),
            Err(EasyParcelError::Reconnect)
        ));
    }
}
