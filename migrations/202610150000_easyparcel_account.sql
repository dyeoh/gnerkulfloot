-- The EasyParcel account the shop ships through, connected by an admin with
-- EasyParcel's OAuth login.

-- At most one row: the shop has one EasyParcel account at a time. Tokens are
-- encrypted with `shipping.easyparcel.token_key` (AES-256-GCM, nonce first),
-- because the API needs them back in plain text: storing only a hash, as for
-- sessions, isn't possible here.
CREATE TABLE easyparcel_account (
    singleton          BOOLEAN PRIMARY KEY DEFAULT true CHECK (singleton),
    access_token       BYTEA NOT NULL,
    access_expires_at  TIMESTAMPTZ NOT NULL,
    refresh_token      BYTEA NOT NULL,
    -- NULL when EasyParcel doesn't say.
    refresh_expires_at TIMESTAMPTZ,
    connected_by       UUID REFERENCES users (id) ON DELETE SET NULL,
    connected_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    refreshed_at       TIMESTAMPTZ
);

-- An admin's connect in progress: they've gone to EasyParcel and not come back
-- yet. Keyed by the SHA-256 of the `state` parameter, like sign-in attempts.
CREATE TABLE easyparcel_connect_attempts (
    state_hash BYTEA PRIMARY KEY,
    user_id    UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    return_to  TEXT NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL
);
