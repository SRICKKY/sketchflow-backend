-- Shapes people save to their personal drawing library from the board
-- sidebar. Each item is a small group of canvas elements. Saving to this
-- table needs the board being worked on to be in a Pro workspace; on Free
-- boards the library is kept in the browser instead.
CREATE TABLE library_items (
    id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    elements JSONB NOT NULL CHECK (jsonb_typeof(elements) = 'array'),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX library_items_user_idx ON library_items(user_id, created_at DESC);
