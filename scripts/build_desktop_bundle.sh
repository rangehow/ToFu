#!/usr/bin/env bash
# Build the native Tofu desktop artifact for this host or prebuilt Windows binaries.
#
# The app is the native runtime tree plus one launcher entry: `Tofu` is the
# `tofu` binary copied under its desktop name; it starts `tofu-server`, opens
# the browser and runs `tofu-node --tray` (packages/tofu-desktop/src/launcher/).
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
if [[ -n "$BIN_DIR" ]]; then
  BIN_DIR="$(cd "$BIN_DIR" && pwd)"
fi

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
    # Use readdir via find for the Unix name: MSYS stat() resolves `tofu` to `tofu.exe`.
    unix_tofu=""
    if [[ -n "$BIN_DIR" && -d "$BIN_DIR" ]]; then
      unix_tofu="$(find "$BIN_DIR" -maxdepth 1 -name tofu -print -quit 2>/dev/null)"
    fi
    if [[ -n "$BIN_DIR" && -f "$BIN_DIR/tofu.exe" && -z "$unix_tofu" ]]; then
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
    win_pkg_args=(
      --root "$ROOT"
      --stage "$STAGE"
      --out "$OUT"
      --version "$VERSION"
      --arch "$ARCH"
      --host-os "$HOST_OS"
      --server-commit "$SERVER_COMMIT"
      --build-fingerprint "$BUILD_FINGERPRINT"
    )
    if [[ "$PORTABLE_ZIP" -eq 1 ]]; then
      win_pkg_args+=(--portable-zip)
    fi
    bash "$ROOT/desktop/windows/package.sh" "${win_pkg_args[@]}"
    ;;
  *)
    echo "unsupported host: $(uname -s); stage kept at $STAGE" >&2
    exit 1
    ;;
esac
