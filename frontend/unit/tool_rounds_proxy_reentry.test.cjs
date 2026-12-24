'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');

const PROXY_SOURCE_PATH = path.resolve(
  __dirname,
  '../src/runtime/sections/ui/tool_rounds_proxy.js',
);

function loadProxyHarness() {
  const source = fs.readFileSync(PROXY_SOURCE_PATH, 'utf8');
  let realListener = null;
  const runtimeScope = {
    _loadToolRoundsRuntime: async () => {
      runtimeScope._toolCardPresentationImpl = {
        subscribe(fn) {
          realListener = fn;
          return () => { realListener = null; };
        },
        refresh() {
          if (realListener) realListener();
        },
      };
    },
  };

  const factory = new Function(
    'runtimeScope',
    'activeConvId',
    'escapeHtml',
    `${source}\nreturn { toolCardPresentation, ensureLoaded: _ensureToolRoundsLoaded };`,
  );
  const exportsObj = factory(runtimeScope, null, (value) => String(value));
  return {
    ...exportsObj,
    triggerRealRefresh() {
      if (realListener) realListener();
    },
  };
}

test('tool_rounds_proxy snapshots listener Set so re-subscribing cards cannot infinite-loop', async () => {
  const harness = loadProxyHarness();
  let calls = 0;
  let unsubscribe = null;

  // Mirrors renderProgramBlock() and renderToolBlock(): each repaint disposes
  // the prior listener and subscribes a new closure into `_toolCardProxyListeners`.
  const registerRepaint = () => {
    if (unsubscribe) unsubscribe();
    unsubscribe = harness.toolCardPresentation.subscribe(() => {
      calls += 1;
      assert.ok(calls <= 10, 'Infinite re-entrant Set iteration detected');
      registerRepaint();
    });
  };

  registerRepaint();

  await harness.ensureLoaded();
  assert.equal(calls, 1);

  harness.triggerRealRefresh();
  assert.equal(calls, 2);

  harness.toolCardPresentation.refresh();
  assert.equal(calls, 3);

  if (unsubscribe) unsubscribe();
  harness.triggerRealRefresh();
  assert.equal(calls, 3);
});
