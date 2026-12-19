-- Every new workspace is paid from the start. A checkout is saved first and
-- the workspace is created from it only once Paddle confirms the payment.
CREATE TABLE workspace_checkouts (
    id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    -- The id the workspace will get; Paddle carries it as custom data.
    workspace_id TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    billing_interval workspace_billing_interval NOT NULL,
    seats INTEGER NOT NULL CHECK (seats BETWEEN 1 AND 1000),
    status TEXT NOT NULL DEFAULT 'PENDING' CHECK (status IN ('PENDING', 'COMPLETED')),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    completed_at TIMESTAMPTZ
);
CREATE INDEX workspace_checkouts_user_idx ON workspace_checkouts (user_id, created_at DESC);

-- Free workspaces from before this change stay readable but read-only until
-- their owner pays. Nothing is deleted.
UPDATE boards b SET is_locked = true
FROM workspaces w
WHERE b.workspace_id = w.id
  AND NOT b.is_locked
  AND NOT (w.plan_tier = 'PRO' AND w.billing_status <> 'CANCELED');
UPDATE workspaces SET requires_board_selection = false WHERE requires_board_selection;
