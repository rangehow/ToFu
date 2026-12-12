// Is the receipt's `history` provably append-only?
//
// 2026-12-12: the audit could show the original `failed` entry
//   deploy aborted: Supervisor /restart failed with HTTP 200 (curl exit 23)
// was still in the live receipt and byte-identical to the `previousFailure`
// snapshot `reverify` had embedded — but NOT that it had been preserved. No
// pre-reverify copy existed anywhere on disk (`find data -name '*receipt*'`
// found only swarm logs), so any writer could have rewritten it and the receipt
// would still have read `verified`: "immutable-by-diff: not provable".
//
// Every entry now carries `prevSha256`, the SHA-256 of the previous entry's
// canonical serialization, and the first entry carries null. This file drives
// the REAL script's verbs to write a receipt that has the live one's shape (the
// abort at index 4, one entry written after it), then changes one byte of the
// `failed` detail and requires `verify-chain` to name the entry that no longer
// matches — with no external copy of the receipt anywhere.
//
// The canonical form is re-implemented here on purpose: a third implementation
// that recomputes every hash from the entry bytes instead of trusting the
// script's own. If the two ever disagree, the chain is not a proof of anything.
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
const FAILED_INDEX = 4;
const AFTER_INDEX = 5;

const sha256 = (text) => crypto.createHash('sha256').update(text).digest('hex');

// The contract, restated independently of the script: object keys sorted by
// UTF-8 byte order, no insignificant whitespace, strings escaped as
// JSON.stringify escapes them, integers only, null/true/false as written.
function canonical(value) {
  if (value === null || value === true || value === false) return JSON.stringify(value);
  if (typeof value === 'number') {
    assert.ok(Number.isSafeInteger(value), `not a canonical number: ${value}`);
    return String(value);
  }
  if (typeof value === 'string') return JSON.stringify(value);
  if (Array.isArray(value)) return `[${value.map(canonical).join(',')}]`;
  const keys = Object.keys(value).sort((left, right) => Buffer.compare(
    Buffer.from(left, 'utf8'),
    Buffer.from(right, 'utf8'),
  ));
  return `{${keys.map((key) => `${JSON.stringify(key)}:${canonical(value[key])}`).join(',')}}`;
}

const entryHash = (entry) => sha256(canonical(entry));

function writeExecutable(file, body) {
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, body, { mode: 0o755 });
}

// A published slot plus the receipt of a deploy that aborted AFTER the slot went
// live, and one more entry written after the abort. The receipt is written by
// the real script's `begin`/`stage`/`manager`/`fail` verbs, so its shape is the
// shipped one; `reverify` uses the same `transition` writer, and the receipt the
// audit asked about is this receipt with its post-abort entry naming the
// `failed` entry before it.
function fixture() {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'tofu-chain-'));
  const releaseRoot = path.join(root, 'data', 'releases');
  const serverText = '#!/bin/sh\n# published tofu-server\nexit 0\n';
  const managerText = '#!/bin/sh\n# published tofu-manager\nexit 0\n';
  const serverSha = sha256(serverText);
  const managerSha = sha256(managerText);
  const slot = path.join(releaseRoot, serverSha);
  fs.mkdirSync(slot, { recursive: true });
  writeExecutable(path.join(slot, 'tofu-server'), serverText);
  fs.writeFileSync(path.join(slot, 'manifest.json'), `${JSON.stringify({
    schema: 'tofu.release-manifest/v1',
    sha256: serverSha,
    sourceRevision: REVISION,
    managerSha256: managerSha,
  }, null, 2)}\n`);
  fs.symlinkSync(slot, path.join(releaseRoot, 'current'));
  const managerDir = path.join(releaseRoot, 'manager', managerSha);
  writeExecutable(path.join(managerDir, 'tofu-manager'), managerText);
  fs.symlinkSync(managerDir, path.join(releaseRoot, 'manager-current'));

  const fx = { root, releaseRoot, slot, serverSha, managerSha };
  const steps = [
    ['begin', '--release-dir', slot, '--revision', REVISION,
      '--server-sha', serverSha, '--manager-sha', managerSha],
    ['stage', '--release-dir', slot, '--state', 'published', '--detail', `current -> ${slot}`],
    ['manager', '--release-dir', slot, '--published-sha', managerSha,
      '--running-sha', managerSha, '--running-pid', '4242',
      '--activation', 'active', '--evidence', 'health-self-report'],
    ['stage', '--release-dir', slot, '--state', 'restarting',
      '--detail', 'deploy_local.sh is restarting the managed worker'],
    ['fail', '--release-dir', slot, '--state', 'failed', '--detail', ABORT_DETAIL],
    // The entry a later writer appends is what turns the `failed` entry into
    // evidence: it names that entry's hash, so the abort detail can only change
    // by breaking this link.
    ['stage', '--release-dir', slot, '--state', 'started',
      '--detail', 'operator: another deploy attempt started after the abort'],
  ];
  for (const step of steps) {
    const result = cli(fx, step);
    assert.equal(result.status, 0, `receipt ${step[0]} failed: ${result.stdout}${result.stderr}`);
  }
  return fx;
}

function cli(fx, args) {
  return spawnSync('bash', [SCRIPT, ...args], {
    encoding: 'utf8',
    env: { ...process.env, STUB_LOG: path.join(fx.root, 'stub.log') },
  });
}

function receiptPath(fx) {
  return path.join(fx.slot, 'deploy-receipt.json');
}

function receipt(fx) {
  return JSON.parse(fs.readFileSync(receiptPath(fx), 'utf8'));
}

function receiptBytes(fx) {
  return fs.readFileSync(receiptPath(fx), 'utf8');
}

function verifyChain(fx, extra = []) {
  return spawnSync('bash', [SCRIPT, 'verify-chain', '--release-dir', fx.slot, ...extra], {
    encoding: 'utf8',
  });
}

function cleanup(fx) {
  if (process.env.TOFU_KEEP_TEST_FIXTURES) {
    process.stderr.write(`kept fixture: ${fx.root}\n`);
    return;
  }
  fs.rmSync(fx.root, { recursive: true, force: true });
}

test('every entry the writer appends is linked to the one before it', () => {
  const fx = fixture();
  try {
    const document = receipt(fx);
    const history = document.history;
    assert.equal(history.length, FAILED_INDEX + 2, 'this receipt must have the live one\'s shape');
    assert.equal(history[FAILED_INDEX].state, 'failed');
    assert.equal(history[FAILED_INDEX].detail, ABORT_DETAIL);
    // The first entry links to nothing, and no hash is invented for it.
    assert.equal(history[0].prevSha256, null);
    for (let index = 1; index < history.length; index += 1) {
      assert.match(history[index].prevSha256, /^[0-9a-f]{64}$/, `entry ${index} must carry a link`);
      // Recomputed here from the stored bytes, not read back from the script:
      // the link is only evidence if both sides hash the same content.
      assert.equal(
        history[index].prevSha256,
        entryHash(history[index - 1]),
        `entry ${index} must name the canonical hash of entry ${index - 1}`,
      );
    }
    const result = verifyChain(fx);
    assert.equal(result.status, 0, result.stderr);
    assert.equal(result.stdout.trim(), `chain: ok (${history.length} entries)`);
  } finally {
    cleanup(fx);
  }
});

test('one changed byte in the failed detail is detectable and names the entry', () => {
  const fx = fixture();
  try {
    const before = receipt(fx);
    const bytesBefore = receiptBytes(fx);
    const recordedLink = before.history[AFTER_INDEX].prevSha256;
    assert.equal(recordedLink, entryHash(before.history[FAILED_INDEX]));
    assert.equal(verifyChain(fx).status, 0);

    // Exactly one byte: (curl exit 23) -> (curl exit 24). The document stays
    // valid JSON, well formed, schema-correct and otherwise identical, which is
    // what a quiet rewrite looks like.
    const tamperedBytes = bytesBefore.replace('(curl exit 23)', '(curl exit 24)');
    assert.notEqual(tamperedBytes, bytesBefore);
    assert.equal(
      Buffer.byteLength(tamperedBytes) - Buffer.byteLength(bytesBefore),
      0,
      'the rewrite must not change the file length',
    );
    fs.writeFileSync(receiptPath(fx), tamperedBytes);

    const tampered = receipt(fx);
    const expected = entryHash(tampered.history[FAILED_INDEX]);
    assert.notEqual(expected, recordedLink);

    const result = verifyChain(fx);
    assert.equal(result.status, 5, `expected exit 5, got ${result.status}: ${result.stdout}`);
    assert.equal(
      result.stdout.trim(),
      `chain: BROKEN at index ${AFTER_INDEX} `
      + `(expected prevSha256 ${expected}, found ${recordedLink})`,
    );
    // Named, not vague: the reader says which entry no longer matches and both
    // hashes involved, so the change can be located without a copy.
    const json = verifyChain(fx, ['--json']);
    assert.equal(json.status, 5);
    const verdict = JSON.parse(json.stdout);
    assert.equal(verdict.status, 'broken');
    assert.equal(verdict.index, AFTER_INDEX);
    assert.equal(verdict.expected, expected);
    assert.equal(verdict.found, recordedLink);

    // `verify-chain` is a reader: it neither repairs the receipt nor rewrites
    // the tampered entry back to a matching hash.
    assert.equal(receiptBytes(fx), tamperedBytes);
    assert.equal(receipt(fx).history[FAILED_INDEX].detail,
      'deploy aborted: Supervisor /restart failed with HTTP 200 (curl exit 24)');

    // The manager's projection of the same file says the same thing, so a
    // broken trail is visible in `/status`, not only to whoever runs the verb.
    const shown = spawnSync('bash', [SCRIPT, 'show', '--release-dir', fx.slot, '--json'], {
      encoding: 'utf8',
    });
    const projection = JSON.parse(shown.stdout);
    assert.equal(projection.historyChain.status, 'broken');
    assert.equal(projection.historyChain.index, AFTER_INDEX);
  } finally {
    cleanup(fx);
  }
});

test('a receipt written before the chain existed reports an unanchored prefix', () => {
  const fx = fixture();
  try {
    const chained = receipt(fx);
    // The live receipt's actual shape: fields with no links at all. Nothing is
    // back-filled with hashes nobody measured and the file is left alone.
    const legacy = JSON.parse(JSON.stringify(chained));
    for (const entry of legacy.history) delete entry.prevSha256;
    const legacyBytes = `${JSON.stringify(legacy, null, 2)}\n`;
    fs.writeFileSync(receiptPath(fx), legacyBytes);

    const result = verifyChain(fx);
    // Neither `ok` (a proof nobody has) nor `broken` (tampering nobody saw).
    assert.equal(result.status, 0, result.stderr);
    assert.match(result.stdout, /^chain: unanchored-prefix \(6\)/);
    assert.equal(receiptBytes(fx), legacyBytes, 'verify-chain must not write the receipt');

    const json = JSON.parse(verifyChain(fx, ['--json']).stdout);
    assert.equal(json.status, 'unanchored-prefix');
    assert.equal(json.entries, 6);
    assert.equal(json.unanchored, 6);

    // The retained window after the oldest entry was dropped by the history
    // limit: the first entry still carries a link, it just names an entry that
    // is no longer in the document. An unanchored prefix of one — the retained
    // entries link — and not a break, because those bytes are gone, not
    // contradicted.
    const truncated = JSON.parse(JSON.stringify(chained));
    truncated.history.shift();
    fs.writeFileSync(receiptPath(fx), `${JSON.stringify(truncated, null, 2)}\n`);
    const partial = verifyChain(fx);
    assert.equal(partial.status, 0, partial.stderr);
    assert.match(partial.stdout, /^chain: unanchored-prefix \(1\) — the 4 entries from index 1 link/);
  } finally {
    cleanup(fx);
  }
});

test('an entry that has no shared canonical form is refused, not hashed', () => {
  const fx = fixture();
  try {
    // A float is the one value the two writers render differently (`1.0` in
    // Rust, `1` in JavaScript). It is hashed by neither of them: the reader says
    // it cannot check the link that covers such an entry...
    const document = receipt(fx);
    document.history[FAILED_INDEX].httpStatus = 200.5;
    const tamperedBytes = `${JSON.stringify(document, null, 2)}\n`;
    fs.writeFileSync(receiptPath(fx), tamperedBytes);
    const chain = verifyChain(fx);
    assert.equal(chain.status, 5);
    assert.match(chain.stdout, /expected prevSha256 <unhashable>/);

    // ...and the writer refuses to append on top of it instead of writing a link
    // that would mean different bytes to the Rust reader.
    const unhashableTail = receipt(fx);
    unhashableTail.history.push({ state: 'started', at: '2026-12-12T22:00:00+0800', detail: 'x', httpStatus: 200.5 });
    const refusedBytes = `${JSON.stringify(unhashableTail, null, 2)}\n`;
    fs.writeFileSync(receiptPath(fx), refusedBytes);
    const result = cli(fx, [
      'stage', '--release-dir', fx.slot, '--state', 'started', '--detail', 'next entry',
    ]);
    assert.equal(result.status, 1);
    assert.match(result.stderr, /refusing to append to this history:/);
    assert.equal(receiptBytes(fx), refusedBytes, 'a refused append must write nothing');
  } finally {
    cleanup(fx);
  }
});

test('verify-chain on a slot with no receipt fails instead of claiming a chain', () => {
  const fx = fixture();
  try {
    fs.rmSync(receiptPath(fx));
    const result = verifyChain(fx);
    assert.equal(result.status, 1);
    assert.match(result.stderr, /no readable receipt to verify/);
    assert.equal(fs.existsSync(receiptPath(fx)), false, 'a missing receipt stays missing');
  } finally {
    cleanup(fx);
  }
});
