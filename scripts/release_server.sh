#!/usr/bin/env bash
# Publish one immutable Tofu server release and roll back automatically when
# the restarted worker does not serve the published binary or fails the
# application smoke gate.
#
# Layout:
#   <release-root>/<sha256>/tofu-server
#   <release-root>/<sha256>/manifest.json
#   <release-root>/current -> <sha256>
#
# The manager discovers `data/releases/current/tofu-server` first, and
# supervisor.sh pins the same path, so a published release is the serving
# authority instead of a mutable checkout build output.
#
# Usage:
#   scripts/release_server.sh <tofu-server> [options]
# Options:
#   --release-root DIR     default: <project>/data/releases
#   --project DIR          default: this checkout
#   --supervisor URL       default: http://127.0.0.1:${TOFU_SUPERVISOR_PORT:-15001}
#   --server URL           default: http://127.0.0.1:${PORT:-15000}
#   --source-revision REV  default: git -C <project> rev-parse HEAD
#   --source-clean         record the build source as clean (build came from a
#                          separate clean worktree)
#   --manager BIN          also publish a tofu-manager release and point
#                          manager-current at it
#   --require-clean        refuse when the project has tracked modifications
#   --no-restart           publish the release without restarting the worker
set -euo pipefail

PROJECT="$(cd "$(dirname "$0")/.." && pwd -P)"
ROOT=""
SUPERVISOR="http://127.0.0.1:${TOFU_SUPERVISOR_PORT:-15001}"
SERVER="http://127.0.0.1:${PORT:-15000}"
SOURCE_REVISION=""
SOURCE_CLEAN=0
REQUIRE_CLEAN=0
RESTART=1
BIN=""
MANAGER_BIN=""

usage() {
    sed -n '2,28p' "$0" | sed 's/^# \{0,1\}//'
    exit 2
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --release-root) ROOT="${2:?}"; shift 2 ;;
        --project) PROJECT="${2:?}"; shift 2 ;;
        --supervisor) SUPERVISOR="${2:?}"; shift 2 ;;
        --server) SERVER="${2:?}"; shift 2 ;;
        --source-revision) SOURCE_REVISION="${2:?}"; shift 2 ;;
        --source-clean) SOURCE_CLEAN=1; shift ;;
        --manager) MANAGER_BIN="${2:?}"; shift 2 ;;
        --require-clean) REQUIRE_CLEAN=1; shift ;;
        --no-restart) RESTART=0; shift ;;
        -h|--help) usage ;;
        -*) echo "unknown option: $1" >&2; usage ;;
        *) [ -z "$BIN" ] || { echo "only one binary argument is accepted" >&2; exit 2; }; BIN="$1"; shift ;;
    esac
done

[ -n "$BIN" ] || usage
[ -x "$BIN" ] || { echo "not an executable: $BIN" >&2; exit 2; }
if [ -n "$MANAGER_BIN" ]; then
    [ -x "$MANAGER_BIN" ] || { echo "not an executable: $MANAGER_BIN" >&2; exit 2; }
    MANAGER_BIN="$(readlink -f "$MANAGER_BIN")"
fi
PROJECT="$(cd "$PROJECT" && pwd -P)"
ROOT="${ROOT:-$PROJECT/data/releases}"
SUPERVISOR="${SUPERVISOR%/}"
SERVER="${SERVER%/}"

say() { printf '%s %s\n' "$(date +%H:%M:%S)" "$*"; }
die() { say "ERROR: $*"; exit 1; }

if [ "$REQUIRE_CLEAN" -eq 1 ]; then
    dirty="$(git -C "$PROJECT" status --porcelain --untracked-files=no)"
    [ -z "$dirty" ] || die "refusing a release from a modified checkout:
$dirty"
fi

if [ -z "$SOURCE_REVISION" ]; then
    SOURCE_REVISION="$(git -C "$PROJECT" rev-parse HEAD 2>/dev/null || true)"
fi

SHA="$(sha256sum "$BIN" | awk '{print $1}')"
MANAGER_SHA=""
if [ -n "$MANAGER_BIN" ]; then
    MANAGER_SHA="$(sha256sum "$MANAGER_BIN" | awk '{print $1}')"
fi
REL="$ROOT/$SHA"
mkdir -p "$REL"
if [ ! -x "$REL/tofu-server" ]; then
    cp -p "$BIN" "$REL/tofu-server.new"
    chmod 0755 "$REL/tofu-server.new"
    mv -f "$REL/tofu-server.new" "$REL/tofu-server"
fi

python3 - "$REL/manifest.json" "$SHA" "$SOURCE_REVISION" "$PROJECT" "$BIN" "$SOURCE_CLEAN" "$MANAGER_SHA" <<'PY'
import json
import os
import subprocess
import sys
import time

manifest, sha, revision, project, binary, source_clean, manager_sha = sys.argv[1:8]
if source_clean == "1":
    dirty = False
else:
    try:
        dirty = bool(subprocess.check_output(
            ["git", "-C", project, "status", "--porcelain", "--untracked-files=no"],
            text=True,
        ).strip())
    except Exception:
        dirty = None
document = {
    "sha256": sha,
    "sourceRevision": revision or None,
    "sourceDirty": dirty,
    "binary": binary,
    "publishedAt": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
    "builtAt": time.strftime(
        "%Y-%m-%dT%H:%M:%S%z", time.localtime(os.path.getmtime(binary))
    ),
}
if manager_sha:
    document["managerSha256"] = manager_sha
with open(manifest, "w", encoding="utf-8") as handle:
    json.dump(document, handle, indent=2, sort_keys=True)
    handle.write("\n")
PY

if [ -n "$MANAGER_BIN" ]; then
    MANAGER_REL="$ROOT/manager/$MANAGER_SHA"
    mkdir -p "$MANAGER_REL"
    if [ ! -x "$MANAGER_REL/tofu-manager" ]; then
        cp -p "$MANAGER_BIN" "$MANAGER_REL/tofu-manager.new"
        chmod 0755 "$MANAGER_REL/tofu-manager.new"
        mv -f "$MANAGER_REL/tofu-manager.new" "$MANAGER_REL/tofu-manager"
    fi
    ln -sfn "$MANAGER_REL" "$ROOT/manager-current"
    say "published manager $MANAGER_SHA"
fi

PREVIOUS="$(readlink -f "$ROOT/current" 2>/dev/null || true)"
ln -sfn "$REL" "$ROOT/current"
say "published $SHA (previous ${PREVIOUS:-none})"
if [ "$RESTART" -eq 0 ]; then
    say "release published without restart; current -> $REL"
    exit 0
fi

encoded_project() {
    python3 -c 'import sys, urllib.parse; print(urllib.parse.quote(sys.argv[1], safe=""))' "$PROJECT"
}

restart_manager() {
    local payload
    payload="$(python3 -c 'import json, sys; print(json.dumps({"projectPath": sys.argv[1], "source": "release-server"}))' "$PROJECT")"
    curl -fsS -m 180 -X POST "$SUPERVISOR/restart" \
        -H 'content-type: application/json' \
        --data-binary "$payload" >/dev/null
}

# Poll the live worker until its executable digest matches the release. This
# proves the manager actually started the published binary rather than a stale
# checkout output.
digest_of() {
    sha256sum "$1/tofu-server" | awk '{print $1}'
}

wait_for_binary() {
    local expected="$1" deadline=$((SECONDS + 180)) body digest
    while [ "$SECONDS" -lt "$deadline" ]; do
        body="$(curl -fsS -m 5 "$SERVER/api/health" 2>/dev/null || true)"
        if [ -n "$body" ]; then
            digest="$(python3 -c '
import json, sys
try:
    payload = json.loads(sys.argv[1])
except Exception:
    raise SystemExit(1)
fingerprint = payload.get("codeFingerprint") or {}
print(fingerprint.get("digest") or "")
' "$body" 2>/dev/null || true)"
            if [ "$digest" = "$expected" ]; then
                return 0
            fi
        fi
        sleep 2
    done
    return 1
}

run_smoke() {
    "$PROJECT/scripts/smoke_server.sh" "$SERVER"
}

rollback() {
    local reason="$1"
    say "$reason; rolling back"
    if [ -n "$PREVIOUS" ] && [ -d "$PREVIOUS" ]; then
        ln -sfn "$PREVIOUS" "$ROOT/current"
        if ! restart_manager; then
            say "rollback restart request failed"
            return
        fi
        if wait_for_binary "$(digest_of "$PREVIOUS")"; then
            run_smoke || say "rollback smoke also failed"
        else
            say "rollback worker did not serve the previous binary"
        fi
    else
        say "no previous release to roll back to; removing current"
        rm -f "$ROOT/current"
    fi
}

say "restarting the managed worker onto $SHA"
if ! restart_manager; then
    rollback "manager restart request failed"
    exit 1
fi
if ! wait_for_binary "$SHA"; then
    rollback "worker did not serve the published binary within 180s"
    exit 1
fi
if ! run_smoke; then
    rollback "smoke gate failed"
    exit 1
fi

say "release $SHA deployed and smoke-verified"
