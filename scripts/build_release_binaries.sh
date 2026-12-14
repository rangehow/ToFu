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
#  Exit codes: 0 receipt written; 2 usage/build-plan problem; 3 the source
#  revision cannot be measured (no receipt is written without it); 4 an artifact
#  the build was supposed to produce is missing (including a frontend bundle that
#  is absent or does not describe a servable bundle); 5 the receipt could not be
#  written.
#
#  Output: the receipt path is the LAST line on stdout, so a caller can capture
#  it with `receipt="$(scripts/build_release_binaries.sh | tail -1)"`.
#
set -euo pipefail

# Never let inherited GIT_* repository overrides hijack `git -C "$PROJECT"`.
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR \
    GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES \
    GIT_PREFIX GIT_SUPER_PREFIX

PROJECT="$(cd "$(dirname "$0")/.." && pwd -P)"
RELEASE_ROOT=""
RUN_BUILD=1
QUIET=0

while [ "$#" -gt 0 ]; do
    case "$1" in
        --project)
            [ "$#" -ge 2 ] || { echo "--project needs a directory" >&2; exit 2; }
            PROJECT="$2"; shift 2 ;;
        --release-root)
            [ "$#" -ge 2 ] || { echo "--release-root needs a directory" >&2; exit 2; }
            RELEASE_ROOT="$2"; shift 2 ;;
        --no-build) RUN_BUILD=0; shift ;;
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

say() { printf '[build %s] %s\n' "$(date +%H:%M:%S)" "$*"; }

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

mkdir -p -- "$RELEASE_ROOT" || { echo "build_release_binaries: cannot create $RELEASE_ROOT" >&2; exit 5; }

# One program decides everything the receipt claims, because every claim is a
# measurement: the revision from git, the toolchain from the binaries that ran,
# the digests from the files the build just wrote. Nothing here is asserted.
RECEIPT_PATH="$(
    DEPLOY_BUILD_PLAN="$PLAN" \
    DEPLOY_BUILD_PROJECT="$PROJECT" \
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
NODE
)" || exit $?

[ "$QUIET" -eq 1 ] || say "Build receipt: $RECEIPT_PATH"
say "Publish it with: ./scripts/deploy_local.sh --reuse-build $RECEIPT_PATH"
printf '%s\n' "$RECEIPT_PATH"
