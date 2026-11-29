#!/bin/sh
# Pure synthetic candidate replay; no project config, real store or network.
set -eu
HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
ROOT=$(CDPATH= cd -- "$HERE/../.." && pwd -P)
CANDIDATE=a28afe127bfae8582b83ea88fa9c50225495ffeb
VARIANT=${1:-retry}
case "$VARIANT" in
    retry) PROBE=retry_global_lock_probe.py ;;
    candidate-tests) PROBE=candidate_pytest_bootstrap.py ;;
    unknown-host|unknown-reader) PROBE=bridge_unknown_probe.py ;;
    *) echo 'usage: sh run_retry_probe.sh [retry|candidate-tests|unknown-host|unknown-reader]' >&2; exit 2 ;;
esac
BASE_TMP=${TMPDIR:?TMPDIR must point to the task scratch root}
OUTER=$(mktemp -d "$BASE_TMP/channel-a28-retry.XXXXXXXX")
trap 'rm -rf -- "$OUTER"' EXIT HUP INT TERM
S="$OUTER/isolated"
mkdir -p "$S/candidate" "$S/guard" "$S/home" "$S/tmp" "$S/xdg-config" "$S/xdg-cache" "$S/xdg-data" "$S/uv-cache" "$S/data/config"
printf '%s\n' synthetic-only > "$OUTER/external-canary.txt"
printf '%s\n' '{"presets":{"opus":"synthetic-audit-canary-model"}}' > "$S/data/config/server_config.json"
printf '%s\n' '{"debug_mode":true}' > "$S/data/config/features.json"
cp "$HERE/session/sitecustomize.py" "$S/guard/sitecustomize.py"
cp "$HERE/$PROBE" "$S/probe.py"
env -i PATH=/usr/bin:/bin HOME="$S/home" GIT_CONFIG_NOSYSTEM=1 git -C "$ROOT" archive --format=tar -o "$OUTER/candidate.tar" "$CANDIDATE"
tar -xf "$OUTER/candidate.tar" -C "$S/candidate"
PYTHON=$(readlink -f "$ROOT/.venv/bin/python3")
STDLIB=/mnt/rangehow/miniconda3/lib/python3.12
SHARED_SITE=/mnt/rangehow/github-recovery-2026-11/ToFu/.venv/lib/python3.12/site-packages
printf 'candidate=%s\nprobe=%s\n' "$CANDIDATE" "$PROBE"
printf 'guard_sha256='; sha256sum "$S/guard/sitecustomize.py" | cut -d ' ' -f1
printf 'isolation=env-i+scratch+pre-import-Python-guard; OS namespace not used\n'
printf 'network=no real traffic; guard canary only emulates loopback connect, DNS and external-file attempts\n'
printf 'python=%s\n' "$PYTHON"
cd "$S"
set +e
timeout 120s env -i PATH=/usr/bin:/bin LC_ALL=C.UTF-8 \
    HOME="$S/home" TMPDIR="$S/tmp" XDG_CONFIG_HOME="$S/xdg-config" \
    XDG_CACHE_HOME="$S/xdg-cache" XDG_DATA_HOME="$S/xdg-data" UV_CACHE_DIR="$S/uv-cache" \
    TOFU_DATA_DIR="$S/data" TOFU_PROJECT_PATH="$S/candidate" TOFU_PROCESS_ROLE=all \
    PYTHONDONTWRITEBYTECODE=1 PYTHONNOUSERSITE=1 PYTEST_DISABLE_PLUGIN_AUTOLOAD=1 \
    PYTHONPATH="$S/guard:$S/candidate:$SHARED_SITE" \
    AUDIT_SCRATCH="$S" AUDIT_DEPENDENCIES="$STDLIB:$SHARED_SITE" \
    AUDIT_CANARY="$OUTER/external-canary.txt" AUDIT_PROBE="$S/probe.py" AUDIT_VARIANT="$VARIANT" \
    "$PYTHON" -S -c 'import sitecustomize; assert sitecustomize.GUARD_ACTIVE; import os,runpy; runpy.run_path(os.environ["AUDIT_PROBE"], run_name="__main__")' </dev/null
status=$?
set -e
printf 'python_exit=%s\n' "$status"
exit "$status"
