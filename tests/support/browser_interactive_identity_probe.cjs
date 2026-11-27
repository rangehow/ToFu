/* Real worker + independently serialized page collector against synthetic Chrome.
 * No network, browser, real tab or credential is used. */
'use strict';

module.exports = async function interactiveIdentityProbe({context, chrome, vm, scenario}) {
  const docs = {
    old: {url: 'https://allowed.test/old', title: 'Old page', id: 'document-old', text: 'OLD'},
    next: {url: 'https://redirected.test/final', title: 'Redirected page', id: 'document-next', text: 'NEXT'},
    other: {url: 'https://other.test/page', title: 'Other tab', id: 'document-other', text: 'OTHER'},
  };
  const active = new Map([[7, docs.old], [8, docs.other]]);
  let gets = 0, injections = 0;
  const targets = [];
  const nativeTimeout = context.setTimeout;
  context.setTimeout = (fn, ms, ...args) => {
    if (ms === 1200) {
      if (scenario === 'retry') active.set(7, docs.next);
      return nativeTimeout(fn, 0, ...args);
    }
    return nativeTimeout(fn, ms, ...args);
  };
  chrome.tabs.get = async id => {
    if (id === 7 && scenario === 'loading' && gets++ === 0) {
      return {id, url: docs.old.url, title: docs.old.title, status: 'loading'};
    }
    if (id === 7 && scenario === 'loading') active.set(7, docs.next);
    const d = active.get(id);
    return {id, url: d.url, title: d.title, status: 'complete'};
  };

  // A tiny document realm: the actual shipped function is serialized into a
  // fresh realm, rather than being evaluated against the service worker globals.
  function pageRealm(doc, empty) {
    const button = {
      id: 'button', tagName: 'BUTTON', classList: [], offsetWidth: 80, offsetHeight: 24,
      innerText: doc.text, textContent: doc.text, disabled: false,
      getAttribute() { return null; },
      getBoundingClientRect() { return {x: 1, y: 2, width: 80, height: 24,
        top: 2, left: 1, right: 81, bottom: 26}; },
    };
    const document = {
      title: doc.title,
      querySelectorAll(selector) { return selector.includes('a[href]') && !empty ? [button] : []; },
      documentElement: {scrollHeight: 1000},
      body: {querySelectorAll() { return []; }},
    };
    const window = {scrollY: 0, innerHeight: 600, innerWidth: 800,
      getComputedStyle() { return {display: 'block', visibility: 'visible', opacity: '1', cursor: 'auto'}; }};
    return vm.createContext({document, window, location: {href: doc.url}, CSS: {escape: String}});
  }
  chrome.scripting.executeScript = async details => {
    targets.push(details.target);
    const tabId = details.target.tabId;
    const doc = active.get(tabId);
    const empty = scenario === 'retry' && injections === 0;
    injections++;
    const page = pageRealm(doc, empty);
    page.args = details.args;
    const result = await vm.runInContext('(' + details.func.toString() + ')(...args)', page);
    if (scenario === 'after') active.set(tabId, docs.other);
    const row = {frameId: scenario === 'subframe' ? 3 : 0, documentId: doc.id, result};
    if (scenario === 'noDocumentId') delete row.documentId;
    if (scenario === 'noFrameId') delete row.frameId;
    if (scenario === 'emptyInjection') return [];
    return [row];
  };

  context.connA = {serverUrl: 'https://bridge.invalid', clientId: 'device-a', profile: 'fixture', headers: {}};
  context.connB = {serverUrl: 'https://bridge.invalid', clientId: 'device-b', profile: 'fixture', headers: {}};
  const cmd = (tabId, id = 'command-1') => ({id, type: 'get_interactive_elements', params: {tabId}});
  context.cmdA = cmd(7);
  if (scenario === 'requestedSubframe') context.cmdA.params.frameId = 3;
  if (scenario === 'requestedDocument') context.cmdA.params.expectedDocumentId = 'document-old';
  context.cmdB = cmd(8);
  if (scenario === 'concurrent') {
    await Promise.all([
      vm.runInContext('executeAndReport(cmdA, connA)', context),
      vm.runInContext('executeAndReport(cmdB, connB)', context),
    ]);
    return vm.runInContext(`(() => {
      const first = bridgeOutbox.begin(connA);
      const original = JSON.parse(JSON.stringify(first.items));
      first.rollback();
      const replay = bridgeOutbox.begin(connA);
      const repeated = JSON.parse(JSON.stringify(replay.items));
      const other = bridgeOutbox.begin(connB);
      const second = JSON.parse(JSON.stringify(other.items));
      replay.acknowledge(); other.acknowledge();
      return {original, repeated, second, doubleSettlement: replay.acknowledge(),
        remainingA: bridgeOutbox.begin(connA).items.length};
    })()`, context);
  }
  if (scenario === 'reconnect') {
    vm.runInContext('bridgeOutbox.select(connA)', context);
    await vm.runInContext('executeAndReport(cmdA, connA)', context);
    return vm.runInContext(`(() => {
      bridgeOutbox.select(connB);
      const foreign = bridgeOutbox.begin(connB);
      const wrongConnection = JSON.parse(JSON.stringify(foreign.items));
      foreign.acknowledge();
      bridgeOutbox.select(connA);
      const pending = bridgeOutbox.begin(connA);
      const first = JSON.parse(JSON.stringify(pending.items));
      pending.rollback();
      const replay = bridgeOutbox.begin(connA);
      const retried = JSON.parse(JSON.stringify(replay.items));
      replay.acknowledge();
      return {wrongConnection, first, retried};
    })()`, context);
  }
  await vm.runInContext('executeAndReport(cmdA, connA)', context);
  const rows = vm.runInContext(`(() => { const receipt = bridgeOutbox.begin(connA);
    const rows = JSON.parse(JSON.stringify(receipt.items)); receipt.acknowledge(); return rows; })()`, context);
  return {row: rows[0], injections, targets, current: active.get(7)};
};
