// A deploy that aborted on its own bookkeeping AFTER the release really started
// serving used to leave a receipt that could never become honest: `confirm`
// refuses a receipt that already ended `failed` (correct — an abort is not a
// confirmation), and nothing else could record the smoke gate that was later
// run by hand against the live server. The only route back was another full
// deploy, i.e. another restart of a release that was already serving.
//
// `deploy_receipt.sh reverify` re-derives the verdict from live facts instead:
// it measures the published server digest against `/api/health`, the published
// engine digest against the manager's `execution-service.json`, the published
// manager against the prover, and it re-runs the smoke gate — writing
// `verified` only when every gate passes NOW, keeping the `failed` history
// entry, and writing nothing at all when a gate fails. These tests drive the
// real script against a stub server (stub `curl` on a scratch PATH), a stub
// prover and a stub smoke gate, so every verdict in them was measured.
const { test } = require('node:test');
const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');

const SCRIPT = path.join(__dirname, '..', 'scripts', 'deploy_receipt.sh');
const REVISION = 'a358ce01f';
const ABORT_DETAIL = 'deploy aborted: Supervisor /restart failed with HTTP 200 (curl exit 23)';

const sha256 = (text) => crypto.createHash('sha256').update(text).digest('hex');

function writeExecutable(file, body) {
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, body, { mode: 0o755 });
}

function baseEnv(extra = {}) {
  // Never inherit a port or supervisor address: the test names its own stub.
  const env = { ...process.env, ...extra };
  delete env.TOFU_SUPERVISOR_PORT;
  delete env.PORT;
  delete env.STUB_HEALTH_DIGEST;
  delete env.STUB_HEALTH_STATUS;
  delete env.STUB_CURL_RC;
  delete env.STUB_MANAGER_REASON;
  delete env.STUB_MANAGER_EVIDENCE;
  delete env.STUB_MANAGER_RUNNING_SHA;
  delete env.STUB_SMOKE_RC;
  delete env.DEPLOY_RECEIPT_PROC_ROOT;
  return { ...env, ...extra };
}

// One published slot, a published manager, a manager that started an engine,
// and the three gate stubs. The receipt itself is written by the real script's
// `begin`/`stage`/`manager`/`fail` verbs, so its shape is the shipped one.
function fixture() {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'tofu-reverify-'));
  const project = path.join(root, 'project');
  const releaseRoot = path.join(project, 'data', 'releases');
  const scripts = path.join(project, 'scripts');
  const bin = path.join(root, 'bin');
  const procRoot = path.join(root, 'proc');
  const log = path.join(root, 'stub.log');
  const enginePid = 4242;
  const engineStartTicks = 987654;
  fs.mkdirSync(releaseRoot, { recursive: true });
  fs.mkdirSync(bin, { recursive: true });
  fs.mkdirSync(path.join(procRoot, String(enginePid)), { recursive: true });
  // Field 22 of /proc/<pid>/stat (index 19 after ') ') carries process start time in clock ticks.
  fs.writeFileSync(
    path.join(procRoot, String(enginePid), 'stat'),
    `${enginePid} (tofu-engine) S ${'0 '.repeat(18)}${engineStartTicks} 0\n`,
  );
  fs.writeFileSync(log, '');

  const serverText = '#!/bin/sh\n# published tofu-server\nexit 0\n';
  const engineText = '#!/bin/sh\n# published tofu-engine\nexit 0\n';
  const managerText = '#!/bin/sh\n# published tofu-manager\nexit 0\n';
  const serverSha = sha256(serverText);
  const engineSha = sha256(engineText);
  const managerSha = sha256(managerText);

  const slot = path.join(releaseRoot, serverSha);
  fs.mkdirSync(slot, { recursive: true });
  writeExecutable(path.join(slot, 'tofu-server'), serverText);
  writeExecutable(path.join(slot, 'tofu-engine'), engineText);
  fs.writeFileSync(path.join(slot, 'manifest.json'), `${JSON.stringify({
    schema: 'tofu.release-manifest/v1',
    sha256: serverSha,
    sourceRevision: REVISION,
    engineSha256: engineSha,
    managerSha256: managerSha,
  }, null, 2)}\n`);
  fs.symlinkSync(slot, path.join(releaseRoot, 'current'));

  const managerDir = path.join(releaseRoot, 'manager', managerSha);
  fs.mkdirSync(managerDir, { recursive: true });
  writeExecutable(path.join(managerDir, 'tofu-manager'), managerText);
  fs.symlinkSync(managerDir, path.join(releaseRoot, 'manager-current'));

  fs.mkdirSync(path.join(project, 'data'), { recursive: true });
  const executionService = path.join(project, 'data', 'execution-service.json');
  fs.writeFileSync(executionService, `${JSON.stringify({
    format: 'tofu.execution-service/v1',
    state: 'ready',
    pid: enginePid,
    processStartTime: engineStartTicks,
    executableSha256: engineSha,
    executableMeasuredBy: 'proc-self-exe',
    plan: { format: 'tofu.execution-plan/v1', binary: 'tofu-engine', binarySha256: engineSha },
  }, null, 2)}\n`);

  // `curl -sS -m 10 -o BODY -w '%{http_code}' URL`: the body goes to the -o
  // target and the status capture to stdout, exactly like the real transport.
  writeExecutable(path.join(bin, 'curl'), `#!/usr/bin/env bash
set -u
invocation="$*"
body=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        -o) body="\${2:-}"; shift 2 ;;
        -m|-w) shift 2 ;;
        *) shift ;;
    esac
done
printf 'curl %s\\n' "$invocation" >> "\${STUB_LOG:-/dev/null}"
if [ -n "$body" ]; then
    printf '{"codeFingerprint":{"digest":"%s"},"engine":{"digest":"x"}}' "\${STUB_HEALTH_DIGEST:-}" > "$body" || exit 23
fi
printf '%s' "\${STUB_HEALTH_STATUS:-200}"
exit "\${STUB_CURL_RC:-0}"
`);

  writeExecutable(path.join(scripts, 'smoke_server.sh'), `#!/usr/bin/env bash
set -u
printf 'smoke %s\\n' "\${1:-}" >> "\${STUB_LOG:-/dev/null}"
if [ "\${STUB_SMOKE_RC:-0}" -ne 0 ]; then
    echo "smoke gate failed for \${1:-}" >&2
    exit "\${STUB_SMOKE_RC}"
fi
echo "smoke stub passed for \${1:-}"
`);

  // Mirrors `manager_activation.sh measure --published PATH --json`: it hashes
  // the published binary itself, so the test cannot pass on a stale digest.
  writeExecutable(path.join(scripts, 'manager_activation.sh'), `#!/usr/bin/env bash
set -u
printf 'prover %s\\n' "$*" >> "\${STUB_LOG:-/dev/null}"
verb="\${1:-}"
published=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        --published) published="\${2:-}"; shift 2 ;;
        *) shift ;;
    esac
done
if [ "$verb" != "measure" ] || [ -z "$published" ]; then
    echo "stub prover: expected measure --published PATH" >&2
    exit 2
fi
published_sha="$(sha256sum "$published" | cut -d' ' -f1)"
reason="\${STUB_MANAGER_REASON:-active}"
running="\${STUB_MANAGER_RUNNING_SHA:-$published_sha}"
evidence="\${STUB_MANAGER_EVIDENCE:-health-self-report}"
active=false
[ "$reason" = "active" ] && active=true
printf '{"reason":"%s","active":%s,"evidence":"%s","publishedSha256":"%s","runningSha256":"%s","runningPid":4242,"runningExe":"%s","detail":"stub prover measured %s"}\\n' \\
    "$reason" "$active" "$evidence" "$published_sha" "$running" "$published" "$reason"
[ "$active" = "true" ] || exit 3
`);

  const fx = {
    root, project, releaseRoot, scripts, bin, procRoot, log, slot, serverSha, engineSha, managerSha,
    executionService, enginePid, engineStartTicks,
  };
  buildAbortedReceipt(fx);
  return fx;
}

// The real 2026-12-12 receipt: published, manager activated, restart
// requested, then aborted on the curl exit status that had already returned
// 200 — smoke never ran, so the receipt can never be `confirm`ed.
function buildAbortedReceipt(fx) {
  const steps = [
    ['begin', '--release-dir', fx.slot, '--revision', REVISION,
      '--server-sha', fx.serverSha, '--manager-sha', fx.managerSha],
    ['stage', '--release-dir', fx.slot, '--state', 'published',
      '--detail', `current -> ${fx.slot}`],
    ['manager', '--release-dir', fx.slot, '--published-sha', fx.managerSha,
      '--running-sha', fx.managerSha, '--running-pid', '4242',
      '--activation', 'active', '--evidence', 'health-self-report'],
    ['stage', '--release-dir', fx.slot, '--state', 'restarting',
      '--detail', 'deploy_local.sh is restarting the managed worker'],
    ['fail', '--release-dir', fx.slot, '--state', 'failed', '--detail', ABORT_DETAIL],
  ];
  for (const step of steps) {
    const result = cli(fx, step);
    assert.equal(result.status, 0, `receipt ${step[0]} failed: ${result.stdout}${result.stderr}`);
  }
  return receipt(fx);
}

function cli(fx, args, env = {}) {
  return spawnSync('bash', [SCRIPT, ...args], {
    encoding: 'utf8',
    env: baseEnv({ STUB_LOG: fx.log, ...env }),
  });
}

function reverify(fx, args = [], env = {}) {
  return spawnSync('bash', [
    SCRIPT, 'reverify',
    '--project', fx.project,
    '--release-root', fx.releaseRoot,
    '--release-dir', fx.slot,
    '--server', 'http://127.0.0.1:9',
    '--supervisor', 'http://127.0.0.1:8',
    '--prover', path.join(fx.scripts, 'manager_activation.sh'),
    '--smoke-script', path.join(fx.scripts, 'smoke_server.sh'),
    '--execution-service', fx.executionService,
    ...args,
  ], {
    encoding: 'utf8',
    env: baseEnv({
      STUB_LOG: fx.log,
      STUB_HEALTH_DIGEST: fx.serverSha,
      DEPLOY_RECEIPT_PROC_ROOT: fx.procRoot,
      PATH: `${fx.bin}:${process.env.PATH}`,
      ...env,
    }),
  });
}

function receipt(fx) {
  return JSON.parse(fs.readFileSync(path.join(fx.slot, 'deploy-receipt.json'), 'utf8'));
}

function receiptBytes(fx) {
  return fs.readFileSync(path.join(fx.slot, 'deploy-receipt.json'), 'utf8');
}

function stubLog(fx) {
  return fs.readFileSync(fx.log, 'utf8');
}

function show(fx) {
  return spawnSync('bash', [SCRIPT, 'show', '--release-dir', fx.slot, '--json'], {
    encoding: 'utf8',
    env: baseEnv(),
  });
}

function cleanup(fx) {
  fs.rmSync(fx.root, { recursive: true, force: true });
}

// A: the intended repair. Every gate is re-measured against the stub server and
// the stub prover, the receipt ends `verified`, and the abort stays on record.
test('reverify turns an aborted-but-serving receipt into a measured verified receipt', () => {
  const fx = fixture();
  try {
    const before = receipt(fx);
    assert.equal(before.state, 'failed');
    assert.equal(before.smoke.ran, false);
    const failedEntry = before.history.find((entry) => entry.state === 'failed');
    assert.ok(failedEntry, 'the aborted receipt records a failed history entry');

    const result = reverify(fx);
    assert.equal(result.status, 0, result.stdout + result.stderr);

    const after = receipt(fx);
    assert.equal(after.state, 'verified');
    assert.equal(after.reverified, true);
    assert.equal(after.smoke.ran, true);
    assert.equal(after.smoke.ok, true);
    assert.equal(after.smoke.at.length > 0, true);
    assert.equal(after.liveDigest, fx.serverSha);

    // Each measured digest is recorded in the document and in the new entry.
    assert.equal(after.reverify.measured.serverSha256, fx.serverSha);
    assert.equal(after.reverify.measured.healthDigest, fx.serverSha);
    assert.equal(after.reverify.measured.engineSha256, fx.engineSha);
    assert.equal(after.reverify.measured.engineExecutingSha256, fx.engineSha);
    assert.equal(after.reverify.measured.managerPublishedSha256, fx.managerSha);
    assert.equal(after.reverify.measured.managerExecutingSha256, fx.managerSha);
    assert.equal(after.reverify.measured.sourceRevision, REVISION);

    // The abort is never rewritten: same timestamp, same detail, still present.
    const preserved = after.history.find((entry) => entry.state === 'failed');
    assert.deepEqual(preserved, failedEntry);

    // The new entry names the earlier failure and the gates it had not proven.
    const last = after.history[after.history.length - 1];
    assert.equal(last.state, 'verified');
    assert.equal(last.reverified, true);
    assert.deepEqual(last.measured, after.reverify.measured);
    assert.equal(last.previousFailure.state, 'failed');
    assert.equal(last.previousFailure.detail, ABORT_DETAIL);
    assert.equal(last.previousFailure.phase, 'restarting');
    assert.deepEqual(last.previousFailure.unproven, ['server-identity', 'smoke']);

    // Every gate really ran: the smoke script and the prover were invoked.
    const log = stubLog(fx);
    assert.match(log, /prover measure .*--published .*tofu-manager/);
    assert.match(log, /prover measure .*--supervisor http:\/\/127\.0\.0\.1:8/);
    assert.match(log, /smoke http:\/\/127\.0\.0\.1:9/);
    assert.match(log, /curl .*\/api\/health/);
  } finally {
    cleanup(fx);
  }
});

// B: the readers agree with the writer, and the summary says where it came from.
test('a reverified receipt reads as verified from the shell reader', () => {
  const fx = fixture();
  try {
    assert.equal(reverify(fx).status, 0);
    const shown = show(fx);
    assert.equal(shown.status, 0, shown.stdout + shown.stderr);
    const verdict = JSON.parse(shown.stdout);
    assert.equal(verdict.trust, 'verified');
    assert.equal(verdict.state, 'verified');
    assert.equal(verdict.reverified, true);
    assert.match(verdict.summary, /VERIFIED/);
    assert.match(verdict.summary, /reverified .* by re-running every gate/);
    assert.match(verdict.summary, /the original receipt had ended 'failed'/);
    assert.match(verdict.summary, new RegExp(`manager ${fx.managerSha.slice(0, 12)} recorded executing as pid ${fx.enginePid}`));
  } finally {
    cleanup(fx);
  }
});

// C: nothing already refused starts accepting. `confirm` still refuses a
// terminal receipt, and a receipt with no smoke evidence still reads unverified.
test('confirm still refuses a terminal receipt and an unproven receipt still reads unverified', () => {
  const fx = fixture();
  try {
    const bytesBefore = receiptBytes(fx);
    const confirmed = cli(fx, ['confirm', '--release-dir', fx.slot, '--live-digest', fx.serverSha]);
    assert.equal(confirmed.status, 4, confirmed.stdout + confirmed.stderr);
    assert.match(confirmed.stderr, /refusing to confirm a receipt that already ended as 'failed'/);
    assert.equal(receiptBytes(fx), bytesBefore, 'a refused confirm writes nothing');

    // The durable smoke bar: a slot parked at `restarting` (smoke never ran) is
    // unverified, and only a measured re-derivation may lift it.
    const parked = fixture();
    try {
      const steps = [
        ['begin', '--release-dir', parked.slot, '--revision', REVISION, '--server-sha', parked.serverSha],
        ['stage', '--release-dir', parked.slot, '--state', 'published'],
        ['stage', '--release-dir', parked.slot, '--state', 'restarting'],
      ];
      for (const step of steps) {
        assert.equal(cli(parked, step).status, 0);
      }
      const unverified = show(parked);
      assert.equal(unverified.status, 3, unverified.stdout + unverified.stderr);
      assert.equal(JSON.parse(unverified.stdout).reason, 'state-restarting');
      assert.equal(JSON.parse(unverified.stdout).state, 'restarting');

      // A receipt that claims `verified` with no smoke evidence is refused by
      // the reader itself, so `reverify` re-running the gate is the only path
      // that may record smoke — `confirm` cannot assert it into a terminal
      // receipt.
      const document = receipt(parked);
      fs.writeFileSync(path.join(parked.slot, 'deploy-receipt.json'), `${JSON.stringify({
        ...document,
        state: 'verified',
        finishedAt: document.updatedAt,
        smoke: { ran: false, ok: false, at: '', detail: '' },
      }, null, 2)}\n`);
      const claimed = show(parked);
      assert.equal(claimed.status, 3, claimed.stdout + claimed.stderr);
      assert.equal(JSON.parse(claimed.stdout).reason, 'smoke-not-run');
    } finally {
      cleanup(parked);
    }
  } finally {
    cleanup(fx);
  }
});

// D1: the live server is not serving the published bytes.
test('reverify refuses a live digest that is not the published server', () => {
  const fx = fixture();
  try {
    const bytesBefore = receiptBytes(fx);
    const result = reverify(fx, [], { STUB_HEALTH_DIGEST: sha256('some other build') });
    assert.equal(result.status, 6, result.stdout + result.stderr);
    assert.match(result.stderr, /reverify refused at gate 'server-identity'/);
    assert.match(result.stderr, /nothing was written/);
    assert.equal(receiptBytes(fx), bytesBefore);
    assert.equal(receipt(fx).state, 'failed');
    assert.equal(receipt(fx).reverified, undefined);
    // The smoke gate is not even reached: no smoke is claimed for a build that
    // is not the one serving.
    assert.doesNotMatch(stubLog(fx), /smoke http/);
  } finally {
    cleanup(fx);
  }
});

// D2: the manager started an engine that is not the published engine, or the
// engine record carries only a plan digest without a live self-measurement.
test('reverify refuses a stale executing engine', () => {
  const fx = fixture();
  try {
    const bytesBefore = receiptBytes(fx);
    const staleSha = sha256('the previously published engine');
    fs.writeFileSync(fx.executionService, `${JSON.stringify({
      format: 'tofu.execution-service/v1',
      state: 'ready',
      pid: fx.enginePid,
      processStartTime: fx.engineStartTicks,
      executableSha256: staleSha,
      executableMeasuredBy: 'proc-self-exe',
      plan: { binarySha256: fx.engineSha },
    }, null, 2)}\n`);
    const result = reverify(fx);
    assert.equal(result.status, 6, result.stdout + result.stderr);
    assert.match(result.stderr, /reverify refused at gate 'engine-identity'/);
    assert.match(result.stderr, /plan document claims the published digest/);
    assert.equal(receiptBytes(fx), bytesBefore);
    assert.equal(receipt(fx).state, 'failed');

    // A plan-only digest with no executableSha256 self-measurement is also refused.
    fs.writeFileSync(fx.executionService, `${JSON.stringify({
      format: 'tofu.execution-service/v1',
      state: 'ready',
      pid: fx.enginePid,
      processStartTime: fx.engineStartTicks,
      plan: { binarySha256: fx.engineSha },
    }, null, 2)}\n`);
    const unmeasured = reverify(fx);
    assert.equal(unmeasured.status, 6, unmeasured.stdout + unmeasured.stderr);
    assert.match(unmeasured.stderr, /reverify refused at gate 'engine-identity'/);
    assert.match(unmeasured.stderr, /has no executableSha256/);
    assert.equal(receiptBytes(fx), bytesBefore);
    assert.equal(receipt(fx).state, 'failed');
  } finally {
    cleanup(fx);
  }
});

// D3: the published manager is not the executing manager.
test('reverify refuses a published manager that is not executing', () => {
  const fx = fixture();
  try {
    const bytesBefore = receiptBytes(fx);
    const result = reverify(fx, [], {
      STUB_MANAGER_REASON: 'stale',
      STUB_MANAGER_RUNNING_SHA: sha256('the previously published manager'),
    });
    assert.equal(result.status, 6, result.stdout + result.stderr);
    assert.match(result.stderr, /reverify refused at gate 'manager-identity'/);
    assert.equal(receiptBytes(fx), bytesBefore);
    assert.equal(receipt(fx).state, 'failed');

    // Defence in depth: `active` read from argv is not proof. A /reload re-exec
    // keeps argv[0] on the old slot, so this is refused even though the prover
    // says active.
    const byArgv = reverify(fx, [], { STUB_MANAGER_EVIDENCE: 'argv-launch-path' });
    assert.equal(byArgv.status, 6, byArgv.stdout + byArgv.stderr);
    assert.match(byArgv.stderr, /reverify refused at gate 'manager-identity'/);
    assert.match(byArgv.stderr, /argv-launch-path only/);
    assert.equal(receiptBytes(fx), bytesBefore);
  } finally {
    cleanup(fx);
  }
});

// D4: the published slot was built from another revision. Smoke evidence is
// bound to a build, so this is refused before anything is measured.
test('reverify refuses when the published slot revision differs from the receipt', () => {
  const fx = fixture();
  try {
    const bytesBefore = receiptBytes(fx);
    const manifest = JSON.parse(fs.readFileSync(path.join(fx.slot, 'manifest.json'), 'utf8'));
    fs.writeFileSync(path.join(fx.slot, 'manifest.json'),
      `${JSON.stringify({ ...manifest, sourceRevision: 'ffffffffff' }, null, 2)}\n`);
    const result = reverify(fx);
    assert.equal(result.status, 6, result.stdout + result.stderr);
    assert.match(result.stderr, /reverify refused at gate 'source-revision'/);
    assert.match(result.stderr, /ffffffffff/);
    assert.equal(receiptBytes(fx), bytesBefore);
    assert.equal(receipt(fx).state, 'failed');
    // No measurement was taken against the wrong build.
    assert.equal(stubLog(fx), '');
  } finally {
    cleanup(fx);
  }
});

// E: a receipt for a slot that is no longer `current` is refused: today's smoke
// must not be attached to a release the deployment has moved on from.
test('reverify refuses evidence for a slot that is not the published one', () => {
  const fx = fixture();
  try {
    const otherServer = '#!/bin/sh\n# newer server\nexit 0\n';
    const otherSha = sha256(otherServer);
    const other = path.join(fx.releaseRoot, otherSha);
    fs.mkdirSync(other, { recursive: true });
    writeExecutable(path.join(other, 'tofu-server'), otherServer);
    fs.writeFileSync(path.join(other, 'manifest.json'),
      `${JSON.stringify({ sha256: otherSha, sourceRevision: 'feedface' }, null, 2)}\n`);
    fs.unlinkSync(path.join(fx.releaseRoot, 'current'));
    fs.symlinkSync(other, path.join(fx.releaseRoot, 'current'));

    const bytesBefore = receiptBytes(fx);
    const result = reverify(fx);
    assert.equal(result.status, 6, result.stdout + result.stderr);
    assert.match(result.stderr, /reverify refused at gate 'release-slot'/);
    assert.equal(receiptBytes(fx), bytesBefore);
  } finally {
    cleanup(fx);
  }
});

// The smoke gate itself must still be able to fail the re-derivation.
test('reverify refuses when the smoke gate fails now', () => {
  const fx = fixture();
  try {
    const bytesBefore = receiptBytes(fx);
    const result = reverify(fx, [], { STUB_SMOKE_RC: '1' });
    assert.equal(result.status, 6, result.stdout + result.stderr);
    assert.match(result.stderr, /reverify refused at gate 'smoke'/);
    assert.match(result.stderr, /smoke gate failed for http:\/\/127\.0\.0\.1:9/);
    assert.equal(receiptBytes(fx), bytesBefore);
    assert.equal(receipt(fx).state, 'failed');
  } finally {
    cleanup(fx);
  }
});
