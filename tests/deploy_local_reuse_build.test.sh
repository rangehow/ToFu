#!/usr/bin/env bash
# A deploy must be able to publish the build it AUDITED, and must refuse by name
# when it cannot prove that the bytes it is about to publish are those bytes.
#
# The defect: `asgn-7f59b37e2dfc` spent 146 s building the release and proved
# every fix's literal was present in the new binaries (and that no literal count
# dropped). `scripts/deploy_local.sh` had no `--no-build`/`--reuse-build`, so the
# deploy threw that build away, compiled again and shipped a second, UNVERIFIED
# binary — the audit was true, but it was not about the bytes serving traffic, and
# nothing in the receipt could tell the two apart.
#
# This file drives the shipped scripts against stubbed publish/restart/smoke
# steps in a throwaway git project (nothing is built for real, nothing restarts,
# no network) and asserts:
#
#   * the happy path publishes the audited artifacts with cargo never invoked,
#     and the deploy receipt now names that build receipt and its sha256;
#   * every way the receipt can fail to describe the bytes — stale source, dirty
#     worktree, flipped bytes, dropped field, `--locked` false, edited command,
#     missing or unparsable receipt — refuses with its OWN named gate and exit
#     code, publishes nothing and rebuilds nothing;
#   * a refusal never falls back to recompiling (cargo exits 99 if touched);
#   * a run that passes the gate but aborts later still ends `failed` naming its
#     phase, while keeping the provenance it recorded;
#   * the publish command the BUILDER prints runs (cases 1b/1d). The line is read
#     out of the build log and then executed twice over: once as the argv the
#     harness resolves from its root-relative `./scripts/deploy_local.sh`, and
#     once verbatim through a shell started at the project root, which is the
#     paste an operator does. A flag the deploy requires but never prints fails
#     HERE, not in their shell two seconds after the build;
#   * no DOCUMENTED one-liner is a usage error either (case 1e): every line in
#     `docs/`, `scripts/` and the repo root that spells out a
#     `deploy_local.sh --reuse-build` invocation is checked against the flags the
#     deploy refuses next to `--reuse-build` (`--rebuild`, `--frontend-only`,
#     `--no-build`, `--status` — all of them exit 2).
#
# Run it with one command:
#
#   bash tests/deploy_local_reuse_build.test.sh
#
# To prove the gate cases are red against the pre-change deploy (it has no
# `--reuse-build` at all, so it answers `Unknown option: --reuse-build` — exit 2
# — and never looks at the receipt):
#
#   git show 9e04998c6:scripts/deploy_local.sh > /tmp/deploy_local.base.sh
#   DEPLOY_LOCAL_OVERRIDE=/tmp/deploy_local.base.sh \
#       bash tests/deploy_local_reuse_build.test.sh
#
# To prove the AUDIT'S DEAD END is red — the builder printed a publish command
# that the deploy answered with `exit 2` (`add --skip-frontend`) two seconds
# later — run cases 1b/1d against the pair of scripts that shipped it.
# `BUILD_RELEASE_OVERRIDE` swaps the builder the fixture builds with, mirroring
# `DEPLOY_LOCAL_OVERRIDE`:
#
#   OLD="$(mktemp -d)"
#   git show c5f9dcc71:scripts/build_release_binaries.sh > "$OLD/build_release_binaries.sh"
#   git show c5f9dcc71:scripts/deploy_local.sh > "$OLD/deploy_local.sh"
#   BUILD_RELEASE_OVERRIDE="$OLD/build_release_binaries.sh" \
#       DEPLOY_LOCAL_OVERRIDE="$OLD/deploy_local.sh" \
#       bash tests/deploy_local_reuse_build.test.sh
#
# ...which fails case 1b and case 1d with `expected '0', got '2'` plus the
# deploy's own `add --skip-frontend` sentence verbatim.
set -uo pipefail

# Strip inherited Git repository-override variables so throwaway fixture repos
# and STUB_CARGO_LAND can never redirect git add/commit into an external repo.
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR \
    GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES \
    GIT_PREFIX GIT_SUPER_PREFIX

clean_git() {
    env -u GIT_DIR -u GIT_WORK_TREE -u GIT_INDEX_FILE -u GIT_COMMON_DIR \
        -u GIT_OBJECT_DIRECTORY -u GIT_ALTERNATE_OBJECT_DIRECTORIES \
        -u GIT_PREFIX -u GIT_SUPER_PREFIX git "$@"
}

REPO="$(cd "$(dirname "$0")/.." && pwd -P)"
REPO_SCRIPTS="$REPO/scripts"
DEPLOY_LOCAL_SRC="${DEPLOY_LOCAL_OVERRIDE:-$REPO_SCRIPTS/deploy_local.sh}"
# The builder under test. Overridable for the same reason as the deploy: the dead
# end was a BUILDER line, so the red-before run must be able to hand the fixture
# an older builder while every assertion stays current.
BUILD_RELEASE_SRC="${BUILD_RELEASE_OVERRIDE:-$REPO_SCRIPTS/build_release_binaries.sh}"

PASSED=0
FAILED=0
ROOT="$(mktemp -d "${TMPDIR:-/tmp}/tofu-deploy-reuse.XXXXXX")"
RECEIPTS="$ROOT/receipts"
mkdir -p "$RECEIPTS"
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
        *) bad "$3 — '$(printf '%s' "$1" | tr '\n' ' ' | cut -c1-600)' does not contain '$2'" ;;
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

assert_not_equals() { # actual forbidden label
    if [ "$1" != "$2" ]; then
        ok "$3"
    else
        bad "$3 — got '$1', which is the value it must NOT be"
    fi
}

assert_file_absent() { # path label
    if [ -e "$1" ]; then
        bad "$2 — '$1' exists but should not"
    else
        ok "$2"
    fi
}

assert_file_exists() { # path label
    if [ -e "$1" ]; then
        ok "$2"
    else
        bad "$2 — '$1' does not exist"
    fi
}

# ── reading the receipt the deploy wrote ────────────────────────────────────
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

last_history_field() { # slot field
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

json_status() { # stdin json -> .status
    node -e 'let s = ""; process.stdin.on("data", (d) => { s += d; })
        .on("end", () => { try { process.stdout.write(String(JSON.parse(s).status)); } catch { process.stdout.write("unreadable"); } });'
}

# ── the fixture: a throwaway git project whose deploy steps are stubs ───────
# PROJECT is derived by the scripts from their own path (`$dir/project`), the
# ports are 1/2, and cargo/curl resolve to stubs on PATH, so nothing here can
# reach the real project, a real server or the real toolchain.
# The "compiler": writes the four artifacts on first use (so a second build in
# the same fixture changes nothing), records every invocation, and can land a
# commit while it runs. Extracted so case 11b can install it on a clone whose
# cargo has been replaced by the "a reuse deploy must not compile" stub.
install_building_cargo() { # fixture-dir
    local dir="$1"
    cat > "$dir/bin/cargo" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR \
    GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES \
    GIT_PREFIX GIT_SUPER_PREFIX
if [ -n "${STUB_CARGO_LOG:-}" ]; then
    printf 'cargo %s\n' "$*" >> "$STUB_CARGO_LOG"
fi
mkdir -p target/release
for name in tofu-server tofu-engine tofu-sql-authority tofu-manager; do
    if [ ! -x "target/release/$name" ]; then
        printf '#!/bin/sh\n# %s built by the reuse-build test stub\n' "$name" > "target/release/$name"
        chmod +x "target/release/$name"
    fi
done
if [ -n "${STUB_CARGO_LAND:-}" ]; then
    top="$(git rev-parse --show-toplevel 2>/dev/null || true)"
    here="$(pwd -P)"
    if [ "$top" != "$here" ]; then
        printf 'stub cargo: refusing STUB_CARGO_LAND outside fixture repo (top=%s cwd=%s)\n' "$top" "$here" >&2
        exit 98
    fi
    printf 'a commit that landed while cargo ran\n' >> labeled.txt
    git add -A >/dev/null 2>&1 || true
    git -c user.email=test@example.invalid -c user.name=TofuTest \
        -c commit.gpgsign=false commit -q -m "${STUB_CARGO_LAND}"
fi
STUB
    chmod +x "$dir/bin/cargo"
}

new_fixture() { # name -> prints the fixture directory
    local name="$1" dir
    dir="$ROOT/$name"
    mkdir -p "$dir/bin" "$dir/tmp" "$dir/project/scripts" "$dir/project/data/releases" \
        "$dir/project/target/release"
    cp "$DEPLOY_LOCAL_SRC" "$dir/project/scripts/deploy_local.sh"
    cp "$REPO_SCRIPTS/deploy_receipt.sh" "$dir/project/scripts/deploy_receipt.sh"
    cp "$BUILD_RELEASE_SRC" "$dir/project/scripts/build_release_binaries.sh"
    cp "$REPO_SCRIPTS/frontend_bundle_digest.mjs" "$dir/project/scripts/frontend_bundle_digest.mjs"
    # The byte-binding implementation: the builder writes its measurement into the
    # receipt and the publish gate re-runs it against the bytes it is about to
    # publish, so both sides load one file.
    cp "$REPO_SCRIPTS/release_build_verify.cjs" "$dir/project/scripts/release_build_verify.cjs"
    # Executable, because case 1d runs the printed `./scripts/deploy_local.sh` path
    # through a shell the way an operator does — and an override fed in from
    # `git show <rev>:scripts/deploy_local.sh` arrives with no mode to carry.
    chmod +x "$dir/project/scripts/deploy_local.sh" "$dir/project/scripts/build_release_binaries.sh"

    # cargo: the build only has to produce the artifacts the receipt describes.
    # `STUB_CARGO_LOG` records an invocation, so a reuse run can prove it never
    # compiled anything (a compile is therefore a test failure, not a slow test).
    # `STUB_CARGO_LAND` is the concurrent-landing hook: while this "compiler" runs,
    # a commit lands — the 2026-12-13 event that renamed a receipt mid-build.
    install_building_cargo "$dir"

    # npm: a fixture deploy must NEVER build the frontend. The fixture project has
    # no package.json, and npm walks up to the nearest one — which, because the
    # scratch root lives under the checkout, is the REAL repository root. A stub
    # on PATH turns "this deploy tried to rebuild the frontend" into a recorded
    # exit 97 instead of a build of the operator's tree.
    cat > "$dir/bin/npm" <<'STUB'
#!/usr/bin/env bash
printf 'npm %s\n' "$*" >> "${STUB_NPM_LOG:-/dev/null}"
echo "stub npm: a fixture deploy must never build the real frontend" >&2
exit 97
STUB

    # curl: `/api/health` reports the digest of the published server, so the
    # live-digest gate matches without a live server.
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
        bundle="$STUB_PROJECT/static/vite/manifest.json"
        if [ -n "$out" ]; then cat "$bundle" > "$out"; else cat "$bundle"; fi
        [ -z "$fmt" ] || printf '200'
        exit 0
        ;;
    */api/health)
        published="$STUB_PROJECT/data/releases/current/tofu-server"
        [ -f "$published" ] || published="$STUB_PROJECT/target/release/tofu-server"
        digest="$(sha256sum "$published" | awk '{print $1}')"
        printf '{"ok":true,"pid":4242,"codeFingerprint":{"digest":"%s"}}\n' "$digest"
        exit 0
        ;;
esac
exit 22
STUB

    # release_server.sh: publish the slot, flip `current`, write the receipt with
    # the REAL deploy_receipt.sh, so the shape under test is the shipped one.
    cat > "$dir/project/scripts/release_server.sh" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
PROJECT="$(cd "$(dirname "$0")/.." && pwd -P)"
SERVER_BIN="$1"; shift
MANAGER_BIN=""
SOURCE_REVISION_ARG=""
[ -z "${STUB_RELEASE_ARGV_LOG:-}" ] || printf '%s\n' "$*" >> "$STUB_RELEASE_ARGV_LOG"
while [ "$#" -gt 0 ]; do
    case "$1" in
        --engine|--sql-authority|--no-restart) shift ;;
        --manager) MANAGER_BIN="$2"; shift 2 ;;
        # The deploy states the revision the published bytes came from; this stub
        # honours it, so a deploy that did NOT state it falls back to HEAD and the
        # assertion in case 1 can tell the difference.
        --source-revision) SOURCE_REVISION_ARG="$2"; shift 2 ;;
        *) shift ;;
    esac
done
REVISION="${SOURCE_REVISION_ARG:-${STUB_REVISION:?}}"
SHA="$(sha256sum "$SERVER_BIN" | awk '{print $1}')"
SLOT="$PROJECT/data/releases/$SHA"
mkdir -p "$SLOT"
cp "$SERVER_BIN" "$SLOT/tofu-server"
printf '{"sha256":"%s","sourceRevision":"%s"}\n' "$SHA" "$REVISION" > "$SLOT/manifest.json"
ln -sfn "$SLOT" "$PROJECT/data/releases/current"
if [ -n "$MANAGER_BIN" ]; then
    mkdir -p "$PROJECT/data/releases/manager-current"
    cp "$MANAGER_BIN" "$PROJECT/data/releases/manager-current/tofu-manager"
    "$PROJECT/scripts/deploy_receipt.sh" begin --release-dir "$SLOT" \
        --revision "$REVISION" --server-sha "$SHA" \
        --manager-sha "$(sha256sum "$MANAGER_BIN" | awk '{print $1}')" >/dev/null
else
    "$PROJECT/scripts/deploy_receipt.sh" begin --release-dir "$SLOT" \
        --revision "$REVISION" --server-sha "$SHA" >/dev/null
fi
STUB

    # manager_activation.sh: a prover verdict with a trusted evidence name, so
    # `confirm` has something it may accept.
    cat > "$dir/project/scripts/manager_activation.sh" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
PROJECT="$(cd "$(dirname "$0")/.." && pwd -P)"
published="$PROJECT/data/releases/manager-current/tofu-manager"
sha="$(sha256sum "$published" | awk '{print $1}')"
printf '{"active":true,"evidence":"proc-exe","publishedSha256":"%s","runningSha256":"%s","runningPid":4242,"runningExe":"%s","detail":"stub prover measured /proc/self/exe"}\n' \
    "$sha" "$sha" "$published"
STUB

    # supervisor_restart.sh: the stub /api/health already reports the published
    # digest, so this is never reached; it must still exist.
    cat > "$dir/project/scripts/supervisor_restart.sh" <<'STUB'
#!/usr/bin/env bash
echo "stub restart gate: no restart needed" >&2
exit 0
STUB

    # smoke_server.sh: a non-zero `STUB_SMOKE_RC` fails the gate after the
    # publish, which is how the late-abort case is driven.
    cat > "$dir/project/scripts/smoke_server.sh" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
WORK="$(mktemp -d "${TMPDIR:-/tmp}/tofu-smoke.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT
rc="${STUB_SMOKE_RC:-0}"
if [ "$rc" -ne 0 ]; then
    echo "smoke gate: stub failing with $rc" >&2
    exit "$rc"
fi
echo "smoke gate passed (stub)"
STUB

    chmod +x "$dir/bin/cargo" "$dir/bin/curl" "$dir/bin/npm" \
        "$dir/project/scripts/release_server.sh" \
        "$dir/project/scripts/manager_activation.sh" \
        "$dir/project/scripts/supervisor_restart.sh" \
        "$dir/project/scripts/smoke_server.sh"

    # A real git repository, because "the receipt names the source revision" is
    # only checkable against one. Build output is ignored exactly as the real
    # checkout ignores it: a landing commit made while cargo runs must not sweep
    # `target/` or `static/vite` into git, or resetting onto the built tree would
    # delete the very artifacts the case is about.
    printf '/target/\n/static/vite/\n' > "$dir/project/.gitignore"
    printf 'source revision one\n' > "$dir/project/labeled.txt"
    clean_git -C "$dir/project" init -q
    clean_git -C "$dir/project" add -A
    clean_git -C "$dir/project" -c user.email=test@example.invalid -c user.name=TofuTest \
        -c commit.gpgsign=false commit -q -m "fixture base"

    # The frontend bundle, in the shape `npm run build:frontend` leaves behind.
    # It is written AFTER the commit on purpose: `static/vite` is a generated path
    # in the real checkout (untracked), and the build plan excludes it from the
    # source-clean check.
    install_frontend_bundle "$dir/project"

    printf '%s\n' "$dir"
}

# A servable bundle: a manifest naming hashed chunks that exist on disk. The
# entry chunk is deliberately larger than 1 KiB, the size the smoke gate uses to
# tell a real chunk from a 404 page or a stub.
install_frontend_bundle() { # project-dir
    node -e '
const fs = require("node:fs");
const path = require("node:path");
const vite = path.join(process.argv[1], "static", "vite");
fs.mkdirSync(path.join(vite, "assets"), { recursive: true });
fs.writeFileSync(
  path.join(vite, "assets", "main-fixture.js"),
  `/* entry chunk */\nconst pad = "${"x".repeat(4096)}";\nexport default pad;\n`,
);
fs.writeFileSync(path.join(vite, "assets", "main-fixture.css"), "body{margin:0}\n");
fs.writeFileSync(
  path.join(vite, "assets", "vendor-fixture.js"),
  `export const vendor = "${"v".repeat(2048)}";\n`,
);
const manifest = {
  "frontend/src/main.ts": {
    file: "assets/main-fixture.js",
    isEntry: true,
    css: ["assets/main-fixture.css"],
    imports: ["_vendor.js"],
  },
  "_vendor.js": { file: "assets/vendor-fixture.js" },
};
fs.writeFileSync(path.join(vite, "manifest.json"), `${JSON.stringify(manifest, null, 2)}\n`);
' "$1"
}

# Build the artifacts and the receipt with the SHIPPED builder, then swap cargo
# for a stub that records (and refuses) any invocation: from here on, a compile
# is a test failure.
build_receipt() { # fixture-dir name [landing-message] -> receipt path (copied into $RECEIPTS)
    local dir="$1" name="$2" land="${3:-}" built receipt
    # The build plan is a property of the CURRENT deploy script, so the receipt is
    # always produced with the shipped one; only the deploy under test is swapped
    # by DEPLOY_LOCAL_OVERRIDE. That is what makes the pre-change run red for the
    # right reason: same receipt, old deploy.
    cp "$dir/project/scripts/deploy_local.sh" "$dir/deploy_local.under-test.sh"
    cp "$REPO_SCRIPTS/deploy_local.sh" "$dir/project/scripts/deploy_local.sh"
    built="$(
        cd "$dir" || exit 1
        PATH="$dir/bin:$PATH" TMPDIR="$dir/tmp" STUB_CARGO_LOG="$dir/build-cargo.log" \
            STUB_CARGO_LAND="$land" \
            bash "$dir/project/scripts/build_release_binaries.sh" --project "$dir/project" 2>"$dir/build.log" \
            | tee "$dir/build.out" | tail -1
    )" || { bad "could not build a build receipt for $dir (see $dir/build.log)"; return 1; }
    cp "$dir/deploy_local.under-test.sh" "$dir/project/scripts/deploy_local.sh"
    chmod +x "$dir/project/scripts/deploy_local.sh"
    if [ ! -f "$built" ]; then
        bad "the builder did not name a receipt file (got '$built'; see $dir/build.log)"
        return 1
    fi
    receipt="$RECEIPTS/$name.json"
    cp "$built" "$receipt"
    cat > "$dir/bin/cargo" <<'STUB'
#!/usr/bin/env bash
printf 'cargo %s\n' "$*" >> "${STUB_CARGO_LOG:-/dev/null}"
echo "stub cargo: this deploy must not compile" >&2
exit 99
STUB
    chmod +x "$dir/bin/cargo"
    printf '%s\n' "$receipt"
}

clone_fixture() { # source-fixture name -> new fixture directory, published slots dropped
    local source="$1" name="$2" dir="$ROOT/$2"
    cp -a "$source" "$dir"
    # A published slot belongs to the fixture it was published from; each case
    # must start unpublished so "published nothing" is a real assertion.
    rm -rf "$dir/project/data/releases"
    mkdir -p "$dir/project/data/releases"
    rm -f "$dir/cargo.log"
    printf '%s\n' "$dir"
}

# The builder hands the operator a command ("Publish it with: ..."). That line is a
# contract: it must run. It used to be a dead end — the deploy demanded
# `--skip-frontend` for `--reuse-build`, so the documented path failed `exit 2` two
# seconds after the build said to run it. `--reuse-build` now implies
# `--skip-frontend`, and this splits the printed line into the exact argv the
# operator would type (only the script path is root-relative and gets resolved by
# `run_deploy`, which runs the fixture's copy).
printed_publish_args() { # fixture-dir -> sets PRINTED_LINE and PUBLISH_ARGS
    local dir="$1" rest
    PRINTED_LINE="$(grep -hm1 'Publish it with: ' "$dir/build.out" "$dir/build.log" 2>/dev/null | sed 's/^.*Publish it with: //')"
    [ -n "$PRINTED_LINE" ] || return 1
    case "$PRINTED_LINE" in
        './scripts/deploy_local.sh'|'./scripts/deploy_local.sh '*)
            rest="${PRINTED_LINE#./scripts/deploy_local.sh}"
            rest="${rest# }" ;;
        *) return 1 ;;
    esac
    PUBLISH_ARGS=()
    [ -z "$rest" ] || read -r -a PUBLISH_ARGS <<< "$rest"
    printf '%s\n' "$PRINTED_LINE"
}

run_deploy() { # fixture-dir [deploy args...]
    local dir="$1"; shift
    DEPLOY_RC=0
    DEPLOY_OUT="$(
        cd "$dir" || exit 1
        PATH="$dir/bin:$PATH" TMPDIR="$dir/tmp" PORT=1 TOFU_SUPERVISOR_PORT=2 \
            STUB_PROJECT="$dir/project" STUB_REVISION="$(git -C "$dir/project" rev-parse HEAD)" \
            STUB_SMOKE_RC="${STUB_SMOKE_RC:-0}" STUB_CARGO_LOG="$dir/cargo.log" \
            STUB_NPM_LOG="$dir/npm.log" STUB_RELEASE_ARGV_LOG="$dir/release-argv.log" \
            bash "$dir/project/scripts/deploy_local.sh" "$@" 2>&1
    )" || DEPLOY_RC=$?
}

# The same stubs, but the line is handed to a SHELL started at the project root —
# `bash -c "$line"` with cwd `$dir/project` — so the relative script path, any
# quoting and the argument order are exactly what an operator pastes. Nothing
# here rewrites the line: if it only runs once the harness has re-assembled it,
# that is the failure this case exists to catch.
run_shell_line() { # fixture-dir line
    local dir="$1" line="$2"
    DEPLOY_RC=0
    DEPLOY_OUT="$(
        cd "$dir/project" || exit 1
        PATH="$dir/bin:$PATH" TMPDIR="$dir/tmp" PORT=1 TOFU_SUPERVISOR_PORT=2 \
            STUB_PROJECT="$dir/project" STUB_REVISION="$(git -C "$dir/project" rev-parse HEAD)" \
            STUB_SMOKE_RC="${STUB_SMOKE_RC:-0}" STUB_CARGO_LOG="$dir/cargo.log" \
            STUB_NPM_LOG="$dir/npm.log" \
            bash -c "$line" 2>&1
    )" || DEPLOY_RC=$?
}

current_slot() { # fixture-dir
    readlink -f "$1/project/data/releases/current" 2>/dev/null || true
}

assert_refused() { # fixture-dir expected-exit expected-gate label
    local dir="$1" code="$2" gate="$3" label="$4"
    assert_equals "$DEPLOY_RC" "$code" "$label: exits $code"
    assert_contains "$DEPLOY_OUT" "REFUSED ($gate)" "$label: names gate $gate"
    assert_absent "$DEPLOY_OUT" "Deploy complete and verified" "$label: does not claim success"
    assert_file_absent "$dir/project/data/releases/current" "$label: published nothing"
    assert_file_absent "$dir/cargo.log" "$label: did not recompile"
}

mutate_receipt() { # receipt path value (parsed as JSON when it parses; "<DELETE>" removes the key)
    node -e '
const fs = require("node:fs");
const [file, dotted, value] = process.argv.slice(1);
const doc = JSON.parse(fs.readFileSync(file, "utf8"));
const keys = dotted.split(".");
let target = doc;
for (const key of keys.slice(0, -1)) target = target[key];
const last = keys[keys.length - 1];
if (value === "<DELETE>") {
  delete target[last];
} else {
  let parsed = value;
  try { parsed = JSON.parse(value); } catch {}
  target[last] = parsed;
}
fs.writeFileSync(file, `${JSON.stringify(doc, null, 2)}\n`);
' "$1" "$2" "$3"
}

# ════════════════════════════════════════════════════════════════════════════
# case 1: the happy path publishes the audited bytes and never recompiles
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 1: reuse publishes the audited bytes ==\n'
CASE1="$(new_fixture case1)"
RECEIPT1="$(build_receipt "$CASE1" case1)" || true
assert_contains "$RECEIPT1" "/receipts/case1.json" "case 1: the builder wrote a build receipt"
assert_contains "$(cat "$CASE1/build.log" 2>/dev/null)" "artifact server " \
    "case 1: the build receipt lists the artifact digests it measured"
RECEIPT1_SHA="$(sha256sum "$RECEIPT1" | awk '{print $1}')"
AUDITED_SERVER_SHA="$(sha256sum "$CASE1/project/target/release/tofu-server" | awk '{print $1}')"
AUDITED_ENGINE_SHA="$(sha256sum "$CASE1/project/target/release/tofu-engine" | awk '{print $1}')"

run_deploy "$CASE1" --reuse-build "$RECEIPT1" --skip-frontend
assert_equals "$DEPLOY_RC" "0" "case 1: the deploy succeeds"
assert_contains "$DEPLOY_OUT" "REUSED (published the audited bytes, build skipped)" \
    "case 1: it says it published the audited bytes"
assert_file_absent "$CASE1/cargo.log" "case 1: cargo was never invoked"
SLOT1="$(current_slot "$CASE1")"
assert_equals "$(sha256sum "$SLOT1/tofu-server" | awk '{print $1}')" "$AUDITED_SERVER_SHA" \
    "case 1: data/releases/current serves the audited server bytes"
assert_equals "$(sha256sum "$CASE1/project/data/releases/manager-current/tofu-manager" | awk '{print $1}')" \
    "$(sha256sum "$CASE1/project/target/release/tofu-manager" | awk '{print $1}')" \
    "case 1: the published manager is the audited manager"
assert_equals "$(receipt_field "$SLOT1" build.reused)" "true" "case 1: the receipt records that the build was reused"
assert_equals "$(receipt_field "$SLOT1" build.receiptSha256)" "$RECEIPT1_SHA" \
    "case 1: the receipt names the sha256 of the build receipt it published"
assert_equals "$(receipt_field "$SLOT1" build.sourceRevision)" "$(git -C "$CASE1/project" rev-parse HEAD)" \
    "case 1: the receipt names the source revision it was built from"
# The published slot must name the tree the bytes came from as a MEASUREMENT the
# deploy states, not as whatever HEAD happens to hold while it publishes.
assert_contains "$(cat "$CASE1/release-argv.log" 2>/dev/null)" \
    "--source-revision $(git -C "$CASE1/project" rev-parse HEAD)" \
    "case 1: the deploy tells release_server which revision the audited bytes came from"
assert_equals "$(node -e 'process.stdout.write(String(require(process.argv[1]).sourceRevision || ""))' \
    "$SLOT1/manifest.json" 2>/dev/null)" "$(git -C "$CASE1/project" rev-parse HEAD)" \
    "case 1: the published slot manifest names that revision"
assert_equals "$(receipt_field "$SLOT1" build.locked)" "true" "case 1: the receipt records --locked"
# Both ends of the audited build travel into the deploy receipt, so the slot's own
# evidence says "this build held one tree" without the reader finding the build
# receipt again.
assert_equals "$(receipt_field "$SLOT1" build.sourceMovedDuringBuild)" "false" \
    "case 1: the receipt records that the audited build held one tree"
assert_equals "$(receipt_field "$SLOT1" build.headAtFinish)" "$(git -C "$CASE1/project" rev-parse HEAD)" \
    "case 1: the receipt records where that build ended"
assert_equals "$(receipt_field "$SLOT1" build.artifacts.0.role)" "server" \
    "case 1: the receipt lists the artifacts it published"
assert_equals "$(receipt_field "$SLOT1" build.artifacts.1.sha256)" "$AUDITED_ENGINE_SHA" \
    "case 1: the receipt records the audited engine digest"
assert_equals "$(receipt_field "$SLOT1" build.artifacts.1.sha256)" \
    "$(node -e 'const d=require(process.argv[1]);process.stdout.write(d.artifacts.find((a)=>a.role==="engine").sha256)' "$RECEIPT1")" \
    "case 1: the deploy receipt and the build receipt name the same engine digest"
SHOW1_RC=0
SHOW1="$(bash "$CASE1/project/scripts/deploy_receipt.sh" show --release-dir "$SLOT1" 2>&1)" || SHOW1_RC=$?
assert_equals "$SHOW1_RC" "0" "case 1: 'show' reports the release verified"
assert_contains "$SHOW1" "bytes from the audited build $(basename "$RECEIPT1")" \
    "case 1: 'show' says which audited build the bytes came from"
assert_equals "$(bash "$CASE1/project/scripts/deploy_receipt.sh" verify-chain --release-dir "$SLOT1" --json \
    | json_status)" "ok" "case 1: the receipt history chain still verifies"

# ════════════════════════════════════════════════════════════════════════════
# case 1b: THE COMMAND THE BUILDER PRINTS ACTUALLY RUNS
#
# This is the defect the audit found, so it gets its own case: the builder told
# the operator `deploy_local.sh --reuse-build <receipt>`, the deploy demanded an
# extra `--skip-frontend` the printed line did not have, and the documented path
# died with `exit 2` two seconds after the build. The line is now run verbatim
# (only its root-relative script path is resolved by the harness), so a flag the
# deploy requires but never prints fails HERE instead of in an operator's shell.
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 1b: the publish command the build printed runs as printed ==\n'
CASE1B="$(new_fixture case1b)"
RECEIPT1B="$(build_receipt "$CASE1B" case1b)" || true
# Called in THIS shell, not in `$(...)`: the argv it splits out is the thing under
# test, and a subshell would drop it (an empty argv runs a full deploy, which is a
# different command entirely).
printed_publish_args "$CASE1B" >/dev/null || PRINTED_LINE=""
PRINTED="$PRINTED_LINE"
assert_contains "$PRINTED" "--reuse-build " "case 1b: the builder prints a publish command"
assert_absent "$PRINTED" "skip-frontend" "case 1b: the printed command carries no extra flag"
run_deploy "$CASE1B" "${PUBLISH_ARGS[@]}"
assert_equals "$DEPLOY_RC" "0" "case 1b: the printed command succeeds as printed"
assert_absent "$DEPLOY_OUT" "Unknown option" "case 1b: the printed command is not a usage error"
assert_absent "$DEPLOY_OUT" "REFUSED (" "case 1b: the printed command hits no named refusal"
assert_contains "$DEPLOY_OUT" "REUSED (published the audited bytes, build skipped)" \
    "case 1b: it publishes the audited bytes"
assert_contains "$DEPLOY_OUT" "implied --skip-frontend" \
    "case 1b: it says the frontend is asserted rather than rebuilt"
assert_file_absent "$CASE1B/cargo.log" "case 1b: cargo was never invoked"
assert_file_absent "$CASE1B/npm.log" "case 1b: it did not rebuild the frontend"
assert_file_exists "$(current_slot "$CASE1B")/tofu-server" "case 1b: the printed command published a slot"
assert_equals "$(receipt_field "$(current_slot "$CASE1B")" build.reused)" "true" \
    "case 1b: the receipt still records an audited reuse"

# The implication must not swallow an explicit rebuild request: the printed
# command plus `--rebuild` is still the contradiction it always was.
printf '\n== case 1c: the printed command plus an explicit rebuild still refuses ==\n'
CASE1C="$(clone_fixture "$CASE1B" case1c)"
run_deploy "$CASE1C" "${PUBLISH_ARGS[@]}" --rebuild
assert_equals "$DEPLOY_RC" "2" "case 1c: an explicit rebuild next to --reuse-build is a usage error"
assert_contains "$DEPLOY_OUT" "contradict each other" "case 1c: it explains the contradiction"
assert_file_absent "$CASE1C/cargo.log" "case 1c: nothing was built"

# ════════════════════════════════════════════════════════════════════════════
# case 1d: THE SAME LINE, pasted into a shell at the project root
#
# Case 1b resolves the printed line into argv through the harness. This case runs
# the text itself, from the project root, through `bash -c`: the paste an operator
# actually performs. It is the audit's finding stated as a test — "the command the
# build prints is the command that works" — with nothing between the print and the
# exit status except a shell.
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 1d: the printed line runs verbatim when pasted ==\n'
CASE1D="$(new_fixture case1d)"
RECEIPT1D="$(build_receipt "$CASE1D" case1d)" || true
printed_publish_args "$CASE1D" >/dev/null || PRINTED_LINE=""
PRINTED1D="$PRINTED_LINE"
case "$PRINTED1D" in
    './scripts/deploy_local.sh '?*)
        ok "case 1d: the printed line is rooted at ./scripts/deploy_local.sh" ;;
    *)
        bad "case 1d: the printed line is rooted at ./scripts/deploy_local.sh — got '$PRINTED1D'" ;;
esac
run_shell_line "$CASE1D" "$PRINTED1D"
assert_equals "$DEPLOY_RC" "0" "case 1d: the pasted line publishes (not exit 2)"
assert_absent "$DEPLOY_OUT" "add --skip-frontend" \
    "case 1d: the pasted line does not trip the --skip-frontend requirement"
assert_absent "$DEPLOY_OUT" "Unknown option" "case 1d: the pasted line is not a usage error"
assert_absent "$DEPLOY_OUT" "REFUSED (" "case 1d: the pasted line hits no named refusal"
assert_contains "$DEPLOY_OUT" "REUSED (published the audited bytes, build skipped)" \
    "case 1d: the pasted line published the audited bytes"
assert_file_absent "$CASE1D/cargo.log" "case 1d: the pasted line did not compile"
assert_file_absent "$CASE1D/npm.log" "case 1d: the pasted line did not rebuild the frontend"
assert_file_exists "$(current_slot "$CASE1D")/tofu-server" "case 1d: the pasted line published a slot"
assert_equals "$(receipt_field "$(current_slot "$CASE1D")" build.receiptSha256)" \
    "$(sha256sum "$RECEIPT1D" | awk '{print $1}')" \
    "case 1d: the pasted line published the receipt it named"

# ════════════════════════════════════════════════════════════════════════════
# case 1e: the DOCUMENTED one-liners are the same runnable shape
#
# The dead end was printed in three places at once (the builder, `scripts/AGENTS.md`,
# `docs/modules/infra_runtime.md`), so "grep for the other copies" is checked too
# instead of trusted: a line that spells out a `deploy_local.sh --reuse-build`
# invocation may not carry a flag the deploy refuses next to `--reuse-build`.
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 1e: no documented --reuse-build invocation is a usage error ==\n'
DOC_LINES="$(cd "$REPO" && git grep -n -E '(\./)?scripts/deploy_local\.sh --reuse-build' -- . ':(exclude)tests' 2>/dev/null || true)"
DOC_COUNT="$(printf '%s\n' "$DOC_LINES" | grep -c 'deploy_local\.sh --reuse-build' || true)"
if [ "$DOC_COUNT" -ge 4 ]; then
    ok "case 1e: found $DOC_COUNT documented --reuse-build invocations to check"
else
    bad "case 1e: found only $DOC_COUNT documented --reuse-build invocations (expected at least the build message, both script headers, docs/ and scripts/AGENTS.md)"
fi
DOC_OFFENDERS="$(printf '%s\n' "$DOC_LINES" | grep -E -- '--(rebuild|frontend-only|no-build|status)' || true)"
assert_equals "$DOC_OFFENDERS" "" \
    "case 1e: no documented --reuse-build command carries a flag the deploy refuses (exit 2)"

# ════════════════════════════════════════════════════════════════════════════
# case 2: the checkout is no longer the revision the receipt names
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 2: source drift ==\n'
CASE2="$(clone_fixture "$CASE1" case2)"
printf 'source revision two\n' >> "$CASE2/project/labeled.txt"
git -C "$CASE2/project" -c user.email=test@example.invalid -c user.name=TofuTest \
    -c commit.gpgsign=false commit -q -am "move HEAD past the audited build"
run_deploy "$CASE2" --reuse-build "$RECEIPT1" --skip-frontend
assert_refused "$CASE2" "23" "build-stale-source" "case 2"
assert_contains "$DEPLOY_OUT" "the receipt's source revision is" "case 2: it names the revision mismatch"
assert_contains "$DEPLOY_OUT" "--rebuild" "case 2: it points at the explicit rebuild command"

# ════════════════════════════════════════════════════════════════════════════
# case 3: same revision, but the tracked tree carries an edit
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 3: tracked modification outside the generated paths ==\n'
CASE3="$(clone_fixture "$CASE1" case3)"
printf 'an edit the audit never saw\n' >> "$CASE3/project/labeled.txt"
run_deploy "$CASE3" --reuse-build "$RECEIPT1" --skip-frontend
assert_refused "$CASE3" "23" "build-stale-source" "case 3"
assert_contains "$DEPLOY_OUT" "labeled.txt" "case 3: it names the modified path"

# ════════════════════════════════════════════════════════════════════════════
# case 4: a published artifact is not the byte sequence the receipt measured
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 4: an artifact was swapped ==\n'
CASE4="$(clone_fixture "$CASE1" case4)"
# Replace the engine path (unlinking any multicall hardlink to tofu-server first)
# so only the engine artifact changes.
rm -f "$CASE4/project/target/release/tofu-engine"
printf '#!/bin/sh\nnot the audited engine\n' > "$CASE4/project/target/release/tofu-engine"
chmod +x "$CASE4/project/target/release/tofu-engine"
run_deploy "$CASE4" --reuse-build "$RECEIPT1" --skip-frontend
assert_refused "$CASE4" "24" "build-artifact-mismatch" "case 4"
assert_contains "$DEPLOY_OUT" "'engine' artifact" "case 4: it names the artifact that changed"

printf '\n== case 4b: the release identity itself was swapped ==\n'
CASE4B="$(clone_fixture "$CASE1" case4b)"
printf 'not the audited server\n' >> "$CASE4B/project/target/release/tofu-server"
run_deploy "$CASE4B" --reuse-build "$RECEIPT1" --skip-frontend
assert_refused "$CASE4B" "24" "build-artifact-mismatch" "case 4b"
assert_contains "$DEPLOY_OUT" "'server' artifact" "case 4b: it names the server artifact"

# ════════════════════════════════════════════════════════════════════════════
# case 5: the receipt claims a build that was not locked
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 4c: the published manager was swapped ==\n'
CASE4C="$(clone_fixture "$CASE1" case4c)"
printf 'not the audited manager\n' >> "$CASE4C/project/target/release/tofu-manager"
run_deploy "$CASE4C" --reuse-build "$RECEIPT1" --skip-frontend
assert_refused "$CASE4C" "24" "build-artifact-mismatch" "case 4c"
assert_contains "$DEPLOY_OUT" "'manager' artifact" "case 4c: it names the manager artifact"

printf '\n== case 5: --locked provenance is false ==\n'
CASE5="$(clone_fixture "$CASE1" case5)"
RECEIPT5="$RECEIPTS/case5.json"
cp "$RECEIPT1" "$RECEIPT5"
mutate_receipt "$RECEIPT5" locked false
run_deploy "$CASE5" --reuse-build "$RECEIPT5" --skip-frontend
assert_refused "$CASE5" "25" "build-not-locked" "case 5"
assert_contains "$DEPLOY_OUT" "correspond to Cargo.lock" "case 5: it explains why the lock matters"

# ════════════════════════════════════════════════════════════════════════════
# case 6: the receipt lost a field
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 6: the receipt is incomplete ==\n'
CASE6="$(clone_fixture "$CASE1" case6)"
RECEIPT6="$RECEIPTS/case6.json"
cp "$RECEIPT1" "$RECEIPT6"
mutate_receipt "$RECEIPT6" sourceRevision "<DELETE>"
run_deploy "$CASE6" --reuse-build "$RECEIPT6" --skip-frontend
assert_refused "$CASE6" "22" "build-receipt-incomplete" "case 6"
assert_contains "$DEPLOY_OUT" "no 'sourceRevision'" "case 6: it names the missing field"

printf '\n== case 6b: the receipt lost an artifact digest ==\n'
CASE6B="$(clone_fixture "$CASE1" case6b)"
RECEIPT6B="$RECEIPTS/case6b.json"
cp "$RECEIPT1" "$RECEIPT6B"
node -e '
const fs = require("node:fs");
const file = process.argv[1];
const doc = JSON.parse(fs.readFileSync(file, "utf8"));
delete doc.artifacts.find((entry) => entry.role === "manager").sha256;
fs.writeFileSync(file, `${JSON.stringify(doc, null, 2)}\n`);
' "$RECEIPT6B"
run_deploy "$CASE6B" --reuse-build "$RECEIPT6B" --skip-frontend
assert_refused "$CASE6B" "22" "build-receipt-incomplete" "case 6b"
assert_contains "$DEPLOY_OUT" "'manager' artifact" "case 6b: it names the artifact without a digest"

# ════════════════════════════════════════════════════════════════════════════
# case 7: the receipt describes a build this deploy would not run
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 7: a different build provider/command ==\n'
CASE7="$(clone_fixture "$CASE1" case7)"
RECEIPT7="$RECEIPTS/case7.json"
cp "$RECEIPT1" "$RECEIPT7"
node -e '
const fs = require("node:fs");
const file = process.argv[1];
const doc = JSON.parse(fs.readFileSync(file, "utf8"));
doc.command = doc.command.replace("--release", "--profile dev");
fs.writeFileSync(file, `${JSON.stringify(doc, null, 2)}\n`);
' "$RECEIPT7"
run_deploy "$CASE7" --reuse-build "$RECEIPT7" --skip-frontend
assert_refused "$CASE7" "26" "build-provider-mismatch" "case 7"
assert_contains "$DEPLOY_OUT" "this deploy builds with" "case 7: it prints the command this deploy would run"

# ════════════════════════════════════════════════════════════════════════════
# case 8: there is no receipt / it is not JSON
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 8: no receipt, and a receipt that is not JSON ==\n'
CASE8="$(clone_fixture "$CASE1" case8)"
run_deploy "$CASE8" --reuse-build "$CASE8/missing-receipt.json" --skip-frontend
assert_refused "$CASE8" "20" "build-receipt-missing" "case 8"
assert_contains "$DEPLOY_OUT" "cannot read the build receipt" "case 8: it says the receipt cannot be read"

CASE8B="$(clone_fixture "$CASE1" case8b)"
printf 'this is not json\n' > "$CASE8B/broken-receipt.json"
run_deploy "$CASE8B" --reuse-build "$CASE8B/broken-receipt.json" --skip-frontend
assert_refused "$CASE8B" "21" "build-receipt-malformed" "case 8b"

# ════════════════════════════════════════════════════════════════════════════
# case 9: the gate passes, then the smoke gate fails — the abort is what the
#         receipt must record, and the provenance must survive it
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 9: a late abort says which phase, not success ==\n'
CASE9="$(clone_fixture "$CASE1" case9)"
STUB_SMOKE_RC=1 run_deploy "$CASE9" --reuse-build "$RECEIPT1" --skip-frontend
assert_equals "$DEPLOY_RC" "1" "case 9: the deploy fails at the smoke gate"
assert_contains "$DEPLOY_OUT" "REUSED (published the audited bytes, build skipped)" \
    "case 9: it did publish the audited bytes before dying"
assert_absent "$DEPLOY_OUT" "Deploy complete and verified" "case 9: it does not claim success"
SLOT9="$(current_slot "$CASE9")"
assert_equals "$(receipt_field "$SLOT9" state)" "unverified" "case 9: the receipt records the abort (published bytes are live), not 'failed'"
assert_contains "$(last_history_field "$SLOT9" detail)" "smoke" "case 9: it names the phase the deploy died in"
assert_equals "$(receipt_field "$SLOT9" smoke.ran)" "true" "case 9: the receipt records that the smoke gate ran"
assert_equals "$(receipt_field "$SLOT9" retry.policy)" "reverify-only" \
    "case 9: the retry policy re-derives the verdict instead of re-deploying"
assert_equals "$(receipt_field "$SLOT9" build.reused)" "true" \
    "case 9: the aborted receipt still says an audited build was published"
assert_equals "$(receipt_field "$SLOT9" build.receiptSha256)" "$RECEIPT1_SHA" \
    "case 9: the aborted receipt still names the build receipt"
SHOW9_RC=0
SHOW9="$(bash "$CASE9/project/scripts/deploy_receipt.sh" show --release-dir "$SLOT9" 2>&1)" || SHOW9_RC=$?
assert_equals "$SHOW9_RC" "3" "case 9: 'show' reports it unverified"
assert_contains "$SHOW9" "bytes from the audited build" "case 9: 'show' still names the audited build"
assert_absent "$SHOW9" "is VERIFIED" "case 9: 'show' does not read as verified"

# ════════════════════════════════════════════════════════════════════════════
# case 10: contradictory flags, and the explicit rebuild path
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 10: --reuse-build and --rebuild contradict each other ==\n'
CASE10="$(clone_fixture "$CASE1" case10)"
run_deploy "$CASE10" --reuse-build "$RECEIPT1" --rebuild --skip-frontend
assert_equals "$DEPLOY_RC" "2" "case 10: the contradiction is a usage error"
assert_contains "$DEPLOY_OUT" "contradict each other" "case 10: it explains the contradiction"
assert_file_absent "$CASE10/cargo.log" "case 10: nothing was built"

printf '\n== case 11: --rebuild still builds, and says so in the receipt ==\n'
CASE11="$(clone_fixture "$CASE1" case11)"
# A stub cargo that really compiles (the explicit rebuild is the one path that may).
cat > "$CASE11/bin/cargo" <<'STUB'
#!/usr/bin/env bash
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR \
    GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES \
    GIT_PREFIX GIT_SUPER_PREFIX
printf 'cargo %s\n' "$*" >> "${STUB_CARGO_LOG:-/dev/null}"
mkdir -p target/release
for name in tofu-server tofu-engine tofu-sql-authority tofu-manager; do
    printf '#!/bin/sh\n# %s rebuilt in the deploy\n' "$name" > "target/release/$name"
    chmod +x "target/release/$name"
done
STUB
chmod +x "$CASE11/bin/cargo"
run_deploy "$CASE11" --rebuild --skip-frontend
assert_equals "$DEPLOY_RC" "0" "case 11: the rebuild deploy succeeds"
assert_contains "$DEPLOY_OUT" "REBUILT FROM SOURCE (--rebuild)" "case 11: it says out loud that it compiled"
SLOT11="$(current_slot "$CASE11")"
assert_equals "$(receipt_field "$SLOT11" build.provider)" "deploy-inline-cargo" \
    "case 11: the receipt records an in-deploy build, not an audited one"
assert_equals "$(receipt_field "$SLOT11" build.reused)" "false" "case 11: the receipt does not claim a reuse"
SHOW11="$(bash "$CASE11/project/scripts/deploy_receipt.sh" show --release-dir "$SLOT11" 2>&1)"
assert_contains "$SHOW11" "bytes built in this deploy by deploy-inline-cargo" \
    "case 11: 'show' cannot be mistaken for an audited build"

printf '\n== case 11b: --no-build publishes the disk bytes a verified receipt covers ==\n'
CASE11B="$(clone_fixture "$CASE1" case11b)"
# The audit rule: `--no-build` may only publish bytes a VERIFIED receipt covers.
# So the fixture mints one the way an operator does — the shipped builder, in the
# clone's own tree — and the case then checks that the deploy published exactly
# those bytes and said where they came from. (Case 11d checks the refusal when
# that receipt is absent, which is the half the audit was about.)
install_building_cargo "$CASE11B"
build_receipt "$CASE11B" case11b >/dev/null || exit 1
run_deploy "$CASE11B" --no-build --skip-frontend
assert_equals "$DEPLOY_RC" "0" "case 11b: --no-build succeeds"
assert_contains "$DEPLOY_OUT" "PREBUILT (--no-build)" "case 11b: it says it published what was on disk"
assert_contains "$DEPLOY_OUT" "Byte binding verified" "case 11b: it reports the byte binding the receipt carries"
assert_file_absent "$CASE11B/cargo.log" "case 11b: it did not compile"
SLOT11B="$(current_slot "$CASE11B")"
assert_equals "$(receipt_field "$SLOT11B" build.provider)" "prebuilt-on-disk" \
    "case 11b: the receipt records the on-disk provider"
assert_equals "$(receipt_field "$SLOT11B" build.reused)" "false" \
    "case 11b: an on-disk publish is not an audited reuse"
assert_equals "$(receipt_field "$SLOT11B" build.verified)" "true" \
    "case 11b: the receipt records that the bytes were bound to the tree"
assert_equals "$(receipt_field "$SLOT11B" build.artifacts.1.sha256)" "$AUDITED_ENGINE_SHA" \
    "case 11b: it published the engine that was on disk"
SHOW11B="$(bash "$CASE11B/project/scripts/deploy_receipt.sh" show --release-dir "$SLOT11B" 2>&1)"
assert_contains "$SHOW11B" "bytes taken from target/release with no build receipt" \
    "case 11b: 'show' cannot present an on-disk publish as an audited build"

printf '\n== case 11d: --no-build refuses bytes no verified receipt covers ==\n'
# The 2026-12-13 shape: `target/release` held binaries whose digests appeared in
# no receipt, and the deploy published them anyway. Publishes nothing now.
CASE11D="$(clone_fixture "$CASE1" case11d)"
run_deploy "$CASE11D" --no-build --skip-frontend
assert_refused "$CASE11D" "33" "artifact-unreceipted" "case 11d"
assert_contains "$DEPLOY_OUT" "no build receipt in" "case 11d: it says no receipt covers those bytes"
assert_contains "$DEPLOY_OUT" "sha256" "case 11d: the refusal names the digest it could not account for"

printf '\n== case 11c: --no-build with nothing on disk refuses ==\n'
CASE11C="$(clone_fixture "$CASE1" case11c)"
rm -f "$CASE11C/project/target/release/tofu-manager"
run_deploy "$CASE11C" --no-build --skip-frontend
assert_refused "$CASE11C" "24" "build-artifact-mismatch" "case 11c"
assert_contains "$DEPLOY_OUT" "--no-build was given but this deploy has nothing to publish" \
    "case 11c: it says the mode has nothing to publish"

printf '\n== case 10b: --no-build contradicts --reuse-build and --rebuild ==\n'
run_deploy "$CASE1" --no-build --reuse-build "$RECEIPT1" --skip-frontend
assert_equals "$DEPLOY_RC" "2" "case 10b: --no-build + --reuse-build is a usage error"
assert_contains "$DEPLOY_OUT" "contradict each other" "case 10b: it says why"
run_deploy "$CASE1" --no-build --rebuild --skip-frontend
assert_equals "$DEPLOY_RC" "2" "case 10b: --no-build + --rebuild is a usage error"

# ════════════════════════════════════════════════════════════════════════════
# case 12: editing the receipt cannot make other bytes look audited
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 12: a receipt edited to describe other bytes still refuses ==\n'
CASE12="$(clone_fixture "$CASE1" case12)"
RECEIPT12="$RECEIPTS/case12.json"
cp "$RECEIPT1" "$RECEIPT12"
printf 'a different engine entirely\n' >> "$CASE12/project/target/release/tofu-engine"
node -e '
const fs = require("node:fs");
const file = process.argv[1];
const doc = JSON.parse(fs.readFileSync(file, "utf8"));
doc.artifacts.find((entry) => entry.role === "engine").sha256 = "0".repeat(64);
fs.writeFileSync(file, `${JSON.stringify(doc, null, 2)}\n`);
' "$RECEIPT12"
run_deploy "$CASE12" --reuse-build "$RECEIPT12" --skip-frontend
assert_refused "$CASE12" "24" "build-artifact-mismatch" "case 12"
assert_contains "$DEPLOY_OUT" "the audited bytes are not these bytes" "case 12: it says why the claim fails"

# ════════════════════════════════════════════════════════════════════════════
# case 12b: THE AUDIT'S GATE — a receipt that never bound its bytes to a tree
#
# Every document in the 2026-12-13 receipts agreed with every other document, so
# no gate could see that `target/release` held two tree states. The receipt now
# carries the measurement (`verified`), and a receipt without it is not
# publishable — the deploy must not fall back on "the digests line up".
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 12b: a receipt that did not bind its bytes is not publishable ==\n'
CASE12B="$(clone_fixture "$CASE1" case12b)"
RECEIPT12B="$RECEIPTS/case12b.json"
cp "$RECEIPT1" "$RECEIPT12B"
node -e '
const fs = require("node:fs");
const file = process.argv[1];
const doc = JSON.parse(fs.readFileSync(file, "utf8"));
doc.verified = false;
doc.verification.failures = [{
  reason: "literal-absent",
  role: "server",
  literal: "the audited bytes are not these bytes",
  detail: "a stale binary that kept every digest",
}];
fs.writeFileSync(file, `${JSON.stringify(doc, null, 2)}\n`);
' "$RECEIPT12B"
run_deploy "$CASE12B" --reuse-build "$RECEIPT12B" --skip-frontend
assert_refused "$CASE12B" "34" "build-literals-unverified" "case 12b"
assert_contains "$DEPLOY_OUT" "literal-absent" "case 12b: it names the recorded reason"
assert_contains "$DEPLOY_OUT" "a stale binary that kept every digest" \
    "case 12b: it repeats what the audited build measured"

# ════════════════════════════════════════════════════════════════════════════
# case 12c: the receipt CLAIMS verified=true, and the gate re-checks the claim
#           against the bytes it is about to publish
#
# The claim is not taken on trust: the recorded literal is looked for in the file
# that is about to be published. Editing one into place (or publishing other
# bytes than the ones the receipt described) is caught here by name.
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 12c: a verified receipt is re-checked against the bytes ==\n'
CASE12C="$(clone_fixture "$CASE1" case12c)"
RECEIPT12C="$RECEIPTS/case12c.json"
cp "$RECEIPT1" "$RECEIPT12C"
node -e '
const fs = require("node:fs");
const file = process.argv[1];
const doc = JSON.parse(fs.readFileSync(file, "utf8"));
doc.verified = true;
doc.verification.workspacePresent = true;
doc.verification.failures = [];
doc.verification.binaries = doc.artifacts
  .filter((entry) => (entry.kind || "file") === "file")
  .map((entry) => ({
    role: entry.role,
    path: entry.path,
    sha256: entry.sha256,
    literalStatus: "present",
    literalScope: "own",
    literals: [{
      literal: "the audited bytes are not these bytes",
      revision: doc.sourceRevision,
      file: "packages/tofu-manager/src/http.rs",
      present: true,
    }],
  }));
fs.writeFileSync(file, `${JSON.stringify(doc, null, 2)}\n`);
' "$RECEIPT12C"
run_deploy "$CASE12C" --reuse-build "$RECEIPT12C" --skip-frontend
assert_refused "$CASE12C" "34" "build-literals-unverified" "case 12c"
assert_contains "$DEPLOY_OUT" "the audited bytes are not these bytes" \
    "case 12c: the refusal names the literal that is not in the bytes"
assert_contains "$DEPLOY_OUT" "packages/tofu-manager/src/http.rs" \
    "case 12c: it names the file the receipt attributed it to"

# ════════════════════════════════════════════════════════════════════════════
# case 13: a deploy receipt cannot be confirmed while its own provenance names
#          other bytes (the deploy records the block before it restarts, so a
#          mismatch here is a contradiction, not a missing measurement)
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 13: confirm refuses provenance for other bytes ==\n'
CASE13="$(clone_fixture "$CASE1" case13)"
run_deploy "$CASE13" --reuse-build "$RECEIPT1" --skip-frontend
assert_equals "$DEPLOY_RC" "0" "case 13: the fixture deploy verifies first"
SLOT13="$(current_slot "$CASE13")"
PUBLISHED13="$(receipt_field "$SLOT13" serverSha256)"
node -e '
const fs = require("node:fs");
const file = process.argv[1];
const doc = JSON.parse(fs.readFileSync(file, "utf8"));
doc.build.artifacts.find((entry) => entry.role === "server").sha256 = "1".repeat(64);
fs.writeFileSync(file, `${JSON.stringify(doc, null, 2)}\n`);
' "$SLOT13/deploy-receipt.json"
CONFIRM13_RC=0
CONFIRM13="$(bash "$CASE13/project/scripts/deploy_receipt.sh" confirm --release-dir "$SLOT13" \
    --live-digest "$PUBLISHED13" --detail "hand confirm" 2>&1)" || CONFIRM13_RC=$?
assert_equals "$CONFIRM13_RC" "7" "case 13: confirm refuses with exit 7"
assert_contains "$CONFIRM13" "build-artifact-mismatch" "case 13: it names the contradiction"
assert_equals "$(receipt_field "$SLOT13" state)" "verified" \
    "case 13: the refusal did not rewrite the receipt"

# ═══════════════════════════════════════════
# case 14: THE TREE MOVED WHILE THE BUILD COMPILED
#
# The measured 2026-12-13 defect: the build STARTED on `be80504f6`, `e1c01141f`
# landed at 20:31:23 while cargo was still running, and the receipt was stamped
# with the HEAD of the moment it was written — so the receipt named the landing.
# No gate could catch it, because `sourceRevision` and HEAD both said
# `e1c01141f`; a `dev-host` literal probing 0 was the only clue that the bytes
# came from the older tree.
#
# The receipt now carries both readings, and this case drives the refusal with a
# build whose stub cargo LANDS A COMMIT mid-compile. The checkout is then reset
# back onto the built tree — the only shape where the movement flag is the last
# line of defence, because every other checkout trips the revision comparison
# (case 2) first — and the deploy must still refuse: a build that read two trees
# cannot publish as one, however well the digests line up.
# ═══════════════════════════════════════════
printf '\n== case 14: HEAD moved while the audited build compiled ==\n'
CASE14="$(new_fixture case14)"
BUILT14="$(git -C "$CASE14/project" rev-parse HEAD)"
RECEIPT14="$(build_receipt "$CASE14" case14 "a landing that moved HEAD mid-build")" || true
LANDED14="$(git -C "$CASE14/project" rev-parse HEAD)"
assert_not_equals "$LANDED14" "$BUILT14" "case 14: the stub landed a commit mid-build (setup check)"
assert_equals "$(node -e 'process.stdout.write(String(require(process.argv[1]).sourceMovedDuringBuild))' "$RECEIPT14" 2>/dev/null)" \
    "true" "case 14: the receipt records that the tree moved"
assert_equals "$(node -e 'process.stdout.write(String(require(process.argv[1]).sourceRevision))' "$RECEIPT14" 2>/dev/null)" \
    "$BUILT14" "case 14: the receipt names the tree the bytes came from, not the landing"
assert_equals "$(node -e 'process.stdout.write(String(require(process.argv[1]).headAtStart))' "$RECEIPT14" 2>/dev/null)" \
    "$BUILT14" "case 14: headAtStart records the pre-compile HEAD"
assert_equals "$(node -e 'process.stdout.write(String(require(process.argv[1]).headAtFinish))' "$RECEIPT14" 2>/dev/null)" \
    "$LANDED14" "case 14: headAtFinish records the HEAD the build ended on"
# Throwaway fixture: this reset destroys nothing anyone else can see.
git -C "$CASE14/project" -c user.email=test@example.invalid -c user.name=TofuTest \
    -c commit.gpgsign=false reset --hard --quiet "$BUILT14"
assert_equals "$(git -C "$CASE14/project" rev-parse HEAD)" "$BUILT14" \
    "case 14: the checkout is back on the built tree (setup check)"
run_deploy "$CASE14" --reuse-build "$RECEIPT14" --skip-frontend
assert_refused "$CASE14" "32" "build-source-moved" "case 14"
assert_contains "$DEPLOY_OUT" "the tree moved while this build compiled" \
    "case 14: it says the tree moved under the build"
assert_contains "$DEPLOY_OUT" "${BUILT14:0:12}" "case 14: it names the tree the build started from"
assert_contains "$DEPLOY_OUT" "${LANDED14:0:12}" "case 14: it names the tree the build ended on"
assert_contains "$DEPLOY_OUT" "rebuild from the tree you mean to publish" \
    "case 14: it says what to do instead"

# ════════════════════════════════════════════════════════════════════════════
# case 15: a receipt written before the movement was measurable
#
# Receipts from the old builder cannot prove the tree held still — that is the
# defect, not a formatting gap — so they are refused by name (22) with the
# command that replaces them, instead of being trusted on the strength of
# `sourceRevision` alone.
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 15: a receipt without the movement readings ==\n'
CASE15="$(clone_fixture "$CASE1" case15)"
RECEIPT15="$RECEIPTS/case15.json"
cp "$RECEIPT1" "$RECEIPT15"
mutate_receipt "$RECEIPT15" sourceMovedDuringBuild "<DELETE>"
run_deploy "$CASE15" --reuse-build "$RECEIPT15" --skip-frontend
assert_refused "$CASE15" "22" "build-receipt-incomplete" "case 15"
assert_contains "$DEPLOY_OUT" "sourceMovedDuringBuild" "case 15: it names the field it cannot reason without"
assert_contains "$DEPLOY_OUT" "./scripts/build_release_binaries.sh" \
    "case 15: it says which command writes the field"

# ════════════════════════════════════════════════════════
# case 16: provenance refuses a build block that admits the tree moved
#
# `deploy_local.sh` refuses such a receipt before it publishes (case 14), but
# `deploy_receipt.sh provenance` also takes a block from wherever the caller got
# it. The same statement must be refused there, or a future caller that forgets
# the gate can still attach a two-tree build to a release.
# ════════════════════════════════════════════════════════
printf '\n== case 16: provenance refuses a build block that says the tree moved ==\n'
SLOT1="$(current_slot "$CASE1")"
MOVED16="$(node -e '
const fs = require("node:fs");
const doc = JSON.parse(fs.readFileSync(process.argv[1], "utf8"));
const build = { ...doc.build };
build.sourceMovedDuringBuild = true;
build.headAtStart = "be80504f6a1b2c3d4e5f60718293a4b5c6d7e8f9";
build.headAtFinish = build.sourceRevision || "e1c01141f6ecac6e19204458d10ad601b059156a";
process.stdout.write(JSON.stringify(build));
' "$SLOT1/deploy-receipt.json")"
PROV16_RC=0
PROV16="$(DEPLOY_RECEIPT_BUILD="$MOVED16" bash "$CASE1/project/scripts/deploy_receipt.sh" provenance \
    --release-dir "$SLOT1" 2>&1)" || PROV16_RC=$?
assert_equals "$PROV16_RC" "7" "case 16: provenance refuses a moved build block with exit 7"
assert_contains "$PROV16" "build-source-moved" "case 16: it names the movement"
assert_contains "$PROV16" "belong to no single tree" "case 16: it says why those bytes cannot be attributed"
assert_equals "$(receipt_field "$SLOT1" build.sourceMovedDuringBuild)" "false" \
    "case 16: the refusal recorded nothing"

# ════════════════════════════════════════════════════════════════════════════
# case 17: exported GIT_DIR/GIT_WORK_TREE pointing at an external canary repo
# must NEVER pollute the canary repo (regression for e6404e281)
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 17: external GIT_* overrides never pollute canary repo ==\n'
CANARY17="$ROOT/canary17"
mkdir -p "$CANARY17"
clean_git -C "$CANARY17" init -q
printf 'canary base\n' > "$CANARY17/canary.txt"
clean_git -C "$CANARY17" add -A
clean_git -C "$CANARY17" -c user.email=canary@example.invalid -c user.name=Canary \
    -c commit.gpgsign=false commit -q -m "canary base"
printf 'canary dirty edit\n' > "$CANARY17/dirty.txt"
CANARY17_HEAD_BEFORE="$(clean_git -C "$CANARY17" rev-parse HEAD)"
CANARY17_STATUS_BEFORE="$(clean_git -C "$CANARY17" status --porcelain)"
CASE17="$(
    GIT_DIR="$CANARY17/.git" \
    GIT_WORK_TREE="$CANARY17" \
    GIT_INDEX_FILE="$CANARY17/.git/index" \
    GIT_COMMON_DIR="$CANARY17/.git" \
    GIT_OBJECT_DIRECTORY="$CANARY17/.git/objects" \
    GIT_ALTERNATE_OBJECT_DIRECTORIES="$CANARY17/.git/objects" \
        new_fixture case17
)"
REV17_BEFORE="$(clean_git -C "$CASE17/project" rev-parse HEAD)"
CASE17_RC=0
(
    export GIT_DIR="$CANARY17/.git"
    export GIT_WORK_TREE="$CANARY17"
    export GIT_INDEX_FILE="$CANARY17/.git/index"
    export GIT_COMMON_DIR="$CANARY17/.git"
    export GIT_OBJECT_DIRECTORY="$CANARY17/.git/objects"
    export GIT_ALTERNATE_OBJECT_DIRECTORIES="$CANARY17/.git/objects"
    cd "$CASE17/project" || exit 1
    STUB_CARGO_LOG="$CASE17/cargo.log" \
        STUB_CARGO_LAND="canary isolation mid-build landing" \
        "$CASE17/bin/cargo" build --release
) || CASE17_RC=$?
REV17_AFTER="$(clean_git -C "$CASE17/project" rev-parse HEAD)"
assert_equals "$CASE17_RC" "0" "case 17: stub cargo STUB_CARGO_LAND succeeds under external GIT_* vars"
if [ "$REV17_AFTER" != "$REV17_BEFORE" ]; then
    ok "case 17: STUB_CARGO_LAND committed inside the throwaway fixture"
else
    bad "case 17: expected fixture HEAD to advance from $REV17_BEFORE"
fi
assert_equals "$(clean_git -C "$CANARY17" rev-parse HEAD)" "$CANARY17_HEAD_BEFORE" \
    "case 17: external canary HEAD is untouched"
assert_equals "$(clean_git -C "$CANARY17" rev-list --count HEAD)" "1" \
    "case 17: external canary gained zero commits"
assert_equals "$(clean_git -C "$CANARY17" status --porcelain)" "$CANARY17_STATUS_BEFORE" \
    "case 17: external canary working tree & index are untouched"

printf '\n== summary ==\n'
printf '%s passed, %s failed\n' "$PASSED" "$FAILED"
[ "$FAILED" -eq 0 ] || exit 1
