//! Password hashing with argon2id.
//!
//! Hashing is deliberately slow (that's what makes stolen hashes expensive to
//! crack), so it runs on the blocking thread pool instead of stalling the async
//! workers that serve other requests.

use argon2::{Argon2, PasswordHasher, PasswordVerifier, password_hash::phc::PasswordHash};

use super::AuthError;

/// Upper bound on password length, so nobody can make us hash megabytes.
const MAX_PASSWORD_BYTES: usize = 1024;

/// A real hash of a random password nobody kept, checked against when the
/// email doesn't exist so that "unknown user" takes as long as "wrong
/// password". Verifying reads its cost from the string, so it must use the
/// same parameters as [`hash`]; `dummy_hash_costs_the_same_as_a_real_one`
/// keeps the two in step.
// A constant rather than hashed at startup: it can't fail, and the password
// behind it doesn't matter because `verify` never accepts a match against it.
const DUMMY_HASH: &str =
    "$argon2id$v=19$m=19456,t=2,p=1$G7/lJ3/gdyDC543jrw5mFw$5Hko+xf0tK7UHnBN0RWR+crQ6Y61fDntN9OWTwzfcPU";

/// Rejects passwords that are too short or absurdly long. Length is the only
/// rule: composition rules ("one symbol…") don't make passwords stronger.
///
/// ```
/// use gnerkulfloot::auth::password::validate;
/// assert!(validate("long enough pw", 10).is_ok());
/// assert!(validate("short", 10).is_err());
/// ```
///
/// # Errors
/// `PasswordTooLong` over 1024 bytes; `WeakPassword` under `min_chars`
/// characters (not bytes).
pub fn validate(password: &str, min_chars: usize) -> Result<(), AuthError> {
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(AuthError::PasswordTooLong);
    }
    if password.chars().count() < min_chars {
        return Err(AuthError::WeakPassword(min_chars));
    }
    Ok(())
}

/// Hashes a password into a self-describing PHC string (algorithm, params, salt, hash).
/// Store the string as is; [`verify`] reads everything it needs from it.
///
/// # Errors
/// `Hashing` if argon2 fails or the blocking task running it dies.
pub async fn hash(password: String) -> Result<String, AuthError> {
    tokio::task::spawn_blocking(move || {
        // Argon2::default() is argon2id v19, m=19456 KiB, t=2, p=1: the same
        // as argon2 0.5, so new hashes match the ones already stored.
        Argon2::default()
            .hash_password(password.as_bytes())
            .map(|h| h.to_string())
            .map_err(|e| AuthError::Hashing(e.to_string()))
    })
    .await
    .map_err(|e| AuthError::Hashing(e.to_string()))?
}

/// Checks a password against a stored hash. With no stored hash (unknown user,
/// or an OIDC-only account) it still does the full amount of work, then fails.
pub async fn verify(password: String, stored: Option<String>) -> bool {
    tokio::task::spawn_blocking(move || {
        let has_hash = stored.is_some();
        let stored = stored.unwrap_or_else(|| DUMMY_HASH.to_owned());
        let matches = PasswordHash::new(&stored)
            .is_ok_and(|parsed| Argon2::default().verify_password(password.as_bytes(), &parsed).is_ok());
        has_hash && matches
    })
    .await
    .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hash_round_trips_and_rejects_wrong_password() {
        let h = hash("correct horse battery".into()).await.unwrap();
        // Same algorithm and cost as the hashes already stored, so an upgrade
        // never silently weakens (or slows) new hashes.
        assert!(h.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"), "{h}");
        assert!(verify("correct horse battery".into(), Some(h.clone())).await);
        assert!(!verify("wrong horse battery".into(), Some(h)).await);
    }

    /// Hashed by this module with argon2 0.5.3's defaults (argon2id v19,
    /// m=19456, t=2, p=1). Kept verbatim because accounts in the database hold
    /// hashes like it: a dependency bump that stops verifying it would lock
    /// every existing user out.
    const STORED_HASH: &str =
        "$argon2id$v=19$m=19456,t=2,p=1$WYHQafjqgXYr4xJZHFUAEQ$XwJ56OTEPcW4KVs3JoivYnV/PwHO0c3dH4KnjwRf3eY";

    #[tokio::test]
    async fn hashes_already_stored_still_verify() {
        assert!(verify("correct horse battery staple".into(), Some(STORED_HASH.into())).await);
        assert!(!verify("correct horse battery stapler".into(), Some(STORED_HASH.into())).await);
    }

    #[tokio::test]
    async fn dummy_hash_costs_the_same_as_a_real_one() {
        let real = hash("correct horse battery".into()).await.unwrap();
        let params = |h: &str| h.rsplitn(3, '$').nth(2).unwrap().to_owned();
        assert_eq!(params(DUMMY_HASH), params(&real));
    }

    #[tokio::test]
    async fn missing_hash_never_verifies() {
        assert!(!verify("anything".into(), None).await);
    }

    #[test]
    fn length_rules() {
        assert!(validate("short", 10).is_err());
        assert!(validate("long enough pw", 10).is_ok());
        assert!(validate(&"x".repeat(2000), 10).is_err());
    }
}
