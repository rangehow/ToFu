#!/usr/bin/env bash
# Build the native Tofu desktop artifact for this host.
#
# The app is the native runtime tree plus one launcher entry: `Tofu` is the
# `tofu` binary copied under its desktop name; it starts `tofu-server`, opens
# the browser and runs `tofu-node --tray` (packages/tofu-cli/src/desktop_launcher.rs).
# There is no PyInstaller, bundled interpreter or `_internal/` tree.
#
# Usage: scripts/build_desktop_bundle.sh [--skip-build] [--deb] [--out DIR]
#
# Outputs (Linux):  dist/Tofu-<version>-linux-<arch>.tar.gz
#                   dist/Tofu-<version>-linux-<arch>.deb   (with --deb)
# Outputs (macOS):  dist/Tofu-<version>-macos-<arch>.dmg   (when hdiutil exists)
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

SKIP_BUILD=0
BUILD_DEB=0
OUT="${TOFU_DIST_DIR:-$ROOT/dist}"
while [[ "$#" -gt 0 ]]; do
  case "$1" in
    --skip-build) SKIP_BUILD=1; shift ;;
    --deb) BUILD_DEB=1; shift ;;
    --out) OUT="${2:?--out requires a directory}"; shift 2 ;;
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
scripts/stage_native_bundle.sh "$STAGE" "$VERSION"

# Desktop entry payload. `Tofu` is the same binary; argv[0] selects the
# launcher. On Windows the copy is `Tofu.exe`.
if [[ -f "$STAGE/target/release/tofu.exe" ]]; then
  cp "$STAGE/target/release/tofu.exe" "$STAGE/Tofu.exe"
else
  cp "$STAGE/target/release/tofu" "$STAGE/Tofu"
fi
cp desktop/tofu.desktop "$STAGE/tofu.desktop"
cp desktop/install-linux.sh "$STAGE/install.sh"
chmod +x "$STAGE/Tofu" "$STAGE/install.sh" 2>/dev/null || true

case "$(uname -s)" in
  Linux)
    case "$(uname -m)" in
      x86_64|amd64) ARCH=x86_64 ;;
      aarch64|arm64) ARCH=aarch64 ;;
      *) echo "unsupported Linux architecture: $(uname -m)" >&2; exit 1 ;;
    esac
    TARBALL="$OUT/Tofu-${VERSION}-linux-${ARCH}.tar.gz"
    tar -C "$STAGE" -czf "$TARBALL" .
    if command -v sha256sum >/dev/null 2>&1; then
      (cd "$OUT" && sha256sum "$(basename "$TARBALL")" > "$(basename "$TARBALL").sha256")
    fi
    echo "built: $TARBALL"
    if [[ "$BUILD_DEB" -eq 1 ]]; then
      if command -v dpkg-deb >/dev/null 2>&1; then
        echo "note: the .deb installs under /opt; use the tarball for a writable per-user app root"
        desktop/build-deb.sh "$STAGE" "$VERSION" "$OUT"
      else
        echo "skipped .deb: dpkg-deb not installed"
      fi
    fi
    ;;
  Darwin)
    case "$(uname -m)" in
      arm64) ARCH=arm64 ;;
      x86_64) ARCH=x86_64 ;;
      *) echo "unsupported macOS architecture: $(uname -m)" >&2; exit 1 ;;
    esac
    APP="$OUT/desktop/Tofu.app"
    rm -rf "$APP"
    mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Frameworks" "$APP/Contents/Resources"
    cp "$STAGE/Tofu" "$APP/Contents/MacOS/Tofu"
    # The launcher resolves ../Resources as the application root.
    cp -a "$STAGE/." "$APP/Contents/Resources/"
    rm -f "$APP/Contents/Resources/Tofu"
    # Keep the storage engine visible where the release verifier expects it.
    if [[ -f "$APP/Contents/Resources/packages/tofu-db/target/release/tofu-db" ]]; then
      cp "$APP/Contents/Resources/packages/tofu-db/target/release/tofu-db" \
        "$APP/Contents/Frameworks/tofu-db"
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
</dict>
</plist>
PLIST
    if command -v codesign >/dev/null 2>&1; then
      codesign --force --deep --sign - "$APP"
    fi
    if command -v hdiutil >/dev/null 2>&1; then
      DMG_ROOT="$OUT/desktop/dmg"
      rm -rf "$DMG_ROOT"
      mkdir -p "$DMG_ROOT"
      cp -a "$APP" "$DMG_ROOT/"
      ln -s /Applications "$DMG_ROOT/Applications"
      DMG="$OUT/Tofu-${VERSION}-macos-${ARCH}.dmg"
      rm -f "$DMG"
      hdiutil create -volname Tofu -srcfolder "$DMG_ROOT" -ov -format UDZO "$DMG" >/dev/null
      (cd "$OUT" && shasum -a 256 "$(basename "$DMG")" > "$(basename "$DMG").sha256")
      echo "built: $DMG"
    else
      echo "staged macOS app: $APP (hdiutil unavailable; unsigned local build)"
    fi
    ;;
  *)
    echo "unsupported host: $(uname -s); stage kept at $STAGE" >&2
    exit 1
    ;;
esac
