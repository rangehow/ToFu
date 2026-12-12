#!/usr/bin/env bash
# ════════════════════════════════════════════════════════════════
#  deploy_local.sh — One-command build, publish, reload & verify
# ════════════════════════════════════════════════════════════════
#
#  Designed so maintainers do NOT need to know Rust/Cargo internals:
#    ./scripts/deploy_local.sh                  # full frontend + Rust deploy
#    ./scripts/deploy_local.sh --frontend-only  # fast frontend-only refresh (no Rust compile, no downtime)
#    ./scripts/deploy_local.sh --status         # check running vs disk drift
#    ./scripts/deploy_local.sh --skip-frontend  # Rust-only deploy
#    ./scripts/deploy_local.sh --no-prune       # keep older data/releases/<sha> directories
#
set -euo pipefail

PROJECT="$(cd "$(dirname "$0")/.." && pwd -P)"
PORT="${PORT:-15000}"
SUPERVISOR_PORT="${TOFU_SUPERVISOR_PORT:-15001}"
SERVER="http://127.0.0.1:${PORT}"
SUPERVISOR="http://127.0.0.1:${SUPERVISOR_PORT}"

MODE="full"
SKIP_FRONTEND=0
PRUNE_RELEASES=1

while [ "$#" -gt 0 ]; do
    case "$1" in
        --status) MODE="status"; shift ;;
        --frontend-only) MODE="frontend"; shift ;;
        --skip-frontend) SKIP_FRONTEND=1; shift ;;
        --no-prune) PRUNE_RELEASES=0; shift ;;
        -h|--help)
            sed -n '2,12p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *) echo "Unknown option: $1" >&2; exit 2 ;;
    esac
done

say() { printf '[deploy %s] %s\n' "$(date +%H:%M:%S)" "$*"; }

# The publish step records a durable receipt inside the release slot
# (`data/releases/<sha>/deploy-receipt.json`, scripts/deploy_receipt.sh). This
# script performs its own restart and smoke gate (`release_server.sh
# --no-restart`), so it owns the `confirm` transition: until it runs, the slot
# is published-but-unverified and the manager reports it as such.
RECEIPT="$PROJECT/scripts/deploy_receipt.sh"
RELEASE_DIR=""
receipt_fail() {
    [ -n "$RELEASE_DIR" ] || return 0
    [ -x "$RECEIPT" ] || return 0
    "$RECEIPT" fail --release-dir "$RELEASE_DIR" --detail "$*" >/dev/null 2>&1 || true
}
die() {
    printf '[deploy %s] ERROR: %s\n' "$(date +%H:%M:%S)" "$*" >&2
    receipt_fail "deploy aborted: $*"
    exit 1
}

show_status() {
    node - "$PROJECT" "$SERVER" "$SUPERVISOR" <<'NODE'
const { execFileSync } = require("node:child_process");
const crypto = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");

const [project, serverUrl, supervisorUrl] = process.argv.slice(2);

function safeGit(args) {
  try {
    return execFileSync("git", ["-C", project, ...args], { encoding: "utf8" }).trim();
  } catch {
    return "(unknown)";
  }
}

function sha256(filePath) {
  try {
    return crypto.createHash("sha256").update(fs.readFileSync(filePath)).digest("hex");
  } catch {
    return null;
  }
}

async function fetchJson(url) {
  try {
    const res = await fetch(url, { signal: AbortSignal.timeout(3000) });
    if (!res.ok) return { _httpStatus: res.status };
    return await res.json();
  } catch (e) {
    return { _error: e.message };
  }
}

(async () => {
  const head = safeGit(["rev-parse", "HEAD"]);
  const shortHead = head.slice(0, 12);
  const dirtySource = safeGit([
    "status", "--porcelain", "--untracked-files=no",
    "--", ".", ":(exclude)static/vite", ":(exclude)static/.vite-build-*",
  ]);
  const health = await fetchJson(`${serverUrl}/api/health`);
  const sup = await fetchJson(`${supervisorUrl}/status?projectPath=${encodeURIComponent(project)}`);

  let releaseManifest = {};
  try {
    releaseManifest = JSON.parse(fs.readFileSync(path.join(project, "data/releases/current/manifest.json"), "utf8"));
  } catch {}
  let viteManifest = {};
  try {
    viteManifest = JSON.parse(fs.readFileSync(path.join(project, "static/vite/manifest.json"), "utf8"));
  } catch {}

  const runningDigest = health?.codeFingerprint?.digest || "(unreachable)";
  const releaseDigest = releaseManifest.sha256 || "(none)";
  const runningRev = sup?.workerRuntime?.sourceRevision || sup?.lastRestart?.serverSourceRevision || "(unknown)";
  const mainBundle = viteManifest["frontend/src/main.ts"]?.file || "(missing)";
  const viteBuiltAt = (() => {
    try { return new Date(fs.statSync(path.join(project, "static/vite/manifest.json")).mtimeMs).toISOString(); }
    catch { return "(missing)"; }
  })();

  console.log("=== Tofu Local Deployment Status ===");
  console.log(`Git HEAD:           ${shortHead}${dirtySource ? " (uncommitted source edits)" : " (clean)"}`);
  console.log(`Server (${serverUrl}): ${health?.ok ? `UP (pid=${health.pid}, bootId=${(health.bootId || "").slice(0, 12)})` : `DOWN (${health._error || health._httpStatus})`}`);
  console.log(`Running revision:   ${String(runningRev).slice(0, 12)} ${runningRev === head ? "[MATCHES HEAD]" : "[DRIFTED — run make deploy]"}`);
  console.log(`Running binary:     ${String(runningDigest).slice(0, 12)} (release current: ${String(releaseDigest).slice(0, 12)})`);
  console.log(`Manager (${supervisorUrl}): ${sup?.ok ? `UP (pid=${sup.managerPid}, observed=${sup.observed})` : `DOWN (${sup._error || sup._httpStatus})`}`);
  console.log(`Frontend bundle:    ${mainBundle} (built ${viteBuiltAt})`);
  if (runningRev !== head || runningDigest !== releaseDigest) {
    console.log("\nAction: run `make deploy` to sync Rust binaries + frontend and restart cleanly.");
  } else {
    console.log("\nAll binaries match HEAD. For frontend-only edits, run `make deploy-frontend`.");
  }
})();
NODE
    if [ -x "$RECEIPT" ]; then
        local trust
        if trust="$("$RECEIPT" show --release-root "$PROJECT/data/releases" 2>/dev/null)"; then
            printf 'Release trust:      %s\n' "$trust"
        else
            printf 'Release trust:      %s\n' "${trust:-unavailable (receipt writer failed)}"
            printf '\nWarning: the current release is LIVE but has no completed deploy receipt\n'
            printf '         (a deploy was killed, or failed, between publishing and verification).\n'
            printf '         Re-run `make deploy` to publish, restart and smoke-verify it.\n'
        fi
    else
        printf 'Release trust:      unknown (missing %s)\n' "$RECEIPT"
    fi
}

build_frontend() {
    say "Building frontend bundle (static/vite)..."
    (cd "$PROJECT" && TOFU_FRONTEND_BUDGET_POLICY=report npm run build:frontend)
    say "Frontend bundle published."
}

if [ "$MODE" = "status" ]; then
    show_status
    exit 0
fi

if [ "$MODE" = "frontend" ]; then
    build_frontend
    say "Done! Open browser tabs will detect the new bundle automatically (no server restart needed)."
    exit 0
fi

if [ "$SKIP_FRONTEND" -eq 0 ]; then
    build_frontend
fi

say "Building Rust runtime binaries incrementally into target/release/..."
(
    cd "$PROJECT"
    cargo build --release --locked --offline \
        -p tofu-server --bin tofu-server \
        -p tofu-core-rs --bin tofu-engine \
        -p tofu-sql-authority --bin tofu-sql-authority \
        -p tofu-manager --bin tofu-manager \
        -p tofu-mcp --bin tofu-mcp-host \
        -p tofu-cli --bin tofu
)

SERVER_BIN="$PROJECT/target/release/tofu-server"
ENGINE_BIN="$PROJECT/target/release/tofu-engine"
SQL_BIN="$PROJECT/target/release/tofu-sql-authority"
MANAGER_BIN="$PROJECT/target/release/tofu-manager"
EXPECTED_SHA="$(sha256sum "$SERVER_BIN" | awk '{print $1}')"

say "Publishing unified release tuple (server=$EXPECTED_SHA)..."
"$PROJECT/scripts/release_server.sh" "$SERVER_BIN" \
    --engine "$ENGINE_BIN" \
    --sql-authority "$SQL_BIN" \
    --manager "$MANAGER_BIN" \
    --no-restart
RELEASE_DIR="$(readlink -f "$PROJECT/data/releases/current" 2>/dev/null || true)"
say "Release $EXPECTED_SHA is published but NOT yet verified (receipt: ${RELEASE_DIR:-none})."

# Reload or start tofu-manager so it runs the freshly published manager-current binary.
EXPECTED_FP="$("$MANAGER_BIN" source-fingerprint 2>/dev/null || true)"
RELOAD_OK=0
if curl -fsS -m 3 "$SUPERVISOR/status?projectPath=$(node -e 'process.stdout.write(encodeURIComponent(process.argv[1]))' "$PROJECT")" >/dev/null 2>&1; then
    if [ -n "$EXPECTED_FP" ]; then
        RELOAD_PAYLOAD="$(node -e 'process.stdout.write(JSON.stringify({ projectPath: process.argv[1], expectedFingerprint: process.argv[2], source: "deploy-local" }))' "$PROJECT" "$EXPECTED_FP")"
        RELOAD_STATUS="$(curl -sS -m 10 -o /tmp/tofu_deploy_reload.out -w "%{http_code}" -X POST "$SUPERVISOR/reload" -H 'content-type: application/json' --data-binary "$RELOAD_PAYLOAD" || echo 000)"
        rm -f /tmp/tofu_deploy_reload.out
        if [ "$RELOAD_STATUS" = "200" ] || [ "$RELOAD_STATUS" = "202" ]; then
            RELOAD_OK=1
            say "Supervisor accepted reload (HTTP $RELOAD_STATUS)."
            sleep 2
        else
            say "Supervisor returned HTTP $RELOAD_STATUS on /reload (likely pre-fix manager binary); bouncing supervisor daemon..."
        fi
    fi
fi

if [ "$RELOAD_OK" -eq 0 ]; then
    (cd "$PROJECT" && ./supervisor.sh stop || true)
    sleep 1
    (cd "$PROJECT" && ./supervisor.sh daemon)
    # Wait for supervisor HTTP listener
    for _ in $(seq 1 30); do
        if curl -fsS -m 2 "$SUPERVISOR/status?projectPath=$(node -e 'process.stdout.write(encodeURIComponent(process.argv[1]))' "$PROJECT")" >/dev/null 2>&1; then
            break
        fi
        sleep 1
    done
fi

live_binary_sha() {
    curl -fsS -m 3 "$SERVER/api/health" 2>/dev/null | node -e '
      let s = ""; process.stdin.on("data", c => s += c).on("end", () => {
        try { console.log(JSON.parse(s)?.codeFingerprint?.digest || ""); } catch {}
      });
    ' || true
}

if [ -n "$RELEASE_DIR" ] && [ -x "$RECEIPT" ]; then
    "$RECEIPT" stage --release-dir "$RELEASE_DIR" --state restarting \
        --detail "deploy_local.sh is restarting the managed worker onto $EXPECTED_SHA" >/dev/null \
        || say "warning: could not record the restart phase in the deploy receipt"
fi

CURRENT_LIVE_SHA="$(live_binary_sha)"
if [ "$CURRENT_LIVE_SHA" = "$EXPECTED_SHA" ]; then
    say "tofu-server is already serving published release $EXPECTED_SHA (skipping redundant restart)."
else
    say "Restarting tofu-server onto published release $EXPECTED_SHA..."
    RESTART_PAYLOAD="$(node -e 'process.stdout.write(JSON.stringify({ projectPath: process.argv[1], source: "release-server" }))' "$PROJECT")"
    RESTART_STATUS="$(curl -sS -m 600 -o /tmp/tofu_deploy_restart.out -w "%{http_code}" -X POST "$SUPERVISOR/restart" \
        -H 'content-type: application/json' \
        --data-binary "$RESTART_PAYLOAD" || echo 000)"
    if [ "$RESTART_STATUS" != "200" ] && [ "$RESTART_STATUS" != "202" ]; then
        if [ "$RESTART_STATUS" = "409" ] && [ "$(live_binary_sha)" = "$EXPECTED_SHA" ]; then
            say "Restart returned 409 because the manager already transitioned tofu-server to $EXPECTED_SHA."
        elif [ "$RESTART_STATUS" = "409" ]; then
            say "Restart returned 409 (worker lifecycle busy); retrying once after 2s..."
            sleep 2
            curl -fsS -m 600 -X POST "$SUPERVISOR/restart" \
                -H 'content-type: application/json' \
                --data-binary "$RESTART_PAYLOAD" >/dev/null
        else
            cat /tmp/tofu_deploy_restart.out >&2 || true
            rm -f /tmp/tofu_deploy_restart.out
            die "Supervisor /restart failed with HTTP $RESTART_STATUS"
        fi
    fi
    rm -f /tmp/tofu_deploy_restart.out
fi

# Verify the live server serves the exact published binary digest.
MATCHED=0
for _ in $(seq 1 60); do
    LIVE_SHA="$(live_binary_sha)"
    if [ "$LIVE_SHA" = "$EXPECTED_SHA" ]; then
        MATCHED=1
        break
    fi
    sleep 1
done
[ "$MATCHED" -eq 1 ] || die "Server did not come up with expected binary SHA $EXPECTED_SHA (got: ${LIVE_SHA:-none})"

say "Running smoke verification against $SERVER..."
"$PROJECT/scripts/smoke_server.sh" "$SERVER"

if [ "$PRUNE_RELEASES" -eq 1 ]; then
    node - "$PROJECT/data/releases" <<'NODE'
const fs = require("node:fs");
const path = require("node:path");
const root = process.argv[2];
try {
  const currentTarget = fs.realpathSync(path.join(root, "current"));
  const entries = fs.readdirSync(root, { withFileTypes: true })
    .filter((d) => d.isDirectory() && /^[0-9a-f]{64}$/.test(d.name))
    .map((d) => {
      const full = path.join(root, d.name);
      return { full, mtime: fs.statSync(full).mtimeMs };
    })
    .sort((a, b) => b.mtime - a.mtime);
  const keep = new Set([currentTarget, ...entries.slice(0, 3).map((e) => fs.realpathSync(e.full))]);
  for (const e of entries) {
    const real = fs.realpathSync(e.full);
    if (!keep.has(real)) {
      fs.rmSync(e.full, { recursive: true, force: true });
    }
  }
} catch {}
NODE
fi

if [ -n "$RELEASE_DIR" ] && [ -x "$RECEIPT" ]; then
    "$RECEIPT" confirm --release-dir "$RELEASE_DIR" --live-digest "$EXPECTED_SHA" \
        --detail "smoke_server.sh passed; /api/health digest matched $EXPECTED_SHA" >/dev/null \
        || die "could not confirm the deploy receipt for $RELEASE_DIR (the release stays unverified)"
    say "Deploy receipt confirmed: $EXPECTED_SHA is verified."
fi

show_status
say "Deploy complete and verified!"
