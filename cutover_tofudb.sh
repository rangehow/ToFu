#!/usr/bin/env bash
# Compatibility entry point for receipts from the former SQLite importer.
set -eu

usage() {
  cat <<'HELP'
usage: bash cutover_tofudb.sh [--status | --help]

  --status  read the last legacy cutover receipt, if one exists
  --help    show this help

The full SQLite-to-TofuDB importer needs a native replacement. See
docs/runbooks/TOFUDB_CUTOVER.md for the current storage boundary.
HELP
}

case "$#:${1:-}" in
  0:|1:-h|1:--help) usage ;;
  1:--status)
    project="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
    receipt="$project/data/.cutover_tofudb_status"
    if [[ -f "$receipt" ]]; then
      cat -- "$receipt"
    else
      echo "no cutover status yet"
    fi
    ;;
  1:--launch|1:--run)
    echo "SQLite-to-TofuDB cutover is unavailable until the native importer is ready." >&2
    echo "See docs/runbooks/TOFUDB_CUTOVER.md." >&2
    exit 1
    ;;
  *) usage >&2; exit 2 ;;
esac
