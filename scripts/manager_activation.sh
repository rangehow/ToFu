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
#  restart", never by mtime, and never by the launch path:
#
#    1. `/health` -> `binarySha256` on the SUPERVISOR surface (default
#       :15001, the port that serves the manager's own HTTP surface, not the
#       worker's :15000): the manager hashes its own `/proc/self/exe`
#       (packages/tofu-manager/src/fingerprint.rs:binary_sha256) at startup and
#       reports it with `managerPid`. This is the authority, and it is the only
#       evidence available on a non-dumpable manager, where reading
#       /proc/<pid>/exe is refused with EACCES.
#    2. `/proc/<pid>/exe`, hashed THROUGH the kernel link rather than through
#       the path the link names. The link still yields the mapped image when
#       that path has since been replaced, and it is the same image the
#       process hashes about itself.
#    3. /proc/<pid>/cmdline[0] -> sha256 of the LAUNCH PATH. Not evidence.
#       `POST /reload` re-execs the pinned image with `arg0(&server.executable)`
#       (main.rs), so argv[0] keeps naming the slot the process was ORIGINALLY
#       launched from, forever. A launch path that HAS the published bytes
#       proves only that some file at that path has them — measured live on
#       2026-12-12: published 226497ed…, running self-report 1c88ccd3…, argv
#       still hashing to 226497ed…, and the old ladder read that as
#       `active`/`argv-launch-path`. argv is recorded (`checks.argv*`,
#       `checks.argvStale`) as a note and can never make a verdict fresher.
#
#  Verdicts (both commands), from `/proc/self/exe`-derived digests only:
#    active        a self-exe digest equals sha256(published)
#    stale         such a digest exists and differs from the published digest
#    unmeasurable  no such digest can be read (image unreadable, ambiguous
#                  process census, or the two sources disagree): never active,
#                  never stale
#    no-manager    no pid can be named (/health names none and no tofu-manager
#                  process is running), so there is nothing to measure
#
#  Which pid is measured: `--pid`, else `/health` "managerPid", else — when
#  `/health` is unreachable — the process census, but only if it finds exactly
#  one `tofu-manager` for this project. `discoveredBy` says which.
#
#  `measure` reports the verdict as JSON (or one line). `activate` proves it,
#  and when the verdict is `stale` it attempts an in-place `POST /reload` on
#  the supervisor surface, then RE-MEASURES with the same prover and reports
#  `recovery.reloaded` with the new running digest. A reload whose re-measured
#  digest still differs is reported `active: false` with both digests.
#
#  Usage:
#    manager_activation.sh measure  [--project DIR] [--published PATH]
#                                   [--supervisor URL] [--pid PID]
#                                   [--proc-root DIR] [--json]
#    manager_activation.sh activate [--project DIR] [--published PATH]
#                                   [--supervisor URL] [--timeout SEC]
#                                   [--no-restart] [--json]
#
#  Exit codes (both commands):
#    0  active (the published manager is the executing manager)
#    0  no published manager (nothing was published: nothing to activate)
#    3  stale — the published manager is NOT the executing manager
#    4  unmeasurable, or no manager process at all — NOT proven to execute
#
#  `--pid` measures one named process (and its `/health` self-report when that
#  supervisor answers for the same pid). `--proc-root` re-roots the /proc
#  lookups so the tests can present a measured observation (a launch path that
#  hashes to the published digest, an unreadable image, a self-report that
#  differs) without a live manager.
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
PROC_ROOT="/proc"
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
        --proc-root) PROC_ROOT="${2:?--proc-root needs a directory}"; shift 2 ;;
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

# `activate` may bounce the supervisor daemon to make the published image
# execute. Callers that must not touch a live supervisor (tests, CI) say so
# with the flag or with this environment, so a failed activation can never
# reach out and stop the developer's supervisor.
if [ "${TOFU_MANAGER_ACTIVATION_NO_RESTART:-0}" = "1" ]; then
    ALLOW_RESTART=0
fi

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
    node - "$PROJECT" "$PUBLISHED" "$SUPERVISOR" "$EXPLICIT_PID" "${MEASURE_JSON:-$JSON}" "$PROC_ROOT" <<'NODE'
const crypto = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");

const [project, publishedPath, supervisorUrl, explicitPid, jsonFlag, procRootArg] =
  process.argv.slice(2);
const PROC = procRootArg || "/proc";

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

function readLink(file) {
  try {
    return fs.readlinkSync(file);
  } catch {
    return "";
  }
}

function argvOf(pid) {
  const raw = readProc(`${PROC}/${pid}/cmdline`);
  if (!raw || raw.length === 0) return [];
  return raw.toString("utf8").split("\0").filter((part) => part.length > 0);
}

function ppidOf(pid) {
  const raw = readProc(`${PROC}/${pid}/status`);
  if (!raw) return 0;
  const line = raw.toString("utf8").split("\n").find((l) => l.startsWith("PPid:"));
  const value = Number((line || "").replace("PPid:", "").trim());
  return Number.isFinite(value) ? value : 0;
}

/// The image this pid executes. Only the two self-`exe` sources are recorded
/// as evidence; argv is recorded as a note.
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
  // An empty argv is not "the current directory": it is no launch path at all.
  evidence.argvPath = evidence.argv[0] ? realpath(evidence.argv[0]) : "";
  if (evidence.argvPath) evidence.argvSha256 = sha256(evidence.argvPath);
  // Hash the RUNNING image through the kernel's own link: reading
  // /proc/<pid>/exe yields the mapped bytes even when the path it was launched
  // from has been replaced or unlinked. Resolving the link and hashing the
  // path instead would describe the replacement, not the process.
  evidence.procExeSha256 = sha256(`${PROC}/${pid}/exe`);
  if (!evidence.procExeSha256) {
    let reason = "";
    try {
      fs.openSync(`${PROC}/${pid}/exe`, "r");
    } catch (error) {
      reason = error.code || String(error.message || error);
    }
    evidence.procExeUnreadable = reason || "unreadable-image";
  }
  const link = readLink(`${PROC}/${pid}/exe`);
  if (link) evidence.procExePath = realpath(link) || link.replace(/ \(deleted\)$/, "");
  return evidence;
}

/// Which image answers for itself: the path, build profile, flavour and mtime
/// that `/health.executable` reports, or — for a manager built before that
/// field existed — the digest alone, marked `known: false`. A digest names
/// BYTES; only this names the ARTEFACT, which is what tells an operator that a
/// debug build is in the serving role (2026-12-13: published 16c76f01…,
/// serving target/debug/tofu-manager 91adbd01…).
function selfDescribedImage(body) {
  const image =
    body && body.executable && typeof body.executable === "object" ? body.executable : null;
  const digest = String((image && image.sha256) || (body && body.binarySha256) || "");
  if (!image) {
    return {
      known: false,
      sha256: digest,
      path: "",
      profile: "",
      devHost: false,
      flavour: "",
      pathClass: "",
      published: null,
      mtime: "",
      size: 0,
      pid: Number(body && body.managerPid) || 0,
    };
  }
  const profile = String(image.profile || "");
  return {
    known: true,
    sha256: digest,
    path: String(image.path || ""),
    profile,
    // `debug` is the word that makes `verified` impossible: a development build
    // is a dev host, whatever digest it reports.
    devHost: profile === "debug",
    flavour: String(image.flavour || ""),
    pathClass: String(image.pathClass || ""),
    published: typeof image.published === "boolean" ? image.published : null,
    mtime: String(image.mtime || ""),
    size: Number(image.size) || 0,
    pid: Number(image.pid) || 0,
  };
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

/// Every live process whose argv[0] is a `tofu-manager`, for the report. It is
/// a census, never evidence: a name in arg0 says nothing about the image.
function census() {
  const found = [];
  let entries = [];
  try {
    entries = fs.readdirSync(PROC);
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
      procExePath: image.procExePath,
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
    schema: "tofu.manager-activation/2",
    published: published.present,
    publishedPath,
    publishedRealPath: published.realPath || "",
    publishedSha256: published.sha256,
    supervisor: supervisorUrl,
    procRoot: PROC,
    healthReachable: false,
    servingPid: 0,
    servingSha256: "",
    servingSourceFingerprint: "",
    // WHAT serves (path, profile, flavour, mtime), not just which bytes.
    servingImage: selfDescribedImage(null),
    runningPid: 0,
    runningExe: "",
    runningSha256: "",
    evidence: "none",
    activation: "unmeasured",
    active: false,
    reason: "",
    detail: "",
    checks: {},
    recovery: {
      attempted: false,
      reloadAttempted: false,
      reloadAccepted: false,
      reloadHttpStatus: "",
      reloadCandidateSha256: "",
      reloaded: false,
      bounced: false,
      beforeSha256: "",
      beforePid: 0,
      beforeReason: "",
      afterSha256: "",
      summary: "",
    },
    candidates: [],
  };

  const emit = (code) => {
    if (jsonFlag === "1") {
      process.stdout.write(`${JSON.stringify(verdict, null, 2)}\n`);
    } else {
      const state = verdict.active
        ? "ACTIVE"
        : verdict.reason === "no-manager"
          ? "NOT RUNNING"
          : verdict.reason === "unmeasurable"
            ? "UNMEASURABLE"
            : "NOT THE EXECUTING MANAGER";
      const published = verdict.publishedSha256.slice(0, 12) || "none";
      process.stdout.write(`published manager ${published}: ${state} — ${verdict.detail}\n`);
    }
    process.exit(code);
  };

  if (!published.present) {
    verdict.reason = "no-published-manager";
    verdict.activation = "not-published";
    verdict.detail = `no published manager at ${publishedPath}`;
    emit(0);
  }

  const healthBody = await health();
  verdict.healthReachable = Boolean(healthBody && healthBody.ok);
  let healthFailure = "";
  if (verdict.healthReachable) {
    verdict.servingPid = Number(healthBody.managerPid) || 0;
    verdict.servingSha256 = String(healthBody.binarySha256 || "");
    verdict.servingSourceFingerprint = String(healthBody.sourceFingerprint || "");
    verdict.servingImage = selfDescribedImage(healthBody);
  } else {
    healthFailure = healthBody.httpStatus
      ? `http-${healthBody.httpStatus}`
      : healthBody.error || "unreachable";
    verdict.checks.health = healthFailure;
  }

  let targetPid = explicitPid ? Number(explicitPid) : verdict.servingPid;
  let discovered = explicitPid ? "explicit-pid" : verdict.servingPid ? "health" : "";
  if (!targetPid && !verdict.healthReachable) {
    // No supervisor surface to name the manager: fall back to the process
    // census, but only when it names exactly one manager of this project.
    const found = census();
    verdict.candidates = found;
    if (found.length === 1 && found[0].pid) {
      targetPid = found[0].pid;
      discovered = "census";
    } else if (found.length > 1) {
      verdict.reason = "unmeasurable";
      verdict.activation = "unmeasured";
      verdict.detail =
        `${supervisorUrl}/health is unreachable and ${found.length} tofu-manager processes are `
        + `running (pids ${found.map((candidate) => candidate.pid).join(", ")}), so the one the `
        + `supervisor executes cannot be identified`;
      emit(4);
    }
  }
  if (!targetPid) {
    if (!verdict.candidates.length) verdict.candidates = census();
    verdict.reason = "no-manager";
    verdict.activation = "no-manager";
    verdict.detail =
      `${supervisorUrl}/health named no manager pid (${healthFailure || "no managerPid"})`
      + ` and no tofu-manager process is running, so there is nothing to measure`;
    emit(4);
  }
  verdict.discoveredBy = discovered;

  const image = imageOf(targetPid);
  verdict.runningPid = targetPid;

  // A self-report is evidence about THIS pid only when the supervisor's
  // /health is about this pid. Anything else is not evidence at all.
  const selfReported =
    verdict.healthReachable && verdict.servingPid === targetPid ? verdict.servingSha256 : "";
  const procExe = image.procExeSha256;

  verdict.checks = {
    ...(healthFailure ? { health: healthFailure } : {}),
    selfReportedSha256: selfReported,
    procExePath: image.procExePath,
    procExeSha256: procExe,
    procExeUnreadable: image.procExeUnreadable,
    // Recorded, never evidence. `/reload` re-execs in place and keeps argv[0]
    // on the launch slot, so a launch path may hash to the published digest
    // while the process runs entirely different bytes.
    argvPath: image.argvPath,
    argvSha256: image.argvSha256,
    argvEvidence: "recorded-only",
    launchedFrom: image.argvPath,
    ppid: image.ppid,
  };

  // The ladder: only /proc/self/exe-derived digests. A launch path is never a
  // rung, so nothing here can turn argv into `active`.
  let authoritative = "";
  let evidence = "none";
  if (selfReported) {
    authoritative = selfReported;
    evidence = "health-self-report";
  } else if (procExe) {
    // The pid is known (explicitly, from /health, or from a single-process
    // census) but /health reported no digest for it — an older manager build, a
    // pid the supervisor does not own, or no /health at all. The kernel link is
    // the same /proc/self/exe measurement, so it stands on its own.
    authoritative = procExe;
    evidence = "proc-exe";
  }

  verdict.checks.argvStale = Boolean(
    image.argvSha256 && authoritative && image.argvSha256 !== authoritative,
  );
  verdict.checks.evidenceConflict = Boolean(
    selfReported && procExe && selfReported !== procExe,
  );

  const argvNote =
    `launch path ${image.argvPath || "unknown"} `
    + `(sha ${image.argvSha256.slice(0, 12) || "unreadable"})`;

  if (verdict.checks.evidenceConflict) {
    // The process's own /proc/self/exe digest and the kernel link's bytes must
    // be the same image. When they disagree nothing here is trustworthy, so
    // the verdict is not allowed to become either active or stale.
    verdict.runningSha256 = selfReported;
    verdict.runningExe = image.procExePath || image.argvPath;
    verdict.evidence = "conflict";
    verdict.reason = "unmeasurable";
    verdict.activation = "unmeasured";
    verdict.detail =
      `pid ${targetPid} reports ${selfReported.slice(0, 12)} through /health `
      + `but its /proc/<pid>/exe image hashes to ${procExe.slice(0, 12)}; `
      + `two self-exe sources disagree, so the executing image is not measurable`;
    verdict.candidates = census();
    emit(4);
  }

  if (!authoritative) {
    verdict.reason = "unmeasurable";
    verdict.activation = "unmeasured";
    verdict.detail = verdict.healthReachable
      ? `pid ${targetPid} does not expose the image it executes `
        + `(/health reported no binarySha256 for this pid, /proc/${targetPid}/exe `
        + `${image.procExeUnreadable || "empty"}); ${argvNote} is not evidence, `
        + `because a /reload re-exec keeps argv[0] on the slot the process was launched from`
      : `${supervisorUrl}/health is unreachable (${healthFailure || "no response"}) and `
        + `pid ${targetPid} (${discovered}) does not expose the image it executes `
        + `(/proc/${targetPid}/exe ${image.procExeUnreadable || "empty"}); ${argvNote} is not `
        + `evidence, because a /reload re-exec keeps argv[0] on the slot the process was launched from`;
    verdict.candidates = census();
    emit(4);
  }

  verdict.runningSha256 = authoritative;
  verdict.runningExe = image.procExePath || image.argvPath;
  verdict.evidence = evidence;

  const servingImage =
    verdict.healthReachable
    && verdict.servingPid === targetPid
    && verdict.servingImage
    && typeof verdict.servingImage === "object"
    && verdict.servingImage.known === true
      ? verdict.servingImage
      : null;
  const servingImagePublished = servingImage ? servingImage.published === true : true;
  verdict.checks.servingImagePublished = servingImage ? servingImage.published === true : null;

  if (authoritative === published.sha256 && servingImagePublished) {
    verdict.active = true;
    verdict.reason = "active";
    verdict.activation = "active";
    verdict.detail =
      `published manager ${published.sha256.slice(0, 12)} is executing as pid ${targetPid} `
      + `(evidence: ${evidence})`;
  } else if (authoritative === published.sha256) {
    const imageDesc = servingImage.path
      ? `${servingImage.path} (${servingImage.pathClass || "unpublished"})`
      : (servingImage.pathClass || "an unpublished image");
    verdict.reason = "stale";
    verdict.activation = "stale";
    verdict.detail =
      `pid ${targetPid} executes ${authoritative.slice(0, 12)} matching the published digest, `
      + `but its serving image is not published (published=${String(servingImage.published)}, `
      + `${imageDesc}; evidence: ${evidence}; ${argvNote})`;
  } else {
    verdict.reason = "stale";
    verdict.activation = "stale";
    verdict.detail =
      `pid ${targetPid} executes ${authoritative.slice(0, 12)}, `
      + `not the published ${published.sha256.slice(0, 12)} `
      + `(evidence: ${evidence}; ${argvNote})`;
  }

  verdict.candidates = census();
  emit(verdict.active ? 0 : 3);
})().catch((error) => {
  process.stderr.write(`manager_activation: ${error.stack || error}\n`);
  process.exit(4);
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

with_recovery() {
    # with_recovery <verdict-json> <key=value>...: the verdict with the
    # recovery block applied. Dotted keys address `recovery`, bare keys the
    # top-level verdict, so `activate` can report what it tried and what the
    # re-measurement then found without re-formatting the JSON in bash.
    node -e '
let document = {};
try { document = JSON.parse(process.argv[1] || "{}"); } catch { document = {}; }
if (!document.recovery || typeof document.recovery !== "object") document.recovery = {};
for (const pair of process.argv.slice(2)) {
  const index = pair.indexOf("=");
  if (index < 0) continue;
  const key = pair.slice(0, index);
  const raw = pair.slice(index + 1);
  const value = raw === "true" ? true : raw === "false" ? false : raw;
  if (key.startsWith("recovery.")) document.recovery[key.slice("recovery.".length)] = value;
  else document[key] = value;
}
process.stdout.write(`${JSON.stringify(document, null, 2)}\n`);
' "$@" 2>/dev/null || printf '%s\n' "$1"
}

# POST /reload on the supervisor surface the manager itself exposes. Records
# the HTTP status and the candidate digest the supervisor says it will exec, so
# a reload that is accepted but does not change the executing image is visible
# instead of being read as success.
post_reload() {
    local fingerprint="$1" payload body status
    RELOAD_HTTP_STATUS=""
    RELOAD_BINARY_SHA256=""
    if [ -z "$fingerprint" ]; then
        say "cannot POST $SUPERVISOR/reload: the published manager reported no source fingerprint"
        return 1
    fi
    # `requestedBy` is the manager's closed requester set (api | ctl_ensure |
    # supervisor_watch | drain | unknown) and `requestId` names this one request:
    # a reload this script asks for must be nameable afterwards on `/health`
    # `reload.lastRequest` and in the manager's journal, not only in this log.
    payload="$(node -e 'process.stdout.write(JSON.stringify({ projectPath: process.argv[1], expectedFingerprint: process.argv[2], source: "manager-activation", requestedBy: "api", requestId: "manager-activation-" + process.pid + "-" + Date.now() }))' "$PROJECT" "$fingerprint")"
    body="$(mktemp)"
    # `curl ... || echo 000` can print a real status and still fail mid-body
    # ("200000"); keep the body in a private temp file.
    status="$(curl -sS -m 10 -o "$body" -w '%{http_code}' -X POST "$SUPERVISOR/reload" \
        -H 'content-type: application/json' --data-binary "$payload" 2>/dev/null || true)"
    RELOAD_HTTP_STATUS="$status"
    RELOAD_BINARY_SHA256="$(node -e '
let document = {};
try { document = JSON.parse(process.argv[1] || "{}"); } catch { document = {}; }
process.stdout.write(String(document.binarySha256 || ""));
' "$(cat "$body" 2>/dev/null || true)" 2>/dev/null || true)"
    rm -f "$body"
    case "$status" in
        200|202) return 0 ;;
        *) say "supervisor /reload returned HTTP ${status:-none}"; return 1 ;;
    esac
}

proc_start_ticks_of() {
    local pid="$1"
    [ -n "$pid" ] && [ -r "$PROC_ROOT/$pid/stat" ] || return 0
    node -e '
const fs = require("node:fs");
try {
  const raw = fs.readFileSync(process.argv[1], "utf8");
  const idx = raw.lastIndexOf(")");
  if (idx >= 0) {
    const fields = raw.slice(idx + 2).trim().split(/\s+/);
    if (fields[19]) process.stdout.write(String(fields[19]));
  }
} catch {}
' "$PROC_ROOT/$pid/stat" 2>/dev/null || true
}

health_manager_pid() {
    local body
    body="$(curl -fsS -m 3 "$SUPERVISOR/health" 2>/dev/null || true)"
    [ -n "$body" ] || return 0
    field_of "$body" managerPid
}

pid_is_tofu_manager() {
    local pid="$1" comm="" cmdline=""
    [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null || return 1
    if [ -r "$PROC_ROOT/$pid/comm" ]; then
        comm="$(tr -d '\r\n' <"$PROC_ROOT/$pid/comm" 2>/dev/null || true)"
        case "$comm" in
            *tofu-manager*|*tofu*) return 0 ;;
        esac
    fi
    if [ -r "$PROC_ROOT/$pid/cmdline" ]; then
        cmdline="$(tr '\0' ' ' <"$PROC_ROOT/$pid/cmdline" 2>/dev/null || true)"
        case "$cmdline" in
            *tofu-manager*|*" manager"*) return 0 ;;
        esac
    fi
    # Fallback when /proc is unavailable (e.g. non-Linux): confirm /health still names this PID.
    [ "$(health_manager_pid)" = "$pid" ]
}

stop_detached_manager_pid() {
    local pid="$1" expected_ticks="$2" current_ticks="" deadline
    [ -n "$pid" ] || return 0
    case "$pid" in
        *[!0-9]*|0|1) return 0 ;;
    esac
    [ "$pid" != "$$" ] || return 0
    if ! kill -0 "$pid" 2>/dev/null; then
        return 0
    fi
    if [ -n "$expected_ticks" ]; then
        current_ticks="$(proc_start_ticks_of "$pid")"
        if [ -n "$current_ticks" ] && [ "$current_ticks" != "$expected_ticks" ]; then
            return 0
        fi
    fi
    if ! pid_is_tofu_manager "$pid"; then
        return 0
    fi
    say "stopping detached live supervisor pid $pid (data/supervisor.pid was absent or stale)"
    kill -TERM "$pid" 2>/dev/null || true
    deadline=$((SECONDS + 10))
    while [ "$SECONDS" -lt "$deadline" ]; do
        if ! kill -0 "$pid" 2>/dev/null; then
            return 0
        fi
        if [ -n "$expected_ticks" ]; then
            current_ticks="$(proc_start_ticks_of "$pid")"
            if [ -n "$current_ticks" ] && [ "$current_ticks" != "$expected_ticks" ]; then
                return 0
            fi
        fi
        sleep 1
    done
    # Escalate to SIGKILL only after re-verifying start ticks and identity so a
    # recycled PID is never signalled.
    if kill -0 "$pid" 2>/dev/null && pid_is_tofu_manager "$pid"; then
        if [ -z "$expected_ticks" ] || [ "$(proc_start_ticks_of "$pid")" = "$expected_ticks" ]; then
            say "detached supervisor pid $pid did not exit on SIGTERM; sending SIGKILL"
            kill -KILL "$pid" 2>/dev/null || true
            sleep 1
        fi
    fi
    ! kill -0 "$pid" 2>/dev/null || [ -n "$expected_ticks" ] && [ "$(proc_start_ticks_of "$pid")" != "$expected_ticks" ]
}

bounce_supervisor() {
    [ -x "$PROJECT/supervisor.sh" ] || return 1
    local old_pid="" old_ticks="" live_after_stop="" new_pid="" deadline
    old_pid="$(health_manager_pid)"
    if [ -z "$old_pid" ] && [ -n "${BEFORE_PID:-}" ]; then
        old_pid="$BEFORE_PID"
    fi
    if [ -n "$old_pid" ]; then
        old_ticks="$(proc_start_ticks_of "$old_pid")"
    fi

    say "bouncing the supervisor daemon so it execs the published manager"
    (cd "$PROJECT" && ./supervisor.sh stop >/dev/null 2>&1) || true
    sleep 1

    # If the live manager was started detached (no data/supervisor.pid),
    # `supervisor.sh stop` is a no-op and spawning `supervisor.sh daemon` would
    # cause an EADDRINUSE loop while `/health` still answers from the old PID.
    if [ -n "$old_pid" ]; then
        stop_detached_manager_pid "$old_pid" "$old_ticks" || true
    fi
    live_after_stop="$(health_manager_pid)"
    if [ -n "$old_pid" ] && [ "$live_after_stop" = "$old_pid" ]; then
        say "supervisor pid $old_pid is still serving $SUPERVISOR after stop; refusing to spawn a duplicate daemon (would EADDRINUSE)"
        return 1
    fi

    if ! (cd "$PROJECT" && ./supervisor.sh daemon >/dev/null 2>&1); then
        say "supervisor.sh daemon failed; the published manager was not started"
        return 1
    fi
    deadline=$((SECONDS + 30))
    while [ "$SECONDS" -lt "$deadline" ]; do
        new_pid="$(health_manager_pid)"
        if [ -n "$new_pid" ] && { [ -z "$old_pid" ] || [ "$new_pid" != "$old_pid" ]; }; then
            return 0
        fi
        sleep 1
    done
    say "bounced supervisor did not come up with a new managerPid on $SUPERVISOR (old=${old_pid:-none}, current=${new_pid:-none})"
    return 1
}

wait_for_active() {
    # wait_for_active <seconds>: poll `measure` until active or the deadline.
    # The last verdict is printed either way, so a caller that gives up still
    # has the final measurement to report.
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
BEFORE="$(measure 2>/dev/null || true)"
if [ -z "$BEFORE" ]; then
    echo "manager_activation: could not measure the manager" >&2
    exit 4
fi

is_active() { [ "$(field_of "$1" active)" = "true" ]; }

emit_verdict() {
    # emit_verdict <verdict> <exit-code> [recovery key=value ...]
    local verdict="$1" code="$2" document summary
    document="$(with_recovery "$verdict" "${@:3}")"
    if [ "$JSON" = "1" ]; then
        printf '%s\n' "$document"
    else
        field_of "$document" detail
        local summary
        summary="$(node -e '
let document = {};
try { document = JSON.parse(process.argv[1] || "{}"); } catch { document = {}; }
process.stdout.write(String((document.recovery || {}).summary || ""));
' "$document" 2>/dev/null || true)"
        [ -z "$summary" ] || printf '%s\n' "$summary"
    fi
    exit "$code"
}

if is_active "$BEFORE"; then
    emit_verdict "$BEFORE" 0
fi
if [ "$(field_of "$BEFORE" published)" != "true" ]; then
    emit_verdict "$BEFORE" 0
fi

PUBLISHED_SHA="$(field_of "$BEFORE" publishedSha256)"
BEFORE_SHA="$(field_of "$BEFORE" runningSha256)"
BEFORE_PID="$(field_of "$BEFORE" runningPid)"
BEFORE_REASON="$(field_of "$BEFORE" reason)"

RECOVERY=(
    "recovery.attempted=true"
    "recovery.beforeSha256=$BEFORE_SHA"
    "recovery.beforePid=$BEFORE_PID"
    "recovery.beforeReason=$BEFORE_REASON"
)

# 1. In-place reload. This is the only action that makes the published bytes
#    execute without disturbing the worker, and it is the reason the prover
#    exists: a `stale` verdict has to be followed by an attempt plus a NEW
#    measurement, not by a claim.
RELOAD_ATTEMPTED=0
RELOAD_ACCEPTED=0
RELOAD_HTTP_STATUS=""
RELOAD_BINARY_SHA256=""
FINGERPRINT="$(published_source_fingerprint)"
if [ -n "$FINGERPRINT" ]; then
    RELOAD_ATTEMPTED=1
    if post_reload "$FINGERPRINT"; then
        RELOAD_ACCEPTED=1
        say "supervisor accepted /reload for ${PUBLISHED_SHA:0:12}; waiting for the re-exec"
    fi
else
    say "cannot reload: the published manager ${PUBLISHED_SHA:0:12} reported no source fingerprint"
fi
RECOVERY+=(
    "recovery.reloadAttempted=$([ "$RELOAD_ATTEMPTED" -eq 1 ] && echo true || echo false)"
    "recovery.reloadAccepted=$([ "$RELOAD_ACCEPTED" -eq 1 ] && echo true || echo false)"
    "recovery.reloadHttpStatus=$RELOAD_HTTP_STATUS"
    "recovery.reloadCandidateSha256=$RELOAD_BINARY_SHA256"
)

WAIT=$((TIMEOUT > 25 ? 25 : TIMEOUT))
CURRENT=""
if [ "$RELOAD_ACCEPTED" -eq 1 ]; then
    CURRENT="$(wait_for_active "$WAIT" || true)"
fi
if [ -z "$CURRENT" ] || ! is_active "$CURRENT"; then
    # 2. Bounded supervisor bounce, only when explicitly allowed.
    if [ "$ALLOW_RESTART" -eq 1 ]; then
        if bounce_supervisor; then
            RECOVERY+=("recovery.bounced=true")
            CURRENT="$(wait_for_active "$WAIT" || true)"
        fi
    fi
fi

# The final verdict is a FRESH measurement of the manager as it stands now,
# with the same prover: never the pre-reload document, never an inference.
FINAL="$(measure 2>/dev/null || true)"
[ -n "$FINAL" ] || FINAL="$CURRENT"
[ -n "$FINAL" ] || FINAL="$BEFORE"

RECOVERY+=(
    "recovery.afterSha256=$(field_of "$FINAL" runningSha256)"
    "recovery.afterPid=$(field_of "$FINAL" runningPid)"
    "recovery.afterReason=$(field_of "$FINAL" reason)"
)

if is_active "$FINAL"; then
    RECOVERY+=("recovery.reloaded=$([ "$RELOAD_ACCEPTED" -eq 1 ] && echo true || echo false)")
    RECOVERY+=("recovery.summary=published manager ${PUBLISHED_SHA:0:12} is executing as pid $(field_of "$FINAL" runningPid) (evidence: $(field_of "$FINAL" evidence))")
    emit_verdict "$FINAL" 0 "${RECOVERY[@]}"
fi

# Not active. Report both digests and the reason, and say what was tried.
AFTER_SHA="$(field_of "$FINAL" runningSha256)"
AFTER_REASON="$(field_of "$FINAL" reason)"
if [ "$RELOAD_ATTEMPTED" -eq 1 ]; then
    action="attempted POST /reload (HTTP ${RELOAD_HTTP_STATUS:-none})"
else
    action="could not attempt a reload"
fi
if [ -n "$AFTER_SHA" ]; then
    RECOVERY+=("recovery.summary=${action}; the executing image is ${AFTER_SHA:0:12}, NOT the published ${PUBLISHED_SHA:0:12} (reason: ${AFTER_REASON})")
else
    RECOVERY+=("recovery.summary=${action}; the executing image could not be measured, so the published ${PUBLISHED_SHA:0:12} is not proven (reason: ${AFTER_REASON})")
fi
case "$AFTER_REASON" in
    active) emit_verdict "$FINAL" 0 "${RECOVERY[@]}" ;;
    stale) emit_verdict "$FINAL" 3 "${RECOVERY[@]}" ;;
    *) emit_verdict "$FINAL" 4 "${RECOVERY[@]}" ;;
esac
