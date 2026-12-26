/** Retention must never keep a chunk whose referenced sibling is gone. */
const assert = require('node:assert/strict');
const path = require('node:path');
const test = require('node:test');
const { pathToFileURL } = require('node:url');

const RETENTION = pathToFileURL(
  path.join(__dirname, '..', 'scripts', 'vite_asset_retention.mjs'),
).href;

test('referencedAssets reads only sibling asset specifiers', async () => {
  const { referencedAssets } = await import(RETENTION);
  const source = `
    import{a}from"./application-CHsh-vhv.js";import("./pdf-z6sF223D.js");
    const theme="url(./fonts-DCADp7Ph.css)";const remote="https://x.test/a.js";
    const parent="../outside.js";const text="see ./not-an-asset.txt";
    new Worker(new URL("highlight-worker-BHbCXioG.js",import.meta.url),{type:"module"});
    new URL("../escape-worker.js",import.meta.url);
    new URL("https://x.test/remote-worker.js",import.meta.url);
  `;
  assert.deepEqual([...referencedAssets(source)].sort(), [
    'application-CHsh-vhv.js',
    'fonts-DCADp7Ph.css',
    'highlight-worker-BHbCXioG.js',
    'pdf-z6sF223D.js',
  ]);
});

test('planDanglingRetainedDeletions drops the whole broken chain', async () => {
  const { planDanglingRetainedDeletions } = await import(RETENTION);
  const references = new Map([
    ['project-CfAJTqVb.js', ['application-DNnrNZTh.js']],
    ['application-DNnrNZTh.js', ['model-DhQ8vIgX.js']],
    ['complete-old.js', ['still-here.js']],
  ]);
  const dropped = planDanglingRetainedDeletions({
    keep: [
      'main-Dri4HcmH.js',
      'project-CfAJTqVb.js',
      'application-DNnrNZTh.js',
      'complete-old.js',
      'still-here.js',
    ],
    pinned: ['main-Dri4HcmH.js'],
    references,
  });
  assert.deepEqual(dropped, [
    'application-DNnrNZTh.js',
    'project-CfAJTqVb.js',
  ]);
});

test('planDanglingRetainedDeletions never drops the pinned graph', async () => {
  const { planDanglingRetainedDeletions } = await import(RETENTION);
  const dropped = planDanglingRetainedDeletions({
    keep: ['main-Current.js', 'chunk-Current.js'],
    pinned: ['main-Current.js', 'chunk-Current.js'],
    references: new Map([['main-Current.js', ['missing-but-external.js']]]),
  });
  assert.deepEqual(dropped, []);
});

test('planRetentionDeletions keeps the newest files inside the budget', async () => {
  const { planRetentionDeletions } = await import(RETENTION);
  const now = 1_000_000_000;
  const policy = { maxAgeMs: 10_000, maxRetainedBytes: 10 };
  const deletions = planRetentionDeletions([
    { name: 'new.js', size: 4, mtimeMs: now - 1_000 },
    { name: 'old.js', size: 4, mtimeMs: now - 20_000 },
    { name: 'too-big.js', size: 9, mtimeMs: now - 1_000 },
  ], now, policy);
  assert.deepEqual(deletions.sort(), ['old.js', 'too-big.js']);
});
