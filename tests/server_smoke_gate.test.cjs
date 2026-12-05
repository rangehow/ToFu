// The release smoke gate must reject a live process that cannot serve the
// application shell or a Settings-critical route. Each case starts a separate
// HTTP stub process and runs the real scripts/smoke_server.sh against it.
const { test } = require('node:test');
const assert = require('node:assert/strict');
const path = require('node:path');
const { spawn, spawnSync } = require('node:child_process');

const script = path.join(__dirname, '..', 'scripts', 'smoke_server.sh');

const stub = String.raw`
const http = require('node:http');
const mode = process.argv[1];
const routes = {
  '/api/health': '{"ok":true}',
  '/api/ready': '{"ok":true,"ready":true,"checks":{"shell":{"ok":true}}}',
  '/': '<script type="module" src="static/vite/assets/main-abc.js"></script>',
  '/api/v4/server-config': '{"data":{"presets":{}}}',
  '/api/v4/model-routing': '{"data":{"model_routing":{}}}',
  '/api/v4/auth/mode': '{"mode":"open"}',
};
const server = http.createServer((request, response) => {
  const url = request.url.split('?')[0];
  let status = 200;
  let body = routes[url] ?? '{}';
  if (mode === 'sign-in' && url === '/') {
    body = '<h1>Sign in required</h1>';
  } else if (mode === 'missing-config' && url === '/api/v4/server-config') {
    status = 404;
    body = '{"code":"not_found"}';
  } else if (mode === 'stale-ready' && url === '/api/ready') {
    body = '{"ok":true,"ready":true}';
  }
  response.writeHead(status, {
    'content-type': url === '/' ? 'text/html; charset=utf-8' : 'application/json',
  });
  response.end(body);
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

function smoke(port) {
  return spawnSync(script, [`http://127.0.0.1:${port}`], { encoding: 'utf8' });
}

async function runCase(mode) {
  const { child, port } = await startStub(mode);
  try {
    return smoke(port);
  } finally {
    child.kill();
  }
}

test('passes a complete application surface', async () => {
  const result = await runCase('good');
  assert.equal(result.status, 0, result.stdout + result.stderr);
  assert.match(result.stdout, /smoke gate passed/);
});

test('rejects a sign-in shell', async () => {
  const result = await runCase('sign-in');
  assert.equal(result.status, 1);
  assert.match(result.stdout, /login or unavailable shell/);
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
