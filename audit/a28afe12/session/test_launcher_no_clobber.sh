#!/bin/sh
# Exercise a copied launcher with only synthetic command/guard/bridge stubs.
# No candidate/application imports, sockets, OS namespace operations or network.
set -eu
HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
BASE=$(mktemp -d "${TMPDIR:?TMPDIR must point to task scratch}/a28-launcher-fixture.XXXXXXXX")
trap 'rm -rf -- "$BASE"' EXIT HUP INT TERM
REPO="$BASE/repo"
AUDIT="$REPO/audit/a28afe12/session"
BIN="$BASE/bin"
mkdir -p "$AUDIT" "$REPO/.venv/bin" "$BIN" "$BASE/tmp"
cp "$HERE/run.sh" "$AUDIT/run.sh"
printf '%s\n' 'synthetic historical sentinel' > "$AUDIT/run.log"
printf '%s\n' 'synthetic placeholder guard' > "$AUDIT/sitecustomize.py"
printf '%s\n' 'synthetic placeholder probe' > "$AUDIT/probe.py"
printf '%s\n' 0 > "$AUDIT/outside-canary.txt"
printf '%s\n' 0 > "$REPO/git-exit"
cat > "$BIN/git" <<'STUB'
#!/bin/sh
set -eu
[ "${GIT_CONFIG_NOSYSTEM:-}" = 1 ]
[ -z "${INHERITED_SYNTHETIC_SECRET+x}" ]
rc=$(/bin/cat "$PWD/git-exit")
[ "$rc" -eq 0 ] || exit "$rc"
out=''
for arg do case "$arg" in --output=*) out=${arg#--output=} ;; esac; done
[ -n "$out" ]
exec /bin/tar -cf "$out" --files-from /dev/null
STUB
cat > "$BIN/timeout" <<'STUB'
#!/bin/sh
[ "${FAKE_TIMEOUT_EXIT:-0}" -eq 0 ] || exit "$FAKE_TIMEOUT_EXIT"
shift
exec "$@"
STUB
for name in unshare bwrap; do
    printf '#!/bin/sh\nexit 1\n' > "$BIN/$name"
done
cat > "$REPO/.venv/bin/python3" <<'STUB'
#!/bin/sh
set -eu
[ -z "${INHERITED_SYNTHETIC_SECRET+x}" ]
case "$HOME" in "$AUDIT_SCRATCH"/home) ;; *) exit 98 ;; esac
printf 'FAKE_PYTHON_ONLY scratch=%s\n' "$AUDIT_SCRATCH"
exit "$(/bin/cat "$AUDIT_CANARY")"
STUB
chmod 700 "$BIN/git" "$BIN/timeout" "$BIN/unshare" "$BIN/bwrap" "$REPO/.venv/bin/python3"
PATH="$BIN:/usr/bin:/bin"; export PATH
TMPDIR="$BASE/tmp"; export TMPDIR
INHERITED_SYNTHETIC_SECRET='fixture-value-must-be-scrubbed'; export INHERITED_SYNTHETIC_SECRET
before=$(sha256sum "$AUDIT/run.log")

run_case() {
    name=$1 expected=$2 python_exit=$3 git_exit=$4 timeout_exit=$5
    printf '%s\n' "$python_exit" > "$AUDIT/outside-canary.txt"
    printf '%s\n' "$git_exit" > "$REPO/git-exit"
    out=$(mktemp "$BASE/${name}.XXXXXXXX")
    set +e
    FAKE_TIMEOUT_EXIT="$timeout_exit" /bin/sh "$AUDIT/run.sh" > "$out" 2>&1
    actual=$?
    set -e
    [ "$actual" -eq "$expected" ] || { printf 'FAIL %s expected=%s actual=%s\n' "$name" "$expected" "$actual"; exit 1; }
    [ "$(sha256sum "$AUDIT/run.log")" = "$before" ] || { printf 'FAIL %s historical sentinel changed\n' "$name"; exit 1; }
    printf 'PASS %s exit=%s sentinel=unchanged\n' "$name" "$actual"
}

run_case success 0 0 0 0
run_case python_failure 37 37 0 0
run_case archive_failure 71 0 71 0
run_case timeout_failure 124 0 0 124

# Two concurrent calls must get distinct disposable scratch paths and not
# contend for the fixture's historical log or a fixed output destination.
printf '%s\n' 0 > "$AUDIT/outside-canary.txt"
printf '%s\n' 0 > "$REPO/git-exit"
out1=$(mktemp "$BASE/concurrent1.XXXXXXXX")
out2=$(mktemp "$BASE/concurrent2.XXXXXXXX")
/bin/sh "$AUDIT/run.sh" > "$out1" 2>&1 & p1=$!
/bin/sh "$AUDIT/run.sh" > "$out2" 2>&1 & p2=$!
wait "$p1"; wait "$p2"
s1=$(awk -F': ' '/^SCRATCH: / {print $2}' "$out1")
s2=$(awk -F': ' '/^SCRATCH: / {print $2}' "$out2")
[ -n "$s1" ] && [ -n "$s2" ] && [ "$s1" != "$s2" ]
[ ! -e "$s1" ] && [ ! -e "$s2" ]
[ "$(sha256sum "$AUDIT/run.log")" = "$before" ]
printf 'PASS concurrent scratch=distinct-and-cleaned sentinel=unchanged\n'
printf 'SUMMARY 5 PASS 0 FAIL 0 SKIP; only synthetic command stubs; no application import\n'
