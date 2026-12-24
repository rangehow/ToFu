#!/usr/bin/env bash
# Build the native Tofu desktop artifact for this host or prebuilt Windows binaries.
#
# The app is the native runtime tree plus one launcher entry: `Tofu` is the
# `tofu` binary copied under its desktop name; it starts `tofu-server`, opens
# the browser and runs `tofu-node --tray` (packages/tofu-cli/src/desktop_launcher.rs).
# There is no PyInstaller, bundled interpreter or `_internal/` tree.
#
# Usage: scripts/build_desktop_bundle.sh [--skip-build] [--deb] [--portable-zip] [--out DIR] [--bin-dir DIR] [--profile release|dist]
#
# Outputs (Linux):   dist/Tofu-<version>-linux-<arch>.tar.gz
#                    dist/Tofu-<version>-linux-<arch>.deb   (with --deb)
# Outputs (macOS):   dist/Tofu-<version>-macos-<arch>.dmg   (when hdiutil exists)
# Outputs (Windows): dist/Tofu-<version>-windows-<arch>.exe (Inno Setup, Git Bash or Wine)
#                    --portable-zip builds a portable .zip instead.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

SKIP_BUILD=0
BUILD_DEB=0
PORTABLE_ZIP=0
BIN_DIR=""
PROFILE=""
OUT="${TOFU_DIST_DIR:-$ROOT/dist}"
while [[ "$#" -gt 0 ]]; do
  case "$1" in
    --skip-build) SKIP_BUILD=1; shift ;;
    --portable-zip) PORTABLE_ZIP=1; shift ;;
    --deb) BUILD_DEB=1; shift ;;
    --out) OUT="${2:?--out requires a directory}"; shift 2 ;;
    --bin-dir) BIN_DIR="${2:?--bin-dir requires a directory}"; shift 2 ;;
    --profile) PROFILE="${2:?--profile requires release or dist}"; shift 2 ;;
    -h|--help)
      sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

VERSION="$(tr -d '[:space:]' < "$ROOT/VERSION")"
[[ -n "$VERSION" ]] || { echo "VERSION is empty" >&2; exit 1; }
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"

if [[ "$SKIP_BUILD" -eq 0 ]]; then
  make build-native
  if [[ ! -d node_modules ]]; then
    npm ci
  fi
  npm run build:frontend
fi

STAGE="$OUT/desktop/Tofu"
STAGE_ARGS=(--profile "${PROFILE:-release}")
[[ -n "$BIN_DIR" ]] && STAGE_ARGS+=(--bin-dir "$BIN_DIR")
RESOLVED_BIN_DIR="$BIN_DIR"
if [[ -z "$RESOLVED_BIN_DIR" ]]; then
  if [[ -d "$ROOT/target/${PROFILE:-release}" ]]; then
    RESOLVED_BIN_DIR="$ROOT/target/${PROFILE:-release}"
  elif [[ -d "$ROOT/target/dist" ]]; then
    RESOLVED_BIN_DIR="$ROOT/target/dist"
  else
    RESOLVED_BIN_DIR="$ROOT/target/release"
  fi
fi
HOST_OS="$(uname -s)"
TARGET_OS="$HOST_OS"
case "$HOST_OS" in
  MINGW*|MSYS*|CYGWIN*) TARGET_OS=Windows ;;
  Linux)
    # Match stage_native_bundle.sh's detection of an EXE-only cross build.
    if [[ -n "$BIN_DIR" && -f "$BIN_DIR/tofu.exe" && ! -f "$BIN_DIR/tofu" ]]; then
      TARGET_OS=Windows
      [[ "$PORTABLE_ZIP" -eq 0 ]] || { echo "portable ZIP requires Windows" >&2; exit 2; }
    fi
    ;;
esac
case "$TARGET_OS" in
  Darwin)
    # Cross-builds on Apple Silicon must resolve the payload architecture before
    # staging so stage_native_bundle.sh validates Mach-O headers at staging time.
    if [[ -f "$RESOLVED_BIN_DIR/tofu" ]] && command -v lipo >/dev/null 2>&1; then
      ARCH="$(lipo -archs "$RESOLVED_BIN_DIR/tofu")"
    else
      case "$(uname -m)" in
        arm64|aarch64) ARCH=arm64 ;;
        x86_64|amd64) ARCH=x86_64 ;;
        *) echo "unsupported macOS architecture: $(uname -m)" >&2; exit 1 ;;
      esac
    fi
    case "$ARCH" in
      arm64|x86_64) ;;
      *) echo "unsupported macOS architecture: $ARCH" >&2; exit 1 ;;
    esac
    STAGE_ARGS+=(--platform "darwin-$ARCH")
    ;;
  Windows)
    # Detect Windows PE target architecture from tofu.exe (0x8664 vs 0xaa64) so
    # cross-packaging uses the payload's CPU rather than host uname -m.
    ARCH=""
    if [[ -f "$RESOLVED_BIN_DIR/tofu.exe" ]] && command -v node >/dev/null 2>&1; then
      ARCH="$(node - "$RESOLVED_BIN_DIR/tofu.exe" <<'NODE'
const fs = require("node:fs");
const bytes = fs.readFileSync(process.argv[2]);
if (bytes.length >= 0x40 && bytes.toString("latin1", 0, 2) === "MZ") {
  const pe = bytes.readUInt32LE(0x3c);
  if (pe >= 0x40 && pe + 6 <= bytes.length && bytes.readUInt32LE(pe) === 0x4550) {
    const machine = bytes.readUInt16LE(pe + 4);
    if (machine === 0x8664) process.stdout.write("x86_64");
    else if (machine === 0xaa64) process.stdout.write("aarch64");
  }
}
NODE
      )"
    fi
    if [[ -z "$ARCH" ]]; then
      case "$(uname -m)" in
        x86_64|amd64) ARCH=x86_64 ;;
        aarch64|arm64) ARCH=aarch64 ;;
        *) echo "unsupported Windows architecture: $(uname -m)" >&2; exit 1 ;;
      esac
    fi
    STAGE_ARGS+=(--platform "windows-$ARCH")
    ;;
esac
scripts/stage_native_bundle.sh "${STAGE_ARGS[@]}" "$STAGE" "$VERSION"

SERVER_COMMIT="$(git -C "$ROOT" rev-parse HEAD 2>/dev/null || echo unknown)"
FRONTEND_TREE_SHA="$(node "$ROOT/scripts/frontend_bundle_digest.mjs" --project "$STAGE" |
  node -e 'const {treeSha256} = JSON.parse(require("node:fs").readFileSync(0, "utf8"));
    if (!/^[0-9a-f]{64}$/.test(treeSha256)) throw new Error("missing frontend tree digest");
    process.stdout.write(treeSha256);')"
BUILD_FINGERPRINT="rust-native:${VERSION}:${SERVER_COMMIT:0:12}:${FRONTEND_TREE_SHA:0:12}"

write_attestation() {
  local artifact="$1"
  local os_name="$2"
  local arch_name="$3"
  local fmt="$4"
  local label="$5"
  local sha_file="${artifact}.sha256"
  local sha_val=""
  if [[ -f "$sha_file" ]]; then
    sha_val="$(awk '{print tolower($1)}' "$sha_file" | tr -d '[:space:]')"
  elif command -v sha256sum >/dev/null 2>&1; then
    sha_val="$(sha256sum "$artifact" | awk '{print tolower($1)}')"
  elif command -v shasum >/dev/null 2>&1; then
    sha_val="$(shasum -a 256 "$artifact" | awk '{print tolower($1)}')"
  fi
  local size_bytes
  size_bytes="$(wc -c < "$artifact" | tr -d '[:space:]')"
  local built_at
  built_at="$(date +%s)"
  local fname
  fname="$(basename "$artifact")"
  cat > "${artifact}.attestation.json" <<JSON
{
  "filename": "${fname}",
  "os": "${os_name}",
  "arch": "${arch_name}",
  "label": "${label}",
  "version": "${VERSION}",
  "kind": "full",
  "source": "built",
  "runtime_kind": "rust-native",
  "format": "${fmt}",
  "size": ${size_bytes},
  "sha256": "${sha_val}",
  "server_commit": "${SERVER_COMMIT}",
  "build_fingerprint": "${BUILD_FINGERPRINT}",
  "built_at": ${built_at}
}
JSON
}

# Desktop entry payload. `Tofu` is the same binary; argv[0] selects the
# launcher. Native Windows keeps the `.exe` suffix and moves `bin/tofu.exe` to
# `Tofu.exe` when deduplicated (recording `bin/tofu.exe -> Tofu.exe` in
# `bin/hardlinks.tsv`) so the ZIP never stores two copies of `tofu.exe`.
if [[ -f "$STAGE/bin/tofu.exe" ]]; then
  if [[ -f "$STAGE/bin/hardlinks.tsv" ]]; then
    mv "$STAGE/bin/tofu.exe" "$STAGE/Tofu.exe"
    awk -F'\t' -v OFS='\t' '
      /^#/ || NF == 0 { print; next }
      !inserted { print "bin/tofu.exe", "Tofu.exe"; inserted = 1 }
      $2 == "bin/tofu.exe" { $2 = "Tofu.exe" }
      { print }
      END { if (!inserted) print "bin/tofu.exe", "Tofu.exe" }
    ' "$STAGE/bin/hardlinks.tsv" > "$STAGE/bin/hardlinks.tsv.tmp"
    mv "$STAGE/bin/hardlinks.tsv.tmp" "$STAGE/bin/hardlinks.tsv"
  else
    cp "$STAGE/bin/tofu.exe" "$STAGE/Tofu.exe"
  fi
elif [[ -f "$STAGE/target/release/tofu.exe" ]]; then
  cp "$STAGE/target/release/tofu.exe" "$STAGE/Tofu.exe"
else
  cp "$STAGE/bin/tofu" "$STAGE/Tofu"
  if [[ "$TARGET_OS" == "Linux" ]]; then
    cp desktop/tofu.desktop "$STAGE/tofu.desktop"
    cp desktop/install-linux.sh "$STAGE/install.sh"
    chmod +x "$STAGE/install.sh" 2>/dev/null || true
  fi
  chmod +x "$STAGE/Tofu" 2>/dev/null || true
fi

case "$TARGET_OS" in
  Linux)
    ARCH="$(node scripts/linux_desktop_arch.mjs "$STAGE")"
    TARBALL="$OUT/Tofu-${VERSION}-linux-${ARCH}.tar.gz"
    tar -C "$STAGE" -czf "$TARBALL" .
    TAR_ENTRIES="$(tar -tzf "$TARBALL")"
    for req in ./Tofu ./VERSION ./.tofu-prebuilt ./index.html ./bin/tofu-server ./bin/tofu-fabric ./static/vite/manifest.json ./static/icons/tofu.ico; do
      grep -Fxq "$req" <<< "$TAR_ENTRIES" || {
        echo "tarball missing required entry: $req" >&2
        exit 1
      }
    done
    if command -v sha256sum >/dev/null 2>&1; then
      (cd "$OUT" && sha256sum "$(basename "$TARBALL")" > "$(basename "$TARBALL").sha256")
    fi
    write_attestation "$TARBALL" "linux" "$ARCH" "tar.gz" "Linux (${ARCH}) native bundle"
    echo "built: $TARBALL"
    if [[ "$BUILD_DEB" -eq 1 ]]; then
      if command -v dpkg-deb >/dev/null 2>&1; then
        echo "note: the .deb installs under /opt; use the tarball for a writable per-user app root"
        desktop/build-deb.sh "$STAGE" "$VERSION" "$OUT"
        DEB_FILE="$OUT/Tofu-${VERSION}-linux-${ARCH}.deb"
        if [[ -f "$DEB_FILE" ]]; then
          if command -v sha256sum >/dev/null 2>&1; then
            (cd "$OUT" && sha256sum "$(basename "$DEB_FILE")" > "$(basename "$DEB_FILE").sha256")
          fi
          write_attestation "$DEB_FILE" "linux" "$ARCH" "deb" "Linux (${ARCH}) .deb package"
        fi
      else
        echo "skipped .deb: dpkg-deb not installed"
      fi
    fi
    ;;
  Darwin)
    # Cross-builds on Apple Silicon must use the payload's architecture.
    ARCH="$(lipo -archs "$STAGE/Tofu")"
    case "$ARCH" in
      arm64|x86_64) ;;
      *) echo "unsupported macOS architecture: $ARCH" >&2; exit 1 ;;
    esac
    APP="$OUT/desktop/Tofu.app"
    rm -rf "$APP"
    mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Frameworks" "$APP/Contents/Resources"
    cp "$STAGE/Tofu" "$APP/Contents/MacOS/Tofu"
    # The launcher resolves ../Resources as the application root.
    cp -a "$STAGE/." "$APP/Contents/Resources/"
    rm -f "$APP/Contents/Resources/Tofu"
    # Keep the storage engine visible where the release verifier expects it.
    if [[ -f "$APP/Contents/Resources/target/release/tofu-db" ]]; then
      cp "$APP/Contents/Resources/target/release/tofu-db" \
        "$APP/Contents/Frameworks/tofu-db"
    fi
    ICON_PLIST_ENTRY=""
    if command -v sips >/dev/null 2>&1 && command -v iconutil >/dev/null 2>&1 \
      && [[ -f "$APP/Contents/Resources/static/icons/pwa-512.png" ]]; then
      ICONSET_DIR="$OUT/desktop/Tofu.iconset"
      rm -rf "$ICONSET_DIR"
      mkdir -p "$ICONSET_DIR"
      ICON_SRC="$APP/Contents/Resources/static/icons/pwa-512.png"
      for sz in 16 32 128 256 512; do
        sips -z "$sz" "$sz" "$ICON_SRC" --out "$ICONSET_DIR/icon_${sz}x${sz}.png" >/dev/null 2>&1 || true
        sz2=$((sz * 2))
        if [[ "$sz2" -le 512 ]]; then
          sips -z "$sz2" "$sz2" "$ICON_SRC" --out "$ICONSET_DIR/icon_${sz}x${sz}@2x.png" >/dev/null 2>&1 || true
        fi
      done
      if iconutil -c icns "$ICONSET_DIR" -o "$APP/Contents/Resources/Tofu.icns" >/dev/null 2>&1; then
        ICON_PLIST_ENTRY="  <key>CFBundleIconFile</key><string>Tofu</string>"
      fi
      rm -rf "$ICONSET_DIR"
    fi
    cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>com.tofu.desktop</string>
  <key>CFBundleName</key><string>Tofu</string>
  <key>CFBundleDisplayName</key><string>Tofu</string>
  <key>CFBundleExecutable</key><string>Tofu</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>${VERSION}</string>
  <key>CFBundleVersion</key><string>${VERSION}</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>CFBundleURLTypes</key>
  <array>
    <dict>
      <key>CFBundleURLName</key><string>com.tofu.desktop.url</string>
      <key>CFBundleURLSchemes</key>
      <array>
        <string>tofu</string>
      </array>
    </dict>
  </array>
${ICON_PLIST_ENTRY}
</dict>
</plist>
PLIST
    if command -v codesign >/dev/null 2>&1; then
      if [[ -n "${APPLE_SIGNING_IDENTITY:-}" ]]; then
        codesign --force --deep --options runtime --timestamp --sign "$APPLE_SIGNING_IDENTITY" "$APP"
      else
        codesign --force --deep --sign - "$APP"
      fi
    fi
    if command -v hdiutil >/dev/null 2>&1; then
      DMG_ROOT="$OUT/desktop/dmg"
      rm -rf "$DMG_ROOT"
      mkdir -p "$DMG_ROOT"
      cp -a "$APP" "$DMG_ROOT/"
      ln -s /Applications "$DMG_ROOT/Applications"
      DMG="$OUT/Tofu-${VERSION}-macos-${ARCH}.dmg"
      rm -f "$DMG" "$DMG.sha256" "$DMG.attestation.json"
      hdiutil create -volname Tofu -srcfolder "$DMG_ROOT" -ov -format UDZO "$DMG" >/dev/null
      if [[ -n "${APPLE_SIGNING_IDENTITY:-}" ]] && command -v codesign >/dev/null 2>&1; then
        codesign --force --timestamp --sign "$APPLE_SIGNING_IDENTITY" "$DMG"
      fi
      if [[ -n "${APPLE_NOTARY_APPLE_ID:-}" && -n "${APPLE_NOTARY_TEAM_ID:-}" && -n "${APPLE_NOTARY_APP_PASSWORD:-}" ]] && command -v xcrun >/dev/null 2>&1; then
        xcrun notarytool submit "$DMG" \
          --apple-id "$APPLE_NOTARY_APPLE_ID" \
          --team-id "$APPLE_NOTARY_TEAM_ID" \
          --password "$APPLE_NOTARY_APP_PASSWORD" \
          --wait
        xcrun stapler staple "$DMG"
      fi
      trust=unsigned
      if [[ -n "${APPLE_SIGNING_IDENTITY:-}" ]]; then
        trust="${APPLE_NOTARY_TEAM_ID:?signed DMG verification requires a team ID}"
      fi
      bash "$ROOT/scripts/verify_macos_dmg.sh" "$DMG" "$ARCH" "$VERSION" "$trust"
      (cd "$OUT" && shasum -a 256 "$(basename "$DMG")" > "$(basename "$DMG").sha256")
      write_attestation "$DMG" "macos" "$ARCH" "dmg" "macOS (${ARCH}) DMG"
      echo "built: $DMG"
    else
      echo "staged macOS app: $APP (hdiutil unavailable; unsigned local build)"
    fi
    ;;
  Windows)
    # A Windows package must not silently omit a production binary, contract, icon,
    # or built frontend manifest, and must store each unique `.exe` once
    # (aliases live in `bin/hardlinks.tsv` and `target/release/` is omitted).
    for required in \
      VERSION \
      .tofu-prebuilt \
      index.html \
      static/vite/manifest.json \
      static/icons/tofu.ico \
      contracts/storage_v2.json \
      contracts/native_storage_connection_v2.json \
      README-Windows.txt \
      Create-Tofu-Shortcut.ps1 \
      Tofu.exe \
      bin/hardlinks.tsv \
      bin/tofu-db.exe \
      bin/tofu-sql-authority.exe \
      bin/tofu-server.exe \
      bin/tofu-overleaf-mcp.exe \
      bin/tofu-fabric.exe \
      bin/tofu-node.exe; do
      [[ -e "$STAGE/$required" ]] || { echo "incomplete staged payload: $required" >&2; exit 1; }
      if [[ "$required" != ".tofu-prebuilt" ]]; then
        [[ -s "$STAGE/$required" ]] || { echo "empty staged payload file: $required" >&2; exit 1; }
      fi
    done
    if [[ -e "$STAGE/target/release" ]]; then
      echo "unexpected target/release directory in deduplicated Windows stage" >&2
      exit 1
    fi
    if command -v node >/dev/null 2>&1; then
      node - "$STAGE" <<'NODE'
const crypto = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");
const root = process.argv[2];

function isSafeRel(rel) {
  if (!rel || rel.startsWith("/") || rel.includes("\\") || rel.includes(":")) return false;
  return rel.split("/").every((seg) => seg && seg !== "." && seg !== "..");
}

const links = new Map();
for (const raw of fs.readFileSync(path.join(root, "bin", "hardlinks.tsv"), "utf8").split(/\r?\n/)) {
  const line = raw.trim();
  if (!line || line.startsWith("#")) continue;
  const parts = line.split("\t");
  if (parts.length !== 2) throw new Error(`invalid hardlinks.tsv line: ${raw}`);
  const [aliasRel, targetRel] = parts;
  if (!isSafeRel(aliasRel) || !isSafeRel(targetRel) || aliasRel === targetRel) {
    throw new Error(`unsafe hardlinks.tsv entry: ${aliasRel} -> ${targetRel}`);
  }
  if (links.has(aliasRel)) throw new Error(`duplicate alias in hardlinks.tsv: ${aliasRel}`);
  links.set(aliasRel, targetRel);
}
for (const [aliasRel, targetRel] of links) {
  if (links.has(targetRel)) {
    throw new Error(`chained hardlinks.tsv target is forbidden: ${aliasRel} -> ${targetRel}`);
  }
  const targetPath = path.join(root, targetRel);
  if (!fs.existsSync(targetPath) || !fs.statSync(targetPath).isFile() || fs.statSync(targetPath).size === 0) {
    throw new Error(`hardlinks.tsv target missing or empty: ${targetRel}`);
  }
  if (fs.existsSync(path.join(root, aliasRel))) {
    throw new Error(`hardlinks.tsv alias must not duplicate a file in stage: ${aliasRel}`);
  }
}

const logicalBins = [
  "Tofu.exe",
  "bin/tofu.exe",
  "bin/tofu-manager.exe",
  "bin/tofu-db.exe",
  "bin/tofu-sql-authority.exe",
  "bin/tofu-engine.exe",
  "bin/tofu-server.exe",
  "bin/tofu-mcp-host.exe",
  "bin/tofu-project-cli.exe",
  "bin/tofu-overleaf-mcp.exe",
  "bin/tofu-node.exe",
  "bin/tofu-fabric.exe",
];
for (const rel of logicalBins) {
  const hasFile = fs.existsSync(path.join(root, rel));
  const hasLink = links.has(rel);
  if (hasFile === hasLink) {
    throw new Error(`logical binary must be either canonical file or hardlink alias (not both/neither): ${rel}`);
  }
}

const digests = new Map();
function walk(dir) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      walk(full);
      continue;
    }
    if (!entry.isFile() || !entry.name.toLowerCase().endsWith(".exe")) continue;
    const rel = path.relative(root, full).split(path.sep).join("/");
    const digest = crypto.createHash("sha256").update(fs.readFileSync(full)).digest("hex");
    const prev = digests.get(digest);
    if (prev) {
      throw new Error(`duplicate .exe payload in Windows stage: ${prev} and ${rel} (${digest})`);
    }
    digests.set(digest, rel);
  }
}
walk(root);
NODE
    fi
    if command -v node >/dev/null 2>&1 && [[ -f "$ROOT/scripts/frontend_bundle_digest.mjs" ]]; then
      node "$ROOT/scripts/frontend_bundle_digest.mjs" --project "$STAGE" --quiet >/dev/null
    fi

    if [[ "$PORTABLE_ZIP" -eq 0 ]]; then
      # ISCC's bootstrap executable can be 32-bit even for a 64-bit payload.
      # The staged executables above determine the installer architecture.
      target_arch=x64compatible
      [[ "$ARCH" != aarch64 ]] || target_arch=arm64
      compiler="$(command -v ISCC.exe || true)"
      if [[ -z "$compiler" && "$HOST_OS" != Linux ]]; then
        compiler="/c/Program Files (x86)/Inno Setup 6/ISCC.exe"
      fi
      [[ -x "$compiler" ]] || { echo "Inno Setup compiler (ISCC.exe) is required" >&2; exit 1; }
      compile=("$compiler")
      convert_path=cygpath
      if [[ "$HOST_OS" == Linux ]]; then
        compile=(wine "$compiler")
        convert_path=winepath
      fi
      output_win="$("$convert_path" -w "$OUT")"
      stage_win="$("$convert_path" -w "$STAGE")"
      script_win="$("$convert_path" -w "$ROOT/desktop/windows/Tofu.iss")"
      base="Tofu-${VERSION}-windows-${ARCH}"
      setup="$OUT/$base.exe"
      rm -f "$setup" "$setup.sha256" "$setup.attestation.json"
      MSYS2_ARG_CONV_EXCL='*' "${compile[@]}" /Qp "/O$output_win" "/F$base" \
        "/DStageDir=$stage_win" "/DTargetArch=$target_arch" "/DAppVersion=$VERSION" "$script_win"
      [[ -s "$setup" ]] || { echo "missing Windows installer: $setup" >&2; exit 1; }
      (cd "$OUT" && sha256sum "$base.exe" > "$base.exe.sha256")
      write_attestation "$setup" "windows" "$ARCH" "exe" "Windows ($ARCH)"
      echo "built: $setup"
      exit 0
    fi

    POWERSHELL=""
    for candidate in pwsh powershell powershell.exe; do
      if command -v "$candidate" >/dev/null 2>&1; then
        POWERSHELL="$candidate"
        break
      fi
    done
    [[ -n "$POWERSHELL" ]] || {
      echo "PowerShell (pwsh or powershell) is required to create the Windows zip" >&2
      exit 1
    }
    command -v cygpath >/dev/null 2>&1 || {
      echo "cygpath is required to translate paths for PowerShell" >&2
      exit 1
    }

    ps_quote() {
      local value="$1"
      [[ "$value" != *"'"* ]] || { echo "path contains a single quote: $value" >&2; exit 1; }
      printf "'%s'" "$value"
    }

    ZIP="$OUT/Tofu-${VERSION}-windows-${ARCH}.zip"
    rm -f "$ZIP" "$ZIP.sha256" "$ZIP.attestation.json"
    # Compress-Archive and Get-FileHash only accept native Windows paths.
    STAGE_WIN="$(cygpath -w "$STAGE")"
    ZIP_WIN="$(cygpath -w "$ZIP")"
    SHA_WIN="$(cygpath -w "$ZIP.sha256")"
    # -Path treats []*? as wildcards; a literal stage path must not contain
    # them or the archive would silently select the wrong entries.
    case "$STAGE_WIN" in
      *'['*|*']'*|*'*'*|*'?'*)
        echo "stage path contains PowerShell wildcard characters: $STAGE_WIN" >&2
        exit 1
        ;;
    esac
    "$POWERSHELL" -NoProfile -NonInteractive -Command "
\$ErrorActionPreference = 'Stop'
\$ProgressPreference = 'SilentlyContinue'
Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem
\$stage = $(ps_quote "$STAGE_WIN")
\$zip = $(ps_quote "$ZIP_WIN")
\$sha = $(ps_quote "$SHA_WIN")
\$name = $(ps_quote "$(basename "$ZIP")")
\$parseErrors = \$null
[void][System.Management.Automation.Language.Parser]::ParseFile((Join-Path \$stage 'Create-Tofu-Shortcut.ps1'), [ref]\$null, [ref]\$parseErrors)
if (\$parseErrors -and \$parseErrors.Count -gt 0) {
  throw ('Create-Tofu-Shortcut.ps1 parse error: ' + \$parseErrors[0].Message)
}
\$stagePrefix = \$stage.TrimEnd('\', '/') + [System.IO.Path]::DirectorySeparatorChar
\$files = Get-ChildItem -LiteralPath \$stage -Recurse -File -Force | Sort-Object FullName
\$outZip = [System.IO.Compression.ZipFile]::Open(\$zip, [System.IO.Compression.ZipArchiveMode]::Create)
try {
  foreach (\$f in \$files) {
    \$rel = \$f.FullName.Substring(\$stagePrefix.Length).Replace('\', '/')
    [void][System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile(\$outZip, \$f.FullName, \$rel, [System.IO.Compression.CompressionLevel]::Optimal)
  }
} finally {
  \$outZip.Dispose()
}
\$archive = [System.IO.Compression.ZipFile]::OpenRead(\$zip)
try {
  \$entries = @(\$archive.Entries | ForEach-Object { \$_.FullName.Replace('\', '/') })
  \$required = @(
    'Tofu.exe',
    'VERSION',
    '.tofu-prebuilt',
    'index.html',
    'bin/tofu-server.exe',
    'bin/tofu-db.exe',
    'bin/tofu-sql-authority.exe',
    'bin/tofu-overleaf-mcp.exe',
    'bin/tofu-node.exe',
    'bin/tofu-fabric.exe',
    'bin/hardlinks.tsv',
    'static/vite/manifest.json',
    'static/icons/tofu.ico',
    'contracts/storage_v2.json',
    'contracts/native_storage_connection_v2.json',
    'README-Windows.txt',
    'Create-Tofu-Shortcut.ps1'
  )
  foreach (\$req in \$required) {
    if (-not (\$entries -contains \$req)) {
      throw ('ZIP missing required entry: ' + \$req)
    }
  }
  \$bad = \$entries | Where-Object { \$_ -match '(^|/)_internal/|(^|/)__pycache__/|\\.bmp\$|\\.nsi\$|\\.pyc\$' }
  if (\$bad) {
    throw ('ZIP contains forbidden legacy artifact: ' + (\$bad -join ', '))
  }
  \$dupTarget = \$entries | Where-Object { \$_ -match '^target/release/.*\\.exe\$' }
  if (\$dupTarget) {
    throw ('ZIP contains duplicated target/release executable: ' + (\$dupTarget -join ', '))
  }
  \$sha256 = [System.Security.Cryptography.SHA256]::Create()
  \$seenExe = @{}
  try {
    foreach (\$entry in \$archive.Entries) {
      \$entryName = \$entry.FullName.Replace('\', '/')
      if (-not \$entryName.EndsWith('.exe', [System.StringComparison]::OrdinalIgnoreCase)) { continue }
      \$stream = \$entry.Open()
      try {
        \$digest = [System.BitConverter]::ToString(\$sha256.ComputeHash(\$stream)).Replace('-', '').ToLowerInvariant()
      } finally {
        \$stream.Dispose()
      }
      if (\$seenExe.ContainsKey(\$digest)) {
        throw ('ZIP contains duplicate .exe payload: ' + \$seenExe[\$digest] + ' and ' + \$entryName + ' (' + \$digest + ')')
      }
      \$seenExe[\$digest] = \$entryName
    }
  } finally {
    \$sha256.Dispose()
  }
  \$manifestEntry = \$archive.Entries | Where-Object { \$_.FullName.Replace('\', '/') -eq 'bin/hardlinks.tsv' } | Select-Object -First 1
  \$reader = New-Object System.IO.StreamReader(\$manifestEntry.Open(), [System.Text.Encoding]::UTF8)
  try {
    \$links = @{}
    while (\$null -ne (\$rawLine = \$reader.ReadLine())) {
      \$line = \$rawLine.Trim()
      if (-not \$line -or \$line.StartsWith('#')) { continue }
      \$parts = \$line.Split([char]9)
      if (\$parts.Length -ne 2) { throw ('ZIP hardlinks.tsv invalid line: ' + \$rawLine) }
      \$aliasRel = \$parts[0]
      \$targetRel = \$parts[1]
      if (-not (\$entries -contains \$targetRel)) { throw ('ZIP hardlinks.tsv target missing: ' + \$targetRel) }
      if (\$entries -contains \$aliasRel) { throw ('ZIP hardlinks.tsv alias duplicated as file: ' + \$aliasRel) }
      \$links[\$aliasRel] = \$targetRel
    }
    foreach (\$alias in @('bin/tofu.exe', 'bin/tofu-engine.exe', 'bin/tofu-mcp-host.exe', 'bin/tofu-project-cli.exe')) {
      if (-not \$links.ContainsKey(\$alias)) { throw ('ZIP hardlinks.tsv missing alias: ' + \$alias) }
    }
    if (-not (\$entries -contains 'bin/tofu-manager.exe') -and -not \$links.ContainsKey('bin/tofu-manager.exe')) {
      throw 'ZIP missing bin/tofu-manager.exe (neither file nor hardlinks.tsv alias)'
    }
  } finally {
    \$reader.Dispose()
  }
} finally {
  \$archive.Dispose()
}
\$hash = (Get-FileHash -LiteralPath \$zip -Algorithm SHA256).Hash.ToLowerInvariant()
[System.IO.File]::WriteAllText(\$sha, \"\$hash  \$name\" + [char]10)
"
    [[ -s "$ZIP" ]] || { echo "zip was not created: $ZIP" >&2; exit 1; }
    [[ -s "$ZIP.sha256" ]] || { echo "checksum was not created: $ZIP.sha256" >&2; exit 1; }
    if [[ "$ARCH" == "aarch64" ]]; then
      WIN_LABEL="Windows (ARM64) portable ZIP"
    else
      WIN_LABEL="Windows (x64) portable ZIP"
    fi
    write_attestation "$ZIP" "windows" "$ARCH" "zip" "$WIN_LABEL"
    echo "built: $ZIP"
    ;;
  *)
    echo "unsupported host: $(uname -s); stage kept at $STAGE" >&2
    exit 1
    ;;
esac
