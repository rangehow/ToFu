#!/usr/bin/env bash
# ════════════════════════════════════════════════════════════════
#  deploy_receipt.sh — the durable receipt of one published release
# ════════════════════════════════════════════════════════════════
#
#  Publishing and verification are two steps. `release_server.sh` flips
#  `data/releases/current` before a restarted worker serves the binary and
#  before `smoke_server.sh` has run, so a deploy killed in that window leaves a
#  release that is LIVE and UNAUDITED. This script owns the receipt that makes
#  the difference between "published" and "confirmed" durable:
#
#    data/releases/<sha256>/deploy-receipt.json      (schema
#    tofu.deploy-receipt/v1, always written temp-file + fsync + rename +
#    directory fsync, so a reader sees a complete document or none)
#
#  States, in order, each written only AFTER the step it names:
#    started    the slot directory is being populated (current still old)
#    published  `current` was switched to this slot
#    restarting a supervisor restart was requested for this slot
#    verified   the live worker served this exact digest and the smoke gate
#               passed — the only state the manager reports as trusted
#    failed / rolled-back   the deploy gave up; `current` may already be back
#
#  A kill leaves the last completed state behind, so a killed deploy reads as
#  `unverified` with the phase it reached — never as a verified release.
#
#  Usage:
#    deploy_receipt.sh begin   --release-dir DIR [--revision REV]
#                              [--server-sha SHA] [--manager-sha SHA]
#                              [--previous-sha SHA] [--deploy-id ID]
#    deploy_receipt.sh stage   --release-dir DIR --state published|restarting
#                              [--detail TEXT] [--http-status CODE]
#    deploy_receipt.sh confirm --release-dir DIR [--live-digest SHA]
#                              [--detail TEXT]
#    deploy_receipt.sh fail    --release-dir DIR [--state failed|rolled-back]
#                              [--detail TEXT]
#    deploy_receipt.sh show    [--release-root DIR | --release-dir DIR] [--json]
#                              exit 0 verified, 3 unverified/absent, 1 no release root
#
#  `show` reproduces the Rust predicate in
#  `packages/tofu-manager/src/deploy_receipt.rs`; the tests there drive both
#  readers over the same trees and fail when they disagree.
#
set -euo pipefail

PROJECT="$(cd "$(dirname "$0")/.." && pwd -P)"

COMMAND="${1:-}"
if [ -n "$COMMAND" ]; then shift; fi

RELEASE_DIR=""
RELEASE_ROOT=""
STATE=""
DETAIL=""
HTTP_STATUS=""
LIVE_DIGEST=""
REVISION=""
SERVER_SHA=""
MANAGER_SHA=""
PREVIOUS_SHA=""
DEPLOY_ID=""
JSON=0

while [ "$#" -gt 0 ]; do
    case "$1" in
        --release-dir) RELEASE_DIR="${2:?--release-dir needs a directory}"; shift 2 ;;
        --release-root) RELEASE_ROOT="${2:?--release-root needs a directory}"; shift 2 ;;
        --state) STATE="${2:?--state needs a value}"; shift 2 ;;
        --detail|--deploy-detail) DETAIL="${2:-}"; shift 2 ;;
        --http-status) HTTP_STATUS="${2:-}"; shift 2 ;;
        --live-digest) LIVE_DIGEST="${2:-}"; shift 2 ;;
        --revision|--source-revision) REVISION="${2:-}"; shift 2 ;;
        --server-sha) SERVER_SHA="${2:-}"; shift 2 ;;
        --manager-sha) MANAGER_SHA="${2:-}"; shift 2 ;;
        --previous-sha) PREVIOUS_SHA="${2:-}"; shift 2 ;;
        --deploy-id) DEPLOY_ID="${2:?--deploy-id needs a value}"; shift 2 ;;
        --json) JSON=1; shift ;;
        -h|--help)
            sed -n '2,43p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *) echo "deploy_receipt: unknown option $1" >&2; exit 2 ;;
    esac
done

case "$COMMAND" in
    begin|stage|confirm|fail|show) ;;
    "")
        sed -n '2,43p' "$0" | sed 's/^# \{0,1\}//' >&2
        exit 2
        ;;
    *) echo "deploy_receipt: unknown command $COMMAND" >&2; exit 2 ;;
esac

if [ -z "$RELEASE_ROOT" ]; then
    RELEASE_ROOT="$PROJECT/data/releases"
fi

exec node - "$COMMAND" "$JSON" "$RELEASE_DIR" "$RELEASE_ROOT" "$STATE" "$DETAIL" \
    "$HTTP_STATUS" "$LIVE_DIGEST" "$REVISION" "$SERVER_SHA" "$MANAGER_SHA" \
    "$PREVIOUS_SHA" "$DEPLOY_ID" <<'NODE'
const crypto = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");

const [
  command,
  jsonFlag,
  releaseDirArg,
  releaseRootArg,
  stateArg,
  detail,
  httpStatus,
  liveDigest,
  revision,
  serverSha,
  managerSha,
  previousSha,
  deployId,
] = process.argv.slice(2);

const SCHEMA = "tofu.deploy-receipt/v1";
const RECEIPT_FILE = "deploy-receipt.json";
const MANIFEST_FILE = "manifest.json";
const HISTORY_LIMIT = 40;
const VERIFIED = "verified";

function formatLocalIso(date = new Date()) {
  const pad = (n) => String(n).padStart(2, "0");
  const offsetMin = -date.getTimezoneOffset();
  const sign = offsetMin >= 0 ? "+" : "-";
  const absMin = Math.abs(offsetMin);
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}`
    + `T${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`
    + `${sign}${pad(Math.floor(absMin / 60))}${pad(absMin % 60)}`;
}

function fail(message, code = 1) {
  process.stderr.write(`deploy_receipt: ${message}\n`);
  process.exit(code);
}

function resolveDir(raw, root) {
  const candidate = raw ? path.resolve(raw) : path.resolve(root, "current");
  try {
    return fs.realpathSync(candidate);
  } catch {
    return candidate;
  }
}

function readReceipt(dir) {
  const file = path.join(dir, RECEIPT_FILE);
  let text;
  try {
    text = fs.readFileSync(file, "utf8");
  } catch (error) {
    return { file, document: null, missing: error.code === "ENOENT", error: error.message };
  }
  try {
    const parsed = JSON.parse(text);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
      return { file, document: null, missing: false, error: "receipt is not a JSON object" };
    }
    return { file, document: parsed, missing: false, error: null };
  } catch (error) {
    return { file, document: null, missing: false, error: error.message };
  }
}

function readManifest(dir) {
  try {
    const parsed = JSON.parse(fs.readFileSync(path.join(dir, MANIFEST_FILE), "utf8"));
    return parsed && typeof parsed === "object" && !Array.isArray(parsed) ? parsed : {};
  } catch {
    return {};
  }
}

// Atomic, durable replace: temp file in the same directory, fsync the file,
// rename over the receipt, then fsync the directory so the rename survives a
// power loss. A reader therefore never observes a half-written receipt.
function writeReceipt(dir, document) {
  fs.mkdirSync(dir, { recursive: true });
  const target = path.join(dir, RECEIPT_FILE);
  const temporary = path.join(dir, `.${RECEIPT_FILE}.${process.pid}.tmp`);
  const text = `${JSON.stringify(document, null, 2)}\n`;
  const fd = fs.openSync(temporary, "w", 0o644);
  try {
    fs.writeFileSync(fd, text);
    fs.fsyncSync(fd);
  } finally {
    fs.closeSync(fd);
  }
  fs.renameSync(temporary, target);
  try {
    const dirFd = fs.openSync(dir, "r");
    try {
      fs.fsyncSync(dirFd);
    } finally {
      fs.closeSync(dirFd);
    }
  } catch {
    // Directory fsync is unsupported on some filesystems; the rename itself is
    // still atomic, so the worst case is a lost receipt after a crash, which
    // reads as unverified rather than as verified.
  }
  return target;
}

function str(value) {
  return typeof value === "string" ? value : "";
}

function trusty(value) {
  if (value === true) return true;
  if (typeof value === "string") return value.trim() !== "" && value !== "0" && value !== "false";
  if (typeof value === "number") return value !== 0;
  return false;
}

// Kept in the same order and vocabulary as `ReleaseTrust::evaluate` in
// packages/tofu-manager/src/deploy_receipt.rs.
function classify(dir) {
  const slot = path.basename(dir);
  const manifest = readManifest(dir);
  const receipt = readReceipt(dir);
  const verdict = (trust, reason) => ({ trust, reason, slot, dir, manifest, receipt: receipt.document || {} });
  if (receipt.missing) return verdict("unverified", "no-receipt");
  if (!receipt.document) return verdict("unverified", `unreadable-receipt: ${receipt.error}`);
  const document = receipt.document;
  if (str(document.schema) !== SCHEMA) return verdict("unverified", "unknown-schema");
  if (str(document.state) !== VERIFIED) {
    const state = str(document.state);
    return verdict("unverified", state ? `state-${state}` : "state-missing");
  }
  if (!str(document.finishedAt)) return verdict("unverified", "no-finished-at");
  const smoke = document.smoke && typeof document.smoke === "object" ? document.smoke : null;
  if (!smoke || !trusty(smoke.ran)) return verdict("unverified", "smoke-not-run");
  if (!trusty(smoke.ok)) return verdict("unverified", "smoke-failed");
  if (str(document.releaseSha256) !== slot) return verdict("unverified", "slot-mismatch");
  if (str(manifest.sha256) && str(document.serverSha256) !== str(manifest.sha256)) {
    return verdict("unverified", "manifest-mismatch");
  }
  if (str(manifest.sourceRevision) && str(document.sourceRevision) !== str(manifest.sourceRevision)) {
    return verdict("unverified", "revision-mismatch");
  }
  return verdict("verified", "");
}

function shortSlot(slot) {
  return slot.slice(0, 12);
}

function describe(verdict) {
  if (verdict.trust === "verified") {
    const finished = str(verdict.receipt.finishedAt);
    const smoke = verdict.receipt.smoke && str(verdict.receipt.smoke.detail);
    return `release ${shortSlot(verdict.slot)} is VERIFIED (deploy ${str(verdict.receipt.deployId)} finished ${finished}, smoke ok: ${smoke || "ok"})`;
  }
  if (verdict.trust === "absent") {
    return "no published release: data/releases/current does not resolve";
  }
  const document = verdict.receipt;
  const smoke = document.smoke && typeof document.smoke === "object"
    ? `ran=${trusty(document.smoke.ran)} ok=${trusty(document.smoke.ok)}`
    : "not-recorded";
  return `release ${shortSlot(verdict.slot)} is LIVE BUT UNVERIFIED (${verdict.reason}): deploy ${str(document.deployId) || "?"} `
    + `last recorded state '${str(document.state) || "none"}' at ${str(document.updatedAt) || "unknown"}, `
    + `finishedAt=${str(document.finishedAt) || "none"}, smoke=${smoke} — treat it as an unconfirmed publish, not a verified deploy`;
}

function historyOf(document) {
  const history = Array.isArray(document.history) ? document.history.filter((entry) => entry && typeof entry === "object") : [];
  return history.slice(-HISTORY_LIMIT);
}

function transition(dir, state, extra = {}, note = "") {
  const existing = readReceipt(dir);
  const document = existing.document ? { ...existing.document } : {};
  const at = formatLocalIso();
  document.history = historyOf(document);
  document.history.push({ state, at, detail: note });
  document.state = state;
  document.updatedAt = at;
  Object.assign(document, extra);
  return writeReceipt(dir, document);
}

const dir = resolveDir(releaseDirArg, releaseRootArg);

if (command === "show") {
  const missing = !fs.existsSync(dir);
  const verdict = missing
    ? { trust: "absent", reason: "no-current-release", slot: "", dir, manifest: {}, receipt: {} }
    : classify(dir);
  const human = describe(verdict);
  if (jsonFlag === "1") {
    process.stdout.write(
      `${JSON.stringify({
        trust: verdict.trust,
        reason: verdict.reason,
        releaseDir: verdict.slot,
        path: verdict.dir,
        receiptPath: path.join(verdict.dir, RECEIPT_FILE),
        state: str(verdict.receipt.state),
        deployId: str(verdict.receipt.deployId),
        summary: human,
      })}\n`,
    );
  } else {
    process.stdout.write(`${human}\n`);
  }
  process.exit(verdict.trust === "verified" ? 0 : 3);
}

if (command === "begin") {
  if (!fs.existsSync(dir)) fail(`release directory does not exist: ${dir}`);
  const now = formatLocalIso();
  const slot = path.basename(dir);
  const previous = readReceipt(dir).document || {};
  const document = {
    schema: SCHEMA,
    deployId: deployId || `${now.replace(/[-:+]/g, "").slice(0, 15)}-${process.pid}-${crypto.randomBytes(3).toString("hex")}`,
    state: "started",
    releaseSha256: slot,
    releaseDir: dir,
    serverSha256: serverSha || slot,
    managerSha256: managerSha || "",
    previousReleaseSha256: previousSha || "",
    sourceRevision: revision || str(readManifest(dir).sourceRevision),
    startedAt: now,
    updatedAt: now,
    finishedAt: "",
    restart: { requested: false, at: "", httpStatus: "" },
    smoke: { ran: false, ok: false, at: "", detail: "" },
    history: [{ state: "started", at: now, detail: detail || "publishing release slot" }],
  };
  const written = writeReceipt(dir, document);
  process.stdout.write(`${written}\n`);
  process.exit(0);
}

if (command === "stage") {
  const allowed = ["published", "restarting", "started"];
  if (!allowed.includes(stateArg)) fail(`stage needs --state ${allowed.join("|")}`, 2);
  const extra = {};
  if (stateArg === "restarting") {
    extra.restart = { requested: true, at: formatLocalIso(), httpStatus: httpStatus || "" };
  } else if (stateArg === "published") {
    extra.publishedAt = formatLocalIso();
  }
  const written = transition(dir, stateArg, extra, detail);
  process.stdout.write(`${written}\n`);
  process.exit(0);
}

if (command === "confirm") {
  const at = formatLocalIso();
  const existing = readReceipt(dir).document || {};
  if (str(existing.state) === "rolled-back" || str(existing.state) === "failed") {
    fail(`refusing to confirm a receipt that already ended as '${str(existing.state)}'`, 4);
  }
  const written = transition(
    dir,
    VERIFIED,
    {
      finishedAt: at,
      liveDigest: liveDigest || "",
      smoke: {
        ran: true,
        ok: true,
        at,
        detail: detail || "smoke_server.sh passed",
      },
    },
    detail || "live digest matched the published release and smoke passed",
  );
  process.stdout.write(`${written}\n`);
  process.exit(0);
}

if (command === "fail") {
  const state = stateArg || "failed";
  const at = formatLocalIso();
  const written = transition(dir, state, { finishedAt: at }, detail || `deploy ended as ${state}`);
  process.stdout.write(`${written}\n`);
  process.exit(0);
}

fail(`unknown command ${command}`, 2);
NODE
