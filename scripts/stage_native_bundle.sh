#!/usr/bin/env bash
# Stage one native Tofu runtime tree: the shared layout for server releases
# and the desktop bundle. Callers add packaging metadata (desktop entry, icons,
# installers) on top; the application payload stays identical.
#
# Usage: scripts/stage_native_bundle.sh <stage-dir> <version>
#
# The working tree must already contain the built frontend and every release
# binary. Generated frontend bytes are copied from the working tree; sources
# come from the exact Git commit, so the archive has no uncommitted changes.
set -euo pipefail

if [[ "$#" -ne 2 ]]; then
  echo "usage: scripts/stage_native_bundle.sh <stage-dir> <version>" >&2
  exit 2
fi

STAGE="$1"
VERSION="$2"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

[[ -n "$VERSION" ]] || { echo "version is required" >&2; exit 2; }

rm -rf "$STAGE"
mkdir -p "$STAGE"

# Application sources and static defaults at the build commit.
git archive --format=tar HEAD | tar -x -C "$STAGE"

# The validated Vite graph and composed sources are build outputs, not commit
# content. Replace their archived copies with the exact bytes just built.
for path in frontend scripts static; do
  [[ -d "$path" ]] || { echo "missing build input: $path" >&2; exit 1; }
  rm -rf "${STAGE:?}/$path"
  cp -a "$path" "$STAGE/"
done
for file in package.json package-lock.json tsconfig.json vite.config.mjs; do
  [[ -f "$file" ]] || { echo "missing build input: $file" >&2; exit 1; }
  cp -a "$file" "$STAGE/"
done

strip_debug() {
  local file="$1"
  command -v strip >/dev/null 2>&1 || return 0
  # GNU strip accepts --strip-debug; BSD strip (macOS) uses -S.
  strip --strip-debug "$file" 2>/dev/null || strip -S "$file" 2>/dev/null || true
}

copy_bin() {
  local source="$1"
  local destination="${2:-$1}"
  [[ -x "$source" ]] || { echo "missing executable: $source" >&2; exit 1; }
  mkdir -p "$(dirname -- "$STAGE/$destination")"
  cp "$source" "$STAGE/$destination"
  strip_debug "$STAGE/$destination"
}

copy_bin target/release/tofu
copy_bin target/release/tofu-manager
copy_bin packages/tofu-db/target/release/tofu-db
copy_bin packages/tofu-sql-authority/target/release/tofu-sql-authority
copy_bin packages/tofu-core-rs/target/release/tofu-engine
copy_bin packages/tofu-server/target/release/tofu-server
copy_bin packages/tofu-mcp/target/release/tofu-mcp-host
copy_bin packages/tofu-project/target/release/tofu-project-cli
copy_bin packages/tofu-tasks-runtime/target/release/tofu-tasks-runtime-cli
copy_bin target/release/tofu-overleaf-mcp
copy_bin packages/tofu-node/target/release/tofu-node

# The embedded engine library must sit beside the staged engine.
if [[ -f packages/tofu-db/target/release/libtofu_db.so ]]; then
  cp packages/tofu-db/target/release/libtofu_db.so \
    "$STAGE/packages/tofu-db/target/release/libtofu_db.so"
  strip_debug "$STAGE/packages/tofu-db/target/release/libtofu_db.so"
elif [[ -f packages/tofu-db/target/release/libtofu_db.dylib ]]; then
  cp packages/tofu-db/target/release/libtofu_db.dylib \
    "$STAGE/packages/tofu-db/target/release/libtofu_db.dylib"
  strip_debug "$STAGE/packages/tofu-db/target/release/libtofu_db.dylib"
fi

printf '%s\n' "$VERSION" > "$STAGE/VERSION"
echo "staged native bundle: $STAGE (Tofu $VERSION)"
