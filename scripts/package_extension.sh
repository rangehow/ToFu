#!/usr/bin/env bash
# Build the development or store extension archive under dist/.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SRC_DIR="$REPO_ROOT/browser_extension"
OUT_DIR="$REPO_ROOT/dist"

case "$#:${1:-}" in
  0:) MANIFEST="$SRC_DIR/manifest.json"; SUFFIX="" ;;
  1:--store) MANIFEST="$REPO_ROOT/docs/chrome-web-store/manifest.store.json"; SUFFIX="-store" ;;
  *) echo "Usage: scripts/package_extension.sh [--store]" >&2; exit 2 ;;
esac

for tool in node zip unzip; do
  command -v "$tool" >/dev/null || { echo "ERROR: missing $tool" >&2; exit 1; }
done
VERSION="$(node -e '
  const { readFileSync } = require("node:fs");
  const manifest = JSON.parse(readFileSync(process.argv[1], "utf8"));
  if (typeof manifest.version !== "string" || !/^[0-9]+(?:\.[0-9]+)*$/.test(manifest.version)) {
    process.exitCode = 1;
  } else {
    process.stdout.write(manifest.version);
  }
' "$MANIFEST")" || { echo "ERROR: invalid extension manifest $MANIFEST" >&2; exit 1; }

OUT_ZIP="$OUT_DIR/tofu-browser-bridge-${VERSION}${SUFFIX}.zip"
mkdir -p "$OUT_DIR"
WORK="$(mktemp -d "$OUT_DIR/.extension-package.XXXXXX")"
trap 'rm -rf -- "$WORK"' EXIT
STAGE="$WORK/content"
mkdir -p "$STAGE/worker"

# Build from the released runtime files only.
FILES=(background.js origin_marker.js popup.html popup.js icon16.png icon48.png icon128.png)
for name in "${FILES[@]}"; do
  cp -p "$SRC_DIR/$name" "$STAGE/"
done
cp -p "$SRC_DIR"/worker/*.js "$STAGE/worker/"
cp -p "$MANIFEST" "$STAGE/manifest.json"
CANDIDATE="$WORK/package.zip"
(
  cd "$STAGE"
  zip -q -X "$CANDIDATE" manifest.json "${FILES[@]}" worker/*.js
)
unzip -tqq "$CANDIDATE"
node -e 'require("node:fs").renameSync(process.argv[1], process.argv[2])' "$CANDIDATE" "$OUT_ZIP"
echo "[package] contents:"
unzip -Z1 "$OUT_ZIP"
echo "[package] wrote $OUT_ZIP"
