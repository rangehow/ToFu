#!/usr/bin/env node
/**
 * Validate one unpublished Vite graph in a real Chromium page.
 *
 * Responsibility: load the production-minified entry from an explicit artifact
 * directory, provide bounded in-memory API fixtures, and require application
 * readiness plus conversation/folder bootstrap requests before publication.
 * No network, user storage, or running Tofu process is used.
 *
 * Speaks CDP directly in Node so the frontend build validates bundles in a
 * real Chromium instance without external driver wrappers.
 */

import { spawn } from 'node:child_process';
import { existsSync, readFileSync, readdirSync, statSync } from 'node:fs';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { homedir, tmpdir } from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const CANARY_ORIGIN = 'http://tofu-frontend-canary.test';
// No-progress window, not a total deadline: every request, console line,
// binding call or document mutation renews it.
const BOOT_TIMEOUT_MS = 20_000;
const MAX_ASSET_BYTES = 16 * 1024 * 1024;
// The build reports the canary's own message instead of a stack trace.
const EXIT_CHROMIUM_UNAVAILABLE = 69;

class ChromiumUnavailable extends Error {}

const CONTENT_TYPES = {
  '.js': 'text/javascript; charset=utf-8',
  '.mjs': 'text/javascript; charset=utf-8',
  '.css': 'text/css; charset=utf-8',
  '.json': 'application/json; charset=utf-8',
  '.html': 'text/html; charset=utf-8',
  '.svg': 'image/svg+xml',
  '.png': 'image/png',
  '.jpg': 'image/jpeg',
  '.jpeg': 'image/jpeg',
  '.gif': 'image/gif',
  '.webp': 'image/webp',
  '.woff': 'font/woff',
  '.woff2': 'font/woff2',
  '.ttf': 'font/ttf',
};

function contentType(file) {
  return CONTENT_TYPES[path.extname(file).toLowerCase()] || 'application/octet-stream';
}

export function chromiumCandidates({
  env = process.env,
  platform = process.platform,
  home = homedir(),
} = {}) {
  const isWin = platform === 'win32';
  const candidates = [];
  const configured = (env.TOFU_CHROMIUM || '').trim();
  if (configured) candidates.push(configured);
  const roots = [env.PLAYWRIGHT_BROWSERS_PATH, path.join(home, '.cache/ms-playwright')]
    .filter(Boolean);
  for (const root of roots) {
    let entries = [];
    try {
      entries = readdirSync(root, { withFileTypes: true });
    } catch {
      continue;
    }
    const versions = entries
      .filter((entry) => entry.isDirectory() && entry.name.startsWith('chromium_headless_shell-'))
      .map((entry) => entry.name)
      .sort((left, right) => {
        const a = Number(left.slice(left.lastIndexOf('-') + 1));
        const b = Number(right.slice(right.lastIndexOf('-') + 1));
        return b - a;
      });
    for (const version of versions) {
      const relatives = isWin
        ? [
          'chrome-headless-shell-win64/chrome-headless-shell.exe',
          'chrome-win64/chrome.exe',
        ]
        : [
          'chrome-headless-shell-linux64/chrome-headless-shell',
          'chrome-linux/headless_shell',
          'chrome-linux/chrome',
        ];
      for (const relative of relatives) {
        candidates.push(path.join(root, version, ...relative.split('/')));
      }
    }
  }
  for (const name of ['chrome-headless-shell', 'chromium', 'chromium-browser', 'google-chrome']) {
    for (const directory of (env.PATH || '').split(path.delimiter)) {
      if (!directory) continue;
      candidates.push(path.join(directory, name));
      if (isWin) candidates.push(path.join(directory, `${name}.exe`));
    }
  }
  if (isWin) {
    for (const base of [env['PROGRAMFILES(X86)'], env.PROGRAMFILES].filter(Boolean)) {
      candidates.push(path.join(base, 'Google', 'Chrome', 'Application', 'chrome.exe'));
      candidates.push(path.join(base, 'Microsoft', 'Edge', 'Application', 'msedge.exe'));
      candidates.push(path.join(base, 'Chromium', 'Application', 'chrome.exe'));
    }
    if (env.LOCALAPPDATA) {
      candidates.push(path.join(env.LOCALAPPDATA, 'Google', 'Chrome', 'Application', 'chrome.exe'));
    }
  }
  return candidates;
}

function resolveChromium() {
  for (const candidate of chromiumCandidates()) {
    if (existsSync(candidate) && statSync(candidate).isFile()) return candidate;
  }
  throw new ChromiumUnavailable(
    'no headless Chromium was found. Install one (Playwright cache) or set TOFU_CHROMIUM.',
  );
}

function safeFile(root, relative) {
  const candidate = path.resolve(root, decodeURIComponent(relative));
  const prefix = path.resolve(root) + path.sep;
  if (!candidate.startsWith(prefix)) {
    throw new Error(`canary asset escapes its root: ${relative}`);
  }
  let info;
  try {
    info = statSync(candidate);
  } catch {
    throw new Error(`canary asset is missing: ${relative}`);
  }
  if (!info.isFile()) throw new Error(`canary asset is missing: ${relative}`);
  if (info.size > MAX_ASSET_BYTES) {
    throw new Error(`canary asset exceeds ${MAX_ASSET_BYTES} bytes: ${relative}`);
  }
  return candidate;
}

function entryAssets(artifactDir, manifestPath = path.join(artifactDir, 'manifest.json')) {
  const resolved = path.resolve(manifestPath);
  if (!resolved.startsWith(path.resolve(artifactDir) + path.sep)) {
    throw new Error('canary manifest must stay inside its artifact directory');
  }
  const manifest = JSON.parse(readFileSync(resolved, 'utf8'));
  const row = manifest['frontend/src/main.ts'];
  const entry = row && typeof row === 'object' ? row.file : null;
  if (typeof entry !== 'string' || !entry.startsWith('assets/') || entry.split('/').includes('..')) {
    throw new Error('canary manifest has no safe frontend/src/main.ts entry');
  }
  safeFile(artifactDir, entry);
  const sheets = new Set();
  const seen = new Set();
  function visit(key) {
    if (seen.has(key)) return;
    seen.add(key);
    const owner = manifest[key];
    for (const dep of owner.imports || []) visit(dep);
    for (const file of owner.css || []) {
      if (!/^assets\/[\w.-]+\.css$/.test(file)) throw new Error(`unsafe canary stylesheet: ${file}`);
      safeFile(artifactDir, file);
      sheets.add(file);
    }
  }
  visit('frontend/src/main.ts');
  return { entry, sheets };
}

function shell(entry, sheets) {
  const source = readFileSync(path.join(ROOT, 'index.html'), 'utf8');
  const marker = '<!-- TOFU_APP_ASSETS -->';
  if (source.split(marker).length !== 2) {
    throw new Error('application shell must contain one asset marker');
  }
  const boot = '<script type="application/json" id="tofu-boot-config">'
    + '{"entry":"main","uiLanguageHint":"en","viteBase":"static/vite/",'
    + '"transportProfile":"canary"}</script>\n'
    + [...sheets].map(file => `<link rel="stylesheet" href="/static/vite/${file}">`).join('\n')
    + `<script type="module" src="/static/vite/${entry}"></script>`;
  return source.replace(marker, boot);
}

function apiPayload(requestPath) {
  if (requestPath.endsWith('/conversations')) {
    return { ok: true, items: [], page: { totalCount: 0, hasMore: false, nextCursor: null } };
  }
  if (requestPath.endsWith('/users/me')) return { ok: true, id: 1, userId: 1 };
  if (requestPath.endsWith('/health')) return { ok: true, storage: { ready: true } };
  if (requestPath.endsWith('/features')) {
    return { ok: true, debug_mode: false };
  }
  if (requestPath.endsWith('/router/owner-delegation')) {
    return {
      ok: true,
      active: true,
      grant: {
        version: 1, owner: 1, state: 'granted', revision: 1, coverage: 'full',
        scopes: ['restart', 'conversation_control', 'owner_settings', 'project_lifecycle',
          'project_repair', 'scheduler', 'lead_authority'],
        grantee: null, grantedAt: null, grantedBy: null, assurance: null,
        revokedAt: null, revokedBy: null, updatedAt: null,
      },
      router: { conversationId: '', revision: 0, availability: 'unbound' },
      actions: [],
    };
  }
  return { ok: true, items: [] };
}

function apiBody(requestPath) {
  const payload = apiPayload(requestPath);
  return requestPath.startsWith('/api/v4/')
    ? JSON.stringify({ data: payload, meta: { requestId: 'canary' } })
    : JSON.stringify(payload);
}

class Cdp {
  constructor(socket) {
    this.socket = socket;
    this.nextId = 1;
    this.pending = new Map();
    this.listeners = new Set();
    socket.addEventListener('message', (event) => {
      const message = JSON.parse(String(event.data));
      if (message.id && this.pending.has(message.id)) {
        const { resolve, reject } = this.pending.get(message.id);
        this.pending.delete(message.id);
        if (message.error) reject(new Error(`${message.error.message} (${message.error.code})`));
        else resolve(message.result);
        return;
      }
      for (const listener of this.listeners) listener(message);
    });
  }

  send(method, params = {}, sessionId) {
    const id = this.nextId++;
    const payload = { id, method, params };
    if (sessionId) payload.sessionId = sessionId;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      this.socket.send(JSON.stringify(payload));
    });
  }

  on(listener) {
    this.listeners.add(listener);
  }

  close() {
    this.socket.close();
  }
}

function connect(url) {
  return new Promise((resolve, reject) => {
    const socket = new WebSocket(url);
    socket.addEventListener('open', () => resolve(new Cdp(socket)));
    socket.addEventListener('error', () => reject(new Error('Chromium CDP connection failed')));
  });
}

function mountinfoHasRwTmpfs(mountinfo, targetPath) {
  const normalized = path.resolve(targetPath);
  let bestLen = 0;
  let bestOk = false;
  for (const line of mountinfo.split('\n')) {
    const sep = line.indexOf(' - ');
    if (sep < 0) continue;
    const pre = line.slice(0, sep).split(' ');
    const post = line.slice(sep + 3).split(' ');
    if (pre.length < 6 || post.length < 1) continue;
    const mountPoint = pre[4].replace(/\\040/g, ' ');
    const mountOpts = pre[5].split(',');
    const fsType = post[0];
    const matches = normalized === mountPoint
      || (mountPoint === '/' ? normalized.startsWith('/') : normalized.startsWith(`${mountPoint}/`));
    if (matches && mountPoint.length >= bestLen) {
      bestLen = mountPoint.length;
      bestOk = fsType === 'tmpfs' && mountOpts.includes('rw');
    }
  }
  return bestOk;
}

/**
 * Scratch roots in preference order: a rw tmpfs, then the OS temp dir. A
 * candidate can pass the mountinfo test and still refuse the write (this
 * sandbox only admits the workspace), so the caller tries each in turn instead
 * of failing the whole build on the first refusal.
 */
export function canaryScratchRoots() {
  const roots = [];
  if (process.platform === 'linux') {
    try {
      const mountinfo = readFileSync('/proc/self/mountinfo', 'utf8');
      for (const candidate of [process.env.XDG_RUNTIME_DIR, '/dev/shm']) {
        if (candidate && existsSync(candidate) && mountinfoHasRwTmpfs(mountinfo, candidate)) {
          roots.push(candidate);
        }
      }
    } catch {
      // Fall back to OS tmpdir when /proc/self/mountinfo is unavailable.
    }
  }
  const fallback = tmpdir();
  if (!roots.includes(fallback)) roots.push(fallback);
  return roots;
}

/** First candidate, for callers that only ask which tmpfs wins. */
export function canaryScratchRoot() {
  return canaryScratchRoots()[0];
}

/** Create the Chromium profile under the first root that accepts a write. */
export async function canaryScratchProfile({
  roots = canaryScratchRoots(),
  makeTemp = mkdtemp,
} = {}) {
  const refused = [];
  for (const root of roots) {
    try {
      return await makeTemp(path.join(root, 'tofu-canary-'));
    } catch (error) {
      if (!['EACCES', 'EPERM', 'EROFS', 'ENOENT'].includes(error?.code)) throw error;
      refused.push(`${root} (${error.code})`);
    }
  }
  throw new ChromiumUnavailable(
    `no writable scratch directory for the Chromium profile: ${refused.join(', ')}`);
}

function launch(executable) {
  return new Promise(async (resolve, reject) => {
    const profile = await canaryScratchProfile();
    const child = spawn(executable, [
      '--no-sandbox',
      '--disable-dev-shm-usage',
      '--disable-gpu',
      '--remote-debugging-port=0',
      `--user-data-dir=${profile}`,
      'about:blank',
    ], { stdio: ['ignore', 'ignore', 'pipe'] });
    let stderr = '';
    let settled = false;
    let launchTimer = null;
    const finish = (error, value) => {
      if (settled) return;
      settled = true;
      if (launchTimer) clearTimeout(launchTimer);
      if (error) {
        child.kill('SIGKILL');
        rm(profile, { recursive: true, force: true }).catch(() => {});
        reject(error);
      } else {
        resolve({ child, profile, ...value });
      }
    };
    child.once('error', (error) => finish(new ChromiumUnavailable(`cannot start Chromium: ${error.message}`)));
    child.once('exit', (code) => finish(new ChromiumUnavailable(
      `Chromium exited before the canary could attach (code=${code})`)));
    child.stderr.on('data', (chunk) => {
      stderr += String(chunk);
      const match = stderr.match(/DevTools listening on (ws:\/\/\S+)/);
      if (match) finish(null, { ws: match[1] });
    });
    launchTimer = setTimeout(
      () => finish(new ChromiumUnavailable('Chromium did not expose a CDP endpoint')),
      20_000,
    );
  });
}

const INIT_SCRIPT = `
  window.__tofuCanary = { ready: false, unhandled: [] };
  window.addEventListener('tofu:app-ready', () => {
    window.__tofuCanary.ready = true;
    if (window.__tofuCanaryReady) window.__tofuCanaryReady('ready');
  });
  window.addEventListener('error', (event) => {
    window.__tofuCanary.unhandled.push(String(event.error || event.message));
  });
  window.addEventListener('unhandledrejection', (event) => {
    window.__tofuCanary.unhandled.push(String(event.reason));
  });
  if (window.MutationObserver) {
    const observer = new MutationObserver(() => {
      if (window.__tofuCanaryProgress) window.__tofuCanaryProgress('mutation');
    });
    const observeDocument = () => {
      if (document.documentElement) {
        observer.observe(document.documentElement, {
          childList: true, subtree: true, attributes: true, characterData: true,
        });
      } else if (!window.__tofuCanary.ready) {
        setTimeout(observeDocument, 25);
      }
    };
    observeDocument();
  }
  if (window.fetch) {
    const originalFetch = window.fetch.bind(window);
    window.fetch = (...args) => {
      if (window.__tofuCanaryProgress) window.__tofuCanaryProgress('fetch-start');
      return originalFetch(...args).then(
        (response) => { if (window.__tofuCanaryProgress) window.__tofuCanaryProgress('fetch-end'); return response; },
        (error) => { if (window.__tofuCanaryProgress) window.__tofuCanaryProgress('fetch-error'); throw error; });
    };
  }
`;

async function runCanary(artifactDir, manifestPath) {
  artifactDir = path.resolve(artifactDir);
  const { entry, sheets } = entryAssets(artifactDir, manifestPath);
  const document = shell(entry, sheets);
  const executable = resolveChromium();
  const launched = await launch(executable);
  const cdp = await connect(launched.ws);

  const observed = { conversations: false, folders: false };
  const pageErrors = [];
  const fatalConsole = [];
  const progress = { count: 0 };
  const ready = { value: false };
  let bootSignal = null;
  const notifyBoot = () => {
    if (bootSignal) bootSignal();
  };

  try {
    const { targetId } = await cdp.send('Target.createTarget', { url: 'about:blank' });
    const { sessionId } = await cdp.send('Target.attachToTarget', { targetId, flatten: true });
    cdp.on((message) => {
      if (message.sessionId !== sessionId) return;
      if (message.method === 'Runtime.bindingCalled') {
        progress.count += 1;
        if (message.params.name === '__tofuCanaryReady') ready.value = true;
        notifyBoot();
        return;
      }
      if (message.method === 'Runtime.exceptionThrown') {
        const details = message.params.exceptionDetails;
        pageErrors.push(details.exception?.description || details.text || 'exception');
        notifyBoot();
        return;
      }
      if (message.method === 'Runtime.consoleAPICalled') {
        progress.count += 1;
        if (message.params.type === 'error') {
          const text = (message.params.args || [])
            .map((arg) => arg.value ?? arg.description ?? '')
            .join(' ');
          if (text.includes('[boot]') || text.includes('[main.js]')) fatalConsole.push(text);
        }
        notifyBoot();
        return;
      }
      if (message.method === 'Fetch.requestPaused') {
        progress.count += 1;
        const { requestId, request } = message.params;
        // Start fulfill before notifying so observed.{conversations,folders}
        // flip synchronously (before its first await) ahead of awaitBoot's check.
        void fulfill(cdp, sessionId, requestId, request, artifactDir, document, observed);
        notifyBoot();
      }
    });

    await cdp.send('Page.enable', {}, sessionId);
    await cdp.send('Runtime.enable', {}, sessionId);
    await cdp.send('Runtime.addBinding', { name: '__tofuCanaryProgress' }, sessionId);
    await cdp.send('Runtime.addBinding', { name: '__tofuCanaryReady' }, sessionId);
    await cdp.send('Page.addScriptToEvaluateOnNewDocument', { source: INIT_SCRIPT }, sessionId);
    await cdp.send('Fetch.enable', { patterns: [{ urlPattern: '*', requestStage: 'Request' }] }, sessionId);
    await cdp.send('Page.navigate', { url: `${CANARY_ORIGIN}/` }, sessionId);

    await awaitBoot(progress, pageErrors, fatalConsole, ready, observed, (fn) => { bootSignal = fn; });
    if (ready.value && observed.conversations && observed.folders) {
      await new Promise((resolve) => setTimeout(resolve, 250));
    }
    const evaluated = await cdp.send('Runtime.evaluate', {
      expression: `({ unhandled: window.__tofuCanary.unhandled,
        standalone: !!document.querySelector('link[rel="stylesheet"][href^="static/styles"], link[rel="stylesheet"][href^="static/project-integration"]'),
        styled: !!getComputedStyle(document.documentElement).getPropertyValue('--control-h-md').trim() })`,
      returnByValue: true,
    }, sessionId);
    const { unhandled = [], standalone, styled } = evaluated.result?.value || {};

    const failures = [];
    if (standalone) failures.push('main shell used an unversioned stylesheet outside the Vite graph');
    if (!styled) failures.push('main manifest did not apply critical application styles');
    if (!observed.conversations) failures.push('conversation catalog request was not issued');
    if (!observed.folders) failures.push('folder catalog request was not issued');
    if (pageErrors.length) failures.push(`page errors: ${pageErrors.slice(0, 3).join(' | ')}`);
    if (fatalConsole.length) failures.push(`fatal console errors: ${fatalConsole.slice(0, 3).join(' | ')}`);
    if (unhandled.length) failures.push(`unhandled browser errors: ${unhandled.slice(0, 3).join(' | ')}`);
    if (failures.length) throw new Error(`frontend bundle canary failed: ${failures.join('; ')}`);
    process.stdout.write(`frontend bundle canary: OK (${entry})\n`);
  } finally {
    cdp.close();
    launched.child.kill('SIGKILL');
    await rm(launched.profile, { recursive: true, force: true }).catch(() => {});
  }
}

export function awaitBoot(
  progress,
  pageErrors,
  fatalConsole,
  ready,
  observed,
  setSignal,
  timeoutMs = BOOT_TIMEOUT_MS,
) {
  return new Promise((resolve, reject) => {
    let seen = progress.count;
    let settled = false;
    let timer = null;
    const finish = (error) => {
      if (settled) return;
      settled = true;
      setSignal(null);
      if (timer) clearTimeout(timer);
      if (error) reject(error);
      else resolve();
    };
    const armWatchdog = () => {
      if (timer) clearTimeout(timer);
      timer = setTimeout(() => {
        if (ready.value) {
          finish(null);
          return;
        }
        finish(new Error(
          `frontend bundle canary made no progress for ${timeoutMs / 1000}s; `
          + `page errors=${JSON.stringify(pageErrors.slice(0, 3))}, `
          + `console errors=${JSON.stringify(fatalConsole.slice(0, 3))}`,
        ));
      }, timeoutMs);
    };
    const check = () => {
      if (pageErrors.length || fatalConsole.length
          || (ready.value && observed.conversations && observed.folders)) {
        finish(null);
        return;
      }
      if (progress.count !== seen) {
        seen = progress.count;
        armWatchdog();
      }
    };
    setSignal(check);
    armWatchdog();
    check();
  });
}

async function fulfill(cdp, sessionId, requestId, request, artifactDir, document, observed) {
  const url = new URL(request.url);
  const requestPath = url.pathname;
  let code = 200;
  let body;
  let type = 'application/octet-stream';
  try {
    if (requestPath === '/') {
      body = Buffer.from(document);
      type = 'text/html; charset=utf-8';
    } else if (requestPath.startsWith('/static/vite/')) {
      const target = safeFile(artifactDir, requestPath.slice('/static/vite/'.length));
      body = await readFile(target);
      type = contentType(target);
    } else if (requestPath.startsWith('/static/')) {
      const target = safeFile(path.join(ROOT, 'static'), requestPath.slice('/static/'.length));
      body = await readFile(target);
      type = contentType(target);
    } else if (requestPath.startsWith('/api/')) {
      if (requestPath.endsWith('/conversations')) observed.conversations = true;
      else if (requestPath.endsWith('/folders')) observed.folders = true;
      body = Buffer.from(apiBody(requestPath));
      type = 'application/json; charset=utf-8';
    } else {
      code = 204;
      body = Buffer.alloc(0);
    }
  } catch (error) {
    code = 500;
    body = Buffer.from(String(error.message || error));
    type = 'text/plain; charset=utf-8';
  }
  try {
    await cdp.send('Fetch.fulfillRequest', {
      requestId,
      responseCode: code,
      responseHeaders: [
        { name: 'content-type', value: type },
        { name: 'cache-control', value: 'no-store' },
      ],
      body: body.toString('base64'),
    }, sessionId);
  } catch {
    // The target may have closed while a request was in flight.
  }
}

function parseArgs(argv) {
  const options = {};
  for (let index = 0; index < argv.length; index += 1) {
    const argument = argv[index];
    if (argument === '--artifact-dir' || argument === '--manifest') {
      options[argument.slice(2)] = argv[index + 1];
      index += 1;
    } else {
      throw new Error(`unknown option: ${argument}`);
    }
  }
  if (!options['artifact-dir']) throw new Error('--artifact-dir is required');
  return options;
}

const invokedPath = process.argv[1]
  ? new URL(`file://${path.resolve(process.argv[1])}`).href
  : '';
if (invokedPath === import.meta.url) {
  try {
    const options = parseArgs(process.argv.slice(2));
    await runCanary(options['artifact-dir'], options.manifest);
  } catch (error) {
    if (error instanceof ChromiumUnavailable) {
      process.stderr.write(`frontend bundle canary cannot run: ${error.message}\n`);
      process.exit(EXIT_CHROMIUM_UNAVAILABLE);
    }
    process.stderr.write(`${error.message || error}\n`);
    process.exit(1);
  }
}
