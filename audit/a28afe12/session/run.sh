#!/bin/sh
# Run from any directory. All application imports occur in the scrubbed child.
set -eu
AUDIT=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
ROOT=$(CDPATH= cd -- "$AUDIT/../../.." && pwd -P)
cd "$ROOT"
printf 'REPRO_COMMAND: sh audit/a28afe12/session/run.sh\n'
printf 'REPRO_OUTPUT: stdout/stderr; redirect to a separate file to preserve session/run.log\n'
printf 'CANDIDATE: a28afe127bfae8582b83ea88fa9c50225495ffeb\n'
printf 'ACTUAL_PROCESS_OS_LEVEL_ISOLATION: none (Python guard only)\n'
printf 'Namespace capability checks (these do not run the probe):\n'
if unshare --user --map-root-user --net /bin/echo USER_NET_NAMESPACE_AVAILABLE; then
    printf 'unshare capability: available, NOT USED by probe\n'
else
    printf 'unshare capability: unavailable\n'
fi
if bwrap --ro-bind /usr /usr --ro-bind /lib /lib --ro-bind /lib64 /lib64 --unshare-net -- /usr/bin/printf 'BWRAP_AVAILABLE\n'; then
    printf 'bwrap capability: available, NOT USED by probe\n'
else
    printf 'bwrap capability: unavailable\n'
fi

SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/session-probe.XXXXXXXX")
trap 'rm -rf -- "$SCRATCH"' EXIT HUP INT TERM
mkdir -p "$SCRATCH/candidate" "$SCRATCH/guard" "$SCRATCH/home" "$SCRATCH/tmp" \
    "$SCRATCH/xdg-config" "$SCRATCH/xdg-cache" "$SCRATCH/xdg-data" "$SCRATCH/data/config" "$SCRATCH/uv-cache"
env -i HOME="$SCRATCH/home" TMPDIR="$SCRATCH/tmp" XDG_CONFIG_HOME="$SCRATCH/xdg-config" \
    GIT_CONFIG_NOSYSTEM=1 PATH="${PATH:-/usr/bin:/bin}" \
    git archive --format=tar --output="$SCRATCH/candidate.tar" a28afe127bfae8582b83ea88fa9c50225495ffeb
tar -xf "$SCRATCH/candidate.tar" -C "$SCRATCH/candidate"
cp "$AUDIT/sitecustomize.py" "$SCRATCH/guard/sitecustomize.py"
cp "$AUDIT/probe.py" "$SCRATCH/probe.py"
printf '%s\n' '{"presets":{"opus":"synthetic-audit-canary-model"}}' > "$SCRATCH/data/config/server_config.json"
printf '%s\n' '{"debug_mode":true}' > "$SCRATCH/data/config/features.json"
ln -s "$AUDIT/outside-canary.txt" "$SCRATCH/external-canary-link"
PYTHON=$(readlink -f "$ROOT/.venv/bin/python3")
STDLIB=/mnt/rangehow/miniconda3/lib/python3.12
SHARED_SITE=/mnt/rangehow/github-recovery-2026-11/ToFu/.venv/lib/python3.12/site-packages
printf 'PYTHON_EXECUTABLE: %s\nSCRATCH: %s\n' "$PYTHON" "$SCRATCH"
printf 'PYTHONPATH_ORDER: scratch/guard : scratch/candidate : shared dependency site-packages\n'
printf 'LAUNCH: timeout 120s env -i HOME=<scratch>/home TMPDIR=<scratch>/tmp XDG_CONFIG_HOME=<scratch>/xdg-config XDG_CACHE_HOME=<scratch>/xdg-cache XDG_DATA_HOME=<scratch>/xdg-data UV_CACHE_DIR=<scratch>/uv-cache TOFU_DATA_DIR=<scratch>/data TOFU_PROJECT_PATH=<scratch>/candidate TOFU_PROCESS_ROLE=all PYTHONPATH=<scratch>/guard:<scratch>/candidate:<shared-site> PYTHONDONTWRITEBYTECODE=1 AUDIT_SCRATCH=<scratch> AUDIT_DEPENDENCIES=<stdlib>:<shared-site> AUDIT_CANARY=<audit>/outside-canary.txt AUDIT_PROBE=<scratch>/probe.py PATH=/usr/bin:/bin LC_ALL=C.UTF-8 <python> -S -c "import sitecustomize; import os, runpy; runpy.run_path(os.environ[\047AUDIT_PROBE\047], run_name=\047__main__\047)"\n'
cd "$SCRATCH"
set +e
timeout 120s env -i \
    HOME="$SCRATCH/home" TMPDIR="$SCRATCH/tmp" \
    XDG_CONFIG_HOME="$SCRATCH/xdg-config" XDG_CACHE_HOME="$SCRATCH/xdg-cache" XDG_DATA_HOME="$SCRATCH/xdg-data" \
    UV_CACHE_DIR="$SCRATCH/uv-cache" TOFU_DATA_DIR="$SCRATCH/data" TOFU_PROJECT_PATH="$SCRATCH/candidate" \
    TOFU_PROCESS_ROLE=all PYTHONPATH="$SCRATCH/guard:$SCRATCH/candidate:$SHARED_SITE" \
    PYTHONDONTWRITEBYTECODE=1 AUDIT_SCRATCH="$SCRATCH" AUDIT_DEPENDENCIES="$STDLIB:$SHARED_SITE" \
    AUDIT_CANARY="$AUDIT/outside-canary.txt" AUDIT_PROBE="$SCRATCH/probe.py" \
    PATH=/usr/bin:/bin LC_ALL=C.UTF-8 \
    "$PYTHON" -S -c 'import sitecustomize; import os, runpy; runpy.run_path(os.environ["AUDIT_PROBE"], run_name="__main__")' </dev/null
STATUS=$?
set -e
printf 'PYTHON_EXIT_CODE: %s\n' "$STATUS"
printf 'SCRATCH_DISPOSAL: trap removes only the mktemp directory above\n'
exit "$STATUS"
