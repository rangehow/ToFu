// The release script must verify the digest actually serving, run the smoke
// gate, and roll `current` back to the previous release when the new shell is
// broken. A stub manager/server reads the release symlink and reports the
// digest of the binary it points at, so the test exercises the real script.
const { test } = require('node:test');
const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawn, spawnSync } = require('node:child_process');

const project = path.resolve(__dirname, '..');
const releaseScript = path.join(project, 'scripts', 'release_server.sh');

const stub = String.raw`
const http = require('node:http');
const fs = require('node:fs');
const path = require('node:path');
const crypto = require('node:crypto');
const root = process.env.RELEASE_ROOT;
const newSha = process.env.NEW_SHA;
function currentTarget() {
  try { return fs.realpathSync(path.join(root, 'current')); } catch { return ''; }
}
function currentSha() {
  try {
    const bytes = fs.readFileSync(path.join(currentTarget(), 'tofu-server'));
    return crypto.createHash('sha256').update(bytes).digest('hex');
  } catch { return ''; }
}
const routes = {
  '/api/ready': '{"ok":true,"ready":true,"checks":{"shell":{"ok":true}}}',
  '/api/v4/server-config': '{"data":{"presets":{}}}',
  '/api/v4/model-routing': '{"data":{"model_routing":{}}}',
  '/api/v4/auth/mode': '{"mode":"open"}',
};
const server = http.createServer((request, response) => {
  const url = request.url.split('?')[0];
  if (url === '/api/health') {
    response.writeHead(200, {'content-type': 'application/json'});
    response.end(JSON.stringify({ok: true, codeFingerprint: {digest: currentSha()}}));
    return;
  }
  if (url === '/restart') {
    response.writeHead(200, {'content-type': 'application/json'});
    response.end('{}');
    return;
  }
  const broken = process.env.BROKEN === '1' && currentTarget().endsWith('/' + newSha);
  if (broken && url === '/') {
    response.writeHead(200, {'content-type': 'text/html; charset=utf-8'});
    response.end('<h1>Sign in required</h1>');
    return;
  }
  response.writeHead(200, {
    'content-type': url === '/' ? 'text/html; charset=utf-8' : 'application/json',
  });
  response.end(url === '/'
    ? '<script type="module" src="static/vite/assets/main-abc.js"></script>'
    : (routes[url] ?? '{}'));
});
server.listen(0, '127.0.0.1', () => console.log('PORT=' + server.address().port));
`;

function sha256(file) {
  return crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex');
}

function writeBinary(file, content) {
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, content);
  fs.chmodSync(file, 0o755);
}

function startStub(root, newSha, broken) {
  return new Promise((resolve, reject) => {
    const child = spawn(process.execPath, ['-e', stub], {
      env: { ...process.env, RELEASE_ROOT: root, NEW_SHA: newSha, BROKEN: broken ? '1' : '0' },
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

function publishFixture(label) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), `tofu-release-${label}-`));
  const previous = path.join(root, 'previous-release');
  writeBinary(path.join(previous, 'tofu-server'), '#!/bin/sh\nexit 0\n# previous\n');
  fs.symlinkSync(previous, path.join(root, 'current'));
  const candidate = path.join(root, 'candidate-tofu-server');
  writeBinary(candidate, `#!/bin/sh\nexit 0\n# ${label}\n`);
  const manager = path.join(root, 'candidate-tofu-manager');
  writeBinary(manager, `#!/bin/sh\nexit 0\n# manager ${label}\n`);
  return {
    root,
    previous,
    candidate,
    manager,
    sha: sha256(candidate),
    managerSha: sha256(manager),
  };
}

function deploy(fixture, port) {
  return spawnSync(releaseScript, [
    fixture.candidate,
    '--release-root', fixture.root,
    '--project', project,
    '--supervisor', `http://127.0.0.1:${port}`,
    '--server', `http://127.0.0.1:${port}`,
    '--source-revision', 'test-revision',
    '--manager', fixture.manager,
  ], { encoding: 'utf8' });
}

test('publishes a working release and leaves current on it', async () => {
  const fixture = publishFixture('good');
  const { child, port } = await startStub(fixture.root, fixture.sha, false);
  try {
    const result = deploy(fixture, port);
    assert.equal(result.status, 0, result.stdout + result.stderr);
    assert.match(result.stdout, /deployed and smoke-verified/);
    assert.equal(fs.realpathSync(path.join(fixture.root, 'current')),
      fs.realpathSync(path.join(fixture.root, fixture.sha)));
    const manifest = JSON.parse(fs.readFileSync(
      path.join(fixture.root, fixture.sha, 'manifest.json'), 'utf8'));
    assert.equal(manifest.sha256, fixture.sha);
    assert.equal(manifest.managerSha256, fixture.managerSha);
    assert.equal(manifest.sourceRevision, 'test-revision');
    assert.equal(fs.realpathSync(path.join(fixture.root, 'manager-current')),
      fs.realpathSync(path.join(fixture.root, 'manager', fixture.managerSha)));
  } finally {
    child.kill();
    fs.rmSync(fixture.root, { recursive: true, force: true });
  }
});

test('rolls current back when the published shell is broken', async () => {
  const fixture = publishFixture('broken');
  const { child, port } = await startStub(fixture.root, fixture.sha, true);
  try {
    const result = deploy(fixture, port);
    assert.equal(result.status, 1, result.stdout + result.stderr);
    assert.match(result.stdout, /smoke gate failed; rolling back/);
    assert.equal(fs.realpathSync(path.join(fixture.root, 'current')),
      fs.realpathSync(fixture.previous));
  } finally {
    child.kill();
    fs.rmSync(fixture.root, { recursive: true, force: true });
  }
});
