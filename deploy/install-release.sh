#!/usr/bin/env bash
# Installs the release next to this script and restarts the API. Runs as root
# on the server, started by the deploy job in .github/workflows/build-linux.yml.
#
#   install-release.sh <release-id>
#
# Backs up the database first if the release has new migrations. If the new
# version doesn't become healthy, puts the previous one back and exits 1.
set -Eeuo pipefail

RELEASE_ID="${1:?usage: install-release.sh <release-id>}"
SOURCE="$(cd "$(dirname "$0")" && pwd)"
TARGET=/opt/sketchflow-backend
SERVICE=sketchflow-backend
ENV_FILE=/etc/sketchflow-backend.env
BACKUPS=/var/backups/sketchflow-backend
HEALTH_URL=http://127.0.0.1:8080/health
HEALTH_TIMEOUT="${HEALTH_TIMEOUT:-120}"
KEEP_RELEASES=5
KEEP_BACKUPS=10

[[ "$RELEASE_ID" =~ ^git-[0-9a-f]+-[0-9]+-[0-9]+$ ]] || {
  echo "Not a release id: $RELEASE_ID" >&2
  exit 1
}

exec 9>/run/lock/sketchflow-backend-deploy.lock
flock -w 300 9 || { echo "Another deployment is still running." >&2; exit 1; }

PREVIOUS="$(readlink -f "$TARGET/current")"
[[ -x "$PREVIOUS/sketchflow-backend" ]] || {
  echo "Can't find the release that's running now; nothing was changed." >&2
  exit 1
}

# Gives psql and pg_dump the API's database through PG* variables, so the
# password never shows up in the process list or in the output.
load_database_env() {
  local pair
  while IFS= read -r -d '' pair; do
    export "${pair?}"
  done < <(python3 - "$ENV_FILE" <<'PY'
import sys
from urllib.parse import parse_qsl, unquote, urlsplit

url = ""
for line in open(sys.argv[1]):
    if line.startswith("DATABASE_URL="):
        url = line.split("=", 1)[1].strip().strip("\"'")
parts = urlsplit(url)
query = dict(parse_qsl(parts.query))
values = {
    "PGHOST": parts.hostname,
    "PGPORT": parts.port,
    "PGUSER": unquote(parts.username or ""),
    "PGPASSWORD": unquote(parts.password or ""),
    "PGDATABASE": unquote(parts.path.lstrip("/")),
    "PGSSLMODE": query.get("sslmode") or query.get("ssl-mode"),
    "PGSSLROOTCERT": query.get("sslrootcert"),
}
for name, value in values.items():
    if value:
        sys.stdout.write(f"{name}={value}\0")
PY
  )
  [[ -n "${PGHOST:-}" && -n "${PGDATABASE:-}" ]] || {
    echo "Couldn't read DATABASE_URL from $ENV_FILE." >&2
    return 1
  }
}

back_up_if_migrating() {
  local newest applied file
  newest="$(cat "$SOURCE/newest-migration")"
  [[ "$newest" =~ ^[0-9]+$ ]] || { echo "Bad newest-migration file." >&2; return 1; }
  applied="$(psql -XAtqc 'SELECT coalesce(max(version), 0) FROM _sqlx_migrations WHERE success')"
  if (( 10#$newest <= applied )); then
    echo "No new migrations (database is at $applied)."
    return
  fi
  install -d -m 0700 "$BACKUPS"
  file="$BACKUPS/$(date -u +%Y%m%dT%H%M%SZ)-before-$newest.dump"
  echo "New migrations ($applied -> $((10#$newest))): backing up to $file"
  (umask 077 && pg_dump -Fc -f "$file.partial")
  mv "$file.partial" "$file"
  # Names start with the time, so they sort oldest first.
  find "$BACKUPS" -maxdepth 1 -name '*.dump' | sort | head -n "-$KEEP_BACKUPS" | xargs -r rm -f --
}

activate() {
  ln -sfn "$1" "$TARGET/current.next"
  mv -Tf "$TARGET/current.next" "$TARGET/current"
  systemctl reset-failed "$SERVICE" 2>/dev/null || true
  systemctl restart "$SERVICE" || true
}

# Healthy means this release's own process answers, not one left over.
healthy() {
  local deadline=$((SECONDS + HEALTH_TIMEOUT)) pid
  while (( SECONDS < deadline )); do
    pid="$(systemctl show "$SERVICE" -p MainPID --value || true)"
    if [[ "$(readlink "/proc/${pid:-0}/exe" 2>/dev/null)" == "$1/sketchflow-backend" ]] &&
      curl -fsS --max-time 5 -o /dev/null "$HEALTH_URL" 2>/dev/null; then
      return 0
    fi
    sleep 2
  done
  return 1
}

load_database_env
back_up_if_migrating

RELEASE="$TARGET/releases/$RELEASE_ID"
install -d -o root -g root -m 0755 "$RELEASE"
install -o root -g root -m 0755 "$SOURCE/sketchflow-backend" "$RELEASE/sketchflow-backend"

echo "Switching from $(basename "$PREVIOUS") to $RELEASE_ID"
activate "$RELEASE"
if ! healthy "$RELEASE"; then
  echo "$RELEASE_ID didn't become healthy. Its last log lines:" >&2
  journalctl -u "$SERVICE" -n 30 --no-pager >&2 || true
  echo "Going back to $(basename "$PREVIOUS")" >&2
  activate "$PREVIOUS"
  if healthy "$PREVIOUS"; then
    echo "The previous release is running again." >&2
  else
    echo "THE PREVIOUS RELEASE ISN'T HEALTHY EITHER. The API is down." >&2
  fi
  exit 1
fi
echo "$RELEASE_ID is live."

# Only releases this script made; manual ones are left alone.
find "$TARGET/releases" -mindepth 1 -maxdepth 1 -type d -name 'git-*' -printf '%T@ %p\n' |
  sort -rn | cut -d' ' -f2- | tail -n "+$((KEEP_RELEASES + 1))" |
  while IFS= read -r old; do
    [[ "$old" == "$RELEASE" || "$old" == "$PREVIOUS" ]] || rm -rf -- "$old"
  done
