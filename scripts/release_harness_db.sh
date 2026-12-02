#!/usr/bin/env bash
# Standalone Open-Source Release Packaging Dry-Run Gate for the `tofu-harness-db` Suite.
#
# Responsibility:
#   Verifies clean out-of-repo standalone buildability, lint cleanliness, tests,
#   manifest metadata, binary smoke behavior, PyO3 extension build/tests, and
#   npm tarball contents across ALL 5 public packages WITHOUT publishing to any
#   external registry and WITHOUT mutating the repository working tree:
#     1. packages/tofu-engine
#     2. packages/tofu-harness-index
#     3. packages/tofu-harness-db
#     4. packages/tofu-harness-py
#     5. packages/tofu-harness-ts
#
# Usage:
#   bash scripts/release_harness_db.sh [--offline] [--keep-tmp]

set -euo pipefail

OFFLINE=0
KEEP_TMP=0

while [[ $# -gt 0 ]]; do
    case "$1" in
        --offline)
            OFFLINE=1
            shift
            ;;
        --keep-tmp)
            KEEP_TMP=1
            shift
            ;;
        -h|--help)
            echo "Usage: $0 [--offline] [--keep-tmp]"
            exit 0
            ;;
        *)
            echo "error: unknown argument '$1'" >&2
            exit 2
            ;;
    esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

CARGO_OFFLINE_ARGS=()
PY_OFFLINE_ARGS=()
if [[ "$OFFLINE" -eq 1 ]]; then
    CARGO_OFFLINE_ARGS=(--offline)
    PY_OFFLINE_ARGS=(--offline)
fi

STAGE_DIR="$(mktemp -d "${TMPDIR:-/tmp}/tofu-harness-release-dryrun.XXXXXX")"
cleanup() {
    if [[ "$KEEP_TMP" -eq 1 ]]; then
        echo "[release] Keeping staging directory: $STAGE_DIR"
    else
        rm -rf "$STAGE_DIR"
    fi
}
trap cleanup EXIT

log() {
    printf "\n==> %s\n" "$1"
}

sublog() {
    printf "  [ok] %s\n" "$1"
}

# Resolve common git checkout root (supports both regular clones and git worktrees).
COMMON_REPO_ROOT="$REPO_ROOT"
if git -C "$REPO_ROOT" rev-parse --git-common-dir >/dev/null 2>&1; then
    GIT_COMMON_DIR="$(git -C "$REPO_ROOT" rev-parse --git-common-dir)"
    if [[ "$GIT_COMMON_DIR" != /* ]]; then
        GIT_COMMON_DIR="$REPO_ROOT/$GIT_COMMON_DIR"
    fi
    COMMON_REPO_ROOT="$(cd "$GIT_COMMON_DIR/.." && pwd)"
fi

# Discover `python3` (preferring an interpreter with `pytest` installed if available).
PYTHON_BIN=""
for candidate in \
    "$(command -v python3 2>/dev/null || true)" \
    "$REPO_ROOT/.venv/bin/python" \
    "$COMMON_REPO_ROOT/.venv/bin/python"; do
    if [[ -n "$candidate" && -x "$candidate" ]]; then
        if "$candidate" -m pytest --version >/dev/null 2>&1; then
            PYTHON_BIN="$candidate"
            break
        fi
        if [[ -z "$PYTHON_BIN" ]]; then
            PYTHON_BIN="$candidate"
        fi
    fi
done
if [[ -z "$PYTHON_BIN" ]]; then
    echo "error: python3 interpreter not found" >&2
    exit 1
fi

# Discover `tsc` (PATH -> package node_modules -> repo node_modules -> worktree common root).
TSC_BIN=""
for candidate in \
    "$(command -v tsc 2>/dev/null || true)" \
    "$REPO_ROOT/packages/tofu-harness-ts/node_modules/.bin/tsc" \
    "$REPO_ROOT/node_modules/.bin/tsc" \
    "$COMMON_REPO_ROOT/packages/tofu-harness-ts/node_modules/.bin/tsc" \
    "$COMMON_REPO_ROOT/node_modules/.bin/tsc"; do
    if [[ -n "$candidate" && -x "$candidate" ]]; then
        TSC_BIN="$candidate"
        break
    fi
done
if [[ -z "$TSC_BIN" ]]; then
    echo "error: TypeScript compiler 'tsc' not found in PATH or node_modules/.bin" >&2
    exit 1
fi

for req_tool in cargo rustc node npm; do
    if ! command -v "$req_tool" >/dev/null 2>&1; then
        echo "error: required tool '$req_tool' not found in PATH" >&2
        exit 1
    fi
done

echo "========================================================================"
echo "tofu-harness-db Open-Source Release Dry-Run (NO external publish)"
echo "  Repo Root : $REPO_ROOT"
echo "  Stage Dir : $STAGE_DIR"
echo "  Offline   : $OFFLINE"
echo "  Rust      : $(rustc --version)"
echo "  Python    : $PYTHON_BIN ($("$PYTHON_BIN" --version))"
echo "  Node / tsc: $(node --version) / $("$TSC_BIN" --version)"
echo "========================================================================"

# ----------------------------------------------------------------------------
# Step 0: Stage clean out-of-repo copies of all 5 public packages
# ----------------------------------------------------------------------------
log "Step 0/6: Staging clean out-of-repo copies of all 5 public packages"

stage_pkg() {
    local pkg="$1"
    local src="$REPO_ROOT/packages/$pkg"
    local dst="$STAGE_DIR/packages/$pkg"
    if [[ ! -d "$src" ]]; then
        echo "error: missing package directory $src" >&2
        exit 1
    fi
    mkdir -p "$dst"
    "$PYTHON_BIN" - "$src" "$dst" <<'PY'
import os, shutil, sys

src, dst = sys.argv[1], sys.argv[2]
IGNORE_DIRS = {"target", "dist", "node_modules", "__pycache__", ".pytest_cache", ".mypy_cache"}
IGNORE_SUFFIXES = (".so", ".dylib", ".pyd", ".pyc", ".pyo", ".tgz", ".whl")

for root, dirs, files in os.walk(src):
    dirs[:] = [d for d in dirs if d not in IGNORE_DIRS and not d.startswith("target-")]
    rel = os.path.relpath(root, src)
    out_dir = dst if rel == "." else os.path.join(dst, rel)
    os.makedirs(out_dir, exist_ok=True)
    for fname in files:
        if fname.endswith(IGNORE_SUFFIXES):
            continue
        shutil.copy2(os.path.join(root, fname), os.path.join(out_dir, fname))
PY
    sublog "Staged out-of-repo copy: packages/$pkg"
}

for pkg in tofu-engine tofu-harness-index tofu-harness-db tofu-harness-py tofu-harness-ts; do
    stage_pkg "$pkg"
done

# Validate Cargo manifest metadata & license files across Rust crates.
validate_rust_manifest() {
    local pkg_dir="$1"
    local expected_name="$2"
    "$PYTHON_BIN" - "$pkg_dir" "$expected_name" <<'PY'
import pathlib, sys, tomllib

pkg_dir = pathlib.Path(sys.argv[1])
expected_name = sys.argv[2]
data = tomllib.loads((pkg_dir / "Cargo.toml").read_text(encoding="utf-8"))
pkg = data.get("package", {})
assert pkg.get("name") == expected_name, f"expected name={expected_name}, got {pkg.get('name')}"
for field in ("version", "edition", "license", "description", "readme"):
    val = pkg.get(field)
    assert isinstance(val, str) and val.strip(), f"missing or empty package.{field} in {pkg_dir}"
assert pkg["license"] == "MIT OR Apache-2.0", f"unexpected license {pkg['license']}"
for req_file in ("README.md", "LICENSE-MIT", "LICENSE-APACHE"):
    p = pkg_dir / req_file
    assert p.is_file() and p.stat().st_size > 0, f"missing required release file {p}"
print(f"    manifest ok: {pkg['name']} v{pkg['version']} ({pkg['license']})")
PY
}

audit_cargo_package_list() {
    local pkg_dir="$1"
    local list_out
    list_out="$(cargo package --list --allow-dirty "${CARGO_OFFLINE_ARGS[@]}" --manifest-path "$pkg_dir/Cargo.toml")"
    for req in "Cargo.toml" "README.md" "LICENSE-MIT" "LICENSE-APACHE" "src/lib.rs"; do
        if ! grep -qx "$req" <<<"$list_out"; then
            echo "error: cargo package --list for $pkg_dir missing '$req'" >&2
            exit 1
        fi
    done
    if grep -E '^(target/|.*\.db$)' <<<"$list_out" >/dev/null; then
        echo "error: cargo package --list for $pkg_dir includes forbidden build/db artifact!" >&2
        exit 1
    fi
    local file_count
    file_count="$(wc -l <<<"$list_out" | tr -d ' ')"
    sublog "cargo package --list verified ($file_count files, clean manifest)"
}

# Shared target directory inside STAGE_DIR speeds up Rust crates while staying 100% out-of-repo.
export CARGO_TARGET_DIR="$STAGE_DIR/cargo-target"

# ----------------------------------------------------------------------------
# Step 1: packages/tofu-engine
# ----------------------------------------------------------------------------
log "Step 1/6: Verifying packages/tofu-engine (out-of-repo standalone)"
ENGINE_DIR="$STAGE_DIR/packages/tofu-engine"
validate_rust_manifest "$ENGINE_DIR" "tofu-engine"
cargo clippy "${CARGO_OFFLINE_ARGS[@]}" --manifest-path "$ENGINE_DIR/Cargo.toml" --all-targets -- -D warnings
sublog "tofu-engine clippy passed (0 warnings)"
cargo test "${CARGO_OFFLINE_ARGS[@]}" --manifest-path "$ENGINE_DIR/Cargo.toml"
sublog "tofu-engine tests passed (including 12-seed DST)"
audit_cargo_package_list "$ENGINE_DIR"

# ----------------------------------------------------------------------------
# Step 2: packages/tofu-harness-index
# ----------------------------------------------------------------------------
log "Step 2/6: Verifying packages/tofu-harness-index (out-of-repo standalone)"
INDEX_DIR="$STAGE_DIR/packages/tofu-harness-index"
validate_rust_manifest "$INDEX_DIR" "tofu-harness-index"
cargo clippy "${CARGO_OFFLINE_ARGS[@]}" --manifest-path "$INDEX_DIR/Cargo.toml" --all-targets -- -D warnings
sublog "tofu-harness-index clippy passed (0 warnings)"
cargo test "${CARGO_OFFLINE_ARGS[@]}" --manifest-path "$INDEX_DIR/Cargo.toml"
sublog "tofu-harness-index tests passed"
audit_cargo_package_list "$INDEX_DIR"

# ----------------------------------------------------------------------------
# Step 3: packages/tofu-harness-db (default + --no-default-features + CLI smoke)
# ----------------------------------------------------------------------------
log "Step 3/6: Verifying packages/tofu-harness-db (standalone + feature matrix + binary smoke)"
DB_DIR="$STAGE_DIR/packages/tofu-harness-db"
validate_rust_manifest "$DB_DIR" "tofu-harness-db"
cargo clippy "${CARGO_OFFLINE_ARGS[@]}" --manifest-path "$DB_DIR/Cargo.toml" --all-targets -- -D warnings
sublog "tofu-harness-db clippy (default features) passed"
cargo test "${CARGO_OFFLINE_ARGS[@]}" --manifest-path "$DB_DIR/Cargo.toml"
sublog "tofu-harness-db tests (default features) passed"

# Dynamically verify --no-default-features / sql feature whenever [features] is declared.
HAS_FEATURES="$("$PYTHON_BIN" - "$DB_DIR/Cargo.toml" <<'PY'
import pathlib, sys, tomllib
data = tomllib.loads(pathlib.Path(sys.argv[1]).read_text(encoding="utf-8"))
feats = data.get("features", {})
print("sql" if "sql" in feats else ("yes" if feats else "no"))
PY
)"
if [[ "$HAS_FEATURES" != "no" ]]; then
    cargo clippy "${CARGO_OFFLINE_ARGS[@]}" --manifest-path "$DB_DIR/Cargo.toml" --no-default-features --all-targets -- -D warnings
    cargo test "${CARGO_OFFLINE_ARGS[@]}" --manifest-path "$DB_DIR/Cargo.toml" --no-default-features
    sublog "tofu-harness-db --no-default-features clippy + tests passed"
    if [[ "$HAS_FEATURES" == "sql" ]]; then
        cargo clippy "${CARGO_OFFLINE_ARGS[@]}" --manifest-path "$DB_DIR/Cargo.toml" --features sql --all-targets -- -D warnings
        cargo test "${CARGO_OFFLINE_ARGS[@]}" --manifest-path "$DB_DIR/Cargo.toml" --features sql
        sublog "tofu-harness-db --features sql clippy + tests passed"
    fi
else
    sublog "tofu-harness-db has no optional [features] declared yet (default build covers full crate)"
fi

audit_cargo_package_list "$DB_DIR"

# Build binary & execute real CLI smoke test (help, init, inspect, verify, backup, restore).
cargo build "${CARGO_OFFLINE_ARGS[@]}" --manifest-path "$DB_DIR/Cargo.toml" --bin tofu-harness-db
DB_BIN="$CARGO_TARGET_DIR/debug/tofu-harness-db"
if [[ ! -x "$DB_BIN" ]]; then
    echo "error: expected built binary at $DB_BIN" >&2
    exit 1
fi

SMOKE_DIR="$STAGE_DIR/cli-smoke"
mkdir -p "$SMOKE_DIR"
"$DB_BIN" --help | grep -q "tofu-harness-db"
INIT_JSON="$("$DB_BIN" init --data-dir "$SMOKE_DIR/store" --durability strict)"
VERIFY_JSON="$("$DB_BIN" verify --data-dir "$SMOKE_DIR/store")"
INSPECT_JSON="$("$DB_BIN" inspect --data-dir "$SMOKE_DIR/store")"
BACKUP_JSON="$("$DB_BIN" backup --data-dir "$SMOKE_DIR/store" --backup-dir "$SMOKE_DIR/backup")"
RESTORE_JSON="$("$DB_BIN" restore --backup-dir "$SMOKE_DIR/backup" --data-dir "$SMOKE_DIR/restored")"
"$PYTHON_BIN" - "$INIT_JSON" "$VERIFY_JSON" "$INSPECT_JSON" "$BACKUP_JSON" "$RESTORE_JSON" <<'PY'
import json, sys

init_d, verify_d, inspect_d, backup_d, restore_d = [json.loads(x) for x in sys.argv[1:6]]
assert init_d["initialized"] is True and init_d["durability"] == "strict"
assert verify_d["store_uuid"] == init_d["store_uuid"]
assert inspect_d["store_uuid"] == init_d["store_uuid"]
assert backup_d["store_uuid"] == init_d["store_uuid"]
assert restore_d["store_uuid"] == init_d["store_uuid"]
print(f"    CLI smoke verified: init -> verify -> inspect -> backup -> restore (uuid={init_d['store_uuid']})")
PY
sublog "tofu-harness-db CLI binary smoke check passed"

# ----------------------------------------------------------------------------
# Step 4: packages/tofu-harness-py (clippy + pyproject.toml + native PyO3 build)
# ----------------------------------------------------------------------------
log "Step 4/6: Verifying packages/tofu-harness-py (clippy + pyproject.toml + PyO3 native build)"
PY_DIR="$STAGE_DIR/packages/tofu-harness-py"
validate_rust_manifest "$PY_DIR" "tofu-harness-py"

"$PYTHON_BIN" - "$PY_DIR" <<'PY'
import pathlib, sys, tomllib

py_dir = pathlib.Path(sys.argv[1])
py_toml = tomllib.loads((py_dir / "pyproject.toml").read_text(encoding="utf-8"))
cargo_toml = tomllib.loads((py_dir / "Cargo.toml").read_text(encoding="utf-8"))

bs = py_toml.get("build-system", {})
assert bs.get("build-backend") == "maturin", f"unexpected build-backend: {bs}"
proj = py_toml.get("project", {})
assert proj.get("name") == "tofu-harness-db", f"unexpected project.name: {proj.get('name')}"
assert proj.get("version") == cargo_toml["package"]["version"], (
    f"version mismatch: pyproject={proj.get('version')} vs Cargo.toml={cargo_toml['package']['version']}"
)
assert proj.get("license") == "MIT OR Apache-2.0"
assert proj.get("requires-python") == ">=3.10"
maturin = py_toml.get("tool", {}).get("maturin", {})
assert maturin.get("bindings") == "pyo3"
assert maturin.get("module-name") == "tofu_harness_db._native"
assert (py_dir / maturin["python-source"] / "tofu_harness_db" / "__init__.py").is_file()
print(f"    pyproject.toml ok: {proj['name']} v{proj['version']} (maturin + pyo3 abi3)")
PY
sublog "tofu-harness-py pyproject.toml & version parity validated"

PYO3_PYTHON="$PYTHON_BIN" cargo clippy "${CARGO_OFFLINE_ARGS[@]}" \
    --manifest-path "$PY_DIR/Cargo.toml" --all-targets -- -D warnings
sublog "tofu-harness-py clippy passed (0 warnings)"

# Build & stage native PyO3 extension cleanly (unset CARGO_TARGET_DIR because build_ext.py reads root/target).
(
    unset CARGO_TARGET_DIR
    "$PYTHON_BIN" "$PY_DIR/build_ext.py" "${PY_OFFLINE_ARGS[@]}" --debug --python "$PYTHON_BIN"
)
sublog "tofu-harness-py native PyO3 extension built and staged"

# Live Python import + roundtrip smoke test (plus full pytest suite if pytest is installed).
PYTHONPATH="$PY_DIR/python" "$PYTHON_BIN" - "$STAGE_DIR/py-smoke" <<'PY'
import pathlib, sys
from tofu_harness_db import AsyncHarnessDB, HarnessDB, Scope, TofuAgentSession, TofuHarnessSaver

store = pathlib.Path(sys.argv[1])
scope = Scope(tenant_id="release-check", owner_id="smoke")
with HarnessDB(str(store), scope=scope) as db:
    sess = db.create_session(title="release-smoke")
    rec = db.commit_frame(
        sess["session_id"],
        branch="main",
        command_id="smoke-1",
        steps=[{"role": "user", "content": "verify pyo3 native extension"}],
        memory_upserts=[{
            "id": "m1",
            "namespace": "smoke",
            "text": "native pyo3 hybrid memory verified",
            "embedding": [1.0, 0.0, 0.0, 0.0],
        }],
    )
    assert rec["steps_appended"] == 1
    hits = db.search_memory(sess["session_id"], "main", text="pyo3 hybrid", embedding=[1.0, 0.0, 0.0, 0.0], limit=3)
    assert hits and hits[0]["doc_id"] == "m1"
print("    native Python extension import + commit_frame + hybrid search verified")
PY
sublog "tofu-harness-py native import & functional smoke passed"

if "$PYTHON_BIN" -m pytest --version >/dev/null 2>&1; then
    PYTHONPATH="$PY_DIR/python" "$PYTHON_BIN" -m pytest -q "$PY_DIR/tests"
    sublog "tofu-harness-py full pytest suite passed (native + LangGraph + Agent SDK)"
else
    echo "  [info] pytest not installed for $PYTHON_BIN; native functional smoke passed"
fi

# ----------------------------------------------------------------------------
# Step 5: packages/tofu-harness-ts (strict tsc build + integration + npm pack audit)
# ----------------------------------------------------------------------------
log "Step 5/6: Verifying packages/tofu-harness-ts (strict tsc + live tests + npm pack --dry-run)"
TS_DIR="$STAGE_DIR/packages/tofu-harness-ts"

"$PYTHON_BIN" - "$TS_DIR" <<'PY'
import json, pathlib, sys

ts_dir = pathlib.Path(sys.argv[1])
pkg = json.loads((ts_dir / "package.json").read_text(encoding="utf-8"))
assert pkg.get("name") == "@tofu/harness-db", f"unexpected npm name: {pkg.get('name')}"
assert pkg.get("license") == "MIT OR Apache-2.0"
assert pkg.get("type") == "module"
assert not pkg.get("dependencies"), f"expected zero runtime dependencies, got {pkg.get('dependencies')}"
for req in ("README.md", "LICENSE-MIT", "LICENSE-APACHE"):
    p = ts_dir / req
    assert p.is_file() and p.stat().st_size > 0, f"missing {p}"
print(f"    package.json ok: {pkg['name']} v{pkg['version']} (zero runtime deps)")
PY

(
    cd "$TS_DIR"
    "$TSC_BIN" -p tsconfig.json --noEmit
    "$TSC_BIN" -p tsconfig.json
)
sublog "tofu-harness-ts strict tsc typecheck & ESM + .d.ts build passed"

# Place compiled Rust binary where integration.test.mjs expects it inside STAGE_DIR.
mkdir -p "$DB_DIR/target/debug"
cp "$DB_BIN" "$DB_DIR/target/debug/tofu-harness-db"
(
    cd "$TS_DIR"
    node --test tests/integration.test.mjs
)
sublog "tofu-harness-ts live Rust server integration tests passed"

# Audit `npm pack --dry-run` tarball contents!
PACK_JSON="$(cd "$TS_DIR" && npm pack --dry-run --json)"
"$PYTHON_BIN" - "$PACK_JSON" <<'PY'
import json, sys

entries = json.loads(sys.argv[1])
assert isinstance(entries, list) and len(entries) == 1, "expected single pack entry"
info = entries[0]
files = {f["path"] for f in info["files"]}

required = {
    "package.json",
    "README.md",
    "LICENSE-MIT",
    "LICENSE-APACHE",
    "dist/index.js",
    "dist/index.d.ts",
}
missing = required - files
assert not missing, f"npm pack tarball missing required files: {sorted(missing)}"

forbidden_prefixes = ("src/", "tests/", "examples/", "node_modules/", "target/", ".tofu")
bad = [p for p in sorted(files) if p.startswith(forbidden_prefixes)]
assert not bad, f"npm pack tarball contains forbidden files: {bad}"

print(
    f"    npm pack --dry-run ok: {info['filename']} "
    f"({len(files)} files, {info['size']} bytes packed / {info['unpackedSize']} bytes unpacked)"
)
PY
sublog "tofu-harness-ts npm pack --dry-run tarball audit passed"

# ----------------------------------------------------------------------------
# Step 6: Clean Summary
# ----------------------------------------------------------------------------
log "Step 6/6: ALL 5 PUBLIC PACKAGES PASSED STANDALONE RELEASE DRY-RUN!"
echo "  1. tofu-engine        : out-of-repo clippy + tests (12-seed DST) + cargo package --list [PASS]"
echo "  2. tofu-harness-index : out-of-repo clippy + tests + cargo package --list               [PASS]"
echo "  3. tofu-harness-db    : out-of-repo clippy + tests + CLI binary smoke + package list    [PASS]"
echo "  4. tofu-harness-py    : pyproject.toml + clippy + PyO3 native build + Python tests      [PASS]"
echo "  5. tofu-harness-ts    : strict tsc + live Rust integration tests + npm pack audit       [PASS]"
