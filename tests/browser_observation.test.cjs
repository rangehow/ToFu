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

test('snapshot, ref resolution, and SoM overlay never write data-tofu-ref to the page DOM and auto-clean SoM on screenshot', () => {
  const result = probe('overhaul:zeroDomPollution');
  assert.deepEqual(result.setAttrCalls, []);
  assert.ok(result.submitRef);
  assert.ok(result.plainRef);
  assert.equal(result.resolvedById.selector, '#submit-order');
  assert.match(result.resolvedByPath.selector, /button:nth-of-type\(2\)/);
  assert.equal(result.somCount, 2);
  assert.equal(result.somRootAppended, true);
  assert.equal(result.somRootRemoved, true);
});

test('page_execute handles code/expression, async bodies, compile/runtime phases, and CDP CSP bypass', () => {
  const result = probe('overhaul:pageExecute');
  assert.equal(result.exprRes.value, 42);
  assert.equal(result.exprRes.world, 'MAIN');
  assert.deepEqual(result.bodyRes.value, {doubled: 42});
  assert.equal(result.compileErr.phase, 'compile');
  assert.equal(result.compileErr.page.title, 'CSP Dashboard');
  assert.equal(result.runtimeErr.phase, 'runtime');
  assert.match(result.runtimeErr.message, /boom-runtime/);
  assert.equal(result.cspRes.value, 50);
  assert.equal(result.cspRes.world, 'MAIN_CDP');
  assert.ok(result.cdpCallCount >= 1);
});

test('automation tab ownership inherits openerTabId via onCreated without clobbering restored session state', () => {
  const result = probe('overhaul:automationInheritance');
  assert.deepEqual(result.listed, [
    {id: 101, automation: true},
    {id: 102, automation: true},
    {id: 200, automation: false},
    {id: 201, automation: false},
  ]);
  assert.deepEqual(result.persisted.sort((a, b) => a - b), [101, 102]);
});

test('page_check, resolve_download_url, download_url, site_capability, and wait_for_element conditions work end-to-end', () => {
  const result = probe('overhaul:missingCommands');
  assert.equal(result.checkRes.applied, true);
  assert.equal(result.checkRes.checked, true);
  assert.equal(result.resolvedUrl.url, 'https://example.test/files/report.pdf');
  assert.equal(result.downloaded.decoded, 'hello-pdf-bytes');
  assert.equal(result.downloaded.contentType, 'application/pdf');
  assert.equal(result.siteRes.ok, true);
  assert.equal(result.siteRes.transport, 'json_api');
  assert.equal(result.siteRes.title, 'Fix browser tools');
  assert.equal(result.waitHidden, true);
  assert.equal(result.waitDetached, true);
});

test('v5.10.0 robustness covers Shadow DOM snapshots, iframes, password-redacted form_inspect, hidden file upload, and OpenReview v2+v1 fallback', () => {
  const result = probe('overhaul:v5100Robustness');
  for (const cap of ['batch', 'dialog', 'form_inspect', 'hover', 'shadow_dom']) {
    assert.ok(result.capabilities.includes(cap), `missing capability ${cap}`);
  }
  assert.equal(result.snapHasShadow, true);
  assert.equal(result.snapIframes.length, 1);
  assert.equal(result.snapIframes[0].src, 'https://boards.greenhouse.io/embed/job');
  assert.ok(result.formFieldCount >= 3);
  assert.equal(result.formHasShadow, true);
  assert.equal(result.formLeaksPassword, false);
  assert.equal(result.uploadApplied, true);
  assert.equal(result.uploadCount, 1);
  assert.equal(result.orV2.apiVersion, 'v2');
  assert.equal(result.orV2.title, 'Fast Skydive Agents');
  assert.equal(result.orV2.reviews, 1);
  assert.equal(result.orV2.rebuttals, 1);
  assert.equal(result.orV2.pdfUrl, 'https://openreview.net/pdf?id=paperV2');
  assert.equal(result.orV1.apiVersion, 'v1');
  assert.equal(result.orV1.title, 'Legacy APIv1 Paper');
  assert.equal(result.orV1.reviews, 1);
});
