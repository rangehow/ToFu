#!/usr/bin/env node
/**
 * Live Headless Chromium CDP responsiveness & anti-freeze regression gate.
 *
 * Zero external dependencies, zero Python: launches local Chromium (defaulting
 * to `TOFU_CHROMIUM`, `/opt/chrome/chrome`, Playwright cache, or PATH) and speaks
 * CDP directly over Node's built-in WebSocket.
 *
 * Intended to run against an isolated `make verify-live` instance (reads
 * `--url <base>`, `TOFU_LIVE_URL`, or `TOFU_VERIFY_URL`), verifying:
 *  1. Cold start on `#/world`: bounded `/api/` request count, zero `/api/push`
 *     HTTP 403 handshake rejections, zero `/api/v4/translate` HTTP 502s,
 *     zero `[i18n] missing` warnings, zero uncaught page errors.
 *  2. Extreme short-viewport resize stress on `#/world` (`1280x300`, `1280x200`,
 *     `1280x120`, `800x120`, `1280x180`, `1440x900`): zero infinite loops,
 *     zero renderer crashes ("Aw, Snap!"), responsive rAF heartbeat on every step.
 *  3. Round-trip navigation stress (`#/world` <-> `#/chat`, 3 cycles): zero
 *     `setInterval` leaks across cycles, zero uncaught exceptions, zero i18n
 *     warnings, plus quantitative LoAF / DOM node count telemetry.
 */

import { spawn } from 'node:child_process';
import { existsSync, readFileSync, readdirSync, statSync } from 'node:fs';
import { mkdtemp, rm } from 'node:fs/promises';
import { homedir, tmpdir } from 'node:os';
import path from 'node:path';

function parseArgs(argv) {
  const opts = {
    url: (process.env.TOFU_LIVE_URL || process.env.TOFU_VERIFY_URL || '').trim(),
    json: false,
    maxColdApiRequests: 35,
    maxResizeResponseMs: 2500,
    cycles: 3,
  };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === '--url' && argv[i + 1]) { opts.url = argv[++i].trim(); }
    else if (arg === '--json') { opts.json = true; }
    else if (arg === '--cycles' && argv[i + 1]) { opts.cycles = Math.max(1, Number(argv[++i]) || 3); }
    else if (arg === '--max-cold-api' && argv[i + 1]) { opts.maxColdApiRequests = Math.max(1, Number(argv[++i]) || 35); }
    else if (arg === '--help' || arg === '-h') {
      process.stdout.write(
        'usage: node scripts/frontend_responsiveness_gate.mjs [--url http://127.0.0.1:PORT] [--cycles 3] [--json]\n',
      );
      process.exit(0);
    }
  }
  if (!opts.url) {
    throw new Error('Missing target URL: pass --url <base> or set TOFU_LIVE_URL / TOFU_VERIFY_URL');
  }
  opts.url = opts.url.replace(/\/+$/, '');
  return opts;
}

function chromiumCandidates() {
  const candidates = [];
  const configured = (process.env.TOFU_CHROMIUM || '').trim();
  if (configured) candidates.push(configured);
  candidates.push('/opt/chrome/chrome', '/usr/bin/google-chrome', '/usr/bin/chromium', '/usr/bin/chromium-browser');
  const roots = [process.env.PLAYWRIGHT_BROWSERS_PATH, path.join(homedir(), '.cache/ms-playwright')].filter(Boolean);
  for (const root of roots) {
    let entries = [];
    try { entries = readdirSync(root, { withFileTypes: true }); } catch { continue; }
    for (const entry of entries) {
      if (!entry.isDirectory() || !entry.name.startsWith('chromium')) continue;
      for (const rel of [
        'chrome-headless-shell-linux64/chrome-headless-shell',
        'chrome-linux/headless_shell',
        'chrome-linux/chrome',
      ]) {
        candidates.push(path.join(root, entry.name, rel));
      }
    }
  }
  for (const name of ['chrome', 'chrome-headless-shell', 'chromium', 'chromium-browser', 'google-chrome']) {
    for (const dir of (process.env.PATH || '').split(path.delimiter)) {
      if (dir) candidates.push(path.join(dir, name));
    }
  }
  return candidates;
}

function resolveChromium() {
  for (const candidate of chromiumCandidates()) {
    if (existsSync(candidate) && statSync(candidate).isFile()) return candidate;
  }
  throw new Error('No headless Chromium found; install /opt/chrome/chrome or set TOFU_CHROMIUM');
}

async function scratchProfile() {
  const roots = [];
  if (process.platform === 'linux') {
    for (const cand of [process.env.XDG_RUNTIME_DIR, '/dev/shm']) {
      if (cand && existsSync(cand)) roots.push(cand);
    }
  }
  roots.push(tmpdir());
  for (const root of roots) {
    try { return await mkdtemp(path.join(root, 'tofu-resp-gate-')); } catch { /* try next */ }
  }
  throw new Error('Unable to create temporary Chromium profile directory');
}

class CdpClient {
  constructor(socket) {
    this.socket = socket;
    this.nextId = 1;
    this.pending = new Map();
    this.listeners = new Set();
    this.closed = false;
    socket.addEventListener('message', (event) => {
      const msg = JSON.parse(String(event.data));
      if (msg.id && this.pending.has(msg.id)) {
        const { resolve, reject } = this.pending.get(msg.id);
        this.pending.delete(msg.id);
        if (msg.error) reject(new Error(`${msg.error.message} (${msg.error.code})`));
        else resolve(msg.result);
        return;
      }
      for (const listener of this.listeners) listener(msg);
    });
    socket.addEventListener('close', () => {
      this.closed = true;
      for (const { reject } of this.pending.values()) {
        reject(new Error('CDP WebSocket closed unexpectedly (renderer crash or browser exit)'));
      }
      this.pending.clear();
    });
  }

  send(method, params = {}, sessionId, timeoutMs = 15_000) {
    if (this.closed) return Promise.reject(new Error(`CDP closed before ${method}`));
    const id = this.nextId++;
    const payload = { id, method, params };
    if (sessionId) payload.sessionId = sessionId;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        if (this.pending.has(id)) {
          this.pending.delete(id);
          reject(new Error(`CDP timeout after ${timeoutMs}ms waiting for ${method} (main thread hung?)`));
        }
      }, timeoutMs);
      this.pending.set(id, {
        resolve: (val) => { clearTimeout(timer); resolve(val); },
        reject: (err) => { clearTimeout(timer); reject(err); },
      });
      this.socket.send(JSON.stringify(payload));
    });
  }

  on(listener) { this.listeners.add(listener); }
  close() { try { this.socket.close(); } catch {} }
}

function connectCdp(wsUrl) {
  return new Promise((resolve, reject) => {
    const socket = new WebSocket(wsUrl);
    socket.addEventListener('open', () => resolve(new CdpClient(socket)));
    socket.addEventListener('error', () => reject(new Error('Failed to open CDP WebSocket')));
  });
}

async function launchChromium(executable) {
  const profile = await scratchProfile();
  return new Promise((resolve, reject) => {
    const child = spawn(executable, [
      '--headless=new',
      '--no-sandbox',
      '--disable-dev-shm-usage',
      '--disable-gpu',
      '--disable-background-timer-throttling',
      '--remote-debugging-port=0',
      `--user-data-dir=${profile}`,
      'about:blank',
    ], { stdio: ['ignore', 'ignore', 'pipe'] });
    let stderr = '';
    let settled = false;
    const timer = setTimeout(() => finish(new Error(`Chromium did not expose CDP within 20s: ${stderr.slice(-400)}`)), 20_000);
    const finish = (err, value) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      if (err) {
        try { child.kill('SIGKILL'); } catch {}
        rm(profile, { recursive: true, force: true }).catch(() => {});
        reject(err);
      } else {
        resolve({ child, profile, ...value });
      }
    };
    child.once('error', (err) => finish(err));
    child.once('exit', (code) => finish(new Error(`Chromium exited early with code ${code}: ${stderr.slice(-400)}`)));
    child.stderr.on('data', (chunk) => {
      stderr += String(chunk);
      const match = stderr.match(/DevTools listening on (ws:\/\/\S+)/);
      if (match) finish(null, { ws: match[1] });
    });
  });
}

const PROBE_INIT_SCRIPT = `
(() => {
  const state = {
    appReady: false,
    activeIntervals: new Map(),
    totalIntervalsCreated: 0,
    loafCount: 0,
    loafMaxDurationMs: 0,
    loafMaxBlockingMs: 0,
    worstLoaf: null,
    phaseLoafCount: 0,
    phaseLoafMaxDurationMs: 0,
    phaseLoafMaxBlockingMs: 0,
    phaseWorstLoaf: null,
    longtaskCount: 0,
    longtaskMaxMs: 0,
    i18nWarnings: [],
    unhandledErrors: [],
    resetPhaseLoaf() {
      state.phaseLoafCount = 0;
      state.phaseLoafMaxDurationMs = 0;
      state.phaseLoafMaxBlockingMs = 0;
      state.phaseWorstLoaf = null;
    },
    takePhaseLoaf() {
      const snap = {
        count: state.phaseLoafCount,
        maxDurationMs: Math.round(state.phaseLoafMaxDurationMs),
        maxBlockingMs: Math.round(state.phaseLoafMaxBlockingMs),
        worstLoaf: state.phaseWorstLoaf,
      };
      state.resetPhaseLoaf();
      return snap;
    },
    domNodesHistogram(limit = 12) {
      const candidates = new Set();
      for (const el of document.querySelectorAll(
        'body > *, .main > *, .chat-wrapper > *, #sidebar > *, #worldPageContainer > *, #worldPageContainer .evo-stage-targets, #convDock > *, #messages, #conversationList, .input-area > *, .input-inner > *, #presetDropdown > *',
      )) {
        candidates.add(el);
      }
      const labelOf = (el) => {
        if (el.id) return '#' + el.id;
        const cls = typeof el.className === 'string'
          ? el.className.trim().split(/\\s+/).filter(Boolean).slice(0, 2).join('.')
          : '';
        return cls ? el.tagName.toLowerCase() + '.' + cls : el.tagName.toLowerCase();
      };
      const rows = [];
      for (const el of candidates) {
        rows.push({ selector: labelOf(el), nodes: el.querySelectorAll('*').length + 1 });
      }
      rows.sort((a, b) => b.nodes - a.nodes);
      return rows.slice(0, limit);
    },
  };
  window.__tofuRespGate = state;

  window.addEventListener('tofu:app-ready', () => { state.appReady = true; });
  window.addEventListener('error', (e) => {
    state.unhandledErrors.push(String(e.error || e.message || 'window.error'));
  });
  window.addEventListener('unhandledrejection', (e) => {
    state.unhandledErrors.push(String(e.reason || 'unhandledrejection'));
  });

  const origSetInterval = window.setInterval.bind(window);
  const origClearInterval = window.clearInterval.bind(window);
  window.setInterval = function(fn, delay, ...rest) {
    const id = origSetInterval(fn, delay, ...rest);
    state.totalIntervalsCreated += 1;
    let stack = '';
    try { stack = String(new Error().stack || '').split('\\n').slice(1, 5).join(' | '); } catch {}
    state.activeIntervals.set(id, { delay: Number(delay) || 0, stack });
    return id;
  };
  window.clearInterval = function(id) {
    state.activeIntervals.delete(id);
    return origClearInterval(id);
  };

  const origWarn = console.warn.bind(console);
  console.warn = function(...args) {
    const text = args.map((a) => String(a)).join(' ');
    if (text.includes('[i18n] missing')) state.i18nWarnings.push(text);
    return origWarn(...args);
  };

  if (typeof PerformanceObserver === 'function') {
    try {
      new PerformanceObserver((list) => {
        for (const entry of list.getEntries()) {
          state.loafCount += 1;
          state.phaseLoafCount += 1;
          const blocking = Number(entry.blockingDuration || 0);
          const needSummary = entry.duration > state.loafMaxDurationMs
            || entry.duration > state.phaseLoafMaxDurationMs;
          let summary = null;
          if (needSummary) {
            const finiteRound1 = (value) => (
              value != null && value !== '' && Number.isFinite(Number(value))
                ? Math.round(Number(value) * 10) / 10
                : null
            );
            const scripts = Array.isArray(entry.scripts)
              ? entry.scripts.map((s) => ({
                  sourceURL: String(s.sourceURL || ''),
                  sourceFunctionName: String(s.sourceFunctionName || ''),
                  sourceCharPosition: s.sourceCharPosition != null && s.sourceCharPosition !== ''
                    && Number.isFinite(Number(s.sourceCharPosition))
                    ? Number(s.sourceCharPosition)
                    : -1,
                  invokerType: String(s.invokerType || ''),
                  name: String(s.name || ''),
                  invoker: String(s.invoker || ''),
                  sourceLocation: String(s.sourceLocation || ''),
                  executionStart: finiteRound1(s.executionStart),
                  forcedStyleAndLayoutDuration: finiteRound1(s.forcedStyleAndLayoutDuration),
                  duration: Math.round(Number(s.duration || 0) * 10) / 10,
                }))
              : [];
            const startTime = Number(entry.startTime || 0);
            const renderStart = Number(entry.renderStart || 0);
            const styleAndLayoutStart = Number(entry.styleAndLayoutStart || 0);
            summary = {
              durationMs: Math.round(entry.duration),
              blockingMs: Math.round(blocking),
              startMs: Math.round(startTime),
              ...(renderStart > 0 ? { renderStartDeltaMs: Math.round(Math.max(0, renderStart - startTime)) } : {}),
              ...(styleAndLayoutStart > 0
                ? { styleAndLayoutStartDeltaMs: Math.round(Math.max(0, styleAndLayoutStart - startTime)) }
                : {}),
              scripts,
            };
          }
          if (entry.duration > state.loafMaxDurationMs) {
            state.loafMaxDurationMs = entry.duration;
            state.worstLoaf = summary;
          }
          if (entry.duration > state.phaseLoafMaxDurationMs) {
            state.phaseLoafMaxDurationMs = entry.duration;
            state.phaseWorstLoaf = summary;
          }
          if (blocking > state.loafMaxBlockingMs) state.loafMaxBlockingMs = blocking;
          if (blocking > state.phaseLoafMaxBlockingMs) state.phaseLoafMaxBlockingMs = blocking;
        }
      }).observe({ type: 'long-animation-frame', buffered: true });
    } catch {}
    try {
      new PerformanceObserver((list) => {
        for (const entry of list.getEntries()) {
          state.longtaskCount += 1;
          if (entry.duration > state.longtaskMaxMs) state.longtaskMaxMs = entry.duration;
        }
      }).observe({ type: 'longtask', buffered: true });
    } catch {}
  }
})();
`;

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function evalJson(cdp, sessionId, expression, timeoutMs = 5000) {
  const res = await cdp.send('Runtime.evaluate', {
    expression,
    awaitPromise: true,
    returnByValue: true,
  }, sessionId, timeoutMs);
  if (res.exceptionDetails) {
    throw new Error(`Page eval exception: ${res.exceptionDetails.text || JSON.stringify(res.exceptionDetails)}`);
  }
  return res.result?.value;
}

async function runGate(opts) {
  const chromium = resolveChromium();
  const browser = await launchChromium(chromium);
  let cdp = null;
  const failures = [];
  const metrics = {
    url: opts.url,
    chromium,
    coldStart: {},
    resizeStress: [],
    navigationCycles: [],
    classicChat1920: {},
    phaseLoaf: {},
    totals: {},
  };

  try {
    cdp = await connectCdp(browser.ws);
    const { targetId } = await cdp.send('Target.createTarget', { url: 'about:blank' });
    const { sessionId } = await cdp.send('Target.attachToTarget', { targetId, flatten: true });

    let targetCrashed = false;
    const apiRequests = [];
    const apiResponses = [];
    const wsHandshakes = [];
    const pageExceptions = [];
    const reqUrlById = new Map();
    const reqRecordById = new Map();

    cdp.on((msg) => {
      if (msg.sessionId !== sessionId) return;
      if (msg.method === 'Inspector.targetCrashed') {
        targetCrashed = true;
      } else if (msg.method === 'Runtime.exceptionThrown') {
        const desc = msg.params?.exceptionDetails?.exception?.description
          || msg.params?.exceptionDetails?.text
          || 'Runtime.exceptionThrown';
        pageExceptions.push(String(desc));
      } else if (msg.method === 'Network.requestWillBeSent') {
        const reqId = msg.params.requestId;
        const url = String(msg.params?.request?.url || '');
        const ts = Date.now();
        reqUrlById.set(reqId, url);
        if (url.includes('/api/')) {
          const record = { url, method: msg.params?.request?.method || 'GET', ts, status: null, ms: null };
          apiRequests.push(record);
          reqRecordById.set(reqId, record);
        }
      } else if (msg.method === 'Network.responseReceived') {
        const reqId = msg.params.requestId;
        const url = String(msg.params?.response?.url || reqUrlById.get(reqId) || '');
        const status = Number(msg.params?.response?.status || 0);
        if (url.includes('/api/')) {
          const ts = Date.now();
          apiResponses.push({ url, status, ts });
          const record = reqRecordById.get(reqId);
          if (record) {
            record.status = status;
            record.ms = Math.max(0, ts - record.ts);
          }
        }
      } else if (msg.method === 'Network.loadingFinished') {
        const record = reqRecordById.get(msg.params.requestId);
        if (record) record.ms = Math.max(0, Date.now() - record.ts);
      } else if (msg.method === 'Network.loadingFailed') {
        const record = reqRecordById.get(msg.params.requestId);
        if (record) {
          if (record.status === null) record.status = 0;
          record.ms = Math.max(0, Date.now() - record.ts);
        }
      } else if (msg.method === 'Network.webSocketHandshakeResponseReceived') {
        const url = String(reqUrlById.get(msg.params.requestId) || '');
        const status = Number(msg.params?.response?.status || 0);
        wsHandshakes.push({ url, status });
      }
    });

    await cdp.send('Page.enable', {}, sessionId);
    await cdp.send('Runtime.enable', {}, sessionId);
    await cdp.send('Network.enable', {}, sessionId);
    await cdp.send('Emulation.setDeviceMetricsOverride', {
      width: 1440, height: 900, deviceScaleFactor: 1, mobile: false,
    }, sessionId);
    await cdp.send('Page.addScriptToEvaluateOnNewDocument', { source: PROBE_INIT_SCRIPT }, sessionId);

    // ── Phase 1: Cold start on #/world ──
    const bootStart = Date.now();
    await cdp.send('Page.navigate', { url: `${opts.url}/#/world` }, sessionId);

    let ready = false;
    while (Date.now() - bootStart < 15_000) {
      if (targetCrashed) throw new Error('Renderer crashed during cold start');
      try {
        ready = await evalJson(cdp, sessionId, 'Boolean(window.__tofuRespGate && window.__tofuRespGate.appReady)', 3000);
        if (ready) break;
      } catch {}
      await sleep(150);
    }
    if (!ready) failures.push('cold start: tofu:app-ready did not fire within 15s');

    // Allow initial #/world reads & WS push handshake to settle.
    await sleep(3000);

    const coldSnap = await evalJson(cdp, sessionId, `(() => {
      const g = window.__tofuRespGate;
      return {
        workspace: document.body?.dataset?.workspace || '',
        domNodes: document.querySelectorAll('*').length,
        domNodesHistogram: g.domNodesHistogram(),
        activeIntervals: g.activeIntervals.size,
        intervalDetails: [...g.activeIntervals.values()],
        loafCount: g.loafCount,
        loafMaxDurationMs: Math.round(g.loafMaxDurationMs),
        loafMaxBlockingMs: Math.round(g.loafMaxBlockingMs),
        worstLoaf: g.worstLoaf,
        phaseLoaf: g.takePhaseLoaf(),
        longtaskCount: g.longtaskCount,
        longtaskMaxMs: Math.round(g.longtaskMaxMs),
        i18nWarnings: g.i18nWarnings.slice(),
        unhandledErrors: g.unhandledErrors.slice(),
        pushConnected: typeof window.pushIsConnected === 'function' ? window.pushIsConnected() : null,
      };
    })()`);

    const summarizeApiRequests = (records, snapAt) => records.map((r) => {
      let reqPath = r.url;
      try {
        const parsed = new URL(r.url);
        reqPath = `${parsed.pathname}${parsed.search}`;
      } catch {}
      return {
        method: r.method,
        path: reqPath,
        status: r.status ?? 0,
        ms: r.ms ?? Math.max(0, snapAt - r.ts),
      };
    });
    const countPushWs101 = () => wsHandshakes.filter((w) => w.status === 101).length;

    const coldSnapAt = Date.now();
    const coldApiCount = apiRequests.length;
    const coldApiRequests = summarizeApiRequests(apiRequests, coldSnapAt);
    const push403 = apiResponses.filter((r) => r.url.includes('/api/push') && r.status === 403).length
      + wsHandshakes.filter((w) => w.status === 403).length;
    const translate502 = apiResponses.filter((r) => r.url.includes('/api/v4/translate') && r.status === 502).length;
    const push101 = countPushWs101();

    metrics.phaseLoaf.coldStart = coldSnap.phaseLoaf;
    const { phaseLoaf: _coldPhaseLoaf, ...coldSnapFields } = coldSnap;
    metrics.coldStart = {
      bootReadyMs: coldSnapAt - bootStart,
      apiRequestCount: coldApiCount,
      apiRequests: coldApiRequests,
      pushWsHandshakes101: push101,
      push403Count: push403,
      translate502Count: translate502,
      ...coldSnapFields,
    };

    if (coldApiCount > opts.maxColdApiRequests) {
      failures.push(`cold start #/world fired ${coldApiCount} /api/ requests (limit ${opts.maxColdApiRequests})`);
    }
    if (push403 > 0) failures.push(`detected ${push403} HTTP 403 rejections on /api/push`);
    if (translate502 > 0) failures.push(`detected ${translate502} HTTP 502 errors on /api/v4/translate during boot`);
    if (coldSnap.i18nWarnings.length > 0) {
      failures.push(`detected ${coldSnap.i18nWarnings.length} [i18n] missing warnings: ${coldSnap.i18nWarnings.slice(0, 5).join('; ')}`);
    }

    // ── Phase 2: Extreme short-viewport resize stress on #/world (P0 #1) ──
    const viewports = [
      [1280, 300],
      [1280, 200],
      [1280, 120],
      [800, 120],
      [1280, 180],
      [1440, 900],
    ];
    for (const [width, height] of viewports) {
      const t0 = Date.now();
      await cdp.send('Emulation.setDeviceMetricsOverride', {
        width, height, deviceScaleFactor: 1, mobile: false,
      }, sessionId, opts.maxResizeResponseMs);
      const probe = await evalJson(cdp, sessionId, `new Promise((resolve) => {
        window.dispatchEvent(new Event('resize'));
        requestAnimationFrame(() => requestAnimationFrame(() => {
          const canvas = document.querySelector('#worldPageContainer canvas');
          resolve({
            innerWidth: window.innerWidth,
            innerHeight: window.innerHeight,
            canvasW: canvas ? canvas.width : 0,
            canvasH: canvas ? canvas.height : 0,
            domNodes: document.querySelectorAll('*').length,
          });
        }));
      })`, opts.maxResizeResponseMs);
      const elapsedMs = Date.now() - t0;
      metrics.resizeStress.push({ width, height, elapsedMs, ...probe });
      if (targetCrashed) {
        failures.push(`renderer crashed during resize to ${width}x${height}`);
        break;
      }
      if (elapsedMs > opts.maxResizeResponseMs) {
        failures.push(`resize to ${width}x${height} took ${elapsedMs}ms (> ${opts.maxResizeResponseMs}ms)`);
      }
      if (probe.canvasW > 16384 || probe.canvasH > 16384) {
        failures.push(`pathological canvas size ${probe.canvasW}x${probe.canvasH} at ${width}x${height}`);
      }
    }
    if (!targetCrashed) {
      metrics.phaseLoaf.resizeStress = await evalJson(
        cdp, sessionId, 'window.__tofuRespGate?.takePhaseLoaf?.() || null',
      ).catch(() => null);
    }
    const resizeEndApiCount = apiRequests.length;

    // ── Phase 3: Round-trip navigation stress (#/world <-> #/chat) ──
    let baselineWorldIntervals = null;
    for (let cycle = 1; cycle <= opts.cycles; cycle += 1) {
      const reqBeforeChat = apiRequests.length;
      const push101BeforeCycle = countPushWs101();
      await evalJson(cdp, sessionId, `(() => { window.location.hash = '#/chat'; return true; })()`);
      await sleep(1000);
      const chatSnap = await evalJson(cdp, sessionId, `({
        workspace: document.body?.dataset?.workspace || '',
        activeIntervals: window.__tofuRespGate.activeIntervals.size,
        domNodes: document.querySelectorAll('*').length,
      })`);
      const chatEndAt = Date.now();
      const reqBeforeReturn = apiRequests.length;
      const chatApiRequests = summarizeApiRequests(apiRequests.slice(reqBeforeChat, reqBeforeReturn), chatEndAt);

      await evalJson(cdp, sessionId, `(() => { window.location.hash = '#/world'; return true; })()`);
      await sleep(1400);
      const worldSnap = await evalJson(cdp, sessionId, `({
        workspace: document.body?.dataset?.workspace || '',
        activeIntervals: window.__tofuRespGate.activeIntervals.size,
        intervalDetails: [...window.__tofuRespGate.activeIntervals.values()],
        domNodes: document.querySelectorAll('*').length,
      })`);
      const worldEndAt = Date.now();
      const returnApiUrls = summarizeApiRequests(apiRequests.slice(reqBeforeReturn), worldEndAt);
      const returnApiRequests = returnApiUrls.length;
      const pushWsHandshakes101 = countPushWs101() - push101BeforeCycle;
      metrics.navigationCycles.push({
        cycle,
        chat: { ...chatSnap, apiRequestCount: chatApiRequests.length, apiRequests: chatApiRequests },
        world: { ...worldSnap, returnApiRequests, returnApiUrls, pushWsHandshakes101 },
      });
      if (baselineWorldIntervals === null) {
        baselineWorldIntervals = worldSnap.activeIntervals;
      } else if (worldSnap.activeIntervals > baselineWorldIntervals) {
        failures.push(
          `setInterval leak on #/world return cycle ${cycle}: activeIntervals grew from ${baselineWorldIntervals} to ${worldSnap.activeIntervals}`,
        );
      }
    }

    const worldSessionLoaf = await evalJson(cdp, sessionId, `(() => {
      const g = window.__tofuRespGate;
      return g ? {
        loafMaxDurationMs: Math.round(g.loafMaxDurationMs),
        worstLoaf: g.worstLoaf,
        phaseLoaf: g.takePhaseLoaf(),
        domNodesHistogram: g.domNodesHistogram(),
      } : { loafMaxDurationMs: 0, worstLoaf: null, phaseLoaf: null, domNodesHistogram: [] };
    })()`).catch(() => ({ loafMaxDurationMs: 0, worstLoaf: null, phaseLoaf: null, domNodesHistogram: [] }));
    metrics.phaseLoaf.navigationCycles = worldSessionLoaf.phaseLoaf;
    const navEndApiCount = apiRequests.length;

    // ── Phase 4: Desktop 1920x1080 Classic Chat cold reload with tool-rounds lazy hydration ──
    await cdp.send('Emulation.setDeviceMetricsOverride', {
      width: 1920, height: 1080, deviceScaleFactor: 1, mobile: false,
    }, sessionId);
    await evalJson(cdp, sessionId, `(() => {
      try { localStorage.setItem('tofu_landing_workspace', 'chat'); } catch {}
      return true;
    })()`);
    const chatBootStart = Date.now();
    await cdp.send('Page.navigate', { url: `${opts.url}/` }, sessionId);
    let chatReady = false;
    while (Date.now() - chatBootStart < 15_000) {
      if (targetCrashed) throw new Error('Renderer crashed during 1920x1080 Classic Chat cold load');
      try {
        chatReady = await evalJson(cdp, sessionId, 'Boolean(window.__tofuRespGate && window.__tofuRespGate.appReady)', 3000);
        if (chatReady) break;
      } catch {}
      await sleep(150);
    }
    if (!chatReady) failures.push('classic chat 1920x1080 cold load: tofu:app-ready did not fire within 15s');
    await sleep(1500);
    const chatRafT0 = Date.now();
    const chatProbe = await evalJson(cdp, sessionId, `new Promise((resolve) => {
      requestAnimationFrame(() => requestAnimationFrame(() => resolve({
        workspace: document.body?.dataset?.workspace || '',
        domNodes: document.querySelectorAll('*').length,
        domNodesHistogram: window.__tofuRespGate?.domNodesHistogram?.() || [],
      })));
    })`, opts.maxResizeResponseMs);
    const chatRafMs = Date.now() - chatRafT0;
    metrics.classicChat1920 = {
      bootReadyMs: Date.now() - chatBootStart,
      rafAckMs: chatRafMs,
      ...chatProbe,
    };
    if (chatRafMs > opts.maxResizeResponseMs) {
      failures.push(`classic chat 1920x1080 rAF ack took ${chatRafMs}ms (> ${opts.maxResizeResponseMs}ms)`);
    }

    const finalSnap = await evalJson(cdp, sessionId, `(() => {
      const g = window.__tofuRespGate;
      return {
        domNodes: document.querySelectorAll('*').length,
        activeIntervals: g.activeIntervals.size,
        loafCount: g.loafCount,
        loafMaxDurationMs: Math.round(g.loafMaxDurationMs),
        loafMaxBlockingMs: Math.round(g.loafMaxBlockingMs),
        worstLoaf: g.worstLoaf,
        phaseLoaf: g.takePhaseLoaf(),
        longtaskCount: g.longtaskCount,
        longtaskMaxMs: Math.round(g.longtaskMaxMs),
        i18nWarnings: g.i18nWarnings.slice(),
        unhandledErrors: g.unhandledErrors.slice(),
      };
    })()`);

    const totalTranslate502 = apiResponses.filter((r) => r.url.includes('/api/v4/translate') && r.status === 502).length;
    const totalPush403 = apiResponses.filter((r) => r.url.includes('/api/push') && r.status === 403).length
      + wsHandshakes.filter((w) => w.status === 403).length;
    const totalApiRequests = apiRequests.length;
    const totalPushWsHandshakes101 = countPushWs101();

    metrics.phaseLoaf.classicChat1920 = finalSnap.phaseLoaf;
    metrics.classicChat1920.loafMaxDurationMs = finalSnap.loafMaxDurationMs;
    metrics.classicChat1920.worstLoaf = finalSnap.worstLoaf;
    const { phaseLoaf: _finalPhaseLoaf, ...finalSnapFields } = finalSnap;

    metrics.totals = {
      totalApiRequests,
      totalPushWsHandshakes101,
      phaseApiRequests: {
        coldStart: coldApiCount,
        resizeStress: resizeEndApiCount - coldApiCount,
        navigationCycles: navEndApiCount - resizeEndApiCount,
        classicChat1920: totalApiRequests - navEndApiCount,
      },
      totalPush403,
      totalTranslate502,
      pageExceptions: pageExceptions.length,
      targetCrashed,
      worldLoafMaxDurationMs: worldSessionLoaf.loafMaxDurationMs,
      worldWorstLoaf: worldSessionLoaf.worstLoaf,
      worldDomNodesHistogram: worldSessionLoaf.domNodesHistogram,
      ...finalSnapFields,
    };

    if (targetCrashed) failures.push('Chromium renderer crashed during gate run');
    if (pageExceptions.length > 0) failures.push(`uncaught CDP exceptions (${pageExceptions.length}): ${pageExceptions.slice(0, 3).join('; ')}`);
    if (finalSnap.unhandledErrors.length > 0) {
      failures.push(`unhandled page errors (${finalSnap.unhandledErrors.length}): ${finalSnap.unhandledErrors.slice(0, 3).join('; ')}`);
    }
    if (finalSnap.i18nWarnings.length > 0) {
      failures.push(`[i18n] missing warnings (${finalSnap.i18nWarnings.length}): ${finalSnap.i18nWarnings.slice(0, 5).join('; ')}`);
    }
    if (totalTranslate502 > 0) failures.push(`HTTP 502 on /api/v4/translate (${totalTranslate502})`);
    if (totalPush403 > 0) failures.push(`HTTP 403 on /api/push (${totalPush403})`);

    await cdp.send('Target.closeTarget', { targetId }).catch(() => {});
  } finally {
    cdp?.close();
    try { browser.child.kill('SIGTERM'); } catch {}
    await sleep(150);
    try { browser.child.kill('SIGKILL'); } catch {}
    await rm(browser.profile, { recursive: true, force: true }).catch(() => {});
  }

  const verdict = { ok: failures.length === 0, failures, metrics };
  if (opts.json) {
    process.stdout.write(`${JSON.stringify(verdict, null, 2)}\n`);
  } else {
    process.stdout.write(
      `[responsiveness-gate] ${verdict.ok ? 'PASS' : 'FAIL'} `
      + `coldApi=${metrics.coldStart.apiRequestCount ?? '?'} `
      + `push101=${metrics.coldStart.pushWsHandshakes101 ?? 0} push403=${metrics.totals.totalPush403 ?? 0} `
      + `translate502=${metrics.totals.totalTranslate502 ?? 0} `
      + `resizeMaxMs=${Math.max(0, ...metrics.resizeStress.map((r) => r.elapsedMs))} `
      + `intervals=[${metrics.navigationCycles.map((c) => c.world.activeIntervals).join(',')}] `
      + `loafMaxMs=${metrics.totals.loafMaxDurationMs ?? 0} `
      + `domNodes=${metrics.totals.domNodes ?? 0}\n`,
    );
    const coldUrls = metrics.coldStart.apiRequests || [];
    if (coldUrls.length > 0) {
      const formatted = coldUrls.map((r) => `${r.method} ${r.path} (${r.status}, ${r.ms}ms)`).join(', ');
      process.stdout.write(`  coldApiUrls: ${formatted}\n`);
    }
    const shortenLoafSource = (raw) => {
      const value = String(raw || '').trim();
      if (!value) return '';
      const schemeIdx = value.search(/https?:\/\//);
      if (schemeIdx >= 0) {
        const prefix = value.slice(0, schemeIdx);
        const rest = value.slice(schemeIdx);
        const suffixMatch = rest.match(/(:\d+(?::\d+)?)$/);
        const candidate = suffixMatch ? rest.slice(0, -suffixMatch[1].length) : rest;
        try {
          const base = path.basename(new URL(candidate).pathname);
          if (base) return `${prefix}${base}${suffixMatch ? suffixMatch[1] : ''}`;
        } catch {}
      }
      try { return path.basename(new URL(value).pathname) || value; } catch { return value; }
    };
    const formatLoafScripts = (loaf) => (loaf?.scripts || []).map((s) => {
      const hasModernSource = Boolean(s.sourceURL || s.sourceFunctionName);
      const loc = shortenLoafSource(s.sourceLocation);
      const invoker = shortenLoafSource(s.invoker);
      const name = String(s.name || '').trim();
      let target;
      let kind;
      if (hasModernSource) {
        const src = shortenLoafSource(s.sourceURL) || '<anonymous>';
        const fn = s.sourceFunctionName || '<anon>';
        const pos = s.sourceCharPosition >= 0 ? `:${s.sourceCharPosition}` : '';
        target = `${fn}@${src}${pos}`;
        kind = s.invokerType || invoker || name || 'unknown';
      } else if (loc) {
        target = loc;
        kind = s.invokerType || invoker || name || 'unknown';
      } else if (invoker) {
        target = invoker;
        kind = s.invokerType || name || 'unknown';
      } else if (name) {
        target = name;
        kind = s.invokerType || 'unknown';
      } else {
        target = '<anon>@<anonymous>';
        kind = s.invokerType || 'unknown';
      }
      const details = [kind, `${s.duration}ms`];
      if (Number.isFinite(s.forcedStyleAndLayoutDuration) && s.forcedStyleAndLayoutDuration > 0) {
        details.push(`layout=${s.forcedStyleAndLayoutDuration}ms`);
      }
      return `${target} (${details.join(', ')})`;
    }).join('; ');
    const formatLoafMeta = (loaf) => {
      if (!loaf) return '';
      const parts = [];
      if (Number.isFinite(loaf.renderStartDeltaMs)) parts.push(`render+${loaf.renderStartDeltaMs}ms`);
      if (Number.isFinite(loaf.styleAndLayoutStartDeltaMs)) parts.push(`styleLayout+${loaf.styleAndLayoutStartDeltaMs}ms`);
      return parts.length ? ` [${parts.join(', ')}]` : '';
    };
    const formatHistogram = (rows) => (rows || []).map((r) => `${r.selector}=${r.nodes}`).join(', ');
    if (metrics.totals.worldWorstLoaf?.durationMs) {
      const scripts = formatLoafScripts(metrics.totals.worldWorstLoaf) || '<no attributed scripts>';
      process.stdout.write(`  worstLoaf(world=${metrics.totals.worldWorstLoaf.durationMs}ms${formatLoafMeta(metrics.totals.worldWorstLoaf)}): ${scripts}\n`);
    }
    if (metrics.totals.worstLoaf?.durationMs) {
      const scripts = formatLoafScripts(metrics.totals.worstLoaf) || '<no attributed scripts>';
      process.stdout.write(`  worstLoaf(chat=${metrics.totals.worstLoaf.durationMs}ms${formatLoafMeta(metrics.totals.worstLoaf)}): ${scripts}\n`);
    }
    for (const [phase, snap] of Object.entries(metrics.phaseLoaf || {})) {
      if (!snap?.worstLoaf?.durationMs) continue;
      const scripts = formatLoafScripts(snap.worstLoaf) || '<no attributed scripts>';
      process.stdout.write(`  phaseLoaf(${phase}=${snap.worstLoaf.durationMs}ms, n=${snap.count}${formatLoafMeta(snap.worstLoaf)}): ${scripts}\n`);
    }
    if (metrics.coldStart.domNodesHistogram?.length) {
      process.stdout.write(`  domNodesTop(coldWorld): ${formatHistogram(metrics.coldStart.domNodesHistogram)}\n`);
    }
    if (metrics.classicChat1920.domNodesHistogram?.length) {
      process.stdout.write(`  domNodesTop(classicChat1920): ${formatHistogram(metrics.classicChat1920.domNodesHistogram)}\n`);
    }
    if (!verdict.ok) {
      for (const f of failures) process.stderr.write(`  FAIL: ${f}\n`);
    }
  }
  process.exit(verdict.ok ? 0 : 1);
}

runGate(parseArgs(process.argv.slice(2))).catch((error) => {
  process.stderr.write(`[responsiveness-gate] ERROR: ${error?.stack || error?.message || error}\n`);
  process.exit(1);
});
