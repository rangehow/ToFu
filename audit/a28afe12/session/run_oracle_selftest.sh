#!/bin/sh
# Self-check the audit oracle, not the candidate or a production fix.
# Application lib is never imported; socket/DNS guard is installed first.
set -eu
AUDIT=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
ROOT=$(CDPATH= cd -- "$AUDIT/../../.." && pwd -P)
S=$(mktemp -d "${TMPDIR:?TMPDIR must point to task scratch}/a28-oracle-selftest.XXXXXXXX")
trap 'rm -rf -- "$S"' EXIT HUP INT TERM
mkdir -p "$S/guard" "$S/home" "$S/tmp" "$S/xdg-config" "$S/xdg-cache" "$S/xdg-data" "$S/data/config" "$S/uv-cache" "$S/candidate"
cp "$AUDIT/sitecustomize.py" "$S/guard/sitecustomize.py"
cp "$AUDIT/probe.py" "$AUDIT/test_terminal_retry_oracle.py" "$S/"
printf '%s\n' '{"presets":{"opus":"synthetic-audit-canary-model"}}' > "$S/data/config/server_config.json"
printf '%s\n' '{"debug_mode":true}' > "$S/data/config/features.json"
PYTHON=$(readlink -f "$ROOT/.venv/bin/python3")
STDLIB=/mnt/rangehow/miniconda3/lib/python3.12
printf 'oracle_selftest=synthetic-only; no candidate application import\n'
printf 'isolation=env-i+scratch+pre-import-Python-guard; OS namespace not used\n'
printf 'probe_sha256='; sha256sum "$S/probe.py" | cut -d ' ' -f1
printf 'guard_sha256='; sha256sum "$S/guard/sitecustomize.py" | cut -d ' ' -f1
cd "$S"
set +e
timeout 120s env -i PATH=/usr/bin:/bin LC_ALL=C.UTF-8 \
    HOME="$S/home" TMPDIR="$S/tmp" XDG_CONFIG_HOME="$S/xdg-config" \
    XDG_CACHE_HOME="$S/xdg-cache" XDG_DATA_HOME="$S/xdg-data" UV_CACHE_DIR="$S/uv-cache" \
    TOFU_DATA_DIR="$S/data" TOFU_PROJECT_PATH="$S/candidate" TOFU_PROCESS_ROLE=all \
    PYTHONDONTWRITEBYTECODE=1 PYTHONNOUSERSITE=1 \
    PYTHONPATH="$S/guard:$S" AUDIT_SCRATCH="$S" AUDIT_DEPENDENCIES="$STDLIB" \
    AUDIT_CANARY="$AUDIT/outside-canary.txt" AUDIT_PROBE="$S/test_terminal_retry_oracle.py" \
    "$PYTHON" -S -c 'import sitecustomize; assert sitecustomize.GUARD_ACTIVE; import os,runpy; runpy.run_path(os.environ["AUDIT_PROBE"], run_name="__main__")' </dev/null
status=$?
set -e
printf 'python_exit=%s\n' "$status"
exit "$status"
