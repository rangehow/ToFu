#!/usr/bin/env bash
# Build the native Tofu desktop artifact for this host.
#
# The app is the native runtime tree plus one launcher entry: `Tofu` is the
# `tofu` binary copied under its desktop name; it starts `tofu-server`, opens
# the browser and runs `tofu-node --tray` (packages/tofu-cli/src/desktop_launcher.rs).
# There is no PyInstaller, bundled interpreter or `_internal/` tree.
#
# Usage: scripts/build_desktop_bundle.sh [--skip-build] [--deb] [--out DIR] [--bin-dir DIR] [--profile release|dist]
#
# Outputs (Linux):   dist/Tofu-<version>-linux-<arch>.tar.gz
#                    dist/Tofu-<version>-linux-<arch>.deb   (with --deb)
# Outputs (macOS):   dist/Tofu-<version>-macos-<arch>.dmg   (when hdiutil exists)
# Outputs (Windows): dist/Tofu-<version>-windows-<arch>.zip (Git Bash/MSYS,
#                    packaged with PowerShell Compress-Archive)
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

SKIP_BUILD=0
BUILD_DEB=0
BIN_DIR=""
PROFILE=""
OUT="${TOFU_DIST_DIR:-$ROOT/dist}"
while [[ "$#" -gt 0 ]]; do
  case "$1" in
    --skip-build) SKIP_BUILD=1; shift ;;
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
STAGE_ARGS=()
[[ -n "$PROFILE" ]] && STAGE_ARGS+=(--profile "$PROFILE")
[[ -n "$BIN_DIR" ]] && STAGE_ARGS+=(--bin-dir "$BIN_DIR")
scripts/stage_native_bundle.sh "${STAGE_ARGS[@]}" "$STAGE" "$VERSION"

# Desktop entry payload. `Tofu` is the same binary; argv[0] selects the
# launcher. Native Windows keeps the `.exe` suffix and does not take the Linux
# menu/install metadata.
if [[ -f "$STAGE/bin/tofu.exe" ]]; then
  cp "$STAGE/bin/tofu.exe" "$STAGE/Tofu.exe"
elif [[ -f "$STAGE/target/release/tofu.exe" ]]; then
  cp "$STAGE/target/release/tofu.exe" "$STAGE/Tofu.exe"
else
  cp "$STAGE/bin/tofu" "$STAGE/Tofu"
  cp desktop/tofu.desktop "$STAGE/tofu.desktop"
  cp desktop/install-linux.sh "$STAGE/install.sh"
  chmod +x "$STAGE/Tofu" "$STAGE/install.sh" 2>/dev/null || true
fi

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
    if [[ -f "$APP/Contents/Resources/target/release/tofu-db" ]]; then
      cp "$APP/Contents/Resources/target/release/tofu-db" \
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
      rm -f "$DMG"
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
      (cd "$OUT" && shasum -a 256 "$(basename "$DMG")" > "$(basename "$DMG").sha256")
      echo "built: $DMG"
    else
      echo "staged macOS app: $APP (hdiutil unavailable; unsigned local build)"
    fi
    ;;
  MINGW*|MSYS*|CYGWIN*)
    case "$(uname -m)" in
      x86_64|amd64) ARCH=x86_64 ;;
      aarch64|arm64) ARCH=aarch64 ;;
      *) echo "unsupported Windows architecture: $(uname -m)" >&2; exit 1 ;;
    esac
    # A portable ZIP must not silently omit a production binary, contract, or
    # built frontend manifest. Check the staged tree so launcher and payload agree.
    for required in \
      VERSION \
      .tofu-prebuilt \
      index.html \
      static/vite/manifest.json \
      contracts/storage_v2.json \
      contracts/native_storage_connection_v2.json \
      README-Windows.txt \
      Create-Tofu-Shortcut.ps1 \
      Tofu.exe \
      bin/tofu.exe \
      bin/tofu-manager.exe \
      bin/tofu-db.exe \
      bin/tofu-sql-authority.exe \
      bin/tofu-engine.exe \
      bin/tofu-server.exe \
      bin/tofu-mcp-host.exe \
      bin/tofu-project-cli.exe \
      bin/tofu-overleaf-mcp.exe \
      bin/tofu-node.exe \
      target/release/tofu.exe \
      target/release/tofu-manager.exe \
      target/release/tofu-db.exe \
      target/release/tofu-sql-authority.exe \
      target/release/tofu-engine.exe \
      target/release/tofu-server.exe \
      target/release/tofu-mcp-host.exe \
      target/release/tofu-project-cli.exe \
      target/release/tofu-overleaf-mcp.exe \
      target/release/tofu-node.exe; do
      [[ -e "$STAGE/$required" ]] || { echo "incomplete staged payload: $required" >&2; exit 1; }
      if [[ "$required" != ".tofu-prebuilt" ]]; then
        [[ -s "$STAGE/$required" ]] || { echo "empty staged payload file: $required" >&2; exit 1; }
      fi
    done
    if command -v node >/dev/null 2>&1 && [[ -f "$ROOT/scripts/frontend_bundle_digest.mjs" ]]; then
      node "$ROOT/scripts/frontend_bundle_digest.mjs" --project "$STAGE" --quiet >/dev/null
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
    rm -f "$ZIP" "$ZIP.sha256"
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
\$stage = $(ps_quote "$STAGE_WIN")
\$zip = $(ps_quote "$ZIP_WIN")
\$sha = $(ps_quote "$SHA_WIN")
\$name = $(ps_quote "$(basename "$ZIP")")
Compress-Archive -Path (\$stage + '\*') -DestinationPath \$zip -CompressionLevel Optimal -Force
\$hash = (Get-FileHash -LiteralPath \$zip -Algorithm SHA256).Hash.ToLowerInvariant()
[System.IO.File]::WriteAllText(\$sha, \"\$hash  \$name\" + [char]10)
"
    [[ -s "$ZIP" ]] || { echo "zip was not created: $ZIP" >&2; exit 1; }
    [[ -s "$ZIP.sha256" ]] || { echo "checksum was not created: $ZIP.sha256" >&2; exit 1; }
    echo "built: $ZIP"
    ;;
  *)
    echo "unsupported host: $(uname -s); stage kept at $STAGE" >&2
    exit 1
    ;;
esac
