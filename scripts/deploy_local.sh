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
#  Two properties this script must not lose, both learned from the 2026-12-12
#  deploy of `9ee38d009` — which published, restarted the worker onto the
#  published binary, served it, and still left a receipt reading `restarting`
#  with `finishedAt` empty, i.e. reading exactly like a deploy still running:
#
#   1. AN ABORT IS RECORDED, AND NAMED. `set -euo pipefail` stops on the first
#      child that fails, and a child that failed without reaching `die()` wrote
#      nothing at all, so "aborted" and "in flight" were the same bytes on disk
#      (that deploy died in `scripts/smoke_server.sh` on `mktemp`, and only the
#      run log distinguished it). Every step now runs inside a NAMED phase, and
#      an EXIT finalizer writes `failed` with that phase, the exit status and
#      the failing child's stderr tail when the script stops without a
#      `verified` receipt. It never demotes a `verified` receipt and never
#      appends a second failure after `die()` already wrote one.
#   2. THE SCRATCH ROOT IS CHOSEN, NOT INHERITED. That deploy inherited
#      `TMPDIR=data/scratch/engine-461185-29362408/05f175883092` from the
#      engine sandbox of the Worker that launched it, and that per-task
#      directory had been removed at teardown, so every child that needed
#      scratch died with ENOENT. The root is now measured (`test -d` plus a real
#      `mktemp -d`), falls back to a deploy-owned directory, and is exported to
#      every child.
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

# ── Abort accounting ────────────────────────────────────────────────────────
# State that must exist before any step can abort: the phase being attempted,
# the log holding the phase child's stderr, and the run directory those logs
# live in (`prepare_run_environment` creates it).
DEPLOY_PHASE="startup"
DEPLOY_CHILD_LOG=""
DEPLOY_CHILD_RC=0
DEPLOY_FINALIZED=0
RUN_DIR=""

# fd 9 is this script's own stdout. `guard` moves a child's stderr into a pipe
# back to the terminal while its stdout keeps going to fd 9, so a step is both
# streamed as before and kept as evidence.
exec 9>&1

phase() {
    DEPLOY_PHASE="$1"
    DEPLOY_CHILD_LOG=""
    DEPLOY_CHILD_RC=0
}

# Run one external child inside a named phase. Its stderr is teed into
# `$RUN_DIR/child-<phase>.log` (so an abort can quote the tail that killed it)
# and still reaches the terminal, its stdout is untouched, and its exit status is
# returned unchanged so `set -euo pipefail` aborts exactly as it did before.
# Output-capturing children (`$(...)`, `>/dev/null`) are not wrapped: `guard`
# owns the child's stdout, so those are named with `phase` and keep their own
# `|| die` handling.
guard() {
    local phase_name="$1"
    shift
    phase "$phase_name"
    if [ -n "$RUN_DIR" ]; then
        DEPLOY_CHILD_LOG="$RUN_DIR/child-$phase_name.log"
        : >"$DEPLOY_CHILD_LOG" 2>/dev/null || DEPLOY_CHILD_LOG=/dev/null
    else
        DEPLOY_CHILD_LOG=/dev/null
    fi
    local status=0
    "$@" 2>&1 1>&9 | tee -a "$DEPLOY_CHILD_LOG" >&2 || status=$?
    DEPLOY_CHILD_RC="$status"
    return "$status"
}

# The last lines the failing phase's child printed on stderr, on one line, so a
# receipt detail can quote the actual error instead of pointing at a log nobody
# has. Always succeeds: it runs inside the finalizer.
child_stderr_tail() {
    local limit="${1:-8}" text=""
    if [ -z "$DEPLOY_CHILD_LOG" ] || [ ! -s "$DEPLOY_CHILD_LOG" ]; then
        return 0
    fi
    text="$(tail -n "$limit" -- "$DEPLOY_CHILD_LOG" 2>/dev/null || true)"
    if [ -z "$text" ]; then
        return 0
    fi
    printf '%s' "$text" | tr '\n' ' ' | sed -e 's/[[:space:]][[:space:]]*/ /g' -e 's/^ //' -e 's/ $//'
    return 0
}

# One sentence that names the phase, the exit status, the reason and the child's
# own words — the three things a reader of a stranded receipt had to reconstruct
# from a run log.
failure_detail() {
    local reason="$1" status="${2:-0}" detail tail_text
    detail="deploy aborted in phase '$DEPLOY_PHASE'"
    if [ -n "$status" ] && [ "$status" != "0" ]; then
        detail="$detail (exit $status)"
    fi
    detail="$detail: $reason"
    tail_text="$(child_stderr_tail || true)"
    if [ -n "$tail_text" ]; then
        detail="$detail | child stderr tail: $tail_text"
    fi
    if [ -n "$RUN_DIR" ]; then
        detail="$detail | deploy run dir: $RUN_DIR"
    fi
    printf '%s' "$detail"
}

# The receipt's own `state`, or empty when there is none. Read straight from the
# slot rather than through `deploy_receipt.sh show`, so the finalizer never has
# to interpret another command's exit codes.
receipt_state() {
    local file="$RELEASE_DIR/deploy-receipt.json"
    if [ -z "$RELEASE_DIR" ] || [ ! -f "$file" ]; then
        return 0
    fi
    node -e 'try { const doc = JSON.parse(require("node:fs").readFileSync(process.argv[1], "utf8")); process.stdout.write(typeof doc.state === "string" ? doc.state : ""); } catch {}' \
        "$file" 2>/dev/null || true
    return 0
}

receipt_fail() {
    if [ -z "$RELEASE_DIR" ] || [ ! -x "$RECEIPT" ]; then
        return 0
    fi
    # One failure per deploy, and never over a state that already answers the
    # question: `verified` is this deploy's own evidence, `failed`/`rolled-back`
    # mean `die()` (or an earlier exit) already recorded this abort.
    case "$(receipt_state || true)" in
        verified|failed|rolled-back)
            DEPLOY_FINALIZED=1
            return 0
            ;;
    esac
    DEPLOY_FINALIZED=1
    "$RECEIPT" fail --release-dir "$RELEASE_DIR" --detail "$*" >/dev/null 2>&1 || true
    return 0
}
die() {
    printf '[deploy %s] ERROR: %s\n' "$(date +%H:%M:%S)" "$*" >&2
    receipt_fail "$(failure_detail "$*" "${DEPLOY_CHILD_RC:-0}")"
    exit 1
}

# The finalizer: an abort must be durable, and must not describe a deploy that
# is still running. It runs on a non-zero exit (a child dying under `set -e`
# included), and on a zero exit only when no `verified` receipt was written — a
# deploy that returns success while its slot still reads `restarting` is a
# defect, not a success.
finalize_deploy() {
    local status=$?
    local command="${BASH_COMMAND:-}"
    trap - EXIT HUP INT TERM
    # A publish may have reached the slot before the script could point
    # RELEASE_DIR at it (`release_server.sh` failing on its own bookkeeping): the
    # slot is still a release in flight and must not read as one.
    if [ -z "$RELEASE_DIR" ] && [ -n "${EXPECTED_SHA:-}" ] \
        && [ -d "$PROJECT/data/releases/$EXPECTED_SHA" ]; then
        RELEASE_DIR="$PROJECT/data/releases/$EXPECTED_SHA"
    fi
    # Nothing was published, so no receipt is in flight: `--status`,
    # `--frontend-only`, or an argument error.
    if [ -z "$RELEASE_DIR" ] || [ ! -x "$RECEIPT" ]; then
        if [ "$status" -eq 0 ] && [ -n "$RUN_DIR" ]; then
            rm -rf -- "$RUN_DIR" 2>/dev/null || true
        fi
        return 0
    fi
    local recorded
    recorded="$(receipt_state || true)"
    case "$recorded" in
        verified)
            # This deploy's own measurement, and never demoted: if something
            # failed after `confirm`, the receipt still describes what was
            # measured. Nothing to diagnose, so the child logs go too.
            if [ -n "$RUN_DIR" ]; then
                rm -rf -- "$RUN_DIR" 2>/dev/null || true
            fi
            return 0
            ;;
        failed|rolled-back)
            # Already recorded; appending again would claim two aborts where
            # there was one.
            return 0
            ;;
    esac
    if [ "$DEPLOY_FINALIZED" -eq 1 ]; then
        return 0
    fi
    if [ "$status" -eq 0 ]; then
        printf "[deploy %s] ERROR: deploy exited 0 in phase '%s' with the receipt still at '%s' for %s\n" \
            "$(date +%H:%M:%S)" "$DEPLOY_PHASE" "${recorded:-none}" "$RELEASE_DIR" >&2
        receipt_fail "$(failure_detail 'the deploy returned success without recording a verified receipt')"
        exit 1
    fi
    local reason="the deploy aborted"
    if [ -n "$command" ]; then
        reason="'${command:0:200}' returned non-zero"
    fi
    printf "[deploy %s] ERROR: deploy aborted in phase '%s' (exit %s); the receipt now records that failure\n" \
        "$(date +%H:%M:%S)" "$DEPLOY_PHASE" "$status" >&2
    receipt_fail "$(failure_detail "$reason" "$status")"
    return 0
}

trap finalize_deploy EXIT
# A signal must not be the one abort that leaves the receipt reading as
# in-flight: turn it into an exit so the finalizer records the phase it reached.
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

# ── Scratch root: chosen by measurement, never inherited ────────────────────
# A deploy inherits TMPDIR from whoever launched it. When that launcher is a
# Worker's engine sandbox, TMPDIR is a per-task directory that the sandbox
# removes at teardown, so every `mktemp -d "$TMPDIR/…"` in every child failed
# with ENOENT. `test -d` alone is not proof either — the path can be present and
# unwritable — so each candidate is proved by creating and removing a real
# temporary directory inside it, and the winner is exported so no child picks its
# own.
choose_scratch_root() {
    local candidate probe
    for candidate in "${TMPDIR:-}" "$RUN_DIR" "/tmp"; do
        if [ -z "$candidate" ] || [ ! -d "$candidate" ] || [ ! -w "$candidate" ]; then
            continue
        fi
        probe="$(mktemp -d "$candidate/tofu-deploy-probe.XXXXXX" 2>/dev/null)" || probe=""
        if [ -z "$probe" ]; then
            continue
        fi
        rm -rf -- "$probe" 2>/dev/null || true
        printf '%s\n' "$candidate"
        return 0
    done
    return 1
}

prepare_run_environment() {
    local stamp inherited chosen
    stamp="$(date +%Y%m%dT%H%M%S)"
    phase scratch
    # Child stderr logs live here, and it is the scratch root of last resort. It
    # is deploy-owned under data/scratch (gitignored), so nothing lands in the
    # source tree and no other task's teardown can remove it.
    RUN_DIR="$PROJECT/data/scratch/deploy/$stamp-$$"
    if ! mkdir -p -- "$RUN_DIR" 2>/dev/null; then
        RUN_DIR="${TMPDIR:-/tmp}/tofu-deploy-$stamp-$$"
        if ! mkdir -p -- "$RUN_DIR" 2>/dev/null; then
            RUN_DIR=""
        fi
    fi
    # Reproduce a failure from the newest runs only: the directories kept on a
    # failed deploy are diagnostics, not an archive.
    local stale
    while IFS= read -r stale; do
        if [ -n "$stale" ]; then
            rm -rf -- "$stale" 2>/dev/null || true
        fi
    done < <(ls -1dt "$PROJECT"/data/scratch/deploy/*/ 2>/dev/null | tail -n +11)
    inherited="${TMPDIR:-}"
    if ! chosen="$(choose_scratch_root)"; then
        die "no usable scratch root: TMPDIR='$inherited' is not a writable directory, and neither is $PROJECT/data/scratch/deploy nor /tmp; set TMPDIR to a writable directory"
    fi
    if [ -z "$inherited" ]; then
        say "Scratch root: $chosen (TMPDIR was unset; proved with mktemp -d)."
    elif [ "$chosen" = "$inherited" ]; then
        say "Scratch root: $chosen (inherited TMPDIR, proved with mktemp -d)."
    else
        say "Scratch root: $chosen — inherited TMPDIR='$inherited' is unusable (removed at the teardown of whoever launched this deploy?); using a deploy-owned directory and exporting it to every child."
    fi
    export TMPDIR="$chosen"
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
    guard frontend-build build_frontend_bundle
    say "Frontend bundle published."
}

# The bundle build is its own command so `guard` can name it as a phase (a
# subshell cannot be handed to `guard`, and `guard` owns a child's stdout).
build_frontend_bundle() {
    (cd "$PROJECT" && TOFU_FRONTEND_BUDGET_POLICY=report npm run build:frontend)
}

# Same for the Rust build: the cwd scope stays a subshell, and the phase is
# named so an abort mid-compile records `rust-build` instead of nothing.
build_rust_runtime() {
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
}

if [ "$MODE" = "status" ]; then
    guard status show_status
    exit 0
fi

# Prove a usable scratch root before the first child that needs scratch, and
# export it: `--status` above needs none and must not create a run directory.
prepare_run_environment

if [ "$MODE" = "frontend" ]; then
    build_frontend
    say "Done! Open browser tabs will detect the new bundle automatically (no server restart needed)."
    exit 0
fi

if [ "$SKIP_FRONTEND" -eq 0 ]; then
    build_frontend
fi

say "Building Rust runtime binaries incrementally into target/release/..."
guard rust-build build_rust_runtime

SERVER_BIN="$PROJECT/target/release/tofu-server"
ENGINE_BIN="$PROJECT/target/release/tofu-engine"
SQL_BIN="$PROJECT/target/release/tofu-sql-authority"
MANAGER_BIN="$PROJECT/target/release/tofu-manager"
EXPECTED_SHA="$(sha256sum "$SERVER_BIN" | awk '{print $1}')"

say "Publishing unified release tuple (server=$EXPECTED_SHA)..."
guard publish "$PROJECT/scripts/release_server.sh" "$SERVER_BIN" \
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
    phase manager-activation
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
    RECORD_RC=0
    phase receipt-manager
    "$RECEIPT" manager --release-dir "$RELEASE_DIR" \
        --published-sha "$(json_field "$ACTIVATION_JSON" publishedSha256)" \
        --running-sha "$(json_field "$ACTIVATION_JSON" runningSha256)" \
        --running-pid "$(json_field "$ACTIVATION_JSON" runningPid)" \
        --running-exe "$(json_field "$ACTIVATION_JSON" runningExe)" \
        --evidence "$(json_field "$ACTIVATION_JSON" evidence)" \
        --activation "$ACTIVATION_STATE" >/dev/null 2>&1 || RECORD_RC=$?
    # 3 is the receipt refusing to record this as active, which is the correct
    # outcome for a stale/unmeasured verdict; anything else is a real failure.
    if [ "$RECORD_RC" -ne 0 ] && [ "$RECORD_RC" -ne 3 ]; then
        say "warning: could not record the manager activation in the deploy receipt (deploy_receipt.sh manager exited $RECORD_RC)"
    fi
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
    phase receipt-restarting
    "$RECEIPT" stage --release-dir "$RELEASE_DIR" --state restarting \
        --detail "deploy_local.sh is restarting the managed worker onto $EXPECTED_SHA" >/dev/null \
        || say "warning: could not record the restart phase in the deploy receipt"
fi

phase live-digest
CURRENT_LIVE_SHA="$(live_binary_sha)"
if [ "$CURRENT_LIVE_SHA" = "$EXPECTED_SHA" ]; then
    say "tofu-server is already serving published release $EXPECTED_SHA (skipping redundant restart)."
else
    say "Restarting tofu-server onto published release $EXPECTED_SHA..."
    # The restart gate is its own script so its answer classification can be
    # exercised against a stub `curl` without a live supervisor
    # (`packages/tofu-manager/tests/deploy_restart_gate.rs`). It exits nonzero
    # only when the supervisor's answer says the restart did not happen.
    RESTART_GATE="$PROJECT/scripts/supervisor_restart.sh"
    [ -x "$RESTART_GATE" ] || die "restart gate $RESTART_GATE is missing or not executable"
    guard restart "$RESTART_GATE" --supervisor "$SUPERVISOR" --server "$SERVER" \
        --expected-sha "$EXPECTED_SHA" --project "$PROJECT" \
        || die "Supervisor /restart was not accepted for $EXPECTED_SHA (see the restart diagnostics above)"
fi

# Verify the live server serves the exact published binary digest.
phase live-digest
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
# The smoke gate is the child that killed the 2026-12-12 deploy without
# `die()`: it is guarded so its exit status and stderr tail reach the receipt
# either way. 78 is the gate's own "I could not run at all" (unusable TMPDIR,
# `scripts/smoke_server.sh`), which is reported as such instead of as a failed
# application check.
SMOKE_RC=0
guard smoke "$PROJECT/scripts/smoke_server.sh" "$SERVER" || SMOKE_RC=$?
if [ "$SMOKE_RC" -eq 78 ]; then
    die "the smoke gate could not run: scripts/smoke_server.sh reported an unusable TMPDIR (exit 78, TMPDIR='${TMPDIR:-}')"
fi
if [ "$SMOKE_RC" -ne 0 ]; then
    die "the smoke gate failed for $SERVER: scripts/smoke_server.sh exited $SMOKE_RC"
fi

if [ "$PRUNE_RELEASES" -eq 1 ]; then
    guard prune node - "$PROJECT/data/releases" <<'NODE'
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
    [ "$MANAGER_ACTIVE" -eq 1 ] || die "the published manager $(json_field "$ACTIVATION_JSON" publishedSha256) is not the executing manager (activation '$ACTIVATION_STATE', evidence '$(json_field "$ACTIVATION_JSON" evidence)', running '$(json_field "$ACTIVATION_JSON" runningSha256)'): $(json_field "$ACTIVATION_JSON" detail); the release stays unverified"
    phase receipt-confirm
    "$RECEIPT" confirm --release-dir "$RELEASE_DIR" --live-digest "$EXPECTED_SHA" \
        --detail "smoke_server.sh passed; /api/health digest matched $EXPECTED_SHA" >/dev/null \
        || die "could not confirm the deploy receipt for $RELEASE_DIR (the release stays unverified)"
    say "Deploy receipt confirmed: $EXPECTED_SHA is verified."
fi

guard status show_status
say "Deploy complete and verified!"
