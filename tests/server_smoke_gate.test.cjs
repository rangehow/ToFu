// The release smoke gate must reject a live process that cannot serve the
// application shell, the frontend bundle that shell loads, or a
// Settings-critical route. Each case starts a separate HTTP stub process and
// runs the real scripts/smoke_server.sh against it.
//
// The bundle cases exist because `f021ef08c` untracked `static/vite/manifest.json`
// and nothing replaced the guarantee: the gate accepted any page mentioning
// `static/vite/`, and the host renders a FALLBACK shell from
// `previous-manifest.json` when the current manifest will not load — so a
// checkout with no bundle (or an older one) still passed. The gate now reads the
// served manifest, resolves its entry chunk, and requires the page's module
// script to be a chunk that manifest names.
const { test } = require('node:test');
const assert = require('node:assert/strict');
const path = require('node:path');
const fs = require('node:fs');
const os = require('node:os');
const crypto = require('node:crypto');
const { spawn, spawnSync } = require('node:child_process');

const script = path.join(__dirname, '..', 'scripts', 'smoke_server.sh');

// A real chunk is far larger than 1 KiB; the gate uses that size to tell a chunk
// from a JSON error body or a stub.
const chunkBody = `/* entry chunk */\nconst pad = "${'x'.repeat(4096)}";\nexport default pad;\n`;
const adminChunkBody = `/* admin chunk */\nconst adminPad = "${'y'.repeat(4096)}";\nexport default adminPad;\n`;
const manifestBody = `${JSON.stringify({
  'frontend/src/main.ts': { file: 'assets/main-new.js', isEntry: true, css: ['assets/main-new.css'] },
}, null, 2)}\n`;
const privateManifestBody = `${JSON.stringify({
  'frontend/src/main.ts': { file: 'assets/main-new.js', isEntry: true, css: ['assets/main-new.css'] },
  'frontend/src/admin.ts': { file: 'assets/admin-new.js', isEntry: true },
}, null, 2)}\n`;
// Matches Vite Round-2 dynamic startup split (frontend/src/main.ts -> ~794-byte
// bootstrap entry chunk dynamically importing the application chunk).
const splitEntryBody = `import{_ as i}from"./preload-helper.js";Promise.all([i(()=>import("./application.js").then(t=>t.a))]).then(([,t])=>t.startApplication());\n`;
const splitAppBody = `/* application chunk */\nexport const a = { startApplication() { return "${'a'.repeat(4096)}"; } };\n`;
const splitPreloadBody = `export const _ = (fn) => fn();\n`;
const splitManifestBody = `${JSON.stringify({
  'frontend/src/main.ts': {
    file: 'assets/main-new.js',
    isEntry: true,
    imports: ['_preload-helper.js'],
    dynamicImports: ['_application.js'],
    css: ['assets/main-new.css'],
  },
  '_preload-helper.js': { file: 'assets/preload-helper.js' },
  '_application.js': { file: 'assets/application.js', isDynamicEntry: true },
}, null, 2)}\n`;

const stub = String.raw`
const http = require('node:http');
const mode = process.argv[1];
const chunk = ${JSON.stringify(chunkBody)};
const adminChunk = ${JSON.stringify(adminChunkBody)};
const manifest = ${JSON.stringify(manifestBody)};
const privateManifest = ${JSON.stringify(privateManifestBody)};
const splitEntry = ${JSON.stringify(splitEntryBody)};
const splitApp = ${JSON.stringify(splitAppBody)};
const splitPreload = ${JSON.stringify(splitPreloadBody)};
const splitManifest = ${JSON.stringify(splitManifestBody)};
const routes = {
  '/api/health': '{"ok":true}',
  '/api/ready': '{"ok":true,"ready":true,"checks":{"shell":{"ok":true}}}',
  '/api/v4/server-config': '{"data":{"presets":{}}}',
  '/api/v4/model-routing': '{"data":{"model_routing":{}}}',
  '/api/v4/auth/mode': '{"mode":"open"}',
};
function frontend(url) {
  if (url === '/') {
    if (mode === 'private-good' || mode === 'private-fallback-admin') {
      return { status: 401, body: '{"status":401,"code":"permission"}' };
    }
    if (mode === 'private-root-500') {
      return { status: 500, body: '{"status":500,"code":"internal"}' };
    }
    // A fallback shell loads a chunk the CURRENT manifest no longer names.
    const src = mode === 'fallback-shell'
      ? 'static/vite/assets/main-OLD.js'
      : 'static/vite/assets/main-new.js';
    return { body: '<html><head><script type="module" src="' + src + '"></script></head><body></body></html>' };
  }
  if (url === '/admin') {
    const src = mode === 'private-fallback-admin'
      ? 'static/vite/assets/admin-OLD.js'
      : 'static/vite/assets/admin-new.js';
    return { body: '<html><head><script type="module" src="' + src + '"></script></head><body></body></html>' };
  }
  if (url === '/static/vite/manifest.json') {
    if (mode === 'no-manifest') return { status: 404, body: '{"code":"not_found"}' };
    if (mode === 'split-entry' || mode === 'split-entry-missing-dynamic') return { body: splitManifest };
    if (mode.startsWith('private-')) return { body: privateManifest };
    return { body: manifest };
  }
  if (url === '/static/vite/assets/admin-new.js' || url === '/static/vite/assets/admin-OLD.js') {
    return { body: adminChunk };
  }
  if (url === '/static/vite/assets/main-new.css') return { body: 'body{margin:0}\n' };
  if (url === '/static/vite/assets/preload-helper.js') {
    return { body: splitPreload };
  }
  if (url === '/static/vite/assets/application.js') {
    if (mode === 'split-entry-missing-dynamic') return { status: 404, body: '{"code":"not_found"}' };
    return { body: splitApp };
  }
  if (url === '/static/vite/assets/main-new.js' || url === '/static/vite/assets/main-OLD.js') {
    if (mode === 'thin-entry') return { body: 'const x = 1;\n' };
    if (mode === 'split-entry' || mode === 'split-entry-missing-dynamic') return { body: splitEntry };
    if (mode === 'html-entry') return { body: '<!doctype html><h1>' + 'nope'.repeat(400) + '</h1>' };
    if (mode === 'chunk-404') return { status: 404, body: '{"code":"not_found"}' };
    return { body: chunk };
  }
  return null;
}
const server = http.createServer((request, response) => {
  const url = request.url.split('?')[0];
  let status = 200;
  let found = routes[url] === undefined ? frontend(url) : { body: routes[url] };
  if (mode === 'sign-in' && url === '/') {
    found = { body: '<h1>Sign in required</h1>' };
  } else if (mode.startsWith('private-') && url === '/api/v4/auth/mode') {
    found = { body: '{"data":{"mode":"private"}}' };
  } else if (mode.startsWith('private-') && (url === '/api/v4/server-config' || url === '/api/v4/model-routing')) {
    found = { status: 401, body: '{"status":401,"code":"permission"}' };
  } else if (mode === 'missing-config' && url === '/api/v4/server-config') {
    found = { status: 404, body: '{"code":"not_found"}' };
  } else if (mode === 'stale-ready' && url === '/api/ready') {
    found = { body: '{"ok":true,"ready":true}' };
  }
  if (!found) {
    response.writeHead(404, { 'content-type': 'application/json' });
    response.end('{"code":"not_found"}');
    return;
  }
  const type = url === '/' || url === '/admin' ? 'text/html; charset=utf-8'
    : url.endsWith('.json') ? 'application/json'
      : 'text/javascript';
  response.writeHead(found.status || 200, { 'content-type': type });
  response.end(found.body);
});
server.listen(0, '127.0.0.1', () => console.log('PORT=' + server.address().port));
`;

function startStub(mode) {
  return new Promise((resolve, reject) => {
    const child = spawn(process.execPath, ['-e', stub, mode], {
      stdio: ['ignore', 'pipe', 'inherit'],
    });
    let output = '';
    child.stdout.on('data', (chunk) => {
      output += chunk;
      const match = output.match(/PORT=(\d+)/);
      if (match) resolve({ child, port: Number(match[1]) });
    });
    child.on('error', reject);
    child.on('exit', (code) => {
      if (!/PORT=/.test(output)) reject(new Error(`stub exited ${code}`));
    });
  });
}

function smoke(port, env = {}) {
  return spawnSync(script, [`http://127.0.0.1:${port}`], {
    encoding: 'utf8',
    env: { ...process.env, ...env },
  });
}

async function runCase(mode, env = {}) {
  const { child, port } = await startStub(mode);
  try {
    return smoke(port, env);
  } finally {
    child.kill();
  }
}

// A throwaway `project_root` in the server's own resolution order
// (`packages/tofu-server/src/config.rs`: TOFU_FRONT_STATIC -> `static` ->
// `current/static` -> `static`), used to prove the gate asks the SERVER instead
// of reading whichever copy of the bundle happens to sit on disk.
function projectRootOnDisk({ slotOnly }) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'tofu-smoke-root-'));
  const vite = slotOnly
    ? path.join(root, 'current', 'static', 'vite')
    : path.join(root, 'static', 'vite');
  fs.mkdirSync(path.join(vite, 'assets'), { recursive: true });
  fs.writeFileSync(
    path.join(vite, 'manifest.json'),
    JSON.stringify({ 'frontend/src/main.ts': { file: 'assets/main-new.js', isEntry: true } }),
  );
  fs.writeFileSync(path.join(vite, 'assets', 'main-new.js'), 'y'.repeat(8192));
  return root;
}

async function runCaseIn(root, mode, env = {}) {
  const { child, port } = await startStub(mode);
  try {
    return spawnSync(script, [`http://127.0.0.1:${port}`], {
      encoding: 'utf8',
      cwd: root,
      env: { ...process.env, ...env },
    });
  } finally {
    child.kill();
  }
}

test('passes a complete application surface', async () => {
  const result = await runCase('good');
  assert.equal(result.status, 0, result.stdout + result.stderr);
  assert.match(result.stdout, /smoke gate passed/);
  assert.match(result.stdout, /frontend-bundle/);
});

test('passes when the live manifest is the published bundle', async () => {
  const digest = crypto.createHash('sha256').update(manifestBody).digest('hex');
  const result = await runCase('good', { TOFU_SMOKE_FRONTEND_MANIFEST_SHA256: digest });
  assert.equal(result.status, 0, result.stdout + result.stderr);
});

test('rejects a served manifest that is not the published bundle', async () => {
  const result = await runCase('good', {
    TOFU_SMOKE_FRONTEND_MANIFEST_SHA256: crypto.createHash('sha256').update('{"other":true}').digest('hex'),
  });
  assert.equal(result.status, 1, result.stdout + result.stderr);
  assert.match(result.stdout, /is [0-9a-f]{12} but the published bundle manifest is/);
  assert.match(result.stdout, /published bundle/);
});

test('rejects a fallback shell whose chunk the manifest does not name', async () => {
  const result = await runCase('fallback-shell');
  assert.equal(result.status, 1, result.stdout + result.stderr);
  assert.match(result.stdout, /main-OLD\.js/);
  assert.match(result.stdout, /fallback or stale shell/);
});

test('rejects a server with no frontend manifest', async () => {
  const result = await runCase('no-manifest');
  assert.equal(result.status, 1, result.stdout + result.stderr);
  assert.match(result.stdout, /static\/vite\/manifest\.json -> HTTP 404/);
});

test('rejects an entry chunk too small to be a chunk', async () => {
  const result = await runCase('thin-entry');
  assert.equal(result.status, 1, result.stdout + result.stderr);
  assert.match(result.stdout, /bytes \(the manifest entry chunk/);
});

test('passes a code-split entry bootstrap chunk whose manifest imports serve real JS', async () => {
  const result = await runCase('split-entry');
  assert.equal(result.status, 0, result.stdout + result.stderr);
  assert.match(result.stdout, /smoke gate passed/);
  assert.match(result.stdout, /frontend-bundle/);
});

test('rejects a code-split entry chunk whose manifest dynamicImport is 404', async () => {
  const result = await runCase('split-entry-missing-dynamic');
  assert.equal(result.status, 1, result.stdout + result.stderr);
  assert.match(result.stdout, /application\.js -> HTTP 404/);
});

test('rejects an entry chunk that is really an HTML page', async () => {
  const result = await runCase('html-entry');
  assert.equal(result.status, 1, result.stdout + result.stderr);
  assert.match(result.stdout, /served HTML/);
});

test('rejects a sign-in shell', async () => {
  const result = await runCase('sign-in');
  assert.equal(result.status, 1);
  assert.match(result.stdout, /login or unavailable shell/);
});

// The gate must resolve the bundle the way a browser does — through the server
// — because the server's static root is a config decision
// (`packages/tofu-server/src/config.rs`: `TOFU_FRONT_STATIC`, else
// `<project_root>/static`, else `<project_root>/current/static`). A release slot
// has no `static/` today, so `current/static` is exactly the directory a
// filesystem-reading gate would mistake for the served bundle.
test('passes on a served bundle even when a stale slot graph sits on disk', async () => {
  const root = projectRootOnDisk({ slotOnly: true });
  try {
    const result = await runCaseIn(root, 'good');
    assert.equal(result.status, 0, result.stdout + result.stderr);
    assert.match(result.stdout, /frontend-bundle/);
    assert.doesNotMatch(result.stdout, /main-OLD/, 'the stale slot graph is not what the gate measured');
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

// The other direction: a chunk that exists on disk but is not served must FAIL.
// Otherwise "the bundle is on disk" would keep passing a server that cannot hand
// those bytes to a browser.
test('rejects a chunk the server does not serve even though the file exists on disk', async () => {
  const root = projectRootOnDisk({ slotOnly: false });
  try {
    const result = await runCaseIn(root, 'chunk-404');
    assert.equal(result.status, 1, result.stdout + result.stderr);
    assert.match(result.stdout, /main-new\.js -> HTTP 404/);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test('rejects a missing Settings route', async () => {
  const result = await runCase('missing-config');
  assert.equal(result.status, 1);
  assert.match(result.stdout, /server-config -> HTTP 404/);
});

test('rejects a ready payload without application checks', async () => {
  const result = await runCase('stale-ready');
  assert.equal(result.status, 1);
  assert.match(result.stdout, /no application checks/);
});

test('passes a private-mode host whose / requires auth and whose /admin shell serves the manifest bundle', async () => {
  const digest = crypto.createHash('sha256').update(privateManifestBody).digest('hex');
  const result = await runCase('private-good', { TOFU_SMOKE_FRONTEND_MANIFEST_SHA256: digest });
  assert.equal(result.status, 0, result.stdout + result.stderr);
  assert.match(result.stdout, /smoke gate passed/);
});

test('rejects a private-mode host whose /admin shell loads a stale chunk not in the manifest', async () => {
  const result = await runCase('private-fallback-admin');
  assert.equal(result.status, 1, result.stdout + result.stderr);
  assert.match(result.stdout, /admin-OLD\.js/);
  assert.match(result.stdout, /fallback or stale shell/);
});

test('rejects a private-mode host whose / returns 500 instead of an auth challenge', async () => {
  const result = await runCase('private-root-500');
  assert.equal(result.status, 1, result.stdout + result.stderr);
  assert.match(result.stdout, /GET \/ -> HTTP 500/);
});
