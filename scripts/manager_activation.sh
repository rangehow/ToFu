#!/usr/bin/env bash
# ════════════════════════════════════════════════════════════════
#  manager_activation.sh — is the PUBLISHED manager the EXECUTING one?
# ════════════════════════════════════════════════════════════════
#
#  Publishing a manager release is a `manager-current` flip plus a copy into
#  `data/releases/manager/<sha256>/tofu-manager`. It changes no running
#  process. The only thing that makes the published bytes execute is a
#  `POST /reload` re-exec (or a supervisor bounce), and until then the process
#  that surfaces `releaseVerification`, `workerRuntime` trust and the startup
#  warning is whatever image was exec'd at launch. Nothing used to check.
#
#  The measurement is by executable identity — never by "we asked for a
#  restart" and never by mtime:
#
#    1. /proc/<pid>/exe -> realpath -> sha256 of the image the kernel runs.
#    2. `/health` -> `binarySha256`: the manager hashes its own /proc/self/exe
#       (packages/tofu-manager/src/fingerprint.rs:binary_sha256) at startup and
#       reports it with `managerPid`. This is the only evidence available on a
#       non-dumpable manager, where reading /proc/<pid>/exe is refused.
#    3. /proc/<pid>/cmdline[0] -> sha256 of the launch path. WEAK: `/reload`
#       re-execs the pinned image with `arg0(&server.executable)` (main.rs), so
#       argv[0] keeps naming the slot the process was ORIGINALLY launched from.
#       argv is therefore accepted when it MATCHES the published digest (the
#       published bytes really are executing) and is never used to conclude
#       that they are not.
#
#  `measure` reports the verdict as JSON (or one line). `activate` re-execs /
#  bounces and waits a bounded time for that verdict to become `active`.
#
#  Usage:
#    manager_activation.sh measure  [--project DIR] [--published PATH]
#                                   [--supervisor URL] [--pid PID]
#                                   [--json]
#    manager_activation.sh activate [--project DIR] [--published PATH]
#                                   [--supervisor URL] [--timeout SEC]
#                                   [--no-restart] [--json]
#
#  Exit codes (both commands):
#    0  active (the published manager is the executing manager)
#    0  no published manager (nothing was published: nothing to activate)
#    3  stale or unmeasurable — the published manager is NOT proven to execute
#    4  no manager process runs at all
#
#  `--pid` measures one named process and never touches the network; it is how
#  the tests observe a stub manager without a supervisor.
set -euo pipefail

PROJECT="$(cd "$(dirname "$0")/.." && pwd -P)"

COMMAND="${1:-}"
if [ -n "$COMMAND" ]; then shift; fi

# Print the header comment block as the usage text.
usage() {
    awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$0" >&2
}

PUBLISHED=""
SUPERVISOR="http://127.0.0.1:${TOFU_SUPERVISOR_PORT:-15001}"
EXPLICIT_PID=""
JSON=0
# `activate` always speaks JSON internally so its verdict can be parsed even
# when the human-readable report was requested.
MEASURE_JSON=""
TIMEOUT=90
ALLOW_RESTART=1

while [ "$#" -gt 0 ]; do
    case "$1" in
        --project) PROJECT="${2:?--project needs a directory}"; shift 2 ;;
        --published) PUBLISHED="${2:?--published needs a path}"; shift 2 ;;
        --supervisor) SUPERVISOR="${2:?--supervisor needs a URL}"; shift 2 ;;
        --pid) EXPLICIT_PID="${2:?--pid needs a pid}"; shift 2 ;;
        --timeout) TIMEOUT="${2:?--timeout needs seconds}"; shift 2 ;;
        --no-restart) ALLOW_RESTART=0; shift ;;
        --json) JSON=1; shift ;;
        -h|--help)
            usage
            exit 0
            ;;
        *) echo "manager_activation: unknown option $1" >&2; exit 2 ;;
    esac
done

case "$COMMAND" in
    measure|activate) ;;
    -h|--help|help)
        usage
        exit 0
        ;;
    "")
        usage
        exit 2
        ;;
    *) echo "manager_activation: unknown command $COMMAND" >&2; exit 2 ;;
esac

PROJECT="$(cd "$PROJECT" && pwd -P)"
PUBLISHED="${PUBLISHED:-$PROJECT/data/releases/manager-current/tofu-manager}"
SUPERVISOR="${SUPERVISOR%/}"

say() { printf '%s %s\n' "$(date +%H:%M:%S)" "$*" >&2; }

# Diagnostics must never share stdout with the JSON verdict that the deploy
# scripts parse; `say` and errors all go to stderr.

# One measurement. Prints the JSON verdict on stdout; the exit code is the
# verdict code. Nothing here mutates anything.
measure() {
    node - "$PROJECT" "$PUBLISHED" "$SUPERVISOR" "$EXPLICIT_PID" "${MEASURE_JSON:-$JSON}" <<'NODE'
const crypto = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");

const [project, publishedPath, supervisorUrl, explicitPid, jsonFlag] =
  process.argv.slice(2);

function sha256(file) {
  try {
    return crypto.createHash("sha256").update(fs.readFileSync(file)).digest("hex");
  } catch {
    return "";
  }
}

function realpath(file) {
  try {
    return fs.realpathSync(file);
  } catch {
    return "";
  }
}

function readProc(file) {
  try {
    return fs.readFileSync(file);
  } catch {
    return null;
  }
}

function argvOf(pid) {
  const raw = readProc(`/proc/${pid}/cmdline`);
  if (!raw || raw.length === 0) return [];
  return raw.toString("utf8").split("\0").filter((part) => part.length > 0);
}

function ppidOf(pid) {
  const raw = readProc(`/proc/${pid}/status`);
  if (!raw) return 0;
  const line = raw.toString("utf8").split("\n").find((l) => l.startsWith("PPid:"));
  const value = Number((line || "").replace("PPid:", "").trim());
  return Number.isFinite(value) ? value : 0;
}

/// The image this pid executes, from the strongest evidence available.
function imageOf(pid) {
  const evidence = {
    pid,
    ppid: ppidOf(pid),
    argv: argvOf(pid),
    argvPath: "",
    argvSha256: "",
    procExePath: "",
    procExeSha256: "",
    procExeUnreadable: "",
  };
  evidence.argvPath = realpath(evidence.argv[0] || "");
  if (evidence.argvPath) evidence.argvSha256 = sha256(evidence.argvPath);
  try {
    const link = fs.readlinkSync(`/proc/${pid}/exe`);
    evidence.procExePath = realpath(link) || link.replace(/ \(deleted\)$/, "");
    if (evidence.procExePath) evidence.procExeSha256 = sha256(evidence.procExePath);
    if (!evidence.procExeSha256) evidence.procExeUnreadable = "unreadable-image";
  } catch (error) {
    // A manager that drops its dumpable flag hides /proc/<pid>/exe even from
    // its own uid; that is why /health reports its own digest.
    evidence.procExeUnreadable = error.code || String(error.message || error);
  }
  return evidence;
}

async function health() {
  try {
    const response = await fetch(`${supervisorUrl}/health`, {
      signal: AbortSignal.timeout(2500),
    });
    if (!response.ok) return { ok: false, httpStatus: response.status };
    const body = await response.json();
    return { ok: true, ...body };
  } catch (error) {
    return { ok: false, error: String(error.message || error) };
  }
}

/// Every live process whose argv[0] is a `tofu-manager`, for the report.
function census() {
  const found = [];
  let entries = [];
  try {
    entries = fs.readdirSync("/proc");
  } catch {
    return found;
  }
  for (const entry of entries) {
    if (!/^[0-9]+$/.test(entry)) continue;
    const argv = argvOf(entry);
    if (argv.length === 0) continue;
    const base = path.basename(argv[0] || "");
    if (base !== "tofu-manager") continue;
    const sourceRootIndex = argv.indexOf("--source-root");
    const sourceRoot =
      sourceRootIndex >= 0 ? realpath(argv[sourceRootIndex + 1] || "") : "";
    if (sourceRoot && sourceRoot !== project) continue;
    const image = imageOf(Number(entry));
    found.push({
      pid: image.pid,
      ppid: image.ppid,
      argvPath: image.argvPath,
      argvSha256: image.argvSha256,
      procExeSha256: image.procExeSha256,
    });
  }
  return found;
}

(async () => {
  const published = { present: false, path: publishedPath, sha256: "" };
  published.sha256 = sha256(publishedPath);
  published.present = published.sha256 !== "";
  if (published.present) {
    published.realPath = realpath(publishedPath) || publishedPath;
  }

  const verdict = {
    published: published.present,
    publishedPath: publishedPath,
    publishedRealPath: published.realPath || "",
    publishedSha256: published.sha256,
    supervisor: supervisorUrl,
    servingPid: 0,
    servingSha256: "",
    servingSourceFingerprint: "",
    runningPid: 0,
    runningExe: "",
    runningSha256: "",
    evidence: "none",
    active: false,
    reason: "",
    detail: "",
    checks: {},
    candidates: [],
  };

  if (!published.present) {
    verdict.reason = "no-published-manager";
    verdict.detail = `no published manager at ${publishedPath}`;
    process.stdout.write(`${JSON.stringify(verdict, null, jsonFlag === "1" ? 2 : 0)}\n`);
    process.exit(0);
  }

  const healthBody = explicitPid ? null : await health();
  if (healthBody && healthBody.ok) {
    verdict.servingPid = Number(healthBody.managerPid) || 0;
    verdict.servingSha256 = String(healthBody.binarySha256 || "");
    verdict.servingSourceFingerprint = String(healthBody.sourceFingerprint || "");
  } else if (healthBody) {
    verdict.checks.health = healthBody.httpStatus
      ? `http-${healthBody.httpStatus}`
      : healthBody.error || "unreachable";
  }

  const targetPid = explicitPid
    ? Number(explicitPid)
    : verdict.servingPid;
  if (!targetPid) {
    verdict.candidates = census();
    verdict.reason = "no-manager";
    verdict.detail = `no manager is serving ${supervisorUrl}/health`;
    process.stdout.write(`${JSON.stringify(verdict, null, jsonFlag === "1" ? 2 : 0)}\n`);
    process.exit(4);
  }

  const image = imageOf(targetPid);
  verdict.runningPid = targetPid;
  // The digest of the executing image, from the two sources that can speak
  // about the image itself: the process hashing its own /proc/self/exe, and
  // /proc/<pid>/exe. argv is recorded as a cross-check only.
  const selfReported =
    verdict.servingPid === targetPid ? verdict.servingSha256 : "";
  verdict.checks = {
    selfReportedSha256: selfReported,
    procExePath: image.procExePath,
    procExeSha256: image.procExeSha256,
    procExeUnreadable: image.procExeUnreadable,
    argvPath: image.argvPath,
    argvSha256: image.argvSha256,
    // A reload re-exec keeps argv[0] on the slot the process was launched from,
    // so a stale-looking argv is expected and must never be read as staleness.
    argvStale: Boolean(
      image.argvSha256 && selfReported && image.argvSha256 !== selfReported,
    ),
    launchedFrom: image.argvPath,
    ppid: image.ppid,
  };

  const matches = [
    ["health-self-report", selfReported],
    ["proc-exe", image.procExeSha256],
    ["argv-launch-path", image.argvSha256],
  ];
  const match = matches.find(([, digest]) => digest && digest === published.sha256);
  if (match) {
    verdict.active = true;
    verdict.evidence = match[0];
    verdict.runningSha256 = match[1];
    verdict.runningExe = image.procExePath || image.argvPath;
    verdict.reason = "active";
    verdict.detail =
      `published manager ${published.sha256.slice(0, 12)} is executing as pid ${targetPid} `
      + `(evidence: ${match[0]})`;
  } else {
    verdict.runningSha256 = selfReported || image.procExeSha256;
    verdict.runningExe = image.procExePath || image.argvPath;
    if (verdict.runningSha256) {
      verdict.evidence = selfReported ? "health-self-report" : "proc-exe";
      verdict.reason = "stale";
      verdict.detail =
        `pid ${targetPid} executes ${verdict.runningSha256.slice(0, 12)}, `
        + `not the published ${published.sha256.slice(0, 12)} `
        + `(launched from ${image.argvPath || "unknown"})`;
    } else {
      verdict.reason = "unmeasurable";
      verdict.detail =
        `pid ${targetPid} does not expose the image it executes `
        + `(no /health binarySha256, /proc/exe ${image.procExeUnreadable || "empty"}), `
        + `and its launch path ${image.argvPath || "unknown"} `
        + `(sha ${image.argvSha256.slice(0, 12) || "unreadable"}) is not the published `
        + `${published.sha256.slice(0, 12)}; a /reload re-exec keeps the old argv, `
        + `so this cannot be called activated`;
    }
  }

  verdict.candidates = census();
  if (jsonFlag === "1") {
    process.stdout.write(`${JSON.stringify(verdict, null, 2)}\n`);
  } else {
    const state = verdict.active
      ? "ACTIVE"
      : verdict.reason === "no-manager"
        ? "NOT RUNNING"
        : "NOT THE EXECUTING MANAGER";
    process.stdout.write(`published manager ${published.sha256.slice(0, 12)}: ${state} — ${verdict.detail}\n`);
  }
  process.exit(verdict.active ? 0 : verdict.reason === "no-manager" ? 4 : 3);
})().catch((error) => {
  process.stderr.write(`manager_activation: ${error.stack || error}\n`);
  process.exit(3);
});
NODE
}

# The published binary reports the source fingerprint it was built from; the
# manager's `/reload` gate needs it to accept the re-exec.
published_source_fingerprint() {
    [ -x "$PUBLISHED" ] || return 0
    "$PUBLISHED" source-fingerprint 2>/dev/null || true
}

field_of() {
    # field_of <json> <key>: one top-level scalar from a verdict document.
    node -e '
const key = process.argv[2];
let value = {};
try { value = JSON.parse(process.argv[1] || "{}"); } catch { value = {}; }
process.stdout.write(String(value[key] === undefined || value[key] === null ? "" : value[key]));
' "$1" "$2" 2>/dev/null || true
}

post_reload() {
    local fingerprint="$1" payload code
    [ -n "$fingerprint" ] || return 1
    payload="$(node -e 'process.stdout.write(JSON.stringify({ projectPath: process.argv[1], expectedFingerprint: process.argv[2], source: "manager-activation" }))' "$PROJECT" "$fingerprint")"
    code="$(curl -sS -m 10 -o /dev/null -w '%{http_code}' -X POST "$SUPERVISOR/reload" \
        -H 'content-type: application/json' --data-binary "$payload" 2>/dev/null || true)"
    case "$code" in
        200|202) return 0 ;;
        *) say "supervisor /reload returned HTTP ${code:-none}"; return 1 ;;
    esac
}

bounce_supervisor() {
    [ -x "$PROJECT/supervisor.sh" ] || return 1
    say "bouncing the supervisor daemon so it execs the published manager"
    (cd "$PROJECT" && ./supervisor.sh stop >/dev/null 2>&1) || true
    sleep 1
    if ! (cd "$PROJECT" && ./supervisor.sh daemon >/dev/null 2>&1); then
        say "supervisor.sh daemon failed; the published manager was not started"
        return 1
    fi
    local deadline=$((SECONDS + 30))
    while [ "$SECONDS" -lt "$deadline" ]; do
        if curl -fsS -m 2 "$SUPERVISOR/health" >/dev/null 2>&1; then
            return 0
        fi
        sleep 1
    done
    return 1
}

wait_for_active() {
    # wait_for_active <seconds>: poll `measure` until active or the deadline.
    local deadline=$((SECONDS + $1)) out
    while [ "$SECONDS" -lt "$deadline" ]; do
        if out="$(measure 2>/dev/null)"; then
            printf '%s' "$out"
            return 0
        fi
        sleep 1
    done
    measure 2>/dev/null || true
    return 1
}

if [ "$COMMAND" = "measure" ]; then
    # `measure` exits with the verdict code; do not let errexit swallow it
    # into an indistinguishable failure.
    set +e
    measure
    status=$?
    set -e
    exit "$status"
fi

# activate: prove it, and only then try to make it true.
MEASURE_JSON=1
VERDICT="$(measure 2>/dev/null || true)"
if [ -z "$VERDICT" ]; then
    echo "manager_activation: could not measure the manager" >&2
    exit 3
fi
if [ "$(field_of "$VERDICT" active)" = "true" ]; then
    if [ "$JSON" = "1" ]; then printf '%s\n' "$VERDICT"; else field_of "$VERDICT" detail; fi
    exit 0
fi
if [ "$(field_of "$VERDICT" published)" != "true" ]; then
    if [ "$JSON" = "1" ]; then printf '%s\n' "$VERDICT"; else field_of "$VERDICT" detail; fi
    exit 0
fi

FINGERPRINT="$(published_source_fingerprint)"
ATTEMPTED_RELOAD=0
ATTEMPTED_BOUNCE=0
deadline=$((SECONDS + TIMEOUT))
while [ "$SECONDS" -lt "$deadline" ]; do
    if [ "$ATTEMPTED_RELOAD" -eq 0 ]; then
        ATTEMPTED_RELOAD=1
        if post_reload "$FINGERPRINT"; then
            say "supervisor accepted /reload for $(field_of "$VERDICT" publishedSha256 | cut -c1-12); waiting for the re-exec"
            if VERDICT="$(wait_for_active 25)"; then
                if [ "$JSON" = "1" ]; then printf '%s\n' "$VERDICT"; else field_of "$VERDICT" detail; fi
                exit 0
            fi
        fi
        VERDICT="$(measure 2>/dev/null || true)"
        if [ "$(field_of "$VERDICT" active)" = "true" ]; then
            if [ "$JSON" = "1" ]; then printf '%s\n' "$VERDICT"; else field_of "$VERDICT" detail; fi
            exit 0
        fi
    fi
    if [ "$ATTEMPTED_BOUNCE" -eq 0 ] && [ "$ALLOW_RESTART" -eq 1 ]; then
        ATTEMPTED_BOUNCE=1
        if bounce_supervisor; then
            if VERDICT="$(wait_for_active 25)"; then
                if [ "$JSON" = "1" ]; then printf '%s\n' "$VERDICT"; else field_of "$VERDICT" detail; fi
                exit 0
            fi
        fi
        VERDICT="$(measure 2>/dev/null || true)"
        if [ "$(field_of "$VERDICT" active)" = "true" ]; then
            if [ "$JSON" = "1" ]; then printf '%s\n' "$VERDICT"; else field_of "$VERDICT" detail; fi
            exit 0
        fi
    fi
    sleep 1
    VERDICT="$(measure 2>/dev/null || true)"
    if [ "$(field_of "$VERDICT" active)" = "true" ]; then
        if [ "$JSON" = "1" ]; then printf '%s\n' "$VERDICT"; else field_of "$VERDICT" detail; fi
        exit 0
    fi
done

# Report the sealed verdict: never a success, and never a silent one.
if [ "$JSON" = "1" ]; then
    printf '%s\n' "$VERDICT"
else
    field_of "$VERDICT" detail >&2 || true
fi
case "$(field_of "$VERDICT" reason)" in
    no-manager) exit 4 ;;
    *) exit 3 ;;
esac
