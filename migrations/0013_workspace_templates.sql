ALTER TABLE board_templates
    ADD COLUMN workspace_id TEXT REFERENCES workspaces (id) ON DELETE CASCADE;

CREATE INDEX board_templates_workspace_idx
    ON board_templates (workspace_id, created_at DESC)
    WHERE workspace_id IS NOT NULL;
