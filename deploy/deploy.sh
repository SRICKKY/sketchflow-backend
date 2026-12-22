#!/usr/bin/env bash
# Sends a built binary to the server and installs it. Runs in GitHub Actions,
# signed in to AWS as the deploy role.
#
#   deploy.sh <binary> <release-id>
set -euo pipefail

BINARY="$1"
RELEASE_ID="$2"
: "${AWS_REGION:?}" "${DEPLOY_BUCKET:?}" "${EC2_INSTANCE_ID:?}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

mkdir "$WORK/release"
install -m 0755 "$BINARY" "$WORK/release/sketchflow-backend"
install -m 0755 "$ROOT/deploy/install-release.sh" "$WORK/release/"
find "$ROOT/migrations" -name '*.sql' -exec basename {} \; | cut -d_ -f1 | sort -n | tail -1 \
  > "$WORK/release/newest-migration"
tar -C "$WORK/release" -czf "$WORK/release.tar.gz" .
SHA256="$(sha256sum "$WORK/release.tar.gz" | cut -d' ' -f1)"

OBJECT="s3://$DEPLOY_BUCKET/releases/$RELEASE_ID.tar.gz"
aws s3 cp --only-show-errors "$WORK/release.tar.gz" "$OBJECT"
URL="$(aws s3 presign "$OBJECT" --expires-in 900)"

# The signed URL has no quotes in it: S3 percent-encodes everything it adds.
jq -n --arg url "$URL" --arg sha "$SHA256" --arg id "$RELEASE_ID" '{
  executionTimeout: ["900"],
  commands: [
    "set -eu",
    "work=$(mktemp -d /var/tmp/sketchflow-deploy.XXXXXX)",
    "trap \"rm -rf $work\" EXIT",
    "cd \"$work\"",
    "curl -fsS --retry 3 -o release.tar.gz \u0027\($url)\u0027",
    "echo \"\($sha)  release.tar.gz\" | sha256sum -c --quiet",
    "tar -xzf release.tar.gz",
    "bash ./install-release.sh \($id)"
  ]
}' > "$WORK/parameters.json"

COMMAND_ID="$(aws ssm send-command \
  --document-name AWS-RunShellScript \
  --instance-ids "$EC2_INSTANCE_ID" \
  --comment "Deploy $RELEASE_ID" \
  --timeout-seconds 120 \
  --parameters "file://$WORK/parameters.json" \
  --query Command.CommandId --output text)"
echo "Installing on the server (SSM command $COMMAND_ID)"

STATUS=Pending
for _ in $(seq 1 200); do
  sleep 5
  # Not found for the first moment after sending.
  aws ssm get-command-invocation --command-id "$COMMAND_ID" \
    --instance-id "$EC2_INSTANCE_ID" --output json > "$WORK/result.json" 2>"$WORK/error" || {
    grep -q InvocationDoesNotExist "$WORK/error" || cat "$WORK/error" >&2
    continue
  }
  STATUS="$(jq -r .Status "$WORK/result.json")"
  case "$STATUS" in
    Pending | InProgress | Delayed) ;;
    *) break ;;
  esac
done
if [[ -s "$WORK/result.json" ]]; then
  jq -r '.StandardOutputContent, .StandardErrorContent' "$WORK/result.json"
fi
echo "Result: $STATUS"
[[ "$STATUS" == Success ]]
