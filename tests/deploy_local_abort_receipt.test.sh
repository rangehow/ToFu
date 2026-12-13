#!/usr/bin/env bash
# An aborted deploy must not leave a receipt reading as in-flight.
#
# The 2026-12-12 deploy of `9ee38d009` published and restarted correctly and yet
# its receipt was stranded at `restarting` with `finishedAt=none`, so
# `deploy_receipt.sh show` printed `LIVE BUT UNVERIFIED (state-restarting)` — the
# same bytes a deploy that is still running leaves behind. Two defects produced
# that, and this file drives the real scripts against stubbed publish / restart /
# smoke steps to prove both are closed:
#
#   1. `scripts/deploy_local.sh` had no trap at all, so a child dying under
#      `set -euo pipefail` (there: `scripts/smoke_server.sh` on `mktemp`) aborted
#      the script with nothing written. An exit finalizer now records `failed`,
#      naming the phase, the exit status and the child's stderr tail — without
#      demoting a `verified` receipt and without writing twice.
#   2. The deploy inherited a dead `TMPDIR` from the Worker that launched it, so
#      every child that needed scratch died. The scratch root is now measured and
#      exported, and `smoke_server.sh` refuses honestly (exit 78, naming TMPDIR)
#      when it still cannot create its own.
#
# Case 2 additionally runs the SAME fixture twice: once with a non-existent
# TMPDIR (must succeed on the deploy-owned fallback) and once with a healthy one.
# Case 3 proves a verified run is not retro-marked failed by the finalizer.
#
# Run it with one command (no cargo, no npm, no server, nothing restarted):
#
#   bash tests/deploy_local_abort_receipt.test.sh
#
# To prove the cases are red against the pre-change scripts:
#
#   git show 9ee38d009:scripts/deploy_local.sh   > /tmp/deploy_local.base.sh
#   git show 9ee38d009:scripts/smoke_server.sh   > /tmp/smoke_server.base.sh
#   DEPLOY_LOCAL_OVERRIDE=/tmp/deploy_local.base.sh \
#   SMOKE_SERVER_OVERRIDE=/tmp/smoke_server.base.sh \
#       bash tests/deploy_local_abort_receipt.test.sh
set -uo pipefail

REPO_SCRIPTS="$(cd "$(dirname "$0")/.." && pwd -P)/scripts"
DEPLOY_LOCAL_SRC="${DEPLOY_LOCAL_OVERRIDE:-$REPO_SCRIPTS/deploy_local.sh}"
SMOKE_SERVER_SRC="${SMOKE_SERVER_OVERRIDE:-$REPO_SCRIPTS/smoke_server.sh}"
REVISION="a1b2c3d4e"

PASSED=0
FAILED=0
ROOT="$(mktemp -d "${TMPDIR:-/tmp}/tofu-deploy-abort.XXXXXX")"
KEEP="${KEEP:-0}"

cleanup() {
    if [ "$FAILED" -eq 0 ] && [ "$KEEP" != "1" ]; then
        rm -rf -- "$ROOT"
    else
        printf 'fixtures kept: %s\n' "$ROOT"
    fi
}
trap cleanup EXIT

ok() {
    PASSED=$((PASSED + 1))
    printf '[PASS] %s\n' "$*"
}

bad() {
    FAILED=$((FAILED + 1))
    printf '[FAIL] %s\n' "$*"
}

assert_contains() { # haystack needle label
    case "$1" in
        *"$2"*) ok "$3" ;;
        *) bad "$3 — '$(printf '%s' "$1" | tr '\n' ' ')' does not contain '$2'" ;;
    esac
}

assert_absent() { # haystack needle label
    case "$1" in
        *"$2"*) bad "$3 — '$(printf '%s' "$1" | tr '\n' ' ')' unexpectedly contains '$2'" ;;
        *) ok "$3" ;;
    esac
}

assert_equals() { # actual expected label
    if [ "$1" = "$2" ]; then
        ok "$3"
    else
        bad "$3 — expected '$2', got '$1'"
    fi
}

assert_nonzero() { # status label
    if [ "$1" -ne 0 ]; then
        ok "$2"
    else
        bad "$2 — expected a non-zero exit status, got 0"
    fi
}

assert_zero() { # status label
    if [ "$1" -eq 0 ]; then
        ok "$2"
    else
        bad "$2 — expected exit 0, got $1"
    fi
}

# ── the receipt as it is written on disk ────────────────────────────────────
receipt_field() { # slot dotted.path
    node -e '
const fs = require("node:fs");
let doc = {};
try { doc = JSON.parse(fs.readFileSync(process.argv[1], "utf8")); } catch {}
let value = doc;
for (const key of process.argv[2].split(".")) {
  if (value === null || value === undefined) break;
  value = /^[0-9]+$/.test(key) ? value[Number(key)] : value[key];
}
process.stdout.write(value === undefined || value === null ? "" : String(value));
' "$1/deploy-receipt.json" "$2" 2>/dev/null
}

history_last_field() { # slot field
    node -e '
const fs = require("node:fs");
let doc = {};
try { doc = JSON.parse(fs.readFileSync(process.argv[1], "utf8")); } catch {}
const history = Array.isArray(doc.history) ? doc.history : [];
const entry = history.length ? history[history.length - 1] : {};
const value = entry[process.argv[2]];
process.stdout.write(value === undefined || value === null ? "" : String(value));
' "$1/deploy-receipt.json" "$2" 2>/dev/null
}

history_states() { # slot -> "started restarting failed" (oldest first)
    node -e '
const fs = require("node:fs");
let doc = {};
try { doc = JSON.parse(fs.readFileSync(process.argv[1], "utf8")); } catch {}
const history = Array.isArray(doc.history) ? doc.history : [];
process.stdout.write(history.map((entry) => String(entry && entry.state)).join(" "));
' "$1/deploy-receipt.json" 2>/dev/null
}

last_history_detail() { # slot -> the last history entry's detail
    history_last_field "$1" detail
}

# ── the fixture: a throwaway project whose deploy steps are stubs ───────────
# Nothing here can reach the real project: PROJECT is derived by the script from
# its own path (`$dir/project`), the ports are 1/2 so no live server is asked
# anything, and cargo/curl resolve to stubs on PATH.
new_fixture() {
    local dir
    dir="$(mktemp -d "$ROOT/case.XXXXXX")"
    mkdir -p "$dir/bin" "$dir/project/scripts" "$dir/project/data/releases" \
        "$dir/project/target/release"
    cp "$DEPLOY_LOCAL_SRC" "$dir/project/scripts/deploy_local.sh"
    cp "$REPO_SCRIPTS/deploy_receipt.sh" "$dir/project/scripts/deploy_receipt.sh"
    cp "$REPO_SCRIPTS/frontend_bundle_digest.mjs" "$dir/project/scripts/frontend_bundle_digest.mjs"

    # cargo: the deploy only needs the published binaries to exist and to hash.
    cat > "$dir/bin/cargo" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
mkdir -p target/release
for name in tofu-server tofu-engine tofu-sql-authority tofu-manager; do
    printf '#!/bin/sh\n# %s built by the test stub\n' "$name" > "target/release/$name"
    chmod +x "target/release/$name"
done
STUB

    # curl: `/api/health` reports the digest of the binary this fixture built, so
    # the live-digest gate matches without a live server (the deploy then skips
    # the redundant restart).
    cat > "$dir/bin/curl" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
url="${!#}"
# `curl -o FILE -w '%{http_code}'`: the frontend gate writes the body to a file
# and reads the status from stdout, so the stub honours both.
out=""; fmt=""; previous=""
for argument in "$@"; do
    case "$previous" in
        -o) out="$argument" ;;
        -w) fmt="$argument" ;;
    esac
    previous="$argument"
done
case "$url" in
    */static/vite/manifest.json)
        b="$STUB_PROJECT/static/vite/manifest.json"
        if [ -n "$out" ]; then cat "$b" > "$out"; else cat "$b"; fi
        [ -z "$fmt" ] || printf '200'
        exit 0
        ;;
    */api/health)
        digest="$(sha256sum "$STUB_PROJECT/target/release/tofu-server" | awk '{print $1}')"
        printf '{"ok":true,"pid":4242,"codeFingerprint":{"digest":"%s"}}\n' "$digest"
        exit 0
        ;;
esac
exit 22
STUB

    # release_server.sh: publish the slot, flip `current`, and write the receipt
    # with the REAL deploy_receipt.sh, so the shape under test is the shipped one.
    cat > "$dir/project/scripts/release_server.sh" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
PROJECT="$(cd "$(dirname "$0")/.." && pwd -P)"
SERVER_BIN="$1"; shift
MANAGER_BIN=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        --engine|--sql-authority) shift 2 ;;
        --manager) MANAGER_BIN="$2"; shift 2 ;;
        --no-restart) shift ;;
        *) shift ;;
    esac
done
SHA="$(sha256sum "$SERVER_BIN" | awk '{print $1}')"
SLOT="$PROJECT/data/releases/$SHA"
mkdir -p "$SLOT"
cp "$SERVER_BIN" "$SLOT/tofu-server"
printf '{"sha256":"%s","sourceRevision":"%s"}\n' "$SHA" "${STUB_REVISION:?}" > "$SLOT/manifest.json"
ln -sfn "$SLOT" "$PROJECT/data/releases/current"
if [ -n "$MANAGER_BIN" ]; then
    mkdir -p "$PROJECT/data/releases/manager-current"
    cp "$MANAGER_BIN" "$PROJECT/data/releases/manager-current/tofu-manager"
    "$PROJECT/scripts/deploy_receipt.sh" begin --release-dir "$SLOT" \
        --revision "$STUB_REVISION" --server-sha "$SHA" \
        --manager-sha "$(sha256sum "$MANAGER_BIN" | awk '{print $1}')" >/dev/null
else
    "$PROJECT/scripts/deploy_receipt.sh" begin --release-dir "$SLOT" \
        --revision "$STUB_REVISION" --server-sha "$SHA" >/dev/null
fi
STUB

    # manager_activation.sh: a prover verdict that measures the published image
    # with a trusted evidence name, so `confirm` has something to accept.
    cat > "$dir/project/scripts/manager_activation.sh" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
PROJECT="$(cd "$(dirname "$0")/.." && pwd -P)"
published="$PROJECT/data/releases/manager-current/tofu-manager"
sha="$(sha256sum "$published" | awk '{print $1}')"
printf '{"active":true,"evidence":"proc-exe","publishedSha256":"%s","runningSha256":"%s","runningPid":4242,"runningExe":"%s","detail":"stub prover measured /proc/self/exe"}\n' \
    "$sha" "$sha" "$published"
STUB

    # supervisor_restart.sh: not reached (the stub /api/health already reports the
    # published digest), but it must exist and must not lie about its answer.
    cat > "$dir/project/scripts/supervisor_restart.sh" <<'STUB'
#!/usr/bin/env bash
# The restart gate: this fixture never needs a restart, and a silent success
# here would hide that, so it says what happened on stderr.
echo "stub restart gate: no restart needed" >&2
exit 0
STUB

    # smoke_server.sh: it does the FIRST thing the real gate does — create a
    # scratch directory under TMPDIR — so a dead TMPDIR is still fatal to the
    # gate unless the deploy exported a usable root. `STUB_SMOKE_RC` makes it
    # fail like a gate that found a broken server.
    cp "$SMOKE_SERVER_SRC" "$dir/smoke_server.real.sh"
    cat > "$dir/project/scripts/smoke_server.sh" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
if ! WORK="$(mktemp -d "${TMPDIR:-/tmp}/tofu-smoke.XXXXXX" 2>/dev/null)"; then
    echo "smoke gate: TMPDIR=${TMPDIR:-/tmp} is unusable: mktemp -d failed" >&2
    exit 78
fi
trap 'rm -rf "$WORK"' EXIT
rc="${STUB_SMOKE_RC:-0}"
if [ "$rc" -ne 0 ]; then
    echo "smoke gate: stub failing with $rc" >&2
    echo "smoke gate: GET /api/ready -> HTTP 000 without ready=true" >&2
    exit "$rc"
fi
echo "smoke gate passed (stub, scratch under ${TMPDIR:-/tmp})"
STUB

    chmod +x "$dir/bin/cargo" "$dir/bin/curl" \
        "$dir/project/scripts/release_server.sh" \
        "$dir/project/scripts/manager_activation.sh" \
        "$dir/project/scripts/supervisor_restart.sh" \
        "$dir/project/scripts/smoke_server.sh"

    # The frontend bundle: every case here deploys `--skip-frontend`, and that
    # path now asserts the bundle exists instead of assuming it (`f021ef08c`).
    install_frontend_bundle "$dir/project"
    printf '%s\n' "$dir"
}

# A servable bundle in the shape `npm run build:frontend` leaves behind: a
# manifest naming hashed chunks that exist on disk, entry chunk > 1 KiB.
install_frontend_bundle() { # project-dir
    local vite="$1/static/vite"
    mkdir -p "$vite/assets"
    {
        printf '/* entry chunk */\nconst pad = "'
        printf 'x%.0s' $(seq 1 4096)
        printf '";\nexport default pad;\n'
    } > "$vite/assets/main-fixture.js"
    printf 'body{margin:0}\n' > "$vite/assets/main-fixture.css"
    cat > "$vite/manifest.json" <<'MANIFEST'
{
  "frontend/src/main.ts": {
    "file": "assets/main-fixture.js",
    "isEntry": true,
    "css": ["assets/main-fixture.css"]
  }
}
MANIFEST
}

run_deploy() { # fixture-dir [deploy args...]
    local dir="$1"; shift
    local tmpdir="${DEPLOY_TMPDIR:-}"
    (
        cd "$dir" || exit 1
        if [ -n "$tmpdir" ]; then
            PATH="$dir/bin:$PATH" TMPDIR="$tmpdir" PORT=1 TOFU_SUPERVISOR_PORT=2 \
                STUB_PROJECT="$dir/project" STUB_REVISION="$REVISION" \
                STUB_SMOKE_RC="${STUB_SMOKE_RC:-0}" \
                bash "$dir/project/scripts/deploy_local.sh" "$@"
        else
            PATH="$dir/bin:$PATH" PORT=1 TOFU_SUPERVISOR_PORT=2 \
                STUB_PROJECT="$dir/project" STUB_REVISION="$REVISION" \
                STUB_SMOKE_RC="${STUB_SMOKE_RC:-0}" \
                bash "$dir/project/scripts/deploy_local.sh" "$@"
        fi
    )
}

show_receipt() { # fixture-dir -> deploy_receipt.sh show output; sets SHOW_RC
    local dir="$1"
    SHOW_RC=0
    SHOW_OUT="$(bash "$dir/project/scripts/deploy_receipt.sh" show \
        --release-dir "$(readlink -f "$dir/project/data/releases/current")" 2>&1)" || SHOW_RC=$?
}

# ── case 1: the smoke gate exits 7 ──────────────────────────────────────────
# Pre-change this aborted the script under `set -e` with the receipt still at
# `restarting`: the exact defect. It must now end `failed`, name phase `smoke`
# and carry the child's own words.
printf '\n== case 1: smoke gate exits 7 ==\n'
CASE1="$(new_fixture)"
DEPLOY_TMPDIR=""
STUB_SMOKE_RC=7
DEPLOY_RC=0
run_deploy "$CASE1" --skip-frontend --no-prune >"$CASE1/deploy.log" 2>&1 || DEPLOY_RC=$?
STUB_SMOKE_RC=0
SLOT1="$(readlink -f "$CASE1/project/data/releases/current")"
printf 'deploy exit: %s\n' "$DEPLOY_RC"
sed -n '1,200p' "$CASE1/deploy.log" | sed 's/^/    /'

assert_nonzero "$DEPLOY_RC" "case 1: the deploy exits non-zero when the smoke gate fails"
assert_equals "$(receipt_field "$SLOT1" state)" "failed" "case 1: the receipt records 'failed', not 'restarting'"
if [ -n "$(receipt_field "$SLOT1" finishedAt)" ]; then
    ok "case 1: the receipt has a finishedAt ($(receipt_field "$SLOT1" finishedAt))"
else
    bad "case 1: the receipt has no finishedAt — it still reads as in flight"
fi
DETAIL1="$(last_history_detail "$SLOT1")"
printf 'receipt detail: %s\n' "$DETAIL1"
assert_contains "$DETAIL1" "phase 'smoke'" "case 1: the receipt names the phase it died in (smoke)"
assert_contains "$DETAIL1" "exit 7" "case 1: the receipt echoes the child's exit code (7)"
assert_contains "$DETAIL1" "stub failing with 7" "case 1: the receipt quotes the child's stderr tail"
assert_contains "$(history_states "$SLOT1")" "failed" "case 1: the history's last entry is the failure"
show_receipt "$CASE1"
printf 'show exit: %s\nshow: %s\n' "$SHOW_RC" "$SHOW_OUT"
assert_equals "$SHOW_RC" "3" "case 1: 'deploy_receipt.sh show' reports it unverified (exit 3)"
assert_contains "$SHOW_OUT" "state-failed" "case 1: 'show' names the recorded state (state-failed)"
assert_absent "$SHOW_OUT" "state-restarting" "case 1: 'show' no longer reads as a deploy still running"

# ── case 2: TMPDIR inherited from a dead sandbox ────────────────────────────
# The launching Worker's per-task TMPDIR is gone by the time the deploy runs. The
# deploy must pick a scratch root that exists, prove it, and export it.
printf '\n== case 2: TMPDIR points at a removed sandbox directory ==\n'
CASE2="$(new_fixture)"
DEAD_TMPDIR="$CASE2/data/scratch/engine-461185-29362408/05f175883092"
mkdir -p "$(dirname "$DEAD_TMPDIR")"
printf 'dead tmpdir: %s (does not exist: %s)\n' "$DEAD_TMPDIR" "$([ -d "$DEAD_TMPDIR" ] && echo no || echo yes)"
DEPLOY_TMPDIR="$DEAD_TMPDIR"
DEPLOY_RC=0
run_deploy "$CASE2" --skip-frontend --no-prune >"$CASE2/deploy.log" 2>&1 || DEPLOY_RC=$?
DEPLOY_TMPDIR=""
SLOT2="$(readlink -f "$CASE2/project/data/releases/current" 2>/dev/null || true)"
printf 'deploy exit: %s\n' "$DEPLOY_RC"
sed -n '1,200p' "$CASE2/deploy.log" | sed 's/^/    /'

assert_zero "$DEPLOY_RC" "case 2: the deploy succeeds even though the inherited TMPDIR does not exist"
assert_contains "$(cat "$CASE2/deploy.log")" "inherited TMPDIR='$DEAD_TMPDIR' is unusable" \
    "case 2: the deploy says the inherited TMPDIR was unusable and where it went instead"
assert_equals "$(receipt_field "$SLOT2" state)" "verified" "case 2: the receipt reaches 'verified' on the fallback scratch root"
assert_contains "$(cat "$CASE2/deploy.log")" "smoke gate passed (stub, scratch under" \
    "case 2: the smoke gate ran with a scratch root the deploy exported"

# … and a later run with a healthy TMPDIR must also succeed.
printf '\n== case 2b: a later run with a healthy TMPDIR ==\n'
CASE2B="$(new_fixture)"
DEPLOY_TMPDIR="$CASE2B/healthy-tmp"
mkdir -p "$DEPLOY_TMPDIR"
DEPLOY_RC=0
run_deploy "$CASE2B" --skip-frontend --no-prune >"$CASE2B/deploy.log" 2>&1 || DEPLOY_RC=$?
SLOT2B="$(readlink -f "$CASE2B/project/data/releases/current" 2>/dev/null || true)"
DEPLOY_TMPDIR=""
assert_zero "$DEPLOY_RC" "case 2b: the deploy succeeds with a healthy TMPDIR"
assert_contains "$(cat "$CASE2B/deploy.log")" "Scratch root: $CASE2B/healthy-tmp (inherited TMPDIR" \
    "case 2b: the deploy keeps the inherited TMPDIR when it proves usable"
assert_equals "$(receipt_field "$SLOT2B" state)" "verified" "case 2b: that run also reaches 'verified'"

# ── case 3: a verified run is not retro-marked failed ───────────────────────
# The finalizer runs on every exit, success included: it must leave a `verified`
# receipt (and its history) exactly as the deploy wrote it.
printf '\n== case 3: a verified deploy is not demoted by the finalizer ==\n'
CASE3="$(new_fixture)"
DEPLOY_TMPDIR=""
DEPLOY_RC=0
# Deliberately WITHOUT --no-prune: the release prune is a `guard`ed child that
# reads its script from a heredoc on stdin, so this case proves that wiring too.
run_deploy "$CASE3" --skip-frontend >"$CASE3/deploy.log" 2>&1 || DEPLOY_RC=$?
SLOT3="$(readlink -f "$CASE3/project/data/releases/current" 2>/dev/null || true)"
printf 'deploy exit: %s\n' "$DEPLOY_RC"
sed -n '1,200p' "$CASE3/deploy.log" | sed 's/^/    /'

assert_zero "$DEPLOY_RC" "case 3: the deploy exits 0"
assert_equals "$(receipt_field "$SLOT3" state)" "verified" "case 3: the receipt stays 'verified'"
assert_equals "$(history_last_field "$SLOT3" state)" "verified" "case 3: the last history entry is 'verified'"
assert_absent "$(history_states "$SLOT3")" "failed" "case 3: the finalizer appended no failure"
assert_equals "$(history_states "$SLOT3")" "started started restarting verified" \
    "case 3: the history is exactly the deploy's own trail (the second 'started' is the manager activation)"
show_receipt "$CASE3"
printf 'show exit: %s\nshow: %s\n' "$SHOW_RC" "$SHOW_OUT"
assert_equals "$SHOW_RC" "0" "case 3: 'deploy_receipt.sh show' reports it verified (exit 0)"

# … and the finalizer must not be able to demote it from a LATER run: abort the
# same slot on its publish step (the receipt is already `verified`, the slot
# exists, so the finalizer finds it) and check that both the state and the trail
# are untouched.
printf '\n== case 3b: a later abort on the same slot does not demote it ==\n'
STATES_BEFORE="$(history_states "$SLOT3")"
cat > "$CASE3/project/scripts/release_server.sh" <<'STUB'
#!/usr/bin/env bash
# Publish stub for case 3b: it reaches the slot's bookkeeping and then dies, which
# is the class of abort that used to leave a receipt reading as in flight.
echo "release_server.sh: stub refusing to republish an already verified slot" >&2
exit 1
STUB
chmod +x "$CASE3/project/scripts/release_server.sh"
DEPLOY_TMPDIR=""
DEPLOY_RC=0
run_deploy "$CASE3" --skip-frontend --no-prune >"$CASE3/deploy-publish-abort.log" 2>&1 || DEPLOY_RC=$?
printf 'deploy exit: %s\n' "$DEPLOY_RC"
sed -n '1,200p' "$CASE3/deploy-publish-abort.log" | sed 's/^/    /'
assert_nonzero "$DEPLOY_RC" "case 3b: that run aborts on the publish step"
assert_equals "$(receipt_field "$SLOT3" state)" "verified" "case 3b: the verified receipt is not demoted to 'failed'"
assert_equals "$(history_states "$SLOT3")" "$STATES_BEFORE" "case 3b: the verified history is byte-for-byte the trail it was"

# ── case 4: smoke_server.sh degrades honestly on a dead TMPDIR ──────────────
printf '\n== case 4: the real smoke_server.sh with a dead TMPDIR ==\n'
SMOKE_RC=0
SMOKE_ERR="$(TMPDIR="$ROOT/definitely-not-here" bash "$SMOKE_SERVER_SRC" http://127.0.0.1:1 2>&1 >/dev/null)" || SMOKE_RC=$?
printf 'smoke exit: %s\nsmoke stderr: %s\n' "$SMOKE_RC" "$SMOKE_ERR"
assert_equals "$SMOKE_RC" "78" "case 4: smoke_server.sh exits 78 (EX_CONFIG), not a bare mktemp failure"
assert_contains "$SMOKE_ERR" "TMPDIR=" "case 4: the failure message names TMPDIR"

# ── case 5: a bare abort after the slot exists (no die() at all) ────────────
# The publish step creates the slot, writes the receipt and then dies on its own
# bookkeeping. Nothing calls `die()` on that path in the shipped script, so this
# is the generic abort the exit finalizer alone has to record: the slot must not
# stay at `started`, reading like a deploy still in flight.
printf '\n== case 5: publish aborts after creating the slot ==\n'
CASE5="$(new_fixture)"
{ cat "$CASE5/project/scripts/release_server.sh"
  printf 'echo "release_server.sh: stub aborting after the slot bookkeeping" >&2\nexit 1\n'
} > "$CASE5/project/scripts/release_server.aborting.sh"
mv "$CASE5/project/scripts/release_server.aborting.sh" "$CASE5/project/scripts/release_server.sh"
chmod +x "$CASE5/project/scripts/release_server.sh"
DEPLOY_TMPDIR=""
DEPLOY_RC=0
run_deploy "$CASE5" --skip-frontend --no-prune >"$CASE5/deploy.log" 2>&1 || DEPLOY_RC=$?
SLOT5="$CASE5/project/data/releases/$(cd "$CASE5/project" && PATH="$CASE5/bin:$PATH" sha256sum target/release/tofu-server | awk '{print $1}')"
printf 'deploy exit: %s\n' "$DEPLOY_RC"
sed -n '1,200p' "$CASE5/deploy.log" | sed 's/^/    /'
assert_nonzero "$DEPLOY_RC" "case 5: the deploy exits non-zero"
assert_equals "$(receipt_field "$SLOT5" state)" "failed" \
    "case 5: the finalizer alone records 'failed' for an abort that never reached die()"
assert_contains "$(last_history_detail "$SLOT5")" "phase 'publish'" \
    "case 5: that failure names the phase the deploy stopped in (publish)"
assert_contains "$(last_history_detail "$SLOT5")" "stub aborting after the slot bookkeeping" \
    "case 5: that failure quotes the dying child's stderr"
show_receipt "$CASE5"
printf 'show exit: %s\nshow: %s\n' "$SHOW_RC" "$SHOW_OUT"
assert_absent "$SHOW_OUT" "state-started" "case 5: 'show' does not read as a deploy still publishing"

printf '\n== summary ==\n'
printf '%s passed, %s failed\n' "$PASSED" "$FAILED"
[ "$FAILED" -eq 0 ] || exit 1
