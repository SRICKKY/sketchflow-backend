-- Each invoice records the workspace it paid for, so billing can be shown per
-- workspace. The payer keeps the invoice when the workspace is deleted;
-- workspace_name then still says what it was for.

ALTER TABLE invoices
    ADD COLUMN workspace_id TEXT REFERENCES workspaces (id) ON DELETE SET NULL,
    ADD COLUMN workspace_name TEXT;

-- Workspace invoices store their Paddle subscription in gateway_order_id.
UPDATE invoices i SET workspace_id = w.id, workspace_name = w.name
FROM workspaces w
WHERE w.paddle_subscription_id = i.gateway_order_id;

-- A workspace that was cancelled and upgraded again has a newer subscription,
-- but the emails sent about the old one still name the workspace.
UPDATE invoices i SET workspace_id = w.id, workspace_name = w.name
FROM subscription_email_logs l
JOIN workspaces w ON w.id = l.workspace_id
WHERE i.workspace_id IS NULL AND l.paddle_subscription_id = i.gateway_order_id;

CREATE INDEX invoices_workspace_id_paid_at_idx ON invoices (workspace_id, paid_at);
