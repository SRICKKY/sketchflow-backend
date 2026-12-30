-- One-time codes that hand a Google or GitHub sign-in from the system
-- browser back to the mobile app. The app redirects to sketchflow://auth
-- with the code and swaps it for a session token at
-- POST /api/auth/mobile/exchange, proving with its PKCE verifier that it
-- started the sign-in. Only a hash of the code is stored.
CREATE TABLE mobile_auth_codes (
    code_hash      TEXT PRIMARY KEY,
    user_id        TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    code_challenge TEXT NOT NULL,
    expires_at     TIMESTAMPTZ NOT NULL,
    used_at        TIMESTAMPTZ,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX mobile_auth_codes_expires_at_idx ON mobile_auth_codes (expires_at);
