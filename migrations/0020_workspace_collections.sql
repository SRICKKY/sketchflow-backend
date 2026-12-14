-- Private collections belong to a workspace as well as to their owner.
ALTER TABLE private_collections
    ADD COLUMN workspace_id TEXT REFERENCES workspaces (id) ON DELETE CASCADE;

-- A collection goes to the workspace most of its boards are in.
UPDATE private_collections c SET workspace_id = (
    SELECT b.workspace_id
    FROM private_collection_boards cb JOIN boards b ON b.id = cb.board_id
    WHERE cb.collection_id = c.id
    GROUP BY b.workspace_id
    ORDER BY count(*) DESC, b.workspace_id
    LIMIT 1
);

-- Boards it holds from other workspaces move to a collection of the same
-- name there, so every board stays in a folder.
CREATE TEMP TABLE collection_split ON COMMIT DROP AS
SELECT gen_random_uuid()::text AS new_id, collection_id, workspace_id
FROM (
    SELECT DISTINCT cb.collection_id, b.workspace_id
    FROM private_collection_boards cb
    JOIN boards b ON b.id = cb.board_id
    JOIN private_collections c ON c.id = cb.collection_id
    WHERE b.workspace_id <> c.workspace_id
) other;

INSERT INTO private_collections (id, owner_id, name, created_at, workspace_id)
SELECT s.new_id, c.owner_id, c.name, c.created_at, s.workspace_id
FROM collection_split s JOIN private_collections c ON c.id = s.collection_id;

UPDATE private_collection_boards cb SET collection_id = s.new_id
FROM collection_split s, boards b
WHERE cb.collection_id = s.collection_id
  AND b.id = cb.board_id
  AND b.workspace_id = s.workspace_id;

-- Empty collections go to the workspace the owner was last in, if they still
-- belong to it, otherwise to their own.
UPDATE private_collections c SET workspace_id = (
    SELECT m.workspace_id
    FROM workspace_members m
    JOIN workspaces w ON w.id = m.workspace_id
    JOIN users u ON u.id = m.user_id
    WHERE m.user_id = c.owner_id
    ORDER BY (m.workspace_id = u.last_active_workspace_id) DESC NULLS LAST,
             (w.owner_id = m.user_id) DESC, m.created_at, m.id
    LIMIT 1
)
WHERE c.workspace_id IS NULL;

-- Only empty collections of people in no workspace are left.
DELETE FROM private_collections WHERE workspace_id IS NULL;

ALTER TABLE private_collections ALTER COLUMN workspace_id SET NOT NULL;
CREATE INDEX private_collections_workspace_idx
    ON private_collections (workspace_id, owner_id, created_at);
