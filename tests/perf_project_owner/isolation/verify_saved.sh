#!/bin/sh
# Offline verification of the *saved* synthetic samples/traces; no app import.
set -eu
repo=$(CDPATH= cd -- "$(dirname -- "$0")/../../.." && pwd -P)
cd "$repo"
: "${TMPDIR:?Set TMPDIR to this task's private scratch parent}"
s=$(mktemp -d "${TMPDIR%/}/owner-verify-XXXXXXXX")
mkdir -p "$s/home" "$s/tmp" "$s/config" "$s/cache" "$s/data" "$s/tofu" "$s/project"
run_offline() {
  env -i PATH=/usr/bin:/bin LC_ALL=C.UTF-8 SCRATCH="$s" HOME="$s/home" TMPDIR="$s/tmp" \
    XDG_CONFIG_HOME="$s/config" XDG_CACHE_HOME="$s/cache" XDG_DATA_HOME="$s/data" \
    TOFU_DATA_DIR="$s/tofu" TOFU_PROJECT_PATH="$s/project" \
    /usr/bin/python3 -I tests/perf_project_owner/fault_offline_runner.py "$@"
}
run_offline /usr/bin/python3 -O -I tests/perf_project_owner/isolation/verify_record.py \
  tests/perf_project_owner/evidence/backend-current/test-output.txt "$s/current.json"
cmp "$s/current.json" tests/perf_project_owner/backend_current.json
run_offline /usr/bin/python3 -O -I tests/perf_project_owner/isolation/verify_frontend_trace.py \
  tests/perf_project_owner/evidence/frontend-current/*.network.trace
for name in components preserved-red; do
  gzip -dc "tests/perf_project_owner/evidence/frontend-current/$name.output.txt.gz" > "$s/$name.output.txt"
  actual=$(sha256sum "$s/$name.output.txt" | awk '{print $1}')
  expected=$(cat "tests/perf_project_owner/evidence/frontend-current/$name.output.txt.sha256")
  if [ "$actual" != "$expected" ]; then printf 'frontend output hash mismatch: %s\n' "$name" >&2; exit 1; fi
done
gzip -dc tests/perf_project_owner/evidence/backend-current/network.trace.gz > "$s/network.trace"
actual=$(sha256sum "$s/network.trace" | awk '{print $1}')
expected=$(cat tests/perf_project_owner/evidence/backend-current/network.trace.sha256)
if [ "$actual" != "$expected" ]; then printf 'backend trace hash mismatch\n' >&2; exit 1; fi
run_offline /usr/bin/python3 -O -I tests/perf_project_owner/isolation/check_trace.py "$s/network.trace"
printf 'Saved samples, source snapshots, frontend trace and backend trace verified.\n'
