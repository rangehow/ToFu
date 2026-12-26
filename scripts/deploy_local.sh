#!/usr/bin/env bash
# ════════════════════════════════════════════════════════════════
#  deploy_local.sh — One-command build, publish, reload & verify
# ════════════════════════════════════════════════════════════════
#
#  Designed so maintainers do NOT need to know Rust/Cargo internals:
#    ./scripts/deploy_local.sh                  # full frontend + Rust deploy
#    ./scripts/deploy_local.sh --frontend-only  # fast frontend-only refresh (no Rust compile, no downtime)
#    ./scripts/deploy_local.sh --status         # check running vs disk drift
#    ./scripts/deploy_local.sh --skip-frontend  # Rust-only deploy (asserts bundle exists & is fresh)
#    ./scripts/deploy_local.sh --skip-frontend --allow-stale-frontend
#                                               # explicitly override stale frontend source check
#    ./scripts/deploy_local.sh --no-prune       # keep older data/releases/<sha> directories
#    ./scripts/deploy_local.sh --reuse-build data/releases/build-<rev>-<artifact>.json
#                                               # publish an audited build: no cargo
#                                               # compile, no bundle rebuild (the
#                                               # frontend is asserted, not built)
#    ./scripts/deploy_local.sh --rebuild        # explicit: compile in this deploy (the default)
#    ./scripts/deploy_local.sh --no-build       # publish target/release as-is (nothing proves it)
#    ./scripts/deploy_local.sh --print-build-plan  # the cargo argv + artifact roles, as JSON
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
#  A third property, learned from the same session: THE BYTES WE VERIFIED AND THE
#  BYTES WE PUBLISH ARE ONE OBJECT. `asgn-7f59b37e2dfc` spent 146 s building and
#  proved every fix's literal was present in the new binaries (and that no literal
#  count dropped); the deploy then had no way to publish that build, recompiled
#  from source, and shipped a second binary nobody had audited. `--reuse-build
#  <receipt>` publishes an existing audited build — `scripts/build_release_binaries.sh`
#  writes the receipt — and refuses, by name, when the receipt does not describe
#  these bytes. It never falls back to recompiling: `--rebuild` (or simply
#  running this script with no reuse flag) is the explicit, differently-named
#  command that does that, because a silent
#  fallback would publish bytes the operator did not ask for under a command that
#  claimed to publish audited ones. `--no-build` is the third and weakest mode:
#  publish whatever `target/release/` already holds, with no receipt to prove
#  those bytes — the receipt then records provider `prebuilt-on-disk`, so "the
#  operator asked for the bytes on disk" stays distinguishable from both an
#  audited build and a compile in the deploy.
#
#  A receipt is only publishable while it still describes ONE tree. It names the
#  revision the bytes were compiled from (`sourceRevision` == `headAtStart`), the
#  HEAD the build ended on (`headAtFinish`) and whether those differ
#  (`sourceMovedDuringBuild`); this deploy refuses a receipt that says the tree
#  moved under it (32) or that predates those readings (22), because a build
#  stamped with whatever HEAD held when its receipt was written names a tree its
#  bytes never came from (2026-12-13: started on be80504f6, stamped e1c01141f).
#
#  The named refusals:
#
#    build-receipt-missing   20  no readable receipt at the path given
#    build-receipt-malformed 21  not JSON, or not schema tofu.build-receipt/v1
#    build-receipt-incomplete 22  a field the gate needs is absent or unusable
#    build-stale-source      23  receipt revision != HEAD, or tracked edits
#    build-artifact-mismatch 24  a published artifact is not the hashed byte
#    build-not-locked        25  the build was not run with --locked
#    build-provider-mismatch 26  a different provider/command/artifact set
#    build-gate-unavailable  27  the gate could not decide (fail closed)
#    frontend-bundle-missing 28  there is no static/vite/manifest.json to serve
#    frontend-bundle-malformed 29  the manifest does not describe a servable
#                                 bundle (bad JSON, no entries, no entry chunk,
#                                 or it names a file that is not on disk)
#    frontend-bundle-mismatch 30  the bundle on disk is not the audited one, or
#                                 the live server is not serving the measured one
#    frontend-unmeasured     31  the live bundle could not be MEASURED at all
#    build-source-moved      32  the receipt says HEAD moved while it compiled,
#                                 so its bytes belong to no single tree
#                                 (no answer, no status, or an empty body). Not a
#                                 mismatch: a mismatch is a measurement.
#    artifact-unreceipted    33  a binary about to be published has no VERIFIED
#                                 receipt covering its sha256 (the 2026-12-13
#                                 audit: engine on disk 555a43d7, receipts naming
#                                 three other digests)
#    build-literals-unverified 34  the receipt's byte binding did not verify: a
#                                 literal the tree's own commits introduce is not
#                                 in the bytes, or the manager's embedded source
#                                 fingerprint is not this tree's. The refusal names
#                                 the literal and the file that introduced it.
#    frontend-bundle-stale   35  under --skip-frontend, frontend sources changed or
#                                 are newer than static/vite/manifest.json (pass
#                                 --allow-stale-frontend to override explicitly)
#
#  A fifth property: A PUBLISH THAT ALREADY RESTARTED IS NEVER REPORTED AS A
#  PLAIN FAILURE. The 2026-12-13 `--reuse-build` deploy published, restarted the
#  engine (old pid 1006716 exited `server_shutdown`, new pid 1466435 came up
#  serving the published digest) and then died ONE SECOND LATER in
#  `frontend-serve` with `live manifest none (HTTP 200)`. The manifest request had
#  succeeded; the SINK it was hashed through did not exist, because that sink was
#  a `mktemp` file under the inherited `TMPDIR` — the scratch root of the Worker's
#  engine sandbox, and the restart it had just asked for shut that engine down and
#  its teardown removed the directory. The receipt then read `failed` with
#  `smoke.ran=false`, which is indistinguishable from a deploy that never shipped
#  anything, so it was retried — and each retry published and restarted again.
#  Three things now make that shape unrepeatable:
#   (a) the live manifest is measured WITHOUT a scratch sink (the body is hashed
#       from the pipe), and "could not measure" (31) is not "measured a
#       mismatch" (30);
#   (b) the scratch root is re-proved after the restart, because the restart is
#       exactly what can remove the inherited one (`reprove_scratch_root`);
#   (c) the receipt records the restart (`state: restarted`, `restart.performed`,
#       `restart.httpStatus`) before any gate that can fail, records the smoke
#       verdict whether it passed or failed (`smoke.ran/ok/exit`), and an abort
#       after that point ends in `state: unverified` with `stoppedAt`, `reason`,
#       `publishedLive` and a `retry` policy of `reverify-only` — never `failed`.
#       `failed` now means what a retry needs it to mean: NOTHING this deploy
#       published is serving, so re-running is safe. Anything else must be
#       re-derived with `scripts/deploy_receipt.sh reverify`, which never
#       restarts the worker.
#
#  A fourth property: THE FRONTEND BUNDLE IS AN ARTIFACT WITH A NAME, NOT A SIDE
#  EFFECT. `f021ef08c` stopped tracking `static/vite/manifest.json` — right, it
#  is pure build output — and with it went the only reason a checkout was likely
#  to HAVE one. Nothing replaced that: `--skip-frontend` never looked at
#  `static/vite` at all, a full deploy printed `(missing)` and exited 0, the
#  release slot carried binaries only, and `smoke_server.sh` accepted any page
#  that mentioned `static/vite/` — which the host's FALLBACK shell (rendered from
#  `previous-manifest.json`) also does. So the frontend is now the fourth
#  artifact ROLE in the build plan and the build receipt
#  (`scripts/frontend_bundle_digest.mjs` defines exactly what is measured and why
#  it is enough: the manifest's own sha256 plus the sha256 of every file the
#  manifest names), every deploy asserts the bundle by name BEFORE it publishes
#  anything, the receipt declares where the served bytes come from
#  (`frontend.source`, `checkout` today: a slot publishes binaries only, so the
#  checkout's `static/vite` IS what the server serves), and after the restart the
#  deploy proves the LIVE server serves the manifest it measured.
#
#  The invariant that keeps that assertion honest: `static/vite` is a generated
#  path in the build plan AND ignored by `.gitignore` (`/static/vite`), so the
#  bundle can never become a tracked file that a dirty-tree check or an update
#  merge rewrites mid-deploy — which is precisely why it needs its own assertion
#  instead of riding along with the binary digests.
#
set -euo pipefail

# Never let inherited GIT_* repository overrides hijack `git -C "$PROJECT"`.
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR \
    GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES \
    GIT_PREFIX GIT_SUPER_PREFIX

PROJECT="$(cd "$(dirname "$0")/.." && pwd -P)"
PORT="${PORT:-15000}"
SUPERVISOR_PORT="${TOFU_SUPERVISOR_PORT:-15001}"
SERVER="http://127.0.0.1:${PORT}"
SUPERVISOR="http://127.0.0.1:${SUPERVISOR_PORT}"

MODE="full"
SKIP_FRONTEND=0
ALLOW_STALE_FRONTEND=0
PRUNE_RELEASES=1
# Set by `--reuse-build <receipt>`: publish the artifacts that receipt proves
# instead of compiling. Set by `--rebuild`: say so out loud, because the two
# commands must not be mistakable in a run log.
BUILD_REUSE_RECEIPT=""
REBUILD_EXPLICIT=0
# Set by `--no-build`: publish whatever `target/release/` already holds, without
# compiling and without a receipt to prove those bytes. Honest on purpose — the
# receipt then names provider `prebuilt-on-disk`, never an audited build.
BUILD_NO_BUILD=0

while [ "$#" -gt 0 ]; do
    case "$1" in
        --status) MODE="status"; shift ;;
        --frontend-only) MODE="frontend"; shift ;;
        --skip-frontend) SKIP_FRONTEND=1; shift ;;
        --allow-stale-frontend) ALLOW_STALE_FRONTEND=1; shift ;;
        --no-prune) PRUNE_RELEASES=0; shift ;;
        --reuse-build)
            [ "$#" -ge 2 ] || { echo "--reuse-build needs a build receipt path" >&2; exit 2; }
            BUILD_REUSE_RECEIPT="$2"; shift 2 ;;
        --reuse-build=*) BUILD_REUSE_RECEIPT="${1#*=}"; shift ;;
        --rebuild) REBUILD_EXPLICIT=1; shift ;;
        --no-build) BUILD_NO_BUILD=1; shift ;;
        --print-build-plan) MODE="buildplan"; shift ;;
        -h|--help)
            awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$0"
            exit 0
            ;;
        *) echo "Unknown option: $1" >&2; exit 2 ;;
    esac
done

# A reuse request and a rebuild request answer the same question two ways. Taking
# either silently would decide for the operator which bytes ship, so refuse the
# combination instead of picking one.
if [ -n "$BUILD_REUSE_RECEIPT" ] && [ "$REBUILD_EXPLICIT" -eq 1 ]; then
    echo "--reuse-build and --rebuild contradict each other: --reuse-build publishes an existing audited build, --rebuild compiles from source now. Pick one." >&2
    exit 2
fi
if [ -n "$BUILD_REUSE_RECEIPT" ] && [ "$MODE" != "full" ]; then
    echo "--reuse-build publishes the release tuple, so it cannot be combined with --status or --frontend-only." >&2
    exit 2
fi
if [ "$BUILD_NO_BUILD" -eq 1 ] && [ "$MODE" != "full" ]; then
    echo "--no-build publishes the release tuple, so it cannot be combined with --status or --frontend-only." >&2
    exit 2
fi
if [ "$BUILD_NO_BUILD" -eq 1 ] && [ -n "$BUILD_REUSE_RECEIPT" ]; then
    echo "--no-build and --reuse-build contradict each other: --reuse-build publishes the bytes a receipt proves, --no-build publishes whatever is on disk with nothing to prove it. Pick one." >&2
    exit 2
fi
if [ "$BUILD_NO_BUILD" -eq 1 ] && [ "$REBUILD_EXPLICIT" -eq 1 ]; then
    echo "--no-build and --rebuild contradict each other: one skips the compile, the other insists on it. Pick one." >&2
    exit 2
fi
if [ -n "$BUILD_REUSE_RECEIPT" ] && [ "${BUILD_REUSE_RECEIPT#-}" != "$BUILD_REUSE_RECEIPT" ]; then
    echo "--reuse-build needs a path to a build receipt, not the option '$BUILD_REUSE_RECEIPT'." >&2
    exit 2
fi
# An audited build is a tuple: the binaries AND the frontend bundle that build
# produced, and a run that recompiles the bundle while publishing that tuple would
# ship a frontend no receipt ever measured. That used to be prevented by demanding
# `--skip-frontend` — which turned the command `build_release_binaries.sh` prints
# into a dead end: it failed two seconds after the build told the operator to run
# it. The requirement is therefore implied rather than demanded, and the property
# is enforced where it can be MEASURED instead of declared: the bundle on disk is
# compared with the digests the receipt recorded (frontend-bundle-mismatch, exit
# 30), so a bundle rebuilt after the audit is refused by name with both digests.
# Explicit rebuild requests remain contradictions (--rebuild, --frontend-only,
# --no-build) and are refused above.
REUSE_IMPLIED_SKIP=0
if [ -n "$BUILD_REUSE_RECEIPT" ] && [ "$SKIP_FRONTEND" -eq 0 ] && [ "$MODE" = "full" ]; then
    SKIP_FRONTEND=1
    REUSE_IMPLIED_SKIP=1
fi

say() { printf '[deploy %s] %s\n' "$(date +%H:%M:%S)" "$*"; }

# Read one string field out of a JSON object already in hand (a prover verdict, a
# recorded build block). Missing, null and non-string values read as "", so a
# caller can never print `undefined` as if it were a measurement.
json_field() {
    node -e '
const value = JSON.parse(process.argv[1] || "{}");
const key = process.argv[2];
process.stdout.write(String(value[key] === undefined || value[key] === null ? "" : value[key]));
' "$1" "$2"
}

# The same reader for a nested field (`frontend.manifestSha256`), because the
# build block now records the frontend as a block of its own.
json_path() {
    node -e '
const value = JSON.parse(process.argv[1] || "{}");
let cursor = value;
for (const key of String(process.argv[2] || "").split(".")) {
  if (cursor === null || cursor === undefined) break;
  cursor = cursor[key];
}
process.stdout.write(cursor === undefined || cursor === null ? "" : String(cursor));
' "$1" "$2"
}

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
# What this deploy PROVED about the live server, and therefore what an abort is
# allowed to say: "" = not measured, 0 = the published bytes are not serving,
# 1 = they are. Set by a measurement (the digest poll, or the fallback
# measurement the finalizer takes), never by assumption.
PUBLISHED_LIVE=""
RESTART_HTTP_STATUS=""
# The short "what stopped this run" sentence the receipt's `reason` field keeps,
# next to the long detail that also quotes the child's stderr tail.
RECEIPT_STOP_REASON=""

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

# What the LIVE server reports it is running, measured now (3 s). Empty when it
# cannot be reached or answers without a digest. Defined up here because the abort
# path uses it from the FIRST mutating step on: a publish that dies before the
# restart still has to be judged "is anything serving?" (see published_live_state),
# and a function defined further down does not exist yet at that point.
live_binary_sha() {
    curl -fsS -m 3 "$SERVER/api/health" 2>/dev/null | node -e '
      let s = ""; process.stdin.on("data", c => s += c).on("end", () => {
        try { console.log(JSON.parse(s)?.codeFingerprint?.digest || ""); } catch {}
      });
    ' || true
}

# Are the bytes THIS deploy published the bytes the live server reports running?
# `true`, `false`, or `unknown` (the server could not be measured). This is the
# input to the retry rule, so it is measured at the moment of the abort instead of
# assumed from the phase the run reached: a phase says what the script was doing,
# a digest says what is SERVING.
published_live_state() {
    local live=""
    if [ -z "${EXPECTED_SHA:-}" ]; then
        printf 'false'
        return 0
    fi
    if [ "$PUBLISHED_LIVE" = "1" ]; then
        printf 'true'
        return 0
    fi
    # `live_binary_sha` may not exist yet when a very early abort fires.
    if declare -F live_binary_sha >/dev/null 2>&1; then
        live="$(live_binary_sha 2>/dev/null || true)"
    fi
    if [ -z "$live" ]; then
        printf 'unknown'
    elif [ "$live" = "$EXPECTED_SHA" ]; then
        printf 'true'
    else
        printf 'false'
    fi
    return 0
}

atomic_symlink_dir() {
    local target="$1" link="$2" tmp
    [ -n "$target" ] && [ -d "$target" ] || return 0
    tmp="${link}.rollback-tmp.$$"
    rm -f "$tmp"
    ln -s "$target" "$tmp" && mv -Tf "$tmp" "$link"
}

rollback_unlive_symlinks() {
    # Restore `current` and `manager-current` only when the published release
    # never became live (state=failed, PUBLISHED_LIVE=0), so a failed pre-live
    # deploy never leaves symlinks pointing at an unserving slot while never
    # disturbing a live-but-unverified slot that needs `reverify`.
    [ "${PUBLISHED_LIVE:-0}" -eq 0 ] || return 0
    local restored=0
    if [ -n "${PREVIOUS_CURRENT_SLOT:-}" ] && [ -d "$PREVIOUS_CURRENT_SLOT" ]; then
        if atomic_symlink_dir "$PREVIOUS_CURRENT_SLOT" "$PROJECT/data/releases/current"; then
            restored=1
        fi
    fi
    if [ -n "${PREVIOUS_MANAGER_SLOT:-}" ] && [ -d "$PREVIOUS_MANAGER_SLOT" ]; then
        if atomic_symlink_dir "$PREVIOUS_MANAGER_SLOT" "$PROJECT/data/releases/manager-current"; then
            restored=1
        fi
    fi
    if [ "$restored" -eq 1 ]; then
        say "Rolled back release symlinks (current=${PREVIOUS_CURRENT_SLOT:-unchanged}, manager-current=${PREVIOUS_MANAGER_SLOT:-unchanged})."
    fi
}

receipt_fail() {
    if [ -z "$RELEASE_DIR" ] || [ ! -x "$RECEIPT" ]; then
        return 0
    fi
    # One failure per deploy, and never over a state that already answers the
    # question: `verified` is this deploy's own evidence, and the other three mean
    # `die()` (or an earlier exit) already recorded this abort.
    case "$(receipt_state || true)" in
        verified|failed|rolled-back|unverified)
            DEPLOY_FINALIZED=1
            return 0
            ;;
    esac
    DEPLOY_FINALIZED=1
    # Recording the abort must not depend on the scratch root that may be the thing
    # that just died: `deploy_receipt.sh` is a bash heredoc, and bash writes heredocs
    # to a temp file under TMPDIR. The restart removes exactly that directory (its
    # engine sandbox), so an abort in the first second after a restart would fail to
    # write the very record that says what happened.
    if declare -F reprove_scratch_root >/dev/null 2>&1; then
        if [ -n "${TMPDIR:-}" ] && { [ ! -d "$TMPDIR" ] || [ ! -w "$TMPDIR" ]; }; then
            reprove_scratch_root >/dev/null 2>&1 || true
        fi
    fi
    # WHICH state: the measurement, not the mood. `failed` may only be written
    # when the live server was measured serving OTHER bytes, because a retry driver
    # reads it as "nothing shipped, try again". When the published bytes are live —
    # or when that cannot be measured — the receipt says `unverified`, so nobody
    # retries a publish that already restarted the worker into another restart.
    local live="" state=""
    live="$(published_live_state)"
    [ -n "$live" ] || live="unknown"
    case "$live" in
        false) state="failed" ;;
        *) state="unverified" ;;
    esac
    local reason="${RECEIPT_STOP_REASON:-}"
    [ -n "$reason" ] || reason="$1"
    "$RECEIPT" fail --release-dir "$RELEASE_DIR" \
        --state "$state" \
        --stopped-at "$DEPLOY_PHASE" \
        --reason "$reason" \
        --published-live "$live" \
        --detail "$*" >/dev/null 2>&1 || true
    if [ "$state" = "failed" ]; then
        rollback_unlive_symlinks
    fi
    if [ "$state" = "unverified" ]; then
        local what=""
        if [ "$live" = "true" ]; then
            what="the release this deploy published (${EXPECTED_SHA:0:12}) is ALREADY SERVING"
        else
            what="whether the release this deploy published (${EXPECTED_SHA:0:12}) is serving could not be measured"
        fi
        printf '[deploy %s] RETRY RULE: %s — do NOT re-run this deploy (it would publish and restart the worker again); re-derive the verdict with: bash scripts/deploy_receipt.sh reverify --release-dir %s\n' \
            "$(date +%H:%M:%S)" "$what" "$RELEASE_DIR" >&2
    fi
    return 0
}
# `die REASON [EXIT-CODE]`: the optional status lets a NAMED refusal carry its
# own exit code out of the script (the frontend gates do: 28/29/30/31), while the
# EXIT finalizer still records the phase and the reason it stopped — one abort
# mechanism, not a second one beside it.
die() {
    local reason="$1" status="${2:-1}"
    printf '[deploy %s] ERROR: %s\n' "$(date +%H:%M:%S)" "$reason" >&2
    # The receipt's own `reason` field: the sentence and the exit code, so a reader
    # of the receipt does not have to find the run log to know what stopped it.
    RECEIPT_STOP_REASON="${reason} (exit ${status})"
    if [ "$status" -eq 1 ]; then
        receipt_fail "$(failure_detail "$reason" "${DEPLOY_CHILD_RC:-0}")"
    else
        receipt_fail "$(failure_detail "$reason" "$status")"
    fi
    exit "$status"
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
        failed|rolled-back|unverified)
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
        RECEIPT_STOP_REASON="the deploy returned success without recording a verified receipt (exit 0)"
        receipt_fail "$(failure_detail 'the deploy returned success without recording a verified receipt')"
        exit 1
    fi
    # `BASH_COMMAND` in an EXIT trap is *usually* the failing command, but bash also
    # reports the builtin that was executing when a function returned — the first
    # abort recorded this way read `'return "$status"' returned non-zero`, which
    # names nothing. Quote it only when it names real work; otherwise the phase is
    # the honest answer.
    local reason="the deploy aborted in phase '$DEPLOY_PHASE'"
    local quoted=0
    case "$command" in
        ""|return*|exit*|local*|declare*|readonly*|:*|test*|shift*|read*|printf*|echo*|trap*|umask*)
            ;;
        *)
            reason="'${command:0:200}'"
            quoted=1
            ;;
    esac
    if [ "$quoted" -eq 1 ]; then
        RECEIPT_STOP_REASON="$reason returned non-zero (exit $status)"
    else
        RECEIPT_STOP_REASON="$reason (exit $status)"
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

# ── The build plan: one definition, two consumers ────────────────────────────
# This script owns the build. `scripts/build_release_binaries.sh` writes a build
# receipt for exactly this argv and this artifact set, and asks for the plan with
# `deploy_local.sh --print-build-plan`, so a receipt can never record a command
# line or an artifact set this deploy would not use. The `--reuse-build` gate
# re-reads the plan and compares it with the receipt, so drift between the two is
# a named refusal (`build-provider-mismatch`), never a silent trust.
BUILD_PROFILE="release"
BUILD_TARGET_DIR="target/release"
BUILD_CARGO_ARGS=(
    build --release --locked --offline
    -p tofu-server --bin tofu-server
    -p tofu-sql-authority --bin tofu-sql-authority
    -p tofu-manager --bin tofu-manager
    -p tofu-cli --bin tofu
)
# Multicall aliases served by `tofu-server` via argv[0] dispatch
# (`packages/tofu-server/src/bin/tofu_server.rs`), hardlinked immediately after
# `cargo build` to eliminate duplicate release links (~120 MB saved per build).
BUILD_MULTICALL_LINKS=(
    "target/release/tofu-server:target/release/tofu-engine"
    "target/release/tofu-server:target/release/tofu-mcp-host"
)
# The artifacts the release tuple publishes, and where the build puts them. The
# three runtime binaries are what the slot serves; the manager is published too
# (`--manager`), so a reused build must not pair audited bytes with an unaudited
# manager: all four are re-hashed or the deploy refuses.
#
# `frontend` is the fourth role, and the only TREE: `static/vite` is a directory
# of build output, so it is measured by `scripts/frontend_bundle_digest.mjs`
# rather than by hashing a single file. It belongs here because the thing that
# gets served is the bundle, and a deploy that publishes a server binary while
# saying nothing about the bundle has published half a release: that is exactly
# how a checkout with no manifest reached the browser tonight.
BUILD_ARTIFACT_ROLES=(server engine sql-authority manager frontend)
BUILD_ARTIFACT_PATHS=(
    target/release/tofu-server
    target/release/tofu-engine
    target/release/tofu-sql-authority
    target/release/tofu-manager
    static/vite
)
BUILD_ARTIFACT_KINDS=(file file file file tree)
# Where the served frontend comes from, recorded in the receipt. This is the one
# claim in the deploy about ANOTHER process's configuration, so it is pinned to
# the code that decides it: `packages/tofu-server/src/config.rs`
# (`ServerConfig::from_env`) resolves the static root as `TOFU_FRONT_STATIC` ->
# `<project_root>/static` (if a directory) -> `<project_root>/current/static` ->
# `<project_root>/static`, with `project_root` = `TOFU_PROJECT_PATH` or the
# process CWD. A release slot holds binaries only (`scripts/release_server.sh`
# copies nothing else) and the live server (`data/releases/current/tofu-server
# serve`) runs with the project CWD, so the directory it serves is the checkout's
# `static/vite`: measured on the live host, the slot has no `static/`, yet
# `GET /static/vite/assets/application-CTIoU2KL.js` answers 200 with the real
# 1.9 MB chunk and an entry-graph prologue. Declared here so a receipt says which
# bytes were on the wire, and so a future slot-served frontend has to name itself
# instead of silently changing meaning.
#
# Inputs this file DELIBERATELY IGNORES: `TOFU_FRONT_STATIC` and
# `TOFU_PROJECT_PATH`. Re-deriving the served root in bash would be a second
# definition of a rule that already lives in `config.rs` — and a shell copy cannot
# follow the file, so it would drift silently and start describing a directory the
# server does not read. Instead the disagreement is caught where it is measurable:
# this deploy measures the checkout tree it publishes, then compares the SERVED
# manifest digest to that measurement after restart (`frontend-bundle-mismatch`,
# exit 30, and `--reuse-build` refuses the same way before publishing). So the
# receipt can only reach `verified` when the bytes the server hands out ARE the
# bytes the receipt names — whatever environment the server happens to run with.
BUILD_FRONTEND_SOURCE="checkout"
BUILD_FRONTEND_PATH="static/vite"
BUILD_FRONTEND_MANIFEST="static/vite/manifest.json"
FRONTEND_DIGEST_TOOL="$PROJECT/scripts/frontend_bundle_digest.mjs"
# The one implementation of "are these bytes the compilation of that tree?": the
# builder writes its measurement into the receipt and the publish gate re-runs it.
VERIFY_TOOL="$PROJECT/scripts/release_build_verify.cjs"
# Tracked paths a build or a deploy legitimately rewrites. The source gate
# refuses tracked modifications OUTSIDE these: a build from a modified tree is
# not a build of the revision its receipt names. This list is code, and a receipt
# that declares a different one is refused, so a hand-edited receipt cannot
# declare the whole checkout "generated" and walk past the gate.
BUILD_GENERATED_PATHS=(static/vite "static/.vite-build-*" "static/.vite-restore-*" "static/.vite-old-*")

BUILD_PLAN=""
BUILD_REUSED=0
BUILD_RECEIPT_PATH=""
BUILD_RECEIPT_SHA256=""
BUILD_SOURCE_REVISION=""
# The `build` block this deploy records into data/releases/<sha>/deploy-receipt.json.
# It names the receipt (and its sha256) the published bytes were taken from, or
# says "built in this deploy, no independent audit" — the field that lets a
# reader tell the two apart, which the 2026-12-12 receipt could not.
BUILD_PROVENANCE_JSON=""
# The measured frontend bundle (scripts/frontend_bundle_digest.mjs) and the
# manifest digest the LIVE server must be serving once the restart is done.
FRONTEND_BUNDLE_JSON=""
EXPECTED_FRONTEND_MANIFEST_SHA=""

print_build_plan() {
    DEPLOY_PLAN_PROJECT="$PROJECT" \
    DEPLOY_PLAN_PROFILE="$BUILD_PROFILE" \
    DEPLOY_PLAN_TARGET_DIR="$BUILD_TARGET_DIR" \
    DEPLOY_PLAN_ARGV="$(printf '%s\n' "${BUILD_CARGO_ARGS[@]}")" \
    DEPLOY_PLAN_ROLES="$(printf '%s\n' "${BUILD_ARTIFACT_ROLES[@]}")" \
    DEPLOY_PLAN_PATHS="$(printf '%s\n' "${BUILD_ARTIFACT_PATHS[@]}")" \
    DEPLOY_PLAN_KINDS="$(printf '%s\n' "${BUILD_ARTIFACT_KINDS[@]}")" \
    DEPLOY_PLAN_GENERATED="$(printf '%s\n' "${BUILD_GENERATED_PATHS[@]}")" \
    DEPLOY_PLAN_MULTICALL="$(printf '%s\n' "${BUILD_MULTICALL_LINKS[@]}")" \
    DEPLOY_PLAN_FRONTEND_PATH="$BUILD_FRONTEND_PATH" \
    DEPLOY_PLAN_FRONTEND_MANIFEST="$BUILD_FRONTEND_MANIFEST" \
    DEPLOY_PLAN_FRONTEND_SOURCE="$BUILD_FRONTEND_SOURCE" \
        node - <<'NODE'
const env = process.env;
const lines = (value) => String(value || "").split("\n").filter((line) => line !== "");
const argv = ["cargo", ...lines(env.DEPLOY_PLAN_ARGV)];
const roles = lines(env.DEPLOY_PLAN_ROLES);
const paths = lines(env.DEPLOY_PLAN_PATHS);
const kinds = lines(env.DEPLOY_PLAN_KINDS);
if (roles.length !== paths.length || roles.length !== kinds.length) {
  process.stderr.write(
    `deploy_local: the build plan has ${roles.length} artifact roles, ${paths.length} paths and ${kinds.length} kinds\n`,
  );
  process.exit(2);
}
const plan = {
  schema: "tofu.build-plan/v1",
  project: env.DEPLOY_PLAN_PROJECT,
  profile: env.DEPLOY_PLAN_PROFILE,
  targetDir: env.DEPLOY_PLAN_TARGET_DIR,
  commandArgv: argv,
  command: argv.join(" "),
  // Measured from the argv that actually runs, never asserted.
  locked: argv.includes("--locked"),
  offline: argv.includes("--offline"),
  // `kind` is how the artifact is measured: a `file` is hashed directly, a
  // `tree` (the frontend bundle) through scripts/frontend_bundle_digest.mjs.
  artifacts: roles.map((role, index) => ({ role, path: paths[index], kind: kinds[index] })),
  multicallLinks: lines(env.DEPLOY_PLAN_MULTICALL).map((pair) => {
    const idx = pair.indexOf(":");
    return { source: pair.slice(0, idx), target: pair.slice(idx + 1) };
  }),
  generatedPaths: lines(env.DEPLOY_PLAN_GENERATED),
  // Which bytes the release actually SERVES, and where they come from. Declared
  // once, next to the artifact set, so the receipt can quote it instead of
  // implying it.
  frontend: {
    role: "frontend",
    path: env.DEPLOY_PLAN_FRONTEND_PATH,
    manifestPath: env.DEPLOY_PLAN_FRONTEND_MANIFEST,
    source: env.DEPLOY_PLAN_FRONTEND_SOURCE,
  },
};
process.stdout.write(`${JSON.stringify(plan)}\n`);
NODE
}

build_plan() {
    if [ -z "$BUILD_PLAN" ]; then
        BUILD_PLAN="$(print_build_plan)"
    fi
    printf '%s\n' "$BUILD_PLAN"
}

# Shared program for both provenance readings: `gate` validates a build receipt
# against this plan and this checkout, `inline` measures the artifacts this
# deploy just built (`prebuilt` does the same for `--no-build`). All three print
# a tab-delimited protocol on stdout:
#   refused<TAB><gate><TAB><detail>            (exit code = the gate's code)
#   ok | receipt-path | receipt-sha256 | source-revision
#   artifact<TAB><role><TAB><absolute path><TAB><sha256>
#   build-json<TAB><the `build` block for the deploy receipt>
build_provenance() { # gate|inline|prebuilt [receipt-path]
    DEPLOY_BUILD_MODE="$1" \
    DEPLOY_BUILD_PLAN="$(build_plan)" \
    DEPLOY_PROJECT="$PROJECT" \
    DEPLOY_FRONTEND_TOOL="$FRONTEND_DIGEST_TOOL" \
    DEPLOY_BUILD_RECEIPT="${2:-}" \
    DEPLOY_LOCAL_HEAD_AT_START="${LOCAL_BUILD_HEAD_AT_START:-}" \
        node - <<'NODE'
const childProcess = require("node:child_process");
const crypto = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");

// Every refusal is a named gate with its own exit status, so "nothing was
// published" says WHY, and a caller can branch on it.
const GATE_EXIT = {
  "build-receipt-missing": 20,
  "build-receipt-malformed": 21,
  "build-receipt-incomplete": 22,
  "build-stale-source": 23,
  "build-artifact-mismatch": 24,
  "build-not-locked": 25,
  "build-provider-mismatch": 26,
  "build-gate-unavailable": 27,
  // The frontend bundle: the role `f021ef08c` removed the guarantee for. Its
  // digests are the tool's, so a bundle that is absent, unparsable or different
  // from the audited one refuses under its own name instead of hiding inside a
  // binary artifact comparison.
  "frontend-bundle-missing": 28,
  "frontend-bundle-malformed": 29,
  "frontend-bundle-mismatch": 30,
  // The source MOVED under the build. `sourceRevision` vs HEAD cannot catch this
  // on its own: on 2026-12-13 a build started from be80504f6, e1c01141f landed
  // mid-compile, and the receipt was stamped with the landing — so the receipt
  // and HEAD agreed while the bytes came from the older tree. The receipt now
  // records both readings, and a pair that differs refuses by name.
  "build-source-moved": 32,
  // The bytes themselves. Every other gate above compares DOCUMENTS (a revision,
  // a sha256, a command line) and the 2026-12-13 audit produced a receipt that
  // agreed with itself while `target/release` held binaries from two tree states.
  // So the receipt now carries the measurement that ties bytes to tree — the
  // literals those commits introduce — and these two refusals are what happens
  // when it is absent (33: no receipt covers this sha) or false (34).
  "artifact-unreceipted": 33,
  "build-literals-unverified": 34,
};

const plan = JSON.parse(process.env.DEPLOY_BUILD_PLAN || "{}");
const project = String(process.env.DEPLOY_PROJECT || "");
const frontendTool = String(process.env.DEPLOY_FRONTEND_TOOL || "");
const mode = String(process.env.DEPLOY_BUILD_MODE || "gate");
const receiptArg = String(process.env.DEPLOY_BUILD_RECEIPT || "");
const short = (value) => String(value || "").slice(0, 12) || "unknown";
const text = (value) => (typeof value === "string" ? value : "");
const oneLine = (value) => String(value).replace(/[\t\r\n]+/g, " ");

function refuse(gate, detail) {
  process.stdout.write(`refused\t${gate}\t${oneLine(detail)}\n`);
  process.exit(GATE_EXIT[gate] || GATE_EXIT["build-gate-unavailable"]);
}

function incomplete(detail) {
  refuse("build-receipt-incomplete", detail);
}

function sha256File(file) {
  try {
    return crypto.createHash("sha256").update(fs.readFileSync(file)).digest("hex");
  } catch {
    return "";
  }
}

function sizeOf(file) {
  try {
    return fs.statSync(file).size;
  } catch {
    return 0;
  }
}

function resolveArtifact(relative) {
  return path.isAbsolute(relative) ? relative : path.join(project, relative);
}

function git(args) {
  try {
    return childProcess.execFileSync("git", ["-C", project, ...args], {
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    });
  } catch {
    return null;
  }
}

function head() {
  const out = git(["rev-parse", "HEAD"]);
  return out ? out.trim() : "";
}

// A `file` artifact is one byte sequence; a `tree` artifact (the frontend
// bundle) is measured by the ONE implementation of that question,
// scripts/frontend_bundle_digest.mjs, so the build receipt, this gate and the
// tests cannot disagree about what "the same bundle" means.
function measureTree(role, relative) {
  const tool = path.isAbsolute(frontendTool) ? frontendTool : path.join(project, frontendTool);
  const result = childProcess.spawnSync(process.execPath, [tool, "--project", project, "--path", relative], {
    encoding: "utf8",
  });
  const stderr = String(result.stderr || "").trim();
  if (result.error || result.status !== 0) {
    const named = /^(frontend-bundle-[a-z]+):\s*(.*)$/m.exec(stderr);
    if (named && GATE_EXIT[named[1]]) refuse(named[1], oneLine(named[2]));
    refuse(
      "build-gate-unavailable",
      `the frontend bundle measurement exited ${result.status === null ? "without a status" : result.status}: ${oneLine(stderr || result.error || "no reason given")}`,
    );
  }
  const lines = String(result.stdout || "").split("\n").filter((line) => line.trim() !== "");
  let bundle;
  try {
    bundle = JSON.parse(lines[lines.length - 1] || "{}");
  } catch (error) {
    refuse("build-gate-unavailable", `the frontend bundle measurement printed no usable JSON (${error.message})`);
  }
  if (!/^[0-9a-f]{64}$/.test(text(bundle.treeSha256)) || !/^[0-9a-f]{64}$/.test(text(bundle.manifestSha256))) {
    refuse("build-gate-unavailable", "the frontend bundle measurement returned no digests");
  }
  return {
    role,
    kind: "tree",
    path: relative,
    file: resolveArtifact(relative),
    sha256: text(bundle.treeSha256),
    size: Number(bundle.bytes) || 0,
    manifestSha256: text(bundle.manifestSha256),
    files: Number(bundle.files) || 0,
    entries: Number(bundle.entries) || 0,
    entryChunk: text(bundle.entryChunk),
    source: text((plan.frontend || {}).source),
  };
}

function measure(role, relative, kind) {
  if (kind === "tree") return measureTree(role, relative);
  const file = resolveArtifact(relative);
  const sha256 = sha256File(file);
  return { role, kind: "file", path: relative, file, sha256, size: sizeOf(file) };
}

// The artifact record a receipt keeps: a tree artifact also states WHAT was
// measured (manifest digest, file count) and WHERE the served bytes come from,
// so a reader never has to infer either from a single hex string.
function artifactRecord(artifact) {
  const record = { role: artifact.role, path: artifact.path, sha256: artifact.sha256, size: artifact.size };
  if (artifact.kind !== "tree") return record;
  return {
    ...record,
    kind: "tree",
    source: artifact.source || "",
    manifestSha256: artifact.manifestSha256,
    files: artifact.files,
    entries: artifact.entries,
    entryChunk: artifact.entryChunk,
  };
}

// The `frontend` block of a receipt: which bytes the release SERVES and where
// they come from. A tree artifact without a declared source would be a silent
// third option ("somehow"), so `scripts/deploy_receipt.sh` refuses one.
function frontendBlock(artifacts) {
  const bundle = artifacts.find((artifact) => artifact.role === "frontend" && artifact.kind === "tree");
  if (!bundle) return null;
  return {
    source: bundle.source || text((plan.frontend || {}).source),
    path: bundle.path,
    manifestPath: text((plan.frontend || {}).manifestPath),
    manifestSha256: bundle.manifestSha256,
    treeSha256: bundle.sha256,
    files: bundle.files,
    entries: bundle.entries,
    entryChunk: bundle.entryChunk,
  };
}

function emit(build, artifacts) {
  const frontend = frontendBlock(artifacts);
  const document = frontend ? { ...build, frontend } : build;
  process.stdout.write(`build-json\t${JSON.stringify(document)}\n`);
  for (const artifact of artifacts) {
    process.stdout.write(`artifact\t${artifact.role}\t${artifact.file}\t${artifact.sha256}\n`);
  }
}

if (mode === "inline" || mode === "prebuilt") {
  const provider = mode === "prebuilt" ? "prebuilt-on-disk" : "deploy-inline-cargo";
  const artifacts = plan.artifacts.map(({ role, path: relative, kind }) => {
    const measured = measure(role, relative, kind || "file");
    if (!measured.sha256) {
      refuse(
        "build-artifact-mismatch",
        mode === "prebuilt"
          ? `--no-build was given but this deploy has nothing to publish: '${relative}' is not on disk`
          : `this deploy just built '${relative}' and it is not on disk`,
      );
    }
    return measured;
  });
  const startHead = text(process.env.DEPLOY_LOCAL_HEAD_AT_START).trim().toLowerCase();
  const finishHead = head().trim().toLowerCase();
  const sourceMovedDuringBuild = Boolean(startHead) && Boolean(finishHead) && startHead !== finishHead;
  if (mode === "inline" && sourceMovedDuringBuild) {
    refuse(
      "build-source-moved",
      `HEAD moved during the inline compile (started at ${short(startHead)}, finished at ${short(finishHead)}); `
      + "refusing to stamp mixed-revision binaries as verified",
    );
  }
  emit({
    provider,
    command: plan.command,
    locked: plan.locked === true,
    offline: plan.offline === true,
    profile: plan.profile,
    // A compile-in-the-deploy names the tree it STARTED from (the shell above
    // read HEAD before cargo ran) and says whether that tree survived the build;
    // 'head()' here is the END reading, never the claim.
    sourceRevision: startHead || finishHead,
    headAtStart: startHead || finishHead,
    headAtFinish: finishHead,
    sourceMovedDuringBuild,
    reused: false,
    receipt: "",
    receiptSha256: "",
    artifacts: artifacts.map(artifactRecord),
  }, artifacts);
  process.exit(0);
}

// ── gate: is this receipt a truthful description of THESE bytes? ─────────────
const receiptPath = path.resolve(receiptArg);
let raw;
try {
  raw = fs.readFileSync(receiptPath);
} catch (error) {
  refuse("build-receipt-missing", `cannot read the build receipt '${receiptArg}' (${error.code || error.message})`);
}
let document;
try {
  document = JSON.parse(raw.toString("utf8"));
} catch (error) {
  refuse("build-receipt-malformed", `'${receiptArg}' is not JSON: ${error.message}`);
}
if (!document || typeof document !== "object" || Array.isArray(document)) {
  refuse("build-receipt-malformed", `'${receiptArg}' is not a JSON object`);
}
if (text(document.schema) !== "tofu.build-receipt/v1") {
  refuse(
    "build-receipt-malformed",
    `'${receiptArg}' has schema '${text(document.schema) || "missing"}', not 'tofu.build-receipt/v1'`,
  );
}

// 1. Completeness: every field the gate below reasons about must be present and
//    usable, so a truncated or hand-trimmed receipt is refused by name instead
//    of falling through a half-filled comparison.
for (const field of ["provider", "command", "profile", "sourceRevision"]) {
  if (!text(document[field]).trim()) incomplete(`the build receipt has no '${field}'`);
}
if (typeof document.locked !== "boolean") incomplete("the build receipt has no 'locked' boolean");
if (typeof document.offline !== "boolean") incomplete("the build receipt has no 'offline' boolean");
if (!Array.isArray(document.artifacts) || document.artifacts.length === 0) {
  incomplete("the build receipt has no 'artifacts' list");
}
if (!Array.isArray(document.generatedPaths)) incomplete("the build receipt has no 'generatedPaths' list");
for (const entry of document.artifacts) {
  if (!entry || typeof entry !== "object" || Array.isArray(entry)) {
    incomplete("the build receipt has an 'artifacts' entry that is not an object");
  }
  if (!text(entry.role).trim()) incomplete("an 'artifacts' entry in the build receipt has no 'role'");
  if (!text(entry.path).trim()) incomplete(`the '${entry.role}' artifact in the build receipt has no 'path'`);
  if (!/^[0-9a-f]{64}$/.test(text(entry.sha256).toLowerCase())) {
    incomplete(`the '${entry.role}' artifact in the build receipt has no sha256`);
  }
  if (text(entry.kind) === "tree") {
    if (!/^[0-9a-f]{64}$/.test(text(entry.manifestSha256).toLowerCase())) {
      incomplete(`the '${entry.role}' artifact in the build receipt is a tree but records no manifest sha256`);
    }
    if (!text(entry.source).trim()) {
      incomplete(`the '${entry.role}' artifact in the build receipt does not say where the served bytes come from ('source')`);
    }
  }
}
if (!/^[0-9a-f]{40}$/.test(text(document.sourceRevision).trim().toLowerCase())) {
  incomplete(
    "the build receipt does not record a full 40-hex source revision, so the source it was built from is unnameable",
  );
}
// `headAtStart`/`headAtFinish`/`sourceMovedDuringBuild` are what make "the tree did
// not move under this build" a measurement instead of an assumption. A receipt
// without them was written by the builder that stamped HEAD at write time — the
// builder this gate exists to distrust — so it is refused rather than trusted.
if (typeof document.sourceMovedDuringBuild !== "boolean") {
  incomplete(
    `the build receipt has no 'sourceMovedDuringBuild' (it was written by a scripts/build_release_binaries.sh that stamped HEAD when it wrote the receipt), so it cannot show the tree held still while it compiled; rebuild with ./scripts/build_release_binaries.sh`,
  );
}
for (const field of ["headAtStart", "headAtFinish"]) {
  if (!/^[0-9a-f]{40}$/.test(text(document[field]).trim().toLowerCase())) {
    incomplete(`the build receipt has no '${field}' revision, so the two ends of the build cannot be compared`);
  }
}
if (text(document.headAtStart).trim().toLowerCase() !== text(document.sourceRevision).trim().toLowerCase()) {
  incomplete(
    `the build receipt says it started at ${short(document.headAtStart)} but names ${short(document.sourceRevision)} as its source revision`,
  );
}

// 2. Provider: the receipt must describe the build THIS deploy would run. A
//    different provider, command line, profile or artifact set means the receipt
//    is evidence about some other build, not about the one being published.
if (text(document.provider) !== "cargo") {
  refuse("build-provider-mismatch", `the receipt says provider '${document.provider}', this deploy builds with 'cargo'`);
}
if (text(document.command).trim() !== plan.command) {
  refuse("build-provider-mismatch", `the receipt records the command '${document.command}' but this deploy builds with '${plan.command}'`);
}
if (text(document.profile).trim() !== plan.profile) {
  refuse("build-provider-mismatch", `the receipt records profile '${document.profile}' but this deploy publishes '${plan.profile}'`);
}
const declaredRoles = document.artifacts.map((entry) => text(entry.role)).sort().join(",");
const plannedRoles = plan.artifacts.map((entry) => entry.role).sort().join(",");
if (declaredRoles !== plannedRoles) {
  refuse("build-provider-mismatch", `the receipt describes artifacts [${declaredRoles}] but this deploy publishes [${plannedRoles}]`);
}
for (const planned of plan.artifacts) {
  const entry = document.artifacts.find((candidate) => text(candidate.role) === planned.role);
  if (text(entry.path).trim() !== planned.path) {
    refuse(
      "build-provider-mismatch",
      `the receipt puts '${planned.role}' at '${entry.path}' but this deploy builds it at '${planned.path}'`,
    );
  }
  // Measurement kind is part of the artifact's identity: a receipt that measured
  // `static/vite` as one file cannot be compared with a tree measurement.
  if (text(entry.kind || "file") !== text(planned.kind || "file")) {
    refuse(
      "build-provider-mismatch",
      `the receipt measures '${planned.role}' as a '${text(entry.kind || "file")}' but this deploy measures it as a '${text(planned.kind || "file")}'`,
    );
  }
}
const declaredGenerated = [...document.generatedPaths].map((value) => text(value)).sort().join(",");
const plannedGenerated = [...plan.generatedPaths].sort().join(",");
if (declaredGenerated !== plannedGenerated) {
  refuse(
    "build-provider-mismatch",
    `the receipt declares generated paths [${declaredGenerated}] but the deploy allows [${plannedGenerated}], so the source gate cannot be reasoned about`,
  );
}

// 3. The lock: bytes built without Cargo.lock are not the bytes this release
//    claims. This is a provenance gate, not a style preference.
if (document.locked !== true) {
  refuse(
    "build-not-locked",
    `the audited build did not run with --locked (receipt says locked=${JSON.stringify(document.locked)}), so these bytes do not correspond to Cargo.lock`,
  );
}
if (plan.locked !== true) {
  refuse("build-provider-mismatch", "this deploy's own build plan does not pass --locked, so no receipt could match it");
}

// 4. The source: the receipt names a revision, and this checkout must still BE
//    that revision, with no tracked edit a build could have picked up.
const recordedRevision = text(document.sourceRevision).trim().toLowerCase();
const liveRevision = head();
if (!liveRevision) {
  refuse("build-stale-source", `'git rev-parse HEAD' failed in ${project}, so the revision the receipt names cannot be compared`);
}
if (liveRevision !== recordedRevision) {
  refuse(
    "build-stale-source",
    `the receipt's source revision is ${recordedRevision} but this checkout is at ${liveRevision}`,
  );
}
const dirty = git([
  "status",
  "--porcelain",
  "--untracked-files=no",
  "--",
  ".",
  ...plan.generatedPaths.map((value) => `:(exclude)${value}`),
]);
if (dirty === null) {
  refuse("build-stale-source", `'git status' failed in ${project}, so a modified checkout cannot be ruled out`);
}
const dirtyLines = dirty.split("\n").map((line) => line.trim()).filter((line) => line !== "");
if (dirtyLines.length > 0) {
  refuse(
    "build-stale-source",
    `the checkout has tracked modifications outside the declared generated paths (${plan.generatedPaths.join(", ")}): ${dirtyLines.slice(0, 4).join(" | ")}`,
  );
}
// 4b. The source must not have MOVED under the build. Step 4 above proves the
//     checkout is the receipt's revision NOW; it cannot see the tree that was
//     checked out while cargo ran, because a landing during the build rewrites
//     HEAD and — under the old builder — the receipt's revision with it. That is
//     why the receipt carries both readings, and why a pair that differs is
//     refused instead of published: the bytes describe neither tree alone.
if (document.sourceMovedDuringBuild !== false) {
  refuse(
    "build-source-moved",
    `the tree moved while this build compiled: it started at ${short(document.headAtStart)} and ended at ${short(document.headAtFinish)}; `
    + `the bytes are the ${short(recordedRevision)} tree's, but that tree no longer owns this checkout — rebuild from the tree you mean to publish`,
  );
}

// 5. The artifacts: re-hash every one. The receipt is a claim; the disk is the
//    fact, and only the fact gets published.
const artifacts = plan.artifacts.map((planned) => {
  const entry = document.artifacts.find((candidate) => text(candidate.role) === planned.role);
  const recorded = text(entry.sha256).toLowerCase();
  // A tree artifact is measured by the bundle tool, which refuses by name when
  // the bundle is absent (28) or does not describe a servable bundle (29); those
  // refusals are the deploy's own words, not "artifact mismatch".
  const measured = measure(planned.role, planned.path, planned.kind || "file");
  if (!measured.sha256) {
    refuse("build-artifact-mismatch", `the receipt's '${planned.role}' artifact '${planned.path}' is not on disk`);
  }
  if (planned.kind === "tree") {
    // Compare the two halves separately so the refusal says WHICH one moved: a
    // changed manifest means the audited graph is not this graph, a changed tree
    // digest with the same manifest means a chunk's bytes are not the audited
    // chunk's bytes.
    const recordedManifest = text(entry.manifestSha256).toLowerCase();
    if (measured.manifestSha256 !== recordedManifest) {
      refuse(
        "frontend-bundle-mismatch",
        `the audited frontend manifest ${planned.path}/manifest.json hashes to ${short(recordedManifest)} but this checkout's is ${short(measured.manifestSha256)}; the audited bundle is not the bundle that would be served`,
      );
    }
    if (measured.sha256 !== recorded) {
      refuse(
        "frontend-bundle-mismatch",
        `the audited frontend bundle ${planned.path} digests to ${short(recorded)} but this checkout's is ${short(measured.sha256)} (same manifest, different asset bytes: ${measured.files} files measured); the audited bundle is not the bundle that would be served`,
      );
    }
    if (text(entry.source) !== text(measured.source)) {
      refuse(
        "frontend-bundle-mismatch",
        `the receipt says the served frontend comes from '${text(entry.source)}' but this deploy would serve it from '${measured.source}'`,
      );
    }
    return measured;
  }
  if (measured.sha256 !== recorded) {
    refuse(
      "build-artifact-mismatch",
      `the receipt's '${planned.role}' artifact '${planned.path}' hashes to ${short(measured.sha256)} but the receipt says ${short(recorded)}; the audited bytes are not these bytes`,
    );
  }
  return measured;
});

const receiptSha256 = crypto.createHash("sha256").update(raw).digest("hex");

// 6. THE BINDING. Every check above compares DOCUMENTS: a revision, a sha256, a
//    command line, a digest of a receipt. All of them can agree while the bytes
//    on disk are the compilation of a different tree — that is exactly what the
//    2026-12-13 audit found (`target/release/tofu-engine` on disk 555a43d7 while
//    the receipts named three other digests, and the binaries came from at least
//    two tree states). So the receipt must now carry the measurement that binds
//    bytes to tree, and this gate re-runs it against the bytes it is about to
//    publish:
//      * absent  → the receipt was written by a builder that did not measure it
//                  (or by an older one), so it proves nothing about these bytes:
//                  refuse by name, because publishing it repeats the audit;
//      * false   → the audited build already recorded a failure, name it;
//      * literals → every literal the named commits introduced must still be in
//                  the bytes. A stale or mixed binary cannot contain a literal
//                  from a commit that landed after its object code was compiled.
//                  The refusal names the literal and the file, so the operator
//                  can see WHAT is not this tree's.
const verification = (document.verification && typeof document.verification === "object" && !Array.isArray(document.verification))
  ? document.verification
  : null;
if (!verification) {
  refuse(
    "build-literals-unverified",
    `the build receipt carries no byte-binding measurement ('verification'), so nothing in it shows these bytes are the compilation of ${short(recordedRevision)}; rebuild with ./scripts/build_release_binaries.sh, which writes the measurement`,
  );
}
if (document.verified !== true) {
  const first = Array.isArray(verification.failures) ? verification.failures.find((entry) => entry && typeof entry === "object") : null;
  refuse(
    "build-literals-unverified",
    first
      ? `the audited build recorded verified=${JSON.stringify(document.verified)}: ${text(first.reason)} — ${text(first.detail)}`
      : `the audited build recorded verified=${JSON.stringify(document.verified)} without naming a failed check, so its bytes are unverified`,
  );
}
const recordedBinaries = Array.isArray(verification.binaries) ? verification.binaries : [];
let literalsChecked = 0;
for (const measured of artifacts) {
  if (text(measured.kind) === "tree") continue;
  const record = recordedBinaries.find((entry) => entry && text(entry.role) === text(measured.role));
  if (!record) {
    refuse(
      "build-literals-unverified",
      `the build receipt's verification says nothing about the '${measured.role}' binary, so ${measured.path} (sha256 ${short(measured.sha256)}) is not bound to ${short(recordedRevision)}`,
    );
  }
  const literals = Array.isArray(record.literals) ? record.literals : [];
  if (literals.length === 0) {
    // "Nothing to check" is a different answer from "checked and passed". It is
    // acceptable only when the checkout the receipt describes contains no
    // workspace sources at all (a fixture project): a receipt whose
    // `workspacePresent` is true must name literals for every binary, because
    // otherwise a mapping hole would read as a pass.
    if (text(record.literalStatus) === "not-applicable" && verification.workspacePresent === false) {
      continue;
    }
    refuse(
      "build-literals-unverified",
      `the build receipt records no distinctive literal for the '${measured.role}' binary (status '${text(record.literalStatus)}'), so ${short(measured.sha256)} is not bound to ${short(recordedRevision)}`,
    );
  }
  let bytes = null;
  try {
    bytes = fs.readFileSync(path.join(project, measured.path));
  } catch (error) {
    refuse(
      "build-artifact-mismatch",
      `cannot read ${measured.path} to re-run the receipt's literal check (${error.message}), so its bytes cannot be bound to a tree`,
    );
  }
  for (const entry of literals) {
    const literal = text(entry && entry.literal);
    if (!literal) continue;
    literalsChecked += 1;
    if (!bytes.includes(Buffer.from(literal, "utf8"))) {
      refuse(
        "build-literals-unverified",
        `"${literal}" is not in ${measured.path} (sha256 ${short(measured.sha256)}), but ${short(text(entry.revision))} introduced it in ${text(entry.file)}: these bytes are not the compilation of ${short(recordedRevision)}`,
      );
    }
  }
}

process.stdout.write("ok\n");
process.stdout.write(`receipt-path\t${receiptPath}\n`);
process.stdout.write(`receipt-sha256\t${receiptSha256}\n`);
process.stdout.write(`source-revision\t${recordedRevision}\n`);
emit({
  provider: "cargo",
  command: plan.command,
  locked: true,
  offline: document.offline === true,
  profile: plan.profile,
  sourceRevision: recordedRevision,
  // Carry the two ends of the audited build into the deploy receipt as well, so
  // the slot's own evidence can say "this build held one tree" without a reader
  // having to find the build receipt again — and so `deploy_receipt.sh` can
  // refuse a moved build block on its own (a hand-passed `--build` too).
  headAtStart: text(document.headAtStart).trim().toLowerCase(),
  headAtFinish: text(document.headAtFinish).trim().toLowerCase(),
  sourceMovedDuringBuild: document.sourceMovedDuringBuild,
  reused: true,
  receipt: receiptPath,
  receiptSha256,
  // The byte binding travels with the deploy receipt: whoever reads the slot later
  // can see how many literals tied these bytes to that tree, and that the check ran.
  verified: true,
  literalsChecked,
  verificationScope: text(recordedBinaries[0] && recordedBinaries[0].literalScope) || "own",
  artifacts: artifacts.map(artifactRecord),
}, artifacts);
process.exit(0);
NODE
}

# A refusal is the whole point, so it names the gate, the receipt, the reason and
# the exit code, and it says which differently-named command does the rebuild.
refuse_build() { # gate detail exit-code
    local gate="$1" detail="$2" code="$3"
    say "REFUSED (${gate}) — exit ${code}"
    if [ -n "${BUILD_REUSE_RECEIPT:-}" ]; then
        say "  build receipt: ${BUILD_REUSE_RECEIPT}"
    elif [ -n "${BUILD_ATTESTATION_RECEIPT:-}" ]; then
        say "  build receipt: ${BUILD_ATTESTATION_RECEIPT}"
    fi
    say "  reason: ${detail}"
    if [ -n "${BUILD_REUSE_RECEIPT:-}" ]; then
        say "  nothing was compiled and nothing was published: the audited bytes are not these bytes."
    else
        say "  nothing was published: these bytes are not proved to be the compilation of this tree."
    fi
    case "$gate" in
        frontend-*)
            say "  the audited build's frontend bundle is not the bundle this checkout would serve, and a deploy never"
            say "  substitutes one for the other. Reproduce that build (it re-measures the bundle it produces):"
            ;;
    esac
    say "  rebuild from this source with an explicit, differently-named command — this one never falls back on its own:"
    say "      ./scripts/deploy_local.sh --rebuild    # cargo build runs inside the deploy (provider 'deploy-inline-cargo')"
    say "      ./scripts/build_release_binaries.sh    # builds AND writes a receipt for --reuse-build"
    exit "$code"
}

reuse_build_gate() {
    local out="" rc=0 kind a b c4 gate="" detail=""
    phase build-reuse
    out="$(build_provenance gate "$BUILD_REUSE_RECEIPT")" || rc=$?
    if [ "$rc" -ne 0 ]; then
        while IFS=$'\t' read -r kind a b; do
            if [ "$kind" = "refused" ]; then
                gate="$a"
                detail="$b"
            fi
        done <<<"$out"
        if [ -z "$gate" ]; then
            refuse_build "build-gate-unavailable" \
                "the provenance gate exited $rc without naming a gate (output: ${out:-none})" 27
        fi
        refuse_build "$gate" "$detail" "$rc"
    fi
    while IFS=$'\t' read -r kind a b c4; do
        case "$kind" in
            receipt-path) BUILD_RECEIPT_PATH="$a" ;;
            receipt-sha256) BUILD_RECEIPT_SHA256="$a" ;;
            source-revision) BUILD_SOURCE_REVISION="$a" ;;
            build-json) BUILD_PROVENANCE_JSON="$a" ;;
            artifact)
                case "$a" in
                    server) SERVER_BIN="$b"; EXPECTED_SHA="$c4" ;;
                    engine) ENGINE_BIN="$b" ;;
                    sql-authority) SQL_BIN="$b" ;;
                    manager) MANAGER_BIN="$b" ;;
                esac
                ;;
        esac
    done <<<"$out"
    if [ -z "$BUILD_RECEIPT_PATH" ] || [ -z "${EXPECTED_SHA:-}" ] || [ -z "$BUILD_PROVENANCE_JSON" ]; then
        refuse_build "build-gate-unavailable" "the provenance gate verified the receipt but returned no usable artifact set" 27
    fi
    BUILD_REUSED=1
    say "REUSED (published the audited bytes, build skipped) — build receipt $(basename "$BUILD_RECEIPT_PATH")"
    say "  source revision ${BUILD_SOURCE_REVISION}, --locked, ${#BUILD_ARTIFACT_ROLES[@]} artifacts re-hashed (binaries + the frontend bundle, source '${BUILD_FRONTEND_SOURCE}'); server sha256 ${EXPECTED_SHA}"
}

# The other half of the same honesty: a deploy that DID compile says so in the
# receipt, and a deploy told to publish whatever is already on disk says that
# too (`--no-build`), instead of borrowing the shape of an audited one.
measure_local_artifacts() { # inline|prebuilt
    local mode="${1:-inline}" out="" rc=0 kind a b c4 gate="" detail=""
    out="$(build_provenance "$mode")" || rc=$?
    if [ "$rc" -ne 0 ]; then
        while IFS=$'\t' read -r kind a b; do
            if [ "$kind" = "refused" ]; then
                gate="$a"
                detail="$b"
            fi
        done <<<"$out"
        if [ -n "$gate" ] || [ "$mode" = "prebuilt" ]; then
            refuse_build "${gate:-build-gate-unavailable}" \
                "${detail:-the provenance measurement exited $rc without naming a gate}" "$rc"
        fi
        say "warning: could not measure the artifacts this deploy built (exit $rc); the receipt will not name build provenance"
        BUILD_PROVENANCE_JSON=""
    else
        while IFS=$'\t' read -r kind a b c4; do
            case "$kind" in
                build-json) BUILD_PROVENANCE_JSON="$a" ;;
            esac
        done <<<"$out"
    fi
    if [ "$mode" = "inline" ] && [ -n "${LOCAL_BUILD_HEAD_AT_START:-}" ]; then
        BUILD_SOURCE_REVISION="$LOCAL_BUILD_HEAD_AT_START"
    fi
    # Whatever else happened, the bytes about to be published must be bound to
    # this tree by a verified receipt — or this deploy refuses (33/34).
    attest_release_bytes "$mode"
}

# ── Are the bytes about to be published the compilation of THIS tree? ────────
# Everything above measures documents. This step publishes nothing until a
# VERIFIED receipt covers the sha256 of every binary in the tuple:
#
#   * the deploy's OWN compile  → the same builder that writes an audited receipt
#     runs in `--no-build` mode against the files it just wrote, pinned to the
#     revision read BEFORE cargo started, so it binds those bytes to that tree and
#     writes the receipt (exit 7 = the bytes are not that tree's);
#   * `--no-build` (publish whatever is on disk) → a verified receipt covering
#     these exact digests must already exist; if it does not, the deploy refuses
#     with the sha and the reason instead of publishing unaccountable bytes.
#
# The 2026-12-13 audit is why this is not advisory: `target/release/tofu-engine`
# held 555a43d7 while the receipts named three other digests, and the binaries on
# disk came from at least two tree states. A deploy that published "whatever was
# in target/release" was publishing a mixture no receipt described.
attest_release_bytes() { # inline|prebuilt
    local mode="${1:-prebuilt}" revision="" rc=0 out="" err="" gate="" detail="" receipt_path="" literals=0 coverage=""
    BUILD_ATTESTATION_RECEIPT=""
    BUILD_ATTESTATION_LITERALS=0
    phase build-attest
    if [ "$mode" = "inline" ]; then
        revision="${LOCAL_BUILD_HEAD_AT_START:-}"
        if ! printf '%s' "$revision" | grep -Eqx '[0-9a-f]{40}'; then
            refuse_build "build-stale-source" \
                "this deploy compiled but did not record the revision it started from ('$revision'), so nothing can bind the bytes it produced to a tree" \
                23
        fi
        err="$RUN_DIR/build-attest.log"
        out="$(bash "$PROJECT/scripts/build_release_binaries.sh" --no-build --quiet \
            --project "$PROJECT" --release-root "$PROJECT/data/releases" \
            --source-revision "$revision" 2>"$err")" || rc=$?
        receipt_path="$(printf '%s' "$out" | tail -1)"
        if [ "$rc" -ne 0 ]; then
            detail="$(grep -m1 'VERIFICATION FAILED' "$err" 2>/dev/null || true)"
            case "$rc" in
                7) gate="build-literals-unverified" ;;
                4) gate="build-artifact-mismatch" ;;
                *) gate="build-gate-unavailable" ;;
            esac
            [ -s "$err" ] && sed -n '1,6p' "$err" >&2
            refuse_build "$gate" \
                "${detail:-the byte-binding measurement of the compiled artifacts exited $rc}" \
                "$( [ "$gate" = "build-literals-unverified" ] && printf '34' || printf '%s' "$rc" )"
        fi
        say "Attested the compiled bytes against ${revision:0:12}: $(basename "${receipt_path:-no receipt}") records verified=true"
    else
        revision="$(git -C "$PROJECT" rev-parse HEAD 2>/dev/null || true)"
        say "PREBUILT (--no-build): looking for a verified receipt that covers the digests in target/release/ ..."
    fi
    # Coverage, for both modes: a verified receipt must describe every binary in
    # the tuple at exactly the digest that is on disk. `--write-receipt` is never
    # passed here — the publish gate may CONSULT a receipt, never mint one.
    rc=0
    coverage="$(node "$VERIFY_TOOL" coverage --project "$PROJECT" --plan-json "$(build_plan)" \
        --revision "$revision" --receipts "$PROJECT/data/releases" 2>"$RUN_DIR/build-coverage.log")" || rc=$?
    literals="$(printf '%s' "$coverage" | node -e '
let raw = "";
process.stdin.on("data", (chunk) => { raw += chunk; }).on("end", () => {
  try {
    const doc = JSON.parse(raw);
    process.stdout.write(String(doc.literalsChecked || 0));
  } catch { process.stdout.write("0"); }
});
' 2>/dev/null || printf '0')"
    if [ "$rc" -ne 0 ]; then
        detail="$(printf '%s' "$coverage" | node -e '
let raw = "";
process.stdin.on("data", (chunk) => { raw += chunk; }).on("end", () => {
  try {
    const doc = JSON.parse(raw);
    process.stdout.write(String(doc.detail || ""));
  } catch { process.stdout.write(""); }
});
' 2>/dev/null || true)"
        refuse_build "artifact-unreceipted" \
            "${detail:-no verified build receipt covers the binaries this deploy is about to publish; build them with ./scripts/build_release_binaries.sh or run a deploy that compiles}" \
            33
    fi
    BUILD_ATTESTATION_RECEIPT="$receipt_path"
    BUILD_ATTESTATION_LITERALS="${literals:-0}"
    # Carry it into the provenance block, which becomes the slot receipt's `build`
    # section: a reader can then see that these bytes were bound to that tree and
    # how many literals did the binding.
    if [ -n "$BUILD_PROVENANCE_JSON" ]; then
        BUILD_PROVENANCE_JSON="$(node -e '
const [doc, receipt, literals] = process.argv.slice(1);
try {
  const parsed = JSON.parse(doc);
  parsed.verified = true;
  parsed.literalsChecked = Number(literals) || 0;
  if (receipt) parsed.buildReceipt = receipt;
  process.stdout.write(JSON.stringify(parsed));
} catch {
  process.stdout.write(doc);
}
' "$BUILD_PROVENANCE_JSON" "$receipt_path" "${literals:-0}")"
    fi
    say "Byte binding verified: ${literals:-0} literal(s) from this tree's own commits are in the binaries, and a verified receipt covers $(basename "$SERVER_BIN") at digest ${EXPECTED_SHA:-?}."
}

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

# The restart is exactly the step that can remove the scratch root this deploy
# inherited: when `TMPDIR` came from the engine sandbox of the Worker that launched
# it, the restart shuts that engine down and its teardown removes the directory.
# That is what turned a successful publish into `live manifest none (HTTP 200)` on
# 2026-12-13, and a dead root also makes `smoke_server.sh` exit 78 (it proves its
# own root with `mktemp -d`). So every child after the restart gets a root that
# exists NOW, and the fallback is said out loud instead of surfacing as an
# application failure.
reprove_scratch_root() {
    local chosen="" dead=""
    chosen="$(choose_scratch_root)" || chosen=""
    if [ -z "$chosen" ]; then
        # Nothing usable remains; the child that needs scratch names the reason.
        return 0
    fi
    if [ "$chosen" = "${TMPDIR:-}" ]; then
        return 0
    fi
    if [ -n "${TMPDIR:-}" ]; then
        dead="; TMPDIR='${TMPDIR}' is not usable any more (the restart removed the sandbox that owned it?)"
    fi
    export TMPDIR="$chosen"
    say "Scratch root re-proved after the restart: $chosen${dead} — exported to every remaining child."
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
    ":(exclude)static/.vite-restore-*", ":(exclude)static/.vite-old-*",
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
  const tofuDbDigest = sha256(path.join(project, "target/release/tofu-db"));
  const runningRev = sup?.workerRuntime?.sourceRevision || sup?.lastRestart?.serverSourceRevision || "(unknown)";
  const mainBundle = viteManifest["frontend/src/main.ts"]?.file || "(missing)";
  const viteBuiltAt = (() => {
    try { return new Date(fs.statSync(path.join(project, "static/vite/manifest.json")).mtimeMs).toISOString(); }
    catch { return "(missing)"; }
  })();

  console.log("=== Tofu Local Deployment Status ===");
  console.log(`Git HEAD:           ${shortHead}${dirtySource ? " (uncommitted source edits)" : " (clean)"}`);
  console.log(`Server (${serverUrl}): ${health?.ok ? `UP (pid=${health.pid}, bootId=${(health.bootId || "").slice(0, 12)})` : `DOWN (${health._error || health._httpStatus})`}`);
  console.log(`Running revision:   ${String(runningRev).slice(0, 12)} ${runningRev === head ? "[MATCHES HEAD]" : "[DRIFTED — run make ship]"}`);
  console.log(`Running binary:     ${String(runningDigest).slice(0, 12)} (release current: ${String(releaseDigest).slice(0, 12)})`);
  console.log(`TofuDB binary:      ${tofuDbDigest ? tofuDbDigest.slice(0, 12) : "(missing)"} (target/release/tofu-db)`);
  console.log(`Manager (${supervisorUrl}): ${sup?.ok ? `UP (pid=${sup.managerPid}, observed=${sup.observed})` : `DOWN (${sup._error || sup._httpStatus})`}`);
  console.log(`Frontend bundle:    ${mainBundle} (built ${viteBuiltAt})${health?.frontend?.state ? ` [live: ${health.frontend.state}]` : ""}`);
  if (runningRev !== head || runningDigest !== releaseDigest) {
    console.log("\nAction: run `make ship` (minimal delta build + safe restart + live verify) or `make deploy`.");
  } else if (health?.frontend?.degraded) {
    console.log("\nAction: run `make deploy-frontend` (or `make ship`) to verify and attest the current frontend bundle.");
  } else {
    console.log("\nAll binaries match HEAD. For frontend-only edits, run `make deploy-frontend` or `make ship`.");
  }
})();
NODE
    if [ -x "$RECEIPT" ]; then
        local trust head_rev slot_rev
        head_rev="$(git -C "$PROJECT" rev-parse HEAD 2>/dev/null || true)"
        slot_rev="$(node -e 'try{const m=JSON.parse(require("fs").readFileSync(process.argv[1],"utf8"));process.stdout.write(String(m.sourceRevision||""));}catch{}' "$PROJECT/data/releases/current/manifest.json" 2>/dev/null || true)"
        if trust="$("$RECEIPT" show --release-root "$PROJECT/data/releases" 2>/dev/null)"; then
            printf 'Release trust:      %s\n' "$trust"
        else
            printf 'Release trust:      %s\n' "${trust:-unavailable (receipt writer failed)}"
            if [ -n "$head_rev" ] && [ -n "$slot_rev" ] && [ "$head_rev" != "$slot_rev" ]; then
                printf '\nNote: the previous release (%s) was left unverified, and HEAD has moved to %s.\n' "${slot_rev:0:12}" "${head_rev:0:12}"
                printf '      Run `make ship` to build the new revision, restart, and verify cleanly.\n'
            else
                printf '\nWarning: the current release is LIVE but has no completed deploy receipt\n'
                printf '         (a deploy was killed, or failed, between publishing and verification).\n'
                local rule="" rule_rc=0
                rule="$("$RECEIPT" retry --release-root "$PROJECT/data/releases" 2>/dev/null)" || rule_rc=$?
                case "$rule_rc" in
                    0) printf '         %s\n' "${rule:-re-running the deploy is safe: nothing it published is serving}" ;;
                    4) printf '         %s\n' "${rule:-run `make ship` (auto-reverifies in place without restarting) or `scripts/deploy_receipt.sh reverify`}" ;;
                    5) printf '         %s\n' "${rule:-the release is already verified: nothing to retry}" ;;
                    *) printf '         Run `make ship` (reverifies without restarting when binaries already match) or\n'
                       printf '         `scripts/deploy_receipt.sh reverify --release-dir <slot>`.\n' ;;
                esac
            fi
        fi
    else
        printf 'Release trust:      unknown (missing %s)\n' "$RECEIPT"
    fi
}

# THE ASSERTION `f021ef08c` LACKED. Stopping to track `static/vite/manifest.json`
# was right (pure build output), but it removed the only reason a fresh checkout
# had one, and nothing took over the job of saying so: a full deploy printed
# `(missing)` and exited 0, `--skip-frontend` never looked, and the release slot
# carried binaries only. So "there is a bundle to serve" is now measured at the
# moment it matters — after the bundle build, and on every skip path — by the one
# implementation that defines it, with the refusal named (28/29) and recorded in
# a named phase (`frontend-assert`) so an abort reads as that phase instead of a
# bare exit status.
assert_frontend_bundle() { # why-it-matters [check-freshness]
    local why="$1" check_freshness="${2:-}" err rc=0 out gate detail manifest_sha tree_sha
    local -a digest_args=(--project "$PROJECT" --path "$BUILD_FRONTEND_PATH")
    if [ "$check_freshness" = "check-freshness" ]; then
        if [ "$ALLOW_STALE_FRONTEND" -eq 1 ]; then
            say "WARNING: --allow-stale-frontend set; skipping frontend source-freshness check for ${BUILD_FRONTEND_PATH}."
        else
            digest_args+=(--check-freshness)
        fi
    fi
    phase frontend-assert
    err="$(mktemp "${TMPDIR:-/tmp}/tofu-frontend-assert.XXXXXX")" || err=""
    out="$(node "$FRONTEND_DIGEST_TOOL" "${digest_args[@]}" 2>"${err:-/dev/null}")" || rc=$?
    if [ "$rc" -ne 0 ]; then
        detail="$(head -n 1 "${err:-/dev/null}" 2>/dev/null || true)"
        case "$detail" in
            frontend-bundle-missing:*) gate="frontend-bundle-missing" ;;
            frontend-bundle-malformed:*) gate="frontend-bundle-malformed" ;;
            frontend-bundle-stale:*) gate="frontend-bundle-stale" ;;
            *)
                gate="build-gate-unavailable"
                rc=27
                detail="${detail:-the bundle measurement exited with no reason}"
                ;;
        esac
        [ -n "$err" ] && rm -f -- "$err" 2>/dev/null
        say "REFUSED (${gate}) in phase '${DEPLOY_PHASE}' — exit ${rc}"
        say "  bundle: ${BUILD_FRONTEND_PATH} (manifest ${BUILD_FRONTEND_MANIFEST})"
        say "  reason: ${detail}"
        say "  ${why}"
        if [ "$gate" = "frontend-bundle-stale" ]; then
            say "  rebuild it with './scripts/deploy_local.sh --frontend-only', re-run without --skip-frontend, or pass --allow-stale-frontend to explicitly override; nothing was published."
        else
            say "  build it with './scripts/deploy_local.sh --frontend-only', or re-run without --skip-frontend; nothing was published."
        fi
        die "the frontend bundle is not servable (${gate}): ${detail}" "$rc"
    fi
    [ -n "$err" ] && rm -f -- "$err" 2>/dev/null
    FRONTEND_BUNDLE_JSON="$out"
    manifest_sha="$(json_path "$out" manifestSha256)"
    tree_sha="$(json_path "$out" treeSha256)"
    EXPECTED_FRONTEND_MANIFEST_SHA="$manifest_sha"
    say "Frontend bundle asserted: ${BUILD_FRONTEND_PATH} manifest ${manifest_sha:0:12}, tree ${tree_sha:0:12}, $(json_path "$out" files) files (source '${BUILD_FRONTEND_SOURCE}')."
}

build_frontend() {
    say "Building frontend bundle (static/vite)..."
    guard frontend-build build_frontend_bundle
    say "Frontend bundle published."
    assert_frontend_bundle "the build command completed, so a bundle must exist now: a build that leaves no manifest is a deploy with nothing to serve."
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
        CARGO_INCREMENTAL=0 cargo "${BUILD_CARGO_ARGS[@]}"
        local pair src dst tmp
        for pair in "${BUILD_MULTICALL_LINKS[@]}"; do
            src="${pair%%:*}"
            dst="${pair#*:}"
            if [ ! "$src" -ef "$dst" ]; then
                tmp="${dst}.multicall-tmp.$$"
                ln -f "$src" "$tmp"
                mv -f "$tmp" "$dst"
            fi
        done
    )
}

if [ "$MODE" = "buildplan" ]; then
    print_build_plan
    exit 0
fi

if [ "$MODE" = "status" ]; then
    guard status show_status
    exit 0
fi

# The audited-build gate runs before anything is compiled, published or even
# staged: a refusal here must have no side effects to undo. Passing it fixes the
# artifact PATHS (published from the receipt, not from a conventional target/
# directory) and the server digest, so the bytes hashed are the bytes published.
if [ -n "$BUILD_REUSE_RECEIPT" ]; then
    reuse_build_gate
fi

# Prove a usable scratch root before the first child that needs scratch, and
# export it: `--status` above needs none and must not create a run directory.
prepare_run_environment

if [ "$MODE" = "frontend" ]; then
    build_frontend
    NEW_FRONTEND_JSON="$(node "$PROJECT/scripts/frontend_bundle_digest.mjs" --project "$PROJECT" --path static/vite)" \
        || die "frontend bundle measurement failed after build" 29
    NEW_MANIFEST_SHA="$(json_field "$NEW_FRONTEND_JSON" manifestSha256)"
    if curl -fsS -m 3 "$SERVER/api/health" >/dev/null 2>&1; then
        say "Verifying live server $SERVER serves refreshed frontend manifest ${NEW_MANIFEST_SHA:0:12}..."
        TOFU_SMOKE_FRONTEND_MANIFEST_SHA256="$NEW_MANIFEST_SHA" \
            guard smoke "$PROJECT/scripts/smoke_server.sh" "$SERVER" \
            || die "smoke verification failed after frontend refresh"
        CURRENT_SLOT="$(readlink -f "$PROJECT/data/releases/current" 2>/dev/null || true)"
        if [ -n "$CURRENT_SLOT" ] && [ -f "$CURRENT_SLOT/deploy-receipt.json" ] && [ -x "$RECEIPT" ]; then
            if DEPLOY_RECEIPT_FRONTEND="$NEW_FRONTEND_JSON" "$RECEIPT" frontend \
                --release-dir "$CURRENT_SLOT" \
                --live-frontend-manifest-sha "$NEW_MANIFEST_SHA" \
                --detail "zero-downtime frontend-only refresh (${NEW_MANIFEST_SHA:0:12}); smoke_server.sh passed" \
                >/dev/null; then
                fe_stage="$CURRENT_SLOT/.frontend.refresh.$$"
                fe_old="$CURRENT_SLOT/.frontend.old.$$"
                rm -rf "$fe_stage" "$fe_old"
                if cp -RP "$PROJECT/static/vite" "$fe_stage"; then
                    if [ -e "$CURRENT_SLOT/frontend" ]; then
                        mv "$CURRENT_SLOT/frontend" "$fe_old" 2>/dev/null || rm -rf "$CURRENT_SLOT/frontend"
                    fi
                    if mv "$fe_stage" "$CURRENT_SLOT/frontend"; then
                        rm -rf "$fe_old"
                    else
                        [ -e "$fe_old" ] && mv "$fe_old" "$CURRENT_SLOT/frontend" 2>/dev/null || true
                        rm -rf "$fe_stage"
                        say "warning: could not swap refreshed frontend snapshot into $CURRENT_SLOT/frontend"
                    fi
                else
                    rm -rf "$fe_stage"
                    say "warning: could not archive refreshed frontend snapshot into $CURRENT_SLOT/frontend"
                fi
                say "Updated release slot frontend attestation (${NEW_MANIFEST_SHA:0:12}); /api/health stays green."
            else
                say "warning: could not update frontend attestation in $CURRENT_SLOT/deploy-receipt.json"
            fi
        fi
    fi
    say "Done! Open browser tabs will detect the new bundle automatically (no server restart needed)."
    exit 0
fi

if [ "$REUSE_IMPLIED_SKIP" -eq 1 ]; then
    # Say it out loud: the operator typed the command the build script printed, and
    # the frontend is ASSERTED against the receipt rather than rebuilt, which is a
    # decision worth a line in the run log (a bundle rebuilt since the audit is
    # refused by name, not silently published).
    say "--reuse-build publishes the audited tuple, so the frontend is asserted against the receipt, not rebuilt (implied --skip-frontend)"
fi

if [ "$SKIP_FRONTEND" -eq 0 ] && [ "$BUILD_REUSED" -eq 0 ] && [ "$BUILD_NO_BUILD" -eq 0 ]; then
    # Frontend Vite composition/build and Rust cargo compilation write to
    # disjoint outputs; run both in parallel across available cores while
    # preserving phase attribution and post-build bundle assertions.
    say "Building frontend bundle (static/vite) and Rust runtime binaries concurrently..."
    if [ "$REBUILD_EXPLICIT" -eq 1 ]; then
        say "REBUILT FROM SOURCE (--rebuild): this deploy compiles, so the receipt records provider 'deploy-inline-cargo', not an audited build"
    fi
    # The deploy's OWN compile has the same hazard the build receipt just
    # stopped making: HEAD is read after cargo returns, so a landing during
    # the compile would stamp this provenance block with a tree its bytes
    # never came from. Read it first, again afterwards, and let the block
    # carry both.
    LOCAL_BUILD_HEAD_AT_START="$(git -C "$PROJECT" rev-parse HEAD 2>/dev/null || true)"
    fe_log="$RUN_DIR/frontend-build.log"
    rs_log="$RUN_DIR/rust-build.log"
    phase "frontend+rust-build"
    build_frontend_bundle >"$fe_log" 2>&1 &
    fe_pid=$!
    build_rust_runtime >"$rs_log" 2>&1 &
    rs_pid=$!
    fe_rc=0
    rs_rc=0
    wait "$fe_pid" || fe_rc=$?
    wait "$rs_pid" || rs_rc=$?
    [ -s "$fe_log" ] && cat "$fe_log"
    [ -s "$rs_log" ] && cat "$rs_log"
    if [ "$fe_rc" -ne 0 ]; then
        phase frontend-build
        die "phase 'frontend-build' exited ${fe_rc}" "$fe_rc"
    fi
    if [ "$rs_rc" -ne 0 ]; then
        phase rust-build
        die "phase 'rust-build' exited ${rs_rc}" "$rs_rc"
    fi
    say "Frontend bundle published."
    assert_frontend_bundle "the build command completed, so a bundle must exist now: a build that leaves no manifest is a deploy with nothing to serve."
    SERVER_BIN="$PROJECT/target/release/tofu-server"
    ENGINE_BIN="$PROJECT/target/release/tofu-engine"
    SQL_BIN="$PROJECT/target/release/tofu-sql-authority"
    MANAGER_BIN="$PROJECT/target/release/tofu-manager"
    measure_local_artifacts inline
    EXPECTED_SHA="$(sha256sum "$SERVER_BIN" | awk '{print $1}')"
else
    if [ "$SKIP_FRONTEND" -eq 0 ]; then
        build_frontend
    else
        # `--skip-frontend` is the path that made tonight's gap reachable: the deploy
        # never looked at `static/vite` at all, so a checkout whose bundle was never
        # built (or was built for another revision) published a server that would
        # serve a fallback shell. Skipping the BUILD does not skip the assertion or
        # the source-freshness check (unless --allow-stale-frontend is explicitly set).
        assert_frontend_bundle "no bundle is built under --skip-frontend, so this assertion is the only thing standing between the checkout and a stale or missing shell." check-freshness
    fi

    if [ "$BUILD_REUSED" -eq 1 ]; then
        # The audited artifacts are already on disk and re-hashed by the gate; the
        # paths came from the receipt, so this is the same object the audit measured.
        say "Skipping the cargo build: publishing the audited artifacts named by $(basename "$BUILD_RECEIPT_PATH")."
    else
        say "Building Rust runtime binaries incrementally into target/release/..."
        if [ "$REBUILD_EXPLICIT" -eq 1 ]; then
            say "REBUILT FROM SOURCE (--rebuild): this deploy compiles, so the receipt records provider 'deploy-inline-cargo', not an audited build"
        fi
        if [ "$BUILD_NO_BUILD" -eq 1 ]; then
            # `--no-build`: publish what is already in target/release/ and say in the
            # receipt that nothing proves those bytes — a weaker, but named, mode.
            say "PREBUILT (--no-build): publishing target/release/ as it is; no build receipt proves these bytes match this source."
            SERVER_BIN="$PROJECT/target/release/tofu-server"
            ENGINE_BIN="$PROJECT/target/release/tofu-engine"
            SQL_BIN="$PROJECT/target/release/tofu-sql-authority"
            MANAGER_BIN="$PROJECT/target/release/tofu-manager"
            measure_local_artifacts prebuilt
        else
            # Same hazard, same answer as the concurrent build above: read the tree
            # BEFORE cargo runs, so a landing mid-compile cannot be stamped as this
            # build's source.
            LOCAL_BUILD_HEAD_AT_START="$(git -C "$PROJECT" rev-parse HEAD 2>/dev/null || true)"
            guard rust-build build_rust_runtime

            SERVER_BIN="$PROJECT/target/release/tofu-server"
            ENGINE_BIN="$PROJECT/target/release/tofu-engine"
            SQL_BIN="$PROJECT/target/release/tofu-sql-authority"
            MANAGER_BIN="$PROJECT/target/release/tofu-manager"
            # Record what this deploy compiled, so a receipt can never be mistaken for
            # an audit of these bytes.
            measure_local_artifacts inline
        fi
        EXPECTED_SHA="$(sha256sum "$SERVER_BIN" | awk '{print $1}')"
    fi
fi

# The slot manifest names the tree the published bytes came from. Say it here
# instead of letting `release_server.sh` default to `git rev-parse HEAD` at
# publish time: the gate verified HEAD a moment ago, and another landing in
# between would stamp the manifest with a tree whose bytes are NOT in the slot —
# the same mislabelling the build receipt just stopped making, one step further
# down the chain (and the manager trusts this manifest to decide whether a
# release may be reused).
PUBLISH_PROVENANCE_ARGS=()
if [ -n "${BUILD_SOURCE_REVISION:-}" ]; then
    PUBLISH_PROVENANCE_ARGS=(--source-revision "$BUILD_SOURCE_REVISION")
fi
PREVIOUS_CURRENT_SLOT="$(readlink -f "$PROJECT/data/releases/current" 2>/dev/null || true)"
[ -d "$PREVIOUS_CURRENT_SLOT" ] || PREVIOUS_CURRENT_SLOT=""
PREVIOUS_MANAGER_SLOT="$(readlink -f "$PROJECT/data/releases/manager-current" 2>/dev/null || true)"
[ -d "$PREVIOUS_MANAGER_SLOT" ] || PREVIOUS_MANAGER_SLOT=""
say "Publishing unified release tuple (server=$EXPECTED_SHA)..."
guard publish "$PROJECT/scripts/release_server.sh" "$SERVER_BIN" \
    --engine "$ENGINE_BIN" \
    --sql-authority "$SQL_BIN" \
    --manager "$MANAGER_BIN" \
    ${PUBLISH_PROVENANCE_ARGS[@]+"${PUBLISH_PROVENANCE_ARGS[@]}"} \
    --no-restart
RELEASE_DIR="$(readlink -f "$PROJECT/data/releases/current" 2>/dev/null || true)"
say "Release $EXPECTED_SHA is published but NOT yet verified (receipt: ${RELEASE_DIR:-none})."

# Carry the provenance INTO the receipt, next to the publish digest it belongs
# to: a reader of data/releases/<sha>/deploy-receipt.json can then tell an
# audited build from a compile-in-the-deploy one, which is exactly what the
# 2026-12-12 receipt could not do. This runs after `published` and before the
# restart, so even an abort from here on records which bytes were published and
# where they came from.
if [ -n "$RELEASE_DIR" ] && [ -n "$BUILD_PROVENANCE_JSON" ] && [ -x "$RECEIPT" ]; then
    phase receipt-build
    provenance_rc=0
    DEPLOY_RECEIPT_BUILD="$BUILD_PROVENANCE_JSON" "$RECEIPT" provenance --release-dir "$RELEASE_DIR" \
        >/dev/null 2>&1 || provenance_rc=$?
    if [ "$provenance_rc" -ne 0 ]; then
        if [ "$BUILD_REUSED" -eq 1 ]; then
            die "could not record the audited build provenance in the receipt for $RELEASE_DIR (deploy_receipt.sh provenance exited $provenance_rc); the publication stays unverified"
        fi
        say "warning: could not record the build provenance in the receipt for $RELEASE_DIR (exit $provenance_rc)"
    elif [ "$BUILD_REUSED" -eq 1 ]; then
        say "Receipt for $RELEASE_DIR now names the audited build $(basename "$BUILD_RECEIPT_PATH") (receipt sha256 ${BUILD_RECEIPT_SHA256:0:12})."
    else
        say "Receipt for $RELEASE_DIR now records provider '$(json_field "$BUILD_PROVENANCE_JSON" provider)' (no audited build receipt)."
    fi
fi

# The frontend half of the same claim. The provenance block carries the measured
# bundle (`frontend.source=checkout`, the manifest and tree digests), so the slot
# receipt answers "which bundle did this release serve?" without anyone having to
# inspect the checkout afterwards. The live check below then proves the server is
# actually serving it.
RECORDED_FRONTEND_MANIFEST_SHA="$(json_path "$BUILD_PROVENANCE_JSON" frontend.manifestSha256)"
if [ -n "$RECORDED_FRONTEND_MANIFEST_SHA" ]; then
    EXPECTED_FRONTEND_MANIFEST_SHA="$RECORDED_FRONTEND_MANIFEST_SHA"
fi
if [ -n "$EXPECTED_FRONTEND_MANIFEST_SHA" ]; then
    say "Published frontend bundle: ${BUILD_FRONTEND_PATH} manifest ${EXPECTED_FRONTEND_MANIFEST_SHA:0:12} (source '${BUILD_FRONTEND_SOURCE}')."
fi

# Publication is not activation. `manager-current` is a symlink; the process
# that reads receipts, projects `releaseVerification`/`workerRuntime` and warns
# is whatever image the supervisor execs. `scripts/manager_activation.sh`
# proves it by executable identity (/proc/<pid>/exe, or the manager's own
# /health `binarySha256`) and re-execs or bounces the supervisor until it is —
# never by argv[0], which `/reload` freezes on the slot the process was
# originally launched from (packages/tofu-manager/src/main.rs passes
# `arg0(&server.executable)` to the re-exec).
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
RESTART_ALREADY_SERVING=0
if [ "$CURRENT_LIVE_SHA" = "$EXPECTED_SHA" ]; then
    say "tofu-server is already serving published release $EXPECTED_SHA (skipping redundant restart)."
    RESTART_ALREADY_SERVING=1
else
    say "Restarting tofu-server onto published release $EXPECTED_SHA..."
    # The restart gate is its own script so its answer classification can be
    # exercised against a stub `curl` without a live supervisor
    # (`packages/tofu-manager/tests/deploy_restart_gate.rs`). It exits nonzero
    # only when the supervisor's answer says the restart did not happen.
    RESTART_GATE="$PROJECT/scripts/supervisor_restart.sh"
    [ -x "$RESTART_GATE" ] || die "restart gate $RESTART_GATE is missing or not executable"
    # The status the supervisor ANSWERED is evidence the receipt must keep: without
    # it a reader cannot tell "the restart was accepted" from "nobody answered".
    RESTART_STATUS_FILE=""
    if [ -n "$RUN_DIR" ]; then
        RESTART_STATUS_FILE="$RUN_DIR/restart-status"
        : >"$RESTART_STATUS_FILE" 2>/dev/null || RESTART_STATUS_FILE=""
    fi
    if [ -n "$RESTART_STATUS_FILE" ]; then
        guard restart "$RESTART_GATE" --supervisor "$SUPERVISOR" --server "$SERVER" \
            --expected-sha "$EXPECTED_SHA" --project "$PROJECT" \
            --status-file "$RESTART_STATUS_FILE" \
            || die "Supervisor /restart was not accepted for $EXPECTED_SHA (see the restart diagnostics above)"
        RESTART_HTTP_STATUS="$(tr -d '[:space:]' <"$RESTART_STATUS_FILE" 2>/dev/null || true)"
    else
        guard restart "$RESTART_GATE" --supervisor "$SUPERVISOR" --server "$SERVER" \
            --expected-sha "$EXPECTED_SHA" --project "$PROJECT" \
            || die "Supervisor /restart was not accepted for $EXPECTED_SHA (see the restart diagnostics above)"
    fi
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
# MEASURED, so an abort after this point can never be recorded as `failed`
# (nothing shipped): these bytes are what the live server reports running.
PUBLISHED_LIVE=1

# The restart may have removed the scratch root this deploy inherited (it is the
# engine sandbox's directory, and the restart shuts that engine down). That root is
# bash's heredoc temp dir too, so the receipt writes below — and every child after
# them — need a root that exists NOW.
reprove_scratch_root

# Record the restart in the receipt BEFORE the gates that can fail. From here on a
# reader of the receipt knows the worker was pointed at these bytes — including a
# reader that arrives after the deploy died in the next gate, which is exactly the
# 2026-12-13 shape (published, restarted, then one second later `failed` with
# `smoke.ran=false`, indistinguishable from a deploy that shipped nothing).
if [ -n "$RELEASE_DIR" ] && [ -x "$RECEIPT" ]; then
    RECEIPT_RESTART_RC=0
    RECEIPT_RESTART_ERR=""
    if [ "$RESTART_ALREADY_SERVING" -eq 1 ]; then
        RECEIPT_RESTART_ERR="$("$RECEIPT" restarted --release-dir "$RELEASE_DIR" --already-serving \
            --live-digest "$EXPECTED_SHA" \
            --detail "the live worker already served $EXPECTED_SHA, so no restart was requested" \
            2>&1 >/dev/null)" || RECEIPT_RESTART_RC=$?
    else
        RECEIPT_RESTART_ERR="$("$RECEIPT" restarted --release-dir "$RELEASE_DIR" \
            --http-status "$RESTART_HTTP_STATUS" \
            --live-digest "$EXPECTED_SHA" \
            --detail "the supervisor accepted the restart${RESTART_HTTP_STATUS:+ (HTTP $RESTART_HTTP_STATUS)} and /api/health reported $EXPECTED_SHA" \
            2>&1 >/dev/null)" || RECEIPT_RESTART_RC=$?
    fi
    if [ "$RECEIPT_RESTART_RC" -ne 0 ]; then
        say "warning: could not record the restart in the deploy receipt (deploy_receipt.sh restarted exited $RECEIPT_RESTART_RC: $(printf '%s' "$RECEIPT_RESTART_ERR" | tail -n 1))"
    else
        say "Deploy receipt records the restart: $EXPECTED_SHA is live but NOT yet verified."
    fi
fi

# ── The live bundle, measured WITHOUT a scratch sink ───────────────────────
# This gate used to hash a `mktemp` file under `$TMPDIR`. On 2026-12-13 that sink
# was gone — the file was never written — and the deploy reported `live manifest
# none (HTTP 200)`, a measurement it had not taken, as `frontend-bundle-mismatch`
# one second after a restart that had really happened. The body is hashed from the
# pipe now: there is nothing to create and nothing that a teardown can remove, and
# "could not measure" (exit 31) is a different outcome from "measured a mismatch"
# (exit 30). `-w` prints last, so the answer is the last three bytes of the output
# whatever the body contained (and `000` when no request was made at all).
live_manifest_measure() { # -> "<http-code>\t<sha256|none>\t<curl-exit>\t<bytes>"
    local request="$SERVER/static/vite/manifest.json"
    local payload="" body="" code="" rc=0
    payload="$(curl -sS -m 10 -w '%{http_code}' "$request" 2>/dev/null)" || rc=$?
    code="${payload: -3}"
    body="${payload%???}"
    case "$code" in
        [0-9][0-9][0-9]) : ;;
        *) code="000" ;;
    esac
    if [ -z "$body" ]; then
        printf '%s\tnone\t%s\t0' "$code" "$rc"
        return 0
    fi
    printf '%s\t%s\t%s\t%s' "$code" "$(printf '%s' "$body" | sha256sum | awk '{print $1}')" "$rc" "${#body}"
    return 0
}

if [ -n "$EXPECTED_FRONTEND_MANIFEST_SHA" ]; then
    phase frontend-serve
    LIVE_FRONTEND_CODE=""
    LIVE_FRONTEND_SHA=""
    LIVE_FRONTEND_RC=0
    LIVE_FRONTEND_BYTES=0
    LIVE_FRONTEND_ATTEMPT=0
    # A server that has just come up can answer one request with an empty body;
    # six tries cost six seconds and keep a hiccup from being called a mismatch.
    while [ "$LIVE_FRONTEND_ATTEMPT" -lt 6 ]; do
        LIVE_FRONTEND_ATTEMPT=$((LIVE_FRONTEND_ATTEMPT + 1))
        IFS=$'\t' read -r LIVE_FRONTEND_CODE LIVE_FRONTEND_SHA LIVE_FRONTEND_RC LIVE_FRONTEND_BYTES \
            <<<"$(live_manifest_measure)"
        if [ "$LIVE_FRONTEND_SHA" = "$EXPECTED_FRONTEND_MANIFEST_SHA" ]; then
            break
        fi
        if [ "$LIVE_FRONTEND_ATTEMPT" -lt 6 ]; then
            sleep 1
        fi
    done
    if [ "$LIVE_FRONTEND_SHA" != "$EXPECTED_FRONTEND_MANIFEST_SHA" ] && [ "$LIVE_FRONTEND_SHA" != "none" ]; then
        say "REFUSED (frontend-bundle-mismatch) in phase '${DEPLOY_PHASE}' — exit 30"
        say "  published manifest: ${EXPECTED_FRONTEND_MANIFEST_SHA} (${BUILD_FRONTEND_MANIFEST})"
        say "  live manifest:      ${LIVE_FRONTEND_SHA:-none} (HTTP $LIVE_FRONTEND_CODE from $SERVER/static/vite/manifest.json)"
        say "  the slot carries binaries only; the served static root is the server's own resolution"
        say "  (packages/tofu-server/src/config.rs: TOFU_FRONT_STATIC -> project_root/static -> project_root/current/static)."
        say "  So this is either another project_root/TOFU_FRONT_STATIC than this checkout, or a bundle rebuilt"
        say "  under the running server. Nothing is verified while the live bytes are not the measured bytes."
        die "the live server is not serving the published frontend bundle (frontend-bundle-mismatch): live manifest ${LIVE_FRONTEND_SHA:-none} (HTTP $LIVE_FRONTEND_CODE) != published ${EXPECTED_FRONTEND_MANIFEST_SHA}" 30
    fi
    if [ "$LIVE_FRONTEND_SHA" != "$EXPECTED_FRONTEND_MANIFEST_SHA" ]; then
        # No body was ever read: say that, and say exactly what was run, instead of
        # reporting a mismatch the deploy never measured.
        say "REFUSED (frontend-unmeasured) in phase '${DEPLOY_PHASE}' — exit 31"
        say "  command: curl -sS -m 10 -w '%{http_code}' $SERVER/static/vite/manifest.json"
        say "  outcome: HTTP '${LIVE_FRONTEND_CODE}' curl exit ${LIVE_FRONTEND_RC}, ${LIVE_FRONTEND_BYTES} body bytes after ${LIVE_FRONTEND_ATTEMPT} attempts"
        say "  published manifest: ${EXPECTED_FRONTEND_MANIFEST_SHA} (${BUILD_FRONTEND_MANIFEST})"
        say "  This is NOT a bundle mismatch: nothing was measured. It is the live-bundle question the deploy"
        say "  could not answer, so the release stays published-and-restarted but unverified (see `deploy_receipt.sh show`)."
        die "the live frontend bundle could not be measured (frontend-unmeasured): HTTP '${LIVE_FRONTEND_CODE}' curl exit ${LIVE_FRONTEND_RC} with ${LIVE_FRONTEND_BYTES} body bytes from $SERVER/static/vite/manifest.json after ${LIVE_FRONTEND_ATTEMPT} attempts" 31
    fi
    say "Live frontend bundle matches the published one: manifest ${LIVE_FRONTEND_SHA:0:12} (HTTP 200)."
    # The smoke gate re-checks the same digest from inside the gate, so a bundle
    # swapped between this check and the gate still fails.
    export TOFU_SMOKE_FRONTEND_MANIFEST_SHA256="$EXPECTED_FRONTEND_MANIFEST_SHA"
fi

say "Running smoke verification against $SERVER..."
# The smoke gate is the child that killed the 2026-12-12 deploy without
# `die()`: it is guarded so its exit status and stderr tail reach the receipt
# either way. 78 is the gate's own "I could not run at all" (unusable TMPDIR,
# `scripts/smoke_server.sh`), which is reported as such instead of as a failed
# application check.
SMOKE_RC=0
guard smoke "$PROJECT/scripts/smoke_server.sh" "$SERVER" || SMOKE_RC=$?
# Record the VERDICT, whether it passed or failed, and before `die` decides what the
# release is: `smoke.ran=false` must only ever mean "the gate was never reached". A
# gate that ran and said no is `ran=true ok=false`, which is a different sentence
# in `deploy_receipt.sh show` and a different conclusion for a reader.
if [ -n "$RELEASE_DIR" ] && [ -x "$RECEIPT" ]; then
    SMOKE_RECORD_ARGS=(--exit "$SMOKE_RC")
    if [ "$SMOKE_RC" -eq 0 ]; then
        SMOKE_RECORD_ARGS+=(--ok)
        SMOKE_RECORD_DETAIL="scripts/smoke_server.sh passed against $SERVER"
    else
        SMOKE_RECORD_ARGS+=(--failed)
        SMOKE_RECORD_DETAIL="scripts/smoke_server.sh exited $SMOKE_RC against $SERVER"
        SMOKE_RECORD_TAIL="$(child_stderr_tail || true)"
        if [ -n "$SMOKE_RECORD_TAIL" ]; then
            SMOKE_RECORD_DETAIL="$SMOKE_RECORD_DETAIL: $SMOKE_RECORD_TAIL"
        fi
    fi
    RECEIPT_SMOKE_RC=0
    "$RECEIPT" smoke --release-dir "$RELEASE_DIR" "${SMOKE_RECORD_ARGS[@]}" \
        --detail "$SMOKE_RECORD_DETAIL" >/dev/null 2>&1 || RECEIPT_SMOKE_RC=$?
    if [ "$RECEIPT_SMOKE_RC" -ne 0 ]; then
        say "warning: could not record the smoke verdict in the deploy receipt (deploy_receipt.sh smoke exited $RECEIPT_SMOKE_RC)"
    fi
fi
if [ "$SMOKE_RC" -eq 78 ]; then
    die "the smoke gate could not run: scripts/smoke_server.sh reported an unusable TMPDIR (exit 78, TMPDIR='${TMPDIR:-}')"
fi
if [ "$SMOKE_RC" -ne 0 ]; then
    die "the smoke gate failed for $SERVER: scripts/smoke_server.sh exited $SMOKE_RC"
fi

if [ "$PRUNE_RELEASES" -eq 1 ]; then
    guard prune node - "$PROJECT/data/releases" "$PROJECT/target/release" <<'NODE'
const fs = require("node:fs");
const path = require("node:path");
const [root, releaseDir] = process.argv.slice(2);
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
try {
  const liveExes = new Set();
  if (fs.existsSync("/proc")) {
    for (const ent of fs.readdirSync("/proc")) {
      if (!/^\d+$/.test(ent)) continue;
      try { liveExes.add(fs.realpathSync(fs.readlinkSync(`/proc/${ent}/exe`))); } catch {}
    }
  }
  for (const d of fs.readdirSync(releaseDir, { withFileTypes: true })) {
    if (!d.isFile() || !d.name.includes(".bak-")) continue;
    const full = path.join(releaseDir, d.name);
    let real = full;
    try { real = fs.realpathSync(full); } catch {}
    if (!liveExes.has(real)) {
      try { fs.unlinkSync(full); } catch {}
    }
  }
} catch {}
NODE
fi

if [ -n "$RELEASE_DIR" ] && [ -x "$RECEIPT" ]; then
    [ "$MANAGER_ACTIVE" -eq 1 ] || die "the published manager $(json_field "$ACTIVATION_JSON" publishedSha256) is not the executing manager (activation '$ACTIVATION_STATE', evidence '$(json_field "$ACTIVATION_JSON" evidence)', running '$(json_field "$ACTIVATION_JSON" runningSha256)'): $(json_field "$ACTIVATION_JSON" detail); the release stays unverified"
    phase receipt-confirm
    CONFIRM_ARGS=(--release-dir "$RELEASE_DIR" --live-digest "$EXPECTED_SHA")
    if [ -n "$EXPECTED_FRONTEND_MANIFEST_SHA" ]; then
        CONFIRM_ARGS+=(--live-frontend-manifest-sha "$EXPECTED_FRONTEND_MANIFEST_SHA")
    fi
    "$RECEIPT" confirm "${CONFIRM_ARGS[@]}" \
        --detail "smoke_server.sh passed; /api/health digest matched $EXPECTED_SHA; /static/vite/manifest.json matched ${EXPECTED_FRONTEND_MANIFEST_SHA:0:12}" >/dev/null \
        || die "could not confirm the deploy receipt for $RELEASE_DIR (the release stays unverified)"
    say "Deploy receipt confirmed: $EXPECTED_SHA is verified."
fi

guard status show_status
say "Deploy complete and verified!"
