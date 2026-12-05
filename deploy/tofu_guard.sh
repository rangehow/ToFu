#!/usr/bin/env bash
# Compatibility entry point for installed legacy recovery cron jobs.
set -euo pipefail

usage() {
  cat <<'HELP'
usage: deploy/tofu_guard.sh [--ensure|--status|--install|--uninstall]

Ensure the Rust lifecycle manager is running, check its status, install
native recovery cron entries or remove legacy watchdog cron entries.
HELP
}

args=(--source legacy-tofu_guard.sh)
case "$#:${1:-}" in
  1:-h|1:--help) usage; exit 0 ;;
  0:|1:--ensure|1:--once|1:--loop|1:--start) action=ensure ;;
  1:--status) action=status ;;
  1:--install) action=install-recovery ;;
  1:--uninstall) action=install-recovery; args+=(--remove-legacy) ;;
  1:--stop)
    echo "The standalone watchdog is retired. Use tofu ctl stop to stop the managed worker." >&2
    exit 2
    ;;
  *) usage >&2; exit 2 ;;
esac

script_path="$(readlink -f -- "${BASH_SOURCE[0]}" 2>/dev/null || printf '%s' "${BASH_SOURCE[0]}")"
project="$(cd -- "$(dirname -- "$script_path")/.." && pwd -P)"
source "$project/scripts/native-lifecycle-cli.sh"
exec_native_lifecycle "$project" "$action" "${args[@]}"
