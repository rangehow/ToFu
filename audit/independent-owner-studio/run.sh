#!/usr/bin/env bash
# Offline, non-default, read-only production audit. Logs stay here; source snapshots use TMPDIR.
set -euo pipefail
export GIT_NO_LAZY_FETCH=1 GIT_TERMINAL_PROMPT=0
ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
cd "$ROOT"
BASE="$ROOT/audit/independent-owner-studio"
NEW=a6ff46ec93155332991e34e5b3e4d06c5345900e
OLD=b60c9dbdebfa7ad174dd14752caec10a8103411d
command -v node >/dev/null || { echo 'UNKNOWN: node missing'; exit 2; }
node -e 'for (const m of ["jsdom", "esbuild"]) { try { console.log(`${m}: ${require.resolve(m)}`) } catch { console.error(`UNKNOWN: ${m} unavailable locally`); process.exitCode = 2 } }' || exit 2
umask 077
mkdir -p "$BASE/runs"
RUN=$(mktemp -d "$BASE/runs/run.XXXXXXXX")
# Only this fresh, uniquely named source snapshot is temporary. Keep the
# manifest, all assertions, and complete raw counterexamples in $RUN.
SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/studio-owner-audit.XXXXXXXX")
trap 'rm -r -- "$SCRATCH"' EXIT
mkdir -p "$SCRATCH/candidate" "$SCRATCH/old"
printf 'Audit logs: %s\n' "$RUN"
git --no-optional-locks archive "$NEW" frontend/src | tar -x -C "$SCRATCH/candidate"
git --no-optional-locks archive "$OLD" frontend/src | tar -x -C "$SCRATCH/old"
{
  printf 'candidate commit %s\nold commit %s\n' "$NEW" "$OLD"
  node --version
  for rev in "$NEW" "$OLD"; do
    printf '\n== %s production blobs ==\n' "$rev"
    git --no-optional-locks ls-tree "$rev" \
      frontend/src/features/world/{app,live,journal,facts,panel,brief,model,office,scene}.ts \
      frontend/src/api/{transport,errors}.ts \
      frontend/src/api/endpoint-registry/{project,folders,ports}.ts
  done
} > "$RUN/manifest.txt"
failed=0
for rev in candidate old; do
  printf '\n== %s ==\n' "$rev"
  set +e
  AUDIT_TREES="$SCRATCH" AUDIT_REV="$rev" node "$BASE/studio-audit.cjs" | tee "$RUN/$rev.log"
  code=${PIPESTATUS[0]}
  set -e
  printf '%s exit=%d\n' "$rev" "$code"
  if ((code != 0)); then failed=1; fi
done
printf '\nManifest, assertion failures and complete synthetic counterexamples: %s\n' "$RUN"
printf 'Fixed source archives in TMPDIR are removed on exit; reproduce with this script.\n'
exit "$failed"
