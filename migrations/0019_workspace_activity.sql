-- Who did what in a workspace, for the dashboard's Recent activity.
CREATE TABLE workspace_activity (
    id           TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces (id) ON DELETE CASCADE,
    actor_id     TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    kind         TEXT NOT NULL CHECK (kind IN (
        'BOARD_CREATED', 'BOARD_EDITED', 'BOARD_RENAMED', 'BOARD_COMMENTED',
        'BOARD_TRASHED', 'BOARD_RESTORED', 'BOARD_DELETED', 'MEMBER_JOINED'
    )),
    -- Deleting a board for good removes its history; only the BOARD_DELETED
    -- entry, which has no board_id, stays.
    board_id     TEXT REFERENCES boards (id) ON DELETE CASCADE,
    -- BOARD_RENAMED: the previous name. BOARD_DELETED: the board's name.
    detail       TEXT,
    -- Edits and comments close together share one entry, so this moves forward.
    occurred_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX workspace_activity_feed_idx
    ON workspace_activity (workspace_id, occurred_at DESC, id DESC);
CREATE INDEX workspace_activity_board_idx
    ON workspace_activity (board_id, actor_id, kind, occurred_at DESC);

-- Start with the history that is already stored.
INSERT INTO workspace_activity (id, workspace_id, actor_id, kind, board_id, occurred_at)
SELECT gen_random_uuid()::text, workspace_id, owner_id, 'BOARD_CREATED', id, created_at
FROM boards;

INSERT INTO workspace_activity (id, workspace_id, actor_id, kind, board_id, occurred_at)
SELECT gen_random_uuid()::text, workspace_id, owner_id, 'BOARD_TRASHED', id, deleted_at
FROM boards
WHERE deleted_at IS NOT NULL;

INSERT INTO workspace_activity (id, workspace_id, actor_id, kind, board_id, occurred_at)
SELECT gen_random_uuid()::text, b.workspace_id, o.actor_id, 'BOARD_EDITED', b.id, max(o.created_at)
FROM board_operations o JOIN boards b ON b.id = o.board_id
GROUP BY b.workspace_id, o.actor_id, b.id, date_trunc('hour', o.created_at);

INSERT INTO workspace_activity (id, workspace_id, actor_id, kind, board_id, occurred_at)
SELECT gen_random_uuid()::text, b.workspace_id, c.author_id, 'BOARD_COMMENTED', b.id, max(c.created_at)
FROM board_comments c JOIN boards b ON b.id = c.board_id
GROUP BY b.workspace_id, c.author_id, b.id, date_trunc('hour', c.created_at);
