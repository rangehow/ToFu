#!/usr/bin/env bash
# Publish one immutable Tofu server release and roll back automatically when
# the restarted worker does not serve the published binary or fails the
# application smoke gate.
#
# Layout:
#   <release-root>/<sha256>/tofu-server
#   <release-root>/<sha256>/manifest.json
#   <release-root>/<sha256>/deploy-receipt.json   (scripts/deploy_receipt.sh)
#   <release-root>/current -> <sha256>
#   <release-root>/manager/<sha256>/tofu-manager
#   <release-root>/manager-current -> <sha256>
#
# The manager discovers `data/releases/current/tofu-server` first, and
# supervisor.sh pins the same path, so a published release is the serving
# authority instead of a mutable checkout build output.
#
# Publishing is not verification. The flip of `current` happens before the
# restart and before the smoke gate, so this script writes a durable receipt
# (`deploy-receipt.json`, schema tofu.deploy-receipt/v2) inside the slot and
# marks it `verified` only after the live worker serves the published digest
# and `smoke_server.sh` passes. A deploy killed anywhere in between leaves
# `state=published`/`state=restarting`, which the manager reports as an
# unverified release instead of silently trusting it.
#
# Publishing a manager (`--manager`) is not activating it either. The flip of
# `manager-current` changes no running process; `scripts/manager_activation.sh`
# proves by executable identity that the published manager is the image the
# supervisor actually executes, and the receipt records that measurement
# (`managerActive`). A deploy that cannot prove it fails the receipt instead of
# claiming `verified`: the manager is the process that surfaces
# `releaseVerification`, `workerRuntime` trust and the startup warning, so a
# `verified` receipt read by a stale manager is exactly the false assurance the
# receipt exists to prevent. The server slot is NOT rolled back for a manager
# activation failure — the server binary is not the failure — so the slot stays
# live and explicitly unverified.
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
#   --engine BIN           also co-publish tofu-engine into the release dir so
#                          restarts skip source rebuilds when HEAD matches
#   --sql-authority BIN    also co-publish tofu-sql-authority into the release dir
#   --require-clean        refuse when the project has tracked modifications
#   --no-restart           publish without restarting; the slot stays UNVERIFIED
#                          and the caller must confirm the receipt itself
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
ENGINE_BIN=""
SQL_AUTHORITY_BIN=""

usage() {
    sed -n '2,41p' "$0" | sed 's/^# \{0,1\}//'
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
        --engine) ENGINE_BIN="${2:?}"; shift 2 ;;
        --sql-authority) SQL_AUTHORITY_BIN="${2:?}"; shift 2 ;;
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
if [ -n "$ENGINE_BIN" ]; then
    [ -x "$ENGINE_BIN" ] || { echo "not an executable: $ENGINE_BIN" >&2; exit 2; }
    ENGINE_BIN="$(readlink -f "$ENGINE_BIN")"
fi
if [ -n "$SQL_AUTHORITY_BIN" ]; then
    [ -x "$SQL_AUTHORITY_BIN" ] || { echo "not an executable: $SQL_AUTHORITY_BIN" >&2; exit 2; }
    SQL_AUTHORITY_BIN="$(readlink -f "$SQL_AUTHORITY_BIN")"
fi
PROJECT="$(cd "$PROJECT" && pwd -P)"
ROOT="${ROOT:-$PROJECT/data/releases}"
mkdir -p "$ROOT"
ROOT="$(cd "$ROOT" && pwd -P)"
SUPERVISOR="${SUPERVISOR%/}"
SERVER="${SERVER%/}"

say() { printf '%s %s\n' "$(date +%H:%M:%S)" "$*"; }
die() { say "ERROR: $*"; exit 1; }

if [ "$REQUIRE_CLEAN" -eq 1 ]; then
    dirty="$(git -C "$PROJECT" status --porcelain --untracked-files=no -- . ':(exclude)static/vite' ':(exclude)static/.vite-build-*' ':(exclude)static/.vite-restore-*' ':(exclude)static/.vite-old-*')"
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

# The receipt is what separates "published" from "verified". It lives inside
# the slot it describes, so `current` can never point at a slot without one,
# and it is written before the flip: a kill after `ln -sfn` leaves
# `state=published`, never a claim of verification.
RECEIPT="$PROJECT/scripts/deploy_receipt.sh"
receipt() {
    [ -x "$RECEIPT" ] || die "deploy receipt writer is missing: $RECEIPT"
    "$RECEIPT" "$@" >/dev/null || die "cannot record the deploy receipt ($*)"
}
PREVIOUS="$(readlink -f "$ROOT/current" 2>/dev/null || true)"
if [ -n "$PREVIOUS" ] && [ ! -d "$PREVIOUS" ]; then
    PREVIOUS=""
fi
PREVIOUS_MANAGER="$(readlink -f "$ROOT/manager-current" 2>/dev/null || true)"
if [ -n "$PREVIOUS_MANAGER" ] && [ ! -d "$PREVIOUS_MANAGER" ]; then
    PREVIOUS_MANAGER=""
fi
atomic_symlink() {
    local target="$1" link="$2" tmp
    tmp="${link}.tmp.$$"
    rm -f "$tmp"
    ln -s "$target" "$tmp"
    mv -Tf "$tmp" "$link"
}
receipt begin \
    --release-dir "$REL" \
    --revision "$SOURCE_REVISION" \
    --server-sha "$SHA" \
    --manager-sha "$MANAGER_SHA" \
    --previous-sha "$(if [ -n "$PREVIOUS" ]; then basename "$PREVIOUS"; fi)" \
    --detail "publishing release $SHA (previous ${PREVIOUS:-none})"
if [ ! -x "$REL/tofu-server" ]; then
    cp -p "$BIN" "$REL/tofu-server.new"
    chmod 0755 "$REL/tofu-server.new"
    mv -f "$REL/tofu-server.new" "$REL/tofu-server"
fi
# Always maintain the 0-byte multicall hardlink for `tofu-mcp-host` inside the
# release slot (single build truth: `tofu-server` argv[0] dispatch).
if [ ! "$REL/tofu-server" -ef "$REL/tofu-mcp-host" ]; then
    ln -f "$REL/tofu-server" "$REL/tofu-mcp-host.new"
    mv -f "$REL/tofu-mcp-host.new" "$REL/tofu-mcp-host"
fi
if [ -n "$ENGINE_BIN" ]; then
    if [ "$ENGINE_BIN" -ef "$BIN" ]; then
        ENGINE_SHA="$SHA"
    else
        ENGINE_SHA="$(sha256sum "$ENGINE_BIN" | awk '{print $1}')"
    fi
    if [ "$ENGINE_SHA" = "$SHA" ]; then
        # Multicall binary: hardlink inside the slot instead of duplicating ~180 MB on disk.
        if [ ! "$REL/tofu-server" -ef "$REL/tofu-engine" ]; then
            ln -f "$REL/tofu-server" "$REL/tofu-engine.new"
            mv -f "$REL/tofu-engine.new" "$REL/tofu-engine"
        fi
    else
        cp -p "$ENGINE_BIN" "$REL/tofu-engine.new"
        chmod 0755 "$REL/tofu-engine.new"
        mv -f "$REL/tofu-engine.new" "$REL/tofu-engine"
    fi
fi
if [ -n "$SQL_AUTHORITY_BIN" ]; then
    # When reusing an untouched binary from an immutable content-addressed
    # release slot under `$ROOT`, hardlink instead of copying on the same FS.
    if [[ "$SQL_AUTHORITY_BIN" == "$ROOT/"* ]] && ln -f "$SQL_AUTHORITY_BIN" "$REL/tofu-sql-authority.new" 2>/dev/null; then
        mv -f "$REL/tofu-sql-authority.new" "$REL/tofu-sql-authority"
    else
        cp -p "$SQL_AUTHORITY_BIN" "$REL/tofu-sql-authority.new"
        chmod 0755 "$REL/tofu-sql-authority.new"
        mv -f "$REL/tofu-sql-authority.new" "$REL/tofu-sql-authority"
    fi
fi

node - "$REL/manifest.json" "$SHA" "$SOURCE_REVISION" "$PROJECT" "$BIN" "$SOURCE_CLEAN" "$MANAGER_SHA" <<'NODE'
const { execFileSync } = require("node:child_process");
const fs = require("node:fs");

const [manifest, sha, revision, project, binary, sourceClean, managerSha] = process.argv.slice(2);
let dirty;
if (sourceClean === "1") {
  dirty = false;
} else {
  try {
    const out = execFileSync(
      "git",
      [
        "-C", project, "status", "--porcelain", "--untracked-files=no",
        "--", ".", ":(exclude)static/vite", ":(exclude)static/.vite-build-*",
        ":(exclude)static/.vite-restore-*", ":(exclude)static/.vite-old-*",
      ],
      { encoding: "utf8" },
    );
    dirty = out.trim().length > 0;
  } catch {
    dirty = null;
  }
}

function formatLocalIso(date) {
  const pad = (n) => String(n).padStart(2, "0");
  const offsetMin = -date.getTimezoneOffset();
  const sign = offsetMin >= 0 ? "+" : "-";
  const absMin = Math.abs(offsetMin);
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}`
    + `T${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`
    + `${sign}${pad(Math.floor(absMin / 60))}${pad(absMin % 60)}`;
}

const document = {
  binary,
  builtAt: formatLocalIso(new Date(fs.statSync(binary).mtimeMs)),
  ...(managerSha ? { managerSha256: managerSha } : {}),
  publishedAt: formatLocalIso(new Date()),
  sha256: sha,
  sourceDirty: dirty,
  sourceRevision: revision || null,
};
const sorted = Object.fromEntries(
  Object.keys(document).sort().map((key) => [key, document[key]]),
);
const manifestTmp = `${manifest}.tmp.${process.pid}`;
fs.writeFileSync(manifestTmp, `${JSON.stringify(sorted, null, 2)}\n`, "utf8");
fs.renameSync(manifestTmp, manifest);
NODE

if [ -n "$MANAGER_BIN" ]; then
    MANAGER_REL="$ROOT/manager/$MANAGER_SHA"
    mkdir -p "$MANAGER_REL"
    if [ ! -x "$MANAGER_REL/tofu-manager" ]; then
        cp -p "$MANAGER_BIN" "$MANAGER_REL/tofu-manager.new"
        chmod 0755 "$MANAGER_REL/tofu-manager.new"
        mv -f "$MANAGER_REL/tofu-manager.new" "$MANAGER_REL/tofu-manager"
    fi
    atomic_symlink "$MANAGER_REL" "$ROOT/manager-current"
    say "published manager $MANAGER_SHA"
fi

atomic_symlink "$REL" "$ROOT/current"
say "published $SHA (previous ${PREVIOUS:-none})"
receipt stage --release-dir "$REL" --state published \
    --detail "current -> $REL (previous ${PREVIOUS:-none})"
if [ "$RESTART" -eq 0 ]; then
    say "release published but UNVERIFIED; current -> $REL"
    say "the caller must restart the worker, run the smoke gate and then: scripts/deploy_receipt.sh confirm --release-dir $REL"
    exit 0
fi

encoded_project() {
    node -e 'process.stdout.write(encodeURIComponent(process.argv[1]).replace(/[!\x27()*]/g, (c) => "%" + c.charCodeAt(0).toString(16).toUpperCase()) + "\n")' "$PROJECT"
}

restart_manager() {
    local payload
    payload="$(node -e 'process.stdout.write(JSON.stringify({ projectPath: process.argv[1], source: "release-server", requesterPid: Number(process.argv[2]) }) + "\n")' "$PROJECT" "$$")"
    curl -fsS -m 600 -X POST "$SUPERVISOR/restart" \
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
            digest="$(node -e '
try {
  const payload = JSON.parse(process.argv[1]);
  const fingerprint = (payload && payload.codeFingerprint) || {};
  process.stdout.write((fingerprint.digest || "") + "\n");
} catch {
  process.exit(1);
}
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
    # Record why this slot is not verified before `current` moves back; a kill
    # in the middle of the rollback then still reads as rolled-back, never as a
    # verified release.
    if ! "$RECEIPT" fail --release-dir "$REL" --state rolled-back \
        --detail "$reason; current restored to ${PREVIOUS:-none}" >/dev/null; then
        say "could not record the rolled-back receipt for $REL"
    fi
    if [ -n "$MANAGER_BIN" ] && [ -n "$PREVIOUS_MANAGER" ] && [ -d "$PREVIOUS_MANAGER" ]; then
        atomic_symlink "$PREVIOUS_MANAGER" "$ROOT/manager-current"
    fi
    if [ -n "$PREVIOUS" ] && [ -d "$PREVIOUS" ]; then
        atomic_symlink "$PREVIOUS" "$ROOT/current"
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

# Prove the published manager is the executing manager before the worker is
# touched: a stale manager would otherwise serve the new worker while reading
# receipts, `releaseVerification` and `workerRuntime` with the old code.
MANAGER_ACTIVATION="$PROJECT/scripts/manager_activation.sh"
ACTIVATION_JSON=""
ACTIVATION_RC=0
MANAGER_ACTIVE=1
json_field() {
    node -e '
const value = JSON.parse(process.argv[1] || "{}");
const key = process.argv[2];
process.stdout.write(String(value[key] === undefined || value[key] === null ? "" : value[key]));
' "$1" "$2"
}
# The receipt may only record what the prover MEASURED. `active` requires an
# authoritative /proc/self/exe-derived digest (`health-self-report` or
# `proc-exe`) that equals the published digest: a launch-path
# (`argv-launch-path`) match, a missing field, or anything else is recorded as
# `stale`/`unmeasured`, so `managerActive` stays false and `confirm` keeps
# refusing `verified`.
manager_verdict() {
    node -e '
const text = process.argv[1] || "{}";
let verdict = {};
try { verdict = JSON.parse(text); } catch { verdict = {}; }
const trusted = new Set(["health-self-report", "proc-exe"]);
const published = String(verdict.publishedSha256 || "");
const running = String(verdict.runningSha256 || "");
const executing = verdict.active === true
  && trusted.has(String(verdict.evidence || ""))
  && published !== ""
  && running === published;
if (executing) {
  process.stdout.write("active 1");
} else if (String(verdict.reason) === "stale" || String(verdict.activation) === "stale") {
  process.stdout.write("stale 0");
} else {
  process.stdout.write("unmeasured 0");
}
' "$1"
}
record_manager_activation() {
    local json="$1" published running pid exe evidence state active
    published="$(json_field "$json" publishedSha256)"
    running="$(json_field "$json" runningSha256)"
    pid="$(json_field "$json" runningPid)"
    exe="$(json_field "$json" runningExe)"
    evidence="$(json_field "$json" evidence)"
    state="unmeasured"
    active=0
    read -r state active <<<"$(manager_verdict "$json")"
    local rc=0
    "$RECEIPT" manager --release-dir "$REL" --published-sha "$published" \
        --running-sha "$running" --running-pid "$pid" --running-exe "$exe" \
        --evidence "$evidence" --activation "$state" >/dev/null || rc=$?
    # 3 is the receipt refusing to record this as active, which is the correct
    # outcome for a stale/unmeasured verdict; anything else is a real failure.
    if [ "$rc" -ne 0 ] && [ "$rc" -ne 3 ]; then
        say "could not record the manager activation measurement for $MANAGER_SHA (deploy_receipt.sh manager exited $rc)"
    fi
}

if [ -n "$MANAGER_SHA" ]; then
    if [ ! -x "$MANAGER_ACTIVATION" ]; then
        die "manager activation prover is missing: $MANAGER_ACTIVATION"
    fi
    say "activating the published manager $MANAGER_SHA"
    ACTIVATION_JSON="$("$MANAGER_ACTIVATION" activate --project "$PROJECT" \
        --supervisor "$SUPERVISOR" --published "$ROOT/manager-current/tofu-manager" \
        --json)" || ACTIVATION_RC=$?
    [ -n "$ACTIVATION_JSON" ] || ACTIVATION_JSON="{\"reason\":\"unmeasurable\"}"
    record_manager_activation "$ACTIVATION_JSON"
    # The exit code alone is not proof: the recorded verdict has to say the
    # published digest is the executing one.
    if [ "$ACTIVATION_RC" -eq 0 ] \
        && [ "$(manager_verdict "$ACTIVATION_JSON" | cut -d' ' -f2)" = "1" ]; then
        say "published manager $MANAGER_SHA is the executing manager (pid $(json_field "$ACTIVATION_JSON" runningPid))"
    else
        MANAGER_ACTIVE=0
        say "WARNING: published manager $MANAGER_SHA is NOT the executing manager: $(json_field "$ACTIVATION_JSON" detail)"
        say "WARNING: the release cannot be verified until the executing manager is the published one"
    fi
fi

say "restarting the managed worker onto $SHA"
receipt stage --release-dir "$REL" --state restarting \
    --detail "POST $SUPERVISOR/restart requested for $SHA"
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

if [ "$MANAGER_ACTIVE" -eq 0 ]; then
    # The server slot is live and its digest matched; the manager is the
    # failure. Record that instead of a `verified` claim no reader should trust.
    "$RECEIPT" fail --release-dir "$REL" --state failed \
        --detail "manager $MANAGER_SHA is published but not the executing manager: $(json_field "$ACTIVATION_JSON" detail)" \
        >/dev/null || say "could not record the failed receipt for $REL"
    say "ERROR: release $SHA is live but UNVERIFIED: the published manager is not executing"
    say "       $(json_field "$ACTIVATION_JSON" detail)"
    exit 1
fi

receipt confirm --release-dir "$REL" --live-digest "$SHA" \
    --detail "live digest $SHA matched the published release and smoke_server.sh passed"
say "release $SHA deployed and smoke-verified"
