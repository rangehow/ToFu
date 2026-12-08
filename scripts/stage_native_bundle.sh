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
# Under Git Bash/MSYS/Cygwin the native binaries carry the `.exe` suffix.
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

# Native Windows toolchains emit `.exe` next to the same crate name. Select the
# real source and destination names here so the staged tree stays platform
# native instead of shipping extensionless PE binaries.
EXE_SUFFIX=""
case "$(uname -s)" in
  MINGW*|MSYS*|CYGWIN*) EXE_SUFFIX=".exe" ;;
esac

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
  # Windows packaging keeps the linker output as produced: the Git Bash
  # `strip` is not the Rust toolchain's strip and PE rewriting is not part of
  # the supported native path.
  [[ -z "$EXE_SUFFIX" ]] || return 0
  command -v strip >/dev/null 2>&1 || return 0
  # GNU strip accepts --strip-debug; BSD strip (macOS) uses -S.
  strip --strip-debug "$file" 2>/dev/null || strip -S "$file" 2>/dev/null || true
}

copy_bin() {
  local source="${1}${EXE_SUFFIX}"
  local destination="${2:-$1}${EXE_SUFFIX}"
  if [[ -n "$EXE_SUFFIX" ]]; then
    [[ -f "$source" ]] || { echo "missing executable: $source" >&2; exit 1; }
  else
    [[ -x "$source" ]] || { echo "missing executable: $source" >&2; exit 1; }
  fi
  mkdir -p "$(dirname -- "$STAGE/$destination")"
  cp "$source" "$STAGE/$destination"
  strip_debug "$STAGE/$destination"
}

copy_bin target/release/tofu
copy_bin target/release/tofu-manager
copy_bin target/release/tofu-db
copy_bin target/release/tofu-sql-authority
copy_bin target/release/tofu-engine
copy_bin target/release/tofu-server
copy_bin target/release/tofu-mcp-host
copy_bin target/release/tofu-project-cli
copy_bin target/release/tofu-overleaf-mcp
copy_bin target/release/tofu-node

printf '%s\n' "$VERSION" > "$STAGE/VERSION"
echo "staged native bundle: $STAGE (Tofu $VERSION)"
