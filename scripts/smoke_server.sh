#!/usr/bin/env bash
# Post-start application smoke gate for one Tofu server.
#
# A live process is not a working application: `/` can return the sign-in page,
# the Vite entry can be missing, or a Settings route can be absent. This gate
# fails before a release is marked ready when any of those is true.
#
# Usage: scripts/smoke_server.sh [BASE_URL]
#   BASE_URL defaults to http://127.0.0.1:${PORT:-15000}
set -euo pipefail

BASE="${1:-http://127.0.0.1:${PORT:-15000}}"
BASE="${BASE%/}"

# The scratch root is the caller's business only while it is USABLE. A gate run
# from a deploy that inherited a per-task TMPDIR (a Worker's engine sandbox, whose
# `data/scratch/engine-<pid>-<n>/…` directory is removed at teardown) used to die
# here on `mktemp` with a bare "No such file or directory", which killed the
# deploy with nothing recorded. Say what is wrong, name TMPDIR, and exit 78
# (EX_CONFIG) — distinct from 1, which means a check against the server failed:
# 1 says "the application is broken", 78 says "this gate could not run at all".
SCRATCH="${TMPDIR:-/tmp}"
if [ ! -d "$SCRATCH" ]; then
    printf 'smoke gate: TMPDIR=%s is not a directory, so no scratch directory can be created; set TMPDIR to a writable directory (or unset it to use /tmp)\n' "$SCRATCH" >&2
    exit 78
fi
if [ ! -w "$SCRATCH" ]; then
    printf 'smoke gate: TMPDIR=%s is not writable, so no scratch directory can be created; set TMPDIR to a writable directory (or unset it to use /tmp)\n' "$SCRATCH" >&2
    exit 78
fi
if ! WORK="$(mktemp -d "$SCRATCH/tofu-smoke.XXXXXX" 2>/dev/null)" || [ -z "$WORK" ]; then
    printf 'smoke gate: TMPDIR=%s is not usable: mktemp -d failed there, so the gate cannot run; set TMPDIR to a writable directory (or unset it to use /tmp)\n' "$SCRATCH" >&2
    exit 78
fi
trap 'rm -rf "$WORK"' EXIT
FAILED=0

say() { printf '%s %s\n' "$(date +%H:%M:%S)" "$*"; }
fail() { say "FAIL: $*"; FAILED=1; }

# request PATH OUTFILE -> HTTP status (000 on transport failure)
request() {
    local code
    code="$(curl -sS -m 10 -o "$2" -w '%{http_code}' "$BASE$1" 2>/dev/null)" || code="000"
    printf '%s' "$code"
}

# A Settings API route is present when the server answers anything except
# "route not found" or a server error. 401/403 still prove the route exists and
# authorization is doing its job.
route_exists() {
    local path="$1" code
    code="$(request "$path" "$WORK/body")"
    case "$code" in
        2??|401|403) return 0 ;;
        *) fail "GET $path -> HTTP $code"; return 1 ;;
    esac
}

code="$(request /api/health "$WORK/health")"
if [ "$code" != "200" ] || ! grep -q '"ok":true' "$WORK/health"; then
    fail "GET /api/health -> HTTP $code without ok=true"
fi

code="$(request /api/ready "$WORK/ready")"
if [ "$code" != "200" ] || ! grep -q '"ready":true' "$WORK/ready"; then
    fail "GET /api/ready -> HTTP $code without ready=true"
fi
if ! grep -q '"checks"' "$WORK/ready"; then
    fail "GET /api/ready has no application checks (stale binary)"
fi

code="$(request / "$WORK/root")"
if [ "$code" != "200" ]; then
    fail "GET / -> HTTP $code"
else
    if ! grep -q 'static/vite/' "$WORK/root"; then
        fail "GET / has no Vite asset"
    fi
    if ! grep -q '<script type="module"' "$WORK/root"; then
        fail "GET / has no module application entry"
    fi
    if grep -Eq 'Sign in required|requires a credential|Frontend build unavailable' "$WORK/root"; then
        fail "GET / returned the login or unavailable shell"
    fi
fi

route_exists /api/v4/server-config
route_exists /api/v4/model-routing

code="$(request /api/v4/auth/mode "$WORK/auth")"
case "$code" in
    2??) : ;;
    *) fail "GET /api/v4/auth/mode -> HTTP $code" ;;
esac

if [ "$FAILED" -ne 0 ]; then
    say "smoke gate failed for $BASE"
    exit 1
fi
say "smoke gate passed: health, ready, app shell, server-config, model-routing, auth-mode"
