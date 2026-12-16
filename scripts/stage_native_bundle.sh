#!/usr/bin/env bash
# Stage one lean native Tofu runtime tree: the shared payload for remote
# release archives (`tofu-<ver>-<platform>.tar.{zst,gz}`) and desktop bundles.
#
# Key design choices:
# - Never dumps repository Rust/TypeScript source trees or stale Vite builds.
# - Uses multicall hardlinks: `tofu-engine`, `tofu-mcp-host`, and
#   `tofu-project-cli` hardlink to `tofu-server`; `tofu-manager` hardlinks to
#   `tofu`, cutting duplicate binary weight by ~90 MiB uncompressed while
#   preserving exact `argv[0]` dispatch and `canonicalize()` identity.
# - Prunes `static/vite/` to ONLY the files referenced in `static/vite/manifest.json`.
# - Maintains `target/release/` compatibility links to `bin/` so desktop
#   launchers and legacy invocations resolve seamlessly.
#
# Usage: scripts/stage_native_bundle.sh [--profile release|dist] [--bin-dir DIR] [--exe-suffix .exe] <stage-dir> <version>
set -euo pipefail

PROFILE="release"
BIN_DIR=""
EXE_SUFFIX_OVERRIDE=""
POSITIONAL=()
while [[ "$#" -gt 0 ]]; do
  case "$1" in
    --profile)
      PROFILE="${2:?--profile requires release or dist}"
      shift 2
      ;;
    --bin-dir)
      BIN_DIR="${2:?--bin-dir requires a directory}"
      shift 2
      ;;
    --exe-suffix)
      EXE_SUFFIX_OVERRIDE="${2:?--exe-suffix requires a suffix (e.g. .exe)}"
      shift 2
      ;;
    -h|--help)
      sed -n '2,18p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      POSITIONAL+=("$1")
      shift
      ;;
  esac
done

if [[ "${#POSITIONAL[@]}" -ne 2 ]]; then
  echo "usage: scripts/stage_native_bundle.sh [--profile release|dist] [--bin-dir DIR] [--exe-suffix .exe] <stage-dir> <version>" >&2
  exit 2
fi

STAGE="${POSITIONAL[0]}"
VERSION="${POSITIONAL[1]}"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

[[ -n "$VERSION" ]] || { echo "version is required" >&2; exit 2; }

if [[ -z "$BIN_DIR" ]]; then
  if [[ -d "$ROOT/target/$PROFILE" ]]; then
    BIN_DIR="$ROOT/target/$PROFILE"
  elif [[ -d "$ROOT/target/dist" ]]; then
    BIN_DIR="$ROOT/target/dist"
  else
    BIN_DIR="$ROOT/target/release"
  fi
fi

EXE_SUFFIX=""
if [[ -n "$EXE_SUFFIX_OVERRIDE" ]]; then
  EXE_SUFFIX="$EXE_SUFFIX_OVERRIDE"
else
  case "$(uname -s)" in
    MINGW*|MSYS*|CYGWIN*) EXE_SUFFIX=".exe" ;;
  esac
  if [[ -z "$EXE_SUFFIX" && -f "${BIN_DIR}/tofu.exe" && ! -f "${BIN_DIR}/tofu" ]]; then
    EXE_SUFFIX=".exe"
  fi
fi

# Assert the checkout's frontend bundle before staging (AGENTS.md: the frontend
# bundle is an artifact, never an assumption).
SRC_FRONTEND_DIGEST=""
if command -v node >/dev/null 2>&1 && [[ -f "$ROOT/scripts/frontend_bundle_digest.mjs" ]]; then
  SRC_FRONTEND_DIGEST="$(node "$ROOT/scripts/frontend_bundle_digest.mjs" --project "$ROOT" --quiet)"
fi

rm -rf "$STAGE"
mkdir -p "$STAGE/bin" "$STAGE/target/release" "$STAGE/contracts" "$STAGE/static/vite"

# Copy lean runtime assets only (no Rust sources, tests, or frontend/src).
for file in index.html LICENSE; do
  [[ -f "$file" ]] && cp -a "$file" "$STAGE/"
done
for required_contract in \
  contracts/storage_v2.json \
  contracts/native_storage_connection_v2.json; do
  [[ -f "$required_contract" ]] || {
    echo "missing required contract: $required_contract" >&2
    exit 1
  }
  cp -a "$required_contract" "$STAGE/$required_contract"
done
for contract in \
  contracts/tofudb_ir_v1.json \
  contracts/release_signing_public_v1.json; do
  if [[ -f "$contract" ]]; then
    cp -a "$contract" "$STAGE/$contract"
  fi
done
if [[ -d "browser_extension" ]]; then
  cp -a "browser_extension" "$STAGE/"
fi

# Copy static/ excluding stale retained Vite assets and old hashed CSS bundles.
[[ -d "static" && -f "static/vite/manifest.json" ]] || {
  echo "missing built frontend under static/vite/manifest.json" >&2
  exit 1
}
for entry in static/*; do
  base="$(basename "$entry")"
  case "$base" in
    vite|.vite-build-*|styles-*.css) continue ;;
    *) cp -a "$entry" "$STAGE/static/" ;;
  esac
done
cp -a "static/vite/manifest.json" "$STAGE/static/vite/manifest.json"

# Copy ONLY the exact assets referenced in static/vite/manifest.json.
if command -v node >/dev/null 2>&1; then
  node - "$ROOT/static/vite" "$STAGE/static/vite" <<'NODE'
const fs = require("node:fs");
const path = require("node:path");
const [srcRoot, dstRoot] = process.argv.slice(2);
const manifest = JSON.parse(fs.readFileSync(path.join(srcRoot, "manifest.json"), "utf8"));
const files = new Set();
for (const entry of Object.values(manifest)) {
  if (!entry || typeof entry !== "object") continue;
  if (typeof entry.file === "string") files.add(entry.file);
  for (const field of ["css", "assets"]) {
    if (Array.isArray(entry[field])) {
      for (const item of entry[field]) {
        if (typeof item === "string") files.add(item);
      }
    }
  }
}
for (const rel of files) {
  if (!rel.startsWith("assets/") || rel.includes("..") || rel.includes("\\")) {
    throw new Error(`unsafe vite asset path: ${rel}`);
  }
  const src = path.join(srcRoot, rel);
  const dst = path.join(dstRoot, rel);
  if (!fs.existsSync(src)) {
    throw new Error(`missing vite asset: ${rel}`);
  }
  fs.mkdirSync(path.dirname(dst), { recursive: true });
  fs.copyFileSync(src, dst);
}
NODE
else
  # Fallback when Node is unavailable: copy static/vite/assets directly.
  [[ -d "static/vite/assets" ]] && cp -a "static/vite/assets" "$STAGE/static/vite/"
fi

# Re-measure the staged frontend bundle and assert exact digest parity with the checkout.
if [[ -n "$SRC_FRONTEND_DIGEST" ]]; then
  STAGED_FRONTEND_DIGEST="$(node "$ROOT/scripts/frontend_bundle_digest.mjs" --project "$STAGE" --quiet)"
  node - "$SRC_FRONTEND_DIGEST" "$STAGED_FRONTEND_DIGEST" <<'NODE'
const src = JSON.parse(process.argv[2]);
const staged = JSON.parse(process.argv[3]);
if (src.manifestSha256 !== staged.manifestSha256 || src.treeSha256 !== staged.treeSha256) {
  console.error(
    `staged frontend bundle digest mismatch: checkout=(${src.manifestSha256}, ${src.treeSha256}) staged=(${staged.manifestSha256}, ${staged.treeSha256})`
  );
  process.exit(30);
}
NODE
fi

strip_debug() {
  local file="$1"
  [[ -z "$EXE_SUFFIX" ]] || return 0
  command -v strip >/dev/null 2>&1 || return 0
  strip --strip-debug "$file" 2>/dev/null || strip -S "$file" 2>/dev/null || true
}

stage_binary() {
  local name="$1"
  local src="${BIN_DIR}/${name}${EXE_SUFFIX}"
  local dst="${STAGE}/bin/${name}${EXE_SUFFIX}"
  if [[ -n "$EXE_SUFFIX" ]]; then
    [[ -f "$src" ]] || { echo "missing executable: $src" >&2; exit 1; }
  else
    [[ -x "$src" ]] || { echo "missing executable: $src" >&2; exit 1; }
  fi
  cp "$src" "$dst"
  strip_debug "$dst"
  [[ -n "$EXE_SUFFIX" ]] || chmod 0755 "$dst"
  ln -f "$dst" "${STAGE}/target/release/${name}${EXE_SUFFIX}" 2>/dev/null \
    || cp "$dst" "${STAGE}/target/release/${name}${EXE_SUFFIX}"
}

stage_multicall_alias() {
  local alias_name="$1"
  local target_name="$2"
  local target="${STAGE}/bin/${target_name}${EXE_SUFFIX}"
  local dst="${STAGE}/bin/${alias_name}${EXE_SUFFIX}"
  # Prefer hardlink so argv[0] and fs::canonicalize() preserve alias_name at 0 extra bytes.
  ln -f "$target" "$dst" 2>/dev/null || cp "$target" "$dst"
  ln -f "$dst" "${STAGE}/target/release/${alias_name}${EXE_SUFFIX}" 2>/dev/null \
    || cp "$dst" "${STAGE}/target/release/${alias_name}${EXE_SUFFIX}"
}

# Primary binaries (zero duplicate linking across multicall roles).
stage_binary tofu
stage_binary tofu-server
stage_binary tofu-db
stage_binary tofu-sql-authority
stage_binary tofu-overleaf-mcp
stage_binary tofu-node

# Prefer standalone `tofu-manager` when built in BIN_DIR; fall back to the
# `tofu` multicall alias (which embeds the identical in-process manager).
if [[ -f "${BIN_DIR}/tofu-manager${EXE_SUFFIX}" ]]; then
  stage_binary tofu-manager
else
  stage_multicall_alias tofu-manager tofu
fi

# Multicall aliases: hardlinked to tofu-server (0 extra archive bytes on
# hardlink-capable filesystems, automatic copy fallback elsewhere).
stage_multicall_alias tofu-engine tofu-server
stage_multicall_alias tofu-mcp-host tofu-server
stage_multicall_alias tofu-project-cli tofu-server

# Windows portable UX helpers (Quick Start README + Desktop/Start Menu shortcut script).
if [[ "$EXE_SUFFIX" == ".exe" ]]; then
  for win_asset in \
    desktop/windows/README-Windows.txt \
    desktop/windows/Create-Tofu-Shortcut.ps1; do
    [[ -s "$win_asset" ]] || { echo "missing or empty Windows asset: $win_asset" >&2; exit 1; }
    cp -a "$win_asset" "$STAGE/$(basename "$win_asset")"
  done
fi

# Verify staged bundle hygiene: zero legacy Python/NSIS/PyInstaller artifacts,
# and any .bmp/.ico image present must have a valid binary header.
if command -v node >/dev/null 2>&1; then
  node - "$STAGE" <<'NODE'
const fs = require("node:fs");
const path = require("node:path");
const root = process.argv[2];
const forbiddenDirs = new Set(["_internal", "__pycache__"]);
const forbiddenFiles = new Set([
  "welcome.bmp",
  "directory.bmp",
  "progress.bmp",
  "finish.bmp",
  "installer.nsi",
  "installer.nsi.tmpl",
]);

function walk(dir) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    const lower = entry.name.toLowerCase();
    if (entry.isDirectory()) {
      if (forbiddenDirs.has(lower)) {
        throw new Error(`legacy pre-Rust directory found in staged bundle: ${path.relative(root, full)}`);
      }
      walk(full);
      continue;
    }
    if (!entry.isFile()) continue;
    if (forbiddenFiles.has(lower) || lower.endsWith(".pyc") || lower.endsWith(".nsi")) {
      throw new Error(`legacy pre-Rust file found in staged bundle: ${path.relative(root, full)}`);
    }
    if (lower.endsWith(".bmp")) {
      const buf = fs.readFileSync(full);
      if (buf.length < 54 || buf[0] !== 0x42 || buf[1] !== 0x4d) {
        throw new Error(`invalid BMP header in staged bundle: ${path.relative(root, full)}`);
      }
      const declaredSize = buf.readUInt32LE(2);
      const dibHeaderSize = buf.readUInt32LE(14);
      if (dibHeaderSize < 40 || declaredSize > buf.length) {
        throw new Error(`malformed BMP DIB/size header in staged bundle: ${path.relative(root, full)}`);
      }
    } else if (lower.endsWith(".ico")) {
      const buf = fs.readFileSync(full);
      if (buf.length < 22 || buf.readUInt16LE(0) !== 0 || buf.readUInt16LE(2) !== 1 || buf.readUInt16LE(4) === 0) {
        throw new Error(`invalid ICO header in staged bundle: ${path.relative(root, full)}`);
      }
    }
  }
}
walk(root);
NODE
fi

printf '%s\n' "$VERSION" > "$STAGE/VERSION"
touch "$STAGE/.tofu-prebuilt"

echo "staged lean native bundle: $STAGE (Tofu $VERSION, multicall enabled)"
