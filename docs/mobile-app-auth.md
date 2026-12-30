# Mobile app sign-in

The SketchFlow mobile app (`sketchflow-app`, Expo) uses the same accounts and
the same session JWT as the web app. The browser keeps the JWT in the
`sketchflow_session` cookie; the app keeps it in secure storage and sends it
as a bearer token.

## Email and password

`POST /api/auth/register` and `POST /api/auth/login` with the header
`x-sketchflow-client: mobile` return the JWT in the body and set no cookie:

```json
{ "user": { "id": "...", "email": "..." }, "token": "<jwt>" }
```

Without the header nothing changes: the browser gets the cookie and no token.
The app sets no cookie on purpose. iOS and Android HTTP clients store cookies
on their own, so a cookie would keep the app signed in after it signs out.

## Every other request

Send `Authorization: Bearer <jwt>`. `auth::bearer::bearer_session` (in
`main.rs`, outside `CookieManagerLayer`) copies the token into the request's
session cookie, so handlers use `session::require_current_user` as usual and
the expiry and "sessions revoked" checks apply. A bearer token replaces any
session cookie on the same request. `/api/mcp*` and `/.well-known/*` are
skipped: MCP sends its own OAuth access tokens as bearer tokens.

Signing out in the app means deleting the token. Like the cookie, the JWT
stays valid until it expires or the user's sessions are revoked.

## Google and GitHub

1. The app makes a PKCE pair (S256) and opens, in the system browser
   (`expo-web-browser` auth session):
   `GET /api/auth/{google|github}/start?mode=login&return_to=sketchflow://auth&code_challenge=<challenge>`
2. Sign-in runs in the browser as on the web. On success the API redirects to
   `sketchflow://auth?code=<one-time code>`; on failure to
   `sketchflow://auth?error=<reason>&provider=<google|github>` (`cancelled`,
   `failed`, `account_exists`, `not_configured`, `invalid_request` when the
   challenge is missing).
3. The app calls `POST /api/auth/mobile/exchange` with
   `{ "code": "...", "codeVerifier": "..." }` and gets `{ user, token }`.

Codes are stored hashed in `mobile_auth_codes`, work once (a wrong verifier
uses the code up) and expire after 2 minutes. `return_to` must exactly match
an entry in `MOBILE_AUTH_REDIRECT_URIS` (default `sketchflow://auth`); add the
`exp://.../--/auth` URL Expo Go prints to test sign-in from Expo Go.

## Live collaboration

`GET /api/boards/{id}/collaboration` checks `Origin` against
`CORS_ALLOWED_ORIGINS` so other sites can't use a visitor's cookie. The app
sends no `Origin`; a connection without one is accepted only when it carries
a bearer token. A foreign `Origin` is refused even with a token.

## Tests

`src/routes/mobile_auth_tests.rs` (needs `DASHBOARD_TEST_DATABASE_URL`, run
with `cargo test -- --ignored mobile_auth`), plus unit tests in
`auth/bearer.rs`, `routes/auth.rs` and `routes/collaboration.rs`.
