#!/usr/bin/env bash
# Compatibility entry for the retired Python SDK installer.
set -eu

usage() {
  printf '%s\n' 'The in-process Python SDK installer was retired with the Python runtime.' \
    'Install the native Tofu server with the repository-root install.sh.' \
    'See docs/INSTALL.md and clients/typescript/README.md for native API access.'
}

case "${1-}" in
  -h|--help) usage ;;
  *) usage >&2; exit 2 ;;
esac
