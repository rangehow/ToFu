#!/usr/bin/env node
/**
 * Tofu UI Lab — Pure-Node CDP Visual & Structural Audit Harness.
 *
 * Responsibility: serve the repository read-only on an ephemeral loopback port,
 * render `designs/ui-lab/index.html` across themes (`tofu`, `dark`, `light`) and
 * viewports (desktop 1440×900 + mobile 390×844) via headless Chromium CDP,
 * capture PNG screenshots, execute `window.__tofuLabInspect()`, and emit
 * machine-readable `audit.json` plus architecture CSS/provenance telemetry.
 *
 * Zero Python dependencies; mirrors `scripts/frontend_bundle_canary.mjs` Chromium
 * discovery so every LLM and CI check can inspect rendered UI in ~5–10 seconds.
 *
 * Usage:
 *   node scripts/ui_lab_audit.mjs [--scenes a,b] [--themes tofu,dark,light] \
 *     [--lang zh|en] [--out <dir>] [--fail-on-warnings] [--skip-mobile]
 */

import { spawn } from 'node:child_process';
import { existsSync, readdirSync, readFileSync, statSync } from 'node:fs';
import { mkdir, readFile, writeFile } from 'node:fs/promises';
import http from 'node:http';
import { homedir, tmpdir } from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

// A screenshot of the shell alone must not count as a dialog or paper audit.
const REQUIRED_PROBES = {
  'shell-welcome': ['composer-box'],
  'shell-active': ['active-reply', 'composer-box'],
  'agent-harness': ['approval-card', 'guidance-card'],
  'harness-execution': ['bdiff-block', 'tool-search-name'],
  'command-palette': ['cmd-palette-dialog', 'cmd-palette-active-item'],
  'shortcuts-help': ['sh-dialog', 'sh-title'],
  'resource-hub': ['resource-hub-card', 'resource-hub-search'],
  settings: ['settings-panel', 'settings-language', 'settings-save'],
  onboarding: ['onboarding-modal', 'onboarding-skip'],
  'modals-parity': ['memory-modal', 'memory-title', 'modal-primary-btn'],
  'paper-empty': ['paper-search'],
  'paper-progress': ['paper-quote', 'paper-falsifier'],
  'desktop-enabled': ['desktop-revoke'],
  'desktop-uncertain': ['desktop-revoke'],
  'world-empty': ['world-empty'],
};
const DEFAULT_SCENES = Object.keys(REQUIRED_PROBES);
const DESKTOP_CONSENT = new Set(['desktop-enabled', 'desktop-uncertain']);
const MOBILE_SCENES = new Set(['shell-welcome', 'shell-active', 'agent-harness', 'harness-execution', 'resource-hub', 'settings', 'onboarding', 'modals-parity', 'paper-progress', ...DESKTOP_CONSENT]);
const DEFAULT_THEMES = ['tofu', 'dark', 'light'];

const CONTENT_TYPES = {
  '.html': 'text/html; charset=utf-8',
  '.css': 'text/css; charset=utf-8',
  '.js': 'text/javascript; charset=utf-8',
  '.mjs': 'text/javascript; charset=utf-8',
  '.json': 'application/json; charset=utf-8',
  '.svg': 'image/svg+xml',
  '.png': 'image/png',
  '.jpg': 'image/jpeg',
  '.jpeg': 'image/jpeg',
  '.webp': 'image/webp',
  '.woff': 'font/woff',
  '.woff2': 'font/woff2',
  '.ttf': 'font/ttf',
};

function parseArgs(argv) {
  const opts = {
    scenes: DEFAULT_SCENES,
    themes: DEFAULT_THEMES,
    lang: 'zh',
    out: path.join(tmpdir(), 'tofu-ui-lab-audit'),
    failOnWarnings: false,
    skipMobile: false,
    compare: null,
  };
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === '--scenes' && argv[i + 1]) {
      opts.scenes = argv[++i].split(',').map((s) => s.trim()).filter(Boolean);
    } else if (arg === '--themes' && argv[i + 1]) {
      opts.themes = argv[++i].split(',').map((s) => s.trim()).filter(Boolean);
    } else if (arg === '--lang' && argv[i + 1]) {
      opts.lang = argv[++i].trim();
    } else if (arg === '--out' && argv[i + 1]) {
      opts.out = path.resolve(argv[++i]);
    } else if (arg === '--compare' && argv[i + 1]) {
      opts.compare = path.resolve(argv[++i]);
    } else if (arg === '--fail-on-warnings') {
      opts.failOnWarnings = true;
    } else if (arg === '--skip-mobile') {
      opts.skipMobile = true;
    }
  }
  return opts;
}

function resolveChromium() {
  const candidates = [];
  const configured = (process.env.TOFU_CHROMIUM || '').trim();
  if (configured) candidates.push(configured);
  const roots = [process.env.PLAYWRIGHT_BROWSERS_PATH, path.join(homedir(), '.cache/ms-playwright')].filter(Boolean);
  for (const root of roots) {
    let entries = [];
    try { entries = readdirSync(root, { withFileTypes: true }); } catch { continue; }
    const versions = entries
      .filter((e) => e.isDirectory() && e.name.startsWith('chromium_headless_shell-'))
      .map((e) => e.name)
      .sort((a, b) => Number(b.slice(b.lastIndexOf('-') + 1)) - Number(a.slice(a.lastIndexOf('-') + 1)));
    for (const v of versions) {
      for (const rel of [
        'chrome-headless-shell-linux64/chrome-headless-shell',
        'chrome-linux/headless_shell',
        'chrome-linux/chrome',
      ]) {
        candidates.push(path.join(root, v, rel));
      }
    }
  }
  for (const name of ['chrome-headless-shell', 'chromium', 'chromium-browser', 'google-chrome']) {
    for (const dir of (process.env.PATH || '').split(path.delimiter)) {
      if (dir) candidates.push(path.join(dir, name));
    }
  }
  for (const candidate of candidates) {
    if (existsSync(candidate) && statSync(candidate).isFile()) return candidate;
  }
  throw new Error('No headless Chromium found. Set TOFU_CHROMIUM or install Playwright chromium_headless_shell.');
}

// Reuse the production TS components. This in-memory build needs neither a
// running backend nor a previously published frontend bundle.
async function buildSurfaces() {
  const { build } = await import('vite');
  const result = await build({
    configFile: false,
    root: ROOT,
    publicDir: false,
    logLevel: 'error',
    build: {
      write: false,
      minify: false,
      lib: { entry: 'designs/ui-lab/surfaces.js', formats: ['es'], fileName: () => 'surfaces.js' },
    },
  });
  return new Map([result].flat().flatMap(({ output }) => output
    .filter(file => file.type === 'chunk')
    .map(file => ['designs/ui-lab/' + file.fileName, file.code])));
}

function startStaticServer(modules) {
  return new Promise((resolve) => {
    const server = http.createServer(async (req, res) => {
      try {
        const u = new URL(req.url || '/', 'http://127.0.0.1');
        let rel = decodeURIComponent(u.pathname).replace(/^\/+/, '');
        if (!rel) rel = 'designs/ui-lab/index.html';
        const full = path.resolve(ROOT, rel);
        if (!full.startsWith(ROOT + path.sep) && full !== ROOT) {
          res.writeHead(403);
          res.end('Forbidden');
          return;
        }
        const data = modules.get(rel) ?? await readFile(full);
        const ext = path.extname(full).toLowerCase();
        res.writeHead(200, { 'Content-Type': CONTENT_TYPES[ext] || 'application/octet-stream' });
        res.end(data);
      } catch {
        res.writeHead(404);
        res.end('Not found');
      }
    });
    server.listen(0, '127.0.0.1', () => {
      const addr = server.address();
      resolve({ server, port: typeof addr === 'object' && addr ? addr.port : 0 });
    });
  });
}

async function waitForDevTools(port) {
  for (let i = 0; i < 80; i++) {
    try {
      const r = await fetch(`http://127.0.0.1:${port}/json/list`);
      const list = await r.json();
      const page = list.find((t) => t.type === 'page');
      if (page?.webSocketDebuggerUrl) return page.webSocketDebuggerUrl;
    } catch { /* retry */ }
    await new Promise((r) => setTimeout(r, 120));
  }
  throw new Error('Timed out waiting for headless Chromium CDP endpoint');
}

class CdpClient {
  constructor(wsUrl) {
    this.ws = new WebSocket(wsUrl);
    this.nextId = 0;
    this.pending = new Map();
    this.ready = new Promise((resolve, reject) => {
      this.ws.addEventListener('open', resolve);
      this.ws.addEventListener('error', reject);
    });
    this.ws.addEventListener('message', (event) => {
      const msg = JSON.parse(String(event.data));
      if (msg.id && this.pending.has(msg.id)) {
        const { resolve, reject } = this.pending.get(msg.id);
        this.pending.delete(msg.id);
        if (msg.error) reject(new Error(msg.error.message || 'CDP error'));
        else resolve(msg.result);
      }
    });
  }

  async send(method, params = {}) {
    await this.ready;
    const id = ++this.nextId;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      this.ws.send(JSON.stringify({ id, method, params }));
    });
  }

  close() {
    try { this.ws.close(); } catch { /* ignore */ }
  }
}

function collectArchitectureTelemetry() {
  const stylesPath = path.join(ROOT, 'static/styles.css');
  const runtimePath = path.join(ROOT, 'frontend/src/runtime/app-runtime.js');
  const appManifest = JSON.parse(readFileSync(path.join(ROOT, 'frontend/src/styles/application/manifest.json'), 'utf8'));
  const settingsRoot = path.join(ROOT, 'frontend/src/styles/settings');
  const settingsManifest = JSON.parse(readFileSync(path.join(settingsRoot, 'manifest.json'), 'utf8'));
  const stylesText = existsSync(stylesPath) ? readFileSync(stylesPath, 'utf8') : '';
  const settingsText = (settingsManifest.sections || [])
    .map((sec) => {
      const p = path.join(settingsRoot, sec.path);
      return existsSync(p) ? readFileSync(p, 'utf8') : '';
    })
    .join('');
  const appCssSize = existsSync(stylesPath) ? statSync(stylesPath).size : 0;
  const settingsCssSize = Buffer.byteLength(settingsText, 'utf8');
  const runtimeSize = existsSync(runtimePath) ? statSync(runtimePath).size : 0;
  const themeOverrides = (stylesText.match(/\[data-theme=/g) || []).length;
  const importantCount = (stylesText.match(/!important/g) || []).length + (settingsText.match(/!important/g) || []).length;
  const legacyShaCount = [...(appManifest.sections || []), ...(appManifest.deferredSections || [])]
    .filter((s) => typeof s === 'object' && s && s.legacyTokenSha256).length;
  return {
    stylesBytes: appCssSize,
    stylesBudgetBytes: 1_500_000,
    stylesBudgetPct: Number(((appCssSize / 1_500_000) * 100).toFixed(2)),
    settingsBytes: settingsCssSize,
    settingsBudgetBytes: 300_000,
    settingsBudgetPct: Number(((settingsCssSize / 300_000) * 100).toFixed(2)),
    appRuntimeBytes: runtimeSize,
    dataThemeSelectors: themeOverrides,
    importantCount,
    legacyTokenSha256Files: legacyShaCount,
  };
}

async function waitForLabReady(cdp) {
  for (let i = 0; i < 60; i++) {
    const res = await cdp.send('Runtime.evaluate', {
      expression: `document.body?.dataset?.labReady === '1' && typeof window.__tofuLabInspect === 'function'`,
      returnByValue: true,
    });
    if (res.result?.value === true) return;
    await new Promise((r) => setTimeout(r, 100));
  }
  throw new Error('Timed out waiting for UI Lab scene to become ready');
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  await mkdir(opts.out, { recursive: true });
  const chromium = resolveChromium();
  const dynamic = opts.scenes.some(scene =>
    DESKTOP_CONSENT.has(scene) || ['modals-parity', 'paper-progress', 'settings', 'settings-subpanels'].includes(scene));
  const { server, port: staticPort } = await startStaticServer(dynamic ? await buildSurfaces() : new Map());
  const cdpPort = 9400 + Math.floor(Math.random() * 500);
  const chrome = spawn(chromium, [
    `--remote-debugging-port=${cdpPort}`,
    '--no-sandbox',
    '--disable-gpu',
    '--disable-dev-shm-usage',
    '--window-size=1440,900',
    'about:blank',
  ], { stdio: 'ignore' });

  const results = [];
  let totalWarnings = 0;
  try {
    const wsUrl = await waitForDevTools(cdpPort);
    const cdp = new CdpClient(wsUrl);
    await cdp.send('Page.enable');
    await cdp.send('Runtime.enable');

    const jobs = [];
    for (const scene of opts.scenes) {
      for (const theme of opts.themes) {
        jobs.push({ scene, theme, viewport: 'desktop', width: 1440, height: 900, mobile: false });
      }
      if (!opts.skipMobile && MOBILE_SCENES.has(scene)) {
        jobs.push({ scene, theme: 'tofu', viewport: 'mobile', width: 390, height: 844, mobile: true });
        jobs.push({ scene, theme: 'dark', viewport: 'mobile', width: 390, height: 844, mobile: true });
      }
    }

    for (const job of jobs) {
      const slug = `${job.scene}--${job.theme}--${job.viewport}`;
      await cdp.send('Emulation.setDeviceMetricsOverride', {
        width: job.width,
        height: job.height,
        deviceScaleFactor: 1,
        mobile: job.mobile,
      });
      const url = `http://127.0.0.1:${staticPort}/designs/ui-lab/index.html?scene=${encodeURIComponent(job.scene)}&theme=${encodeURIComponent(job.theme)}&lang=${encodeURIComponent(opts.lang)}`;
      await cdp.send('Page.navigate', { url });
      await waitForLabReady(cdp);
      // Let webfonts & transitions settle briefly
      await new Promise((r) => setTimeout(r, 200));

      const evalRes = await cdp.send('Runtime.evaluate', {
        expression: 'JSON.stringify(window.__tofuLabInspect())',
        returnByValue: true,
      });
      const report = JSON.parse(String(evalRes.result?.value || '{}'));
      const { data } = await cdp.send('Page.captureScreenshot', { format: 'png' });
      const pngPath = path.join(opts.out, `${slug}.png`);
      await writeFile(pngPath, Buffer.from(data, 'base64'));

      const warnings = [...(report.warnings || [])];
      if (report.scene !== job.scene || report.theme !== job.theme) {
        throw new Error(`Expected ${slug}, received ${report.scene} / ${report.theme}`);
      }
      const visible = new Set(report.elements.map(el => el.name));
      if (DESKTOP_CONSENT.has(job.scene) && visible.has('desktop-revoke')) {
        const { x, y, w, h } = report.elements.find(el => el.name === 'desktop-revoke').rect;
        const expected = job.scene === 'desktop-enabled' ? 'true' : 'mixed';
        const state = async () => (await cdp.send('Runtime.evaluate', {
          expression: `document.querySelector('#desktopControlNotice').hidden + '/' +
            ['desktopToggle','mobileDesktop'].map(id => document.getElementById(id).getAttribute('aria-pressed')).join('/')`,
          returnByValue: true,
        })).result?.value;
        if (await state() !== `false/${expected}/${expected}`) warnings.push('DESKTOP_CONSENT_STATE');
        for (const type of ['mousePressed', 'mouseReleased']) {
          await cdp.send('Input.dispatchMouseEvent', { type, x: x + w / 2, y: y + h / 2, button: 'left', clickCount: 1 });
        }
        if (await state() !== 'true/false/false') warnings.push('DESKTOP_REVOKE_FAILED');
      }
      if (Object.hasOwn(REQUIRED_PROBES, job.scene)) {
        for (const name of REQUIRED_PROBES[job.scene]) {
          if (!visible.has(name)) warnings.push(`MISSING_PROBE: ${name}`);
        }
      }
      if (report.horizontalOverflow) {
        warnings.push(`HORIZONTAL_OVERFLOW: scrollWidth > ${job.width} (${JSON.stringify(report.overflowNodes?.slice(0, 3))})`);
      }
      if ((report.duplicateButtons || []).length > 0) {
        for (const dup of report.duplicateButtons) {
          warnings.push(`DUPLICATE_BUTTON: zone=${dup.zone} label="${dup.label}" (${dup.first} vs ${dup.second})`);
        }
      }
      totalWarnings += warnings.length;
      results.push({
        slug,
        screenshot: pngPath,
        ...report,
        warnings,
      });
    }

    cdp.close();
  } finally {
    chrome.kill();
    server.close();
  }

  const telemetry = collectArchitectureTelemetry();
  const summary = {
    generatedAt: new Date().toISOString(),
    lang: opts.lang,
    outDir: opts.out,
    sceneCount: results.length,
    totalWarnings,
    telemetry,
    scenes: results,
  };

  if (opts.compare && existsSync(opts.compare)) {
    const prev = JSON.parse(readFileSync(opts.compare, 'utf8'));
    summary.delta = {
      warningsDelta: totalWarnings - (prev.totalWarnings ?? 0),
      stylesBytesDelta: telemetry.stylesBytes - (prev.telemetry?.stylesBytes ?? 0),
      importantDelta: telemetry.importantCount - (prev.telemetry?.importantCount ?? 0),
      dataThemeDelta: telemetry.dataThemeSelectors - (prev.telemetry?.dataThemeSelectors ?? 0),
      legacyShaDelta: telemetry.legacyTokenSha256Files - (prev.telemetry?.legacyTokenSha256Files ?? 0),
    };
  }

  const auditJsonPath = path.join(opts.out, 'audit.json');
  await writeFile(auditJsonPath, JSON.stringify(summary, null, 2));

  console.log(`UI Lab Audit complete: ${results.length} captures → ${opts.out}`);
  console.log(
    `Telemetry: styles=${(telemetry.stylesBytes / 1024).toFixed(1)} KiB (${telemetry.stylesBudgetPct}%), `
    + `settings=${(telemetry.settingsBytes / 1024).toFixed(1)} KiB (${telemetry.settingsBudgetPct}%), `
    + `!important=${telemetry.importantCount}, [data-theme]=${telemetry.dataThemeSelectors}, `
    + `legacySha=${telemetry.legacyTokenSha256Files}`,
  );
  console.log(`Total warnings: ${totalWarnings}`);
  if (totalWarnings > 0) {
    for (const r of results) {
      for (const w of r.warnings) console.log(`  [${r.slug}] ${w}`);
    }
  }
  if (summary.delta) {
    console.log('Delta vs baseline:', JSON.stringify(summary.delta));
  }
  if (opts.failOnWarnings && totalWarnings > 0) {
    process.exitCode = 1;
  }
}

main().catch((err) => {
  console.error(err?.stack || String(err));
  process.exit(1);
});
