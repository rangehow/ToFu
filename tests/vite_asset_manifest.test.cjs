/** Generated Vite manifests carry one repository-relative module-id form. */
const assert = require('node:assert/strict');
const test = require('node:test');

test('portableViteManifest normalizes every checkout-local node_modules id', async () => {
  const { portableViteManifest } = await import('../scripts/vite_asset_manifest.mjs');
  const manifest = {
    'frontend/src/main.ts': {
      isEntry: true,
      file: 'assets/main-hash.js',
      imports: ['../../../node_modules/pkg/a.js'],
    },
    '../../../node_modules/pkg/a.js': {
      file: 'assets/a-hash.js',
      src: '../../../node_modules/pkg/a.js',
      imports: ['../../../node_modules/pkg/b.js'],
    },
    '../../../../../../node_modules/pkg/b.js': {
      file: 'assets/b-hash.js',
      src: '../../../../../../node_modules/pkg/b.js',
    },
  };

  const portable = portableViteManifest(manifest);

  assert.deepEqual(Object.keys(portable).sort(), [
    'frontend/src/main.ts',
    'node_modules/pkg/a.js',
    'node_modules/pkg/b.js',
  ]);
  assert.equal(portable['node_modules/pkg/a.js'].src, 'node_modules/pkg/a.js');
  assert.deepEqual(portable['node_modules/pkg/a.js'].imports, ['node_modules/pkg/b.js']);
  assert.deepEqual(portable['frontend/src/main.ts'].imports, ['node_modules/pkg/a.js']);
});

test('portableViteManifest keeps asset and source ids untouched', async () => {
  const { portableViteManifest } = await import('../scripts/vite_asset_manifest.mjs');
  const manifest = {
    'frontend/src/features/world.ts': {
      file: 'assets/world-hash.js',
      src: 'frontend/src/features/world.ts',
      css: ['assets/fonts-hash.css'],
      assets: ['assets/owner-hash.webp'],
    },
    node_modules: {},
  };

  assert.deepEqual(portableViteManifest(manifest), manifest);
});
