#!/bin/sh
# Reproduce the synthetic jsdom checks in env -i with the strict socket guard.
# No real browser, network server, production data, or inherited user profile.
set -eu
repo=$(CDPATH= cd -- "$(dirname -- "$0")/../../.." && pwd -P)
cd "$repo"
: "${TMPDIR:?Set TMPDIR to this task's private scratch parent}"
scratch=$(mktemp -d "${TMPDIR%/}/owner-front-XXXXXXXX")
mkdir -p "$scratch/home" "$scratch/tmp" "$scratch/config" "$scratch/cache" "$scratch/data" "$scratch/tofu" "$scratch/project"
node=$(command -v node)
node_dir=$(dirname "$node")
if [ ! -x /usr/bin/strace ]; then printf 'strace is required\n' >&2; exit 2; fi
printf 'OWNER_FRONT_ARTIFACT_DIR=%s\n' "$scratch"
run_case() {
  name=$1; shift
  set +e
  env -i PATH="$node_dir:/usr/bin:/bin" LC_ALL=C.UTF-8 SCRATCH="$scratch" \
    HOME="$scratch/home" TMPDIR="$scratch/tmp" XDG_CONFIG_HOME="$scratch/config" \
    XDG_CACHE_HOME="$scratch/cache" XDG_DATA_HOME="$scratch/data" \
    TOFU_DATA_DIR="$scratch/tofu" TOFU_PROJECT_PATH="$scratch/project" \
    /usr/bin/strace -f -e trace=network -s 0 -o "$scratch/$name.network.trace" \
    /usr/bin/python3 -I tests/perf_project_owner/fault_offline_runner.py "$@" > "$scratch/$name.output.txt" 2>&1
  code=$?
  set -e
  printf '\n--- %s (exit %s) ---\n' "$name" "$code"
  cat "$scratch/$name.output.txt"
  printf '%s\n' "$code" > "$scratch/$name.exit"
  if [ "$code" -ne 0 ]; then failures=$((failures + 1)); fi
}
failures=0
run_case guard /usr/bin/python3 -I tests/perf_project_owner/fault_guard_selftest.py
run_case node-guard "$node" tests/perf_project_owner/fault_node_guard.test.cjs
run_case components "$node" node_modules/vitest/vitest.mjs run \
  --config tests/perf_project_owner/frontend.revalidate.vitest.config.mjs --no-cache --no-fsModuleCache --reporter=dot
run_case preserved-red "$node" node_modules/vitest/vitest.mjs run \
  --config tests/perf_project_owner/frontend.revalidate.vitest.config.mjs tests/perf_project_owner/read_join.test.ts \
  --environment node --no-cache --no-fsModuleCache --reporter=dot
printf '\nOWNER_FRONT_ARTIFACT_DIR=%s\nOWNER_FRONT_FAILED_COMMANDS=%s\n' "$scratch" "$failures"
if [ "$failures" -ne 0 ]; then exit 1; fi
