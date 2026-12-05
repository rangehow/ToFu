/** The early HTML boot handler survives a blocked asset diagnostic and late readiness. */
const test = require('node:test');
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { JSDOM } = require('jsdom');

const html = readFileSync('index.html', 'utf8');

function bootPage(t) {
  const { window } = new JSDOM(html, {
    runScripts: 'outside-only', url: 'https://tofu.test/proxy/?token=private',
  });
  t.after(() => window.close());
  const { document } = window;
  let runTimeout;
  let probe;
  window.fetch = (asset, options) => {
    probe = { asset, ...options };
    return new Promise(() => {});
  };
  const setTimeout = window.setTimeout;
  window.setTimeout = callback => { runTimeout = callback; return 1; };
  window.eval(document.getElementById('tofu-boot-recovery').textContent);
  window.setTimeout = setTimeout;
  return {
    window, document, timeout: () => runTimeout(), probe: () => probe,
    failure: () => document.getElementById('tofu-boot-failure'),
    ready: () => window.dispatchEvent(new window.Event('tofu:app-ready')),
  };
}

test('startup asset rejection remains intact and immediately offers reload despite a hanging HEAD', t => {
  const page = bootPage(t);
  const { window } = page;
  const event = new window.Event('vite:preloadError', { cancelable: true });
  event.payload = new Error('Failed to fetch module https://tofu.test/proxy/static/vite/assets/main-next.js');
  assert.equal(window.dispatchEvent(event), true);
  assert.equal(page.probe().method, 'HEAD');
  assert.match(page.failure().querySelector('button').textContent, /Reload/);
  assert.doesNotMatch(page.failure().querySelector('pre').textContent, /token=private/);
  page.ready();
  assert.equal(page.probe().signal.aborted, true);
  assert.equal(page.failure(), null);
});

test('a slow startup shows a timeout that clears once the app is ready', t => {
  const page = bootPage(t);
  page.timeout();
  assert.match(page.failure().querySelector('h1').textContent, /startup timed out/);
  page.ready();
  assert.equal(page.failure(), null);
  page.timeout();
  assert.equal(page.failure(), null);
});

test('a failed entry gets one in-document retry before showing a visible failure', t => {
  const page = bootPage(t);
  const entry = page.document.createElement('script');
  entry.type = 'module';
  entry.src = 'static/vite/assets/main-next.js';
  page.document.head.append(entry);
  entry.dispatchEvent(new page.window.Event('error'));
  const replacement = page.document.querySelector('[data-tofu-fresh-retry]');
  assert.ok(replacement);
  assert.equal(page.failure(), null);
  replacement.dispatchEvent(new page.window.Event('error'));
  assert.ok(page.failure());
  assert.equal(page.document.querySelectorAll('[data-tofu-fresh-retry]').length, 1);
});
