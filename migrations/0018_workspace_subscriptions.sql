-- Workspace-scoped, per-seat subscriptions.
--
-- Pro now belongs to a workspace, not a person: the workspace owner holds one
-- Paddle subscription whose quantity is the workspace's billable seats.
-- Every board lives in a workspace; each existing user gets a free personal
-- workspace and their personal boards move into it. Nothing is deleted: a free
-- workspace keeps its three most recently edited boards editable and the rest
-- become read-only until the owner upgrades or picks which three to keep.

CREATE TYPE plan_tier AS ENUM ('FREE', 'PRO');
CREATE TYPE workspace_billing_interval AS ENUM ('MONTH', 'YEAR');
CREATE TYPE workspace_billing_status AS ENUM ('ACTIVE', 'PAST_DUE', 'CANCELED', 'TRIALING');
CREATE TYPE seat_status AS ENUM ('ACTIVE', 'SUSPENDED_BY_PLAN');
CREATE TYPE invite_status AS ENUM ('PENDING', 'ACCEPTED', 'REVOKED', 'SUSPENDED_BY_PLAN');
CREATE TYPE subscription_email_type AS ENUM (
    'ANNUAL_RENEWAL_7D',
    'ANNUAL_RENEWAL_1D',
    'PAYMENT_FAILED_PAST_DUE',
    'SUBSCRIPTION_EXPIRED_DOWNGRADE'
);

-- GUEST is a free, view-only workspace role. (Not used below: a new enum
-- value can't be used in the transaction that adds it.)
ALTER TYPE workspace_role ADD VALUE IF NOT EXISTS 'GUEST';

ALTER TABLE workspaces
    ADD COLUMN owner_id TEXT REFERENCES users (id) ON DELETE CASCADE,
    ADD COLUMN is_personal BOOLEAN NOT NULL DEFAULT false,
    ADD COLUMN plan_tier plan_tier NOT NULL DEFAULT 'FREE',
    ADD COLUMN billing_interval workspace_billing_interval,
    ADD COLUMN billing_status workspace_billing_status NOT NULL DEFAULT 'ACTIVE',
    ADD COLUMN cancel_at_period_end BOOLEAN NOT NULL DEFAULT false,
    ADD COLUMN seat_limit INTEGER NOT NULL DEFAULT 1 CHECK (seat_limit >= 1),
    ADD COLUMN requires_board_selection BOOLEAN NOT NULL DEFAULT false,
    ADD COLUMN paddle_subscription_id TEXT UNIQUE,
    ADD COLUMN paddle_customer_id TEXT,
    ADD COLUMN paddle_update_payment_url TEXT,
    ADD COLUMN current_period_end TIMESTAMPTZ,
    -- occurred_at of the newest subscription event applied, so a late,
    -- older webhook can't overwrite a newer state.
    ADD COLUMN paddle_event_at TIMESTAMPTZ;

UPDATE workspaces SET owner_id = created_by_id;
ALTER TABLE workspaces ALTER COLUMN owner_id SET NOT NULL;
-- "One free workspace per owner" is checked when a workspace is created, not
-- here: a cancelled paid workspace drops to free and may be a second one.
CREATE INDEX workspaces_owner_id_idx ON workspaces (owner_id);

ALTER TABLE workspace_members
    ADD COLUMN is_billable BOOLEAN NOT NULL DEFAULT true,
    ADD COLUMN seat_status seat_status NOT NULL DEFAULT 'ACTIVE';

ALTER TABLE users
    ADD COLUMN last_active_workspace_id TEXT REFERENCES workspaces (id) ON DELETE SET NULL;

CREATE TABLE workspace_invitations (
    id           TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces (id) ON DELETE CASCADE,
    email        TEXT NOT NULL,
    role         workspace_role NOT NULL,
    -- SHA-256 of the token in the invite link; the token itself is never stored.
    token_hash   TEXT NOT NULL UNIQUE,
    invited_by   TEXT REFERENCES users (id) ON DELETE SET NULL,
    expires_at   TIMESTAMPTZ NOT NULL,
    status       invite_status NOT NULL DEFAULT 'PENDING',
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX workspace_invitations_workspace_idx ON workspace_invitations (workspace_id, status);
-- One open invitation per email per workspace.
CREATE UNIQUE INDEX workspace_invitations_open_email_idx
    ON workspace_invitations (workspace_id, lower(email))
    WHERE status IN ('PENDING', 'SUSPENDED_BY_PLAN');

CREATE TABLE subscription_email_logs (
    id                     TEXT PRIMARY KEY,
    workspace_id           TEXT NOT NULL REFERENCES workspaces (id) ON DELETE CASCADE,
    paddle_subscription_id TEXT NOT NULL,
    email_type             subscription_email_type NOT NULL,
    billing_period_end     TIMESTAMPTZ NOT NULL,
    sent_at                TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (paddle_subscription_id, email_type, billing_period_end)
);

-- Paddle event ids already processed, so a replayed webhook is a no-op.
CREATE TABLE paddle_webhook_events (
    event_id    TEXT PRIMARY KEY,
    event_type  TEXT NOT NULL,
    received_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

ALTER TABLE boards ADD COLUMN is_locked BOOLEAN NOT NULL DEFAULT false;

-- One free personal workspace per existing user.
INSERT INTO workspaces (id, name, slug, created_by_id, owner_id, is_personal)
SELECT 'pw' || u.id, 'Personal', 'personal-' || lower(u.id), u.id, u.id, true
FROM users u;

INSERT INTO workspace_members (id, workspace_id, user_id, role, is_billable, seat_status)
SELECT 'pm' || u.id, 'pw' || u.id, u.id, 'OWNER', true, 'ACTIVE'
FROM users u;

UPDATE users SET last_active_workspace_id = 'pw' || id;

-- Personal boards move into their owner's personal workspace.
UPDATE boards SET workspace_id = 'pw' || owner_id WHERE workspace_id IS NULL;
DELETE FROM boards WHERE workspace_id NOT IN (SELECT id FROM workspaces);
ALTER TABLE boards ALTER COLUMN workspace_id SET NOT NULL;
ALTER TABLE boards
    ADD CONSTRAINT boards_workspace_id_fkey
    FOREIGN KEY (workspace_id) REFERENCES workspaces (id) ON DELETE CASCADE;

-- There are no paying customers yet, so every workspace starts free: other
-- billable members are suspended (kept, restored on upgrade) and boards past
-- the free three are locked read-only.
UPDATE workspace_members m SET seat_status = 'SUSPENDED_BY_PLAN'
FROM workspaces w
WHERE w.id = m.workspace_id AND m.user_id <> w.owner_id;

WITH ranked AS (
    SELECT id, row_number() OVER (
        PARTITION BY workspace_id ORDER BY updated_at DESC, id DESC
    ) AS position
    FROM boards
    WHERE deleted_at IS NULL
)
UPDATE boards b SET is_locked = true
FROM ranked r
WHERE r.id = b.id AND r.position > 3;

UPDATE workspaces w SET requires_board_selection = true
WHERE EXISTS (SELECT 1 FROM boards b WHERE b.workspace_id = w.id AND b.is_locked);
