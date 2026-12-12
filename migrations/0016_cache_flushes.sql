-- Each time a user clears their cached data. The API allows 5 in any 24
-- hours; rows older than that only matter for history and are pruned.
CREATE TABLE cache_flushes (
    id           TEXT PRIMARY KEY,
    user_id      TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    deleted_keys INTEGER NOT NULL DEFAULT 0,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX cache_flushes_user_created_idx ON cache_flushes (user_id, created_at DESC);
