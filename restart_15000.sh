#!/usr/bin/env bash
# Compatibility entry point for the project-local Rust lifecycle manager.
set -eu

usage() {
  cat <<'HELP'
usage: bash restart_15000.sh

Restart this checkout through the Rust lifecycle manager. A live worker
requires human approval. PORT can override the configured listener port.

  -h, --help  show this help
HELP
}

case "$#:${1:-}" in
  0:) ;;
  1:-h|1:--help) usage; exit 0 ;;
  *) usage >&2; exit 2 ;;
esac

if [[ -n "${PYTEST_CURRENT_TEST:-}" || "${TOFU_TESTING:-}" == 1 ||
      "${TOFU_ALLOW_LIFECYCLE_TEST:-}" == 1 ]]; then
  echo "restart_15000.sh: refusing production lifecycle control from a test process" >&2
  exit 3
fi

script_path="$(readlink -f -- "${BASH_SOURCE[0]}" 2>/dev/null || printf '%s' "${BASH_SOURCE[0]}")"
script_root="$(cd -- "$(dirname -- "$script_path")" && pwd -P)"
project="${TOFU_PROJECT_ROOT:-$script_root}"
project="$(cd -- "$project" && pwd -P)"
source "$script_root/scripts/native-lifecycle-cli.sh"
exec_native_lifecycle "$project" restart --ensure --require-approval --source legacy-restart_15000.sh --wait 40
