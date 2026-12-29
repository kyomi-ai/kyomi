#!/usr/bin/env bash
# The installer only manages the Postgres setup. Re-running it over a setup
# that uses Redis would download the other compose file and drop Redis, so it
# must refuse (KYO-641), for files written before and after KYO-1062.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DEPLOY="$SCRIPT_DIR/../deploy"
tmpdir="$(mktemp -d)"
trap 'rm -rf "$tmpdir"' EXIT
PASS=0
FAIL=0

pass() { printf '  PASS %s\n' "$1"; PASS=$((PASS + 1)); }
fail() { printf '  FAIL %s\n' "$1"; FAIL=$((FAIL + 1)); }

awk '/^refuse_redis_install\(\) \{/ { copying=1 } copying { print } copying && /^\}/ { exit }' \
    "$DEPLOY/install.sh" > "$tmpdir/guard.sh"

# The lines an install written before KYO-1062 has.
cat > "$tmpdir/old-redis.yml" <<'OLD'
    environment:
      SELF_HOSTED: "true"
      KYOMI_EDITION: enterprise
      REDIS_URL: redis://redis:6379/0
OLD
cat > "$tmpdir/old-postgres.yml" <<'OLD'
    environment:
      SELF_HOSTED: "true"
      KYOMI_EDITION: community
OLD

run_case() {
    local name="$1" compose="$2" expected="$3"
    local dir="$tmpdir/$name"
    mkdir -p "$dir"
    cp "$compose" "$dir/docker-compose.yml"
    local status=0
    INSTALL_DIR="$dir" GUARD="$tmpdir/guard.sh" sh -c '
        set -e
        fatal() { exit 3; }
        . "$GUARD"
        refuse_redis_install
    ' > /dev/null 2>&1 || status=$?
    if [[ "$status" = "$expected" ]]; then
        pass "$name"
    else
        fail "$name: exit $status, expected $expected"
    fi
}

echo 'Running installer Redis guard tests...'
run_case old-redis-install "$tmpdir/old-redis.yml" 3
run_case new-redis-install "$DEPLOY/docker-compose.enterprise.yml" 3
run_case old-postgres-install "$tmpdir/old-postgres.yml" 0
run_case new-postgres-install "$DEPLOY/docker-compose.community.yml" 0
printf '\n%d passed, %d failed\n' "$PASS" "$FAIL"
[[ "$FAIL" -eq 0 ]]
