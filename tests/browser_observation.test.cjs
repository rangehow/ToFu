'use strict';

const assert = require('node:assert/strict');
const {execFileSync} = require('node:child_process');
const path = require('node:path');
const test = require('node:test');

function probe(mode) {
  return JSON.parse(execFileSync(process.execPath, [
    path.join(__dirname, '_browser_extension_contract_probe.js'), mode,
    path.join(__dirname, '../browser_extension/background.js'),
  ], {encoding: 'utf8'}));
}

test('auth-source probe only returns requested names or domain presence', () => {
  const result = probe('cookiePresence');
  assert.equal(result.advertised, true);
  assert.deepEqual(result.queries, [{domain: 'fixture.invalid'}, {domain: 'fixture.invalid'}]);
  assert.deepEqual(result.named, [{domain: 'fixture.invalid', name: 'sid'}]);
  assert.deepEqual(result.unnamed, [
    {domain: 'fixture.invalid', name: null},
    {domain: 'www.fixture.invalid', name: null},
  ]);
});

test('one read injection returns extracted HTML and rendered content from the pinned frame', () => {
  const result = probe('frameAuthority');
  assert.equal(result.read.result.url, 'https://child.test/article');
  assert.deepEqual(result.authorizedTargets[0], {tabId: 7, documentIds: ['document-child']});
  assert.equal(result.readInjections, 1);
  assert.match(result.read.result.html, /Document contents/);
  assert.equal(result.read.result.contentSnapshot.text, 'Document contents');
  assert.deepEqual(result.read.result.contentSnapshot.records, [{
    title: 'Document contents', url: 'https://child.test/detail/17', snippet: 'Document contents',
  }]);
  assert.equal(result.read.result.network, undefined);
  assert.equal(result.duringRead.result.contentSnapshot.text, 'Document contents');
});

test('compact snapshots retain actionable references and omit live field values', () => {
  const {compact, full, limited, detailed, injections, tabReads, mismatchedOrigin} = probe('pageObservation');
  assert.equal(injections, 4);
  assert.equal(mismatchedOrigin, 'Cannot verify snapshot document identity');
  assert.equal(tabReads, 4);
  assert.equal(compact.value.format, 'compact');
  assert.equal(compact.value.scope, 'viewport');
  assert.equal(compact.page.url, 'https://example.test/rendered');
  assert.equal(compact.page.title, 'Rendered page');
  assert.equal(compact.value.documentIdentity.documentId, 'document-1');
  assert.match(compact.value.text, /\[heading\] "Project"/);
  assert.match(compact.value.text, /\[textbox\] "Account"/);
  assert.match(compact.value.text, /\[button\] "Save"/);
  assert.doesNotMatch(compact.value.text, /Offscreen|Hidden|PRIVATE_/);
  assert.match(full.value.text, /Offscreen/);
  assert.equal(limited.value.truncated, true);
  const save = detailed.value.elements.find(element => element.text === 'Save');
  assert.ok(save.ref);
  assert.ok(compact.value.text.includes(save.ref + ' [button]'));
  assert.doesNotMatch(JSON.stringify(detailed), /PRIVATE_/);
});
