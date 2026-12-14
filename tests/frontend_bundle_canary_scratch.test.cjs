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
