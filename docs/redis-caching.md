# Redis usage and API cache policy

`REDIS_URL` is used for cross-instance collaboration Pub/Sub and optional
server-side read caches. Use a secret manager or an untracked environment file
for credentials; never commit the connection URL.

## Read caches

| Data | Key scope | TTL | Freshness behavior |
| --- | --- | --- | --- |
| Dashboard counts | User | 1 hour | Board create, rename, trash, restore, permanent delete, favorite, and collaborator-membership changes invalidate affected users' caches; the next request repopulates them from PostgreSQL. Billing changes invalidate the user's dashboard-count cache. Entitlement decisions and workspace membership are read from PostgreSQL. |
| Owned board list first page (`scope=owned&limit=12`) | User | 60 minutes | Only the unfiltered first page is cached; create, duplicate, rename, delete, restore, and favorite changes invalidate it. The next GET refills it from PostgreSQL. |
| Saved-template list | User and workspace context | 24 hours | The cache is deleted after save, import, and delete operations. Built-in templates ship with the UI and are not cached here. |
| Billing overview | User | Up to 5 hours | Successful payments invalidate it. Active billing entries expire from cache no later than their subscription expiry. |
| Invoice list | User | 5 hours | Successful payments, and renaming or deleting a workspace, invalidate it. The per-workspace invoice list is not cached. |
| Collaboration snapshot elements | Board (one entry per board) | 14 days | Authorization and the board's current revision are checked before a cache hit is used. The entry holds the revision it was read at; after an edit the next read finds it out of date, loads the board from PostgreSQL and overwrites the entry. Boards nobody edits stay cached until the TTL. |
| Dashboard board thumbnails (PNG) | Board (one entry per board) | 14 days | `GET /api/boards/{id}/thumbnail`. Authorization is checked on every request; the entry stores the revision it was drawn at, so an edit makes it stale and the next request draws it again. The browser keeps a thumbnail for 30 days only when the URL carries `?v=` (the board's `updatedAt`). |

## Clearing a user's cached data

Signed-in users can clear their own cached data from the Profile page, at most
5 times in any 24 hours (recorded in the `cache_flushes` table):

| Method / endpoint | Response |
| --- | --- |
| `GET /api/profile/cache` | `{limit, used, remaining, nextAvailableAt}`; `nextAvailableAt` is set only when no clears are left |
| `POST /api/profile/cache/flush` | `{deletedKeys, limit, used, remaining, nextAvailableAt}`; 429 with a user-facing message once the limit is reached |

A clear deletes the caller's keys in the current environment with SCAN and
DEL: dashboard counts, the owned board list, saved templates, the billing
overview and invoices. Board snapshots are per board and checked against the
board's revision, so they are left alone. Per-user keys must end with the user
id, or continue with `:` after it, so that a clear finds them.

Values larger than 1 MiB are not cached. Board snapshots are the largest
entries and live for 14 days, so give the cache an eviction policy that drops
the least recently used keys with a TTL when memory is full (`volatile-lru`,
the ElastiCache default); an evicted snapshot is simply read from PostgreSQL
again. If Redis cache reads or writes fail
after startup, the handler logs a warning and continues with PostgreSQL. With
`REDIS_URL` configured, Redis initialization at startup remains required by
the existing collaboration Pub/Sub setup.

Other board-list query variants, notifications, public-link responses,
authentication, permissions, upgrade quotes, and mutations are not
response-cached. Invoice PDFs retain their existing private `no-store`
behavior, and public responses retain their existing `no-store` behavior.

## Local Compose

Compose always connects the backend to its local Redis service at
`redis://redis:6379`, even if `REDIS_URL` is set in the host environment or
`.env` file. When running the backend outside Compose, set `REDIS_URL` directly
to select a Redis instance. For hosted Redis, use a TLS URL (`rediss://`) and a
rotated credential.
