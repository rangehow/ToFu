#!/usr/bin/env bash
# A release build must PROVE its bytes came from the tree its receipt names — and
# a binary that cannot prove it must not be published.
#
# The measured defect (2026-12-13 audit of the 22:15 release): `target/release`
# held binaries from at least two tree states. `tofu-server` was missing the
# literals `e1c01141f` introduced (stale), while `tofu-manager` carried code from
# a later tree, and `engine`, `sql-authority` and `dist/static` came from a
# third. Every gate passed, because every gate compared DOCUMENTS: the receipt's
# `sourceRevision`, the artifacts' sha256, the command line. Nothing compared the
# bytes to the source, so "built from this tree" was an assertion and not a
# measurement.
#
# This file drives the shipped builder and the shipped byte-binding module
# against a throwaway git workspace whose `cargo` is a stub (the only seam: the
# builder runs the plan's `cargo`). The stub "compiles" by writing an ELF-magic
# file whose contents are the prose literals of the source it claims to have
# compiled, so a build can be made either HONEST (its bytes carry its tree's
# literals) or STALE (its bytes carry an older tree's literals — the audit's
# shape, with every digest and every revision still agreeing). The cases assert:
#
#   case A  an honest build is `verified: true`: the literals derived from this
#           history are present in the bytes, and the receipt carries them so a
#           reader can re-check the claim later;
#   case B  a STALE build exits 7 and writes `verified: false` naming the
#           literal, the file and the revision that introduced it — those bytes
#           are not the compilation of the receipt's own tree;
#   case C  a build that leaves a cargo incremental session behind exits 6 and
#           writes no receipt: its object code was reused across tree states;
#   case D  the derivation is deterministic (same tree -> same literals), so a
#           receipt's claim can be re-derived and re-checked by anyone, and each
#           role's literals come from that role's OWN package.
#
# Run it with one command:
#
#   bash tests/release_build_binding.test.sh
set -uo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd -P)"
REPO_SCRIPTS="$REPO/scripts"

PASSED=0
FAILED=0
ROOT="$(mktemp -d "${TMPDIR:-/tmp}/tofu-build-binding.XXXXXX")"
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

assert_contains() { # haystack needle label
    case "$1" in
        *"$2"*) ok "$3" ;;
        *)
            bad "$3 — '$(printf '%s' "$1" | tr '\n' ' ' | cut -c1-400)' does not contain '$2'"
            ;;
    esac
}

assert_absent() { # haystack needle label
    case "$1" in
        *"$2"*) bad "$3 — found '$2' in '$(printf '%s' "$1" | tr '\n' ' ' | cut -c1-300)'" ;;
        *) ok "$3" ;;
    esac
}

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

json_field() { # json-text dotted.path -> value ("" when absent)
    # `derive` prints a pretty-printed document, so a whole-document substring
    # cannot express "this ROLE's literals": the same file path appears in other
    # roles' blocks and `"file"`/`"revision"` sit on separate lines. Read the
    # value at the path instead, so the assertion fails when the field changes.
    node -e '
let doc = {};
try { doc = JSON.parse(process.argv[1]); } catch {}
let value = doc;
for (const key of process.argv[2].split(".")) {
  if (value === null || value === undefined) break;
  value = /^[0-9]+$/.test(key) ? value[Number(key)] : value[key];
}
process.stdout.write(value === undefined || value === null ? "" : String(value));
' "$1" "$2" 2>/dev/null
}

head_of() { # project-dir
    git -C "$1" rev-parse HEAD 2>/dev/null || true
}

commit_in() { # project-dir message
    local dir="$1" message="$2"
    git -C "$dir" add -A >/dev/null 2>&1 || true
    git -C "$dir" -c user.email=test@example.invalid -c user.name=TofuTest \
        -c commit.gpgsign=false commit -q -m "$message"
}

# ── the source: prose literals a compiled binary would carry ────────────────
# Every literal is prose of the shape a shipped message takes, because that is
# what survives compilation into rodata instead of being folded away. None is a
# substring of another, so the derivation's overlap filter cannot drop one and
# leave the fixture measuring something it did not mean to.
write_package_source() { # project-dir package literal...
    local dir="$1" package="$2"; shift 2
    local literal
    mkdir -p "$dir/packages/$package/src"
    printf '[package]\nname = "%s"\nversion = "0.1.0"\nedition = "2021"\n' "$package" \
        > "$dir/packages/$package/Cargo.toml"
    {
        printf 'fn main() {\n'
        for literal in "$@"; do
            printf '    let _ = "%s";\n' "$literal"
        done
        printf '    println!("%s");\n}\n' "$package"
    } > "$dir/packages/$package/src/main.rs"
}

# Each call ADDS one literal to each package and commits, so the package's files
# have one introducing revision per literal — which is how the derivation gets
# independent witnesses instead of one hunk repeated.
stage_sources() { # project-dir stage
    local dir="$1" stage="$2"
    case "$stage" in
        1)
            write_package_source "$dir" alpha \
                "the release build cannot name the tree its bytes came from"
            write_package_source "$dir" beta \
                "the serving slot was published from a tree the build never read"
            ;;
        2)
            write_package_source "$dir" alpha \
                "the release build cannot name the tree its bytes came from" \
                "an artifact that no verified build receipt covers must not be published"
            write_package_source "$dir" beta \
                "the serving slot was published from a tree the build never read" \
                "a static relic that would pass every document comparison ever made"
            ;;
        3)
            write_package_source "$dir" alpha \
                "the release build cannot name the tree its bytes came from" \
                "an artifact that no verified build receipt covers must not be published" \
                "the audited bytes are not these bytes and that is measured not assumed"
            write_package_source "$dir" beta \
                "the serving slot was published from a tree the build never read" \
                "a static relic that would pass every document comparison ever made" \
                "proof that object code came from one source tree and one only"
            ;;
        *)
            printf 'stage_sources: unknown stage %s\n' "$stage" >&2
            return 2
            ;;
    esac
    commit_in "$dir" "stage $stage"
}

# ── the fixture: a git workspace, a stub cargo, and a two-artifact plan ─────
new_fixture() { # name -> fixture directory
    local name="$1" dir
    dir="$ROOT/$name"
    mkdir -p "$dir/bin" "$dir/tmp" "$dir/project/scripts" "$dir/project/data/releases" \
        "$dir/project/target/release"
    cp "$REPO_SCRIPTS/build_release_binaries.sh" "$dir/project/scripts/build_release_binaries.sh"
    cp "$REPO_SCRIPTS/release_build_verify.cjs" "$dir/project/scripts/release_build_verify.cjs"

    cat > "$dir/project/Cargo.toml" <<'TOML'
[workspace]
resolver = "2"
members = ["packages/alpha", "packages/beta"]
TOML

    # A two-artifact plan: the binding is driven without a frontend bundle or a
    # real toolchain. The shipped plan is exercised by
    # tests/build_receipt_source_tree.test.sh and tests/deploy_local_*.test.sh.
    cat > "$dir/project/scripts/deploy_local.sh" <<'PLAN'
#!/usr/bin/env bash
if [ "${1:-}" = "--print-build-plan" ]; then
    cat <<'JSON'
{
  "schema": "tofu.build-plan/v1",
  "provider": "cargo",
  "profile": "release",
  "locked": true,
  "offline": true,
  "targetDir": "target/release",
  "command": "cargo build --release --locked --offline -p alpha --bin alpha -p beta --bin beta",
  "commandArgv": ["cargo", "build", "--release", "--locked", "--offline", "-p", "alpha", "--bin", "alpha", "-p", "beta", "--bin", "beta"],
  "generatedPaths": [],
  "artifacts": [
    {"role": "server", "path": "target/release/alpha", "kind": "file"},
    {"role": "engine", "path": "target/release/beta", "kind": "file"}
  ]
}
JSON
    exit 0
fi
echo "fixture deploy_local.sh implements --print-build-plan only" >&2
exit 2
PLAN
    chmod +x "$dir/project/scripts/deploy_local.sh" "$dir/project/scripts/build_release_binaries.sh"

    # cargo: "compiles" by writing an ELF-magic file whose bytes are the prose
    # literals of a source tree. `STUB_SOURCE=stale` makes it write the frozen
    # literals in `$STUB_STALE_STRINGS` whatever the checkout holds — the audit's
    # stale binary, with the digests, the revision and the command line all still
    # agreeing with the tree.
    cat > "$dir/bin/cargo" <<'STUB'
#!/usr/bin/env bash
set -u
case "$*" in
    *--version*) printf 'cargo 1.100.0 (fixture)\n'; exit 0 ;;
esac
mkdir -p target/release
compile() { # package binary
    local package="$1" binary="$2" source="packages/$1/src/main.rs" strings
    case "${STUB_SOURCE:-current}" in
        stale) strings="$(cat "${STUB_STALE_STRINGS:?}")" ;;
        *) strings="$(sed -n 's/.*= "\(.*\)";/\1/p' "$source")" ;;
    esac
    {
        printf '\177ELF\002\001\001\000\000\000\000\000\000\000\000\000'
        printf '%s\n' "$strings"
    } > "target/release/$binary"
    chmod +x "target/release/$binary"
}
compile alpha alpha
compile beta beta
STUB
    chmod +x "$dir/bin/cargo"

    cat > "$dir/bin/rustc" <<'STUB'
#!/usr/bin/env bash
printf 'rustc 1.100.0 (fixture)\n'
STUB
    chmod +x "$dir/bin/rustc"

    git -C "$dir/project" init -q
    stage_sources "$dir/project" 1
    stage_sources "$dir/project" 2
    stage_sources "$dir/project" 3
    # The stale build's byte content: the first three stages' literals, frozen
    # before a fourth commit adds one more. A stale binary therefore contains
    # every OLDER literal and lacks exactly the NEWEST one — so the refusal has to
    # name that literal and cannot pass by failing everywhere.
    sed -n 's/.*= "\(.*\)";/\1/p' "$dir/project/packages/alpha/src/main.rs" \
        > "$dir/stale-strings.txt"
    sed -n 's/.*= "\(.*\)";/\1/p' "$dir/project/packages/beta/src/main.rs" \
        >> "$dir/stale-strings.txt"
    printf '%s\n' "$dir"
}

run_builder() { # fixture-dir [args...] -> BUILD_RC, BUILD_OUT, BUILD_RECEIPT, ALL
    local dir="$1"; shift
    BUILD_RC=0
    BUILD_OUT="$(
        cd "$dir" || exit 1
        PATH="$dir/bin:$PATH" TMPDIR="$dir/tmp" \
            STUB_SOURCE="${BUILDER_SOURCE:-current}" \
            STUB_STALE_STRINGS="$dir/stale-strings.txt" \
            bash "$dir/project/scripts/build_release_binaries.sh" \
                --project "$dir/project" --release-root "$dir/project/data/releases" "$@" 2>"$dir/build.err"
    )" || BUILD_RC=$?
    BUILD_RECEIPT="$(printf '%s\n' "$BUILD_OUT" | tail -1)"
    ALL="$(cat "$dir/build.err" 2>/dev/null || true)$(printf '%s\n' "$BUILD_OUT")"
}

receipt_count() { # fixture-dir
    find "$1/project/data/releases" -maxdepth 1 -name 'build-*.json' 2>/dev/null | wc -l | tr -d ' '
}

derive_json() { # fixture-dir -> module derive output
    local dir="$1"
    node "$dir/project/scripts/release_build_verify.cjs" derive \
        --project "$dir/project" \
        --plan-json "$(bash "$dir/project/scripts/deploy_local.sh" --print-build-plan)" \
        --revision "$(head_of "$dir/project")" 2>&1
}

BUILDER_SOURCE="current"

# ════════════════════════════════════════════════════════════════════════════
# case A: an honest build proves it
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case A: a build whose bytes carry its tree is verified ==\n'
CASE_A="$(new_fixture caseA)"
run_builder "$CASE_A"
assert_equals "$BUILD_RC" "0" "case A: the builder succeeds"
assert_equals "$(receipt_field "$BUILD_RECEIPT" verified)" "true" "case A: the receipt records verified=true"
assert_equals "$(receipt_field "$BUILD_RECEIPT" verification.workspacePresent)" "true" \
    "case A: the receipt records that the checkout had workspace sources"
assert_equals "$(receipt_field "$BUILD_RECEIPT" verification.binaries.0.literalStatus)" "present" \
    "case A: the server's literals are present in its bytes"
assert_equals "$(receipt_field "$BUILD_RECEIPT" verification.binaries.1.literalStatus)" "present" \
    "case A: the engine's literals are present in its bytes"
assert_equals "$(receipt_field "$BUILD_RECEIPT" verification.binaries.0.literals.length)" "3" \
    "case A: three literals carry the server (one per introducing revision)"
assert_equals "$(receipt_field "$BUILD_RECEIPT" verification.binaries.0.literals.0.file)" \
    "packages/alpha/src/main.rs" "case A: the receipt names the file the literal came from"
assert_equals "$(receipt_field "$BUILD_RECEIPT" verification.failures.length)" "0" \
    "case A: nothing failed"
assert_absent "$ALL" "VERIFICATION FAILED" "case A: it does not report a failure"

# ════════════════════════════════════════════════════════════════════════════
# case B: THE AUDIT'S SHAPE — the bytes are an older tree's compilation
#
# A commit adds one literal; the "compiler" writes the previous tree's bytes.
# Every document agrees (revision, digests, command line); only the bytes differ
# from the tree. The builder must refuse naming the literal.
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case B: stale bytes for the receipt own tree are refused by name ==\n'
CASE_B="$(new_fixture caseB)"
write_package_source "$CASE_B/project" alpha \
    "the release build cannot name the tree its bytes came from" \
    "an artifact that no verified build receipt covers must not be published" \
    "the audited bytes are not these bytes and that is measured not assumed" \
    "the newest commit added this literal and the stale bytes cannot contain it"
write_package_source "$CASE_B/project" beta \
    "the serving slot was published from a tree the build never read" \
    "a static relic that would pass every document comparison ever made" \
    "proof that object code came from one source tree and one only"
commit_in "$CASE_B/project" "add a literal the stale bytes cannot contain"
STALE_LITERAL="the newest commit added this literal and the stale bytes cannot contain it"
BUILDER_SOURCE="stale"
run_builder "$CASE_B"
BUILDER_SOURCE="current"
assert_equals "$BUILD_RC" "7" "case B: the builder exits 7 (unverified bytes)"
assert_contains "$ALL" "VERIFICATION FAILED" "case B: it says the verification failed"
assert_contains "$ALL" "$STALE_LITERAL" "case B: it names the literal the bytes cannot contain"
assert_contains "$ALL" "packages/alpha/src/main.rs" "case B: it names the file that introduced it"
assert_equals "$(receipt_field "$BUILD_RECEIPT" verified)" "false" "case B: the receipt records verified=false"
assert_equals "$(receipt_field "$BUILD_RECEIPT" verification.failures.0.reason)" "literal-absent" \
    "case B: the failure is a literal that is absent"
assert_contains "$(receipt_field "$BUILD_RECEIPT" verification.failures.0.detail)" "$STALE_LITERAL" \
    "case B: the receipt's own failure text names the literal"
assert_equals "$(receipt_field "$BUILD_RECEIPT" verification.failures.0.literalFile)" \
    "packages/alpha/src/main.rs" "case B: the receipt's failure names the file"
assert_equals "$(receipt_field "$BUILD_RECEIPT" sourceRevision)" "$(head_of "$CASE_B/project")" \
    "case B: the receipt names the tree it was asked to build (setup check)"
assert_equals "$(receipt_field "$BUILD_RECEIPT" verification.binaries.1.literalStatus)" "present" \
    "case B: the engine's honest bytes still pass, so the refusal is precise"

# ════════════════════════════════════════════════════════════════════════════
# case C: a cargo incremental session is a build that read more than one tree
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case C: an incremental session refuses the build ==\n'
CASE_C="$(new_fixture caseC)"
cat > "$CASE_C/bin/cargo" <<'STUB'
#!/usr/bin/env bash
set -u
case "$*" in
    *--version*) printf 'cargo 1.100.0 (fixture)\n'; exit 0 ;;
esac
mkdir -p target/release/incremental/s-fixture-$$
printf 'session\n' > "target/release/incremental/s-fixture-$$/dep-graph.bin"
exit 0
STUB
chmod +x "$CASE_C/bin/cargo"
run_builder "$CASE_C"
assert_equals "$BUILD_RC" "6" "case C: the builder exits 6 (mixed object code)"
assert_contains "$ALL" "incremental" "case C: it says the build was incremental"
assert_equals "$(receipt_count "$CASE_C")" "0" "case C: it writes no receipt for those bytes"

# ════════════════════════════════════════════════════════════════════════════
# case D: the derivation is deterministic, so a receipt can be re-checked
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case D: the same tree derives the same literals ==\n'
DERIVE_ONE="$(derive_json "$CASE_A")"
DERIVE_TWO="$(derive_json "$CASE_A")"
assert_equals "$DERIVE_TWO" "$DERIVE_ONE" "case D: two derivations of one tree are byte-identical"
assert_contains "$DERIVE_ONE" "packages/alpha/src/main.rs" "case D: the derivation comes from the binary's own package"
assert_equals "$(json_field "$DERIVE_ONE" server.literals.length)" "3" \
    "case D: the server's derivation yields its three introducing literals, not a skip"
assert_equals "$(json_field "$DERIVE_ONE" server.literals.0.literal)" \
    "the audited bytes are not these bytes and that is measured not assumed" \
    "case D: the newest introducing commit's literal is derived first"
assert_equals "$(json_field "$DERIVE_ONE" server.literals.0.file)" "packages/alpha/src/main.rs" \
    "case D: the server's literal comes from the server's own package"
assert_equals "$(json_field "$DERIVE_ONE" engine.literals.0.file)" "packages/beta/src/main.rs" \
    "case D: the engine's literal comes from the engine's own package"

# ════════════════════════════════════════════════════════════════════════════
# case E: multicall hardlink (e.g. tofu-engine -> tofu-server) binds to source
#
# When a build plan omits a separate `-p ... --bin ...` for a multicall alias
# and declares it in `multicallLinks`, the verifier resolves the alias through
# its link source instead of refusing it as an unmapped binary, and still
# refuses stale bytes at the alias path.
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case E: multicall hardlink resolves through plan.multicallLinks ==\n'
CASE_E="$(new_fixture caseE)"
cat > "$CASE_E/project/scripts/deploy_local.sh" <<'PLAN'
#!/usr/bin/env bash
if [ "${1:-}" = "--print-build-plan" ]; then
    cat <<'JSON'
{
  "schema": "tofu.build-plan/v1",
  "provider": "cargo",
  "profile": "release",
  "locked": true,
  "offline": true,
  "targetDir": "target/release",
  "command": "cargo build --release --locked --offline -p alpha --bin alpha",
  "commandArgv": ["cargo", "build", "--release", "--locked", "--offline", "-p", "alpha", "--bin", "alpha"],
  "generatedPaths": [],
  "multicallLinks": [
    {"source": "target/release/alpha", "target": "target/release/alpha-engine"}
  ],
  "artifacts": [
    {"role": "server", "path": "target/release/alpha", "kind": "file"},
    {"role": "engine", "path": "target/release/alpha-engine", "kind": "file"}
  ]
}
JSON
    exit 0
fi
echo "fixture deploy_local.sh implements --print-build-plan only" >&2
exit 2
PLAN
chmod +x "$CASE_E/project/scripts/deploy_local.sh"
# Server and engine select the same history. Both roles still need their
# own byte checks, including the stale-alias case below.
GIT_TRACE2_EVENT="$CASE_E/derive.jsonl" derive_json "$CASE_E" > "$CASE_E/derived.json"
GIT_TRACE2_EVENT="$CASE_E/verify.jsonl" run_builder "$CASE_E"
for phase in derive verify; do
    scans="$(node -e '
const lines = require("node:fs").readFileSync(process.argv[1], "utf8").trim().split("\n");
const scans = lines.map(line => JSON.parse(line)).filter(e =>
    e.event === "start" && e.argv.includes("log") && e.argv.includes("packages/alpha"));
console.log(scans.length);
' "$CASE_E/$phase.jsonl")"
    assert_equals "$scans" "1" "case E: $phase walks the shared package history once"
done
assert_equals "$BUILD_RC" "0" "case E: multicall build succeeds"
assert_equals "$(receipt_field "$BUILD_RECEIPT" verified)" "true" \
    "case E: multicall receipt records verified=true"
assert_equals "$(receipt_field "$BUILD_RECEIPT" verification.binaries.1.package)" "alpha" \
    "case E: multicall alias resolves to link source package"
assert_equals "$(receipt_field "$BUILD_RECEIPT" verification.binaries.1.literalStatus)" "present" \
    "case E: multicall alias literals are present in its bytes"
assert_equals "$(receipt_field "$BUILD_RECEIPT" verification.failures.length)" "0" \
    "case E: multicall build has zero failures"

# Replacing only the multicall alias with stale bytes must fail verification.
rm -f "$CASE_E/project/target/release/alpha-engine"
{
    printf '\177ELF\002\001\001\000\000\000\000\000\000\000\000\000'
    printf 'the release build cannot name the tree its bytes came from\n'
} > "$CASE_E/project/target/release/alpha-engine"
chmod +x "$CASE_E/project/target/release/alpha-engine"
run_builder "$CASE_E" --no-build
assert_equals "$BUILD_RC" "7" "case E2: stale bytes at multicall alias exit 7"
assert_equals "$(receipt_field "$BUILD_RECEIPT" verified)" "false" \
    "case E2: stale multicall alias records verified=false"
assert_equals "$(receipt_field "$BUILD_RECEIPT" verification.failures.0.role)" "engine" \
    "case E2: stale multicall alias fails specifically on engine role"
assert_equals "$(receipt_field "$BUILD_RECEIPT" verification.failures.0.reason)" "literal-absent" \
    "case E2: stale multicall alias fails with literal-absent"

# ════════════════════════════════════════════════════════════════════════════
# case F: `tests_*.rs` test-only modules never supply release literals
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case F: tests_*.rs modules are excluded from release literal derivation ==\n'
CASE_F="$(new_fixture caseF)"
cat > "$CASE_F/project/packages/alpha/src/tests_extra_coverage.rs" <<'RS'
#[test]
fn test_only_prose() {
    let _ = "this test-only literal lives in a tests_ prefix file and never ships";
}
RS
commit_in "$CASE_F/project" "add tests_*.rs module with test-only prose"
run_builder "$CASE_F"
assert_equals "$BUILD_RC" "0" "case F: build succeeds without expecting tests_*.rs literals"
assert_equals "$(receipt_field "$BUILD_RECEIPT" verified)" "true" \
    "case F: receipt is verified=true"
assert_absent "$(derive_json "$CASE_F")" "tests_extra_coverage.rs" \
    "case F: derive ignores tests_*.rs modules"

CASE_TARGETS="$(new_fixture cargoTargets)"
crate="$CASE_TARGETS/project/packages/alpha"
mkdir -p "$crate/examples" "$crate/benches" "$crate/src/examples"
printf 'fn main() { println!("standalone demonstration message"); }\n' > "$crate/examples/demo.rs"
printf 'fn main() { println!("isolated benchmark diagnostic"); }\n' > "$crate/benches/measure.rs"
printf 'pub const HELP: &str = "runtime example catalog unavailable";\n' > "$crate/src/examples/mod.rs"
printf '\nmod examples;\n' >> "$crate/src/main.rs"
commit_in "$CASE_TARGETS/project" "add sibling Cargo targets and an ordinary application module"
DERIVE_TARGETS="$(derive_json "$CASE_TARGETS")"
assert_absent "$DERIVE_TARGETS" "standalone demonstration message" \
    "case F: separate Cargo example never contributes a release literal"
assert_absent "$DERIVE_TARGETS" "isolated benchmark diagnostic" \
    "case F: separate Cargo benchmark never contributes a release literal"
assert_contains "$DERIVE_TARGETS" "runtime example catalog unavailable" \
    "case F: a runtime module named examples stays in scope"

# ════════════════════════════════════════════════════════════════════════════
# case G: merge-commit comments (combined diff `++`) & inline `//` comments
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case G: merge-commit comments and trailing line comments are ignored ==\n'
CASE_G="$(new_fixture caseG)"
git -C "$CASE_G/project" checkout -q -b topic-comments
cat >> "$CASE_G/project/packages/alpha/src/main.rs" <<'RS'
// A normal comment mentioning "never compiled into rodata bytes"
/// A doc comment mentioning "collapsed into nothing to do at all"
#[allow(dead_code)]
fn helper_with_trailing_comment() -> usize {
    42 // trailing comment mentioning "trailing prose comment never linked"
}
RS
commit_in "$CASE_G/project" "topic adds comments with prose quotes"
git -C "$CASE_G/project" checkout -q -
printf '// sibling branch change\n' >> "$CASE_G/project/packages/beta/src/main.rs"
commit_in "$CASE_G/project" "mainline touches beta so merge is non-fast-forward"
git -C "$CASE_G/project" -c user.email=test@example.invalid -c user.name=TofuTest \
    -c commit.gpgsign=false merge --no-ff -q -m "merge topic-comments" topic-comments
DERIVE_G="$(derive_json "$CASE_G")"
assert_absent "$DERIVE_G" "never compiled into rodata bytes" \
    "case G: merge-commit // comment prose is not derived"
assert_absent "$DERIVE_G" "collapsed into nothing to do at all" \
    "case G: merge-commit /// doc-comment prose is not derived"
assert_absent "$DERIVE_G" "trailing prose comment never linked" \
    "case G: trailing inline // comment prose is not derived"
run_builder "$CASE_G"
assert_equals "$BUILD_RC" "0" "case G: build after merge commit with quoted comments succeeds"
assert_equals "$(receipt_field "$BUILD_RECEIPT" verified)" "true" \
    "case G: receipt is verified=true"

# ════════════════════════════════════════════════════════════════════════════
# case H: inactive #[cfg(...)] target/test blocks never supply release literals
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case H: inactive #[cfg(...)] platform/test blocks are excluded ==\n'
CASE_H="$(new_fixture caseH)"
cat > "$CASE_H/project/packages/alpha/src/win_inner_attr.rs" <<'RS'
#![cfg(windows)]
pub fn entire_file_is_windows_only() -> &'static str {
    "inner attribute cfg windows file literal never ships on linux"
}
RS
cat >> "$CASE_H/project/packages/alpha/src/main.rs" <<'RS'
mod win_inner_attr;

#[cfg(windows)]
const WIN_CONST_ONLY: &str =
    "windows constant literal never linked on linux host";

#[cfg(not(unix))]
pub fn non_unix_helper() -> &'static str {
    "non unix platform helper literal never linked on unix"
}

#[cfg(windows)]
mod win_only_imp {
    pub fn assign_child() -> &'static str {
        "windows module literal inside win_only_imp never linked"
    }
}

#[cfg(target_os = "macos")]
pub fn macos_only_helper() -> &'static str {
    "macos target_os literal never linked on linux release"
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn exotic_os_helper() -> &'static str {
    "exotic os compound cfg literal never linked on linux"
}

#[cfg(test)]
mod inline_tests_before_release {
    pub fn fixture_prose() -> &'static str {
        "inline test module placed before release code never ships"
    }
}

pub fn active_host_message() -> &'static str {
    #[cfg(windows)]
    {
        return "windows inline block inside active function never ships";
    }
    #[cfg(unix)]
    {
        let msg = "active unix host literal compiled directly into release";
        return msg;
    }
}
RS
commit_in "$CASE_H/project" "add platform-gated cfg blocks alongside active host literal"
DERIVE_H="$(derive_json "$CASE_H")"
assert_absent "$DERIVE_H" "inner attribute cfg windows file literal never ships on linux" \
    "case H: inner #![cfg(windows)] file literal is excluded"
assert_absent "$DERIVE_H" "windows constant literal never linked on linux host" \
    "case H: #[cfg(windows)] const literal is excluded"
assert_absent "$DERIVE_H" "non unix platform helper literal never linked on unix" \
    "case H: #[cfg(not(unix))] fn literal is excluded"
assert_absent "$DERIVE_H" "windows module literal inside win_only_imp never linked" \
    "case H: #[cfg(windows)] mod literal is excluded"
assert_absent "$DERIVE_H" "macos target_os literal never linked on linux release" \
    "case H: #[cfg(target_os = macos)] fn literal is excluded"
assert_absent "$DERIVE_H" "exotic os compound cfg literal never linked on linux" \
    "case H: compound #[cfg(not(any(...)))] literal is excluded"
assert_absent "$DERIVE_H" "inline test module placed before release code never ships" \
    "case H: #[cfg(test)] mod before release code is excluded"
assert_absent "$DERIVE_H" "windows inline block inside active function never ships" \
    "case H: #[cfg(windows)] block inside fn is excluded"
assert_contains "$DERIVE_H" "active unix host literal compiled directly into release" \
    "case H: active #[cfg(unix)] literal after #[cfg(test)] IS derived"
run_builder "$CASE_H"
assert_equals "$BUILD_RC" "0" "case H: release build with platform cfg blocks succeeds"
assert_equals "$(receipt_field "$BUILD_RECEIPT" verified)" "true" \
    "case H: receipt is verified=true"

printf '\n== summary ==\n'
printf '%s passed, %s failed\n' "$PASSED" "$FAILED"
[ "$FAILED" -eq 0 ]
