-- Slides saved for reuse from the presentation panel's template picker.
-- workspace_id NULL means a personal template.
CREATE TABLE slide_templates (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    created_by_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    workspace_id TEXT REFERENCES workspaces(id) ON DELETE CASCADE,
    elements JSONB NOT NULL CHECK (jsonb_typeof(elements) = 'array'),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX slide_templates_creator_idx
    ON slide_templates(created_by_id, created_at DESC)
    WHERE workspace_id IS NULL;
CREATE INDEX slide_templates_workspace_idx
    ON slide_templates(workspace_id, created_at DESC)
    WHERE workspace_id IS NOT NULL;
