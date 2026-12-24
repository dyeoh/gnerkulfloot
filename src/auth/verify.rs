//! Confirming that a customer owns their email address, and what that unlocks:
//! the guest orders placed with it.
//!
//! A password account starts unverified, because registering proves nothing
//! about the address. We email a link with a random token (only its SHA-256 is
//! stored), and opening it marks the email verified. "Sign in with …" accounts
//! are verified by the provider instead. Only then are guest orders with that
//! email attached to the account; otherwise anyone could register someone
//! else's address and read their orders.

use sqlx::{PgConnection, PgPool};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::{AuthError, session};

/// Creates a confirmation link token for `email`, valid for `ttl_hours`, and
/// returns it. The only time the plain token exists. A `ttl_hours` under 1
/// counts as 1.
///
/// # Errors
/// Only database errors.
pub async fn issue(conn: &mut PgConnection, user_id: Uuid, email: &str, ttl_hours: i64) -> Result<String, sqlx::Error> {
    let token = session::random_token();
    sqlx::query!(
        "INSERT INTO email_verifications (token_hash, user_id, email, expires_at) VALUES ($1, $2, $3, $4)",
        session::hash_token(&token),
        user_id,
        email,
        OffsetDateTime::now_utc() + Duration::hours(ttl_hours.max(1)),
    )
    .execute(conn)
    .await?;
    Ok(token)
}

/// Opens a confirmation link: marks the email verified and claims its guest
/// orders. Using a link uses up every link sent to that account.
///
/// # Errors
/// `VerificationExpired` for a link past its expiry, `InvalidToken` for an
/// unknown or used one, or one sent to an address the account no longer has.
pub async fn confirm(db: &PgPool, token: &str) -> Result<(), AuthError> {
    let mut tx = db.begin().await?;
    let link = sqlx::query!(
        r#"SELECT v.user_id, v.expires_at, v.email = u.email AS "current!"
           FROM email_verifications v JOIN users u ON u.id = v.user_id
           WHERE v.token_hash = $1
           FOR UPDATE OF v"#,
        session::hash_token(token)
    )
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(AuthError::InvalidToken)?;
    // Checked here rather than in the query, so the shopper learns to ask for a
    // new link instead of being told it was never valid.
    if link.expires_at <= OffsetDateTime::now_utc() {
        return Err(AuthError::VerificationExpired);
    }
    if !link.current {
        return Err(AuthError::InvalidToken);
    }
    sqlx::query!("DELETE FROM email_verifications WHERE user_id = $1", link.user_id)
        .execute(&mut *tx)
        .await?;
    let claimed = mark_verified(&mut tx, link.user_id).await?;
    tx.commit().await?;
    tracing::info!(user_id = %link.user_id, claimed, "email verified");
    Ok(())
}

/// Records that the account's current email is verified (keeping the first
/// time it was) and claims its guest orders. Returns how many were claimed.
///
/// Call only once the owner of the address has proven it: by a confirmation
/// link, or a provider vouching for it.
///
/// # Errors
/// Only database errors.
pub async fn mark_verified(conn: &mut PgConnection, user_id: Uuid) -> Result<u64, sqlx::Error> {
    sqlx::query!(
        "UPDATE users SET email_verified_at = COALESCE(email_verified_at, now()) WHERE id = $1",
        user_id
    )
    .execute(&mut *conn)
    .await?;
    claim_guest_orders(conn, user_id).await
}

/// Attaches guest orders placed with the account's email to it, if that email
/// is verified. Run at every login too, to pick up guest orders placed since.
/// Returns how many were claimed.
///
/// # Errors
/// Only database errors.
pub async fn claim_guest_orders(conn: &mut PgConnection, user_id: Uuid) -> Result<u64, sqlx::Error> {
    // Checkout stores emails normalized the same way as accounts, so plain
    // equality is right, and `orders_email_idx` covers it.
    Ok(sqlx::query!(
        "UPDATE orders o SET customer_id = u.id, updated_at = now()
         FROM users u
         WHERE u.id = $1 AND u.email_verified_at IS NOT NULL
           AND o.customer_id IS NULL AND o.email = u.email",
        user_id
    )
    .execute(conn)
    .await?
    .rows_affected())
}

/// Whether the account's email is verified. `false` for an unknown account.
///
/// # Errors
/// Only database errors.
pub async fn is_verified(conn: &mut PgConnection, user_id: Uuid) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query_scalar!(
        r#"SELECT email_verified_at IS NOT NULL AS "verified!" FROM users WHERE id = $1"#,
        user_id
    )
    .fetch_optional(conn)
    .await?
    .unwrap_or(false))
}
