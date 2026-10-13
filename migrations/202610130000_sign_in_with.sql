-- Sign in with Google, Apple, GitHub or any OpenID Connect provider.

-- Which provider accounts belong to which user. `provider` is the id from the
-- config (`auth.sign_in_with.<id>`), `subject` the provider's stable user id.
CREATE TABLE user_identities (
    provider   TEXT NOT NULL,
    subject    TEXT NOT NULL,
    user_id    UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- The email the provider reported when the account was linked. For reference only.
    email      TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (provider, subject)
);

CREATE INDEX user_identities_user_id_idx ON user_identities (user_id);

-- A sign-in in progress: the browser has gone to the provider and not come back
-- yet. Keyed by the SHA-256 of the `state` parameter, which it returns with.
CREATE TABLE sign_in_attempts (
    state_hash    BYTEA PRIMARY KEY,
    provider      TEXT NOT NULL,
    code_verifier TEXT NOT NULL,
    nonce         TEXT NOT NULL,
    return_to     TEXT NOT NULL,
    expires_at    TIMESTAMPTZ NOT NULL
);

-- One-time codes handed to the storefront after a sign-in, each traded once for
-- a session. Only their SHA-256 is stored, like session tokens.
CREATE TABLE sign_in_codes (
    code_hash  BYTEA PRIMARY KEY,
    user_id    UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    expires_at TIMESTAMPTZ NOT NULL
);
