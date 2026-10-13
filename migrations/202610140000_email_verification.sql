-- Customers confirm their email by link. Only a verified email can claim the
-- guest orders placed with it, so nobody can register someone else's address
-- and read their orders.

-- NULL until the owner proves they read mail at this address.
ALTER TABLE users ADD COLUMN email_verified_at TIMESTAMPTZ;

-- A provider is only ever linked to an account through an email the provider
-- says is verified and that equals the account's, so those accounts already are.
UPDATE users SET email_verified_at = now()
WHERE id IN (SELECT user_id FROM user_identities);

-- Links sent by email. Only the SHA-256 of each token is stored, like sessions.
CREATE TABLE email_verifications (
    token_hash BYTEA PRIMARY KEY,
    user_id    UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- The address the link was sent to: a link stops working if the account's
    -- email changes afterwards.
    email      TEXT NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL
);

CREATE INDEX email_verifications_user_id_idx ON email_verifications (user_id);
CREATE INDEX email_verifications_expires_at_idx ON email_verifications (expires_at);
