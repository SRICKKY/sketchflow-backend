-- Password reset links. Only a SHA-256 hash of each token is stored, so a
-- database leak does not expose working links. A token is single use and
-- expires; issuing tokens is rate limited per user from this table.
CREATE TABLE password_reset_tokens (
    token_hash TEXT PRIMARY KEY,
    user_id    TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    expires_at TIMESTAMPTZ NOT NULL,
    used_at    TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX password_reset_tokens_user_created_idx
    ON password_reset_tokens (user_id, created_at DESC);

-- Session cookies are stateless JWTs. A reset moves this forward, and any
-- session issued before it is no longer accepted.
ALTER TABLE users ADD COLUMN sessions_valid_after TIMESTAMPTZ;
