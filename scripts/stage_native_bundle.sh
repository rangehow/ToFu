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
# - For Windows (`.exe`) or `--no-hardlink-dups`, omits `target/release/` and
#   stores each unique binary once in `bin/`, recording multicall aliases in
#   `bin/hardlinks.tsv` (because ZIP archives cannot store hardlinks and would
#   otherwise inflate every hardlink into a full duplicate copy). `tofu` /
#   `Tofu.exe` and `Create-Tofu-Shortcut.ps1` materialize those aliases via
#   NTFS hardlinks idempotently on first run (with atomic copy fallback on
#   non-NTFS filesystems).
# - Prunes `static/vite/` to ONLY the files referenced in `static/vite/manifest.json`.
# - On Unix tar/DMG bundles, maintains `target/release/` compatibility hardlinks
#   to `bin/` so desktop launchers and legacy invocations resolve seamlessly.
#
# Usage: scripts/stage_native_bundle.sh [--platform KEY] [--profile release|dist] [--bin-dir DIR] [--exe-suffix .exe] [--no-hardlink-dups] <stage-dir> <version>
set -euo pipefail

PROFILE="release"
PLATFORM=""
BIN_DIR=""
EXE_SUFFIX_OVERRIDE=""
DEDUP_HARDLINKS=0
POSITIONAL=()
while [[ "$#" -gt 0 ]]; do
  case "$1" in
    --platform)
      PLATFORM="${2:?--platform requires a target platform key}"
      shift 2
      ;;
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
    --no-hardlink-dups)
      DEDUP_HARDLINKS=1
      shift
      ;;
    -h|--help)
      sed -n '2,23p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      POSITIONAL+=("$1")
      shift
      ;;
  esac
done

if [[ "${#POSITIONAL[@]}" -ne 2 ]]; then
  echo "usage: scripts/stage_native_bundle.sh [--platform KEY] [--profile release|dist] [--bin-dir DIR] [--exe-suffix .exe] [--no-hardlink-dups] <stage-dir> <version>" >&2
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
if [[ "$PLATFORM" == windows-* ]]; then
  EXE_SUFFIX=".exe"
elif [[ -n "$EXE_SUFFIX_OVERRIDE" ]]; then
  EXE_SUFFIX="$EXE_SUFFIX_OVERRIDE"
else
  case "$(uname -s)" in
    MINGW*|MSYS*|CYGWIN*) EXE_SUFFIX=".exe" ;;
  esac
  unix_tofu=""
  if [[ -n "${BIN_DIR:-}" && -d "$BIN_DIR" ]]; then
    unix_tofu="$(find "$BIN_DIR" -maxdepth 1 -name tofu -print -quit 2>/dev/null)"
  fi
  if [[ -z "$EXE_SUFFIX" && -f "${BIN_DIR}/tofu.exe" && -z "$unix_tofu" ]]; then
    EXE_SUFFIX=".exe"
  fi
fi

if [[ "$EXE_SUFFIX" == ".exe" ]]; then
  DEDUP_HARDLINKS=1
fi

# Assert the checkout's frontend bundle before staging (AGENTS.md: the frontend
# bundle is an artifact, never an assumption).
command -v node >/dev/null 2>&1 || {
  echo "missing required tool 'node': cannot assert frontend bundle digest" >&2
  exit 1
}
FRONTEND_DIGEST_TOOL="$ROOT/scripts/frontend_bundle_digest.mjs"
[[ -f "$FRONTEND_DIGEST_TOOL" ]] || {
  echo "missing required frontend digest tool: $FRONTEND_DIGEST_TOOL" >&2
  exit 1
}
SRC_FRONTEND_DIGEST="$(node "$FRONTEND_DIGEST_TOOL" --project "$ROOT")"

rm -rf "$STAGE"
mkdir -p "$STAGE/bin" "$STAGE/contracts" "$STAGE/static/vite"
if [[ "$DEDUP_HARDLINKS" -eq 0 ]]; then
  mkdir -p "$STAGE/target/release"
else
  printf '# alias\ttarget (materialized via NTFS hardlinks on first launch)\n' > "$STAGE/bin/hardlinks.tsv"
fi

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
    vite|.vite-build-*|.vite-restore-*|.vite-old-*|styles-*.css) continue ;;
    *) cp -a "$entry" "$STAGE/static/" ;;
  esac
done
# Server-composed application-shell fragments live in frontend/src in a source
# checkout, which lean bundles omit; publish them under static/ so the native
# server's pages route can inject them into index.html at request time.
APP_FRAGMENTS_SRC="frontend/src/application-shell/fragments"
[[ -d "$APP_FRAGMENTS_SRC" ]] || {
  echo "missing application-shell fragments: $APP_FRAGMENTS_SRC" >&2
  exit 1
}
mkdir -p "$STAGE/static/application-shell/fragments"
cp -a "$APP_FRAGMENTS_SRC"/*.html "$STAGE/static/application-shell/fragments/"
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
STAGED_FRONTEND_DIGEST="$(node "$FRONTEND_DIGEST_TOOL" --project "$STAGE")"
node - "$SRC_FRONTEND_DIGEST" "$STAGED_FRONTEND_DIGEST" <<'NODE'
const src = JSON.parse(process.argv[2]);
const staged = JSON.parse(process.argv[3]);
const shaRe = /^[0-9a-f]{64}$/;
if (!shaRe.test(src.manifestSha256) || !shaRe.test(src.treeSha256) ||
    src.manifestSha256 !== staged.manifestSha256 || src.treeSha256 !== staged.treeSha256) {
  console.error(
    `staged frontend bundle digest mismatch: checkout=(${src.manifestSha256}, ${src.treeSha256}) staged=(${staged.manifestSha256}, ${staged.treeSha256})`
  );
  process.exit(30);
}
NODE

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
  if [[ "$DEDUP_HARDLINKS" -eq 0 ]]; then
    ln -f "$dst" "${STAGE}/target/release/${name}${EXE_SUFFIX}" 2>/dev/null \
      || cp "$dst" "${STAGE}/target/release/${name}${EXE_SUFFIX}"
  fi
}

stage_multicall_alias() {
  local alias_name="$1"
  local target_name="$2"
  local target="${STAGE}/bin/${target_name}${EXE_SUFFIX}"
  local dst="${STAGE}/bin/${alias_name}${EXE_SUFFIX}"
  [[ -s "$target" ]] || { echo "missing multicall target for ${alias_name}: $target" >&2; exit 1; }
  if [[ "$DEDUP_HARDLINKS" -eq 1 ]]; then
    printf 'bin/%s%s\tbin/%s%s\n' "$alias_name" "$EXE_SUFFIX" "$target_name" "$EXE_SUFFIX" >> "${STAGE}/bin/hardlinks.tsv"
    return 0
  fi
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
stage_binary tofu-fabric

# Prefer standalone `tofu-manager` when built in BIN_DIR as a distinct binary;
# when absent or byte-identical to `tofu` (e.g. `make build-native` multicall
# hardlink), alias it to `tofu` (which embeds the identical in-process manager).
if [[ -f "${BIN_DIR}/tofu-manager${EXE_SUFFIX}" ]] \
  && ! cmp -s "${BIN_DIR}/tofu-manager${EXE_SUFFIX}" "${BIN_DIR}/tofu${EXE_SUFFIX}"; then
  stage_binary tofu-manager
else
  stage_multicall_alias tofu-manager tofu
fi

# Multicall aliases: hardlinked to tofu-server (0 extra archive bytes on
# hardlink-capable filesystems, automatic copy fallback elsewhere).
stage_multicall_alias tofu-engine tofu-server
stage_multicall_alias tofu-mcp-host tofu-server
stage_multicall_alias tofu-project-cli tofu-server

# Windows portable UX helpers (Quick Start README, Desktop/Start Menu shortcut
# script, and multi-resolution shortcut/executable icon).
if [[ "$EXE_SUFFIX" == ".exe" ]]; then
  for win_asset in \
    desktop/windows/README-Windows.txt \
    desktop/windows/Create-Tofu-Shortcut.ps1; do
    [[ -s "$win_asset" ]] || { echo "missing or empty Windows asset: $win_asset" >&2; exit 1; }
    cp -a "$win_asset" "$STAGE/$(basename "$win_asset")"
  done
  [[ -s "$STAGE/static/icons/tofu.ico" ]] || {
    echo "missing or empty Windows icon in staged bundle: static/icons/tofu.ico" >&2
    exit 1
  }
fi

# Verify staged bundle hygiene: zero legacy Python/NSIS/PyInstaller artifacts,
# valid .bmp/.ico binary headers, and (when deduplicated) valid hardlinks.tsv
# with zero duplicate .exe payloads.
if command -v node >/dev/null 2>&1; then
  node - "$STAGE" "$DEDUP_HARDLINKS" "$PLATFORM" <<'NODE'
const crypto = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");
const root = process.argv[2];
const dedupMode = process.argv[3] === "1";
const platform = process.argv[4];
const windows = platform.startsWith("windows-");
const mac = platform.startsWith("darwin-") || platform.startsWith("macos-");
const arch = platform.slice(platform.indexOf("-") + 1);
const arm = arch === "arm64" || arch === "aarch64";
if ((windows || mac) && !arm && arch !== "x86_64") {
  throw new Error(`unsupported native platform: ${platform}`);
}
const forbiddenDirs = new Set(["_internal", "__pycache__"]);
const forbiddenFiles = new Set([
  "welcome.bmp",
  "directory.bmp",
  "progress.bmp",
  "finish.bmp",
  "installer.nsi",
  "installer.nsi.tmpl",
]);
const pngSig = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
const exeDigests = new Map();

function verifyPE(bytes, rel) {
  // DOS e_lfanew points to the PE signature, COFF header and PE32+ optional header.
  const machine = arm ? 0xaa64 : 0x8664;
  const pe = bytes.length >= 0x40 ? bytes.readUInt32LE(0x3c) : 0;
  if (bytes.toString("latin1", 0, 2) !== "MZ" || pe < 0x40 || pe + 26 > bytes.length ||
      bytes.readUInt32LE(pe) !== 0x4550 || bytes.readUInt16LE(pe + 4) !== machine ||
      bytes.readUInt16LE(pe + 20) < 2 || pe + 24 + bytes.readUInt16LE(pe + 20) > bytes.length ||
      (bytes.readUInt16LE(pe + 22) & 0x2002) !== 0x0002 || bytes.readUInt16LE(pe + 24) !== 0x20b) {
    throw new Error(`invalid PE executable for ${platform}: ${rel}`);
  }
}

function verifyMachO(full, rel) {
  // Apple release targets are thin, little-endian MH_EXECUTE files, one per architecture.
  const header = Buffer.alloc(32); // mach_header_64
  const cpu = arm ? 0x0100000c : 0x01000007;
  const fd = fs.openSync(full, "r");
  try {
    if (fs.readSync(fd, header) !== header.length || header.readUInt32LE(0) !== 0xfeedfacf ||
        header.readUInt32LE(4) !== cpu || header.readUInt32LE(12) !== 2) {
      throw new Error(`invalid Mach-O executable for ${platform}: ${rel}`);
    }
  } finally {
    fs.closeSync(fd);
  }
}

function isSafeRel(rel) {
  if (!rel || rel.startsWith("/") || rel.includes("\\") || rel.includes(":")) return false;
  return rel.split("/").every((seg) => seg && seg !== "." && seg !== "..");
}

function walk(dir) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    const rel = path.relative(root, full).split(path.sep).join("/");
    const lower = entry.name.toLowerCase();
    if (entry.isDirectory()) {
      if (forbiddenDirs.has(lower)) {
        throw new Error(`legacy pre-Rust directory found in staged bundle: ${rel}`);
      }
      walk(full);
      continue;
    }
    if (!entry.isFile()) continue;
    if (mac && rel.startsWith("bin/") && rel !== "bin/hardlinks.tsv") verifyMachO(full, rel);
    if (forbiddenFiles.has(lower) || lower.endsWith(".pyc") || lower.endsWith(".nsi")) {
      throw new Error(`legacy pre-Rust file found in staged bundle: ${rel}`);
    }
    if (lower.endsWith(".bmp")) {
      const buf = fs.readFileSync(full);
      if (buf.length < 54 || buf[0] !== 0x42 || buf[1] !== 0x4d) {
        throw new Error(`invalid BMP header in staged bundle: ${rel}`);
      }
      const declaredSize = buf.readUInt32LE(2);
      const dibHeaderSize = buf.readUInt32LE(14);
      if (dibHeaderSize < 40 || declaredSize > buf.length) {
        throw new Error(`malformed BMP DIB/size header in staged bundle: ${rel}`);
      }
    } else if (lower.endsWith(".ico")) {
      const buf = fs.readFileSync(full);
      if (buf.length < 22 || buf.readUInt16LE(0) !== 0 || buf.readUInt16LE(2) !== 1) {
        throw new Error(`invalid ICO header in staged bundle: ${rel}`);
      }
      const count = buf.readUInt16LE(4);
      if (count === 0 || buf.length < 6 + count * 16) {
        throw new Error(`truncated ICO directory in staged bundle: ${rel}`);
      }
      for (let i = 0; i < count; i++) {
        const base = 6 + i * 16;
        const w = buf.readUInt8(base) || 256;
        const h = buf.readUInt8(base + 1) || 256;
        const bytesInRes = buf.readUInt32LE(base + 8);
        const offset = buf.readUInt32LE(base + 12);
        if (bytesInRes === 0 || offset < 6 + count * 16 || offset + bytesInRes > buf.length) {
          throw new Error(`invalid ICO frame #${i} bounds in staged bundle: ${rel}`);
        }
        const frame = buf.subarray(offset, offset + bytesInRes);
        if (frame.length >= 24 && frame.subarray(0, 8).equals(pngSig)) {
          if (frame.readUInt32BE(16) !== w || frame.readUInt32BE(20) !== h) {
            throw new Error(`ICO PNG frame #${i} dimension mismatch in staged bundle: ${rel}`);
          }
        }
      }
    } else if (dedupMode && lower.endsWith(".exe")) {
      const bytes = fs.readFileSync(full);
      if (windows) verifyPE(bytes, rel);
      const digest = crypto.createHash("sha256").update(bytes).digest("hex");
      const prev = exeDigests.get(digest);
      if (prev) {
        throw new Error(`duplicate .exe payload in deduplicated staged bundle: ${prev} and ${rel} (${digest})`);
      }
      exeDigests.set(digest, rel);
    }
  }
}
walk(root);

if (dedupMode) {
  const manifestPath = path.join(root, "bin", "hardlinks.tsv");
  if (!fs.existsSync(manifestPath)) {
    throw new Error("deduplicated staged bundle is missing bin/hardlinks.tsv");
  }
  const seenAliases = new Set();
  const lines = fs.readFileSync(manifestPath, "utf8").split(/\r?\n/);
  for (const raw of lines) {
    const line = raw.trim();
    if (!line || line.startsWith("#")) continue;
    const parts = line.split("\t");
    if (parts.length !== 2) {
      throw new Error(`invalid hardlinks.tsv line: ${raw}`);
    }
    const [aliasRel, targetRel] = parts;
    if (!isSafeRel(aliasRel) || !isSafeRel(targetRel) || aliasRel === targetRel) {
      throw new Error(`unsafe hardlinks.tsv entry: ${aliasRel} -> ${targetRel}`);
    }
    if (seenAliases.has(aliasRel)) {
      throw new Error(`duplicate alias in hardlinks.tsv: ${aliasRel}`);
    }
    seenAliases.add(aliasRel);
    const targetFull = path.join(root, targetRel);
    if (!fs.existsSync(targetFull) || !fs.statSync(targetFull).isFile() || fs.statSync(targetFull).size === 0) {
      throw new Error(`hardlinks.tsv target missing or empty: ${targetRel}`);
    }
    if (fs.existsSync(path.join(root, aliasRel))) {
      throw new Error(`hardlinks.tsv alias must not also be stored as a file: ${aliasRel}`);
    }
  }
}
NODE
fi

printf '%s\n' "$VERSION" > "$STAGE/VERSION"
touch "$STAGE/.tofu-prebuilt"

echo "staged lean native bundle: $STAGE (Tofu $VERSION, multicall enabled)"
