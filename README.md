# SketchFlow Backend

A Rust + [Axum](https://github.com/tokio-rs/axum) backend implementing the
SketchFlow REST API (see
[`../SketchFlow/docs/API_ENDPOINTS.md`](../SketchFlow/docs/API_ENDPOINTS.md)
for the original Next.js route reference), with interactive OpenAPI/Swagger
documentation.

## Stack

- **axum** — HTTP server/routing
- **sqlx** (Postgres) — database access, schema mirrors the SketchFlow Prisma
  schema for the models this API owns
- **Redis** — optional shared Pub/Sub fan-out for collaboration across
  backend instances
- **utoipa** + **utoipa-swagger-ui** — OpenAPI spec generation and Swagger UI
- **jsonwebtoken** + **argon2** — session cookies (JWT) and password hashing
- **reqwest** — Razorpay and Paddle HTTP clients
- **aws-sdk-s3** — image and avatar storage in S3-compatible object stores,
  including local Silo
- **printpdf** — invoice PDF generation

## Getting started

### Docker Compose (local development)

With Docker Desktop running, execute these commands from this backend directory:

```bash
docker compose up -d --wait --wait-timeout 120 silo
docker compose --profile setup run --rm silo-init
docker compose up --build -d --wait --wait-timeout 120 backend
curl --fail http://localhost:8080/health
docker compose logs -f backend
```

The first build compiles Rust dependencies and can take several minutes. Compose
starts PostgreSQL 16, Redis 7, and Silo, then creates the asset bucket before
starting the API. The API automatically applies its embedded SQL migrations on
startup; you do not need Rust or `sqlx-cli` installed on your host.

- API: `http://localhost:8080`
- Swagger UI: `http://localhost:8080/docs`
- Silo console: `http://localhost:9001`
- WebSocket: `ws://localhost:8080/api/boards/{boardId}/collaboration`
- PostgreSQL data, Silo objects, and fallback uploads persist in named Docker
  volumes. The existing `minio_data` volume is retained for compatible object
  data when switching from MinIO.
- PostgreSQL, Redis, and Silo's S3 API are internal to the Compose network;
  the API and Silo console are published only on localhost.

No `.env` file is required. This setup intentionally uses a **separate local
database**, not the Next.js app's Neon database. Existing Neon users and boards
will not appear in it. The backend's migrations use a separate, lowercase SQL
schema; do not point them at the Next.js database without a reviewed migration
and authentication integration plan.

Compose reads optional `JWT_SECRET`, `JWT_SESSION_DAYS`, `FRONTEND_BASE_URL`,
`GOOGLE_CLIENT_ID`, `GOOGLE_CLIENT_SECRET`, `GITHUB_CLIENT_ID`,
`GITHUB_CLIENT_SECRET`, `CORS_ALLOWED_ORIGINS`, `BACKEND_PORT`,
`PAYMENT_GATEWAY`, `PADDLE_ENV`, `PADDLE_API_KEY`, `PADDLE_CLIENT_TOKEN`,
`PADDLE_WEBHOOK_SECRET`, `PADDLE_PRICE_ID_MONTHLY`, `PADDLE_PRICE_ID_YEARLY`,
`PADDLE_PRICE_ID_LIFETIME`, `S3_BUCKET`, `S3_REGION`,
`S3_PUBLIC_ENDPOINT_URL`, `S3_ACCESS_KEY_ID`, `S3_SECRET_ACCESS_KEY`,
`EMAIL_DELIVERY`, `EMAIL_FROM`, `EMAIL_REPLY_TO`, `SES_REGION`,
`SES_ACCESS_KEY_ID`, `SES_SECRET_ACCESS_KEY`, and `RUST_LOG` values from your
shell or backend `.env`. Compose defaults `EMAIL_DELIVERY` to `log`, so welcome
and password reset emails (with their reset links) are written to the backend
log instead of being sent. It deliberately ignores
`DATABASE_URL` and
`REDIS_URL` there and uses the local services instead. The Compose backend
connects to Silo at `http://silo:9000`. The development database password,
Silo credentials, and default JWT secret are **local-only defaults**, not
production configuration.

If port 8080 is already occupied:

```bash
BACKEND_PORT=8081 docker compose up --build -d --wait --wait-timeout 120
curl --fail http://localhost:8081/health
```

To stop the stack while retaining users, boards, and uploads:

```bash
docker compose down
```

Do not add `--volumes` unless you intend to permanently delete the local
database and uploaded files. After editing Rust code, run the `up --build`
command again to rebuild and restart the API.

The React development server can reach this API at `http://localhost:8080`
through its `/api` proxy. Register and sign in against this local API; the
separate local database does not contain accounts from the production app.
Expo web origins at `http://localhost:8081` and `http://localhost:8082` are
also allowed for local development. If the frontend uses a different origin,
add that exact origin to `CORS_ALLOWED_ORIGINS` and restart the backend.

Google and GitHub sign-in use the Rust API. Set each provider's client ID and
client secret (`GOOGLE_CLIENT_ID`, `GOOGLE_CLIENT_SECRET`, `GITHUB_CLIENT_ID`,
and `GITHUB_CLIENT_SECRET`) plus `FRONTEND_BASE_URL` in the backend environment.
Register `http://localhost:8080/api/auth/google/callback` as the Google
authorized redirect URI and `http://localhost:8080/api/auth/github/callback`
as the GitHub OAuth App callback URL. The API requires a verified email from
each provider (GitHub's verified primary email) and issues the same HTTP-only
session cookie used by password sign-in. Existing email/password accounts are
not automatically linked; sign in with the existing method to avoid silently
merging identities.

### Local Silo

```bash
docker compose up -d --wait --wait-timeout 120 silo
docker compose --profile setup run --rm silo-init
```

Silo is a MinIO-compatible S3 server maintained by PGSTY. Compose pins the
`RELEASE.2026-10-26T00-00-00Z` image, persists data in the existing
`minio_data` volume, and creates the `sketchflow-assets` bucket automatically.
Open `http://localhost:9001` and sign in with the local credentials
`sketchflow` / `local-silo-development-only`. These credentials are for local
development only. The S3 API is available at `http://localhost:9000`; Cargo-run
backends use that address, while the Compose backend uses `http://silo:9000`.

### Run directly with Cargo

```bash
cp .env.example .env
# edit .env with your Postgres URL, JWT secret, Razorpay keys, etc.
# set REDIS_URL to enable cross-instance collaboration fan-out

# start Postgres (example using Docker)
docker run --name sketchflow-db -e POSTGRES_USER=sketchflow \
  -e POSTGRES_PASSWORD=sketchflow -e POSTGRES_DB=sketchflow \
  -p 5432:5432 -d postgres:16

# start Silo and create the configured asset bucket
docker compose up -d --wait --wait-timeout 120 silo
docker compose --profile setup run --rm silo-init

# run migrations
cargo install sqlx-cli --no-default-features --features rustls,postgres
sqlx migrate run

# start the server
cargo run
```

The server listens on `http://localhost:8080` by default.

- Health check: `GET /health`
- Swagger UI: `GET /docs`
- OpenAPI JSON: `GET /api-docs/openapi.json`

For end-to-end local payment testing, see
[Test Paddle Sandbox Locally](docs/paddle-sandbox-local-testing.md).

## Endpoints

| Area | Routes |
|---|---|
| Auth | `POST /api/auth/register`, `POST /api/auth/login`, `POST /api/auth/logout`, `GET /api/auth/session` |
| Billing | `POST /api/create-order`, `POST /api/verify-payment`, `POST /api/paddle/verify-payment`, `POST /api/paddle/webhook` |
| Profile | `POST /api/profile/avatar`, `DELETE /api/profile/avatar` |
| Uploads | `POST /api/uploads/presign`, `POST /api/uploads/{assetId}/complete`, `POST /api/uploads/{assetId}/abort`, `GET /api/uploads/{assetId}` |
| Notifications | `GET /api/notifications`, `GET /api/notifications/unread-count`, `PATCH /api/notifications/{notificationId}`, `POST /api/notifications/read-all` |
| Collaboration | `GET /api/boards/{boardId}/snapshot`, `GET /api/boards/{boardId}/collaboration` (WebSocket) |
| MCP | `POST /api/mcp`, OAuth discovery, registration, authorization, token, and grant routes |
| Invoices | `GET /billing/{invoiceId}/pdf` |

### Collaboration Follow mode

The versioned collaboration presence message carries `followingUserId` and
optional scene-space `bounds` (`x1`, `y1`, `x2`, `y2`). The backend retains the
latest bounds per active presence, but relays bounds only to current followers;
new followers receive the cached bounds immediately. Bounds are throttled by
the UI to about 15 updates per second and never include raw camera pan/zoom.
Follow relationships are ephemeral, cycles are rejected, and disconnects or
leader departures remove the relationship without changing the follower's
current viewport.

### Built-in templates

Built-in canvas templates are defined in
[`src/data/builtin-templates.json`](src/data/builtin-templates.json). Add a
unique template ID, name, category, description, `thumbnail: "generated"`, and
an `elements` array using the SketchFlow element schema. Keep shapes and labels
as separate editable elements, and use arrow elements for connectors. Built-in
previews are rendered from those elements by the UI; update the catalog count
assertions in `src/routes/dashboard_tests.rs` when adding templates, then run
`cargo test actual_builtins_remint_ids_and_bindings`.

Saving a board as a template keeps it private for personal boards and shares it
with workspace members when the source board belongs to a workspace. Workspace
owners and admins can delete shared templates; workspace membership and plan
eligibility are checked by the API.

### MCP canvas agents

The backend exposes a remote MCP Streamable HTTP endpoint at
`POST /api/mcp`. OAuth clients can discover its protected-resource metadata at
`/.well-known/oauth-protected-resource/api/mcp` and authorization-server
metadata at `/.well-known/oauth-authorization-server`. Public clients register
at `POST /api/mcp/oauth/register`, then use authorization-code flow with PKCE
through `/api/mcp/oauth/authorize` and `/api/mcp/oauth/token`. Set
`PUBLIC_BASE_URL` to the externally reachable backend URL and
`FRONTEND_BASE_URL` to the SketchFlow sign-in UI. Browser-origin requests must
match `CORS_ALLOWED_ORIGINS`; native clients may omit `Origin`.
For a cross-origin frontend, build the UI with
`REACT_APP_API_BASE_URL` set to the same backend origin as `PUBLIC_BASE_URL`,
so login can safely return to the MCP consent screen.

The available tools are `list_boards`, `get_board`, `create_board`,
`draw_shapes`, `draw_freehand`, `draw_connector`, `add_text`, `add_image`,
`create_frame`, `update_elements`, `delete_elements`, `group_elements`,
`ungroup_elements`, `get_presentation`, and `set_presentation`. Every call
checks the user's current board role; `create_board` requires `boards:write`
and applies the same workspace membership checks as creating a board from the
dashboard. Read tools require `boards:read`; writes additionally require the
user to explicitly approve `boards:write` on the consent page and have editor
access to that board. Mutations are limited to canvas elements and the board's
slides, and use the same schema, revision checks, persistence, and live
collaboration broadcast as other editor operations. Pass the current
`baseRevision` from `get_board` and a stable `clientOperationId` per mutation;
reuse that ID only when retrying the same operation. Conflicting revisions are returned as tool errors and require
the client to reread the board before retrying.

Frames follow the editor's rules: a new frame takes in the unlocked elements
lying fully inside it, new or moved elements join the innermost frame under
their centre, moving a frame moves its children, and deleting a frame releases
its unlocked children. A frame with locked children cannot be moved by an
agent.

`add_image` takes a public URL or base64 data. The server fetches URLs itself,
so the fetch only allows http and https on default ports, refuses any host
that resolves to a loopback, private, link-local, shared or other non-public
address (including cloud metadata endpoints), pins the connection to the
checked addresses, re-checks every redirect (at most three), and stops reading
at the board owner's image size limit. The bytes must be PNG, JPEG, GIF or
WebP by file signature; SVG is refused. Images count toward the board's image
limit and are stored like uploaded images.

Users can revoke active agent grants through the authenticated
`GET /api/mcp/oauth/grants` and `DELETE /api/mcp/oauth/grants/{grantId}`
routes. Access tokens last one hour and are not browser session cookies; the
token endpoint also issues 30-day refresh tokens, rotated on every use.
Presenting an already-used refresh token revokes the whole grant. Clients may
register `authorization_code` with or without `refresh_token`, and may omit
`scope` (defaults to both scopes; write still needs explicit consent) and
`resource` (must name this server when sent).

Notification routes require the signed-in `sketchflow_session` cookie and
return private, non-cacheable responses. The list endpoint accepts
`filter=all|unread`, `limit=1..50` (default `20`), and an opaque `cursor`;
it returns `items`, `nextCursor`, `unreadCount`, and `readAllBefore`.
`PATCH /api/notifications/{notificationId}` marks one accessible notification
read. `POST /api/notifications/read-all` accepts
`{"readAllBefore":"<notification-id>"}` and marks only notifications up to
that stable boundary, leaving newer arrivals unread. Notifications are hidden
when the recipient no longer has access to their board or workspace.
Board comments notify the board owner, replies notify the root author and
previous thread participants, and newly added comment reactions notify the
comment author. Removing a reaction does not create a notification.

The collaboration WebSocket requires the existing `sketchflow_session` cookie
and an `Origin` listed in `CORS_ALLOWED_ORIGINS`. It sends an initial
`connected` event and a revisioned `snapshot`. All JSON messages have
`protocolVersion: 1`. Clients submit
`{"type":"apply_operation","protocolVersion":1,"clientOperationId":"...","batch":{"upserts":[...],"deletedIds":[]}}`
messages; the backend validates and atomically persists each operation,
assigns its board revision, and broadcasts `operation_applied` to the board.
Retries with the same actor and operation ID are idempotent while the
operation remains in the latest 1,000-operation history for that board. A
client can send `presence` messages containing a cursor and selected element
IDs; those events are transient and are never stored. Editors can also send
`preview` messages with a monotonically increasing connection-local sequence
and an incremental element batch. Preview batches are bounded to 500 upserts
and 500 deletions, are broadcast without database writes, and are replaced by
the next preview from that connection. An empty preview batch clears its
current preview. Committed operations remain the only source of persisted
document state.

The WebSocket message shapes are:

| Direction | `type` | Fields |
|---|---|---|
| Server | `connected` | `boardId`, `connectionId`, `role` |
| Server | `snapshot` | `boardId`, `revision`, `elements` |
| Client | `apply_operation` | `clientOperationId`, `batch: { upserts, deletedIds }` |
| Server | `operation_applied` | `revision`, `clientOperationId`, `actorId`, `batch` |
| Client | `preview` | `sequence`, `batch: { upserts, deletedIds }` |
| Server | `preview_updated` | `connectionId`, `userId`, `sequence`, `batch` |
| Client | `presence` | optional `cursor: { x, y }`, `selectedIds` |
| Server | `presence_joined` | `connectionId`, `userId`, `name`, `image` |
| Server | `presence_updated` | `connectionId`, `userId`, `cursor`, `selectedIds` |
| Server | `presence_left` | `connectionId`, `userId` |
| Client | `ping` | no additional fields |
| Server | `pong` | no additional fields |
| Server | `error` | `message` |
| Server | `resync_required` | reconnect and fetch a fresh snapshot |

All client messages include `protocolVersion: 1`. For example:

```json
{
  "type": "presence",
  "protocolVersion": 1,
  "cursor": { "x": 120, "y": 80 },
  "selectedIds": ["element-id"]
}
```
Connections are limited to 60 JSON messages per second and 1 MiB per message.
The client sends application heartbeats every 20 seconds; the server closes
connections with no inbound activity for 60 seconds so presence is cleaned up.
Board access is periodically revalidated while the socket remains open.

Owners and editors can submit document changes. Viewers can receive snapshots
and presence but cannot edit. Simultaneous edits are ordered by the backend;
the last accepted update to a given element wins.

Set `REDIS_URL` to a Redis connection URL to enable shared Pub/Sub fan-out;
`rediss://` URLs use TLS. All backend instances must use the same Redis service
and channel. When Redis is unset, collaboration uses in-process fan-out and
requires a single backend instance. Redis Pub/Sub is transient rather than
durable: Postgres remains authoritative, and clients must honor
`resync_required` or a revision gap by fetching a fresh snapshot. Redis is
required at startup when `REDIS_URL` is configured; subscriber connections
retry after runtime disconnections.

Canvas edits made through the existing Next.js server actions do not produce
collaboration operations. Enable collaborative editing only after clients
write through this backend, or after all legacy write paths have been updated
to participate in its revision and broadcast flow.

Board images upload directly from the browser to a private S3-compatible
`S3_BUCKET` using short-lived presigned PUT URLs. The API checks the user's
board role and plan limits, verifies completed objects with S3 `HeadObject` and
image signatures, and stores upload status in PostgreSQL. Board-image downloads
require viewer access to the associated board. Configure S3 CORS to allow
`PUT` from each frontend origin and the signed request headers; keep the bucket
private. Set `S3_REGION`, credentials, and optionally `S3_ENDPOINT_URL` for
services such as Silo. Set `S3_PUBLIC_ENDPOINT_URL` only when the endpoint
embedded in the presigned URL must differ from the backend's S3 endpoint.
Custom endpoints use path-style bucket addressing.

Avatars continue to use the backend upload endpoint and can fall back to local
`ASSET_STORAGE_DIR` when S3 is not configured. For local development, Compose
configures Silo and its browser-upload CORS policy automatically. The Compose
backend uses `http://silo:9000`; a Cargo-hosted API uses
`http://localhost:9000` from `.env.example`. The API periodically removes
expired, failed, and abandoned uploads, including completed board images that
were not attached to an image element within 24 hours.

`POST /api/create-order` uses `PAYMENT_GATEWAY` (`razorpay` by default, or
`paddle`). Razorpay keeps the existing order/verification flow. Paddle returns
`transactionId`, `clientToken`, and `environment`; the frontend confirms the
checkout with Paddle, then calls `/api/paddle/verify-payment`. Configure the
Paddle environment, API key, client token, webhook secret, and one-time USD
price IDs with `PADDLE_*` variables. Paddle's monthly/yearly USD prices must
match the INR plan amounts converted to USD cents, as done by the SketchFlow
checkout.

Cashfree payment endpoints are intentionally not implemented in this backend.
The app's Auth.js provider/callback endpoints are likewise not replicated;
this service exposes its own register, login, logout, and session routes.

### Endpoint gaps addressed

Compared with the app's payment routes, the backend now supports Paddle
transaction creation through `POST /api/create-order`, transaction verification
through `POST /api/paddle/verify-payment`, and signed completion webhooks through
`POST /api/paddle/webhook`. Cashfree routes remain intentionally excluded.

## Development

```bash
cargo build
cargo test
cargo fmt
cargo clippy
```

### Build a Linux deployment artifact

The **Build Linux release** GitHub Actions workflow builds the release
executable on Ubuntu 22.04 for x86_64. It runs for pull requests and pushes to
`main`, and can also be started manually from the repository's Actions tab. A
successful run publishes the `sketchflow-backend-linux-x86_64` artifact for 14
days.

Download and extract the artifact, then copy the executable to the EC2
instance. For example, from the machine where the artifact was downloaded:

```bash
scp -i /path/to/key.pem sketchflow-backend \
  ubuntu@YOUR_EC2_IP:~/sketchflow-backend/sketchflow-backend
```

On EC2, run the executable from the backend directory so it can read the
instance's existing `.env` file:

```bash
cd ~/sketchflow-backend
chmod +x ./sketchflow-backend
./sketchflow-backend
```

This artifact is for x86_64 Linux instances, such as the EC2 T3 family. Check
the instance architecture with `uname -m` before deployment. Keep runtime
secrets in the EC2 environment; the build workflow does not require or upload
the `.env` file. Deploy artifacts only from trusted workflow runs.

## Email (Amazon SES)

New accounts get a welcome email, and `/api/auth/password-reset/request` and
`/api/auth/password-reset/confirm` implement password reset by email. Mail is
sent through the SES v2 API from `EMAIL_FROM`
(default `SketchFlow <help@sketchflow.online>`).

For production:

1. Verify the `sketchflow.online` domain (or `help@sketchflow.online`) as an
   SES identity in `SES_REGION`, with DKIM, and request production access so
   SES can send to any address. The domain is verified in Asia Pacific
   (Sydney), so set `SES_REGION=ap-southeast-2`: without it the backend
   falls back to `AWS_REGION`, where the domain may not be verified.
2. Let the backend call `ses:SendEmail`: give the EC2 instance role
   that permission, or set `SES_ACCESS_KEY_ID` / `SES_SECRET_ACCESS_KEY`.
3. Set `EMAIL_DELIVERY=ses` (the default outside Compose) and
   `FRONTEND_BASE_URL`, which reset links point at.

Reset links work once and expire after 60 minutes. Only a SHA-256 hash of each
token is stored, each account gets at most 3 reset emails an hour, and the
request endpoint answers the same whether or not the email has an account.
Completing a reset signs out every existing session.
