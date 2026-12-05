#!/usr/bin/env bash
# Launch personal Compose through the same Rust owner as a local install.
set -euo pipefail
umask 077

project="$(pwd -P)"
case "${TOFU_DEPLOYMENT_MODE:-personal}" in
    personal|distributed) ;;
    *) printf 'TOFU_DEPLOYMENT_MODE must be personal or distributed\n' >&2; exit 2 ;;
esac
if [[ "${TOFU_DEPLOYMENT_MODE:-personal}" = distributed || -n "${TOFU_STORAGE_CONNECTION_FILE:-}" ]]; then
    exec tofu serve
fi
export TOFU_DATA_LAYOUT="${TOFU_DATA_LAYOUT:-intree}"

manager_pid=
startup_pid=
shutdown() {
    if [[ -n "$startup_pid" ]]; then
        kill -TERM "$startup_pid" 2>/dev/null || true
        wait "$startup_pid" 2>/dev/null || true
    fi
    if [[ -n "$manager_pid" ]]; then
        kill -TERM "$manager_pid" 2>/dev/null || true
        wait "$manager_pid" 2>/dev/null || true
    fi
}
trap shutdown EXIT
trap 'exit 143' TERM
trap 'exit 130' INT

tofu install source --project "$project" --no-launch &
startup_pid=$!
wait "$startup_pid"
startup_pid=

tofu manager --source-root "$project" --stop-source-on-exit &
manager_pid=$!

tofu ctl ensure --project "$project" --no-launch &
startup_pid=$!
wait "$startup_pid"
startup_pid=

tofu ctl start --project "$project" --wait 120 &
startup_pid=$!
wait "$startup_pid"
startup_pid=

result=0
wait "$manager_pid" || result=$?
manager_pid=
exit "$result"
