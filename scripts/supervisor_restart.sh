#!/usr/bin/env bash
# ════════════════════════════════════════════════════════════════
#  supervisor_restart.sh — ask the supervisor to restart, read its answer
# ════════════════════════════════════════════════════════════════
#
#  `deploy_local.sh` publishes a release slot and then has to get the supervisor
#  to exec it. That request is the deploy's only mutating step whose confirmation
#  arrives over a connection the answer itself tears down: the restart route
#  replies and the worker it replaced goes away with the socket. This script owns
#  the request and the classification of its outcome, so a deploy either proceeds
#  to its digest and smoke gates or stops with a reason.
#
#  Two things must never be confused at this call site:
#
#    * the HTTP status is the supervisor's ANSWER; curl's exit code is the
#      TRANSPORT. A route that answers and then hangs up makes curl report the
#      teardown of a response it already read — `23` (write error), `18` (closed
#      with outstanding data), `56` (reset), and 2026-12-12's live failure: curl
#      captured `200` and then failed writing the body into a `mktemp` sink the
#      worker's scratch reaper deleted mid-request. The deploy then recorded
#      `state=failed` for a worker that HAD restarted onto the published digest
#      (`/health` pid changed, digest matched `data/releases/current`). A parsed
#      `200`/`202` is therefore authoritative and a nonzero exit after it is a
#      warning, not a refusal.
#    * a request that produced NO parsable status is a request with no answer:
#      it stays fatal whatever curl's exit code says (fail-closed), and so does
#      any parsed status other than `200`/`202`/`409`.
#
#  The response body is discarded (`-o /dev/null`) instead of spooled: the body
#  of a restart acknowledgement carries nothing the deploy needs, and any
#  writable sink can fail or disappear underneath the request — which is exactly
#  how `curl: (23)` turned a successful restart into a failed deploy. Nothing
#  here needs a temporary file, a `TMPDIR` or a writable working directory.
#
#  Nothing is retried because of a transport exit: the POST already happened and
#  was answered, so re-issuing it would be a second mutating request. The single
#  retry below is for `409` (worker lifecycle busy) — an explicit "not yet, ask
#  again" that the supervisor answered, and only when `/health` does not already
#  report the digest this deploy published.
#
#  Usage:
#    supervisor_restart.sh --supervisor URL --expected-sha SHA
#                          [--server URL] [--project PATH] [--status-file PATH]
#
#    --supervisor    supervisor base URL, e.g. http://127.0.0.1:15001
#    --expected-sha  the published digest the restart must produce
#    --server        worker base URL for the `/health` digest probe
#                    (default http://127.0.0.1:${PORT:-15000})
#    --project       project root sent as `projectPath` (default: this checkout)
#    --status-file   write the status the supervisor ANSWERED into this file
#                    (`200`/`202`, or `409` when it had already moved the worker),
#                    so the caller can keep it as evidence. Best effort: an
#                    unwritable path never fails a restart that was accepted. It is
#                    written only on the paths that answered, so a missing or empty
#                    file means "no answer recorded", never "accepted".
#
#  Exit 0: the restart was accepted (HTTP 200/202), or the supervisor answered
#          `409` because it had already moved the worker onto `--expected-sha`.
#  Exit 1: the restart was not accepted; the reason is on stderr.
#  Exit 2: usage error.
#
set -euo pipefail

PROJECT="$(cd "$(dirname "$0")/.." && pwd -P)"
SUPERVISOR=""
SERVER="http://127.0.0.1:${PORT:-15000}"
EXPECTED_SHA=""
PROJECT_PATH=""
STATUS_FILE=""

usage() {
    awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$0"
}

say() { printf '[restart %s] %s\n' "$(date +%H:%M:%S)" "$*"; }
die() {
    printf '[restart %s] ERROR: %s\n' "$(date +%H:%M:%S)" "$*" >&2
    exit 1
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --supervisor) SUPERVISOR="${2:-}"; shift 2 ;;
        --server) SERVER="${2:-}"; shift 2 ;;
        --expected-sha) EXPECTED_SHA="${2:-}"; shift 2 ;;
        --project) PROJECT_PATH="${2:-}"; shift 2 ;;
        --status-file) STATUS_FILE="${2:-}"; shift 2 ;;
        -h|--help) usage; exit 0 ;;
        *) printf 'unknown option: %s\n' "$1" >&2; exit 2 ;;
    esac
done
[ -n "$SUPERVISOR" ] || die "--supervisor is required"
[ -n "$EXPECTED_SHA" ] || die "--expected-sha is required"
[ -n "$PROJECT_PATH" ] || PROJECT_PATH="$PROJECT"
SUPERVISOR="${SUPERVISOR%/}"
SERVER="${SERVER%/}"

live_binary_sha() {
    curl -fsS -m 3 "$SERVER/api/health" 2>/dev/null | node -e '
      let s = ""; process.stdin.on("data", c => s += c).on("end", () => {
        try { console.log(JSON.parse(s)?.codeFingerprint?.digest || ""); } catch {}
      });
    ' || true
}

# The answered status is EVIDENCE for the deploy receipt (`restart.httpStatus`).
# Writing it must never be able to break a restart that already happened, so every
# failure here is silent and the file only appears on the paths that answered.
record_status() {
    [ -n "$STATUS_FILE" ] || return 0
    printf '%s\n' "$1" >"$STATUS_FILE" 2>/dev/null || true
    return 0
}

# `curl -w '%{http_code}'` prints a status only when a response head arrived;
# `000` is its sentinel for "no response", never an answer to classify.
status_answered() {
    case "$1" in
        [1-9][0-9][0-9]) return 0 ;;
        *) return 1 ;;
    esac
}

transport_hint() {
    case "$1" in
        23) printf 'the answer was read and the write side failed afterwards' ;;
        18) printf 'the connection closed with outstanding data' ;;
        56) printf 'the connection was reset after the answer' ;;
        7) printf 'the connection could not be established' ;;
        28) printf 'the request timed out' ;;
        52) printf 'the supervisor closed the connection without an answer' ;;
        *) printf 'a transport error' ;;
    esac
}

# One restart request. The status and curl's exit code are captured SEPARATELY:
# an `|| echo 000` / `|| code=000` fallback lands inside the `-w` capture and
# rewrites a parsed `200` (the previous defect produced `200000`), and a bare
# `|| die` next to a parsed status fails a restart the supervisor already
# performed. The body is discarded, so there is no sink to lose.
POST_STATUS=""
POST_RC=0
post_restart() {
    local payload
    # `requesterPid` identifies this caller's process session. When the deploy
    # runs inside a server-managed session attempt, the supervisor resolves it
    # against the engine's tracked command sessions so the restart does not
    # deadlock holding for (or drain-kill) the very attempt that asked for it.
    payload="$(node -e 'process.stdout.write(JSON.stringify({ projectPath: process.argv[1], source: "release-server", expectedBinarySha256: process.argv[2], requesterPid: Number(process.argv[3]) }))' "$PROJECT_PATH" "$EXPECTED_SHA" "$$")"
    POST_STATUS=""
    POST_RC=0
    POST_STATUS="$(curl -sS -m 600 -o /dev/null -w '%{http_code}' -X POST "$SUPERVISOR/restart" \
        -H 'content-type: application/json' \
        --data-binary "$payload")" || POST_RC=$?
}

ATTEMPT=1
while :; do
    post_restart
    if ! status_answered "$POST_STATUS"; then
        die "Supervisor /restart returned no HTTP status (curl exit $POST_RC: $(transport_hint "$POST_RC")); the restart is unconfirmed"
    fi
    case "$POST_STATUS" in
        200|202)
            record_status "$POST_STATUS"
            if [ "$POST_RC" -eq 0 ]; then
                say "supervisor accepted the restart (HTTP $POST_STATUS)."
            else
                say "supervisor answered HTTP $POST_STATUS and curl then exited $POST_RC ($(transport_hint "$POST_RC")); the answer stands, the digest and smoke gates below decide the deploy."
            fi
            exit 0
            ;;
        409)
            if [ "$(live_binary_sha)" = "$EXPECTED_SHA" ]; then
                record_status "$POST_STATUS"
                say "supervisor answered 409 because it already transitioned tofu-server to $EXPECTED_SHA."
                exit 0
            fi
            if [ "$ATTEMPT" -ge 2 ]; then
                die "supervisor is still busy (HTTP 409) and the worker does not serve $EXPECTED_SHA"
            fi
            say "supervisor answered 409 (worker lifecycle busy); retrying once after 2s..."
            ATTEMPT=2
            sleep 2
            ;;
        *)
            die "Supervisor /restart refused with HTTP $POST_STATUS (curl exit $POST_RC)"
            ;;
    esac
done
