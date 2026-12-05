#!/usr/bin/env bash
# Install the standalone native search CLI and MCP server from this checkout.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cargo_options=()
for option in "$@"; do
  case "$option" in
    -h|--help)
      printf '%s\n' 'Usage: ./install.sh [--root DIR] [--offline] [Cargo install options]' \
        'Installs tofu-search-cli and tofu-search-mcp from the locked Rust package.'
      exit 0
      ;;
    --all|--playwright|--pdf)
      printf 'The retired Python package provided %s. Run ./install.sh for the native tools.\n' "$option" >&2
      exit 2
      ;;
    --locked) ;;
    *) cargo_options+=("$option") ;;
  esac
done

exec cargo install --locked --path "$here/rust" \
  --bin tofu-search-cli --bin tofu-search-mcp "${cargo_options[@]}"
