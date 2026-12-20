-- Anthropic API keys a workspace admin saves for everyone in the workspace
-- to use with Text to diagram. The key is encrypted (AES-256-GCM) with the
-- server's AI_KEY_ENCRYPTION_KEY; only its last 4 characters are kept in
-- the clear, to show which key is saved.
CREATE TABLE workspace_ai_keys (
    workspace_id TEXT PRIMARY KEY REFERENCES workspaces(id) ON DELETE CASCADE,
    provider TEXT NOT NULL DEFAULT 'anthropic' CHECK (provider = 'anthropic'),
    ciphertext BYTEA NOT NULL,
    nonce BYTEA NOT NULL,
    key_hint TEXT NOT NULL,
    updated_by TEXT REFERENCES users(id) ON DELETE SET NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
