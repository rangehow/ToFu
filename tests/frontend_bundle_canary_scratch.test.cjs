/** The bundle canary must survive a host that denies its preferred tmpfs. */
const { test } = require('node:test');
const assert = require('node:assert/strict');
const { tmpdir } = require('node:os');
const { join } = require('node:path');

const MODULE = join(__dirname, '..', 'scripts', 'frontend_bundle_canary.mjs');

function denied(code) {
  const error = new Error(`mkdtemp refused with ${code}`);
  error.code = code;
  return error;
}

test('scratch roots keep a rw tmpfs first and always end with the OS temp dir', async () => {
  const { canaryScratchRoots, canaryScratchRoot } = await import(MODULE);
  const roots = canaryScratchRoots();

  assert.equal(roots.at(-1), tmpdir());
  assert.equal(new Set(roots).size, roots.length);
  assert.equal(canaryScratchRoot(), roots[0]);
});

test('a refused preferred root falls through to the next writable one', async () => {
  const { canaryScratchProfile } = await import(MODULE);
  const tried = [];
  const profile = await canaryScratchProfile({
    roots: ['/run/user/1000', '/dev/shm', '/scratch'],
    makeTemp: async (candidate) => {
      tried.push(candidate);
      if (!candidate.startsWith('/scratch/')) throw denied('EACCES');
      return candidate;
    },
  });

  assert.equal(profile, '/scratch/tofu-canary-');
  assert.deepEqual(tried, [
    '/run/user/1000/tofu-canary-',
    '/dev/shm/tofu-canary-',
    '/scratch/tofu-canary-',
  ]);
});

test('an unrelated mkdtemp failure is not retried against other roots', async () => {
  const { canaryScratchProfile } = await import(MODULE);
  const tried = [];

  await assert.rejects(() => canaryScratchProfile({
    roots: ['/a', '/b'],
    makeTemp: async (candidate) => {
      tried.push(candidate);
      throw denied('ENOSPC');
    },
  }), /ENOSPC/);
  assert.deepEqual(tried, ['/a/tofu-canary-']);
});

test('every refused root is named instead of failing as a bare EACCES', async () => {
  const { canaryScratchProfile } = await import(MODULE);

  await assert.rejects(() => canaryScratchProfile({
    roots: ['/run/user/1000', '/dev/shm'],
    makeTemp: async () => { throw denied('EACCES'); },
  }), /no writable scratch directory for the Chromium profile: \/run\/user\/1000 \(EACCES\), \/dev\/shm \(EACCES\)/);
});

test('awaitBoot waits past ready until both catalog requests are observed while progress renews the watchdog', async (t) => {
  const { awaitBoot } = await import(MODULE);
  assert.equal(typeof awaitBoot, 'function');
  t.mock.timers.enable({ apis: ['setTimeout'] });

  const progress = { count: 1 };
  const pageErrors = [];
  const fatalConsole = [];
  const ready = { value: true };
  const observed = { conversations: false, folders: false };
  let signal = null;
  let settled = false;

  const wait = awaitBoot(progress, pageErrors, fatalConsole, ready, observed, (fn) => { signal = fn; }, 40)
    .then(() => { settled = true; });

  await Promise.resolve();
  assert.equal(settled, false);
  assert.equal(typeof signal, 'function');

  // Keep renewing the 40ms watchdog across 75ms of virtual time without settling early.
  for (let i = 0; i < 3; i += 1) {
    t.mock.timers.tick(25);
    progress.count += 1;
    signal();
    await Promise.resolve();
    assert.equal(settled, false);
  }

  // Observing only folders is not enough.
  observed.folders = true;
  progress.count += 1;
  signal();
  await Promise.resolve();
  assert.equal(settled, false);

  // Observing conversations completes the gate.
  observed.conversations = true;
  signal();
  await wait;
  assert.equal(settled, true);
  assert.equal(signal, null);
});

test('awaitBoot resolves on watchdog expiry when ready is already true so caller reports missing catalog', async () => {
  const { awaitBoot } = await import(MODULE);

  const progress = { count: 1 };
  const ready = { value: true };
  const observed = { conversations: false, folders: true };
  let signal = null;

  await assert.doesNotReject(() => awaitBoot(
    progress, [], [], ready, observed, (fn) => { signal = fn; }, 10,
  ));
  assert.equal(signal, null);
  assert.equal(observed.conversations, false);
});

test('awaitBoot rejects on watchdog expiry when ready is still false', async () => {
  const { awaitBoot } = await import(MODULE);

  await assert.rejects(() => awaitBoot(
    { count: 0 }, [], [], { value: false },
    { conversations: false, folders: false }, () => {}, 10,
  ), /frontend bundle canary made no progress for 0\.01s; page errors=\[\], console errors=\[\]/);
});

test('awaitBoot resolves immediately when a page or fatal console error arrives', async () => {
  const { awaitBoot } = await import(MODULE);

  const pageErrors = [];
  let signal = null;
  const wait = awaitBoot(
    { count: 0 }, pageErrors, [], { value: false },
    { conversations: false, folders: false }, (fn) => { signal = fn; }, 10,
  );
  pageErrors.push('boom');
  signal();
  await wait;
  assert.equal(signal, null);
});
