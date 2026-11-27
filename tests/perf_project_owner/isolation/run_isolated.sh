#!/bin/sh
# Run synthetic pytest with env -i and a pre-import guard. No real browser.
# Artifacts are kept under the printed private scratch directory for review.
set -eu
repo=$(CDPATH= cd -- "$(dirname -- "$0")/../../.." && pwd -P)
cd "$repo"
: "${TMPDIR:?Set TMPDIR to this task's private scratch parent}"
base=$(mktemp -d "${TMPDIR%/}/owner-eval-XXXXXXXX")
root="$base/root"
canary="$base/outside/server_config.json"
mkdir -p "$root/home" "$root/tmp" "$root/xdg/Tofu/data/config" \
  "$root/xdg-config" "$root/xdg-cache" "$root/project" "$root/heartbeat" "$base/outside"
printf '{"__owner_eval_canary__":"synthetic-server"}\n' > "$root/xdg/Tofu/data/config/server_config.json"
printf '{"__owner_eval_canary__":"synthetic-features"}\n' > "$root/xdg/Tofu/data/config/features.json"
printf 'synthetic-canary-not-user-data\n' > "$canary"
chmod 000 "$canary"
packages=$(awk -F"'" '/site.addsitedir/ {print $2; exit}' .venv/lib/python3.12/site-packages/tofu-source-packages.pth)
if [ -z "$packages" ] || [ ! -d "$packages" ] || [ ! -x .venv/bin/python3 ]; then
  printf 'Missing existing project Python/package bridge; refusing to run\n' >&2
  exit 2
fi
if [ ! -x /usr/bin/strace ]; then
  printf 'strace unavailable; refusing to run without network observation\n' >&2
  exit 2
fi
printf 'OWNER_EVAL_ARTIFACT_DIR=%s\n' "$root"
set +e
env -i PATH=/usr/bin:/bin HOME="$root/home" USER=synthetic LOGNAME=synthetic \
  TMPDIR="$root/tmp" XDG_DATA_HOME="$root/xdg" XDG_CONFIG_HOME="$root/xdg-config" \
  XDG_CACHE_HOME="$root/xdg-cache" UV_CACHE_DIR="$root/xdg-cache" \
  TOFU_DATA_DIR="$root/xdg/Tofu/data" TOFU_DATA_LAYOUT=xdg TOFU_PROJECT_PATH="$root/project" \
  TOFU_HEARTBEAT_DIR="$root/heartbeat" PYTHONNOUSERSITE=1 PYTHONDONTWRITEBYTECODE=1 \
  PYTHONPATH="$repo/tests/perf_project_owner/isolation:$repo" \
  OWNER_EVAL_ROOT="$root" OWNER_EVAL_REPO="$repo" OWNER_EVAL_PACKAGES="$packages" \
  OWNER_EVAL_CANARY="$canary" \
  /usr/bin/strace -f -e trace=network -s 0 -o "$root/network.trace" \
  "$repo/.venv/bin/python3" "$repo/tests/perf_project_owner/isolation/bootstrap.py" "$@" \
  > "$root/test-output.txt" 2>&1
run_status=$?
cat "$root/test-output.txt"
# Reenter the same clean environment and guard to summarize the trace.
env -i PATH=/usr/bin:/bin HOME="$root/home" USER=synthetic LOGNAME=synthetic \
  TMPDIR="$root/tmp" XDG_DATA_HOME="$root/xdg" XDG_CONFIG_HOME="$root/xdg-config" \
  XDG_CACHE_HOME="$root/xdg-cache" PYTHONNOUSERSITE=1 PYTHONDONTWRITEBYTECODE=1 \
  PYTHONPATH="$repo/tests/perf_project_owner/isolation:$repo" \
  OWNER_EVAL_ROOT="$root" OWNER_EVAL_REPO="$repo" OWNER_EVAL_PACKAGES="$packages" \
  OWNER_EVAL_CANARY="$canary" \
  "$repo/.venv/bin/python3" "$repo/tests/perf_project_owner/isolation/check_trace.py" "$root/network.trace" \
  > "$root/trace-summary.txt" 2>&1
trace_status=$?
cat "$root/trace-summary.txt"
printf 'OWNER_EVAL_TEST_EXIT=%s TRACE_CHECK_EXIT=%s\n' "$run_status" "$trace_status"
printf 'OWNER_EVAL_ARTIFACT_DIR=%s\n' "$root"
if [ "$trace_status" -ne 0 ]; then exit "$trace_status"; fi
exit "$run_status"
