import { test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
import { collectApiSources, scanApiSources } from '../scripts/frontend_api_inventory.mjs';

function matchesRoute(template, concrete) {
  const segments = template.split('/');
  const actual = concrete.replace(/<[^>]+>/g, '1').split('/');
  const pathTail = /^<path:[^>]+>$/.test(segments.at(-1));
  if (pathTail ? actual.length < segments.length : segments.length !== actual.length) return false;
  return segments.every((segment, index) => {
    if (!segment.includes('<')) return segment === actual[index];
    const pattern = segment.split(/(<[^>]+>)/).map(part => {
      if (part.startsWith('<int:')) return '[0-9]+';
      if (part.startsWith('<')) return '.+';
      return part.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    }).join('');
    return new RegExp(`^${pattern}$`).test(actual[index]);
  });
}

let cachedRepoInventory = null;
function repoInventory(root) {
  if (!cachedRepoInventory) {
    cachedRepoInventory = scanApiSources(collectApiSources(root));
  }
  return cachedRepoInventory;
}

test('browser HTTP calls resolve to published operations in the native route contract', () => {
  const root = path.resolve(import.meta.dirname, '..');
  const inventory = repoInventory(root);
  const contract = JSON.parse(fs.readFileSync(path.join(root, 'contracts/api_endpoint_index_v1.json'), 'utf8'));
  assert.deepEqual(inventory.errors, []);
  const registryEndpoints = inventory.endpoints.filter(e => e.file.includes('/endpoint-registry/'));
  assert.ok(registryEndpoints.length >= 450,
    `expected >= 450 endpoint-registry endpoints, saw ${registryEndpoints.length}`);
  assert.ok(inventory.endpoints.some(e => e.file === 'static/login.html'));
  assert.ok(inventory.endpoints.some(e => e.file === 'static/dashboard.html'));
  const failures = [];
  for (const { method, path, file, line } of inventory.endpoints) {
    // The separately installed trading plugin owns this URL namespace.
    if (path === '/api/v4/trading' || path.startsWith('/api/v4/trading/')) continue;
    // The generic plugin host slot factory resolves `/api/v4/<plugin-namespace>`
    // base URLs for separately installed plugins declared via `tofu-plugin.toml`.
    if (file === 'frontend/src/plugins/ports.ts' && method == null && path === '/api/v4/<dynamic>') continue;
    const resolved = contract.endpoints.some(endpoint => {
      const rightMethod = method == null || method === '<dynamic>' || endpoint.method === method
        || (method === 'HEAD' && endpoint.method === 'GET');
      return rightMethod && (method == null || endpoint.transport === 'http')
        && matchesRoute(endpoint.path, path);
    });
    if (!resolved) failures.push(`${file}:${line} ${method ?? 'URL'} ${path}`);
  }
  assert.deepEqual(failures, []);
});

test('real source inventory has no undocumented deferred HTTP calls', () => {
  const root = path.resolve(import.meta.dirname, '..');
  const inventory = repoInventory(root);
  // Deferred entries are URLs the scanner cannot prove are API routes. Keep
  // this list exact: a new computed URL must either become a typed route or be
  // added here with its non-API owner. Media/asset URLs and local broker
  // probes are the only accepted categories today.
  const allowed = new Set([
    'frontend/src/api/paper-build.ts|url',
    // Operator-hosted mobile packages and release pages can be arbitrary local asset paths.
    'frontend/src/features/devices/client-links.ts|value',
    'frontend/src/features/paper/media-artifact.ts|value',
    'frontend/src/features/devices/relay.ts|route',
    'frontend/src/runtime/sections/_prelude.js|url',
    'frontend/src/runtime/sections/knowledge.js|value',
    'frontend/src/runtime/sections/main/conversation_turn_store.js|value',
    'frontend/src/runtime/sections/main/conversation_turn_store.js|url',
    'frontend/src/runtime/sections/main/conversation_turn_store.js|raw',
    'frontend/src/runtime/sections/paper-reader.js|uploadData.pdf_url',
    'frontend/src/runtime/sections/upload.js|url',
    'frontend/src/runtime/sections/upload.js|v.poster',
    'static/admin.html|asset',
  ]);
  const actual = new Set(inventory.deferred.map(entry => `${entry.file}|${entry.expression}`));
  assert.deepEqual(
    [...actual].sort(),
    [...allowed].sort(),
    'deferred HTTP calls changed; resolve the new URL through the endpoint registry or document its non-API owner',
  );
});

test('typed request aliases, path functions, concatenation and option overrides', () => {
  const inventory = scanApiSources({
    'frontend/src/api/sample.ts': [
      "import { request as send, resolvePath } from './transport';",
      "const base = '/api/v4/sample';",
      "const item = (id: string) => base + '/' + encodeURIComponent(id);",
      "const write = { method: 'POST', signal };",
      'send<{ value: string }>(item(id), write);',
      "send(item(id), {...write, method: 'DELETE'});",
      "send(base, Object.assign({method: 'POST'}, {method: 'PUT'}));",
      'resolvePath(item(id) + "/pages/" + `${encodeURIComponent(n)}.png`);',
    ].join('\n'),
  });
  assert.deepEqual(inventory.errors, []);
  assert.deepEqual(inventory.deferred, []);
  assert.deepEqual(inventory.endpoints.map(({ path, method }) => [path, method]), [
    ['/api/v4/sample/<dynamic>', 'POST'],
    ['/api/v4/sample/<dynamic>', 'DELETE'],
    ['/api/v4/sample', 'PUT'],
    ['/api/v4/sample/<dynamic>/pages/<dynamic>.png', null],
  ]);
});

test('generated catalogues, branch paths, dynamic verbs and caller-owned URLs stay visible', () => {
  const inventory = scanApiSources({
    'frontend/src/api/sample.ts': `
      import { request } from './transport';
      request(enabled ? '/api/v4/a' : '/api/v4/b', {method: action});
      request(downloadUrl, {parse: 'response'});
      const endpoints = {read: {route: '/api/v4/items/<item_id>', method: 'GET'}};
      // request('/api/v4/comment', {method: 'POST'});
      const text = "request('/api/v4/quoted')";
    `,
  });
  assert.deepEqual(inventory.errors, []);
  assert.deepEqual(inventory.endpoints.map(({ path, method }) => [path, method]), [
    ['/api/v4/a', '<dynamic>'], ['/api/v4/b', '<dynamic>'],
    ['/api/v4/items/<item_id>', 'GET'],
  ]);
  assert.equal(inventory.deferred.length, 1);
  assert.equal(inventory.deferred[0].expression, 'downloadUrl');
});

test('malformed source fails inventory instead of disappearing', () => {
  const inventory = scanApiSources({'frontend/src/api/broken.ts': 'const x = ;'});
  assert.ok(inventory.errors.length);
});

test('injected and namespace transports and wrapper callers are inventoried', () => {
  const inventory = scanApiSources({
    'frontend/src/api/sample.ts': `
      import * as transport from './transport';
      async function _api(url, opts) { return transport.request(url, opts); }
      _api('/api/v4/items', {method: 'POST'});
      transport.request('/api/v4/items');
      function boot(request) { request('/api/v4/boot/retry', {method: 'POST'}); }
      function irrelevant(controller) { controller.request(50); }
    `,
  });
  assert.deepEqual(inventory.endpoints.map(({ path, method }) => [path, method]), [
    ['/api/v4/items', 'POST'], ['/api/v4/items', 'GET'],
    ['/api/v4/boot/retry', 'POST'],
  ]);
  assert.deepEqual(inventory.deferred, []);
  assert.equal(inventory.forwarders.length, 1);
});

test('aliased arrow and named forwarders preserve fixed methods and bound options', () => {
  const inventory = scanApiSources({
    'frontend/src/api/example.ts': `
      import {request as send} from './transport';
      const write = (url) => send(url, {method: 'POST'});
      write('/api/v4/write');
      function remove(url) { return send(url, {method: 'DELETE'}); }
      remove('/api/v4/remove');
      const forward = (url, options) => send(url, {...options, parse: 'response'});
      forward('/api/v4/forward', {method: 'PATCH'});
      const relay = (url, options) => forward(url, options);
      relay('/api/v4/relay', {method: 'PUT'});
      const source = (url, options = {}) => send(url, {method: options.method || 'GET'});
      source('/api/v4/default');
      source('/api/v4/options', {method: 'POST'});
      source('/api/v4/spread', {method: 'PUT', ...{}});
      source('/api/v4/empty', {method: ''});
    `,
  });
  assert.deepEqual(inventory.errors, []);
  assert.deepEqual(inventory.deferred, []);
  assert.deepEqual(inventory.endpoints.map(({path, method}) => [path, method]), [
    ['/api/v4/write', 'POST'], ['/api/v4/remove', 'DELETE'],
    ['/api/v4/forward', 'PATCH'], ['/api/v4/relay', 'PUT'],
    ['/api/v4/default', 'GET'], ['/api/v4/options', 'POST'],
    ['/api/v4/spread', 'PUT'], ['/api/v4/empty', 'GET'],
  ]);
});

test('imported forwarders resolve by symbol without confusing same-named functions', () => {
  const inventory = scanApiSources({
    'frontend/src/api/owner.ts': `
      import {request} from './transport';
      export const send = (url, opts) => request(url, {method:'POST', ...opts});
    `,
    'frontend/src/features/page.ts': `
      import {send as write} from '../api/owner';
      write('/api/v4/imported', {method:'PATCH'});
      function send(url) { return String(url); }
      send('/api/v4/not-a-request');
    `,
  });
  assert.deepEqual(inventory.errors, []);
  assert.deepEqual(inventory.endpoints.map(({path, method}) => [path, method]), [
    ['/api/v4/imported', 'PATCH'],
  ]);
});


const GIT_OVERRIDE_ENV_KEYS = [
  'GIT_DIR',
  'GIT_WORK_TREE',
  'GIT_INDEX_FILE',
  'GIT_COMMON_DIR',
  'GIT_OBJECT_DIRECTORY',
  'GIT_ALTERNATE_OBJECT_DIRECTORIES',
  'GIT_PREFIX',
  'GIT_SUPER_PREFIX',
];

function cleanGitEnv(baseEnv = process.env) {
  const env = { ...baseEnv };
  for (const key of GIT_OVERRIDE_ENV_KEYS) delete env[key];
  return env;
}

test('source census includes new clients and ignores deleted and generated runtime files', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'tofu-api-census-'));
  try {
    const sourceRoot = path.join(root, 'frontend/src/api');
    fs.mkdirSync(sourceRoot, { recursive: true });
    const gitEnv = cleanGitEnv();
    execFileSync('git', ['init', '-q'], { cwd: root, env: gitEnv });
    fs.writeFileSync(path.join(sourceRoot, 'deleted.ts'), "request('/api/v4/deleted');");
    fs.writeFileSync(path.join(sourceRoot, 'retained.ts'), "request('/api/v4/retained');");
    execFileSync('git', ['add', '.'], { cwd: root, env: gitEnv });
    fs.unlinkSync(path.join(sourceRoot, 'deleted.ts'));
    fs.writeFileSync(path.join(sourceRoot, 'new.ts'), "request('/api/v4/new');");
    fs.writeFileSync(path.join(sourceRoot, 'composed.generated.js'), "request('/api/v4/ignored');");
    const sources = collectApiSources(root);
    assert.deepEqual(Object.keys(sources).sort(), [
      'frontend/src/api/new.ts', 'frontend/src/api/retained.ts',
    ]);
    assert.deepEqual(scanApiSources(sources).endpoints.map((entry) => entry.path).sort(), [
      '/api/v4/new', '/api/v4/retained',
    ]);
  } finally {
    fs.rmSync(root, {recursive: true, force: true});
  }
});

test('source census stays isolated when GIT_DIR and GIT_WORK_TREE point to an external canary repo', () => {
  const scratch = fs.mkdtempSync(path.join(os.tmpdir(), 'tofu-api-census-canary-'));
  const saved = Object.fromEntries(GIT_OVERRIDE_ENV_KEYS.map((k) => [k, process.env[k]]));
  try {
    const canary = path.join(scratch, 'canary');
    const fixture = path.join(scratch, 'fixture');
    fs.mkdirSync(canary, { recursive: true });
    fs.mkdirSync(path.join(fixture, 'frontend/src/api'), { recursive: true });
    const gitEnv = cleanGitEnv();
    execFileSync('git', ['init', '-q'], { cwd: canary, env: gitEnv });
    fs.writeFileSync(path.join(canary, 'canary.txt'), 'canary base\n');
    execFileSync('git', ['add', '.'], { cwd: canary, env: gitEnv });
    execFileSync(
      'git',
      ['-c', 'user.email=canary@example.invalid', '-c', 'user.name=Canary', '-c', 'commit.gpgsign=false', 'commit', '-q', '-m', 'canary base'],
      { cwd: canary, env: gitEnv },
    );
    fs.writeFileSync(path.join(canary, 'dirty.txt'), 'uncommitted canary edit\n');
    const canaryHeadBefore = execFileSync('git', ['rev-parse', 'HEAD'], { cwd: canary, env: gitEnv, encoding: 'utf8' }).trim();
    const canaryStatusBefore = execFileSync('git', ['status', '--porcelain'], { cwd: canary, env: gitEnv, encoding: 'utf8' });

    // Poison process.env with all Git repository override variables pointing at canary.
    process.env.GIT_DIR = path.join(canary, '.git');
    process.env.GIT_WORK_TREE = canary;
    process.env.GIT_INDEX_FILE = path.join(canary, '.git/index');
    process.env.GIT_COMMON_DIR = path.join(canary, '.git');
    process.env.GIT_OBJECT_DIRECTORY = path.join(canary, '.git/objects');
    process.env.GIT_ALTERNATE_OBJECT_DIRECTORIES = path.join(canary, '.git/objects');

    const isolatedEnv = cleanGitEnv();
    execFileSync('git', ['init', '-q'], { cwd: fixture, env: isolatedEnv });
    fs.writeFileSync(path.join(fixture, 'frontend/src/api/isolated.ts'), "request('/api/v4/isolated');");
    execFileSync('git', ['add', '.'], { cwd: fixture, env: isolatedEnv });
    const sources = collectApiSources(fixture);
    assert.deepEqual(Object.keys(sources), ['frontend/src/api/isolated.ts']);

    const canaryHeadAfter = execFileSync('git', ['rev-parse', 'HEAD'], { cwd: canary, env: gitEnv, encoding: 'utf8' }).trim();
    const canaryStatusAfter = execFileSync('git', ['status', '--porcelain'], { cwd: canary, env: gitEnv, encoding: 'utf8' });
    assert.equal(canaryHeadAfter, canaryHeadBefore);
    assert.equal(canaryStatusAfter, canaryStatusBefore);
  } finally {
    for (const [k, v] of Object.entries(saved)) {
      if (v === undefined) delete process.env[k];
      else process.env[k] = v;
    }
    fs.rmSync(scratch, { recursive: true, force: true });
  }
});

test('recursive forwarding reports an audit failure without dropping known calls', () => {
  const inventory = scanApiSources({'frontend/src/api/retry.ts': `
    import {request} from './transport';
    function retry(url, again) { if (again) return retry(url, false); return request(url); }
    retry('/api/v4/recursive', true);
  `});
  assert.ok(inventory.errors.some((entry) => entry.reason.includes('Recursive HTTP forwarder')));
  assert.ok(inventory.endpoints.some((entry) => entry.path === '/api/v4/recursive'));
});


test('constant aliases of imported and namespace requests remain visible', () => {
  const inventory = scanApiSources({'frontend/src/api/aliases.ts': `
    import {request} from './transport';
    import * as http from './transport';
    const first = request;
    const second = http.request;
    first('/api/v4/one', {method:'PUT'});
    second('/api/v4/two', {method:'DELETE'});
    const owner = (url) => request(url, {method:'POST'});
    const third = owner;
    third('/api/v4/three');
  `});
  assert.deepEqual(inventory.endpoints.map(({path, method}) => [path, method]), [
    ['/api/v4/one', 'PUT'], ['/api/v4/two', 'DELETE'], ['/api/v4/three', 'POST'],
  ]);
  assert.deepEqual(inventory.errors, []);
});

test('endpoint-registry destructured ports, dynamic methods, indexed port params and literal unions are inventoried', () => {
  const inventory = scanApiSources({
    'frontend/src/api/endpoint-registry/sample.ts': `
      import type { EndpointPorts } from './contracts';
      type Platform = 'qq' | 'wechat';
      function helper(fetchOne: EndpointPorts['get']) {
        return fetchOne('/api/v4/helper');
      }
      export function createSampleEndpoints(ports: EndpointPorts) {
        const { get, post: create, put, patch, del, stream, _idempotentResponseWrite, _resolve } = ports;
        const dynamicVerb = (mode: 'post' | 'patch') => ports[mode]('/api/v4/dynamic-union');
        const unknownVerb = (verb: string) => ports[verb]('/api/v4/dynamic-unknown');
        return {
          list: () => get('/api/v4/items'),
          create: () => create('/api/v4/items'),
          replace: () => put('/api/v4/items/1'),
          update: () => patch('/api/v4/items/1'),
          remove: () => del('/api/v4/items/1'),
          events: () => stream('/api/v4/items/1/stream'),
          write: () => _idempotentResponseWrite('/api/v4/items/1/settings', { method: 'PATCH' }),
          direct: () => ports.post('/api/v4/direct'),
          url: () => _resolve('/api/v4/items/1/raw'),
          byPlatform: (p: Platform) => get(\`/api/v4/channels/\${p}\`),
          dynamicVerb,
          unknownVerb,
        };
      }
    `,
  });
  assert.deepEqual(inventory.errors, []);
  assert.deepEqual(inventory.deferred, []);
  assert.deepEqual(inventory.endpoints.map(({ path, method }) => [path, method]), [
    ['/api/v4/helper', 'GET'],
    ['/api/v4/dynamic-union', 'POST'],
    ['/api/v4/dynamic-union', 'PATCH'],
    ['/api/v4/dynamic-unknown', '<dynamic>'],
    ['/api/v4/items', 'GET'],
    ['/api/v4/items', 'POST'],
    ['/api/v4/items/1', 'PUT'],
    ['/api/v4/items/1', 'PATCH'],
    ['/api/v4/items/1', 'DELETE'],
    ['/api/v4/items/1/stream', 'GET'],
    ['/api/v4/items/1/settings', 'PATCH'],
    ['/api/v4/direct', 'POST'],
    ['/api/v4/items/1/raw', null],
    ['/api/v4/channels/qq', 'GET'],
    ['/api/v4/channels/wechat', 'GET'],
  ]);
});

test('static HTML inline scripts are inventoried and retired /api/v1 or /api/v3 literals fail audit', () => {
  const clean = scanApiSources({
    'static/page.html': `<!DOCTYPE html>
      <!-- legacy comment mentioning /api/v1/old is ignored -->
      <script>
        // JS comment mentioning /api/v3/old is ignored
        async function api(p, opts) { return fetch(p, opts); }
        api('/api/v4/billing/wallet');
        api('/api/v4/users/login', { method: 'POST' });
      </script>`,
  });
  assert.deepEqual(clean.errors, []);
  assert.deepEqual(clean.endpoints.map(({ file, path, method }) => [file, path, method]), [
    ['static/page.html', '/api/v4/billing/wallet', 'GET'],
    ['static/page.html', '/api/v4/users/login', 'POST'],
  ]);

  const retired = scanApiSources({
    'static/broken.html': `<!DOCTYPE html>
      <a href="/api/v3/legacy">old link</a>
      <script>
        fetch('/api/v1/users/login', { method: 'POST' });
      </script>`,
  });
  assert.equal(retired.errors.length, 2);
  assert.ok(retired.errors.some(e => e.file === 'static/broken.html' && e.reason.includes('/api/v3/')));
  assert.ok(retired.errors.some(e => e.file === 'static/broken.html' && e.reason.includes('/api/v1/')));
});
