#!/usr/bin/env bash
# A deploy must FAIL BY NAME when the frontend bundle it would serve is missing,
# stale or not the bundle it published — instead of serving it silently.
#
# The defect this file exists for: `f021ef08c` stopped tracking
# `static/vite/manifest.json` (correct — it is pure build output) and nothing
# replaced the guarantee that the checkout HAS one. `--skip-frontend` never
# looked at `static/vite`, a full deploy printed `(missing)` and exited 0, the
# release slot carried binaries only, and `smoke_server.sh` accepted any page
# that mentioned `static/vite/` — a shape the host's FALLBACK shell (rendered
# from `previous-manifest.json`) also has. So a checkout whose bundle was never
# built, or was built for another revision, deployed "successfully" and served a
# page with no bundle behind it.
#
# This file drives the shipped scripts against stubs in a throwaway git project
# (no cargo, no live server, no network) and asserts:
#
#   * static/vite absent            -> exit 28 `frontend-bundle-missing`
#   * manifest unusable/thin        -> exit 29 `frontend-bundle-malformed`
#   * audited bundle differs        -> exit 30 `frontend-bundle-mismatch`
#   * the live server serves another bundle -> exit 30 (named phase
#     `frontend-serve`) after a successful publish
#   * all three are refused BEFORE anything is published, and no compile runs;
#   * the happy path records what was measured: the receipt declares
#     `frontend.source = checkout` plus the manifest digest and the tree digest,
#     equal to what `scripts/frontend_bundle_digest.mjs` reports for this tree;
#   * a tree artifact without a declared `source` cannot be recorded at all
#     (there is no silent third option between "audited build" and "checkout");
#   * `deploy_receipt.sh confirm` refuses a live manifest that is not the one the
#     receipt names, by name, instead of ending `verified`;
#   * the REAL smoke gate fails a fallback shell whose module script the served
#     manifest does not name.
#
# Run it with one command:
#
#   bash tests/deploy_local_frontend_bundle.test.sh
#
# Red against the defect: point it at the deploy that predates the assertion
# (`DEPLOY_LOCAL_OVERRIDE`, the same style the other deploy tests use):
#
#   red="$(mktemp -d)"; git show f021ef08c:scripts/deploy_local.sh > "$red/deploy_local.sh"
#   DEPLOY_LOCAL_OVERRIDE="$red/deploy_local.sh" bash tests/deploy_local_frontend_bundle.test.sh
#
# That run is red in the exact shape of the incident: case 1 prints
# `Deploy complete and verified` for a checkout with no `static/vite` at all,
# publishes the release, and compiles — which is what this file exists to stop.
set -uo pipefail

# Strip inherited Git repository-override variables so throwaway fixture repos
# can never redirect git init/add/commit into an external checkout.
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
DIGEST_TOOL="$REPO_SCRIPTS/frontend_bundle_digest.mjs"

PASSED=0
FAILED=0
ROOT="$(mktemp -d "${TMPDIR:-/tmp}/tofu-deploy-frontend.XXXXXX")"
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
        *) bad "$3 — '$(printf '%s' "$1" | tr '\n' ' ' | cut -c1-700)' does not contain '$2'" ;;
    esac
}

assert_absent() { # haystack needle label
    case "$1" in
        *"$2"*) bad "$3 — '$(printf '%s' "$1" | tr '\n' ' ' | cut -c1-700)' unexpectedly contains '$2'" ;;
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

assert_file_absent() { # path label
    if [ -e "$1" ]; then
        bad "$2 — '$1' exists but should not"
    else
        ok "$2"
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

# ── the bundle, as `npm run build:frontend` leaves it ───────────────────────
# `static/vite` is a generated path in the build plan, so the source-clean check
# excludes it: exactly why it must be measured on its own instead of trusted.
install_frontend_bundle() { # project-dir [entry-bytes]
    local vite="$1/static/vite" size="${2:-4096}"
    mkdir -p "$vite/assets"
    {
        printf '/* entry chunk */\nconst pad = "'
        printf 'x%.0s' $(seq 1 "$size")
        printf '";\nexport default pad;\n'
    } > "$vite/assets/main-fixture.js"
    {
        printf 'export const vendor = "'
        printf 'v%.0s' $(seq 1 2048)
        printf '";\n'
    } > "$vite/assets/vendor-fixture.js"
    printf 'body{margin:0}\n' > "$vite/assets/main-fixture.css"
    cat > "$vite/manifest.json" <<'MANIFEST'
{
  "frontend/src/main.ts": {
    "file": "assets/main-fixture.js",
    "isEntry": true,
    "css": ["assets/main-fixture.css"],
    "imports": ["_vendor.js"]
  },
  "_vendor.js": { "file": "assets/vendor-fixture.js" }
}
MANIFEST
}

digest_of() { # project-dir -> the one measurement the scripts use
    node "$DIGEST_TOOL" --project "$1"
}

digest_field() { # project-dir field
    digest_of "$1" | node -e '
let s = "";
process.stdin.on("data", (d) => { s += d; }).on("end", () => {
  try { process.stdout.write(String(JSON.parse(s)[process.argv[1]])); } catch { process.stdout.write(""); }
});
' "$2"
}

# ── the fixture: a throwaway git project whose deploy steps are stubs ───────
# PROJECT is derived by the scripts from their own path (`$dir/project`), the
# ports are 1/2, and cargo/curl resolve to stubs on PATH, so nothing here can
# reach the real project, a real server or the real toolchain.
new_fixture() { # name -> prints the fixture directory
    local name="$1" dir
    dir="$ROOT/$name"
    mkdir -p "$dir/bin" "$dir/tmp" "$dir/project/scripts" "$dir/project/data/releases" \
        "$dir/project/target/release"
    cp "$DEPLOY_LOCAL_SRC" "$dir/project/scripts/deploy_local.sh"
    cp "$REPO_SCRIPTS/deploy_receipt.sh" "$dir/project/scripts/deploy_receipt.sh"
    cp "$REPO_SCRIPTS/build_release_binaries.sh" "$dir/project/scripts/build_release_binaries.sh"
    cp "$DIGEST_TOOL" "$dir/project/scripts/frontend_bundle_digest.mjs"
    cp "$REPO_SCRIPTS/release_build_verify.cjs" "$dir/project/scripts/release_build_verify.cjs"

    # cargo: produce the binaries the deploy hashes, and record that it ran (a
    # refusal before publishing must not have compiled anything).
    cat > "$dir/bin/cargo" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR \
    GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES \
    GIT_PREFIX GIT_SUPER_PREFIX
printf 'cargo %s\n' "$*" >> "${STUB_CARGO_LOG:-/dev/null}"
mkdir -p target/release
for name in tofu-server tofu-engine tofu-sql-authority tofu-manager; do
    if [ ! -x "target/release/$name" ]; then
        printf '#!/bin/sh\n# %s built by the frontend-bundle test stub\n' "$name" > "target/release/$name"
        chmod +x "target/release/$name"
    fi
done
STUB

    # npm: a fixture deploy must NEVER build the frontend. The fixture project has
    # no package.json and npm walks up to the nearest one — the real repository,
    # because the scratch root lives under it. The stub turns "this deploy tried to
    # rebuild the bundle" into a recorded exit 97 that the cases can assert on.
    cat > "$dir/bin/npm" <<'STUB'
#!/usr/bin/env bash
printf 'npm %s\n' "$*" >> "${STUB_NPM_LOG:-/dev/null}"
echo "stub npm: a fixture deploy must never build the real frontend" >&2
exit 97
STUB

    # curl: `/api/health` reports the published server's digest, and
    # `/static/vite/manifest.json` serves `STUB_LIVE_MANIFEST` (default: this
    # checkout's), honouring `-o FILE -w '%{http_code}'` the way the deploy calls
    # it — that is what makes "the live server serves another bundle" drivable.
    cat > "$dir/bin/curl" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
url="${!#}"
out=""; fmt=""; previous=""
for argument in "$@"; do
    case "$previous" in
        -o) out="$argument" ;;
        -w) fmt="$argument" ;;
    esac
    previous="$argument"
done
case "$url" in
    */api/health)
        published="$STUB_PROJECT/data/releases/current/tofu-server"
        [ -f "$published" ] || published="$STUB_PROJECT/target/release/tofu-server"
        digest="$(sha256sum "$published" | awk '{print $1}')"
        printf '{"ok":true,"pid":4242,"codeFingerprint":{"digest":"%s"}}\n' "$digest"
        exit 0
        ;;
    */static/vite/manifest.json)
        live="${STUB_LIVE_MANIFEST:-$STUB_PROJECT/static/vite/manifest.json}"
        if [ ! -f "$live" ]; then
            [ -z "$fmt" ] || printf '404'
            exit 22
        fi
        if [ -n "$out" ]; then cat "$live" > "$out"; else cat "$live"; fi
        [ -z "$fmt" ] || printf '200'
        exit 0
        ;;
esac
exit 22
STUB

    # release_server.sh: publish the slot and write the receipt with the REAL
    # deploy_receipt.sh, so the shape under test is the shipped one.
    cat > "$dir/project/scripts/release_server.sh" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
PROJECT="$(cd "$(dirname "$0")/.." && pwd -P)"
SERVER_BIN="$1"; shift
MANAGER_BIN=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        --engine|--sql-authority|--no-restart) shift ;;
        --manager) MANAGER_BIN="$2"; shift 2 ;;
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

    cat > "$dir/project/scripts/manager_activation.sh" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
PROJECT="$(cd "$(dirname "$0")/.." && pwd -P)"
published="$PROJECT/data/releases/manager-current/tofu-manager"
sha="$(sha256sum "$published" | awk '{print $1}')"
printf '{"active":true,"evidence":"proc-exe","publishedSha256":"%s","runningSha256":"%s","runningPid":4242,"runningExe":"%s","detail":"stub prover measured /proc/self/exe"}\n' \
    "$sha" "$sha" "$published"
STUB

    cat > "$dir/project/scripts/supervisor_restart.sh" <<'STUB'
#!/usr/bin/env bash
echo "stub restart gate: no restart needed" >&2
exit 0
STUB

    # smoke_server.sh: the deploy-level cases do not exercise the real gate (the
    # last case in this file runs it directly against an HTTP stub); this one
    # passes unless STUB_SMOKE_RC says otherwise.
    cat > "$dir/project/scripts/smoke_server.sh" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
rc="${STUB_SMOKE_RC:-0}"
if [ "$rc" -ne 0 ]; then
    echo "smoke gate: stub failing with $rc" >&2
    exit "$rc"
fi
echo "smoke gate passed (frontend-bundle stub)"
STUB

    chmod +x "$dir/bin/cargo" "$dir/bin/curl" "$dir/bin/npm" \
        "$dir/project/scripts/release_server.sh" \
        "$dir/project/scripts/manager_activation.sh" \
        "$dir/project/scripts/supervisor_restart.sh" \
        "$dir/project/scripts/smoke_server.sh"

    printf 'source revision one\n' > "$dir/project/labeled.txt"
    clean_git -C "$dir/project" init -q
    clean_git -C "$dir/project" add -A
    clean_git -C "$dir/project" -c user.email=test@example.invalid -c user.name=TofuTest \
        -c commit.gpgsign=false commit -q -m "fixture base"

    printf '%s\n' "$dir"
}

run_deploy() { # fixture-dir [deploy args...]
    local dir="$1"; shift
    DEPLOY_RC=0
    DEPLOY_OUT="$(
        cd "$dir" || exit 1
        PATH="$dir/bin:$PATH" TMPDIR="$dir/tmp" PORT=1 TOFU_SUPERVISOR_PORT=2 \
            STUB_PROJECT="$dir/project" STUB_REVISION="$(git -C "$dir/project" rev-parse HEAD)" \
            STUB_SMOKE_RC="${STUB_SMOKE_RC:-0}" STUB_CARGO_LOG="$dir/cargo.log" \
            STUB_NPM_LOG="$dir/npm.log" \
            STUB_LIVE_MANIFEST="${STUB_LIVE_MANIFEST:-}" \
            bash "$dir/project/scripts/deploy_local.sh" "$@" 2>&1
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
    assert_file_absent "$dir/cargo.log" "$label: did not compile anything"
}

build_receipt() { # fixture-dir name -> receipt path
    local dir="$1" name="$2" built
    built="$(
        cd "$dir" || exit 1
        PATH="$dir/bin:$PATH" TMPDIR="$dir/tmp" STUB_CARGO_LOG="$dir/build-cargo.log" \
            bash "$dir/project/scripts/build_release_binaries.sh" --project "$dir/project" 2>"$dir/build.log" \
            | tail -1
    )" || { bad "could not build a build receipt for $dir (see $dir/build.log)"; return 1; }
    [ -f "$built" ] || { bad "the builder did not name a receipt file (got '$built')"; return 1; }
    printf '%s\n' "$built"
}

# ════════════════════════════════════════════════════════════════════════════
# case 1: no bundle at all, on the path that never looked (--skip-frontend)
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 1: --skip-frontend with no static/vite ==\n'
CASE1="$(new_fixture case1)"
run_deploy "$CASE1" --skip-frontend --no-prune
printf 'deploy exit: %s\n%s\n' "$DEPLOY_RC" "$DEPLOY_OUT" | sed 's/^/    /'
assert_refused "$CASE1" "28" "frontend-bundle-missing" "case 1"
assert_contains "$DEPLOY_OUT" "phase 'frontend-assert'" "case 1: the abort names the phase it died in"
assert_contains "$DEPLOY_OUT" "static/vite/manifest.json" "case 1: it names the file that is missing"
assert_contains "$DEPLOY_OUT" "--frontend-only" "case 1: it points at the command that builds a bundle"

# ════════════════════════════════════════════════════════════════════════════
# case 2: a manifest that names a chunk which is not on disk
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 2: the manifest names a chunk that is not on disk ==\n'
CASE2="$(new_fixture case2)"
install_frontend_bundle "$CASE2/project"
rm -f "$CASE2/project/static/vite/assets/vendor-fixture.js"
run_deploy "$CASE2" --skip-frontend --no-prune
printf 'deploy exit: %s\n%s\n' "$DEPLOY_RC" "$DEPLOY_OUT" | sed 's/^/    /'
assert_refused "$CASE2" "29" "frontend-bundle-malformed" "case 2"
assert_contains "$DEPLOY_OUT" "vendor-fixture.js" "case 2: it names the chunk the manifest promises"

printf '\n== case 2b: a manifest that is not JSON ==\n'
CASE2B="$(new_fixture case2b)"
install_frontend_bundle "$CASE2B/project"
printf '{not json\n' > "$CASE2B/project/static/vite/manifest.json"
run_deploy "$CASE2B" --skip-frontend --no-prune
printf 'deploy exit: %s\n%s\n' "$DEPLOY_RC" "$DEPLOY_OUT" | sed 's/^/    /'
assert_refused "$CASE2B" "29" "frontend-bundle-malformed" "case 2b"

# ════════════════════════════════════════════════════════════════════════════
# case 3: the happy path records WHAT it measured, and where it is served from
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 3: a complete deploy records the bundle it serves ==\n'
CASE3="$(new_fixture case3)"
install_frontend_bundle "$CASE3/project"
EXPECTED_MANIFEST="$(digest_field "$CASE3/project" manifestSha256)"
EXPECTED_TREE="$(digest_field "$CASE3/project" treeSha256)"
EXPECTED_FILES="$(digest_field "$CASE3/project" files)"
run_deploy "$CASE3" --skip-frontend --no-prune
printf 'deploy exit: %s\n%s\n' "$DEPLOY_RC" "$DEPLOY_OUT" | sed 's/^/    /'
SLOT3="$(current_slot "$CASE3")"
assert_equals "$DEPLOY_RC" "0" "case 3: the deploy succeeds"
assert_contains "$DEPLOY_OUT" "Frontend bundle asserted: static/vite manifest" \
    "case 3: the deploy says which bundle it asserted"
assert_contains "$DEPLOY_OUT" "Live frontend bundle matches the published one" \
    "case 3: it proves the live server serves that bundle"
assert_contains "$DEPLOY_OUT" "Deploy complete and verified" "case 3: the deploy verifies"
assert_equals "$(receipt_field "$SLOT3" state)" "verified" "case 3: the receipt is 'verified'"
assert_equals "$(receipt_field "$SLOT3" build.frontend.source)" "checkout" \
    "case 3: the receipt declares where the served frontend comes from (checkout)"
assert_equals "$(receipt_field "$SLOT3" build.frontend.manifestSha256)" "$EXPECTED_MANIFEST" \
    "case 3: the receipt records the measured manifest digest"
assert_equals "$(receipt_field "$SLOT3" build.frontend.treeSha256)" "$EXPECTED_TREE" \
    "case 3: the receipt records the measured tree digest"
assert_equals "$(receipt_field "$SLOT3" build.frontend.files)" "$EXPECTED_FILES" \
    "case 3: the receipt records how many files the manifest reaches"
assert_equals "$(receipt_field "$SLOT3" liveFrontendManifestSha256)" "$EXPECTED_MANIFEST" \
    "case 3: the receipt records the LIVE manifest it verified"
assert_equals "$(receipt_field "$SLOT3" build.artifacts.4.role)" "frontend" \
    "case 3: the frontend is an artifact role in the receipt"
assert_equals "$(receipt_field "$SLOT3" build.artifacts.4.kind)" "tree" \
    "case 3: and it is recorded as a tree measurement"
SHOW3_RC=0
SHOW3="$(bash "$CASE3/project/scripts/deploy_receipt.sh" show --release-dir "$SLOT3" 2>&1)" || SHOW3_RC=$?
printf 'show exit: %s\nshow: %s\n' "$SHOW3_RC" "$SHOW3"
assert_equals "$SHOW3_RC" "0" "case 3: 'show' reports it verified"
assert_contains "$SHOW3" "frontend static/vite served from 'checkout'" \
    "case 3: 'show' names the bundle and where it is served from"

# The measurement is stable and content-addressed: a second run of the tool on
# the same tree prints the same digests, and one changed byte in a REFERENCED
# chunk changes the tree digest while the manifest digest (the name -> file graph)
# stays put. Unreferenced debris cannot change what is served, so it cannot
# change the digest either.
assert_equals "$(digest_of "$CASE3/project")" "$(digest_of "$CASE3/project")" \
    "case 3: the digest is deterministic"
printf '// one changed byte\n' >> "$CASE3/project/static/vite/assets/main-fixture.js"
MUTATED_MANIFEST="$(digest_field "$CASE3/project" manifestSha256)"
MUTATED_TREE="$(digest_field "$CASE3/project" treeSha256)"
assert_equals "$MUTATED_MANIFEST" "$EXPECTED_MANIFEST" "case 3: editing a chunk leaves the manifest digest alone"
if [ "$MUTATED_TREE" != "$EXPECTED_TREE" ]; then
    ok "case 3: editing a chunk changes the tree digest (same names, different bytes)"
else
    bad "case 3: editing a chunk did not change the tree digest"
fi

# ════════════════════════════════════════════════════════════════════════════
# case 4: the audited bundle is not the bundle this checkout would serve
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 4: reuse refuses a bundle that is not the audited one ==\n'
CASE4="$(new_fixture case4)"
install_frontend_bundle "$CASE4/project"
RECEIPT4="$(build_receipt "$CASE4" case4)"
assert_contains "$(cat "$CASE4/build.log")" "artifact frontend" \
    "case 4: the build receipt measures the frontend artifact"
AUDITED_MANIFEST="$(node -e 'const d=require(process.argv[1]);process.stdout.write(String(d.frontend.manifestSha256))' "$RECEIPT4")"
assert_equals "$AUDITED_MANIFEST" "$(digest_field "$CASE4/project" manifestSha256)" \
    "case 4: the build receipt records the digest the tool measures"
# Same manifest, one chunk's bytes changed: the receipt's tree digest no longer
# describes what a deploy would serve.
printf '// a chunk that the audit never saw\n' >> "$CASE4/project/static/vite/assets/main-fixture.js"
run_deploy "$CASE4" --reuse-build "$RECEIPT4" --skip-frontend --no-prune
printf 'deploy exit: %s\n%s\n' "$DEPLOY_RC" "$DEPLOY_OUT" | sed 's/^/    /'
assert_refused "$CASE4" "30" "frontend-bundle-mismatch" "case 4"
assert_contains "$DEPLOY_OUT" "same manifest, different asset bytes" \
    "case 4: it says which half moved (the bytes, not the graph)"
assert_contains "$DEPLOY_OUT" "--rebuild" "case 4: it points at the explicit rebuild command"

printf '\n== case 4b: reuse refuses a rebuilt manifest (different graph) ==\n'
CASE4B="$(new_fixture case4b)"
install_frontend_bundle "$CASE4B/project"
RECEIPT4B="$(build_receipt "$CASE4B" case4b)"
install_frontend_bundle "$CASE4B/project"
mv "$CASE4B/project/static/vite/assets/main-fixture.js" "$CASE4B/project/static/vite/assets/main-other.js"
sed -i 's#assets/main-fixture.js#assets/main-other.js#' "$CASE4B/project/static/vite/manifest.json"
run_deploy "$CASE4B" --reuse-build "$RECEIPT4B" --skip-frontend --no-prune
printf 'deploy exit: %s\n%s\n' "$DEPLOY_RC" "$DEPLOY_OUT" | sed 's/^/    /'
assert_refused "$CASE4B" "30" "frontend-bundle-mismatch" "case 4b"
assert_contains "$DEPLOY_OUT" "audited frontend manifest" "case 4b: it names the manifest as the half that moved"

printf '\n== case 4c: --reuse-build publishes the audited bundle, never a fresh build ==\n'
CASE4C="$(new_fixture case4c)"
install_frontend_bundle "$CASE4C/project"
RECEIPT4C="$(build_receipt "$CASE4C" case4c)"
# The shape `build_release_binaries.sh` prints, with no extra flag: it must run. A
# deploy that demands `--skip-frontend` here hands the operator a dead end, and a
# deploy that instead rebuilds the bundle would publish bytes the receipt never
# measured (case 4b proves that is refused by name, exit 30).
run_deploy "$CASE4C" --reuse-build "$RECEIPT4C" --no-prune
printf 'deploy exit: %s\n%s\n' "$DEPLOY_RC" "$DEPLOY_OUT" | sed 's/^/    /'
assert_equals "$DEPLOY_RC" "0" "case 4c: the printed shape publishes the audited tuple"
assert_contains "$DEPLOY_OUT" "implied --skip-frontend" \
    "case 4c: it says the frontend is asserted against the receipt, not rebuilt"
assert_file_absent "$CASE4C/npm.log" "case 4c: no frontend build ran"
assert_file_absent "$CASE4C/cargo.log" "case 4c: no Rust compile ran"

# ════════════════════════════════════════════════════════════════════════════
# case 5: the live server is serving a different bundle than the one measured
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 5: the live server serves another bundle ==\n'
CASE5="$(new_fixture case5)"
install_frontend_bundle "$CASE5/project"
mkdir -p "$CASE5/other"
cat > "$CASE5/other/manifest.json" <<'MANIFEST'
{ "frontend/src/main.ts": { "file": "assets/main-elsewhere.js", "isEntry": true } }
MANIFEST
STUB_LIVE_MANIFEST="$CASE5/other/manifest.json" run_deploy "$CASE5" --skip-frontend --no-prune
printf 'deploy exit: %s\n%s\n' "$DEPLOY_RC" "$DEPLOY_OUT" | sed 's/^/    /'
assert_equals "$DEPLOY_RC" "30" "case 5: the deploy refuses to call this verified"
assert_contains "$DEPLOY_OUT" "REFUSED (frontend-bundle-mismatch)" "case 5: it names the gate"
assert_contains "$DEPLOY_OUT" "the live server is not serving the published frontend bundle" \
    "case 5: it says the server, not the checkout, is wrong"
assert_absent "$DEPLOY_OUT" "Deploy complete and verified" "case 5: it does not claim success"
SLOT5="$(current_slot "$CASE5")"
if [ -n "$SLOT5" ]; then
    ok "case 5: the publish itself happened (the refusal is about what is SERVED)"
    # The publish and the restart both happened, so the published bytes may be the
    # ones serving; only the SERVED bundle is not the measured one. That is
    # `unverified` (re-derive the verdict), never `failed` (nothing shipped, retry):
    # a retry would publish and restart a serving worker again.
    assert_contains "$(receipt_field "$SLOT5" state)" "unverified" \
        "case 5: the receipt records the abort as unverified, not failed"
    assert_equals "$(receipt_field "$SLOT5" retry.policy)" "reverify-only" \
        "case 5: the retry policy re-derives the verdict instead of re-deploying"
    assert_contains "$(last_history_field "$SLOT5" detail)" "phase 'frontend-serve'" \
        "case 5: the recorded abort names the phase it died in"
else
    bad "case 5: the deploy never published, so the live check was not reached"
fi

# ════════════════════════════════════════════════════════════════════════════
# case 6: a tree artifact cannot be recorded without saying where it is served
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 6: provenance refuses a tree artifact with no declared source ==\n'
CASE6="$(new_fixture case6)"
install_frontend_bundle "$CASE6/project"
RECEIPT6="$(build_receipt "$CASE6" case6)"
SERVER_SHA6="$(sha256sum "$CASE6/project/target/release/tofu-server" | awk '{print $1}')"
SLOT6="$CASE6/project/data/releases/$SERVER_SHA6"
mkdir -p "$SLOT6"
bash "$CASE6/project/scripts/deploy_receipt.sh" begin --release-dir "$SLOT6" \
    --revision "$(git -C "$CASE6/project" rev-parse HEAD)" --server-sha "$SERVER_SHA6" >/dev/null
BUILD_JSON="$(node -e '
const doc = JSON.parse(require("node:fs").readFileSync(process.argv[1], "utf8"));
process.stdout.write(JSON.stringify({
  provider: doc.provider,
  command: doc.command,
  locked: doc.locked,
  sourceRevision: doc.sourceRevision,
  sourceMovedDuringBuild: doc.sourceMovedDuringBuild,
  verified: doc.verified,
  literalsChecked: doc.literalsChecked,
  artifacts: doc.artifacts.map((a) => ({ ...a })),
  frontend: { ...doc.frontend },
}));
' "$RECEIPT6")"
UNSOURCED="$(printf '%s' "$BUILD_JSON" | node -e '
let s = ""; process.stdin.on("data", (d) => { s += d; }).on("end", () => {
  const doc = JSON.parse(s);
  delete doc.frontend.source;
  doc.artifacts = doc.artifacts.map((a) => (a.kind === "tree" ? { ...a, source: "" } : a));
  process.stdout.write(JSON.stringify(doc));
});')"
PROV_RC=0
PROV_OUT="$(DEPLOY_RECEIPT_BUILD="$UNSOURCED" bash "$CASE6/project/scripts/deploy_receipt.sh" \
    provenance --release-dir "$SLOT6" 2>&1)" || PROV_RC=$?
printf 'provenance exit: %s\n%s\n' "$PROV_RC" "$PROV_OUT" | sed 's/^/    /'
assert_equals "$PROV_RC" "2" "case 6: provenance refuses the block"
assert_contains "$PROV_OUT" "no 'source'" "case 6: it says what is missing (there is no silent third option)"

PROV_OK_RC=0
PROV_OK="$(DEPLOY_RECEIPT_BUILD="$BUILD_JSON" bash "$CASE6/project/scripts/deploy_receipt.sh" \
    provenance --release-dir "$SLOT6" 2>&1)" || PROV_OK_RC=$?
assert_equals "$PROV_OK_RC" "0" "case 6: the same block WITH a source is accepted"
assert_equals "$(receipt_field "$SLOT6" build.frontend.source)" "checkout" \
    "case 6: the receipt keeps the declared source"

# ════════════════════════════════════════════════════════════════════════════
# case 7: confirm refuses a live manifest that is not the recorded one
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 7: confirm refuses another live manifest ==\n'
CONFIRM_RC=0
CONFIRM_OUT="$(bash "$CASE6/project/scripts/deploy_receipt.sh" confirm --release-dir "$SLOT6" \
    --live-digest "$SERVER_SHA6" --live-frontend-manifest-sha "$(printf 'b%.0s' $(seq 1 64))" 2>&1)" || CONFIRM_RC=$?
printf 'confirm exit: %s\n%s\n' "$CONFIRM_RC" "$CONFIRM_OUT" | sed 's/^/    /'
assert_equals "$CONFIRM_RC" "7" "case 7: confirm refuses"
assert_contains "$CONFIRM_OUT" "frontend-bundle-mismatch" "case 7: it names the gate, not a binary mismatch"
assert_equals "$(receipt_field "$SLOT6" state)" "started" "case 7: the refusal left the receipt unverified"

# ════════════════════════════════════════════════════════════════════════════
# case 8: the REAL smoke gate fails a fallback shell by name
# ════════════════════════════════════════════════════════════════════════════
printf '\n== case 8: the real smoke gate fails a fallback shell ==\n'
SMOKE_STUB="$ROOT/smoke-stub.cjs"
cat > "$SMOKE_STUB" <<'STUB'
// A server whose shell loads a chunk that the manifest it SERVES does not name:
// exactly the page the host renders from `previous-manifest.json`.
const http = require('node:http');
const chunk = '/* chunk */\nconst pad = "' + 'x'.repeat(4096) + '";\nexport default pad;\n';
const manifest = JSON.stringify({ 'frontend/src/main.ts': { file: 'assets/main-new.js', isEntry: true } });
const server = http.createServer((request, response) => {
  const url = request.url.split('?')[0];
  const table = {
    '/': '<html><head><script type="module" src="static/vite/assets/main-OLD.js"></script></head></html>',
    '/api/health': '{"ok":true}',
    '/api/ready': '{"ok":true,"ready":true,"checks":{"shell":{"ok":true}}}',
    '/api/v4/server-config': '{"data":{}}',
    '/api/v4/model-routing': '{"data":{"model_routing":{}}}',
    '/api/v4/auth/mode': '{"mode":"open"}',
    '/static/vite/manifest.json': manifest,
    '/static/vite/assets/main-OLD.js': chunk,
    '/static/vite/assets/main-new.js': chunk,
  };
  const body = table[url];
  if (body === undefined) {
    response.writeHead(404, { 'content-type': 'application/json' });
    response.end('{}');
    return;
  }
  response.writeHead(200, { 'content-type': url === '/' ? 'text/html' : 'application/json' });
  response.end(body);
});
server.listen(0, '127.0.0.1', () => console.log(`PORT=${server.address().port}`));
STUB
PORT_FILE="$ROOT/smoke-stub.port"
node "$SMOKE_STUB" > "$PORT_FILE" 2>&1 &
SMOKE_STUB_PID=$!
for _ in $(seq 1 50); do
    grep -q 'PORT=' "$PORT_FILE" 2>/dev/null && break
    sleep 0.1
done
SMOKE_PORT="$(sed -n 's/^PORT=//p' "$PORT_FILE" | head -1)"
SMOKE_RC=0
SMOKE_OUT="$(bash "$REPO_SCRIPTS/smoke_server.sh" "http://127.0.0.1:$SMOKE_PORT" 2>&1)" || SMOKE_RC=$?
kill "$SMOKE_STUB_PID" 2>/dev/null
wait "$SMOKE_STUB_PID" 2>/dev/null
printf 'smoke exit: %s\n%s\n' "$SMOKE_RC" "$SMOKE_OUT" | sed 's/^/    /'
assert_equals "$SMOKE_RC" "1" "case 8: the smoke gate fails the deploy"
assert_contains "$SMOKE_OUT" "main-OLD.js" "case 8: it names the chunk the shell loads"
assert_contains "$SMOKE_OUT" "fallback or stale shell" "case 8: it says why that is a failure"

# ════════════════════════════════════════════════════════════════
# case 9: --frontend-only whose build printed success and published nothing
# ════════════════════════════════════════════════════════════════
# The pre-fix bug in its purest form: `npm run build:frontend` exits 0, prints
# `(missing)` in the digest column, and the deploy called that a success.
printf '\n== case 9: --frontend-only, build produced no bundle ==\n'
CASE9="$(new_fixture case9)"
printf '#!/usr/bin/env bash\nexit 0\n' > "$CASE9/bin/npm"
chmod +x "$CASE9/bin/npm"
run_deploy "$CASE9" --frontend-only
printf 'deploy exit: %s\n%s\n' "$DEPLOY_RC" "$DEPLOY_OUT" | sed 's/^/    /'
assert_refused "$CASE9" "28" "frontend-bundle-missing" "case 9"
assert_contains "$DEPLOY_OUT" "static/vite/manifest.json" "case 9: it names what the build failed to leave"
assert_contains "$DEPLOY_OUT" "phase 'frontend-assert'" "case 9: the abort is attributed to the assertion phase"
assert_absent "$DEPLOY_OUT" "Done!" "case 9: it does not report a finished frontend refresh"

# ════════════════════════════════════════════════════════════════
# case 10: --frontend-only that published a bundle reports the measurement
# ════════════════════════════════════════════════════════════════
printf '\n== case 10: --frontend-only, build published a bundle ==\n'
CASE10="$(new_fixture case10)"
# The bundle the stubbed build "produces", kept out of the project so the stub is
# the only thing that puts it in `static/vite` (as the real build is).
install_frontend_bundle "$CASE10/prepared"
BUNDLE_SRC="$CASE10/prepared/static/vite"
cat > "$CASE10/bin/npm" <<STUB
#!/usr/bin/env bash
set -euo pipefail
mkdir -p "$CASE10/project/static"
rm -rf "$CASE10/project/static/vite"
cp -a "$BUNDLE_SRC" "$CASE10/project/static/vite"
printf 'vite v0.0.0 building for production...\n✓ built\n'
STUB
chmod +x "$CASE10/bin/npm"
run_deploy "$CASE10" --frontend-only
printf 'deploy exit: %s\n%s\n' "$DEPLOY_RC" "$DEPLOY_OUT" | sed 's/^/    /'
assert_equals "$DEPLOY_RC" "0" "case 10: a frontend-only refresh with a bundle succeeds"
assert_contains "$DEPLOY_OUT" "Frontend bundle asserted: static/vite manifest" \
    "case 10: it reports the bundle it measured"
assert_contains "$DEPLOY_OUT" "Done!" "case 10: it reports the refresh as finished"
assert_contains "$DEPLOY_OUT" "source 'checkout'" "case 10: the measurement names its source"

# ════════════════════════════════════════════════════════════════
# case 11: exported GIT_DIR/GIT_WORK_TREE pointing at an external canary repo
# must NEVER pollute the canary repo
# ════════════════════════════════════════════════════════════════
printf '\n== case 11: external GIT_* overrides never pollute canary repo ==\n'
CANARY11="$ROOT/canary11"
mkdir -p "$CANARY11"
clean_git -C "$CANARY11" init -q
printf 'canary base\n' > "$CANARY11/canary.txt"
clean_git -C "$CANARY11" add -A
clean_git -C "$CANARY11" -c user.email=canary@example.invalid -c user.name=Canary \
    -c commit.gpgsign=false commit -q -m "canary base"
printf 'canary dirty edit\n' > "$CANARY11/dirty.txt"
CANARY11_HEAD_BEFORE="$(clean_git -C "$CANARY11" rev-parse HEAD)"
CANARY11_STATUS_BEFORE="$(clean_git -C "$CANARY11" status --porcelain)"
CASE11="$(
    GIT_DIR="$CANARY11/.git" \
    GIT_WORK_TREE="$CANARY11" \
    GIT_INDEX_FILE="$CANARY11/.git/index" \
    GIT_COMMON_DIR="$CANARY11/.git" \
    GIT_OBJECT_DIRECTORY="$CANARY11/.git/objects" \
    GIT_ALTERNATE_OBJECT_DIRECTORIES="$CANARY11/.git/objects" \
        new_fixture case11
)"
assert_equals "$(clean_git -C "$CANARY11" rev-parse HEAD)" "$CANARY11_HEAD_BEFORE" \
    "case 11: external canary HEAD is untouched"
assert_equals "$(clean_git -C "$CANARY11" rev-list --count HEAD)" "1" \
    "case 11: external canary gained zero commits"
assert_equals "$(clean_git -C "$CANARY11" status --porcelain)" "$CANARY11_STATUS_BEFORE" \
    "case 11: external canary working tree & index are untouched"
if [ -n "$(clean_git -C "$CASE11/project" rev-parse HEAD 2>/dev/null || true)" ]; then
    ok "case 11: throwaway fixture initialized its own git repo"
else
    bad "case 11: throwaway fixture failed to initialize its own git repo"
fi

printf '\n== summary ==\n'
printf '%s passed, %s failed\n' "$PASSED" "$FAILED"
[ "$FAILED" -eq 0 ] || exit 1
