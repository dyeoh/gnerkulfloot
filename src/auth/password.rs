//! Password hashing with argon2id.
//!
//! Hashing is deliberately slow (that's what makes stolen hashes expensive to
//! crack), so it runs on the blocking thread pool instead of stalling the async
//! workers that serve other requests.

use std::sync::LazyLock;

use argon2::{Argon2, PasswordHasher, PasswordVerifier, password_hash::phc::PasswordHash};

use super::AuthError;

/// Upper bound on password length, so nobody can make us hash megabytes.
const MAX_PASSWORD_BYTES: usize = 1024;

/// A real hash of a random password, checked against when the email doesn't
/// exist so that "unknown user" takes as long as "wrong password".
static DUMMY_HASH: LazyLock<String> = LazyLock::new(|| {
    let mut password = [0u8; 16];
    getrandom::fill(&mut password).expect("the OS random number generator is available");
    Argon2::default()
        .hash_password(&password)
        .expect("hashing a fixed-size input cannot fail")
        .to_string()
});

/// Rejects passwords that are too short or absurdly long. Length is the only
/// rule: composition rules ("one symbol…") don't make passwords stronger.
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
        let stored = stored.unwrap_or_else(|| DUMMY_HASH.clone());
        let matches = PasswordHash::new(&stored)
            .map(|parsed| Argon2::default().verify_password(password.as_bytes(), &parsed).is_ok())
            .unwrap_or(false);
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
