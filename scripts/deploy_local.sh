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
            awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$0"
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

# Publication is not activation. `manager-current` is a symlink; the process
# that reads receipts, projects `releaseVerification`/`workerRuntime` and warns
# is whatever image the supervisor execs. `scripts/manager_activation.sh`
# proves it by executable identity (/proc/<pid>/exe, or the manager's own
# /health `binarySha256`) and re-execs or bounces the supervisor until it is —
# never by argv[0], which `/reload` freezes on the slot the process was
# originally launched from (packages/tofu-manager/src/main.rs passes
# `arg0(&server.executable)` to the re-exec).
json_field() {
    node -e '
const value = JSON.parse(process.argv[1] || "{}");
const key = process.argv[2];
process.stdout.write(String(value[key] === undefined || value[key] === null ? "" : value[key]));
' "$1" "$2"
}
# The receipt may only record what the prover MEASURED. `active` requires an
# authoritative /proc/self/exe-derived digest (`health-self-report` or
# `proc-exe`) that equals the published digest: a launch-path (`argv-launch-
# path`) match, a missing field, or a non-zero exit is recorded as
# `stale`/`unmeasured`, never as active, so `managerActive` stays false and
# `confirm` keeps refusing `verified`.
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
MANAGER_ACTIVATION="$PROJECT/scripts/manager_activation.sh"
ACTIVATION_JSON=""
ACTIVATION_RC=0
ACTIVATION_STATE="unmeasured"
MANAGER_ACTIVE=0
if [ -x "$MANAGER_ACTIVATION" ]; then
    say "Proving the published manager is the executing manager..."
    ACTIVATION_JSON="$("$MANAGER_ACTIVATION" activate --project "$PROJECT" \
        --supervisor "$SUPERVISOR" \
        --published "$PROJECT/data/releases/manager-current/tofu-manager" \
        --json)" || ACTIVATION_RC=$?
else
    ACTIVATION_JSON='{"reason":"unmeasurable","detail":"scripts/manager_activation.sh is missing"}'
    ACTIVATION_RC=3
fi
[ -n "$ACTIVATION_JSON" ] || ACTIVATION_JSON='{"reason":"unmeasurable","detail":"the manager activation prover printed no verdict"}'
evaluation="$(manager_verdict "$ACTIVATION_JSON")" || evaluation="unmeasured 0"
[ -n "$evaluation" ] || evaluation="unmeasured 0"
read -r ACTIVATION_STATE MANAGER_ACTIVE <<<"$evaluation"
if [ -n "$RELEASE_DIR" ] && [ -x "$RECEIPT" ]; then
    "$RECEIPT" manager --release-dir "$RELEASE_DIR" \
        --published-sha "$(json_field "$ACTIVATION_JSON" publishedSha256)" \
        --running-sha "$(json_field "$ACTIVATION_JSON" runningSha256)" \
        --running-pid "$(json_field "$ACTIVATION_JSON" runningPid)" \
        --running-exe "$(json_field "$ACTIVATION_JSON" runningExe)" \
        --evidence "$(json_field "$ACTIVATION_JSON" evidence)" \
        --activation "$ACTIVATION_STATE" >/dev/null 2>&1 \
        || say "warning: could not record the manager activation in the deploy receipt"
fi
if [ "$MANAGER_ACTIVE" -eq 1 ] && [ "$ACTIVATION_RC" -eq 0 ]; then
    say "Published manager confirmed executing (pid $(json_field "$ACTIVATION_JSON" runningPid), evidence $(json_field "$ACTIVATION_JSON" evidence))."
else
    MANAGER_ACTIVE=0
    say "WARNING: the published manager is NOT the executing manager ($ACTIVATION_STATE): $(json_field "$ACTIVATION_JSON" detail)"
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
    # A fixed /tmp path is not writable everywhere, and `curl ... || echo 000`
    # can print a real status code and still fail mid-body ("200000"). Keep the
    # body in a private temp file and require curl to have succeeded.
    RESTART_OUT="$(mktemp)"
    RESTART_RC=0
    RESTART_STATUS="$(curl -sS -m 600 -o "$RESTART_OUT" -w "%{http_code}" -X POST "$SUPERVISOR/restart" \
        -H 'content-type: application/json' \
        --data-binary "$RESTART_PAYLOAD")" || RESTART_RC=$?
    if [ "$RESTART_RC" -ne 0 ] || { [ "$RESTART_STATUS" != "200" ] && [ "$RESTART_STATUS" != "202" ]; }; then
        if [ "$RESTART_STATUS" = "409" ] && [ "$(live_binary_sha)" = "$EXPECTED_SHA" ]; then
            say "Restart returned 409 because the manager already transitioned tofu-server to $EXPECTED_SHA."
        elif [ "$RESTART_STATUS" = "409" ]; then
            say "Restart returned 409 (worker lifecycle busy); retrying once after 2s..."
            sleep 2
            curl -fsS -m 600 -X POST "$SUPERVISOR/restart" \
                -H 'content-type: application/json' \
                --data-binary "$RESTART_PAYLOAD" >/dev/null
        else
            cat "$RESTART_OUT" >&2 || true
            rm -f "$RESTART_OUT"
            die "Supervisor /restart failed with HTTP ${RESTART_STATUS:-none} (curl exit ${RESTART_RC})"
        fi
    fi
    rm -f "$RESTART_OUT"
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
    [ "$MANAGER_ACTIVE" -eq 1 ] || die "the published manager $(json_field "$ACTIVATION_JSON" publishedSha256) is not the executing manager ($(json_field "$ACTIVATION_JSON" detail)); the release stays unverified"
    "$RECEIPT" confirm --release-dir "$RELEASE_DIR" --live-digest "$EXPECTED_SHA" \
        --detail "smoke_server.sh passed; /api/health digest matched $EXPECTED_SHA" >/dev/null \
        || die "could not confirm the deploy receipt for $RELEASE_DIR (the release stays unverified)"
    say "Deploy receipt confirmed: $EXPECTED_SHA is verified."
fi

show_status
say "Deploy complete and verified!"
