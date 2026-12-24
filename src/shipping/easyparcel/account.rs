//! Connecting the shop's EasyParcel account, and keeping its login fresh.
//!
//! An admin starts a connect, logs in at EasyParcel and is sent back to our
//! callback with a one-time code, which we trade for an access token and a
//! refresh token. The `state` parameter is single-use and stored only as a
//! hash, as for "Sign in with …". Access tokens are refreshed shortly before
//! they expire, by one instance at a time.

use iso_currency::Currency;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::{EasyParcel, EasyParcelError, message};
use crate::{
    auth::{session, sign_in::check_return_to},
    money::Money,
};

const ATTEMPT_TTL_MINUTES: i64 = 10;
/// Refresh this long before the access token runs out, so a call never starts with a dying token.
const REFRESH_MARGIN_SECS: i64 = 120;

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: i64,
    refresh_token_expires_in: Option<i64>,
}

/// The connected account, as an admin sees it.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Connection {
    /// When an admin last connected it.
    #[serde(with = "time::serde::rfc3339")]
    pub connected_at: OffsetDateTime,
    /// The admin who connected it, if their account still exists.
    pub connected_by: Option<String>,
}

/// What the callback was given.
#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct CallbackParams {
    /// The connect attempt's single-use state, echoed back by EasyParcel.
    pub state: Option<String>,
    /// The one-time code to trade for tokens, when the admin agreed.
    pub code: Option<String>,
    /// Set instead of `code` when the admin cancelled.
    pub error: Option<String>,
}

impl EasyParcel {
    /// Remembers a connect attempt and returns EasyParcel's login page for it.
    ///
    /// # Errors
    /// `NoPublicUrl` without `server.public_url`, `BadReturnTo` if `return_to`
    /// isn't one of `allowed_origins`.
    pub async fn start_connect(
        &self,
        user_id: Uuid,
        return_to: &str,
        allowed_origins: &[String],
    ) -> Result<String, EasyParcelError> {
        let redirect_uri = self.redirect_uri.as_deref().ok_or(EasyParcelError::NoPublicUrl)?;
        let return_to = check_return_to(return_to, allowed_origins).ok_or(EasyParcelError::BadReturnTo)?;
        let state = session::random_token();
        sqlx::query!(
            "INSERT INTO easyparcel_connect_attempts (state_hash, user_id, return_to, expires_at) VALUES ($1, $2, $3, $4)",
            session::hash_token(&state),
            user_id,
            return_to.as_str(),
            OffsetDateTime::now_utc() + Duration::minutes(ATTEMPT_TTL_MINUTES),
        )
        .execute(&self.db)
        .await?;
        let mut url = Url::parse(&format!("{}/oauth/login", self.base))
            .map_err(|e| EasyParcelError::Unavailable(e.to_string()))?;
        url.query_pairs_mut()
            .append_pair("client_id", &self.cfg.client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("state", &state);
        Ok(url.into())
    }

    /// Finishes a connect and returns where to send the browser: the admin's
    /// `return_to` with `?easyparcel=connected`, or `?easyparcel=error&reason=…`.
    ///
    /// # Errors
    /// Only `ExpiredAttempt`, when there's no attempt to send the browser back to.
    pub async fn finish_connect(&self, params: CallbackParams) -> Result<String, EasyParcelError> {
        let state = params.state.as_deref().ok_or(EasyParcelError::ExpiredAttempt)?;
        // Deleting it makes each attempt single-use, even under concurrent callbacks.
        let attempt = sqlx::query!(
            "DELETE FROM easyparcel_connect_attempts WHERE state_hash = $1 AND expires_at > now()
             RETURNING user_id, return_to",
            session::hash_token(state),
        )
        .fetch_optional(&self.db)
        .await?
        .ok_or(EasyParcelError::ExpiredAttempt)?;
        let mut back = Url::parse(&attempt.return_to).map_err(|_| EasyParcelError::ExpiredAttempt)?;

        let outcome = match (params.error.as_deref(), params.code.as_deref()) {
            (None, Some(code)) => self.connect_with(code, attempt.user_id).await,
            _ => Err(EasyParcelError::Rejected("cancelled".into())),
        };
        let mut query = back.query_pairs_mut();
        match outcome {
            Ok(()) => {
                tracing::info!(user_id = %attempt.user_id, "EasyParcel connected");
                query.append_pair("easyparcel", "connected");
            }
            Err(e) => {
                tracing::warn!(error = %e, "connecting EasyParcel failed");
                let reason = match e {
                    EasyParcelError::Rejected(m) if m == "cancelled" => "cancelled",
                    _ => "failed",
                };
                query.append_pair("easyparcel", "error").append_pair("reason", reason);
            }
        }
        drop(query);
        Ok(back.into())
    }

    async fn connect_with(&self, code: &str, user_id: Uuid) -> Result<(), EasyParcelError> {
        let redirect_uri = self.redirect_uri.as_deref().ok_or(EasyParcelError::NoPublicUrl)?;
        let tokens = self
            .token_request(&[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", redirect_uri),
            ])
            .await?;
        let refresh = tokens
            .refresh_token
            .clone()
            .ok_or_else(|| EasyParcelError::Unavailable("no refresh_token in EasyParcel's answer".into()))?;
        let now = OffsetDateTime::now_utc();
        let (sealed_access, sealed_refresh) = (self.encrypt(&tokens.access_token)?, self.encrypt(&refresh)?);
        sqlx::query!(
            "INSERT INTO easyparcel_account (access_token, access_expires_at, refresh_token, refresh_expires_at, connected_by)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (singleton) DO UPDATE SET
               access_token = EXCLUDED.access_token, access_expires_at = EXCLUDED.access_expires_at,
               refresh_token = EXCLUDED.refresh_token, refresh_expires_at = EXCLUDED.refresh_expires_at,
               connected_by = EXCLUDED.connected_by, connected_at = now(), refreshed_at = NULL",
            sealed_access,
            now + Duration::seconds(tokens.expires_in),
            sealed_refresh,
            tokens.refresh_token_expires_in.map(|s| now + Duration::seconds(s)),
            user_id,
        )
        .execute(&self.db)
        .await?;
        Ok(())
    }

    async fn token_request(&self, form: &[(&str, &str)]) -> Result<TokenResponse, EasyParcelError> {
        let res = self
            .http
            .post(format!("{}/oauth/token", self.base))
            .basic_auth(&self.cfg.client_id, Some(&self.cfg.client_secret))
            .form(form)
            .send()
            .await?;
        let status = res.status();
        let body: Value = res
            .json()
            .await
            .map_err(|e| EasyParcelError::Unavailable(format!("unreadable token answer ({status}): {e}")))?;
        if status.is_client_error() {
            return Err(EasyParcelError::Rejected(message(&body)));
        }
        if !status.is_success() {
            return Err(EasyParcelError::Unavailable(format!("{status}: {}", message(&body))));
        }
        // Some OAuth servers wrap the tokens in `data`.
        let tokens = body.get("data").filter(|d| d.is_object()).unwrap_or(&body);
        serde_json::from_value(tokens.clone())
            .map_err(|e| EasyParcelError::Unavailable(format!("unexpected token answer: {e}")))
    }

    /// A current access token, refreshed first if it's about to expire.
    pub(super) async fn access_token(&self) -> Result<String, EasyParcelError> {
        let row = sqlx::query!("SELECT access_token, access_expires_at FROM easyparcel_account")
            .fetch_optional(&self.db)
            .await?
            .ok_or(EasyParcelError::NotConnected)?;
        if row.access_expires_at > OffsetDateTime::now_utc() + Duration::seconds(REFRESH_MARGIN_SECS) {
            return self.decrypt(&row.access_token);
        }
        self.refresh(false).await
    }

    /// Trades the refresh token for new tokens. One instance at a time: EasyParcel
    /// may rotate refresh tokens, so two refreshing at once could leave us holding
    /// a dead one. `force` refreshes even a token that looks fresh, after
    /// EasyParcel refused it.
    pub(super) async fn refresh(&self, force: bool) -> Result<String, EasyParcelError> {
        let mut conn = self.db.acquire().await?;
        // An advisory lock, not a row lock: it's held across the HTTP call, and
        // only ever makes other refreshers wait, never checkout or the worker.
        sqlx::query!("SELECT pg_advisory_lock(hashtext('gnerkulfloot_easyparcel_refresh'))")
            .execute(&mut *conn)
            .await?;
        let result = async {
            let row = sqlx::query!(
                "SELECT access_token, access_expires_at, refresh_token, refreshed_at FROM easyparcel_account"
            )
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(EasyParcelError::NotConnected)?;
            let now = OffsetDateTime::now_utc();
            // Someone else refreshed while we waited for the lock.
            let just_refreshed = row.refreshed_at.is_some_and(|t| now - t < Duration::seconds(30));
            if (!force || just_refreshed) && row.access_expires_at > now + Duration::seconds(REFRESH_MARGIN_SECS) {
                return self.decrypt(&row.access_token);
            }
            let refresh = self.decrypt(&row.refresh_token)?;
            let tokens = match self
                .token_request(&[("grant_type", "refresh_token"), ("refresh_token", &refresh)])
                .await
            {
                Err(EasyParcelError::Rejected(m)) => {
                    tracing::warn!(reason = %m, "EasyParcel refused the refresh token");
                    return Err(EasyParcelError::Reconnect);
                }
                other => other?,
            };
            let now = OffsetDateTime::now_utc();
            let sealed_access = self.encrypt(&tokens.access_token)?;
            let sealed_refresh = tokens.refresh_token.as_deref().map(|t| self.encrypt(t)).transpose()?;
            sqlx::query!(
                "UPDATE easyparcel_account SET access_token = $1, access_expires_at = $2,
                   refresh_token = COALESCE($3, refresh_token),
                   refresh_expires_at = COALESCE($4, refresh_expires_at), refreshed_at = now()",
                sealed_access,
                now + Duration::seconds(tokens.expires_in),
                sealed_refresh,
                tokens.refresh_token_expires_in.map(|s| now + Duration::seconds(s)),
            )
            .execute(&mut *conn)
            .await?;
            Ok(tokens.access_token)
        }
        .await;
        sqlx::query_scalar!("SELECT pg_advisory_unlock(hashtext('gnerkulfloot_easyparcel_refresh'))")
            .fetch_one(&mut *conn)
            .await?;
        result
    }

    /// The connected account, if any.
    ///
    /// # Errors
    /// Only database errors.
    pub async fn connection(&self) -> Result<Option<Connection>, EasyParcelError> {
        Ok(sqlx::query_as!(
            Connection,
            "SELECT a.connected_at, u.email AS \"connected_by?\" FROM easyparcel_account a
             LEFT JOIN users u ON u.id = a.connected_by"
        )
        .fetch_optional(&self.db)
        .await?)
    }

    /// Forgets the account. Shipments already booked stay booked at EasyParcel.
    ///
    /// # Errors
    /// Only database errors.
    pub async fn disconnect(&self) -> Result<(), EasyParcelError> {
        sqlx::query!("DELETE FROM easyparcel_account").execute(&self.db).await?;
        Ok(())
    }

    /// Credit left in the EasyParcel wallet that pays for bookings, one
    /// amount per currency the wallet holds.
    ///
    /// # Errors
    /// `NotConnected` or `Reconnect` without a working login; `Rejected` or
    /// `Unavailable` when EasyParcel refuses or sends something unreadable.
    pub async fn wallet(&self) -> Result<Vec<Money>, EasyParcelError> {
        #[derive(Deserialize)]
        struct Wallet {
            #[serde(default)]
            wallet: Vec<Balance>,
        }
        #[derive(Deserialize)]
        struct Balance {
            balance: Value,
            currency: String,
        }
        let data: Wallet = self.call(reqwest::Method::GET, "/wallet", None).await?;
        data.wallet
            .into_iter()
            .map(|b| {
                let currency = Currency::from_code(&b.currency)
                    .ok_or_else(|| EasyParcelError::Unavailable(format!("unknown currency {}", b.currency)))?;
                super::quote::amount(&b.balance, currency)
            })
            .collect()
    }
}
