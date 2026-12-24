//! Login sessions as opaque bearer tokens.
//!
//! A token is 32 random bytes, shown to the client once. The database keeps
//! only its SHA-256, so even a full database leak yields no usable sessions.
//! Unlike JWTs, a session can be revoked instantly by deleting its row.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::{Role, User};

/// Prefix that makes leaked tokens easy to spot in logs and for secret scanners.
const TOKEN_PREFIX: &str = "gnk_";

/// A freshly issued session. The only time the plain token exists.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct NewSession {
    /// The bearer token, starting `gnk_`. Send it as
    /// `Authorization: Bearer <token>`. It can't be shown again.
    pub token: String,
    /// When the session stops working, RFC 3339. Log in again after it.
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
}

/// The SHA-256 of a token: what the database stores and looks tokens up by,
/// so a database leak gives away no usable token. Also used for setup,
/// order and verification tokens.
#[must_use]
pub fn hash_token(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

/// `N` bytes from the operating system's secure random number generator.
///
/// Use it for anything an attacker must not guess: tokens, nonces, keys.
///
/// ```
/// let nonce: [u8; 16] = gnerkulfloot::auth::session::random_bytes();
/// assert_ne!(nonce, gnerkulfloot::auth::session::random_bytes::<16>());
/// ```
///
/// # Panics
/// If the operating system has no working random number generator. Nothing
/// secure can be issued without one, so there's no useful way to carry on.
#[must_use]
pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    // Every caller would turn this error into a 500 at best, and a host with
    // no entropy can't run the shop at all: failing loudly here is the same
    // outcome, in one place instead of a dozen.
    #[expect(
        clippy::expect_used,
        reason = "no secure fallback exists without an OS random source"
    )]
    getrandom::fill(&mut bytes).expect("the OS random number generator is available");
    bytes
}

/// 32 random bytes, URL-safe: for any single-use secret we store only the hash of.
///
/// # Panics
/// As [`random_bytes`].
#[must_use]
pub fn random_token() -> String {
    URL_SAFE_NO_PAD.encode(random_bytes::<32>())
}

fn generate_token() -> String {
    format!("{TOKEN_PREFIX}{}", random_token())
}

/// Opens a session for `user_id`, valid for `ttl_hours`. Run it in the
/// transaction that logs the user in, so a session never exists for a login
/// that rolled back.
///
/// # Errors
/// Only database errors.
pub async fn create(conn: &mut PgConnection, user_id: Uuid, ttl_hours: i64) -> Result<NewSession, sqlx::Error> {
    let token = generate_token();
    let expires_at = OffsetDateTime::now_utc() + Duration::hours(ttl_hours);
    sqlx::query!(
        "INSERT INTO sessions (token_hash, user_id, expires_at) VALUES ($1, $2, $3)",
        hash_token(&token),
        user_id,
        expires_at,
    )
    .execute(conn)
    .await?;
    Ok(NewSession { token, expires_at })
}

/// Finds the user behind a token, if the session exists and hasn't expired.
/// `None` for anything else, including tokens without the `gnk_` prefix.
///
/// # Errors
/// Only database errors.
pub async fn lookup(db: &PgPool, token: &str) -> Result<Option<User>, sqlx::Error> {
    if !token.starts_with(TOKEN_PREFIX) {
        return Ok(None);
    }
    sqlx::query_as!(
        User,
        r#"SELECT u.id, u.email, u.role AS "role: Role", u.created_at
           FROM sessions s JOIN users u ON u.id = s.user_id
           WHERE s.token_hash = $1 AND s.expires_at > now()"#,
        hash_token(token)
    )
    .fetch_optional(db)
    .await
}

/// Ends a session (logout). Unknown tokens are ignored.
///
/// # Errors
/// Only database errors.
pub async fn revoke(db: &PgPool, token: &str) -> Result<(), sqlx::Error> {
    sqlx::query!("DELETE FROM sessions WHERE token_hash = $1", hash_token(token))
        .execute(db)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fmt::Write;

    use super::*;

    /// Sessions are looked up by this hash, so if a dependency bump changed it
    /// every signed-in user would be logged out. The expected value is
    /// `printf %s gnk_fixture-token | shasum -a 256`.
    #[test]
    fn token_hash_is_plain_sha256() {
        let hex = hash_token("gnk_fixture-token")
            .iter()
            .fold(String::new(), |mut hex, b| {
                write!(hex, "{b:02x}").unwrap();
                hex
            });
        assert_eq!(hex, "6ceb58dd12319204a19605c0010a88f29c2277d6b24abd4b521f197fc53279e8");
    }
}
