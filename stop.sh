#!/usr/bin/env bash
# Compatibility entry point for the project-local Rust lifecycle manager.
set -eu

usage() {
  cat <<'HELP'
usage: bash stop.sh [-y]

Stop this checkout through the Rust lifecycle manager. A live worker
requires confirmation in a terminal or one-time approval from the Tofu UI.

  -y, --yes   skip the interactive prompt
  -h, --help  show this help
HELP
}

case "$#:${1:-}" in
  0:|1:-y|1:--yes) ;;
  1:-h|1:--help) usage; exit 0 ;;
  *) usage >&2; exit 2 ;;
esac

project="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
source "$project/scripts/native-lifecycle-cli.sh"
exec_native_lifecycle "$project" stop --ensure --require-approval --source legacy-stop.sh "$@"
