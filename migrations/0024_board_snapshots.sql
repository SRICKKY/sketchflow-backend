-- Compacted Yjs document for a paid board. Board ids are TEXT, matching boards.id.
CREATE TABLE board_snapshots (
    board_id     TEXT PRIMARY KEY REFERENCES boards (id) ON DELETE CASCADE,
    workspace_id TEXT NOT NULL REFERENCES workspaces (id) ON DELETE CASCADE,
    ydoc_state   BYTEA NOT NULL,
    version      BIGINT NOT NULL DEFAULT 1,
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);
