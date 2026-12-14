#!/usr/bin/env bash
# A build receipt must name the tree the BYTES WERE COMPILED FROM, not the tree
# the repository happens to hold when the receipt is WRITTEN.
#
# The measured defect (2026-12-13): a release build started at 20:28:24 from
# `be80504f6`, and `e1c01141f` landed on main at 20:31:23 — while cargo was
# still running. The receipt was stamped with `git rev-parse HEAD` at
# RECEIPT-WRITING TIME (`scripts/build_release_binaries.sh:151`), so it named
# `e1c01141f` while every byte in it came from `be80504f6`. Nothing refused it:
# the deploy's `--reuse-build` gate compares the receipt's revision with HEAD,
# and both said `e1c01141f`. It was caught only because a literal unique to the
# newer commit (`dev-host`) probed 0 in the "new" binaries — an accident, not a
# check.
#
# This file drives the SHIPPED builder against a throwaway git project with a
# stub `cargo` on PATH (the only seam: the builder runs `cargo` from the plan)
# that LANDS A COMMIT while it "compiles". That is the concurrent landing, in
# the exact shape it happened, without a real 146 s compile. The cases assert:
#
#   case 1  HEAD held still -> `sourceRevision` is HEAD, `headAtStart` and
#           `headAtFinish` are both recorded and equal, and
#           `sourceMovedDuringBuild` is false;
#   case 2  HEAD moved mid-build -> `sourceRevision` is the revision the build
#           STARTED from (the tree the bytes came from, never the one that
#           landed during it), `headAtStart`/`headAtFinish` name both, and
#           `sourceMovedDuringBuild` is true so no consumer can publish it as a
#           build of a tree that held still;
#   case 2b the receipt FILE is keyed by the START revision, so a tree that
#           arrived mid-build can never take the receipt's name;
#   case 3  `--no-build` (re-measuring an existing build) reports the same two
#           readings and `sourceMovedDuringBuild: false` when nothing moved;
#   case 4  a moved build still WRITES its receipt (the bytes are worth
#           inspecting) and the builder says so on stderr instead of exiting 0
#           silently.
#
# Run it with one command:
#
#   bash tests/build_receipt_source_tree.test.sh
#
# To prove the cases are red against the pre-change builder (it stamps the
# receipt with the HEAD of the moment it writes, so case 2 names the landing):
#
#   OLD="$(mktemp -d)"
#   git show e1c01141f:scripts/build_release_binaries.sh > "$OLD/build_release_binaries.sh"
#   BUILD_RELEASE_OVERRIDE="$OLD/build_release_binaries.sh" \
#       bash tests/build_receipt_source_tree.test.sh
set -uo pipefail

# Strip inherited Git repository-override variables so throwaway fixture repos
# can never redirect git init/add/commit into an external checkout (e.g. when
# invoked from a git hook or rebase --exec where GIT_DIR/GIT_WORK_TREE are set).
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
# Overridable for the same reason as in tests/deploy_local_reuse_build.test.sh:
# the red-before run must be able to hand the fixture an older builder while
# every assertion stays current.
BUILD_RELEASE_SRC="${BUILD_RELEASE_OVERRIDE:-$REPO_SCRIPTS/build_release_binaries.sh}"

PASSED=0
FAILED=0
ROOT="$(mktemp -d "${TMPDIR:-/tmp}/tofu-build-source.XXXXXX")"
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

assert_contains() { # haystack needle label
    case "$1" in
        *"$2"*) ok "$3" ;;
        *)
            bad "$3 — '$(printf '%s' "$1" | tr '\n' ' ' | cut -c1-400)' does not contain '$2'"
            ;;
    esac
}

# ── reading the receipt ─────────────────────────────────────────────────────
receipt_field() { # receipt-file dotted.path -> value ("" when absent)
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
' "$1" "$2" 2>/dev/null
}

head_of() { # project-dir
    clean_git -C "$1" rev-parse HEAD 2>/dev/null || true
}

commit_in() { # project-dir message [file-to-touch]
    local dir="$1" message="$2" file="${3:-labeled.txt}"
    printf '%s\n' "$message" >> "$dir/$file"
    clean_git -C "$dir" add -A >/dev/null 2>&1 || true
    clean_git -C "$dir" -c user.email=test@example.invalid -c user.name=TofuTest \
        -c commit.gpgsign=false commit -q -m "$message"
}

# ── the fixture: a throwaway git project with a stub cargo ──────────────────
# Nothing here builds a real crate: the builder reads its argv from the shipped
# `deploy_local.sh --print-build-plan`, and `cargo` on PATH is a stub, so the
# only thing under test is which source tree the receipt names.
new_fixture() { # name -> fixture directory
    local name="$1" dir
    dir="$ROOT/$name"
    mkdir -p "$dir/bin" "$dir/tmp" "$dir/project/scripts" "$dir/project/data/releases" "$dir/project/target/release"
    cp "$REPO_SCRIPTS/deploy_local.sh" "$dir/project/scripts/deploy_local.sh"
    cp "$BUILD_RELEASE_SRC" "$dir/project/scripts/build_release_binaries.sh"
    cp "$REPO_SCRIPTS/frontend_bundle_digest.mjs" "$dir/project/scripts/frontend_bundle_digest.mjs"
    cp "$REPO_SCRIPTS/release_build_verify.cjs" "$dir/project/scripts/release_build_verify.cjs"
    chmod +x "$dir/project/scripts/deploy_local.sh" "$dir/project/scripts/build_release_binaries.sh"

    # The concurrent-landing hook: `STUB_CARGO_LAND` makes the "compiler" land a
    # commit while the build is running — the event that misnamed the receipt.
    cat > "$dir/bin/cargo" <<'STUB'
#!/usr/bin/env bash
set -u
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR \
    GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES \
    GIT_PREFIX GIT_SUPER_PREFIX
if [ -n "${STUB_CARGO_LOG:-}" ]; then
    printf 'cargo %s\n' "$*" >> "$STUB_CARGO_LOG"
fi
case "$*" in
    *--version*) printf 'cargo 1.100.0 (stub)\n'; exit 0 ;;
esac
mkdir -p target/release
for name in tofu-server tofu-engine tofu-sql-authority tofu-manager; do
    printf '#!/bin/sh\n# %s produced by the build-receipt source-tree test stub\n' "$name" \
        > "target/release/$name"
    chmod +x "target/release/$name"
done
if [ -n "${STUB_CARGO_LAND:-}" ]; then
    top="$(git rev-parse --show-toplevel 2>/dev/null || true)"
    here="$(pwd -P)"
    if [ "$top" != "$here" ]; then
        printf 'stub cargo: refusing STUB_CARGO_LAND outside fixture repo (top=%s cwd=%s)\n' "$top" "$here" >&2
        exit 98
    fi
    printf 'a landing that arrived while cargo was compiling\n' >> landing.txt
    git add -A >/dev/null 2>&1 || true
    git -c user.email=test@example.invalid -c user.name=TofuTest \
        -c commit.gpgsign=false commit -q -m "concurrent landing: ${STUB_CARGO_LAND}"
    if [ -n "${STUB_CARGO_LAND_LOG:-}" ]; then
        git rev-parse HEAD >> "$STUB_CARGO_LAND_LOG"
    fi
fi
STUB
    chmod +x "$dir/bin/cargo"

    # rustc is only asked for its version by the receipt; a stub keeps the
    # fixture independent of the host toolchain.
    cat > "$dir/bin/rustc" <<'STUB'
#!/usr/bin/env bash
printf 'rustc 1.100.0 (stub)\n'
STUB
    chmod +x "$dir/bin/rustc"

    printf 'source tree one\n' > "$dir/project/labeled.txt"
    clean_git -C "$dir/project" init -q
    clean_git -C "$dir/project" add -A
    clean_git -C "$dir/project" -c user.email=test@example.invalid -c user.name=TofuTest \
        -c commit.gpgsign=false commit -q -m "fixture base"
    install_frontend_bundle "$dir/project"
    printf '%s\n' "$dir"
}

# The builder refuses to write a receipt for a release whose frontend bundle is
# absent (exit 4), so the fixture carries a minimal servable one.
install_frontend_bundle() { # project-dir
    node -e '
const fs = require("node:fs");
const path = require("node:path");
const vite = path.join(process.argv[1], "static", "vite");
fs.mkdirSync(path.join(vite, "assets"), { recursive: true });
fs.writeFileSync(path.join(vite, "assets", "main-fixture.js"), `/* entry chunk */\nexport default "${"x".repeat(1200)}";\n`);
fs.writeFileSync(path.join(vite, "assets", "main-fixture.css"), "body{margin:0}\n");
const manifest = {
  "frontend/src/main.ts": { file: "assets/main-fixture.js", isEntry: true, css: ["assets/main-fixture.css"] },
};
fs.writeFileSync(path.join(vite, "manifest.json"), `${JSON.stringify(manifest, null, 2)}\n`);
' "$1"
}

# Run the shipped builder. `land` is the hook: when non-empty the stub cargo
# lands a commit mid-build.
run_builder() { # fixture-dir label [builder args...] -> sets BUILD_RC, BUILD_OUT, BUILD_RECEIPT, BUILD_ERR
    local dir="$1" label="$2"; shift 2
    local land="$label"
    BUILD_RC=0
    BUILD_ERR="$dir/build.log"
    BUILD_OUT="$(
        cd "$dir" || exit 1
        PATH="$dir/bin:$PATH" TMPDIR="$dir/tmp" \
            STUB_CARGO_LOG="$dir/cargo.log" \
            STUB_CARGO_LAND="$land" \
            STUB_CARGO_LAND_LOG="$dir/landing.log" \
            bash "$dir/project/scripts/build_release_binaries.sh" \
                --project "$dir/project" --release-root "$dir/project/data/releases" "$@" 2>"$BUILD_ERR"
    )" || BUILD_RC=$?
    BUILD_RECEIPT="$(printf '%s\n' "$BUILD_OUT" | tail -1)"
    printf '%s\n' "$BUILD_OUT" > "$dir/build.out"
    cat "$BUILD_ERR" "$dir/build.out" > "$dir/build.all" 2>/dev/null || : > "$dir/build.all"
}

# ════════════════════════════════════════════════════════════════════════════
# case 1: HEAD held still — the ordinary build
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 1: HEAD held still ==\n'
CASE1="$(new_fixture case1)"
REV1="$(head_of "$CASE1/project")"
run_builder "$CASE1" ""
assert_equals "$BUILD_RC" "0" "case 1: the builder writes a receipt"
assert_equals "$(head_of "$CASE1/project")" "$REV1" "case 1: nothing moved HEAD in this case (setup check)"
assert_equals "$(receipt_field "$BUILD_RECEIPT" sourceRevision)" "$REV1" \
    "case 1: sourceRevision is the revision the bytes came from"
assert_equals "$(receipt_field "$BUILD_RECEIPT" headAtStart)" "$REV1" \
    "case 1: headAtStart records the pre-compile HEAD"
assert_equals "$(receipt_field "$BUILD_RECEIPT" headAtFinish)" "$REV1" \
    "case 1: headAtFinish records the post-compile HEAD"
assert_equals "$(receipt_field "$BUILD_RECEIPT" sourceMovedDuringBuild)" "false" \
    "case 1: sourceMovedDuringBuild is false for a build that held still"

# ════════════════════════════════════════════════════════════════════════════
# case 2: a landing arrives WHILE cargo is compiling
#
# This is the defect. The build starts from REV2A, the stub "compiler" lands a
# commit (REV2B) before returning, and the receipt is written afterwards. The
# receipt must name REV2A — the tree the bytes were compiled from — and must say
# out loud that the tree moved, because a consumer that only compares
# `sourceRevision` with HEAD (both REV2B in the broken build) cannot tell.
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 2: HEAD moves mid-build ==\n'
CASE2="$(new_fixture case2)"
REV2A="$(head_of "$CASE2/project")"
run_builder "$CASE2" "concurrent landing"
REV2B="$(head_of "$CASE2/project")"
assert_equals "$BUILD_RC" "0" "case 2: a build whose source moved still writes a receipt"
assert_not_equals "$REV2B" "$REV2A" "case 2: the stub landed a commit mid-build (setup check)"
assert_equals "$(cat "$CASE2/landing.log" 2>/dev/null | tail -1)" "$REV2B" \
    "case 2: the landing recorded by the stub is the HEAD the build ended with (setup check)"
assert_not_equals "$(receipt_field "$BUILD_RECEIPT" sourceRevision)" "$REV2B" \
    "case 2: sourceRevision does NOT name the tree that landed during the build"
assert_equals "$(receipt_field "$BUILD_RECEIPT" sourceRevision)" "$REV2A" \
    "case 2: sourceRevision names the tree the bytes were compiled from"
assert_equals "$(receipt_field "$BUILD_RECEIPT" headAtStart)" "$REV2A" \
    "case 2: headAtStart names the pre-compile HEAD"
assert_equals "$(receipt_field "$BUILD_RECEIPT" headAtFinish)" "$REV2B" \
    "case 2: headAtFinish names the HEAD the build ended with"
assert_equals "$(receipt_field "$BUILD_RECEIPT" sourceMovedDuringBuild)" "true" \
    "case 2: sourceMovedDuringBuild is true, so no consumer can read it as a still tree"

# case 2b: the receipt's NAME is keyed by the start revision too, so a receipt
# for these bytes can never masquerade as a receipt for the tree that landed.
printf '\n== case 2b: the receipt file is keyed by the start revision ==\n'
assert_contains "$(basename "$BUILD_RECEIPT")" "build-${REV2A:0:12}-" \
    "case 2b: the receipt file is keyed by the tree the bytes came from"
case "$(basename "$BUILD_RECEIPT")" in
    *"${REV2B:0:12}"*) bad "case 2b: the receipt file is keyed by the landing instead of the built tree" ;;
    *) ok "case 2b: the receipt file is not keyed by the landing" ;;
esac

# case 2c: the builder says so on stderr. A moved build is still a build (its
# bytes are worth inspecting), so it writes the receipt — but never silently.
printf '\n== case 2c: the builder says out loud that the source moved ==\n'
assert_contains "$(tr 'A-Z' 'a-z' < "$CASE2/build.all" 2>/dev/null)" "moved during this build" \
    "case 2c: the build log names the source movement"
assert_contains "$(cat "$CASE2/build.all" 2>/dev/null)" "$REV2A" \
    "case 2c: the build log names the revision the build started from"
assert_contains "$(cat "$CASE2/build.all" 2>/dev/null)" "$REV2B" \
    "case 2c: the build log names the revision that landed while it compiled"

# ════════════════════════════════════════════════════════════════════════════
# case 3: --no-build re-measures an existing build and reports both readings
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 3: --no-build reports both readings ==\n'
CASE3="$(new_fixture case3)"
REV3="$(head_of "$CASE3/project")"
# The artifacts have to exist first: `--no-build` re-measures a build that
# already happened, and refuses (exit 4) when there is nothing on disk.
run_builder "$CASE3" ""
assert_equals "$BUILD_RC" "0" "case 3: the fixture build that --no-build re-measures succeeds"
run_builder "$CASE3" "" --no-build
assert_equals "$BUILD_RC" "0" "case 3: --no-build writes a receipt"
assert_equals "$(receipt_field "$BUILD_RECEIPT" sourceRevision)" "$REV3" \
    "case 3: --no-build names HEAD as the source"
assert_equals "$(receipt_field "$BUILD_RECEIPT" headAtStart)" "$REV3" \
    "case 3: --no-build records headAtStart"
assert_equals "$(receipt_field "$BUILD_RECEIPT" headAtFinish)" "$REV3" \
    "case 3: --no-build records headAtFinish"
assert_equals "$(receipt_field "$BUILD_RECEIPT" sourceMovedDuringBuild)" "false" \
    "case 3: --no-build on a still tree says nothing moved"

# ════════════════════════════════════════════════════════════════════════════
# case 4: exported GIT_DIR/GIT_WORK_TREE pointing at an external canary repo
# must NEVER leak commits or staging into the canary repo
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 4: external GIT_* overrides never pollute canary repo ==\n'
CANARY4="$ROOT/canary4"
mkdir -p "$CANARY4"
clean_git -C "$CANARY4" init -q
printf 'canary base\n' > "$CANARY4/canary.txt"
clean_git -C "$CANARY4" add -A
clean_git -C "$CANARY4" -c user.email=canary@example.invalid -c user.name=Canary \
    -c commit.gpgsign=false commit -q -m "canary base"
printf 'canary dirty edit\n' > "$CANARY4/dirty.txt"
CANARY4_HEAD_BEFORE="$(clean_git -C "$CANARY4" rev-parse HEAD)"
CANARY4_STATUS_BEFORE="$(clean_git -C "$CANARY4" status --porcelain)"
CASE4="$(
    GIT_DIR="$CANARY4/.git" \
    GIT_WORK_TREE="$CANARY4" \
    GIT_INDEX_FILE="$CANARY4/.git/index" \
    GIT_COMMON_DIR="$CANARY4/.git" \
    GIT_OBJECT_DIRECTORY="$CANARY4/.git/objects" \
    GIT_ALTERNATE_OBJECT_DIRECTORIES="$CANARY4/.git/objects" \
        new_fixture case4
)"
REV4A="$(head_of "$CASE4/project")"
CASE4_RC=0
(
    export GIT_DIR="$CANARY4/.git"
    export GIT_WORK_TREE="$CANARY4"
    export GIT_INDEX_FILE="$CANARY4/.git/index"
    export GIT_COMMON_DIR="$CANARY4/.git"
    export GIT_OBJECT_DIRECTORY="$CANARY4/.git/objects"
    export GIT_ALTERNATE_OBJECT_DIRECTORIES="$CANARY4/.git/objects"
    cd "$CASE4" || exit 1
    PATH="$CASE4/bin:$PATH" TMPDIR="$CASE4/tmp" \
        STUB_CARGO_LOG="$CASE4/cargo.log" \
        STUB_CARGO_LAND="canary isolation landing" \
        STUB_CARGO_LAND_LOG="$CASE4/landing.log" \
        bash "$CASE4/project/scripts/build_release_binaries.sh" \
            --project "$CASE4/project" --release-root "$CASE4/project/data/releases" >/dev/null 2>&1
) || CASE4_RC=$?
REV4B="$(head_of "$CASE4/project")"
assert_equals "$CASE4_RC" "0" "case 4: builder succeeds even under exported external GIT_* vars"
assert_not_equals "$REV4B" "$REV4A" "case 4: STUB_CARGO_LAND moved the throwaway fixture HEAD"
assert_equals "$(clean_git -C "$CANARY4" rev-parse HEAD)" "$CANARY4_HEAD_BEFORE" \
    "case 4: external canary HEAD is untouched"
assert_equals "$(clean_git -C "$CANARY4" rev-list --count HEAD)" "1" \
    "case 4: external canary gained zero commits"
assert_equals "$(clean_git -C "$CANARY4" status --porcelain)" "$CANARY4_STATUS_BEFORE" \
    "case 4: external canary working tree & index are untouched"

printf '\n== summary ==\n'
printf '%s passed, %s failed\n' "$PASSED" "$FAILED"
[ "$FAILED" -eq 0 ] || exit 1
