#!/usr/bin/env bash
# ════════════════════════════════════════════════════════════════
#  build_release_binaries.sh — build the release artifacts AND write
#  the receipt that proves which bytes were built from which source
# ════════════════════════════════════════════════════════════════
#
#  Why this exists: `asgn-7f59b37e2dfc` spent 146 s building the release, proved
#  every fix's literal was present in the new binaries and that no literal count
#  dropped — and then the deploy, which had no way to publish an existing build,
#  compiled again and shipped a second, UNVERIFIED binary. The audit was real; it
#  simply was not about the bytes that ended up serving traffic.
#
#  So a build now leaves a receipt behind, and the deploy can publish *that*
#  build:
#
#    ./scripts/build_release_binaries.sh                       # build + receipt
#    ./scripts/deploy_local.sh --reuse-build data/releases/build-<rev>-<artifact>.json
#
#  The receipt records the source revision the bytes were COMPILED FROM — measured
#  before the compiler starts, never when the receipt is written — plus
#  `headAtStart`/`headAtFinish` and `sourceMovedDuringBuild`, the cargo command
#  line that actually ran, the `--locked` bit, the toolchain versions, and the
#  path + sha256 + size of every artifact the deploy publishes.
#
#  Why the revision is captured first: a build does not own the repository for its
#  duration. On 2026-12-13 a release build started at 20:28:24 from `be80504f6`
#  and `e1c01141f` landed on main at 20:31:23, mid-build. The receipt used to be
#  stamped with `git rev-parse HEAD` AT RECEIPT-WRITING TIME (line 151), so it
#  named `e1c01141f` while every byte in it came from `be80504f6` — and nothing
#  could refuse it, because the deploy's gate compares the receipt's revision with
#  HEAD and both said `e1c01141f`. A literal unique to the newer commit
#  (`dev-host`) probing 0 was the only thing that caught it. So the source
#  identity is measured BEFORE `cargo` runs and recorded with the dirty state of
#  that same moment, HEAD is measured AGAIN when the build returns, and the
#  receipt says which tree the bytes came from plus whether the tree moved under
#  the compiler (`sourceMovedDuringBuild`, which `deploy_local.sh --reuse-build`
#  refuses). The receipt's FILE NAME is keyed by the start revision too, so a
#  tree that arrived mid-build cannot take the receipt's name.
#  The deploy re-hashes every artifact, re-reads HEAD, re-checks the worktree and
#  re-derives the command from its own build plan before it publishes anything;
#  a receipt that disagrees refuses by name (see `deploy_local.sh`).
#
#  The command line and the artifact set are NOT duplicated here: they are read
#  from `deploy_local.sh --print-build-plan`, so this script cannot record a
#  build the deploy would not recognize.
#
#  The artifact set includes the FRONTEND BUNDLE (`static/vite`, role
#  `frontend`), because a release that publishes binaries and says nothing about
#  the bundle has published half a release — that is how a checkout with no
#  manifest reached a browser. A tree artifact is measured by
#  `scripts/frontend_bundle_digest.mjs` (the manifest digest plus the digest of
#  every file the manifest names) and the receipt then declares where the served
#  bytes come from (`frontend.source`, `checkout`), so `--reuse-build` can refuse
#  a bundle that is not the audited one, by name.
#
#  A RECEIPT ALONE CANNOT PROVE THE OBJECT CODE. Every claim above is about the
#  tree and about the file's sha256, and both can be true of bytes compiled from a
#  different tree — which is exactly what the 2026-12-13 audit found in the
#  canonical `target/release`: `tofu-engine` on disk was `555a43d7` (55502208
#  bytes, written at 22:38, covered by NO receipt) while the newest receipt named
#  `23d7f2f4` (55273464 bytes), with `[profile.release] incremental = true` and a
#  shared 373-session `target/release/incremental/` in which `tofu-core-rs` had
#  been compiled at 22:15 AND 22:35. So this script now also MEASURES the binding
#  and writes what it measured:
#
#   * `CARGO_INCREMENTAL=0` is exported for the compile, and any incremental
#     session that appears in the target dir meanwhile makes the build REFUSE
#     (exit 6): an incremental release build can assemble one binary from two
#     trees' object code, and no receipt can see that afterwards.
#   * `scripts/release_build_verify.cjs` derives, from git history, the string
#     literals the tree's own recent commits introduce in the package that BUILDS
#     each binary, and requires every one of them to appear in the bytes. The
#     scope is the binary's own crate, not its dependency closure: measured on the
#     real workspace, a literal from `tofu-contracts` was absent from
#     `tofu-sql-authority` because that crate never reaches that item, and a check
#     that cannot rule that out would refuse honest builds. Comments, `#[...]`
#     attributes and `#[cfg(test)]` modules are skipped for the same reason (a
#     `///` sentence is documentation, not object code).
#     It also asks `tofu-manager source-fingerprint --project .` whether the
#     fingerprint the manager EMBEDDED equals the one this tree hashes to — the
#     one binary that can answer for itself.
#   * The receipt records `verified: true|false` and the measurement under
#     `verification`, and a mismatch exits 7 with the offending literal named.
#     `deploy_local.sh` refuses a binary whose sha256 no verified receipt covers
#     (`artifact-unreceipted`, exit 33) and one whose recorded literals are not in
#     its bytes (`build-literals-unverified`, exit 34).
#
#  `--source-revision <sha>` pins the tree the bytes came from. Only `--no-build`
#  accepts it, and only because that is how `deploy_local.sh` attests bytes its own
#  in-deploy compile just produced: the deploy measured HEAD before it started
#  cargo, so the receipt must name THAT revision, not the HEAD of attestation time.
#
#  Exit codes: 0 receipt written and the bytes verified; 2 usage/build-plan
#  problem; 3 the source revision cannot be measured (no receipt is written
#  without it); 4 an artifact the build was supposed to produce is missing
#  (including a frontend bundle that is absent or does not describe a servable
#  bundle); 5 the receipt could not be written; 6 the build used an incremental
#  session, so its bytes cannot be said to come from one tree; 7 the receipt was
#  written with `verified: false` and names the literal that is missing.
#
#  Output: the receipt path is the LAST line on stdout, so a caller can capture
#  it with `receipt="$(scripts/build_release_binaries.sh | tail -1)"`.
#
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd -P)"

# Never let inherited GIT_* repository overrides hijack `git -C "$PROJECT"`.
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR \
    GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES \
    GIT_PREFIX GIT_SUPER_PREFIX

PROJECT="$(cd "$(dirname "$0")/.." && pwd -P)"
RELEASE_ROOT=""
RUN_BUILD=1
QUIET=0
SOURCE_REVISION_PINNED=""

while [ "$#" -gt 0 ]; do
    case "$1" in
        --project)
            [ "$#" -ge 2 ] || { echo "--project needs a directory" >&2; exit 2; }
            PROJECT="$2"; shift 2 ;;
        --release-root)
            [ "$#" -ge 2 ] || { echo "--release-root needs a directory" >&2; exit 2; }
            RELEASE_ROOT="$2"; shift 2 ;;
        --no-build) RUN_BUILD=0; shift ;;
        --source-revision)
            [ "$#" -ge 2 ] || { echo "--source-revision needs a 40-hex commit" >&2; exit 2; }
            SOURCE_REVISION_PINNED="$2"; shift 2 ;;
        --quiet) QUIET=1; shift ;;
        -h|--help)
            awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$0"
            exit 0
            ;;
        *) echo "Unknown option: $1" >&2; exit 2 ;;
    esac
done

PROJECT="$(cd "$PROJECT" && pwd -P)"
RELEASE_ROOT="${RELEASE_ROOT:-$PROJECT/data/releases}"
DEPLOY="$PROJECT/scripts/deploy_local.sh"
# The verifier ships beside this script and implements the whole "are these bytes
# the compilation of that tree?" measurement (see its header). Without it a
# receipt would be the same unbacked claim as before, so its absence REFUSES
# rather than silently skipping the check.
VERIFY_TOOL="$SCRIPT_DIR/release_build_verify.cjs"

if [ -n "$SOURCE_REVISION_PINNED" ]; then
    if ! printf '%s' "$SOURCE_REVISION_PINNED" | grep -Eqx '[0-9a-f]{40}'; then
        echo "build_release_binaries: --source-revision '$SOURCE_REVISION_PINNED' is not a full 40-hex commit" >&2
        exit 2
    fi
    if [ "$RUN_BUILD" -eq 1 ]; then
        echo "build_release_binaries: --source-revision is only for --no-build (a compile measures its own start, before cargo runs)" >&2
        exit 2
    fi
fi

say() { printf '[build %s] %s\n' "$(date +%H:%M:%S)" "$*"; }

[ -r "$VERIFY_TOOL" ] || {
    echo "build_release_binaries: $VERIFY_TOOL is missing, so the bytes could not be bound to the tree; refusing to write a receipt that proves nothing" >&2
    exit 2
}
[ -r "$DEPLOY" ] || { echo "build_release_binaries: $DEPLOY is missing, so the build plan cannot be read" >&2; exit 2; }
PLAN="$(bash "$DEPLOY" --print-build-plan)" || {
    echo "build_release_binaries: '$DEPLOY --print-build-plan' failed; refusing to build without a plan" >&2
    exit 2
}

# The argv comes from the plan, so `--locked`/`--offline` and the crate/bin list
# can never drift from what the deploy expects.
mapfile -t BUILD_ARGV < <(
    node -e '
const plan = JSON.parse(process.argv[1] || "{}");
if (!Array.isArray(plan.commandArgv) || plan.commandArgv.length === 0) {
  process.stderr.write("build_release_binaries: the build plan has no commandArgv\n");
  process.exit(2);
}
for (const argument of plan.commandArgv) process.stdout.write(`${argument}\n`);
' "$PLAN"
)

# ── The source identity, measured BEFORE the compiler runs ──────────────────
# Everything below describes the tree the bytes come from, and it cannot be
# measured afterwards: by then another landing may own HEAD (see the header).
mapfile -t GENERATED_PATHS < <(
    node -e '
const plan = JSON.parse(process.argv[1] || "{}");
for (const value of (Array.isArray(plan.generatedPaths) ? plan.generatedPaths : [])) {
  if (typeof value === "string" && value !== "") process.stdout.write(`${value}\n`);
}
' "$PLAN"
)
mapfile -t MULTICALL_LINKS < <(
    node -e '
const plan = JSON.parse(process.argv[1] || "{}");
for (const entry of (Array.isArray(plan.multicallLinks) ? plan.multicallLinks : [])) {
  if (entry && typeof entry.source === "string" && typeof entry.target === "string" && entry.source && entry.target) {
    process.stdout.write(`${entry.source}:${entry.target}\n`);
  }
}
' "$PLAN"
)

source_head() {
    git -C "$PROJECT" rev-parse HEAD 2>/dev/null || true
}

# The same measurement the receipt has always made — tracked modifications,
# untracked files ignored, the plan's generated paths excluded — taken at START
# instead of at receipt-writing time, because this is the tree the bytes come
# from. The exclusions are the plan's own list, so a hand-kept second copy cannot
# drift from `deploy_local.sh`.
source_status() {
    local -a argv=(status --porcelain --untracked-files=no -- .)
    local value
    for value in ${GENERATED_PATHS[@]+"${GENERATED_PATHS[@]}"}; do
        argv+=(":(exclude)$value")
    done
    git -C "$PROJECT" "${argv[@]}" 2>/dev/null || true
}

SOURCE_REVISION="$(source_head)"
if [ -n "$SOURCE_REVISION_PINNED" ]; then
    # Bytes that were compiled by somebody else (the deploy's in-build compile)
    # belong to the revision measured BEFORE that compile, not to whatever HEAD
    # is now.
    SOURCE_REVISION="$SOURCE_REVISION_PINNED"
    say "Attesting bytes compiled from the pinned revision ${SOURCE_REVISION:0:12}"
fi
if ! printf '%s' "$SOURCE_REVISION" | grep -Eqx '[0-9a-f]{40}'; then
    echo "build_release_binaries: cannot measure the source revision ('git rev-parse HEAD' in $PROJECT returned '$SOURCE_REVISION'); a receipt that cannot name its source is not written" >&2
    exit 3
fi
SOURCE_STATUS_AT_START="$(source_status)"
if [ -n "$SOURCE_STATUS_AT_START" ]; then
    say "Source ${SOURCE_REVISION} is DIRTY (tracked edits outside the generated paths); the receipt records that"
else
    say "Source ${SOURCE_REVISION}"
fi

# ── Incremental sessions: the mixed-artefact vector, measured ───────────────
# `CARGO_INCREMENTAL=0` is belt AND braces: `[profile.release]` no longer sets
# `incremental` (see the Cargo.toml comment), and the environment variable
# overrides a profile that tries to set it again. The measurement below is what
# makes a silent re-arming impossible: a session directory that appears in the
# target dir during THIS build means cargo reused object code across tree states,
# and then no receipt can claim these bytes belong to one tree.
INCREMENTAL_DIR="$PROJECT/target/release/incremental"
incremental_sessions() { # -> "<count> <latest-session-name>"
    [ -d "$INCREMENTAL_DIR" ] || { printf '0 none\n'; return 0; }
    local count latest
    count="$(ls -1 "$INCREMENTAL_DIR" 2>/dev/null | grep -c '^s-' || true)"
    latest="$(ls -1t "$INCREMENTAL_DIR" 2>/dev/null | head -1 || true)"
    printf '%s %s\n' "${count:-0}" "${latest:-none}"
}
# A session written DURING the build is the proof; the count alone misses a cargo
# that reuses an existing session directory. `ls -1t` on 373 entries is one readdir.
incremental_touched_since() { # epoch -> yes|no
    node -e '
const fs = require("node:fs");
const dir = process.argv[1];
const since = Number(process.argv[2]) * 1000;
let touched = false;
try {
  for (const entry of fs.readdirSync(dir)) {
    if (!entry.startsWith("s-")) continue;
    try {
      if (fs.statSync(`${dir}/${entry}`).mtimeMs >= since) { touched = true; break; }
    } catch { /* a session removed mid-scan is not evidence */ }
  }
} catch { /* no incremental dir: nothing to report */ }
process.stdout.write(touched ? "yes" : "no");
' "$INCREMENTAL_DIR" "$1" 2>/dev/null || printf 'no'
}
read -r INCREMENTAL_BEFORE INCREMENTAL_LATEST_BEFORE <<<"$(incremental_sessions)"
BUILD_STARTED_EPOCH="$(date +%s)"
export CARGO_INCREMENTAL=0

STARTED_AT="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
if [ "$RUN_BUILD" -eq 1 ]; then
    say "Building in $PROJECT: ${BUILD_ARGV[*]}"
    (
        cd "$PROJECT"
        "${BUILD_ARGV[@]}"
        for pair in ${MULTICALL_LINKS[@]+"${MULTICALL_LINKS[@]}"}; do
            src="${pair%%:*}"
            dst="${pair#*:}"
            if [ ! "$src" -ef "$dst" ]; then
                tmp="${dst}.multicall-tmp.$$"
                ln -f "$src" "$tmp"
                mv -f "$tmp" "$dst"
            fi
        done
        # Reclaim stale *.bak-* files (e.g. tofu-db.bak-YYYYMMDD) not mapped by any live process.
        node - "${CARGO_TARGET_DIR:-$PROJECT/target}/release" <<'NODE' || true
const fs = require("node:fs");
const path = require("node:path");
const releaseDir = process.argv[2];
try {
  const liveExes = new Set();
  if (fs.existsSync("/proc")) {
    for (const ent of fs.readdirSync("/proc")) {
      if (!/^\d+$/.test(ent)) continue;
      try { liveExes.add(fs.realpathSync(fs.readlinkSync(`/proc/${ent}/exe`))); } catch {}
    }
  }
  for (const d of fs.readdirSync(releaseDir, { withFileTypes: true })) {
    if (!d.isFile() || !d.name.includes(".bak-")) continue;
    const full = path.join(releaseDir, d.name);
    let real = full;
    try { real = fs.realpathSync(full); } catch {}
    if (!liveExes.has(real)) {
      try { fs.unlinkSync(full); } catch {}
    }
  }
} catch {}
NODE
    )
else
    say "--no-build: hashing the artifacts already in $PROJECT/target/release/"
fi

# HEAD again, now that the compiler is done. Anything but the same value means
# the tree moved under the build: the receipt keeps the START revision (those are
# the bytes) and says so, which is what makes it refuseable instead of plausible.
SOURCE_HEAD_AT_FINISH="$(source_head)"
SOURCE_MOVED=0
if [ "$SOURCE_HEAD_AT_FINISH" != "$SOURCE_REVISION" ]; then
    SOURCE_MOVED=1
    say "SOURCE MOVED DURING THIS BUILD: it started at ${SOURCE_REVISION} and ended at ${SOURCE_HEAD_AT_FINISH:-an unreadable HEAD}"
    say "  the receipt names the tree the bytes came from (${SOURCE_REVISION:0:12}) and records sourceMovedDuringBuild; --reuse-build refuses such a receipt"
fi

# ── Did this build actually stay non-incremental? ───────────────────────────
read -r INCREMENTAL_AFTER INCREMENTAL_LATEST_AFTER <<<"$(incremental_sessions)"
INCREMENTAL_USED=0
if [ "$RUN_BUILD" -eq 1 ] && [ -d "$INCREMENTAL_DIR" ]; then
    if [ "${INCREMENTAL_AFTER:-0}" -gt "${INCREMENTAL_BEFORE:-0}" ]; then
        INCREMENTAL_USED=1
    elif [ "$(incremental_touched_since "$BUILD_STARTED_EPOCH")" = "yes" ]; then
        INCREMENTAL_USED=1
    fi
fi
if [ "$INCREMENTAL_USED" -eq 1 ]; then
    echo "build_release_binaries: REFUSED — this build used an incremental session in $INCREMENTAL_DIR" >&2
    echo "  before: $INCREMENTAL_BEFORE session(s) (latest ${INCREMENTAL_LATEST_BEFORE})" >&2
    echo "  after:  $INCREMENTAL_AFTER session(s) (latest ${INCREMENTAL_LATEST_AFTER})" >&2
    echo "  an incremental release build can assemble one binary from two trees' object code, and a receipt cannot see that" >&2
    echo "  afterwards. No receipt is written. Keep 'incremental' out of [profile.release] and CARGO_INCREMENTAL=0." >&2
    exit 6
fi

mkdir -p -- "$RELEASE_ROOT" || { echo "build_release_binaries: cannot create $RELEASE_ROOT" >&2; exit 5; }

# One program decides everything the receipt claims, because every claim is a
# measurement: the revision from git, the toolchain from the binaries that ran,
# the digests from the files the build just wrote. Nothing here is asserted.
RECEIPT_PATH="$(
    DEPLOY_BUILD_PLAN="$PLAN" \
    DEPLOY_BUILD_PROJECT="$PROJECT" \
    DEPLOY_BUILD_VERIFY_TOOL="$VERIFY_TOOL" \
    DEPLOY_BUILD_INCREMENTAL="${INCREMENTAL_USED}:${INCREMENTAL_BEFORE}:${INCREMENTAL_AFTER}" \
    DEPLOY_BUILD_FRONTEND_TOOL="$PROJECT/scripts/frontend_bundle_digest.mjs" \
    DEPLOY_BUILD_RELEASE_ROOT="$RELEASE_ROOT" \
    DEPLOY_BUILD_STARTED_AT="$STARTED_AT" \
    DEPLOY_BUILD_SOURCE_REVISION="$SOURCE_REVISION" \
    DEPLOY_BUILD_SOURCE_STATUS="$SOURCE_STATUS_AT_START" \
    DEPLOY_BUILD_SOURCE_HEAD_AT_FINISH="$SOURCE_HEAD_AT_FINISH" \
    DEPLOY_BUILD_SOURCE_MOVED="$SOURCE_MOVED" \
        node - <<'NODE'
const childProcess = require("node:child_process");
const crypto = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");

const plan = JSON.parse(process.env.DEPLOY_BUILD_PLAN || "{}");
const project = String(process.env.DEPLOY_BUILD_PROJECT || "");
const frontendTool = String(process.env.DEPLOY_BUILD_FRONTEND_TOOL || "");
const releaseRoot = String(process.env.DEPLOY_BUILD_RELEASE_ROOT || "");
const startedAt = String(process.env.DEPLOY_BUILD_STARTED_AT || "");
// The verifier is the ONLY implementation of "are these bytes the compilation of
// that tree?": the deploy's publish gate reads the same block back out of this
// receipt, so there is no second opinion to drift from.
const verifyTool = String(process.env.DEPLOY_BUILD_VERIFY_TOOL || "");
let verifier = null;
try {
  verifier = require(verifyTool);
} catch (error) {
  fail(`cannot load the byte-binding verifier '${verifyTool}' (${error.message}); refusing to write a receipt that proves nothing`, 2);
}
const incrementalState = String(process.env.DEPLOY_BUILD_INCREMENTAL || "0:0:0").split(":");
// The source identity comes from the SHELL, measured before (and after) the
// compiler ran. This program must not read HEAD itself: by the time it runs,
// HEAD may belong to a tree the build never saw.
const revisionAtStart = String(process.env.DEPLOY_BUILD_SOURCE_REVISION || "").trim().toLowerCase();
const revisionAtFinish = String(process.env.DEPLOY_BUILD_SOURCE_HEAD_AT_FINISH || "").trim().toLowerCase();
const statusAtStart = String(process.env.DEPLOY_BUILD_SOURCE_STATUS || "");

const fail = (message, code) => {
  process.stderr.write(`build_release_binaries: ${message}\n`);
  process.exit(code);
};
const run = (argv) => {
  try {
    return childProcess.execFileSync(argv[0], argv.slice(1), {
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    }).trim();
  } catch {
    return "";
  }
};
const sha256 = (file) => {
  try {
    return crypto.createHash("sha256").update(fs.readFileSync(file)).digest("hex");
  } catch {
    return "";
  }
};

const revision = revisionAtStart;
if (!/^[0-9a-f]{40}$/.test(revision)) {
  fail(
    `cannot name the source revision the build started from ('${revisionAtStart}'); a receipt that cannot name its source is not written`,
    3,
  );
}
// Measured at START (see the shell above): this is the tree the bytes came from.
const dirty = statusAtStart.trim();
// Whether the tree still held that revision when the compiler returned. A HEAD
// that cannot be read at the end cannot show that it did, so it counts as
// moved: the conservative reading of "this receipt cannot prove the tree held
// still".
const headAtFinish = /^[0-9a-f]{40}$/.test(revisionAtFinish) ? revisionAtFinish : null;
const sourceMoved = headAtFinish !== revision;
if (sourceMoved && process.env.DEPLOY_BUILD_SOURCE_MOVED !== "1") {
  process.stderr.write(
    `build_release_binaries: HEAD ended at '${revisionAtFinish || "unmeasurable"}' but the build started at ${revision}; recording sourceMovedDuringBuild\n`,
  );
}

// A `file` artifact is one hashed byte sequence. The `frontend` role is a TREE:
// it is measured by scripts/frontend_bundle_digest.mjs — the same implementation
// the deploy's gate uses — so "the bundle this build produced" means the same
// thing on both sides. A build that produced no servable bundle fails here (4)
// instead of writing a receipt for a release with nothing to serve.
function measureTree(entry) {
  const tool = path.isAbsolute(frontendTool) ? frontendTool : path.join(project, frontendTool);
  const result = childProcess.spawnSync(process.execPath, [tool, "--project", project, "--path", entry.path], {
    encoding: "utf8",
  });
  if (result.error || result.status !== 0) {
    const reason = String(result.stderr || result.error || "").trim() || "no reason given";
    fail(
      `the build did not produce a servable '${entry.path}' (role '${entry.role}'): ${reason}`,
      4,
    );
  }
  const printed = String(result.stdout || "").split("\n").filter((line) => line.trim() !== "");
  let bundle;
  try {
    bundle = JSON.parse(printed[printed.length - 1] || "{}");
  } catch (error) {
    fail(`the frontend bundle measurement for '${entry.path}' printed no usable JSON (${error.message})`, 4);
  }
  if (!/^[0-9a-f]{64}$/.test(String(bundle.treeSha256 || ""))) {
    fail(`the frontend bundle measurement for '${entry.path}' returned no digest`, 4);
  }
  return {
    role: entry.role,
    path: entry.path,
    kind: "tree",
    source: String((plan.frontend || {}).source || ""),
    sha256: String(bundle.treeSha256),
    size: Number(bundle.bytes) || 0,
    manifestSha256: String(bundle.manifestSha256),
    files: Number(bundle.files) || 0,
    entries: Number(bundle.entries) || 0,
    entryChunk: String(bundle.entryChunk || ""),
  };
}

function measureFile(entry) {
  const file = path.isAbsolute(entry.path) ? entry.path : path.join(project, entry.path);
  const digest = sha256(file);
  if (!digest) {
    fail(`the build did not produce '${entry.path}' (role '${entry.role}'), so no receipt can describe it`, 4);
  }
  return { role: entry.role, path: entry.path, kind: "file", sha256: digest, size: fs.statSync(file).size };
}

const artifacts = plan.artifacts.map((entry) => (entry.kind === "tree" ? measureTree(entry) : measureFile(entry)));
const frontend = artifacts.find((artifact) => artifact.kind === "tree");
const frontendBlock = frontend
  ? {
      source: frontend.source,
      path: frontend.path,
      manifestPath: String((plan.frontend || {}).manifestPath || ""),
      manifestSha256: frontend.manifestSha256,
      treeSha256: frontend.sha256,
      files: frontend.files,
      entries: frontend.entries,
      entryChunk: frontend.entryChunk,
    }
  : null;

// ── Bind the bytes to the tree, and record the measurement ──────────────────
// The literal and fingerprint checks run against the artifacts that are on disk
// now, for the revision the shell measured BEFORE cargo started — the one tree
// these bytes are supposed to be the compilation of.
const verification = verifier.verifyArtifacts({ project, plan, revision });
const verified = verification.verified === true;

const receipt = {
  schema: "tofu.build-receipt/v1",
  // The tree the bytes were COMPILED FROM: HEAD before the compiler ran, never
  // the HEAD of the moment this receipt was written (see the header).
  sourceRevision: revision,
  sourceRevisionShort: revision.slice(0, 12),
  // Both readings, so a consumer can see that the tree moved instead of having
  // to infer it from `sourceRevision` alone — the inference that failed when a
  // landing renamed the receipt mid-build.
  headAtStart: revision,
  headAtFinish,
  sourceMovedDuringBuild: sourceMoved,
  // Recorded, not gated here: the deploy re-measures the live tree before it
  // publishes, and refuses a receipt that says the tree moved.
  sourceClean: dirty === "",
  sourceStatus: dirty === "" ? [] : dirty.split("\n").map((line) => line.trim()).filter((line) => line !== ""),
  generatedPaths: [...plan.generatedPaths],
  projectRoot: project,
  provider: "cargo",
  command: plan.command,
  commandArgv: [...plan.commandArgv],
  profile: plan.profile,
  targetDir: plan.targetDir,
  locked: plan.locked === true,
  offline: plan.offline === true,
  cargoVersion: run([plan.commandArgv[0], "--version"]),
  rustcVersion: run(["rustc", "--version"]),
  startedAt,
  finishedAt: new Date().toISOString().replace(/\.\d+Z$/, "Z"),
  artifacts,
  ...(frontendBlock ? { frontend: frontendBlock } : {}),
  // `verified` is the answer to the question the rest of this receipt could not
  // ask: are these BYTES the compilation of this tree? It is `true` only when
  // every derived literal is in every binary's bytes and the manager's embedded
  // source fingerprint equals the one this tree hashes to.
  verified,
  verification: {
    ...verification,
    incremental: {
      // An incremental session during THIS build refuses before we get here
      // (exit 6 in the shell); recording the reading keeps the receipt able to
      // show that the check ran at all.
      used: incrementalState[0] === "1",
      sessionsBefore: Number(incrementalState[1]) || 0,
      sessionsAfter: Number(incrementalState[2]) || 0,
      cargoIncrementalEnv: String(process.env.CARGO_INCREMENTAL || ""),
      profileIncremental: false,
    },
  },
};

// Keyed by source revision AND the server digest: two builds of the same commit
// with different bytes (a dirty tree, a different toolchain) get different files
// instead of one silently replacing the other.
const server = artifacts.find((artifact) => artifact.role === "server");
const target = path.join(
  releaseRoot,
  `build-${revision.slice(0, 12)}-${String(server.sha256).slice(0, 12)}.json`,
);
const temporary = `${target}.tmp-${process.pid}`;
let handle;
try {
  handle = fs.openSync(temporary, "w");
  fs.writeFileSync(handle, `${JSON.stringify(receipt, null, 2)}\n`);
  fs.fsyncSync(handle);
  fs.closeSync(handle);
  handle = null;
  fs.renameSync(temporary, target);
  const directory = fs.openSync(releaseRoot, "r");
  try {
    fs.fsyncSync(directory);
  } finally {
    fs.closeSync(directory);
  }
} catch (error) {
  if (handle !== null && handle !== undefined) {
    try {
      fs.closeSync(handle);
    } catch {
      /* the original failure is the one worth reporting */
    }
  }
  try {
    fs.unlinkSync(temporary);
  } catch {
    /* nothing to clean up */
  }
  fail(`cannot write the build receipt '${target}': ${error.message}`, 5);
}

for (const artifact of artifacts) {
  const detail = artifact.kind === "tree"
    ? ` (manifest ${String(artifact.manifestSha256).slice(0, 12)}, ${artifact.files} files, ${artifact.entries} entries, source '${artifact.source}')`
    : "";
  process.stderr.write(
    `[build] artifact ${artifact.role.padEnd(13)} ${artifact.sha256} ${artifact.size} bytes ${artifact.path}${detail}\n`,
  );
}
process.stdout.write(`${target}\n`);
if (!verified) {
  // The receipt is already on disk with `verified: false` — the record of a build
  // that could not prove its bytes — so the operator can read WHY, and the deploy
  // refuses it by name instead of publishing it.
  for (const failure of verification.failures) {
    process.stderr.write(`[build] VERIFICATION FAILED (${failure.reason}) ${failure.role}: ${failure.detail}\n`);
  }
  process.stderr.write(
    `[build] ${verification.failures.length} check(s) failed: the receipt '${target}' records verified=false and the deploy will refuse it\n`,
  );
  process.exit(7);
}
for (const binary of verification.binaries) {
  const literals = binary.literals || [];
  process.stderr.write(
    `[build] verified     ${String(binary.role).padEnd(13)} ${binary.sha256.slice(0, 12)} ${binary.literalStatus}`
    + `${literals.length ? `, ${literals.length}/${literals.length} literal(s) present` : ""}`
    + `${binary.sourceFingerprint && binary.sourceFingerprint.status === "match" ? ", source fingerprint matches this tree" : ""}\n`,
  );
}
NODE
)" || VERIFICATION_RC=$?

# The receipt is written either way: a build whose bytes cannot be bound to its
# tree is worth inspecting, and `verified: false` is the record of that. What it
# is NOT worth is publishing, so the path is printed last and the exit is 7 — the
# deploy's publish gate reads `verified` and refuses by name.
if [ "${VERIFICATION_RC:-0}" -ne 0 ]; then
    [ "$QUIET" -eq 1 ] || say "Build receipt records verified=false: $RECEIPT_PATH"
    printf '%s\n' "$RECEIPT_PATH"
    exit "$VERIFICATION_RC"
fi

[ "$QUIET" -eq 1 ] || say "Build receipt: $RECEIPT_PATH"
say "Publish it with: ./scripts/deploy_local.sh --reuse-build $RECEIPT_PATH"
printf '%s\n' "$RECEIPT_PATH"
