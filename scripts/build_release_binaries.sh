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
#  The receipt records the source revision (`git rev-parse HEAD` AT BUILD TIME),
#  the cargo command line that actually ran, the `--locked` bit, the toolchain
#  versions, and the path + sha256 + size of every artifact the deploy publishes.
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

STARTED_AT="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
if [ "$RUN_BUILD" -eq 1 ]; then
    say "Building in $PROJECT: ${BUILD_ARGV[*]}"
    ( cd "$PROJECT" && "${BUILD_ARGV[@]}" )
else
    say "--no-build: hashing the artifacts already in $PROJECT/target/release/"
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

const revision = run(["git", "-C", project, "rev-parse", "HEAD"]);
if (!/^[0-9a-f]{40}$/.test(revision)) {
  fail(
    `cannot measure the source revision ('git rev-parse HEAD' in ${project} returned '${revision}'); a receipt that cannot name its source is not written`,
    3,
  );
}
const dirty = run([
  "git",
  "-C",
  project,
  "status",
  "--porcelain",
  "--untracked-files=no",
  "--",
  ".",
  ...plan.generatedPaths.map((value) => `:(exclude)${value}`),
]);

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
  sourceRevision: revision,
  sourceRevisionShort: revision.slice(0, 12),
  // Recorded, not gated here: the deploy re-measures this before publishing.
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
