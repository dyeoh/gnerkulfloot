//! Accounts, passwords, sessions, first-time setup and signing in through
//! other providers (see [`sign_in`]).
//!
//! Login gives back an opaque session token that clients send as
//! `Authorization: Bearer <token>`. Handlers ask for a logged-in user by taking
//! one of the extractors in [`extract`] as an argument.

pub mod extract;
pub mod password;
pub mod session;
pub mod setup;
pub mod sign_in;
pub mod users;
pub mod verify;

use axum::http::StatusCode;
use serde_json::json;
use sqlx::PgPool;
use time::{Duration, OffsetDateTime};

pub use users::{Role, User};

use crate::{
    config::AuthConfig,
    error::AppError,
    jobs::{self, Job},
};

/// Why registering, logging in, setup or confirming an email failed. Each
/// variant's HTTP answer comes from `From<AuthError> for AppError`.
#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    /// The email can't be an address (see [`users::normalize_email`]). 400.
    #[error("that doesn't look like a valid email address")]
    InvalidEmail,
    /// Shorter than the minimum, in characters, which it carries. 400.
    #[error("password must be at least {0} characters")]
    WeakPassword(usize),
    /// Over 1024 bytes, so it isn't worth hashing. 400.
    #[error("password is too long")]
    PasswordTooLong,
    /// Registering with an email an account already has. 409.
    #[error("an account with that email already exists")]
    EmailTaken,
    /// Deliberately vague: callers can't tell "no such user" from "wrong password".
    #[error("wrong email or password")]
    InvalidCredentials,
    /// Too many wrong passwords in a row (`auth.max_failed_logins`); the
    /// account is locked for a while. 429 with `Retry-After`.
    #[error("too many failed logins, try again later")]
    Locked {
        /// Seconds until the lock ends, at least 1.
        retry_after_secs: u64,
    },
    /// First-time setup was sent the wrong token. 403.
    #[error("invalid setup token")]
    InvalidSetupToken,
    /// First-time setup was tried after an admin already exists. 409.
    #[error("setup has already been completed")]
    SetupAlreadyDone,
    /// A customer tried to register or log in while `auth.customer_accounts`
    /// is off. 403 with code `customer_accounts_disabled`.
    #[error("customer accounts are turned off; checkout works without one")]
    CustomerAccountsDisabled,
    /// An email confirmation link that doesn't exist or was already used.
    /// 400 with code `invalid_token`.
    #[error("this link isn't valid or was already used")]
    InvalidToken,
    /// An email confirmation link past its expiry. 400 with code
    /// `verification_expired`; the customer can ask for a new one.
    #[error("this link has expired; ask for a new one")]
    VerificationExpired,
    /// The database failed. 500.
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    /// argon2 failed or its blocking task died. 500.
    #[error("password hashing failed: {0}")]
    Hashing(String),
}

impl From<AuthError> for AppError {
    fn from(err: AuthError) -> Self {
        match err {
            AuthError::InvalidEmail | AuthError::WeakPassword(_) | AuthError::PasswordTooLong => {
                AppError::BadRequest(err.to_string())
            }
            AuthError::EmailTaken | AuthError::SetupAlreadyDone => AppError::Conflict(err.to_string()),
            AuthError::InvalidCredentials => AppError::Unauthorized,
            AuthError::Locked { retry_after_secs } => AppError::RateLimited { retry_after_secs },
            AuthError::InvalidSetupToken => AppError::Forbidden,
            AuthError::CustomerAccountsDisabled => customer_accounts_disabled(),
            AuthError::InvalidToken => rejected(StatusCode::BAD_REQUEST, "invalid_token", &err),
            AuthError::VerificationExpired => rejected(StatusCode::BAD_REQUEST, "verification_expired", &err),
            AuthError::Database(e) => e.into(),
            AuthError::Hashing(msg) => AppError::Internal(anyhow::anyhow!(msg)),
        }
    }
}

fn rejected(status: StatusCode, code: &str, err: &AuthError) -> AppError {
    AppError::Rejected {
        status,
        detail: err.to_string(),
        extra: json!({ "code": code }).as_object().cloned().unwrap_or_default(),
    }
}

/// The 403 every customer-only action answers while customer accounts are off.
pub(crate) fn customer_accounts_disabled() -> AppError {
    rejected(
        StatusCode::FORBIDDEN,
        "customer_accounts_disabled",
        &AuthError::CustomerAccountsDisabled,
    )
}

/// A user together with the session token they just received.
pub struct LoggedIn {
    /// The account that logged in.
    pub user: User,
    /// Its new session; the plain token is only ever here, so send it to the
    /// client now.
    pub session: session::NewSession,
}

/// Creates a customer account, logs it in and queues the email that confirms
/// its address (see [`verify`]).
///
/// # Errors
/// `CustomerAccountsDisabled` unless `auth.customer_accounts` is on.
pub async fn register(db: &PgPool, cfg: &AuthConfig, email: &str, password: String) -> Result<LoggedIn, AuthError> {
    if !cfg.customer_accounts {
        return Err(AuthError::CustomerAccountsDisabled);
    }
    let email = users::normalize_email(email)?;
    password::validate(&password, cfg.min_password_length)?;
    let hash = password::hash(password).await?;
    let mut tx = db.begin().await?;
    let user = users::create(&mut tx, &email, Some(&hash), Role::Customer).await?;
    let session = session::create(&mut tx, user.id, cfg.session_ttl_hours).await?;
    jobs::enqueue(&mut tx, &Job::VerifyEmail { user_id: user.id }).await?;
    tx.commit().await?;
    Ok(LoggedIn { user, session })
}

/// Sends a new confirmation link, unless the email is already verified.
///
/// The email goes out through the job queue, so this returns once it's
/// queued, not sent.
///
/// # Errors
/// Only database errors.
pub async fn resend_verification(db: &PgPool, user_id: uuid::Uuid) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    if !verify::is_verified(&mut tx, user_id).await? {
        jobs::enqueue(&mut tx, &Job::VerifyEmail { user_id }).await?;
    }
    tx.commit().await
}

/// Checks a password and opens a session. A verified account also picks up
/// any guest orders placed with its email since it last logged in.
///
/// Repeated failures lock the account for `lockout_minutes`, which stops
/// password guessing from many IPs that the per-IP rate limit alone can't catch.
///
/// # Errors
/// `InvalidCredentials` for an unknown email or wrong password (indistinguishable
/// on purpose), `Locked` while the account is locked, `CustomerAccountsDisabled`
/// for a customer's correct password while customer accounts are off.
pub async fn login(db: &PgPool, cfg: &AuthConfig, email: &str, password: String) -> Result<LoggedIn, AuthError> {
    let email = users::normalize_email(email).map_err(|_| AuthError::InvalidCredentials)?;
    let row = sqlx::query!(
        r#"SELECT id, email, password_hash, role AS "role: Role", created_at, locked_until
           FROM users WHERE email = $1"#,
        email
    )
    .fetch_optional(db)
    .await?;

    if let Some(until) = row.as_ref().and_then(|r| r.locked_until) {
        let remaining = until - OffsetDateTime::now_utc();
        if remaining > Duration::ZERO {
            return Err(AuthError::Locked {
                retry_after_secs: u64::try_from(remaining.whole_seconds()).unwrap_or(0).max(1),
            });
        }
    }

    // Always runs a full hash check, even for unknown emails, so response time
    // doesn't reveal which emails have accounts.
    let stored_hash = row.as_ref().and_then(|r| r.password_hash.clone());
    let ok = password::verify(password, stored_hash).await;
    let Some(row) = row else {
        return Err(AuthError::InvalidCredentials);
    };

    if !ok {
        // One atomic statement, so concurrent guesses can't slip past the counter.
        sqlx::query!(
            r#"UPDATE users SET
                 failed_logins = CASE WHEN failed_logins + 1 >= $2 THEN 0 ELSE failed_logins + 1 END,
                 locked_until  = CASE WHEN failed_logins + 1 >= $2
                                      THEN now() + make_interval(mins => $3) ELSE locked_until END
               WHERE id = $1"#,
            row.id,
            cfg.max_failed_logins,
            i32::try_from(cfg.lockout_minutes).unwrap_or(i32::MAX),
        )
        .execute(db)
        .await?;
        return Err(AuthError::InvalidCredentials);
    }
    if row.role == Role::Customer && !cfg.customer_accounts {
        return Err(AuthError::CustomerAccountsDisabled);
    }

    let mut tx = db.begin().await?;
    sqlx::query!(
        "UPDATE users SET failed_logins = 0, locked_until = NULL WHERE id = $1",
        row.id
    )
    .execute(&mut *tx)
    .await?;
    let session = session::create(&mut tx, row.id, cfg.session_ttl_hours).await?;
    verify::claim_guest_orders(&mut tx, row.id).await?;
    tx.commit().await?;

    let user = User {
        id: row.id,
        email: row.email,
        role: row.role,
        created_at: row.created_at,
    };
    Ok(LoggedIn { user, session })
}
