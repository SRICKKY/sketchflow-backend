-- Workspace AI keys can name OpenAI or xAI as well as Anthropic. Only
-- Anthropic is offered for now; the others are listed as coming soon.
ALTER TABLE workspace_ai_keys DROP CONSTRAINT workspace_ai_keys_provider_check;
ALTER TABLE workspace_ai_keys
    ADD CONSTRAINT workspace_ai_keys_provider_check
    CHECK (provider IN ('anthropic', 'openai', 'xai'));
