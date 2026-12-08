/* A lazy retained runtime aliases shared composer state with `const`.
 * Filtering must mutate that resident array in place; rebinding the alias
 * throws "Assignment to constant variable" on every image send. */
const assert = require('node:assert/strict');
const fs = require('node:fs');
const ts = require('typescript');
const { test } = require('node:test');

const uploadSource = 'frontend/src/runtime/sections/upload.js';

function functionSource(path, name) {
  const text = fs.readFileSync(path, 'utf8');
  const ast = ts.createSourceFile(path, text, ts.ScriptTarget.Latest, true, ts.ScriptKind.JS);
  let found = '';
  function visit(node) {
    if (ts.isFunctionDeclaration(node) && node.name?.text === name) {
      found = node.getText(ast);
    }
    ts.forEachChild(node, visit);
  }
  visit(ast);
  assert.ok(found, `${name} not found in ${path}`);
  return found;
}

test('image filtering mutates the shared composer array in place', async () => {
  const source = functionSource(uploadSource, '_waitForImageProcessing');
  const shared = [{ base64: 'ready-image' }, { _status: 'failed' }];
  const warnings = [];
  const context = new Function(
    'sharedState',
    't',
    'showToast',
    'debugLog',
    'renderImagePreviews',
    `const pendingImages = sharedState;\n${source}\nreturn _waitForImageProcessing();`,
  );
  await context(
    shared,
    key => key,
    message => warnings.push(message),
    () => {},
    () => {},
  );
  assert.deepEqual(shared, [{ base64: 'ready-image' }]);
  assert.deepEqual(warnings, ['upload.imageSkipped']);
});
