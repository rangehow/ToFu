#!/usr/bin/env bash
# ════════════════════════════════════════════════════════════════
#  deploy_receipt.sh — the durable receipt of one published release
# ════════════════════════════════════════════════════════════════
#
#  Publishing and verification are two steps. `release_server.sh` flips
#  `data/releases/current` before a restarted worker serves the binary and
#  before `smoke_server.sh` has run, so a deploy killed in that window leaves a
#  release that is LIVE and UNAUDITED. This script owns the receipt that makes
#  the difference between "published" and "confirmed" durable:
#
#    data/releases/<sha256>/deploy-receipt.json      (schema
#    tofu.deploy-receipt/v2, always written temp-file + fsync + rename +
#    directory fsync, so a reader sees a complete document or none)
#
#  States, in order, each written only AFTER the step it names:
#    started    the slot directory is being populated (current still old)
#    published  `current` was switched to this slot
#    restarting a supervisor restart was requested for this slot
#    restarted  the supervisor ACCEPTED that restart (or the worker already
#               served these bytes), so this slot's bytes may be the ones
#               serving traffic from here on
#    verified   the live worker served this exact digest, the smoke gate
#               passed, and (when the deploy published a manager) the
#               published manager is the EXECUTING manager
#    failed / rolled-back   the deploy gave up and NOTHING it published is
#               live: re-running the deploy publishes and restarts again, and
#               there is no serving process to disturb first
#    unverified             the deploy gave up AFTER the restart it asked for:
#               `publishedLive` says whether the live server serves these bytes
#               (true), does not (false), or could not be measured (null).
#               `stoppedAt` names the phase and `reason` the exact command and
#               exit code, and `smoke` records whether the smoke gate ran.
#
#  A kill leaves the last completed state behind, so a killed deploy reads as
#  `unverified` with the phase it reached — never as a verified release.
#
#  THE RETRY RULE. `failed` and `unverified` are not two spellings of the same
#  thing, because what an operator should do next is not the same:
#    `failed`      nothing this deploy published is serving, so re-running the
#                  deploy is safe (`retry.policy: "safe"`).
#    `unverified`  the bytes may already be live, so another deploy would
#                  publish and POST /restart AGAIN — restarting the engine that
#                  just cancelled every Worker it was running, for a reason that
#                  was only bookkeeping. `retry.policy: "reverify-only"`, and
#                  `reverify` (which re-runs the gates against the running
#                  release and never restarts it) is the way back to `verified`.
#  The 2026-12-13 failure this encodes: a `--reuse-build` deploy published,
#  restarted the engine, and then died ONE SECOND after the new server answered
#  `/api/health` — in `frontend-serve`, reporting `live manifest none (HTTP 200)`
#  because the sink it hashed (`mktemp` under the inherited `TMPDIR`) had been
#  removed with the sandbox of the engine that the restart itself shut down. The
#  receipt read `failed` with `smoke.ran=false`, so it looked like nothing had
#  shipped and was retried into another restart.
#  `retry` answers that question for a driver instead of leaving it to prose.
#
#  Publishing a manager (`--manager-sha`) is not activating it. The receipt
#  therefore carries the measurement the deploy made (`manager` command):
#    managerSha256         the published manager digest
#    managerRunningSha256  the digest of the image the running manager executes
#    managerActive         true only when those are the same image
#    managerActivation     active | stale | unmeasured | not-published | pending
#  A slot that publishes a manager can never be `confirmed` while
#  `managerActive` is not true: a `verified` receipt whose published manager is
#  not the executing one describes a manager that is not reading receipts,
#  not projecting `releaseVerification`/`workerRuntime`, and not warning.
#
#  Terminal states are not a sentence. `confirm` refuses a receipt that already
#  ended `failed`/`rolled-back` (an abort is not a confirmation), so a deploy
#  that aborted on a bookkeeping defect AFTER the restart really succeeded could
#  never record the smoke that actually passed: the only route to an honest
#  `verified` receipt was another full deploy, i.e. another restart of a release
#  that was already serving. `reverify` closes that hole by re-deriving the
#  verdict from live facts instead of trusting the path that produced the
#  receipt: it re-runs every gate itself (published server digest vs
#  `/api/health`, published engine digest vs the digest the engine measured
#  from its own image and bound to its live pid in `execution-service.json`, the
#  manager prover, and the smoke gate), and writes
#  `verified` only when all of them pass NOW. It never deletes or rewrites the
#  earlier `history`: the `failed` entry stays, and the new entry records
#  `reverified`, every measured digest and which gates the aborted run had not
#  proven. A failing gate writes nothing terminal, names the gate and exits 6,
#  and a published slot whose `sourceRevision` is not the receipt's is refused
#  outright (smoke evidence must not be attached to the wrong build).
#
#  `history` is the evidence trail, and it is append-only in a way a reader can
#  CHECK. Each entry carries `prevSha256`: the SHA-256 of the previous entry's
#  canonical serialization (below), or null on the first entry. So a rewritten
#  entry is detectable from the receipt alone — the next entry's link stops
#  matching — instead of resting on a writer's promise. The 2026-12-12 audit
#  could show the original `failed` entry (deploy aborted: Supervisor /restart
#  failed with HTTP 200 (curl exit 23)) was still there, byte-identical to the
#  `previousFailure` snapshot, but not that it had been PRESERVED: no earlier
#  copy existed anywhere, so "append-only" was unprovable.
#
#    canonical entry   the entry object alone, no trailing newline, serialized
#                      with object keys sorted by the byte order of their UTF-8
#                      encoding, no spaces (`{"at":"…","detail":"…","state":
#                      "failed","prevSha256":"…"}`); strings escaped exactly as
#                      JSON.stringify escapes them (raw UTF-8 for non-ASCII);
#                      integers only (a float has no shared canonical form:
#                      Rust writes 1.0 where JavaScript writes 1); null / true /
#                      false as written.
#    prevSha256        sha256(canonical(previous entry)), hex, lower case;
#                      null on the first entry of a history.
#
#  packages/tofu-manager/src/deploy_receipt.rs implements the same
#  canonicalization (`canonical_history_entry`, `history_entry_sha256`,
#  `append_history_entry`); a Rust test writes an entry through THIS script,
#  rebuilds the same content in Rust and compares the hashes, and appends an
#  entry with the Rust writer for `verify-chain` to accept, so the chain cannot
#  break across the two writers without a test failing.
#
#  Entries written before the chain existed carry no `prevSha256`. Those are
#  never back-filled with hashes nobody measured and the live receipt is never
#  rewritten: `verify-chain` reports them as an `unanchored-prefix` — evidence
#  nobody has — and verifies the entries that do link.
#
#  Usage:
#    deploy_receipt.sh begin   --release-dir DIR [--revision REV]
#                              [--server-sha SHA] [--manager-sha SHA]
#                              [--previous-sha SHA] [--deploy-id ID]
#    deploy_receipt.sh stage   --release-dir DIR --state published|restarting
#                              [--detail TEXT] [--http-status CODE]
#    deploy_receipt.sh manager --release-dir DIR --published-sha SHA
#                              --running-sha SHA [--running-pid PID]
#                              [--running-exe PATH] [--evidence NAME]
#                              [--activation active|stale|unmeasured]
#                              [--detail TEXT]
#    deploy_receipt.sh confirm --release-dir DIR [--live-digest SHA]
#                              [--live-frontend-manifest-sha SHA]
#                              [--detail TEXT]      exit 5 if the manager is
#                              published but not proven to be executing,
#                              exit 7 if the live frontend manifest is not the
#                              one the build block names
#    deploy_receipt.sh provenance --release-dir DIR --build JSON
#                              record WHERE the published bytes came from: the
#                              build receipt an audited build wrote, or the fact
#                              that this deploy compiled them. Changes no state
#                              and appends no history entry (the phases are the
#                              history; this is a measurement of the artifacts).
#                              A `kind: "tree"` artifact (the frontend bundle)
#                              must also declare `source` — WHERE the served
#                              bytes come from — because a tree with no declared
#                              source is a silent third option.
#                              exit 2 an unusable --build, 7 provenance for
#                              bytes other than the ones this release published
#    deploy_receipt.sh restarted --release-dir DIR [--http-status CODE]
#                              [--already-serving] record that the restart this
#                              slot asked for was ACCEPTED (or that the worker
#                              already served these bytes, so none was needed);
#                              changes the state to `restarted`, nothing else
#    deploy_receipt.sh smoke   --release-dir DIR --exit N [--ok|--failed]
#                              [--detail TEXT] record that the smoke gate RAN and
#                              what it decided, without ending the receipt: a
#                              gate that ran and failed must not read the same as
#                              one that never ran (`smoke.ran=false`)
#    deploy_receipt.sh fail    --release-dir DIR [--state failed|rolled-back|unverified]
#                              [--stopped-at PHASE] [--reason "CMD EXIT N"]
#                              [--published-live true|false|unknown]
#                              [--detail TEXT] the state follows from whether the
#                              published bytes are live: `failed` when they are
#                              not, `unverified` when they are or cannot be told
#                              apart, and the receipt gains `stoppedAt`, `reason`,
#                              `publishedLive` and the `retry` rule
#    deploy_receipt.sh retry   [--release-dir DIR | --release-root DIR] [--json]
#                              the one question a driver has to ask before
#                              re-running the deploy: exit 0 re-running is safe
#                              (nothing published is live), 4 DO NOT — the bytes
#                              are (or may be) live, run `reverify` instead,
#                              5 nothing to retry (already verified), 1 no receipt
#    deploy_receipt.sh reverify --release-dir DIR [--server URL]
#                              [--supervisor URL] [--smoke-script PATH]
#                              [--prover PATH] [--execution-service PATH]
#                              [--project DIR] [--detail TEXT]
#                              exit 0 verified from live gates, 6 a gate failed
#    deploy_receipt.sh show    [--release-root DIR | --release-dir DIR] [--json]
#                              exit 0 verified, 3 unverified/absent, 1 no release root
#    deploy_receipt.sh verify-chain [--release-root DIR | --release-dir DIR] [--json]
#                              recompute the `history` chain, write nothing
#                              exit 0 ok / unanchored-prefix, 5 BROKEN, 1 no receipt
#
#  `show` reproduces the Rust predicate in
#  `packages/tofu-manager/src/deploy_receipt.rs`; the tests there drive both
#  readers over the same trees and fail when they disagree. Legacy
#  `tofu.deploy-receipt/v1` receipts stay readable: one that published a
#  manager reads as `unverified`/`manager-activation-unrecorded`, because that
#  schema never asked which image was executing.
#
set -euo pipefail

PROJECT="$(cd "$(dirname "$0")/.." && pwd -P)"

# Print the header comment block as the usage text.
usage() {
    awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$0"
}

COMMAND="${1:-}"
case "$COMMAND" in
    -h|--help|help) usage; exit 0 ;;
esac
if [ -n "$COMMAND" ]; then shift; fi

RELEASE_DIR=""
RELEASE_ROOT=""
STATE=""
DETAIL=""
HTTP_STATUS=""
LIVE_DIGEST=""
LIVE_FRONTEND_MANIFEST_SHA=""
REVISION=""
SERVER_SHA=""
MANAGER_SHA=""
PUBLISHED_SHA=""
RUNNING_SHA=""
RUNNING_PID=""
RUNNING_EXE=""
EVIDENCE=""
ACTIVATION=""
PREVIOUS_SHA=""
DEPLOY_ID=""
PROJECT_ARG=""
BUILD_JSON=""
SERVER_URL=""
SUPERVISOR_URL=""
SMOKE_SCRIPT=""
PROVER=""
EXECUTION_SERVICE=""
STOPPED_AT=""
REASON=""
PUBLISHED_LIVE=""
SMOKE_OK=""
SMOKE_EXIT=""
ALREADY_SERVING=0
SUPERVISOR_EXPLICIT=0
SERVING_MODE=""
JSON=0

while [ "$#" -gt 0 ]; do
    case "$1" in
        --release-dir) RELEASE_DIR="${2:?--release-dir needs a directory}"; shift 2 ;;
        --release-root) RELEASE_ROOT="${2:?--release-root needs a directory}"; shift 2 ;;
        --state) STATE="${2:?--state needs a value}"; shift 2 ;;
        --detail|--deploy-detail) DETAIL="${2:-}"; shift 2 ;;
        --http-status) HTTP_STATUS="${2:-}"; shift 2 ;;
        --live-digest) LIVE_DIGEST="${2:-}"; shift 2 ;;
        --live-frontend-manifest-sha|--live-frontend-digest) LIVE_FRONTEND_MANIFEST_SHA="${2:-}"; shift 2 ;;
        --revision|--source-revision) REVISION="${2:-}"; shift 2 ;;
        --server-sha) SERVER_SHA="${2:-}"; shift 2 ;;
        --manager-sha) MANAGER_SHA="${2:-}"; shift 2 ;;
        --published-sha|--manager-published-sha) PUBLISHED_SHA="${2:-}"; shift 2 ;;
        --running-sha|--manager-running-sha) RUNNING_SHA="${2:-}"; shift 2 ;;
        --running-pid|--manager-running-pid) RUNNING_PID="${2:-}"; shift 2 ;;
        --running-exe|--manager-running-exe) RUNNING_EXE="${2:-}"; shift 2 ;;
        --evidence) EVIDENCE="${2:-}"; shift 2 ;;
        --activation|--manager-activation) ACTIVATION="${2:-}"; shift 2 ;;
        --previous-sha) PREVIOUS_SHA="${2:-}"; shift 2 ;;
        --deploy-id) DEPLOY_ID="${2:?--deploy-id needs a value}"; shift 2 ;;
        --build) BUILD_JSON="${2:-}"; shift 2 ;;
        --project) PROJECT_ARG="${2:?--project needs a directory}"; shift 2 ;;
        --server) SERVER_URL="${2:?--server needs a URL}"; shift 2 ;;
        --supervisor) SUPERVISOR_URL="${2:?--supervisor needs a URL}"; SUPERVISOR_EXPLICIT=1; shift 2 ;;
        --serving) SERVING_MODE="${2:?--serving needs live|off|auto}"; shift 2 ;;
        --smoke-script) SMOKE_SCRIPT="${2:?--smoke-script needs a path}"; shift 2 ;;
        --prover) PROVER="${2:?--prover needs a path}"; shift 2 ;;
        --execution-service) EXECUTION_SERVICE="${2:?--execution-service needs a path}"; shift 2 ;;
        --stopped-at) STOPPED_AT="${2:?--stopped-at needs a phase}"; shift 2 ;;
        --reason) REASON="${2:?--reason needs a sentence}"; shift 2 ;;
        --published-live) PUBLISHED_LIVE="${2:?--published-live needs true|false|unknown}"; shift 2 ;;
        --exit) SMOKE_EXIT="${2:?--exit needs a status}"; shift 2 ;;
        --ok) SMOKE_OK=1; shift ;;
        --failed) SMOKE_OK=0; shift ;;
        --already-serving) ALREADY_SERVING=1; shift ;;
        --json) JSON=1; shift ;;
        -h|--help)
            usage
            exit 0
            ;;
        *) echo "deploy_receipt: unknown option $1" >&2; exit 2 ;;
    esac
done

case "$COMMAND" in
    begin|stage|manager|confirm|fail|reverify|provenance|frontend|show|verify-chain|restarted|smoke|retry) ;;
    "")
        usage >&2
        exit 2
        ;;
    *) echo "deploy_receipt: unknown command $COMMAND" >&2; exit 2 ;;
esac

if [ -n "$PROJECT_ARG" ]; then
    PROJECT="$(cd "$PROJECT_ARG" && pwd -P)"
fi

if [ -z "$RELEASE_ROOT" ]; then
    RELEASE_ROOT="$PROJECT/data/releases"
fi

# `reverify` re-runs the gates against the live host, so it needs the addresses
# and the gate scripts the deploy itself uses. They default exactly where
# `deploy_local.sh` finds them and can be pointed elsewhere (that is how the
# tests substitute a stub server, prover and smoke gate).
SERVER_URL="${SERVER_URL:-http://127.0.0.1:${PORT:-15000}}"
SUPERVISOR_URL="${SUPERVISOR_URL:-http://127.0.0.1:${TOFU_SUPERVISOR_PORT:-15001}}"
SMOKE_SCRIPT="${SMOKE_SCRIPT:-$PROJECT/scripts/smoke_server.sh}"
PROVER="${PROVER:-$PROJECT/scripts/manager_activation.sh}"
EXECUTION_SERVICE="${EXECUTION_SERVICE:-$PROJECT/data/execution-service.json}"
DEPLOY_RECEIPT_PROJECT="$PROJECT"
DEPLOY_RECEIPT_SERVER="$SERVER_URL"
DEPLOY_RECEIPT_SUPERVISOR="$SUPERVISOR_URL"
DEPLOY_RECEIPT_SMOKE="$SMOKE_SCRIPT"
DEPLOY_RECEIPT_PROVER="$PROVER"
DEPLOY_RECEIPT_EXECUTION_SERVICE="$EXECUTION_SERVICE"
# The caller may hand the `build` block over on the command line (`--build`) or
# in the environment; the deploy uses the environment so the block never has to
# survive shell quoting.
DEPLOY_RECEIPT_BUILD="${BUILD_JSON:-${DEPLOY_RECEIPT_BUILD:-}}"
# What the LIVE server was measured serving (`/static/vite/manifest.json`), so a
# receipt cannot end `verified` while the browser would fetch another bundle.
DEPLOY_RECEIPT_LIVE_FRONTEND="$LIVE_FRONTEND_MANIFEST_SHA"

# ── the serving image ───────────────────────────────────────────────────────
# A receipt is a statement about PUBLISHED bytes; `managerActive` was measured
# once, at deploy time, and the supervisor can be re-exec'd afterwards. On
# 2026-12-13 that made every reader repeat "manager 16c76f0170c3 executing as
# pid 3683" while pid 3683 ran `target/debug/tofu-manager`, and no external
# prover could correct it: the manager is non-dumpable, so `/proc/<pid>/exe` is
# EACCES even for the same uid. Only the manager can answer this, from its own
# `/proc/self/exe`, which `/health` now carries as `executable`.
#
# So `show` re-measures instead of remembering, but only where a live tree is
# actually being asked about: the project's own release tree, or a supervisor
# the caller named. A fixture (`--release-root` somewhere else, every test) is
# read from its receipt alone, so both readers stay comparable and a test never
# measures the developer's machine. `--serving live|off` overrides, and
# `TOFU_RECEIPT_SERVING=off` turns the probe off for a whole run.
DEPLOY_RECEIPT_SERVING_SCOPE=off
if [ "$COMMAND" = show ]; then
    DEPLOY_RECEIPT_SERVING_SCOPE=""
    if [ -n "$SERVING_MODE" ]; then
        case "$SERVING_MODE" in
            live) DEPLOY_RECEIPT_SERVING_SCOPE=live ;;
            off) DEPLOY_RECEIPT_SERVING_SCOPE=off ;;
            auto) DEPLOY_RECEIPT_SERVING_SCOPE="" ;;
            *) echo "deploy_receipt: --serving takes live|off|auto" >&2; exit 2 ;;
        esac
    fi
    if [ -z "$DEPLOY_RECEIPT_SERVING_SCOPE" ]; then
        DEPLOY_RECEIPT_SERVING_SCOPE=off
        if [ "$SUPERVISOR_EXPLICIT" = 1 ]; then
            DEPLOY_RECEIPT_SERVING_SCOPE=live
        else
            # Resolve the slot the way `show` will, then ask whether it lives in
            # THIS project's release tree.
            LIVE_SLOT="$(cd "${RELEASE_DIR:-$RELEASE_ROOT/current}" 2>/dev/null && pwd -P || true)"
            if [ -n "$LIVE_SLOT" ] && [ "${LIVE_SLOT#"$PROJECT/data/releases"/}" != "$LIVE_SLOT" ]; then
                DEPLOY_RECEIPT_SERVING_SCOPE=auto-live
            fi
        fi
    fi
    if [ "${TOFU_RECEIPT_SERVING:-}" = off ]; then
        DEPLOY_RECEIPT_SERVING_SCOPE=off
    fi
fi

DEPLOY_RECEIPT_SERVING=""
if [ "$DEPLOY_RECEIPT_SERVING_SCOPE" = live ]; then
    # Read-only: a GET, three seconds, no retry, and a failure is evidence too
    # (an unreachable manager measured nothing, and says so).
    DEPLOY_RECEIPT_SERVING="$(curl -fsS --max-time 3 "${SUPERVISOR_URL%/}/health" 2>/dev/null || true)"
elif [ "$DEPLOY_RECEIPT_SERVING_SCOPE" = auto-live ]; then
    # Auto-probed default `show` on this project's own release tree: measure the
    # live supervisor ONLY when it answers for THIS project, so a throwaway
    # fixture tree is never misjudged against an unrelated host supervisor.
    AUTO_SERVING="$(curl -fsS --max-time 3 "${SUPERVISOR_URL%/}/health" 2>/dev/null || true)"
    if [ -n "$AUTO_SERVING" ] && node -e '
const fs = require("node:fs");
const project = fs.realpathSync(process.argv[1]);
let reply = null;
try { reply = JSON.parse(process.argv[2]); } catch { process.exit(1); }
if (!reply || typeof reply !== "object" || Array.isArray(reply)) process.exit(1);
if (!Array.isArray(reply.projects)) process.exit(0);
const matches = reply.projects.some((entry) => {
  if (typeof entry !== "string" || !entry.trim()) return false;
  try { return fs.realpathSync(entry) === project; } catch { return entry.replace(/\/+$/, "") === project.replace(/\/+$/, ""); }
});
process.exit(matches ? 0 : 1);
' "$PROJECT" "$AUTO_SERVING" 2>/dev/null; then
        DEPLOY_RECEIPT_SERVING_SCOPE=live
        DEPLOY_RECEIPT_SERVING="$AUTO_SERVING"
    else
        DEPLOY_RECEIPT_SERVING_SCOPE=off
    fi
fi
export DEPLOY_RECEIPT_PROJECT DEPLOY_RECEIPT_SERVER DEPLOY_RECEIPT_SUPERVISOR \
    DEPLOY_RECEIPT_SMOKE DEPLOY_RECEIPT_PROVER DEPLOY_RECEIPT_EXECUTION_SERVICE \
    DEPLOY_RECEIPT_BUILD DEPLOY_RECEIPT_FRONTEND DEPLOY_RECEIPT_LIVE_FRONTEND \
    DEPLOY_RECEIPT_SERVING_SCOPE DEPLOY_RECEIPT_SERVING

exec node - "$COMMAND" "$JSON" "$RELEASE_DIR" "$RELEASE_ROOT" "$STATE" "$DETAIL" \
    "$HTTP_STATUS" "$LIVE_DIGEST" "$REVISION" "$SERVER_SHA" "$MANAGER_SHA" \
    "$PREVIOUS_SHA" "$DEPLOY_ID" "$PUBLISHED_SHA" "$RUNNING_SHA" "$RUNNING_PID" \
    "$RUNNING_EXE" "$EVIDENCE" "$ACTIVATION" "$STOPPED_AT" "$REASON" \
    "$PUBLISHED_LIVE" "$SMOKE_OK" "$SMOKE_EXIT" "$ALREADY_SERVING" <<'NODE'
const childProcess = require("node:child_process");
const crypto = require("node:crypto");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

const [
  command,
  jsonFlag,
  releaseDirArg,
  releaseRootArg,
  stateArg,
  detail,
  httpStatus,
  liveDigest,
  revision,
  serverSha,
  managerSha,
  previousSha,
  deployId,
  publishedShaArg,
  runningShaArg,
  runningPidArg,
  runningExeArg,
  evidenceArg,
  activationArg,
  stoppedAtArg,
  reasonArg,
  publishedLiveArg,
  smokeOkArg,
  smokeExitArg,
  alreadyServingArg,
] = process.argv.slice(2);

const liveFrontendManifestSha = String(process.env.DEPLOY_RECEIPT_LIVE_FRONTEND || "").trim().toLowerCase();

const SCHEMA = "tofu.deploy-receipt/v2";
// v1 receipts were written before the deploy measured manager activation.
// They stay readable; a v1 receipt that published a manager cannot be read as
// verified, because the schema never asked which image was executing.
const SCHEMA_V1 = "tofu.deploy-receipt/v1";
const RECEIPT_FILE = "deploy-receipt.json";
const MANIFEST_FILE = "manifest.json";
const HISTORY_LIMIT = 40;
const VERIFIED = "verified";
// The two ways a deploy can give up, which are NOT interchangeable: `failed`
// says nothing this deploy published is serving, `unverified` says the restart it
// asked for was accepted, so these bytes may already be serving traffic.
const FAILED = "failed";
const ROLLED_BACK = "rolled-back";
const UNVERIFIED_STATE = "unverified";
const RESTARTED = "restarted";
const MANAGER_ACTIVE = "active";
const MANAGER_PENDING = "pending";
const MANAGER_NOT_PUBLISHED = "not-published";

function formatLocalIso(date = new Date()) {
  const pad = (n) => String(n).padStart(2, "0");
  const offsetMin = -date.getTimezoneOffset();
  const sign = offsetMin >= 0 ? "+" : "-";
  const absMin = Math.abs(offsetMin);
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}`
    + `T${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`
    + `${sign}${pad(Math.floor(absMin / 60))}${pad(absMin % 60)}`;
}

function fail(message, code = 1) {
  process.stderr.write(`deploy_receipt: ${message}\n`);
  process.exit(code);
}

function resolveDir(raw, root) {
  const candidate = raw ? path.resolve(raw) : path.resolve(root, "current");
  try {
    return fs.realpathSync(candidate);
  } catch {
    return candidate;
  }
}

function readReceipt(dir) {
  const file = path.join(dir, RECEIPT_FILE);
  let text;
  try {
    text = fs.readFileSync(file, "utf8");
  } catch (error) {
    return { file, document: null, missing: error.code === "ENOENT", error: error.message };
  }
  try {
    const parsed = JSON.parse(text);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
      return { file, document: null, missing: false, error: "receipt is not a JSON object" };
    }
    return { file, document: parsed, missing: false, error: null };
  } catch (error) {
    return { file, document: null, missing: false, error: error.message };
  }
}

function readManifest(dir) {
  try {
    const parsed = JSON.parse(fs.readFileSync(path.join(dir, MANIFEST_FILE), "utf8"));
    return parsed && typeof parsed === "object" && !Array.isArray(parsed) ? parsed : {};
  } catch {
    return {};
  }
}

// Atomic, durable replace: temp file in the same directory, fsync the file,
// rename over the receipt, then fsync the directory so the rename survives a
// power loss. A reader therefore never observes a half-written receipt.
function writeReceipt(dir, document) {
  fs.mkdirSync(dir, { recursive: true });
  const target = path.join(dir, RECEIPT_FILE);
  const temporary = path.join(dir, `.${RECEIPT_FILE}.${process.pid}.tmp`);
  const text = `${JSON.stringify(document, null, 2)}\n`;
  const fd = fs.openSync(temporary, "w", 0o644);
  try {
    fs.writeFileSync(fd, text);
    fs.fsyncSync(fd);
  } finally {
    fs.closeSync(fd);
  }
  fs.renameSync(temporary, target);
  try {
    const dirFd = fs.openSync(dir, "r");
    try {
      fs.fsyncSync(dirFd);
    } finally {
      fs.closeSync(dirFd);
    }
  } catch {
    // Directory fsync is unsupported on some filesystems; the rename itself is
    // still atomic, so the worst case is a lost receipt after a crash, which
    // reads as unverified rather than as verified.
  }
  return target;
}

function str(value) {
  return typeof value === "string" ? value : "";
}

function trusty(value) {
  if (value === true) return true;
  if (typeof value === "string") return value.trim() !== "" && value !== "0" && value !== "false";
  if (typeof value === "number") return value !== 0;
  return false;
}

// ── the retry rule ──────────────────────────────────────────────────────────
// What a driver (an operator, an agent, a script) must do next, derived from
// what this receipt MEASURED about the live server — never from the wording of
// the state it happens to end in. `failed` and `unverified` are different
// answers:
//   verified               nothing to retry.
//   publishedLive false    nothing this deploy published is serving, so a
//                          re-deploy disturbs no serving process: `safe`.
//   publishedLive true     these bytes are live NOW. Another deploy would
//                          publish and POST /restart again, and each restart
//                          stops the engine that is running every Worker: only
//                          re-run the gates (`reverify`), which never restarts.
//   publishedLive null     live-ness was not measured. "Probably not live" is
//                          not proof, so it gets the same answer as `true`.
const RETRY_DEPLOY = "safe";
const RETRY_REVERIFY = "reverify-only";
const RETRY_NONE = "none";

// `undefined` (the field is absent, e.g. a receipt written before the rule
// existed) is distinct from `null` (it was measured and could not be told) and
// is reported as such: the first is a gap in the record, the second a fact.
function parseLiveFlag(value) {
  if (value === true || value === "true") return true;
  if (value === false || value === "false") return false;
  if (value === null || value === "unknown" || value === undefined || value === "") return null;
  return undefined;
}

function retryRuleFor(document, override) {
  const recorded = arguments.length > 1 ? override : parseLiveFlag(document.publishedLive);
  const known = arguments.length > 1 ? true : Object.prototype.hasOwnProperty.call(document, "publishedLive");
  const state = str(document.state);
  const slot = str(document.releaseDir) || "data/releases/current";
  const reverify = `scripts/deploy_receipt.sh reverify --release-dir ${slot}`;
  if (state === VERIFIED) {
    return {
      policy: RETRY_NONE,
      publishedLive: recorded,
      why: "the release is verified: re-running the deploy would publish and restart it again for nothing",
      how: "",
    };
  }
  if (recorded === false) {
    return {
      policy: RETRY_DEPLOY,
      publishedLive: false,
      why: "nothing this deploy published is serving (the live server reports other bytes), so re-running the deploy disturbs no serving process",
      how: "make deploy",
    };
  }
  if (recorded === true) {
    return {
      policy: RETRY_REVERIFY,
      publishedLive: true,
      why: "the published bytes are ALREADY LIVE: re-running the deploy would publish and POST /restart again, stopping the engine that is serving them and cancelling every Worker it runs",
      how: reverify,
    };
  }
  return {
    policy: RETRY_REVERIFY,
    publishedLive: null,
    why: known
      ? "the live server could not be measured, so 'nothing is live' is not proven: re-running the deploy could stop an engine that is serving these bytes"
      : "this receipt does not record whether the published bytes are live (it predates the retry rule), so re-running the deploy could stop an engine that is serving them",
    how: reverify,
  };
}

// One line a human reads before deciding to press enter again.
function retrySentence(rule) {
  if (rule.policy === RETRY_DEPLOY) {
    return `retry: safe to re-run the deploy — ${rule.why}`;
  }
  if (rule.policy === RETRY_REVERIFY) {
    return `retry: DO NOT re-run the deploy — ${rule.why}; re-derive the verdict with '${rule.how}'`;
  }
  return `retry: nothing to retry — ${rule.why}`;
}

// A receipt that published a manager is only verified when the deploy proved
// that image is the one executing. `managerActive` alone is not enough: the
// running digest it recorded must still name the published manager.
//
// This reads the DOCUMENT, so it can only answer "was the published manager
// executing when the deploy measured it?". Whether it is executing NOW is the
// serving gate below, which needs a fresh answer from the manager itself.
function managerExecuting(document) {
  const published = str(document.managerSha256);
  if (!published) return true;
  if (!trusty(document.managerActive)) return false;
  const running = str(document.managerRunningSha256);
  return !running || running === published;
}

// ── what serves, measured now ───────────────────────────────────────────────
// `SERVING` is `null` when this reader did not measure anything (a fixture
// tree, `--serving off`), and an object — possibly one that measured no digest,
// because no supervisor answered — when it did. The two are different answers:
// "I did not look" never demotes a receipt, "I looked and could not measure"
// does.
const SERVING =
  str(process.env.DEPLOY_RECEIPT_SERVING_SCOPE) === "live"
    ? readServingImage(str(process.env.DEPLOY_RECEIPT_SERVING))
    : null;

function readServingImage(raw) {
  let reply = null;
  if (raw) {
    try {
      const parsed = JSON.parse(raw);
      if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) reply = parsed;
    } catch {
      reply = null;
    }
  }
  const executable =
    reply && reply.executable && typeof reply.executable === "object" ? reply.executable : null;
  return {
    reachable: reply !== null,
    // The manager's own `/proc/self/exe` measurement. A manager from before
    // this field existed answers only `binarySha256`: bytes but no path or
    // build, and that is all this reader may claim either.
    path: executable ? str(executable.path) : "",
    sha256: executable ? str(executable.sha256) : reply ? str(reply.binarySha256) : "",
    profile: executable ? str(executable.profile) : "",
    flavour: executable ? str(executable.flavour) : "",
    pathClass: executable ? str(executable.pathClass) : "",
    mtime: executable ? str(executable.mtime) : "",
    mtimeMs: executable ? Number(executable.mtimeMs) || 0 : 0,
    size: executable ? Number(executable.size) || 0 : 0,
    pid: (executable ? Number(executable.pid) || 0 : 0) || (reply ? Number(reply.managerPid) || 0 : 0),
  };
}

// Kept in the same vocabulary as `ServingRelation` in
// packages/tofu-manager/src/deploy_receipt.rs.
const SERVING_UNMEASURED = "unmeasured";
const SERVING_ALIGNED = "aligned";
const SERVING_SAME_BYTES = "same-bytes-other-path";
const SERVING_DEBUG = "debug-build";
const SERVING_NOT_PUBLISHED = "not-published";
const SERVING_NO_MANAGER = "no-manager-published";

function realPath(candidate) {
  try {
    return fs.realpathSync(candidate);
  } catch {
    return candidate;
  }
}

// Where publishing puts the manager this receipt names: the per-digest slot and
// the `manager-current` symlink that points at it.
function publishedManagerPaths(dir, document) {
  const root = path.dirname(dir);
  const published = str(document.managerSha256);
  const paths = [];
  if (published) paths.push(path.join(root, "manager", published, "tofu-manager"));
  paths.push(path.join(root, "manager-current", "tofu-manager"));
  return paths;
}

function isPublishedManagerPath(dir, document, candidate) {
  if (!candidate) return false;
  const resolved = realPath(candidate);
  return publishedManagerPaths(dir, document).some((published) => realPath(published) === resolved);
}

function servingRelationFor(dir, document, image) {
  if (!image) return null;
  // An image that names no digest cannot be compared with anything: not
  // evidence, and not a pass.
  if (!image.sha256) return SERVING_UNMEASURED;
  // A development build is never a verified release, whatever its path or
  // digest says (and a debug binary copied into the published slot is still a
  // debug binary: the build profile is a compile-time fact).
  if (image.profile === "debug") return SERVING_DEBUG;
  const published = str(document.managerSha256);
  if (!published) return SERVING_NO_MANAGER;
  if (image.sha256 !== published) return SERVING_NOT_PUBLISHED;
  return isPublishedManagerPath(dir, document, image.path) ? SERVING_ALIGNED : SERVING_SAME_BYTES;
}

function classify(dir) {
  const slot = path.basename(dir);
  const manifest = readManifest(dir);
  const receipt = readReceipt(dir);
  const document = receipt.document || {};
  const relation = servingRelationFor(dir, document, SERVING);
  const verdict = (trust, reason) => ({
    trust,
    reason,
    slot,
    dir,
    manifest,
    receipt: document,
    serving: SERVING,
    servingRelation: relation,
    servingPathSwap: relation === SERVING_SAME_BYTES,
  });
  if (receipt.missing) return verdict("unverified", "no-receipt");
  if (!receipt.document) return verdict("unverified", `unreadable-receipt: ${receipt.error}`);
  const schema = str(document.schema);
  if (schema !== SCHEMA && schema !== SCHEMA_V1) return verdict("unverified", "unknown-schema");
  // The first question: is the process that would carry out this claim a
  // released artefact at all? A development build makes this host a dev-host
  // whatever the rest of the receipt says, so it outranks every per-deploy
  // detail below (and is why the live defect is labelled instead of lied about).
  if (relation === SERVING_DEBUG) {
    return verdict("dev-host", "serving-debug-binary");
  }
  if (str(document.state) !== VERIFIED) {
    const state = str(document.state);
    return verdict("unverified", state ? `state-${state}` : "state-missing");
  }
  if (!str(document.finishedAt)) return verdict("unverified", "no-finished-at");
  const smoke = document.smoke && typeof document.smoke === "object" ? document.smoke : null;
  if (!smoke || !trusty(smoke.ran)) return verdict("unverified", "smoke-not-run");
  if (!trusty(smoke.ok)) return verdict("unverified", "smoke-failed");
  if (str(document.releaseSha256) !== slot) return verdict("unverified", "slot-mismatch");
  if (str(manifest.sha256) && str(document.serverSha256) !== str(manifest.sha256)) {
    return verdict("unverified", "manifest-mismatch");
  }
  if (str(manifest.sourceRevision) && str(document.sourceRevision) !== str(manifest.sourceRevision)) {
    return verdict("unverified", "revision-mismatch");
  }
  if (str(document.managerSha256) && schema === SCHEMA_V1) {
    return verdict("unverified", "manager-activation-unrecorded");
  }
  if (!managerExecuting(document)) {
    return verdict("unverified", "manager-not-active");
  }
  // The live half of the same question, in the same place `evaluate` puts it:
  // measured bytes that are not the published manager's mean this receipt
  // describes an artefact nobody is serving, and a development build means this
  // host is a dev-host — labelled as such, never as verified.
  if (relation === SERVING_UNMEASURED && str(document.managerSha256)) {
    return verdict("unverified", "serving-artefact-unmeasured");
  }
  if (relation === SERVING_NOT_PUBLISHED) {
    return verdict("unverified", "serving-artefact-not-published");
  }
  // The trail must still be the trail the document's own links describe: a
  // rewritten `failed` entry must not survive as a `verified` receipt. Checked
  // last, exactly like `evaluate`, so it can only demote a receipt that would
  // otherwise read verified and never masks the recorded reason. An unanchored
  // prefix is NOT a break: it is evidence nobody has, reported as `show`'s
  // `historyChain` and by `verify-chain`.
  const chain = verifyChain(document);
  if (chain.status === "broken") {
    return verdict(
      "unverified",
      `history-chain-broken: index ${chain.index} expected ${chain.expected} found ${chain.found}`,
    );
  }
  return verdict("verified", "");
}

function shortSlot(slot) {
  return slot.slice(0, 12);
}

function managerLine(document) {
  const published = str(document.managerSha256);
  if (!published) return "";
  const activation = str(document.managerActivation) || "unrecorded";
  const running = str(document.managerRunningSha256);
  const pid = Number(document.managerRunningPid) || 0;
  if (SERVING) {
    // Something was measured: the published digest is still worth naming, but
    // the record of what was executing at deploy time is not — `servingLine`
    // says what serves now, and a receipt may not imply present tense.
    return `, manager ${shortSlot(published)} published`
      + `${activation === MANAGER_ACTIVE ? "" : ` (activation '${activation}')`}`;
  }
  if (activation === MANAGER_ACTIVE && running === published) {
    const evidence = document.managerEvidence && typeof document.managerEvidence === "object"
      ? document.managerEvidence
      : {};
    const measuredAt = str(evidence.measuredAt);
    return `, manager ${shortSlot(published)} recorded executing${pid ? ` as pid ${pid}` : ""}`
      + `${measuredAt ? ` at ${measuredAt}` : ""} (recorded at deploy time, not re-measured since)`;
  }
  return `, manager ${shortSlot(published)} activation '${activation}'`
    + `${running ? ` (running ${shortSlot(running)}${pid ? ` pid ${pid}` : ""})` : ""}`;
}

// The retry rule reads the RECORD, so a receipt whose state says `verified`
// would answer "nothing to retry" even while a debug build serves it and no
// gate can confirm anything. The serving finding outranks that answer.
function servingRetryOverride(verdict, rule) {
  const how = `scripts/deploy_receipt.sh show --release-dir ${verdict.dir} --serving live`;
  const image = verdict.serving || {};
  let why = "";
  if (verdict.servingRelation === SERVING_DEBUG) {
    why = `${image.path || "an unnamed path"} is a development build: the published manager is not what serves this release, and re-deploying the release bytes cannot change that`;
  } else if (verdict.servingRelation === SERVING_NOT_PUBLISHED) {
    why = "the manager that would carry out this deploy is not the one the receipt published, so its gates cannot confirm this release until the published manager runs";
  } else if (verdict.servingRelation === SERVING_UNMEASURED) {
    why = "nothing measured the image that serves this release, so no gate can confirm it until the manager answers";
  }
  if (!why) return rule;
  return { policy: RETRY_NONE, publishedLive: rule.publishedLive, why, how };
}

// What actually serves, said by the image that is doing it. Only ever printed
// from a measurement: the record above is labelled as a record.
function servingLine(verdict) {
  const image = verdict.serving;
  if (!image) return "";
  const named = image.path || "an unnamed path";
  const digest = image.sha256 ? `sha256 ${shortSlot(image.sha256)}` : "no digest reported";
  const build = image.profile ? `${image.profile} build` : "build unrecorded";
  const mtime = image.mtime ? `, mtime ${image.mtime}` : "";
  const pid = image.pid ? `, pid ${image.pid}` : "";
  const clause = `${named} (${build}, ${digest}${mtime}${pid})`;
  switch (verdict.servingRelation) {
    case SERVING_ALIGNED:
      return `, served by ${clause} — the published manager, in place`;
    case SERVING_SAME_BYTES:
      return `, served by ${clause} — the published bytes, not from the published path`;
    case SERVING_DEBUG:
      return `, served by ${clause} — a DEVELOPMENT build, so this host is a dev-host:`
        + " no receipt can describe what it serves as a verified release";
    case SERVING_NOT_PUBLISHED:
      return `, served by ${clause} — NOT the published manager`;
    case SERVING_NO_MANAGER:
      return `, served by ${clause} (this deploy published no manager)`;
    default:
      return image.reachable
        ? `, and the serving image could not be measured (${named} reported no digest)`
        : ", and nothing answered the supervisor, so the serving image could not be measured";
  }
}

// Which build produced the bytes this slot serves: an audited build whose receipt
// the deploy re-hashed (`--reuse-build`), or a compile that happened inside the
// deploy. The 2026-12-12 receipt could not answer that question at all, so a
// verified second build read exactly like the audited first one.
// The frontend half of the same answer. A receipt that says which binary serves
// traffic but not which bundle is served cannot be audited from its own bytes:
// that is how a checkout with no manifest read as verified.
function frontendLine(document) {
  const build = document.build && typeof document.build === "object" ? document.build : null;
  const frontend = build && build.frontend && typeof build.frontend === "object" ? build.frontend : null;
  if (!frontend) return "";
  const manifest = shortSlot(str(frontend.manifestSha256));
  const tree = shortSlot(str(frontend.treeSha256));
  const source = str(frontend.source) || "unrecorded-source";
  const files = Number(frontend.files) || 0;
  const entry = str(frontend.entryChunk);
  return `, frontend ${str(frontend.path) || "static/vite"} served from '${source}'`
    + ` (manifest ${manifest}, tree ${tree}, ${files} files${entry ? `, entry ${entry}` : ""})`;
}

function buildLine(document) {
  const build = document.build && typeof document.build === "object" ? document.build : null;
  if (!build) return "";
  const provider = str(build.provider) || "unknown";
  const artifacts = Array.isArray(build.artifacts) ? build.artifacts.length : 0;
  const locked = trusty(build.locked) ? "--locked" : "NOT --locked";
  const frontend = frontendLine(document);
  if (trusty(build.reused)) {
    const receipt = str(build.receipt) ? path.basename(str(build.receipt)) : "an unnamed receipt";
    const revision = shortSlot(str(build.sourceRevision));
    const receiptSha = shortSlot(str(build.receiptSha256));
    return `, bytes from the audited build ${receipt} (${revision}, ${locked}, ${artifacts} artifacts re-hashed, receipt sha256 ${receiptSha})${frontend}`;
  }
  if (provider === "prebuilt-on-disk") {
    // `--no-build`: the operator asked for the bytes already on disk. Say that,
    // instead of "built in this deploy", which would be a false measurement.
    return `, bytes taken from target/release with no build receipt (--no-build, ${locked}, ${artifacts} artifacts re-hashed)${frontend}`;
  }
  return `, bytes built in this deploy by ${provider} (${locked}; no audited build receipt)${frontend}`;
}

function describe(verdict) {
  if (verdict.trust === "verified") {
    const finished = str(verdict.receipt.finishedAt);
    const smoke = verdict.receipt.smoke && str(verdict.receipt.smoke.detail);
    const reverified = trusty(verdict.receipt.reverified)
      ? `, reverified ${str(verdict.receipt.reverifiedAt) || "unknown"} by re-running every gate`
        + `${verdict.receipt.previousFailure && str(verdict.receipt.previousFailure.state)
          ? ` (the original receipt had ended '${str(verdict.receipt.previousFailure.state)}')`
          : ""}`
      : "";
    return `release ${shortSlot(verdict.slot)} is VERIFIED (deploy ${str(verdict.receipt.deployId)} finished ${finished}, smoke ok: ${smoke || "ok"}${managerLine(verdict.receipt)}${servingLine(verdict)}${buildLine(verdict.receipt)}${reverified})`;
  }
  if (verdict.trust === "dev-host") {
    // The honest label for the live defect: the receipt is untouched and still
    // says `verified`, and the release may well be serving traffic — but a
    // development build is what serves it, so nothing here may read as a
    // verified release.
    return `release ${shortSlot(verdict.slot)} is LIVE ON A DEV HOST, NOT VERIFIED`
      + ` (${verdict.reason}): deploy ${str(verdict.receipt.deployId) || "?"} recorded`
      + ` '${str(verdict.receipt.state) || "none"}' at ${str(verdict.receipt.updatedAt) || "unknown"}`
      + `${managerLine(verdict.receipt)}${servingLine(verdict)}`;
  }
  if (verdict.trust === "absent") {
    const tail = servingLine(verdict);
    return `no published release: data/releases/current does not resolve${tail}`;
  }
  const document = verdict.receipt;
  // `ran=false` and `ran=true ok=false` are different failures and must not
  // print the same word: one gate never ran, the other ran and said no.
  const smokeRecorded = document.smoke && typeof document.smoke === "object";
  const smoke = !smokeRecorded
    ? "not-recorded"
    : trusty(document.smoke.ran)
      ? `ran=true ok=${trusty(document.smoke.ok)}`
      : "ran=false (the smoke gate was never reached)";
  const stopped = str(document.stoppedAt)
    ? `, stoppedAt='${str(document.stoppedAt)}'${str(document.reason) ? `, reason: ${str(document.reason)}` : ""}`
    : "";
  const rule = verdict.retry || retryRuleFor({ ...document, releaseDir: verdict.dir });
  const tail = rule.policy === RETRY_DEPLOY
    ? `— nothing this deploy published is serving. ${retrySentence(rule)}`
    : `— treat it as an unconfirmed publish, not a verified deploy. ${retrySentence(rule)}`;
  return `release ${shortSlot(verdict.slot)} is LIVE BUT UNVERIFIED (${verdict.reason}): deploy ${str(document.deployId) || "?"} `
    + `last recorded state '${str(document.state) || "none"}' at ${str(document.updatedAt) || "unknown"}, `
    + `finishedAt=${str(document.finishedAt) || "none"}, smoke=${smoke}${stopped}${managerLine(document)}${servingLine(verdict)}${buildLine(document)} ${tail}`;
}

function historyOf(document) {
  const history = Array.isArray(document.history) ? document.history.filter((entry) => entry && typeof entry === "object") : [];
  return history.slice(-HISTORY_LIMIT);
}

// ── the history chain ───────────────────────────────────────────────────────
// `prevSha256` on an entry is sha256(canonicalJson(previous entry)). The
// canonical form is the entry object alone (no trailing newline) with object
// keys sorted by the byte order of their UTF-8 encoding, no insignificant
// whitespace, strings escaped exactly as JSON.stringify escapes them (raw UTF-8
// for non-ASCII), integers only, and null/true/false as written.
//
// `canonical_history_entry` in packages/tofu-manager/src/deploy_receipt.rs
// implements the same rules; the Rust tests drive both writers over the same
// content, so a change to one side without the other fails the build instead of
// silently breaking the chain between the two writers.
const LINK_FIELD = "prevSha256";
const CHAIN_LINK_ABSENT = "<absent>";
const CHAIN_UNHASHABLE = "<unhashable>";

function canonicalJson(value) {
  if (value === null) return "null";
  if (value === true) return "true";
  if (value === false) return "false";
  if (typeof value === "number") {
    if (!Number.isSafeInteger(value)) {
      throw new Error(
        // 2^53-1 is the largest integer JavaScript renders exactly; the Rust
        // writer rejects the same range, so neither side hashes a number the
        // other renders differently.
        `a history entry carries the non-integer number ${value}; the Rust and shell writers do `
        + "not serialize floats identically, so it has no canonical form",
      );
    }
    return String(value);
  }
  if (typeof value === "string") return JSON.stringify(value);
  if (Array.isArray(value)) return `[${value.map(canonicalJson).join(",")}]`;
  if (typeof value === "object") {
    // Byte order of the UTF-8 encoding, not JavaScript's UTF-16 code-unit
    // order: they disagree above the basic plane, and the Rust writer sorts
    // bytes.
    const keys = Object.keys(value).sort((left, right) => Buffer.compare(
      Buffer.from(left, "utf8"),
      Buffer.from(right, "utf8"),
    ));
    const fields = keys.map((key) => `${JSON.stringify(key)}:${canonicalJson(value[key])}`);
    return `{${fields.join(",")}}`;
  }
  throw new Error(`a history entry carries a value of type ${typeof value}, which has no canonical form`);
}

function entrySha256(entry) {
  return crypto.createHash("sha256").update(canonicalJson(entry), "utf8").digest("hex");
}

function hasLink(entry) {
  return Object.prototype.hasOwnProperty.call(entry, LINK_FIELD);
}

// What the retained `history` can be SHOWN to be. Mirrors `Chain` and
// `verify_history_chain` in packages/tofu-manager/src/deploy_receipt.rs.
//   ok                 every entry links to the one before it, first is null
//   unanchored-prefix  the first `unanchored` entries predate the chain (or the
//                      oldest were dropped by HISTORY_LIMIT): no hash in this
//                      document names them, so nothing about them is proven and
//                      nothing is contradicted
//   broken             entry `index` names a prevSha256 that is not the hash of
//                      the entry before it
function verifyChain(document) {
  // Deliberately unfiltered (unlike historyOf): an entry that is not an object
  // still occupies an index, and the Rust reader indexes the same way.
  const history = Array.isArray(document.history) ? document.history : [];
  const entries = history.length;
  if (entries === 0) return { status: "ok", entries: 0, unanchored: 0 };
  let first = -1;
  for (let index = 0; index < entries; index += 1) {
    if (history[index] && typeof history[index] === "object" && hasLink(history[index])) {
      first = index;
      break;
    }
  }
  if (first === -1) return { status: "unanchored-prefix", entries, unanchored: entries };
  // Entry 0 is anchored only when it links to nothing. An earlier entry can only
  // be checked when the entry it names is still in the document.
  let unanchored;
  let start;
  if (first === 0) {
    unanchored = hasLink(history[0]) && history[0][LINK_FIELD] === null ? 0 : 1;
    start = 1;
  } else {
    unanchored = first;
    start = first;
  }
  for (let index = start; index < entries; index += 1) {
    let expected;
    try {
      expected = entrySha256(history[index - 1]);
    } catch {
      expected = CHAIN_UNHASHABLE;
    }
    const entry = history[index];
    let found;
    if (!entry || typeof entry !== "object" || !hasLink(entry)) {
      found = CHAIN_LINK_ABSENT;
    } else if (entry[LINK_FIELD] === null) {
      found = CHAIN_LINK_ABSENT;
    } else if (typeof entry[LINK_FIELD] === "string") {
      found = entry[LINK_FIELD];
    } else {
      found = JSON.stringify(entry[LINK_FIELD]);
    }
    if (found !== expected) return { status: "broken", index, expected, found };
  }
  return unanchored === 0
    ? { status: "ok", entries, unanchored: 0 }
    : { status: "unanchored-prefix", entries, unanchored };
}

// The one line `verify-chain` prints. The Rust `Chain::line` builds the same
// sentence for the manager's log and `/status`.
function chainLine(chain) {
  if (chain.status === "ok") return `chain: ok (${chain.entries} entries)`;
  if (chain.status === "unanchored-prefix") {
    const linked = chain.entries - chain.unanchored;
    if (linked === 0) {
      return `chain: unanchored-prefix (${chain.unanchored}) — no entry carries a prevSha256 link, `
        + "so nothing about this trail is proven";
    }
    return `chain: unanchored-prefix (${chain.unanchored}) — the ${linked} entries from index `
      + `${chain.unanchored} link to each other; no hash in this document covers the first `
      + `${chain.unanchored}`;
  }
  return `chain: BROKEN at index ${chain.index} (expected prevSha256 ${chain.expected}, `
    + `found ${chain.found})`;
}

function transition(dir, state, extra = {}, note = "", historyExtra = null, documentState = "") {
  const existing = readReceipt(dir);
  const document = existing.document ? { ...existing.document } : {};
  const at = formatLocalIso();
  // Append only: an earlier entry is evidence of what the deploy measured at
  // the time and is never rewritten or dropped.
  document.history = historyOf(document);
  const previous = document.history.length ? document.history[document.history.length - 1] : null;
  const entry = { state, at, detail: note };
  if (historyExtra) Object.assign(entry, historyExtra);
  // The link is computed from the entry as it is stored, so a later writer
  // cannot rewrite that entry without breaking this one. Assigned last so
  // nothing in `historyExtra` can shadow it.
  try {
    entry[LINK_FIELD] = previous ? entrySha256(previous) : null;
  } catch (error) {
    // Refuse to append rather than hash a value the Rust writer would hash to
    // different bytes: an unlinked entry would break the chain it joins.
    fail(`refusing to append to this history: ${error.message}`, 1);
  }
  document.history.push(entry);
  // A measurement that names a step (`smoke`) records an entry WITHOUT
  // pretending the receipt reached a new state: the state stays the last step
  // that moved the world, so `smoke.ran=true` can never be mistaken for a
  // verified release, and a gate that ran and failed never reads like one that
  // never ran.
  document.state = documentState || state;
  document.updatedAt = at;
  Object.assign(document, extra);
  return writeReceipt(dir, document);
}

const dir = resolveDir(releaseDirArg, releaseRootArg);

if (command === "show") {
  const missing = !fs.existsSync(dir);
  const verdict = missing
    ? {
      trust: "absent",
      reason: "no-current-release",
      slot: "",
      dir,
      manifest: {},
      receipt: {},
      serving: SERVING,
      servingRelation: servingRelationFor(dir, {}, SERVING),
      servingPathSwap: false,
    }
    : classify(dir);
  // Derived once, from the record AND from what was measured: `show` and
  // `retry` then agree, and a dev-host never reads "nothing to retry — the
  // release is verified".
  verdict.retry = servingRetryOverride(
    verdict,
    retryRuleFor({ ...verdict.receipt, releaseDir: verdict.dir }),
  );
  const human = describe(verdict);
  if (jsonFlag === "1") {
    process.stdout.write(
      `${JSON.stringify({
        trust: verdict.trust,
        reason: verdict.reason,
        releaseDir: verdict.slot,
        path: verdict.dir,
        receiptPath: path.join(verdict.dir, RECEIPT_FILE),
        state: str(verdict.receipt.state),
        deployId: str(verdict.receipt.deployId),
        managerSha256: str(verdict.receipt.managerSha256),
        managerRunningSha256: str(verdict.receipt.managerRunningSha256),
        managerRunningPid: Number(verdict.receipt.managerRunningPid) || 0,
        managerActive: verdict.receipt.managerActive === true,
        managerActivation: str(verdict.receipt.managerActivation),
        // What SERVES this release, as this reader measured it: null when it
        // measured nothing, so a consumer can tell "not measured" from
        // "measured, and it is not the published manager".
        serving: verdict.serving || null,
        servingRelation: verdict.servingRelation || SERVING_UNMEASURED,
        servingPathSwap: verdict.servingPathSwap === true,
        publishedManagerPath: publishedManagerPaths(verdict.dir, verdict.receipt)[0] || "",
        reverified: verdict.receipt.reverified === true,
        reverifiedAt: str(verdict.receipt.reverifiedAt),
        // What stopped the last run, and what a driver must do next: the retry
        // rule is derived here exactly as `retry` derives it, so a reader of
        // `show --json` never has to interpret the state word itself.
        stoppedAt: str(verdict.receipt.stoppedAt),
        stoppedReason: str(verdict.receipt.reason),
        publishedLive: parseLiveFlag(verdict.receipt.publishedLive),
        retry: verdict.retry,
        // Whether the trail is provably the trail: ok | unanchored-prefix | broken.
        historyChain: verifyChain(verdict.receipt),
        // Which build produced these bytes, and whether that build was audited.
        build: verdict.receipt.build && typeof verdict.receipt.build === "object" ? verdict.receipt.build : null,
        summary: human,
      })}\n`,
    );
  } else {
    process.stdout.write(`${human}\n`);
  }
  process.exit(verdict.trust === "verified" ? 0 : 3);
}

// `verify-chain` answers one question and writes nothing: is the `history` in
// this receipt the history some writer actually appended? It recomputes every
// link from the entry bytes and prints one line (or `--json`). Exit 0 for ok and
// for unanchored-prefix (no hash exists for the oldest entries, so they are not
// proven and not contradicted), 5 for a break, 1 when there is no receipt.
if (command === "verify-chain") {
  const receipt = readReceipt(dir);
  if (!receipt.document) {
    fail(
      `no readable receipt to verify at ${receipt.file}`
      + `${receipt.error ? ` (${receipt.error})` : ""}`,
      1,
    );
  }
  const chain = verifyChain(receipt.document);
  if (jsonFlag === "1") {
    process.stdout.write(`${JSON.stringify({ ...chain, path: receipt.file, summary: chainLine(chain) })}\n`);
  } else {
    process.stdout.write(`${chainLine(chain)}\n`);
  }
  process.exit(chain.status === "broken" ? 5 : 0);
}

if (command === "begin") {
  if (!fs.existsSync(dir)) fail(`release directory does not exist: ${dir}`);
  const now = formatLocalIso();
  const slot = path.basename(dir);
  const previous = readReceipt(dir).document || {};
  const document = {
    schema: SCHEMA,
    deployId: deployId || `${now.replace(/[-:+]/g, "").slice(0, 15)}-${process.pid}-${crypto.randomBytes(3).toString("hex")}`,
    state: "started",
    releaseSha256: slot,
    releaseDir: dir,
    serverSha256: serverSha || slot,
    managerSha256: managerSha || "",
    previousReleaseSha256: previousSha || "",
    sourceRevision: revision || str(readManifest(dir).sourceRevision),
    startedAt: now,
    updatedAt: now,
    finishedAt: "",
    restart: { requested: false, at: "", httpStatus: "" },
    smoke: { ran: false, ok: false, at: "", detail: "" },
    // A manager is published by this deploy, not yet proven to execute.
    managerRunningSha256: "",
    managerRunningPid: 0,
    managerActive: null,
    managerActivation: str(managerSha) ? MANAGER_PENDING : MANAGER_NOT_PUBLISHED,
    history: [{ state: "started", at: now, detail: detail || "publishing release slot", [LINK_FIELD]: null }],
  };
  const written = writeReceipt(dir, document);
  process.stdout.write(`${written}\n`);
  process.exit(0);
}

if (command === "stage") {
  const allowed = ["published", "restarting", "started"];
  if (!allowed.includes(stateArg)) fail(`stage needs --state ${allowed.join("|")}`, 2);
  const extra = {};
  if (stateArg === "restarting") {
    extra.restart = { requested: true, at: formatLocalIso(), httpStatus: httpStatus || "" };
  } else if (stateArg === "published") {
    extra.publishedAt = formatLocalIso();
  }
  const written = transition(dir, stateArg, extra, detail);
  process.stdout.write(`${written}\n`);
  process.exit(0);
}

// `restarted`: the supervisor ACCEPTED the restart this slot asked for, or the
// live worker already served these bytes so no restart was needed. Both mean the
// same thing for a reader: from here on, these bytes may be the ones serving
// traffic, which is exactly what `failed` must never be able to say.
if (command === "restarted") {
  const existing = readReceipt(dir).document || {};
  if (!Object.keys(existing).length) {
    fail(`no receipt to record a restart in: ${path.join(dir, RECEIPT_FILE)}`, 1);
  }
  const before = str(existing.state);
  if (before === VERIFIED || before === FAILED || before === ROLLED_BACK || before === UNVERIFIED_STATE) {
    fail(`refusing to record a restart for a receipt that already ended '${before}'`, 4);
  }
  const alreadyServing = String(alreadyServingArg || "0") === "1";
  const previous = existing.restart && typeof existing.restart === "object" ? existing.restart : {};
  const at = formatLocalIso();
  const accepted = str(httpStatus) || str(previous.httpStatus);
  const restart = {
    requested: alreadyServing ? previous.requested === true : true,
    at: str(previous.at),
    httpStatus: accepted,
    acceptedAt: at,
    performed: !alreadyServing,
    skippedReason: alreadyServing ? "the live worker already served these bytes; no restart was requested" : "",
  };
  // Live-ness is measured, not assumed: the digest the deploy read from
  // `/api/health` compared with the digest this slot published.
  const published = str(existing.serverSha256) || str(existing.releaseSha256);
  const measuredDigest = str(liveDigest).trim().toLowerCase();
  const extra = { restart };
  if (measuredDigest) {
    extra.liveDigest = measuredDigest;
    extra.publishedLive = measuredDigest === published;
  }
  const note = detail || (alreadyServing
    ? `the worker already served ${shortSlot(published)}: no restart was requested, these bytes are the ones serving`
    : `the supervisor accepted the restart${accepted ? ` (HTTP ${accepted})` : ""}${measuredDigest ? ` and /api/health reported ${shortSlot(measuredDigest)}` : ""}: this slot's bytes may be serving from now on`);
  const written = transition(dir, RESTARTED, extra, note);
  process.stdout.write(`${written}\n`);
  process.exit(0);
}

// `smoke`: the gate RAN and this is its verdict. Recorded without ending the
// receipt, because the deploy still has to confirm (or abort) after it — and
// because `smoke.ran=false` on an abort must mean "never reached", not "failed".
if (command === "smoke") {
  const existing = readReceipt(dir).document || {};
  if (!Object.keys(existing).length) {
    fail(`no receipt to record the smoke verdict in: ${path.join(dir, RECEIPT_FILE)}`, 1);
  }
  const ok = String(smokeOkArg || "0") === "1";
  const status = str(smokeExitArg);
  const at = formatLocalIso();
  const smoke = {
    ran: true,
    ok,
    at,
    exit: status === "" ? (ok ? 0 : 1) : Number(status) || 0,
    detail: detail || `smoke gate exited ${status === "" ? (ok ? 0 : 1) : status}`,
  };
  const current = str(existing.state) || RESTARTED;
  const written = transition(dir, "smoke", { smoke }, smoke.detail, null, current);
  process.stdout.write(`${written}\n`);
  process.exit(0);
}

if (command === "manager") {
  const existing = readReceipt(dir).document || {};
  if (!Object.keys(existing).length) {
    fail(`no receipt to record manager activation in: ${path.join(dir, RECEIPT_FILE)}`, 1);
  }
  const published = str(publishedShaArg) || str(existing.managerSha256);
  if (!published) {
    fail("manager needs --published-sha: this release published no manager", 2);
  }
  const running = str(runningShaArg);
  const requested = str(activationArg);
  const allowed = [MANAGER_ACTIVE, "stale", "unmeasured"];
  if (requested && !allowed.includes(requested)) {
    fail(`manager --activation accepts ${allowed.join("|")}`, 2);
  }
  const state = requested
    || (running && running === published ? MANAGER_ACTIVE : running ? "stale" : "unmeasured");
  const active = state === MANAGER_ACTIVE && running === published;
  const at = formatLocalIso();
  const evidence = {
    pid: Number(runningPidArg) || 0,
    exe: str(runningExeArg),
    evidence: str(evidenceArg) || "unspecified",
    measuredAt: at,
  };
  const written = transition(
    dir,
    str(existing.state) || "published",
    {
      // Never rewrite a recorded publish digest: the receipt is evidence.
      managerSha256: str(existing.managerSha256) || published,
      managerRunningSha256: running,
      managerRunningPid: evidence.pid,
      managerRunningExe: evidence.exe,
      managerActive: active,
      managerActivation: state,
      managerEvidence: evidence,
    },
    detail || (active
      ? `published manager ${published.slice(0, 12)} is executing${evidence.pid ? ` as pid ${evidence.pid}` : ""} (${evidence.evidence})`
      : `published manager ${published.slice(0, 12)} is NOT proven to execute (${state}): running ${running.slice(0, 12) || "unknown"}`),
  );
  process.stdout.write(`${written}\n`);
  process.exit(active ? 0 : 3);
}

if (command === "provenance") {
  // Provenance is a measurement of the published bytes, not a deploy phase, so it
  // neither changes `state` nor appends a history entry: the history stays the
  // list of phases, and this block is the answer to "which build produced what
  // this slot serves?". It is written durably (temp + fsync + rename) and it can
  // never describe bytes other than the ones this release published.
  const existing = readReceipt(dir).document || {};
  if (!Object.keys(existing).length) {
    fail(`no receipt to record build provenance in: ${path.join(dir, RECEIPT_FILE)}`, 1);
  }
  let supplied;
  try {
    supplied = JSON.parse(process.env.DEPLOY_RECEIPT_BUILD || "");
  } catch (error) {
    fail(`--build is not JSON: ${error.message}`, 2);
  }
  if (!supplied || typeof supplied !== "object" || Array.isArray(supplied)) {
    fail("--build must be a JSON object describing the build", 2);
  }
  const provider = str(supplied.provider).trim();
  const recordedCommand = str(supplied.command).trim();
  if (!provider) fail("--build needs a 'provider'", 2);
  if (!recordedCommand) fail("--build needs the 'command' that produced the bytes", 2);
  const reused = supplied.reused === true;
  const receiptPath = str(supplied.receipt).trim();
  const receiptSha256 = str(supplied.receiptSha256).trim().toLowerCase();
  if (reused && (!receiptPath || !/^[0-9a-f]{64}$/.test(receiptSha256))) {
    fail(
      "a reused build must name the build receipt it came from AND that receipt's sha256: "
      + "without them the block proves nothing about which build shipped",
      2,
    );
  }
  const suppliedArtifacts = Array.isArray(supplied.artifacts) ? supplied.artifacts : [];
  if (suppliedArtifacts.length === 0) fail("--build needs a non-empty 'artifacts' list", 2);
  const artifacts = suppliedArtifacts.map((entry) => {
    const role = str(entry && entry.role).trim();
    const artifactPath = str(entry && entry.path).trim();
    const digest = str(entry && entry.sha256).trim().toLowerCase();
    if (!role || !artifactPath || !/^[0-9a-f]{64}$/.test(digest)) {
      fail(`--build has an unusable artifact entry (${JSON.stringify(entry)})`, 2);
    }
    const record = { role, path: artifactPath, sha256: digest, size: Number(entry && entry.size) || 0 };
    if (str(entry && entry.kind).trim() === "tree") {
      // A tree artifact is a directory of build output (the frontend bundle), so
      // which BYTES it names is not obvious from one digest. It must therefore
      // say which manifest it measured and where the served copies live; both
      // are compared again at `confirm` against what the live server returns.
      const manifestDigest = str(entry && entry.manifestSha256).trim().toLowerCase();
      const source = str(entry && entry.source).trim();
      if (!/^[0-9a-f]{64}$/.test(manifestDigest)) {
        fail(
          `--build has a tree artifact '${role}' with no 'manifestSha256': without the manifest digest the claim `
          + "\"this bundle\" cannot be re-measured against a checkout or a live server",
          2,
        );
      }
      if (!source) {
        fail(
          `--build has a tree artifact '${role}' with no 'source': say WHERE the served bytes come from `
          + "(today that is 'checkout'), because a tree with no declared source would be a silent third option",
          2,
        );
      }
      return {
        ...record,
        kind: "tree",
        source,
        manifestSha256: manifestDigest,
        files: Number(entry && entry.files) || 0,
        entries: Number(entry && entry.entries) || 0,
        entryChunk: str(entry && entry.entryChunk).trim(),
      };
    }
    return record;
  });
  const server = artifacts.find((artifact) => artifact.role === "server");
  if (!server) fail("--build must describe the 'server' artifact: it is the release identity", 2);
  // Immutable per slot: the slot is keyed by the server digest, and a receipt
  // that names provenance for other bytes would be exactly the confusion this
  // field exists to remove.
  const publishedServer = str(existing.serverSha256) || str(existing.releaseSha256);
  if (publishedServer && server.sha256 !== publishedServer) {
    fail(
      `build-artifact-mismatch: refusing to record build provenance for ${server.sha256.slice(0, 12)} `
      + `in the receipt of published bytes ${publishedServer.slice(0, 12)}`,
      7,
    );
  }
  const priorServer = existing.build && typeof existing.build === "object" && Array.isArray(existing.build.artifacts)
    ? existing.build.artifacts.find((artifact) => str(artifact && artifact.role) === "server")
    : null;
  if (priorServer && str(priorServer.sha256).trim().toLowerCase() !== server.sha256) {
    fail(
      `build-artifact-mismatch: this receipt already records provenance for ${str(priorServer.sha256).slice(0, 12)}; `
      + `refusing to replace it with ${server.sha256.slice(0, 12)}`,
      7,
    );
  }
  // The provenance block must describe ONE tree. A block whose own two readings
  // say the tree moved while it compiled — a build that read be80504f6 for part
  // of its life and e1c01141f for the rest, the 2026-12-13 shape — cannot be
  // recorded as the provenance of any release, whoever handed it in.
  if (supplied.sourceMovedDuringBuild === true) {
    fail(
      `build-source-moved: the build started at ${str(supplied.headAtStart).slice(0, 12) || "an unrecorded revision"} and ended at `
      + `${str(supplied.headAtFinish).slice(0, 12) || "an unrecorded revision"}, so its bytes belong to no single tree; `
      + `refusing to record them as the provenance of ${str(publishedServer).slice(0, 12) || "this release"}`,
      7,
    );
  }
  // The byte binding, the same way: a block that does not say its bytes were
  // proved to be this tree's compilation is not recorded as a release's
  // provenance. The 2026-12-13 receipts were internally consistent and still
  // described a `target/release` holding two tree states, so "the provider, the
  // revision and the digests agree" stopped being enough.
  if (supplied.verified !== true) {
    fail(
      "build-literals-unverified: this build block does not record that its bytes were bound to its source tree "
      + "(verified=true with the literal/fingerprint measurement), so it cannot be stored as the provenance of these bytes; "
      + "build with ./scripts/build_release_binaries.sh (or a deploy that compiles), which writes the measurement",
      7,
    );
  }
  // The bundle the release serves, kept as a block of its own next to the
  // artifacts: `source` is the declaration that used to be missing entirely
  // (`checkout` — a release slot holds binaries, so the checkout's `static/vite`
  // is what the server hands out), and the two digests are what `confirm`
  // compares against the live server before it may call the receipt `verified`.
  const suppliedFrontend = supplied.frontend && typeof supplied.frontend === "object" && !Array.isArray(supplied.frontend)
    ? supplied.frontend
    : null;
  let frontend = null;
  if (suppliedFrontend) {
    const source = str(suppliedFrontend.source).trim();
    const manifestDigest = str(suppliedFrontend.manifestSha256).trim().toLowerCase();
    const treeDigest = str(suppliedFrontend.treeSha256).trim().toLowerCase();
    if (!source) fail("--build.frontend needs a 'source': say where the served bytes come from ('checkout')", 2);
    if (!/^[0-9a-f]{64}$/.test(manifestDigest)) fail("--build.frontend needs the measured 'manifestSha256'", 2);
    if (!/^[0-9a-f]{64}$/.test(treeDigest)) fail("--build.frontend needs the measured 'treeSha256'", 2);
    frontend = {
      source,
      path: str(suppliedFrontend.path).trim(),
      manifestPath: str(suppliedFrontend.manifestPath).trim(),
      manifestSha256: manifestDigest,
      treeSha256: treeDigest,
      files: Number(suppliedFrontend.files) || 0,
      entries: Number(suppliedFrontend.entries) || 0,
      entryChunk: str(suppliedFrontend.entryChunk).trim(),
    };
  }
  const recordedAt = formatLocalIso();
  const build = {
    provider,
    command: recordedCommand,
    locked: supplied.locked === true,
    offline: supplied.offline === true,
    profile: str(supplied.profile).trim(),
    sourceRevision: str(supplied.sourceRevision).trim().toLowerCase(),
    // Both ends of the build, kept next to the revision they bracket: a reader
    // can see that the tree held still for the whole compile instead of having
    // to look the build receipt up again.
    headAtStart: str(supplied.headAtStart).trim().toLowerCase(),
    headAtFinish: str(supplied.headAtFinish).trim().toLowerCase(),
    sourceMovedDuringBuild: supplied.sourceMovedDuringBuild === true,
    // How the bytes were bound to the tree: the measurement's verdict, how many
    // literals carried it, and (when the binding came from a named receipt) which.
    verified: supplied.verified === true,
    literalsChecked: Number(supplied.literalsChecked) || 0,
    verificationScope: str(supplied.verificationScope).trim(),
    buildReceipt: str(supplied.buildReceipt).trim(),
    reused,
    receipt: reused ? path.resolve(process.env.DEPLOY_RECEIPT_PROJECT || ".", receiptPath) : "",
    receiptSha256: reused ? receiptSha256 : "",
    artifacts,
    ...(frontend ? { frontend } : {}),
    recordedAt,
  };
  const written = writeReceipt(dir, { ...existing, build, updatedAt: recordedAt });
  process.stdout.write(
    `${reused
      ? `recorded audited build ${path.basename(build.receipt)} (sha256 ${receiptSha256.slice(0, 12)})`
      : `recorded an in-deploy build by ${provider} (no audited build receipt)`} in ${written}\n`,
  );
  process.exit(0);
}

// `frontend`: zero-downtime frontend bundle refresh on an existing release slot.
// Updates the expected + live frontend manifest attestation ONLY after the caller
// proves the live server serves the new bundle and passes smoke_server.sh, while
// appending a hash-chained history entry so the evidence trail stays intact.
if (command === "frontend") {
  const existingRead = readReceipt(dir);
  if (!existingRead.document) {
    fail(`no existing deploy receipt at ${existingRead.file} to refresh frontend attestation on`, 1);
  }
  const existing = existingRead.document;
  const rawFrontend = String(process.env.DEPLOY_RECEIPT_FRONTEND || process.env.DEPLOY_RECEIPT_BUILD || "").trim();
  if (!rawFrontend) fail("frontend requires DEPLOY_RECEIPT_FRONTEND JSON (from frontend_bundle_digest.mjs)", 2);
  let supplied;
  try {
    supplied = JSON.parse(rawFrontend);
  } catch (error) {
    fail(`frontend JSON is unreadable: ${error.message}`, 2);
  }
  const manifestDigest = str(supplied.manifestSha256).trim().toLowerCase();
  const treeDigest = str(supplied.treeSha256).trim().toLowerCase();
  const source = str(supplied.source).trim() || "checkout";
  if (!/^[0-9a-f]{64}$/.test(manifestDigest)) fail("frontend needs 64-hex manifestSha256", 2);
  if (!/^[0-9a-f]{64}$/.test(treeDigest)) fail("frontend needs 64-hex treeSha256", 2);
  const liveFrontend = str(liveFrontendManifestSha).trim().toLowerCase();
  if (liveFrontend && liveFrontend !== manifestDigest) {
    fail(
      `frontend-bundle-mismatch: refusing frontend refresh: live manifest ${liveFrontend.slice(0, 12)} != measured ${manifestDigest.slice(0, 12)}`,
      7,
    );
  }
  const at = formatLocalIso();
  const nextFrontend = {
    source,
    path: str(supplied.path).trim() || "static/vite",
    manifestPath: str(supplied.manifestPath).trim() || "static/vite/manifest.json",
    manifestSha256: manifestDigest,
    treeSha256: treeDigest,
    files: Number(supplied.files) || 0,
    entries: Number(supplied.entries) || 0,
    entryChunk: str(supplied.entryChunk).trim(),
    refreshedAt: at,
  };
  const extra = {
    frontend: nextFrontend,
    liveFrontendManifestSha256: liveFrontend || manifestDigest,
  };
  if (existing.build && typeof existing.build === "object") {
    const nextArtifacts = Array.isArray(existing.build.artifacts)
      ? existing.build.artifacts.map((artifact) => (
        artifact && artifact.role === "frontend"
          ? {
            ...artifact,
            source,
            sha256: treeDigest,
            size: Number(supplied.bytes) || Number(artifact.size) || 0,
            manifestSha256: manifestDigest,
            files: nextFrontend.files,
            entries: nextFrontend.entries,
            entryChunk: nextFrontend.entryChunk,
          }
          : artifact
      ))
      : existing.build.artifacts;
    extra.build = {
      ...existing.build,
      frontend: nextFrontend,
      ...(nextArtifacts ? { artifacts: nextArtifacts } : {}),
    };
  }
  const state = str(existing.state) || VERIFIED;
  const note = detail
    || `frontend bundle refreshed in place: manifest ${manifestDigest.slice(0, 12)} (entry ${nextFrontend.entryChunk || "unknown"}, smoke passed)`;
  const written = transition(dir, state, extra, note);
  process.stdout.write(`${written}\n`);
  process.exit(0);
}

if (command === "confirm") {
  const at = formatLocalIso();
  const existing = readReceipt(dir).document || {};
  if ([FAILED, ROLLED_BACK, UNVERIFIED_STATE].includes(str(existing.state))) {
    fail(`refusing to confirm a receipt that already ended as '${str(existing.state)}'`, 4);
  }
  // A receipt must not end `verified` while its own provenance describes other
  // bytes. The deploy records the block before it restarts, so a mismatch here
  // is a real contradiction, not a missing measurement.
  const recordedBuild = existing.build && typeof existing.build === "object" ? existing.build : null;
  if (recordedBuild) {
    const recordedArtifacts = Array.isArray(recordedBuild.artifacts) ? recordedBuild.artifacts : [];
    const recordedServer = recordedArtifacts.find((artifact) => str(artifact && artifact.role) === "server");
    const recordedSha = recordedServer ? str(recordedServer.sha256).trim().toLowerCase() : "";
    const publishedSha = str(existing.serverSha256) || str(existing.releaseSha256);
    if (!recordedSha) {
      fail(
        "build-artifact-mismatch: refusing to confirm: the receipt carries build provenance that "
        + "does not name the 'server' artifact, so the bytes it describes cannot be compared with the published ones",
        7,
      );
    }
    if (publishedSha && recordedSha !== publishedSha) {
      fail(
        `build-artifact-mismatch: refusing to confirm: the receipt's build provenance describes ${recordedSha.slice(0, 12)} `
        + `but this release published ${publishedSha.slice(0, 12)}`,
        7,
      );
    }
    if (liveDigest && recordedSha !== str(liveDigest).trim().toLowerCase()) {
      fail(
        `build-artifact-mismatch: refusing to confirm: the live digest ${str(liveDigest).trim().slice(0, 12)} is not the `
        + `digest of the build this receipt describes (${recordedSha.slice(0, 12)})`,
        7,
      );
    }
    if (recordedBuild.reused === true && !str(recordedBuild.receiptSha256).trim()) {
      fail(
        "build-artifact-mismatch: refusing to confirm: the receipt claims an audited (reused) build but does not "
        + "name the build receipt it came from",
        7,
      );
    }
    // The bundle the release SERVES, checked the same way as the binaries: the
    // measured digest is in the receipt, the live digest comes from the running
    // server. A release that serves a bundle other than the one it recorded is
    // `LIVE BUT UNVERIFIED`, and naming the refusal (30) keeps it from being
    // mistaken for a binary mismatch.
    const recordedFrontend = recordedBuild.frontend && typeof recordedBuild.frontend === "object"
      ? recordedBuild.frontend
      : null;
    const liveFrontend = liveFrontendManifestSha;
    if (liveFrontend && !recordedFrontend) {
      fail(
        "frontend-bundle-mismatch: refusing to confirm: the deploy reported the live frontend manifest "
        + `${liveFrontend.slice(0, 12)} but the receipt records no frontend bundle to compare it with`,
        7,
      );
    }
    if (recordedFrontend) {
      const recordedManifest = str(recordedFrontend.manifestSha256).trim().toLowerCase();
      const recordedSource = str(recordedFrontend.source).trim();
      if (!/^[0-9a-f]{64}$/.test(recordedManifest) || !recordedSource) {
        fail(
          "frontend-bundle-mismatch: refusing to confirm: the receipt's frontend block does not name the manifest "
          + "digest and the source of the served bytes",
          7,
        );
      }
      if (liveFrontend && liveFrontend !== recordedManifest) {
        fail(
          `frontend-bundle-mismatch: refusing to confirm: the live server serves manifest ${liveFrontend.slice(0, 12)} `
          + `but this release recorded ${recordedManifest.slice(0, 12)} (source '${recordedSource}')`,
          7,
        );
      }
    }
  }
  if (!managerExecuting(existing)) {
    const published = str(existing.managerSha256);
    const activation = str(existing.managerActivation) || "unrecorded";
    const running = str(existing.managerRunningSha256);
    fail(
      `refusing to confirm: the published manager ${published.slice(0, 12)} is not the executing manager `
      + `(activation '${activation}', running ${running.slice(0, 12) || "unknown"}). `
      + "A verified receipt must not describe a manager that is not reading receipts. "
      + "Activate it, then record the measurement with 'deploy_receipt.sh manager --release-dir "
      + `${dir} --published-sha ${published || "<sha>"} --running-sha <executing sha>'`,
      5,
    );
  }
  const written = transition(
    dir,
    VERIFIED,
    {
      finishedAt: at,
      liveDigest: liveDigest || "",
      liveFrontendManifestSha256: liveFrontendManifestSha,
      smoke: {
        ran: true,
        ok: true,
        at,
        detail: detail || "smoke_server.sh passed",
      },
      stoppedAt: "",
      reason: "",
      publishedLive: true,
      retry: retryRuleFor({ state: VERIFIED }, true),
    },
    detail || "live digest matched the published release and smoke passed",
  );
  process.stdout.write(`${written}\n`);
  process.exit(0);
}

// `fail`: the deploy gave up. WHICH state it ends in is not a matter of taste —
// it is what the deploy measured about the live server, so the next reader can
// tell "nothing shipped, try again" from "these bytes are serving, do not
// restart them again". A caller that names a state must name a matching
// `--published-live`, and a caller that names neither gets the conservative one.
if (command === "fail") {
  const allowed = [FAILED, ROLLED_BACK, UNVERIFIED_STATE];
  const requested = stateArg || "";
  if (requested && !allowed.includes(requested)) {
    fail(`fail --state accepts ${allowed.join("|")}`, 2);
  }
  const declared = parseLiveFlag(publishedLiveArg);
  if (publishedLiveArg && declared === undefined) {
    fail(`fail --published-live accepts true|false|unknown, not '${publishedLiveArg}'`, 2);
  }
  const existing = readReceipt(dir).document || {};
  const at = formatLocalIso();
  const stoppedAt = str(stoppedAtArg) || str(existing.stoppedAt);
  const reason = str(reasonArg) || str(detail);
  // No declaration means the deploy could not measure live-ness.
  const publishedLive = publishedLiveArg ? declared : null;
  const state = requested
    || (publishedLive === false ? FAILED : UNVERIFIED_STATE);
  if (state === FAILED && publishedLive === true) {
    fail("refusing to record 'failed' while the published bytes are live: that reads as nothing-happened", 2);
  }
  if (state === UNVERIFIED_STATE && publishedLive === false) {
    // A live-ness measurement of `false` is the definition of `failed`.
    fail("refusing to record 'unverified' for bytes measured NOT live: that is 'failed'", 2);
  }
  const rule = retryRuleFor({ ...existing, state, releaseDir: dir }, publishedLive);
  const extra = { finishedAt: at, stoppedAt, reason, publishedLive, retry: rule };
  const note = detail
    || `deploy ended as ${state}${stoppedAt ? ` in phase '${stoppedAt}'` : ""}${reason ? `: ${reason}` : ""}`;
  const written = transition(dir, state, extra, note);
  process.stdout.write(`${written}\n`);
  process.exit(0);
}

// `retry`: the one question a driver has before running the deploy again, asked
// of the receipt instead of a human memory of what the last run got through.
if (command === "retry") {
  if (!fs.existsSync(dir) || !fs.existsSync(path.join(dir, RECEIPT_FILE))) {
    fail(`no published release receipt to judge a retry by: ${path.join(dir, RECEIPT_FILE)}`, 1);
  }
  const receipt = readReceipt(dir);
  if (!receipt.document) {
    fail(`unreadable receipt at ${receipt.file}${receipt.error ? ` (${receipt.error})` : ""}`, 1);
  }
  const rule = retryRuleFor({ ...receipt.document, releaseDir: dir });
  const sentence = retrySentence(rule);
  if (jsonFlag === "1") {
    process.stdout.write(`${JSON.stringify({
      ...rule,
      state: str(receipt.document.state),
      stoppedAt: str(receipt.document.stoppedAt),
      reason: str(receipt.document.reason),
      path: receipt.file,
      summary: sentence,
    })}\n`);
  } else {
    process.stdout.write(`${sentence}\n`);
  }
  process.exit(rule.policy === RETRY_DEPLOY ? 0 : rule.policy === RETRY_REVERIFY ? 4 : 5);
}

// ── reverify ────────────────────────────────────────────────────────────────
// `confirm` records what a running deploy observed, and it refuses a receipt
// that already ended `failed`/`rolled-back` — an abort is not a confirmation.
// That refusal is correct, but it made a bookkeeping abort permanent: a deploy
// that stamped `failed` for a defect in its own plumbing (`curl: (23)` after
// the supervisor had already restarted the worker onto the published binary)
// could never record the smoke gate that was later run by hand against the
// release that really was serving. The only way back to an honest `verified`
// receipt was another full deploy — i.e. another restart of a live release, for
// a bookkeeping reason. `reverify` re-derives the verdict from live facts
// instead: it measures every gate itself, against the published bytes and the
// running processes, and it never invents a measurement it did not take.
//
// The `failed` history entry is evidence and stays exactly as written; the new
// entry records `reverified`, each measured digest and which gates the aborted
// run had not proven. A gate that fails writes nothing and names itself.
if (command === "reverify") {
  const setting = (name, fallback) => {
    const value = process.env[name];
    return value === undefined || value === "" ? fallback : value;
  };
  const project = setting("DEPLOY_RECEIPT_PROJECT", path.resolve("."));
  const serverUrl = setting("DEPLOY_RECEIPT_SERVER", "http://127.0.0.1:15000").replace(/\/+$/, "");
  const supervisorUrl = setting("DEPLOY_RECEIPT_SUPERVISOR", "http://127.0.0.1:15001").replace(/\/+$/, "");
  const smokeScript = setting("DEPLOY_RECEIPT_SMOKE", path.join(project, "scripts", "smoke_server.sh"));
  const proverScript = setting("DEPLOY_RECEIPT_PROVER", path.join(project, "scripts", "manager_activation.sh"));
  const executionServicePath = setting(
    "DEPLOY_RECEIPT_EXECUTION_SERVICE",
    path.join(project, "data", "execution-service.json"),
  );
  const curlBinary = setting("DEPLOY_RECEIPT_CURL", "curl");
  const procRoot = setting("DEPLOY_RECEIPT_PROC_ROOT", "/proc");

  const slot = path.basename(dir);
  const gates = {};

  // Writing nothing is the point of a refusal: no terminal state, no partial
  // receipt, and the recorded state stays exactly what it was.
  const refuse = (gate, why) => {
    process.stderr.write(`deploy_receipt: reverify refused at gate '${gate}': ${why}\n`);
    const recorded = readReceipt(dir).document;
    process.stderr.write(
      `deploy_receipt: release ${shortSlot(slot)} keeps its recorded state `
      + `'${str(recorded && recorded.state) || "none"}' — nothing was written\n`,
    );
    process.exit(6);
  };

  const sha256Of = (file) => {
    try {
      return crypto.createHash("sha256").update(fs.readFileSync(file)).digest("hex");
    } catch {
      return "";
    }
  };

  // Field 22 of `<proc>/<pid>/stat`: the process start time in clock ticks
  // since boot — the identity half of a pid, and readable without ptrace
  // rights (unlike `<proc>/<pid>/exe`). A recorded `processStartTime` that no
  // longer matches the pid's is a pid that has been reused by another process.
  const procStartTicks = (pid) => {
    if (!pid) return 0;
    try {
      const stat = fs.readFileSync(path.join(procRoot, String(pid), "stat"), "utf8");
      const fields = stat.slice(stat.lastIndexOf(")") + 2).split(" ");
      return Number(fields[19] || 0) || 0;
    } catch {
      return 0;
    }
  };

  const runScript = (file, args, extraEnv = null) => {
    const env = extraEnv ? { ...process.env, ...extraEnv } : process.env;
    const result = childProcess.spawnSync(file, args, { encoding: "utf8", env });
    return {
      status: result.status === null ? (result.error ? 127 : 1) : result.status,
      stdout: String(result.stdout || ""),
      stderr: String(result.stderr || ""),
      error: result.error ? String(result.error.message || result.error) : "",
    };
  };

  const tail = (text) => {
    const lines = String(text || "").split("\n").map((line) => line.trim()).filter(Boolean);
    return lines.length ? lines.slice(-3).join(" | ") : "no output";
  };

  // The live server's own digest, through the same transport the deploy uses.
  // curl's exit status is read separately from its status capture and the body
  // is spooled into a private directory this process created: the 2026-12-12
  // deploy lost its verdict to `curl: (23) Failure writing output to
  // destination` next to a captured `200`, and a body sink decides nothing here.
  const readHealth = (() => {
    let memo = null;
    return () => {
      if (memo) return memo;
      const work = fs.mkdtempSync(path.join(os.tmpdir(), "tofu-reverify-"));
      const bodyFile = path.join(work, "health.json");
      try {
        const result = childProcess.spawnSync(
          curlBinary,
          ["-sS", "-m", "10", "-o", bodyFile, "-w", "%{http_code}", `${serverUrl}/api/health`],
          { encoding: "utf8", env: process.env },
        );
        if (result.error) {
          memo = { ok: false, detail: `curl could not run (${result.error.message})` };
          return memo;
        }
        const status = String(result.stdout || "").trim();
        if (result.status !== 0) {
          memo = {
            ok: false,
            detail: `curl exited ${result.status} for ${serverUrl}/api/health`
              + `${result.stderr ? ` (${String(result.stderr).trim()})` : ""}`,
          };
          return memo;
        }
        if (status !== "200") {
          memo = { ok: false, detail: `GET ${serverUrl}/api/health -> HTTP ${status || "none"}` };
          return memo;
        }
        let body;
        try {
          body = JSON.parse(fs.readFileSync(bodyFile, "utf8"));
        } catch {
          memo = { ok: false, detail: `GET ${serverUrl}/api/health did not return JSON` };
          return memo;
        }
        const digest = str(body && body.codeFingerprint && body.codeFingerprint.digest);
        if (!digest) {
          memo = { ok: false, detail: "GET /api/health carries no codeFingerprint.digest" };
          return memo;
        }
        memo = { ok: true, digest };
        return memo;
      } finally {
        fs.rmSync(work, { recursive: true, force: true });
      }
    };
  })();

  // Measure the live `/static/vite/manifest.json` bytes directly from the
  // serving server so `reverify` can never promote a release serving a
  // different frontend bundle than the one recorded in the receipt.
  const readLiveFrontendManifest = () => {
    const work = fs.mkdtempSync(path.join(os.tmpdir(), "tofu-reverify-fe-"));
    const bodyFile = path.join(work, "manifest.json");
    try {
      const result = childProcess.spawnSync(
        curlBinary,
        ["-sS", "-m", "10", "-o", bodyFile, "-w", "%{http_code}", `${serverUrl}/static/vite/manifest.json`],
        { encoding: "utf8", env: process.env },
      );
      if (result.error) {
        return { ok: false, detail: `curl could not run (${result.error.message})` };
      }
      const status = String(result.stdout || "").trim();
      if (result.status !== 0) {
        return {
          ok: false,
          detail: `curl exited ${result.status} for ${serverUrl}/static/vite/manifest.json`
            + `${result.stderr ? ` (${String(result.stderr).trim()})` : ""}`,
        };
      }
      if (status !== "200") {
        return { ok: false, detail: `GET ${serverUrl}/static/vite/manifest.json -> HTTP ${status || "none"}` };
      }
      let bytes;
      try {
        bytes = fs.readFileSync(bodyFile);
      } catch (error) {
        return { ok: false, detail: `could not read downloaded manifest.json (${error.message})` };
      }
      if (!bytes.length) {
        return { ok: false, detail: `GET ${serverUrl}/static/vite/manifest.json returned an empty body` };
      }
      const digest = crypto.createHash("sha256").update(bytes).digest("hex");
      return { ok: true, digest };
    } finally {
      fs.rmSync(work, { recursive: true, force: true });
    }
  };

  const existing = readReceipt(dir);
  if (!existing.document) {
    refuse("receipt", `no readable receipt at ${existing.file}${existing.error ? ` (${existing.error})` : ""}`);
  }
  const document = existing.document;
  const schema = str(document.schema);
  if (schema !== SCHEMA && schema !== SCHEMA_V1) {
    refuse("receipt", `${existing.file} declares schema '${schema || "none"}', not ${SCHEMA}`);
  }
  gates.receipt = { ok: true, schema, recordedState: str(document.state) };

  // The evidence must belong to the build that is published: a slot that is no
  // longer `current` would attach today's smoke to a different release.
  const publishedSlot = resolveDir("", releaseRootArg);
  if (!publishedSlot || publishedSlot !== dir) {
    refuse(
      "release-slot",
      `${dir} is not the published slot (data/releases/current resolves to ${publishedSlot || "nothing"}); `
      + "refusing to attach live evidence to a release that is no longer published",
    );
  }
  gates["release-slot"] = { ok: true, slot, published: publishedSlot };
  const manifest = readManifest(dir);

  // The published bytes the receipt describes, hashed now rather than trusted.
  const serverFile = path.join(dir, "tofu-server");
  const publishedServerSha = sha256Of(serverFile);
  if (!publishedServerSha) {
    refuse("receipt-binding", `the published server binary is missing or unreadable: ${serverFile}`);
  }
  if (str(document.releaseSha256) !== slot) {
    refuse(
      "receipt-binding",
      `the receipt describes release '${str(document.releaseSha256) || "none"}' but lives in slot ${slot}`,
    );
  }
  if (str(document.serverSha256) && str(document.serverSha256) !== publishedServerSha) {
    refuse(
      "receipt-binding",
      `the receipt records server ${shortSlot(str(document.serverSha256))} but ${serverFile} is `
      + `${shortSlot(publishedServerSha)}`,
    );
  }
  if (str(manifest.sha256) && str(manifest.sha256) !== publishedServerSha) {
    refuse(
      "receipt-binding",
      `manifest.sha256 ${shortSlot(str(manifest.sha256))} is not the published binary `
      + `${shortSlot(publishedServerSha)}`,
    );
  }

  // Source revision: smoke evidence is only meaningful for the build it was
  // run against, so a published slot built from another revision is refused.
  const receiptRevision = str(document.sourceRevision);
  const publishedRevision = str(manifest.sourceRevision);
  if (!receiptRevision) {
    refuse("source-revision", "the receipt records no sourceRevision, so no build can be named by this evidence");
  }
  if (!publishedRevision) {
    refuse(
      "source-revision",
      `the published slot ${shortSlot(slot)} records no manifest.sourceRevision, so it cannot be bound to `
      + `the receipt's ${receiptRevision}`,
    );
  }
  if (publishedRevision !== receiptRevision) {
    refuse(
      "source-revision",
      `the published slot ${shortSlot(slot)} was built from ${publishedRevision} but the receipt describes `
      + `${receiptRevision}; refusing to attach smoke evidence to the wrong build`,
    );
  }

  // Gate: the live worker serves the exact published binary.
  const health = readHealth();
  if (!health.ok) refuse("server-identity", health.detail);
  if (health.digest !== publishedServerSha) {
    refuse(
      "server-identity",
      `/api/health serves ${shortSlot(health.digest)} but the published binary ${serverFile} is `
      + `${shortSlot(publishedServerSha)}`,
    );
  }

  // Gate: the ENGINE executes the published engine bytes. Exactly one kind of
  // evidence can show that: a measurement taken from the running image.
  //
  // `plan.binarySha256` cannot. The manager writes it BEFORE `exec`
  // (`resident.rs::prepare_rust_execution_plan`) by hashing the published
  // *path*, so it names what the manager intended to start. A replaced slot, a
  // prepublished record left by a dead engine, or a pid record something else
  // bound all leave it spotless while other bytes run — the same proxy shape
  // `binSha256`-from-argv had for the manager. It is recorded here as a claim
  // (`planClaim`, `recorded-only`) and is never compared as if it were proof.
  //
  // The engine publishes `executableSha256 = sha256(/proc/self/exe)` — the same
  // measurement the server publishes as `/api/health.codeFingerprint.digest` —
  // in the state file it owns (`engine/serve/self_image.rs`). It is accepted
  // only together with the process identity it describes: the recorded pid must
  // still be the process that wrote the record (`processStartTime` == field 22
  // of `/proc/<pid>/stat`), so a dead engine's file cannot speak for a live one.
  const engineFile = path.join(dir, "tofu-engine");
  const publishedEngineSha = sha256Of(engineFile);
  let executingEngineSha = "";
  let engineMeasuredBy = "";
  let enginePid = 0;
  let enginePlanClaim = "";
  if (publishedEngineSha) {
    let service = {};
    try {
      service = JSON.parse(fs.readFileSync(executionServicePath, "utf8"));
    } catch (error) {
      refuse(
        "engine-identity",
        `the release publishes an engine (${shortSlot(publishedEngineSha)}) but the engine's `
        + `${executionServicePath} cannot be read (${error.code || error.message})`,
      );
    }
    const plan = service && typeof service.plan === "object" && service.plan ? service.plan : {};
    enginePlanClaim = str(service && service.binarySha256) || str(plan.binarySha256);
    engineMeasuredBy = str(service && service.executableMeasuredBy);
    executingEngineSha = str(service && service.executableSha256);
    enginePid = Number((service && service.pid) || 0) || 0;
    if (!executingEngineSha) {
      refuse(
        "engine-identity",
        `the running engine published no measurement of its own image (${executionServicePath} has `
        + `no executableSha256), so it cannot be shown to execute ${shortSlot(publishedEngineSha)}`
        + (enginePlanClaim
          ? `; plan.binarySha256 ${shortSlot(enginePlanClaim)} is a digest of the published path taken `
            + "before exec, not of the executing image, so it cannot stand in"
          : ", and no digest names the executing image"),
      );
    }
    const state = str(service && service.state);
    if (state !== "ready") {
      refuse(
        "engine-identity",
        `${executionServicePath} records state '${state || "none"}', not 'ready', so its engine `
        + `measurement ${shortSlot(executingEngineSha)} was not published by an engine that is serving`,
      );
    }
    const recordedStart = Number((service && service.processStartTime) || 0) || 0;
    const liveStart = procStartTicks(enginePid);
    if (!enginePid || !recordedStart || !liveStart || liveStart !== recordedStart) {
      refuse(
        "engine-identity",
        `${executionServicePath} records engine pid ${enginePid || "none"} (processStartTime `
        + `${recordedStart || "none"}) but `
        + (liveStart
          ? `that pid now runs a different process (start ${liveStart})`
          : "no such process is running")
        + `, so its self-measurement ${shortSlot(executingEngineSha)} describes no live engine`,
      );
    }
    if (executingEngineSha !== publishedEngineSha) {
      refuse(
        "engine-identity",
        `the engine executing as pid ${enginePid} measured itself as ${shortSlot(executingEngineSha)} `
        + `but the release published ${shortSlot(publishedEngineSha)} (${engineFile})`
        + (enginePlanClaim === publishedEngineSha
          ? `; the plan document claims the published digest ${shortSlot(enginePlanClaim)}, which is `
            + "why a plan-reading gate would have passed a stale image"
          : ""),
      );
    }
    gates["engine-identity"] = {
      ok: true,
      published: publishedEngineSha,
      executing: executingEngineSha,
      measuredBy: engineMeasuredBy || "unstated",
      pid: enginePid,
      source: executionServicePath,
      planClaim: { sha256: enginePlanClaim, evidence: "recorded-only" },
    };
  } else {
    gates["engine-identity"] = { ok: true, skipped: "no published engine in this slot" };
  }

  // Gate: the published manager is the EXECUTING manager, measured by the
  // prover — never reimplemented here, so the deploy and the re-derivation
  // cannot disagree. `active` reported from argv alone is not proof: a /reload
  // re-exec keeps argv[0] on the slot the process was launched from
  // (manager_activation.sh), so this refuses it even if the prover regresses.
  const receiptManagerSha = str(document.managerSha256);
  let managerPublishedSha = "";
  let managerExecutingSha = "";
  let managerEvidence = "";
  let managerPid = 0;
  let managerExe = "";
  if (receiptManagerSha) {
    const managerPath = path.resolve(releaseRootArg, "manager-current", "tofu-manager");
    managerPublishedSha = sha256Of(managerPath);
    if (!managerPublishedSha) {
      refuse(
        "manager-identity",
        `the receipt published manager ${shortSlot(receiptManagerSha)} but ${managerPath} is missing`,
      );
    }
    if (managerPublishedSha !== receiptManagerSha) {
      refuse(
        "manager-identity",
        `manager-current is ${shortSlot(managerPublishedSha)} but the receipt published `
        + `${shortSlot(receiptManagerSha)}; a manager this release did not publish proves nothing about it`,
      );
    }
    if (!fs.existsSync(proverScript)) {
      refuse("manager-identity", `the manager prover is missing: ${proverScript}`);
    }
    const run = runScript(proverScript, [
      "measure",
      "--project", project,
      "--published", managerPath,
      "--supervisor", supervisorUrl,
      "--json",
    ]);
    let verdict = {};
    try {
      verdict = JSON.parse(run.stdout);
    } catch {
      verdict = {};
    }
    const reason = str(verdict.reason);
    managerExecutingSha = str(verdict.runningSha256);
    managerEvidence = str(verdict.evidence);
    managerPid = Number(verdict.runningPid) || 0;
    managerExe = str(verdict.runningExe);
    if (run.status !== 0 || verdict.active !== true || reason !== MANAGER_ACTIVE) {
      refuse(
        "manager-identity",
        `the prover ${proverScript} reports '${reason || "no verdict"}'`
        + `${verdict.active === true && reason !== MANAGER_ACTIVE ? ` with active=${verdict.active}` : ""}`
        + ` for published ${shortSlot(receiptManagerSha)}: `
        + `${str(verdict.detail) || tail(run.stdout + run.stderr)}`,
      );
    }
    if (managerEvidence === "argv-launch-path") {
      refuse(
        "manager-identity",
        `the prover reports 'active' from argv-launch-path only for ${shortSlot(receiptManagerSha)}: `
        + "argv[0] keeps the slot the process was originally launched from (a /reload re-exec does not "
        + "rewrite it), so it cannot prove which image executes — treating this as NOT proven",
      );
    }
    if (str(verdict.publishedSha256) && str(verdict.publishedSha256) !== managerPublishedSha) {
      refuse(
        "manager-identity",
        `the prover hashed the published manager as ${shortSlot(str(verdict.publishedSha256))}, but `
        + `${managerPath} is ${shortSlot(managerPublishedSha)}`,
      );
    }
    if (managerExecutingSha && managerExecutingSha !== managerPublishedSha) {
      refuse(
        "manager-identity",
        `the prover reports the executing manager ${shortSlot(managerExecutingSha)}, not the published `
        + `${shortSlot(managerPublishedSha)}`,
      );
    }
    managerExecutingSha = managerPublishedSha;
    gates["manager-identity"] = {
      ok: true,
      published: managerPublishedSha,
      executing: managerExecutingSha,
      evidence: managerEvidence,
      pid: managerPid,
      prover: proverScript,
    };
  } else {
    gates["manager-identity"] = { ok: true, skipped: "this release published no manager" };
  }

  // Gate: live frontend manifest must match the receipt's recorded frontend
  // bundle (when the receipt records one), and the same digest is handed to
  // `smoke_server.sh` via `TOFU_SMOKE_FRONTEND_MANIFEST_SHA256` so a swap
  // between this check and smoke still fails.
  const recordedFrontend = (document.frontend && typeof document.frontend === "object")
    ? document.frontend
    : (document.build && document.build.frontend && typeof document.build.frontend === "object"
      ? document.build.frontend
      : null);
  let expectedFrontendManifest = "";
  let liveFrontendManifest = "";
  if (recordedFrontend) {
    expectedFrontendManifest = str(recordedFrontend.manifestSha256).trim().toLowerCase();
    const recordedSource = str(recordedFrontend.source).trim();
    if (!/^[0-9a-f]{64}$/.test(expectedFrontendManifest) || !recordedSource) {
      refuse(
        "frontend-identity",
        "the receipt's frontend block does not name a valid 64-hex manifestSha256 and source",
      );
    }
    const liveFe = readLiveFrontendManifest();
    if (!liveFe.ok) {
      refuse("frontend-identity", liveFe.detail);
    }
    if (liveFe.digest !== expectedFrontendManifest) {
      refuse(
        "frontend-identity",
        `live /static/vite/manifest.json digest ${shortSlot(liveFe.digest)} does not match `
        + `the receipt's recorded ${shortSlot(expectedFrontendManifest)} (source '${recordedSource}')`,
      );
    }
    liveFrontendManifest = liveFe.digest;
    gates["frontend-identity"] = {
      ok: true,
      published: expectedFrontendManifest,
      live: liveFrontendManifest,
      server: serverUrl,
    };
  } else {
    gates["frontend-identity"] = { ok: true, skipped: "this receipt records no frontend manifest" };
  }

  // Gate: the smoke suite, re-run now against the live server.
  if (!fs.existsSync(smokeScript)) {
    refuse("smoke", `the smoke gate is missing: ${smokeScript}`);
  }
  const smokeEnv = liveFrontendManifest
    ? { TOFU_SMOKE_FRONTEND_MANIFEST_SHA256: liveFrontendManifest }
    : null;
  const smoke = runScript(smokeScript, [serverUrl], smokeEnv);
  if (smoke.status !== 0) {
    refuse("smoke", `${smokeScript} ${serverUrl} exited ${smoke.status}: ${tail(smoke.stdout + smoke.stderr)}`);
  }

  // Every gate passed NOW. Record the measurement, keep the earlier trail.
  gates["receipt-binding"] = { ok: true, published: publishedServerSha };
  gates["source-revision"] = { ok: true, revision: receiptRevision };
  gates["server-identity"] = {
    ok: true,
    published: publishedServerSha,
    live: health.digest,
    server: serverUrl,
  };
  gates["smoke"] = { ok: true, exit: 0, script: smokeScript, server: serverUrl };

  const history = historyOf(document);
  const previousState = str(document.state);
  const terminal = previousState === "failed" || previousState === "rolled-back";
  const lastEntry = history.length ? history[history.length - 1] : {};
  // The phase the aborted run stopped in (`started`/`published`/`restarting`).
  let phase = "";
  for (let index = history.length - 1; index >= 0; index -= 1) {
    const state = str(history[index].state);
    if (state && state !== "failed" && state !== "rolled-back") {
      phase = state;
      break;
    }
  }
  // Gates the earlier receipt carried no passing evidence for. This is what
  // "which gate previously failed" means for a deploy that aborted on its own
  // bookkeeping rather than on a measurement.
  const unproven = [];
  if (!str(document.sourceRevision)) unproven.push("source-revision");
  if (str(document.liveDigest) !== publishedServerSha) unproven.push("server-identity");
  if (receiptManagerSha && !managerExecuting(document)) unproven.push("manager-identity");
  if (!(document.smoke && trusty(document.smoke.ran) && trusty(document.smoke.ok))) unproven.push("smoke");
  const previousFailure = terminal
    ? {
      state: previousState,
      at: str(document.updatedAt),
      detail: str(lastEntry.detail),
      phase,
      unproven,
    }
    : null;

  const at = formatLocalIso();
  const measured = {
    serverSha256: publishedServerSha,
    healthDigest: health.digest,
    engineSha256: publishedEngineSha,
    engineExecutingSha256: executingEngineSha,
    engineMeasuredBy: engineMeasuredBy || "unstated",
    enginePid,
    enginePlanClaimSha256: enginePlanClaim,
    managerPublishedSha256: managerPublishedSha,
    managerExecutingSha256: managerExecutingSha,
    sourceRevision: receiptRevision,
    ...(liveFrontendManifest ? { frontendManifestSha256: liveFrontendManifest } : {}),
  };
  const note = detail || (
    `reverified from live gates: server ${shortSlot(publishedServerSha)} serving, `
    + `${publishedEngineSha
      ? `engine ${shortSlot(publishedEngineSha)} executing (self-measured ${shortSlot(executingEngineSha)}, pid ${enginePid})`
      : "engine not-published"}, `
    + `${managerPublishedSha
      ? `manager ${shortSlot(managerPublishedSha)} executing (${managerEvidence})`
      : "no manager published"}, `
    + `smoke exit 0`
    + `${previousFailure ? `; the original receipt had ended '${previousFailure.state}': ${previousFailure.detail}` : ""}`
  );
  const extra = {
    finishedAt: at,
    liveDigest: health.digest,
    ...(liveFrontendManifest ? { liveFrontendManifestSha256: liveFrontendManifest } : {}),
    smoke: {
      ran: true,
      ok: true,
      at,
      detail: `reverify re-ran ${smokeScript} against ${serverUrl}: exit 0`,
    },
    // A verified release is by definition live and verified: the retry rule is
    // answered by the state, and the fields an abort leaves behind are cleared
    // so a reader never sees a stale `stoppedAt`/`reason` beside `verified`.
    stoppedAt: "",
    reason: "",
    publishedLive: true,
    retry: retryRuleFor({ state: VERIFIED }, true),
    reverified: true,
    reverifiedAt: at,
    reverify: {
      at,
      gates,
      measured,
      previousState,
      previousFailure,
      server: serverUrl,
      supervisor: supervisorUrl,
      prover: proverScript,
      smokeScript,
      executionService: executionServicePath,
    },
    previousFailure,
  };
  if (receiptManagerSha) {
    // The measurement is fresh, so it replaces the recorded activation fields;
    // the earlier history entry that recorded the old measurement stays.
    extra.managerRunningSha256 = managerExecutingSha;
    extra.managerRunningPid = managerPid;
    extra.managerRunningExe = managerExe;
    extra.managerActive = true;
    extra.managerActivation = MANAGER_ACTIVE;
    extra.managerEvidence = {
      pid: managerPid,
      exe: managerExe,
      evidence: managerEvidence,
      measuredAt: at,
    };
  }
  const written = transition(
    dir,
    VERIFIED,
    extra,
    note,
    { reverified: true, measured, previousFailure },
  );
  const verdict = classify(dir);
  if (verdict.trust !== "verified") {
    // Reverting is the safe direction: never leave a terminal `verified` that
    // the reader (the same predicate `show` and the manager use) rejects.
    writeReceipt(dir, document);
    fail(
      `reverify wrote a receipt its own reader rejects (${verdict.reason}); the previous receipt was restored`,
      1,
    );
  }
  process.stdout.write(`${written}\n`);
  process.exit(0);
}

fail(`unknown command ${command}`, 2);
NODE
