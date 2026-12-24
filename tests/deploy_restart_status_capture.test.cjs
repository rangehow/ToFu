/* Run: node --test tests/deploy_restart_status_capture.test.cjs */
'use strict';

// The deploy must read the supervisor's HTTP answer without corrupting it.
//
// The 2026-12-12 live failure: the supervisor answered `200` to `POST /restart`
// (and had already replaced the worker onto the published digest) and *then* the
// connection died with the response body half written, so curl exited non-zero
// after it had already printed the status. The deploy captured the status with
// `... -w '%{http_code}' || echo 000` — a fallback that does not default
// anything but CONCATENATES onto a parsed status (`200` + `000` = `200000`) — so
// every comparison against 200/202 failed and a successful restart was recorded
// as `failed`.
//
// The capture no longer lives in `scripts/deploy_local.sh`: the restart request
// and the classification of its answer moved into `scripts/supervisor_restart.sh`
// (`post_restart`, `status_answered`), which captures the status and curl's exit
// code SEPARATELY, discards the response body, and treats a parsed `200`/`202` as
// authoritative. `scripts/deploy_local.sh` runs that gate inside its named
// `restart` phase. `packages/tofu-manager/tests/deploy_restart_gate.rs` pins the
// gate's own accept/refuse matrix; the two cases below pin the seam the live
// failure actually crossed — a truncated answer must still end with a `verified`
// receipt — plus the source invariant that keeps the concatenating capture from
// being reintroduced at ANY call site in `scripts/`.
//
// Everything runs offline against stubs on a scratch PATH: no live supervisor, no
// cargo/npm, nothing published for real, ports 1/2, throwaway directories.
//
// Green:
//   node --test tests/deploy_restart_status_capture.test.cjs
// (also picked up by `npm run check:node-tests`)
//
// Red against the defect: point the same file at a copy of `scripts/` in which
// the concatenating capture is restored — move the fallback INSIDE the command
// substitution of `post_restart`, i.e. `post_restart` ends
// `--data-binary "$payload" || echo 000)"` instead of `--data-binary "$payload")"
// || POST_RC=$?`. `DEPLOY_SCRIPTS_DIR` is the same override style
// `tests/deploy_local_abort_receipt.test.sh` uses for `deploy_local.sh`:
//   red="$(mktemp -d)"; cp -r scripts "$red/scripts"; "${EDITOR:-vi}" "$red/scripts/supervisor_restart.sh"
//   DEPLOY_SCRIPTS_DIR="$red/scripts" node --test tests/deploy_restart_status_capture.test.cjs
// That run is 2 fail / 2 pass: the end-to-end case and the source invariant go
// red, while the fail-closed cases stay green because they never depended on the
// fix.

const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');
const { spawnSync } = require('node:child_process');

const repoRoot = path.resolve(__dirname, '..');
const repoScripts = process.env.DEPLOY_SCRIPTS_DIR
  ? path.resolve(process.env.DEPLOY_SCRIPTS_DIR)
  : path.join(repoRoot, 'scripts');

// `deploy_local.sh` and `release_server.sh` already require GNU coreutils
// (`readlink -f`, `sha256sum`) on the host; skip elsewhere instead of failing
// for an unrelated reason.
const SKIP_REASON =
  process.platform !== 'linux'
    ? 'the deploy scripts require GNU coreutils (readlink -f, sha256sum)'
    : false;

// ── stub HTTP transport ─────────────────────────────────────────────────────
// Every request the deploy flow makes is answered here. `POST /restart` records
// that the restart happened and answers `200` only AFTER the worker is on the
// new digest, then tears the response body down exactly as the live supervisor
// did (`STUB_RESTART_MODE=truncated`, curl exit 7 with `200` already printed).
const STUB_CURL = `#!/usr/bin/env bash
set -uo pipefail

printf '%s\\n' "$*" >> "\${STUB_CURL_LOG:-/dev/null}"

out_file=""
want_status=0
url=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        -o) out_file="\${2:-}"; shift 2 ;;
        -w) want_status=1; shift 2 ;;
        -m|-H|-X|--data-binary) shift 2 ;;
        -*) shift ;;
        *) url="$1"; shift ;;
    esac
done

# Real curl streams the body into -o, prints -w last, and then exits.
emit() {
    local body="$1" status="$2" rc="$3"
    if [ -n "$out_file" ]; then
        printf '%s' "$body" > "$out_file"
    else
        printf '%s' "$body"
    fi
    if [ "$want_status" = 1 ] && [ -n "$status" ]; then printf '%s' "$status"; fi
    exit "$rc"
}

# The worker serves the published digest only once the restart was performed.
health_digest() {
    if [ -e "$STUB_STATE/restarted" ]; then
        sha256sum "$STUB_PROJECT/target/release/tofu-server" | awk '{print $1}'
    else
        printf '0000000000000000000000000000000000000000000000000000000000000000'
    fi
}

case "$url" in
    */restart)
        : > "$STUB_STATE/restarted"
        case "\${STUB_RESTART_MODE:-truncated}" in
            truncated)
                # The supervisor answered, then the socket went away mid-body.
                emit '{"ok":true,"observed":true,"triggerQuie' "200" 7 ;;
            no-status)
                # The request never produced an answer at all.
                emit '' '' 7 ;;
            concatenated)
                # What the old capture produced: the fallback printed alongside
                # the parsed status, in the same output.
                emit '' '200000' 0 ;;
            *)
                emit '' '' 1 ;;
        esac
        ;;
    */reload) emit '{"ok":true,"accepted":true}' "202" 0 ;;
    */status*) emit '{"ok":true}' "200" 0 ;;
    */api/health)
        printf '{"ok":true,"pid":4242,"bootId":"stubboot","codeFingerprint":{"digest":"%s"}}\\n' "$(health_digest)"
        exit 0
        ;;
    */api/ready) emit '{"ok":true,"ready":true,"checks":{}}' "200" 0 ;;
    */static/vite/manifest.json)
        # The deployed bundle, byte for byte (no command substitution: a trailing
        # newline is part of the digest), so the frontend-serve gate sees exactly
        # the manifest the deploy measured.
        live="$STUB_PROJECT/static/vite/manifest.json"
        if [ -f "$live" ]; then
            if [ -n "$out_file" ]; then cat "$live" > "$out_file"; else cat "$live"; fi
            if [ "$want_status" = 1 ]; then printf '200'; fi
            exit 0
        fi
        emit '{"code":"not_found"}' "404" 0
        ;;
    */api/v4/auth/mode) emit '{"ok":true,"mode":"local"}' "200" 0 ;;
    *) emit '{"ok":true}' "200" 0 ;;
esac
`;

// Stand-in for the `cargo build` the deploy runs before publishing: the deploy
// only needs the binaries to exist and to hash.
const STUB_CARGO = `#!/usr/bin/env bash
set -euo pipefail
mkdir -p target/release
for name in tofu-server tofu-engine tofu-sql-authority tofu-manager; do
    printf '#!/bin/sh\\n# %s built by the test stub\\n' "$name" > "target/release/$name"
    chmod 0755 "target/release/$name"
done
`;

// Publishes the slot, flips `current`, and writes the receipt with the REAL
// `deploy_receipt.sh`, so the receipt shape under test is the shipped one.
const STUB_RELEASE_SERVER = `#!/usr/bin/env bash
set -euo pipefail
PROJECT="$(cd "$(dirname "$0")/.." && pwd -P)"
SERVER_BIN="$1"; shift
MANAGER_BIN=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        --engine|--sql-authority) shift 2 ;;
        --manager) MANAGER_BIN="$2"; shift 2 ;;
        *) shift ;;
    esac
done
SHA="$(sha256sum "$SERVER_BIN" | awk '{print $1}')"
REV="$(git -C "$PROJECT" rev-parse HEAD 2>/dev/null || printf 'stub-revision')"
SLOT="$PROJECT/data/releases/$SHA"
mkdir -p "$SLOT"
cp "$SERVER_BIN" "$SLOT/tofu-server"
printf '{"sha256":"%s","sourceRevision":"%s"}\\n' "$SHA" "$REV" > "$SLOT/manifest.json"
ln -sfn "$SLOT" "$PROJECT/data/releases/current"
if [ -n "$MANAGER_BIN" ]; then
    mkdir -p "$PROJECT/data/releases/manager-current"
    cp "$MANAGER_BIN" "$PROJECT/data/releases/manager-current/tofu-manager"
    "$PROJECT/scripts/deploy_receipt.sh" begin --release-dir "$SLOT" \\
        --revision "$REV" --server-sha "$SHA" \\
        --manager-sha "$(sha256sum "$MANAGER_BIN" | awk '{print $1}')" >/dev/null
else
    "$PROJECT/scripts/deploy_receipt.sh" begin --release-dir "$SLOT" \\
        --revision "$REV" --server-sha "$SHA" >/dev/null
fi
`;

// A prover verdict that measures the published image with a trusted evidence
// name, so `confirm` has something to accept. The activation proof is not what
// this file pins.
const STUB_MANAGER_ACTIVATION = `#!/usr/bin/env bash
set -euo pipefail
PROJECT="$(cd "$(dirname "$0")/.." && pwd -P)"
published="$PROJECT/data/releases/manager-current/tofu-manager"
sha="$(sha256sum "$published" | awk '{print $1}')"
printf '{"active":true,"evidence":"proc-exe","publishedSha256":"%s","runningSha256":"%s","runningPid":4242,"runningExe":"%s","detail":"stub prover measured /proc/self/exe"}\\n' \\
    "$sha" "$sha" "$published"
`;

const STUB_SMOKE_SERVER = `#!/usr/bin/env bash
set -euo pipefail
if ! WORK="$(mktemp -d "\${TMPDIR:-/tmp}/tofu-smoke.XXXXXX" 2>/dev/null)"; then
    echo "smoke gate: TMPDIR=\${TMPDIR:-/tmp} is unusable: mktemp -d failed" >&2
    exit 78
fi
trap 'rm -rf "$WORK"' EXIT
echo "smoke gate passed (stub, scratch under \${TMPDIR:-/tmp})"
`;

// Scripts copied from the repository as-is, so the code under test is the
// shipped code: the deploy flow, the receipt writer, the build attestor, and the restart gate.
const SHIPPED_SCRIPTS = [
  'deploy_local.sh',
  'deploy_receipt.sh',
  'supervisor_restart.sh',
  'frontend_bundle_digest.mjs',
  'build_release_binaries.sh',
  'release_build_verify.cjs',
];

// Scripts replaced by stubs, each standing in for the piece this file is not
// about (publish, activation proof, smoke gate).
const STUBBED_SCRIPTS = {
  'release_server.sh': STUB_RELEASE_SERVER,
  'manager_activation.sh': STUB_MANAGER_ACTIVATION,
  'smoke_server.sh': STUB_SMOKE_SERVER,
};

function writeExecutable(file, body) {
  fs.writeFileSync(file, body);
  fs.chmodSync(file, 0o755);
}

function makeFixture() {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'tofu-deploy-restart-'));
  const project = path.join(root, 'project');
  const scripts = path.join(project, 'scripts');
  const bin = path.join(root, 'bin');
  const state = path.join(root, 'state');
  const tmp = path.join(root, 'tmp');
  for (const dir of [scripts, bin, state, tmp]) fs.mkdirSync(dir, { recursive: true });
  for (const name of SHIPPED_SCRIPTS) {
    const from = path.join(repoScripts, name);
    assert.ok(fs.existsSync(from), `${from} must exist: it is the code under test`);
    fs.copyFileSync(from, path.join(scripts, name));
    fs.chmodSync(path.join(scripts, name), 0o755);
  }
  for (const [name, body] of Object.entries(STUBBED_SCRIPTS)) {
    writeExecutable(path.join(scripts, name), body);
  }
  writeExecutable(path.join(bin, 'curl'), STUB_CURL);
  writeExecutable(path.join(bin, 'cargo'), STUB_CARGO);
  // An in-deploy compile now binds its bytes to the checkout's git HEAD via
  // `build_release_binaries.sh --no-build`; initialize a minimal clean repo.
  fs.writeFileSync(path.join(project, 'labeled.txt'), 'restart status capture fixture\n');
  const cleanGitEnv = { ...process.env };
  for (const key of ['GIT_DIR', 'GIT_WORK_TREE', 'GIT_INDEX_FILE', 'GIT_COMMON_DIR', 'GIT_OBJECT_DIRECTORY', 'GIT_ALTERNATE_OBJECT_DIRECTORIES', 'GIT_PREFIX', 'GIT_SUPER_PREFIX']) {
    delete cleanGitEnv[key];
  }
  const git = (args) => {
    const res = spawnSync('git', ['-C', project, ...args], { env: cleanGitEnv, encoding: 'utf8' });
    assert.equal(res.status, 0, `git ${args.join(' ')} failed: ${res.stderr}`);
  };
  git(['init', '-q']);
  git(['add', '-A']);
  git(['-c', 'user.email=test@example.invalid', '-c', 'user.name=TofuTest', '-c', 'commit.gpgsign=false', 'commit', '-q', '-m', 'fixture base']);
  installFrontendBundle(project);
  return { root, project, scripts, bin, state, tmp, curlLog: path.join(root, 'curl.log') };
}

// The frontend bundle `static/vite`, in the shape `npm run build:frontend` leaves
// behind: the deploy asserts it exists even under `--skip-frontend` and then
// proves the live server serves this manifest. `static/vite` is gitignored build
// output, which is why a throwaway project has to write it explicitly.
function installFrontendBundle(project) {
  const vite = path.join(project, 'static', 'vite');
  fs.mkdirSync(path.join(vite, 'assets'), { recursive: true });
  fs.writeFileSync(
    path.join(vite, 'assets', 'main-fixture.js'),
    `/* entry chunk */\nconst pad = "${"x".repeat(4096)}";\nexport default pad;\n`,
  );
  fs.writeFileSync(path.join(vite, 'assets', 'main-fixture.css'), 'body{margin:0}\n');
  fs.writeFileSync(
    path.join(vite, 'manifest.json'),
    `${JSON.stringify({
      'frontend/src/main.ts': { file: 'assets/main-fixture.js', isEntry: true, css: ['assets/main-fixture.css'] },
    }, null, 2)}\n`,
  );
}

// Run the real deploy script against the stub PATH. Ports are 1/2 so nothing the
// gate resolves can reach a live Tofu, and the project is a throwaway copy.
function runDeploy(fixture, extraEnv = {}) {
  return spawnSync('bash', [path.join(fixture.scripts, 'deploy_local.sh'), '--skip-frontend'], {
    cwd: fixture.root,
    encoding: 'utf8',
    timeout: 120000,
    env: {
      ...process.env,
      PATH: `${fixture.bin}:${process.env.PATH}`,
      TMPDIR: fixture.tmp,
      PORT: '1',
      TOFU_SUPERVISOR_PORT: '2',
      STUB_PROJECT: fixture.project,
      STUB_STATE: fixture.state,
      STUB_CURL_LOG: fixture.curlLog,
      ...extraEnv,
    },
  });
}

function readReceipt(fixture) {
  const slot = fs.realpathSync(path.join(fixture.project, 'data/releases/current'));
  return JSON.parse(fs.readFileSync(path.join(slot, 'deploy-receipt.json'), 'utf8'));
}

function historyStates(receipt) {
  return (receipt.history || []).map((entry) => String(entry && entry.state));
}

// A passing case leaves nothing behind; a failing one keeps its fixture so the
// transcript and the receipt on disk can be read.
function discard(fixture) {
  fs.rmSync(fixture.root, { recursive: true, force: true });
}

test('a restart answer parsed before the transport died still verifies the deploy', (t) => {
  if (SKIP_REASON) return t.skip(SKIP_REASON);
  const fixture = makeFixture();
  const run = runDeploy(fixture);
  const transcript = `${run.stdout}\n${run.stderr}`;

  // The restart path must actually have run: the gate is what posts this.
  const requests = fs.readFileSync(fixture.curlLog, 'utf8');
  assert.match(requests, /\/restart/, `the deploy must have asked for a restart:\n${transcript}`);

  // The defect itself: a parsed status and its fallback joined into one value.
  assert.doesNotMatch(transcript, /200000/, 'a parsed status is never concatenated with a fallback');
  assert.equal(
    run.status,
    0,
    `deploy must succeed on HTTP 200 even when curl then exits 7:\n${transcript}`,
  );
  // The gate reports the parsed answer and names the transport exit as what it
  // is: a warning after the answer, not a refusal.
  assert.match(
    run.stdout,
    /supervisor (?:accepted the restart \(HTTP 200\)|answered HTTP 200)/,
    'the parsed answer is reported as the supervisor answering 200',
  );
  assert.doesNotMatch(
    transcript,
    /Supervisor \/restart was not accepted/,
    'a restart the supervisor answered must not be reported as not accepted',
  );

  const receipt = readReceipt(fixture);
  assert.equal(receipt.state, 'verified', 'the receipt advances past restarting to verified');
  const states = historyStates(receipt);
  assert.ok(states.includes('restarting'), `history records the restart phase: ${states.join(' -> ')}`);
  assert.ok(
    states.indexOf('verified') > states.indexOf('restarting'),
    `verified follows restarting: ${states.join(' -> ')}`,
  );
  assert.ok(
    !states.includes('failed'),
    `a restart the supervisor answered is never recorded as failed: ${states.join(' -> ')}`,
  );
  assert.equal(receipt.smoke.ran, true, 'the smoke gate ran before verification');
  assert.equal(receipt.smoke.ok, true, 'the smoke gate passed before verification');
  discard(fixture);
});

test('a restart request that produced no status still fails the deploy', (t) => {
  if (SKIP_REASON) return t.skip(SKIP_REASON);
  const fixture = makeFixture();
  const run = runDeploy(fixture, { STUB_RESTART_MODE: 'no-status' });
  const transcript = `${run.stdout}\n${run.stderr}`;

  assert.equal(run.status, 1, `an unanswered restart is still a failure:\n${transcript}`);
  assert.match(transcript, /returned no HTTP status/, 'the abort names the missing answer');
  assert.match(transcript, /Supervisor \/restart was not accepted/, 'the deploy names the refused phase');

  const receipt = readReceipt(fixture);
  // `failed` would read as "nothing shipped, retry it". This deploy PUBLISHED and
  // then asked for a restart whose answer never arrived, so the bytes it published
  // may well be serving: the honest state is `unverified`, and the retry rule that
  // follows from it (`reverify-only`) is never a second publish + restart.
  assert.equal(receipt.state, 'unverified', 'the receipt records the unmeasured restart, not `failed`');
  assert.equal(receipt.retry?.policy, 'reverify-only', 'a retry re-derives the verdict instead of re-deploying');
  const states = historyStates(receipt);
  assert.ok(!states.includes('verified'), `an unconfirmed restart never verifies: ${states.join(' -> ')}`);
  discard(fixture);
});

test('a concatenated status is refused rather than matched against 200', (t) => {
  if (SKIP_REASON) return t.skip(SKIP_REASON);
  // Exactly the old capture's output, delivered as the gate's input: `200000`
  // must never satisfy a 200/202 comparison.
  const fixture = makeFixture();
  const run = runDeploy(fixture, { STUB_RESTART_MODE: 'concatenated' });
  const transcript = `${run.stdout}\n${run.stderr}`;

  assert.equal(run.status, 1, `200000 is not an answer:\n${transcript}`);
  assert.match(transcript, /returned no HTTP status/, 'the corrupted capture is treated as no answer');
  // Not `failed`: the deploy published and asked for a restart, so a retry driver
  // must not read this as "nothing shipped, publish it again".
  const receipt = readReceipt(fixture);
  assert.equal(receipt.state, 'unverified', 'the receipt records the unmeasured restart, not `failed`');
  assert.equal(receipt.retry?.policy, 'reverify-only', 'a retry re-derives the verdict instead of re-deploying');
  discard(fixture);
});

test('no script concatenates an echo fallback into a -w http_code capture', () => {
  const files = fs
    .readdirSync(repoScripts)
    .filter((name) => name.endsWith('.sh'))
    .map((name) => path.join(repoScripts, name));
  assert.ok(files.length > 0, `${repoScripts} owns the scripts under test`);

  const offences = [];
  let captures = 0;
  for (const file of files) {
    // Comments document the bug; only executable text can corrupt a capture.
    const text = fs
      .readFileSync(file, 'utf8')
      .split('\n')
      .map((line) => (/^\s*#/.test(line) ? '' : line))
      .join('\n');
    // Every command substitution body, so a fallback written on the next line
    // after the `-w` capture is still inside the same window.
    let index = 0;
    while ((index = text.indexOf('"$(', index)) !== -1) {
      const close = text.indexOf(')"', index + 3);
      if (close === -1) break;
      const body = text.slice(index, close + 2);
      index = close + 2;
      if (!body.includes('%{http_code}')) continue;
      captures += 1;
      if (/\|\|\s*echo\b/.test(body)) {
        offences.push(`${path.relative(repoRoot, file)}:${text.slice(0, close).split('\n').length}`);
      }
    }
  }
  assert.ok(captures > 0, 'the guard found the status captures it is meant to check');
  assert.deepEqual(
    offences,
    [],
    'a status capture must keep the parsed status and the fallback separate; `|| echo 000` inside it turns 200 into 200000',
  );
});
