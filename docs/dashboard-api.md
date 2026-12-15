# Dashboard REST API

These routes use the Rust backend's **lowercase SQL schema**, not the Next.js
Prisma database. Startup runs migrations, including `0003_dashboard.sql` for
saved templates, and `0004_board_list_pagination.sql` for page indexes.
Do not point a test run at Neon or a production database.

Dashboard endpoints require the `sketchflow_session` cookie. Public-link read
endpoints are the exception. JSON requests use `Content-Type: application/json`;
browser requests must include credentials for authenticated calls. Configure
the frontend origin in `CORS_ALLOWED_ORIGINS`. CORS allows PATCH.
DTO property names are camelCase, role values are uppercase, and dates are UTC
RFC 3339 strings. Unless specified otherwise, successful requests return 200.

## DTOs

```ts
type BoardRole = "OWNER" | "EDITOR" | "VIEWER";
type WorkspaceRole = "OWNER" | "ADMIN" | "MEMBER";

interface BoardSummary {
  id: string;
  name: string;
  ownerId: string;
  ownerName: string | null;
  workspaceId: string | null;
  role: BoardRole; // current caller's effective role
  createdAt: string;
  updatedAt: string;
  elementCount: number;
}

interface WorkspaceSummary {
  id: string;
  name: string;
  slug: string;
  role: WorkspaceRole; // current caller's role
}

interface Member<Role = BoardRole | WorkspaceRole> {
  id: string; // MEMBERSHIP ID: use this in member mutation URLs
  userId: string;
  name: string | null;
  email: string;
  image: string | null;
  role: Role;
}

interface TemplateSummary {
  id: string;
  name: string;
  description: string | null;
  category: string;
  builtin: boolean;
  elementCount: number;
}
```

## Dashboard and capabilities

`GET /api/dashboard`, for the active workspace (see "Active workspace" below):

```json
{
  "capabilities": {
    "isPro": false,
    "ownedBoards": 1,
    "maxOwnedBoards": 3,
    "canCreateBoard": true,
    "canSaveTemplates": false
  },
  "activeWorkspace": { "...WorkspaceInfo": "", "role": "OWNER" },
  "workspaces": [],
  "counts": { "favorites": 0, "trash": 0 }
}
```

Plans belong to **workspaces**, not users. `capabilities` describe the active
workspace: `isPro` is true when its `planTier` is `PRO` and its
`billingStatus` is `ACTIVE`, `TRIALING` or `PAST_DUE`. `ownedBoards` counts the
workspace's boards; `maxOwnedBoards` is 3 on Free and `null` on Pro.
`workspaces` lists every workspace the caller belongs to (`WorkspaceSummary`),
including suspended seats. `counts` covers the caller's accessible favorites and
owned boards in Trash.

Free workspaces have **3 boards**, **1 paid seat**, no version history, no AI
drawing (MCP writes), no collections or shared templates and no public links.
Free board owners may still share a board with **two people in total,
including the owner**. Pro workspaces have no board or member cap.

### Active workspace

Every board belongs to a workspace. Each account gets a personal workspace at
sign-up, unless it signed up through an invitation. The active workspace is the
`x-workspace-id` request header when the caller has an active seat there,
otherwise the one last opened (`POST /api/workspaces/{id}/activate`), otherwise
the caller's personal workspace.

Board creation locks the owner row before checking the cap. Membership
mutations lock the resource before checking authorization, uniqueness and caps,
preventing concurrent requests from bypassing limits or owner protections.

## Boards

| Method / endpoint | Request | Response / permission |
| --- | --- | --- |
| `GET /api/boards` | Query below | `{items: BoardSummary[], nextCursor: string \| null}` |
| `POST /api/boards` | `{name?, workspaceId?, templateId?, elements?}` | 201 `BoardSummary`. Send `templateId` or `elements`, not both. `elements` are validated like canvas writes (plan SVG cap, no images) and get fresh ids |
| `GET /api/boards/{id}` | — | `BoardSummary`; viewer or higher |
| `PATCH /api/boards/{id}` | `{name}` | `BoardSummary`; owner only |
| `DELETE /api/boards/{id}` | — | Move to Trash; owner only |
| `POST /api/boards/{id}/duplicate` | `{name?, workspaceId?}` | 201 `BoardSummary`; source viewer or higher |
| `PUT /api/boards/{id}/favorite` | — | Mark favorite; viewer or higher |
| `DELETE /api/boards/{id}/favorite` | — | Remove favorite; viewer or higher |
| `POST /api/trash/{id}/restore` | — | Restore; board owner only |
| `DELETE /api/trash/{id}` | — | Permanently delete a trashed board; owner only |

List query parameters:

- `scope=owned` (default): boards in the active workspace. Each has `locked`:
  true when the workspace is on Free and the board isn't one of the 3 kept
  editable.
- `scope=shared`: personal boards directly shared with the caller, excluding
  caller-owned boards.
- `scope=favorites`: favorite boards the caller can currently access.
- `scope=trash`: caller-owned boards in Trash.
- `collectionId=<id>`: filter caller-owned boards by a private collection.
  Requires collection ownership, and the collection must be in the workspace
  being listed, which must be on Pro.
- `workspaceId=<id>`: list the boards in that workspace instead of the active
  one. Requires an active seat there.
- `q=<text>`: case-insensitive literal substring of the name, trimmed, at most
  200 characters. `%` and `_` are literal characters, not SQL wildcards.

- `limit=<integer>`: page size, default 12, valid range 1–100; invalid values
  return 400.
- `cursor=<opaque token>`: use the previous response's `nextCursor`, unchanged.
  Invalid or malformed cursors return 400.

Lists use descending `(updatedAt, id)` keyset pagination, including search,
shared, favorites, Trash and workspace lists. `nextCursor` is `null` when there
are no more rows.
Keep scope, workspace and search unchanged while loading subsequent pages.
Authorization and all list filters are reapplied on every page; a cursor grants
no access. Cursors encode the timestamp and ID, not an offset. Concurrent edits
can move boards ahead of the current cursor; refresh to see those changes.
`ownerName` is the current nullable owner display name from the users relation.
Category filtering and template search are client-side.

Board names are trimmed and must contain 1–80 characters. The default name is
`Untitled board`, or the selected template's name. A `workspaceId` must name a
workspace where the caller has an active MEMBER, ADMIN or OWNER seat (guests
can't create boards); without it the board goes to the active workspace.
Creating a fourth board on Free returns 402 `UPGRADE_REQUIRED`. Send `{}` for a
default create/duplicate, not an empty body. Templates are private to their
creator.

Creating from a template and duplicating copy the persisted elements, mint
fresh element IDs, and remap grouping, frame and binding references. The copied
document starts at collaboration revision **0**, with no source operation log.
They enforce the recipient owner's image cap (10 free, 100 Pro). They do not
mutate the source board or its revision.

Moving a board to Trash sets `deletedAt` and immediately revokes normal board
access, including collaboration sockets. Trashed boards remain in the owner's
Trash until restored or permanently deleted; they do not automatically expire.
Permanent deletion cascades members, elements, collaboration state, favorites,
collection placement and operation history. It does not delete
unrelated/shared uploaded assets.

`BoardSummary.isFavorite` is private to the caller and can include any
accessible board. Private collections belong to one workspace and only their
owner sees them, not other members. They can contain only boards that the owner
owns in that workspace. Listing and creating act on the workspace in
`x-workspace-id` (or the active one); the other endpoints act on the
collection's own workspace. That workspace must be on Pro. If Pro expires,
collection data is retained but its API remains locked until Pro becomes active
again.

| Method / endpoint | Request | Response / permission |
| --- | --- | --- |
| `GET /api/collections` | — | `{items: PrivateCollection[]}`; active Pro only |
| `POST /api/collections` | `{name}` | 201 `PrivateCollection`; active Pro only |
| `DELETE /api/collections/{id}` | — | `{success:true}`; owner and active Pro only |
| `PUT /api/collections/{id}/boards/{boardId}` | — | Place/move an owned board; active Pro only |
| `DELETE /api/collections/{id}/boards/{boardId}` | — | Remove an owned board; active Pro only |

### Board sharing

| Method / endpoint | Request | Response / permission |
| --- | --- | --- |
| `GET /api/boards/{id}/members` | — | `{items: Member<BoardRole>[]}`; viewer or higher |
| `POST /api/boards/{id}/members` | `{email, role:"EDITOR"\|"VIEWER"}` | 201 `Member`; owner only |
| `PATCH /api/boards/{id}/members/{memberId}` | `{role:"EDITOR"\|"VIEWER"}` | `Member`; owner only |
| `DELETE /api/boards/{id}/members/{memberId}` | — | `{success:true}`; owner only |

Email is trimmed and lowercased. The invitee must already have a SketchFlow
account. Adding an existing member returns 409. The owner cannot be removed,
demoted, or assigned via these endpoints. A membership ID from another board
returns 404. Workspace-derived access is not a direct board membership:
removing a direct board grant does not remove an independent workspace grant.

Existing collaboration authorization is preserved: a direct board grant or
board ownership continues to resolve independently of workspace fallback.
Workspace fallback requires active Pro; OWNER/ADMIN resolve as editor and
MEMBER as viewer. Workspace membership grants no ability to delete someone
else's board or manage its direct membership.

### Public board links

| Method / endpoint | Request | Response / permission |
| --- | --- | --- |
| `GET /api/boards/{id}/public-link` | — | `{enabled:boolean, token:string \| null}`; board owner |
| `PUT /api/boards/{id}/public-link` | — | `{enabled:true, token:string}`; active Pro board owner |
| `DELETE /api/boards/{id}/public-link` | — | `{enabled:false, token:null}`; board owner |
| `GET /api/public/boards/{id}/{token}` | — | `{id, name, elements, comments}`; no session required |
| `GET /api/public/boards/{id}/{token}/assets/{assetId}` | — | Board-referenced image asset; no session required |

Enabling creates a link for the board owner. The opaque token is derived from
a server secret and a random database nonce; the raw bearer token is not
stored. Only an active Pro owner can enable a new link. Once enabled, it stays
active until the owner revokes it, including after a Pro downgrade. Owners can
inspect or revoke existing links without an active Pro subscription.

The public response includes canvas elements, comment text, commenter display
names, and reaction totals. It omits commenter IDs/emails, presentation data,
and mutation permissions. Public viewers have no comment/reaction or
presentation endpoints. Public image access is limited to assets currently
referenced by that board. Public responses and assets are not cacheable.

## Templates

| Method / endpoint | Request | Response |
| --- | --- | --- |
| `GET /api/templates` | — | `{items: TemplateSummary[]}`: saved templates only |
| `POST /api/templates` | `{name, description?, elements: SketchElement[]}` | 201 `TemplateSummary`; active Pro only |
| `POST /api/boards/{id}/template` | `{name, description?}` | 201 `TemplateSummary`; board owner and active Pro only |
| `DELETE /api/templates/{id}` | — | `{success:true}`; saved-template creator only |

The list contains the caller's saved templates (newest first). Built-in
templates ship with the UI (`sketchflow-ui/src/data/builtinTemplates.json`);
the UI creates a board from one by sending its `elements` to
`POST /api/boards`, so the API has no built-in catalogue.

Saved templates have `builtin:false` and category `Yours`. Names are 1–80
characters; descriptions at most 200. Blank descriptions normalize to `null`.
Saved templates remain visible/usable/deletable after Pro expires; only saving
requires Pro. Accessing or deleting someone else's saved template returns 404.

Document JSON import is supported by extracting its `elements` array into the
POST body. Elements require unique nonempty IDs (at most 128 bytes) and canvas
types accepted by the collaboration protocol. Templates/copies support at
most 5,000 elements; HTTP JSON bodies use Axum's default 2 MiB limit.

**Not supported:** `appState`, scene/presentation metadata, template previews,
template editing, or external document URLs. Unknown POST fields, including
`appState`, are rejected with 400 rather than silently stored or ignored.
The frontend must explicitly explain that it imports elements only.

## Workspaces

Roles: `OWNER`, `ADMIN`, `MEMBER` and `GUEST`. Owners, admins and members take
a **paid seat**; guests are free and can only view the workspace's boards.
Pro is billed per paid seat through Paddle, and seat changes are prorated
straight away.

| Method / endpoint | Request | Response / minimum role |
| --- | --- | --- |
| `GET /api/workspaces` | — | `{items: WorkspaceSummary[], activeWorkspaceId}` |
| `POST /api/workspaces` | `{name}` | 201 `WorkspaceInfo`; one Free workspace per owner, a second is 402 |
| `GET /api/workspaces/{id}` | — | `{workspace, isPro, role, seats:{used,limit}, boardCount, maxBoards, members}`; any seat |
| `PATCH /api/workspaces/{id}` | `{name}` | `WorkspaceInfo`; ADMIN |
| `DELETE /api/workspaces/{id}` | — | `{success:true}`; OWNER. 409 while a subscription is live: cancel first |
| `POST /api/workspaces/{id}/activate` | — | `{success:true}`; remembers it as the caller's active workspace |
| `GET /api/workspaces/{id}/members` | — | `{items: WorkspaceMember[]}`; any seat |
| `PATCH /api/workspaces/{id}/members/{memberId}` | `{role}` | `WorkspaceMember`; ADMIN (only the owner grants ADMIN) |
| `DELETE /api/workspaces/{id}/members/{memberId}` | — | `{success:true}`; ADMIN |
| `POST /api/workspaces/{id}/leave` | — | `{success:true}`; anyone but the owner |
| `GET /api/workspaces/{id}/invitations` | — | `{items: Invitation[]}`; ADMIN |
| `POST /api/workspaces/{id}/invitations` | `{email, role}` | 201 `{invitation, inviteUrl, seatsUsed}`; ADMIN |
| `DELETE /api/workspaces/{id}/invitations/{invitationId}` | — | `{success:true}`; ADMIN |
| `POST /api/workspaces/{id}/boards/select-active` | `{activeBoardIds}` (1–3) | `{success:true}`; ADMIN, Free only |
| `POST /api/workspaces/{id}/billing/checkout` | `{interval:"MONTH"\|"YEAR"}` | `{transactionId, clientToken, environment}` for Paddle.js; OWNER |
| `POST /api/workspaces/{id}/billing/confirm` | `{transactionId}` | `{isPro}`; OWNER. Called after Paddle's checkout completes: checks the transaction with Paddle and applies the subscription without waiting for the webhook. Safe to repeat; records the first invoice |
| `GET /api/workspaces/{id}/billing/summary` | — | `SeatCosts`; ADMIN+. Price per seat and next renewal. All amounts 0 on Free |
| `GET /api/workspaces/{id}/billing/seat-preview` | — | `SeatCosts`; ADMIN+. What one more Member/Admin would cost (Paddle preview, nothing changes). `chargeNowMinor` 0 when an unused paid seat exists |
| `GET /api/workspaces/{id}/billing/invoices` | — | `Invoice[]`, newest first; ADMIN+. Only payments for this workspace, whoever paid |
| `GET /api/workspaces/{id}/billing/payment-method` | — | `{kind, brand, last4, expiryMonth, expiryYear, updateUrl}`, or `null` without a subscription; ADMIN+. The method of the latest successful payment, read from Paddle. `updateUrl` is sent only to the OWNER and expires, so fetch it when needed |
| `GET /api/workspaces/{id}/billing/interval` | — | `SeatCosts` for the other billing period with the same seats; OWNER. A Paddle preview, nothing changes |
| `POST /api/workspaces/{id}/billing/interval` | `{interval:"MONTH"\|"YEAR"}` | `WorkspaceInfo`; OWNER. Switches now, prorated; a declined payment changes nothing. 409 if it already has that plan, is cancelled or has a failed payment |
| `POST /api/workspaces/{id}/billing/cancel` | — | `{success:true}`; OWNER. Pro runs to the end of the paid period |
| `GET /api/workspaces/{id}/billing/refund` | — | `{eligible, contactSupport, amountMinor, currency, refundableUntil}`; OWNER. What cancelling now would pay back: an annual plan's payments within 15 days of the first one, otherwise `eligible:false`. `contactSupport` when Paddle credit is involved. Nothing changes |
| `POST /api/workspaces/{id}/billing/refund` | — | Same shape; OWNER. Asks Paddle for the refund, then cancels and moves the workspace to Free now. 409 when not eligible. Invoices read `refund pending` until Paddle decides (`adjustment.updated` webhook), then `refunded` or `paid` |
| `POST /api/workspaces/{id}/billing/resume` | — | `{success:true}`; OWNER, before the period ends |
| `GET /api/invitations/{token}` | — | `{workspaceName, inviterName, email, role, status, expired}`; no session needed |
| `POST /api/invitations/{token}/accept` | — | `WorkspaceInfo`; signed in as the invited email |

`SeatCosts` is `{currency, interval: "MONTH"|"YEAR"|null, pricePerSeatMinor, seats, chargeNowMinor, creditMinor, periodTotalMinor, nextChargeMinor, nextBilledAt}`. Amounts are minor units (cents); `pricePerSeatMinor` is before tax, the charges include tax. `creditMinor` is what is left of already paid time after a change, kept by Paddle as credit for later payments. `periodTotalMinor` is the price of a whole period; `nextChargeMinor` is that less any credit.

`GET /api/billing/overview` describes the **active workspace's** plan (`x-workspace-id`), with `workspaceId`, `seats` and `cancelAtPeriodEnd`. `GET /api/billing/workspaces` returns `{items}`: the workspaces the signed-in user owns, each a `WorkspaceInfo` plus `isPro`. `GET /api/billing/invoices` lists the signed-in user's invoices across workspaces: every paid workspace transaction (first payment, renewals, added seats) is recorded once as an invoice for the workspace owner, from the confirm step or Paddle's `transaction.completed` webhook. `GET /api/billing/invoices/{invoiceId}` returns one, to the payer or an ADMIN+ of its workspace. Invoices carry `workspaceId` and `workspaceName` (the id is null, and the name kept, once the workspace is deleted; both are null for payments from before workspace plans) and `billedToName`/`billedToEmail` for the payer.

Workspace names are trimmed, 2–40 characters; slugs are unique and stable on
rename. The owner can't be removed, demoted or leave.

**Seats and invitations.** Inviting a paid role on a Pro workspace adds a seat
to the Paddle subscription at once (prorated), under a row lock on the
workspace so concurrent invites each bill one seat. On Free, only guests can be
invited (402 otherwise). Invitations expire after 7 days and are emailed with a
link to `/invite/{token}`. Signing up with `inviteToken` (email) or
`invite_token` (Google/GitHub start URL) joins that workspace and creates no
personal workspace.

**Billing lifecycle.** Paddle subscription webhooks (`POST /api/webhooks/paddle`)
are idempotent and ordered by event time. `PAST_DUE` keeps Pro on while Paddle
retries; owners and admins get the update-payment link. When the subscription
is canceled the workspace drops to Free without deleting anything: the 3 most
recently edited boards stay editable and the rest are locked (readable,
deletable, not editable), other paid seats are suspended, pending paid
invitations pause, and `requiresBoardSelection` asks an admin to choose the 3
boards. Reactivating restores everything. A daily job sends renewal and
payment reminders; each email is sent once per workspace and period.

## Errors

Errors are JSON `{ "error": "Human-readable explanation." }`, plus `code` for
plan errors the UI acts on:

- 400: malformed JSON/unsupported fields, invalid name/email/role/template data.
- 401: missing, invalid or expired session.
- 402 `UPGRADE_REQUIRED`: the workspace's plan doesn't include this (a fourth
  board, a paid invite on Free, version history, AI drawing, public links,
  collections).
- 403: insufficient role; `SEAT_SUSPENDED` when the caller's seat is paused;
  `BOARD_LOCKED_BY_PLAN` when editing a locked board.
- 404: inaccessible/missing resource, unknown account, or cross-resource member.
- 409: already a member, used or expired invitation, or deleting a workspace
  with a live subscription.
- 500: unexpected database/service failure; details are not exposed.

## Existing read-only board preview

`GET /api/boards/{id}/snapshot` returns:

```ts
{ boardId: string; revision: number; elements: SketchElement[] }
```

It requires viewer access. There is **no** board name, `sceneData`, or `appState`
in this response; fetch `GET /api/boards/{id}` for summary metadata. Existing
snapshot/revision consistency and WebSocket collaboration behavior are retained.

## Tests

`cargo fmt --check`, `cargo check`, and `cargo test` require no database. The
dashboard HTTP integration test is ignored by default. Run it against a
**disposable loopback database whose name ends in `_test`**:

```sh
DATABASE_URL='postgres://USER:PASSWORD@127.0.0.1:PORT/sketchflow_dashboard_test' \
DASHBOARD_TEST_DATABASE_URL='postgres://USER:PASSWORD@127.0.0.1:PORT/sketchflow_dashboard_test' \
cargo test routes::dashboard -- --include-ignored
```

The integration test creates a unique schema, runs migrations there, exercises
authenticated HTTP flows and concurrent cap enforcement, then drops its schema.
It rejects non-loopback hosts and database names without the `_test` suffix.
It never relies on the application's configured database for SQL operations.
