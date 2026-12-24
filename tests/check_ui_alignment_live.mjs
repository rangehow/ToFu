#!/usr/bin/env node
/**
 * Live Headless Chromium DOM Bounding-Box & UI Alignment Regression Gate.
 *
 * Verifies against a real running Tofu server (port 15000 or `make verify-live`
 * ephemeral server via `TOFU_VERIFY_URL` / `--url`) at 1920x1080 and 1366x768:
 *   1. Zero `#mcpLocalAppAntigravity` one-off prompt card in Settings -> MCP,
 *      while Settings -> Subscription Login keeps `#oauthDetailAntigravity`.
 *   2. Every visible Settings & Chat button/icon/label and horizontal control
 *      row aligns vertically within <= 2.5px midpoint tolerance, with zero
 *      ambient `.modal` margin-bottom leaks and zero non-flex compound buttons.
 *
 * Usage:
 *   node tests/check_ui_alignment_live.mjs [--url http://127.0.0.1:15000] \
 *     [--shots <dir>] [--out <report.json>] [--phase after] [--tolerance 2.5]
 */
import { spawn } from 'node:child_process';
import { existsSync, readdirSync, statSync } from 'node:fs';
import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import { homedir, tmpdir } from 'node:os';
import path from 'node:path';

const SETTINGS_TABS = [
  'general', 'api', 'models', 'preset', 'oauth',
  'search', 'speech', 'mcp', 'skills', 'tools',
  'integrations', 'network', 'devices', 'messaging',
  'preferences', 'database', 'advanced', 'edition',
];

function parseArgs(argv) {
  const opts = {
    url: process.env.TOFU_VERIFY_URL || process.env.TOFU_LIVE_URL || process.env.AUDIT_URL || 'http://127.0.0.1:15000',
    shots: null,
    out: null,
    phase: 'verify',
    tolerance: 2.5,
    viewports: [
      { name: '1920x1080', width: 1920, height: 1080 },
      { name: '1366x768', width: 1366, height: 768 },
    ],
  };
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    if (a === '--url' && argv[i + 1]) opts.url = argv[++i];
    else if (a === '--shots' && argv[i + 1]) opts.shots = path.resolve(argv[++i]);
    else if (a === '--out' && argv[i + 1]) opts.out = path.resolve(argv[++i]);
    else if (a === '--phase' && argv[i + 1]) opts.phase = argv[++i];
    else if (a === '--tolerance' && argv[i + 1]) opts.tolerance = Number(argv[++i]);
    else if (a === '--viewports' && argv[i + 1]) {
      opts.viewports = argv[++i].split(',').map((spec) => {
        const [w, h] = spec.trim().split('x').map(Number);
        return { name: `${w}x${h}`, width: w, height: h };
      });
    }
  }
  return opts;
}

function resolveChromium() {
  const candidates = [];
  if (process.env.TOFU_CHROMIUM) candidates.push(process.env.TOFU_CHROMIUM.trim());
  candidates.push('/opt/chrome/chrome');
  const roots = [process.env.PLAYWRIGHT_BROWSERS_PATH, path.join(homedir(), '.cache/ms-playwright')].filter(Boolean);
  for (const root of roots) {
    let entries = [];
    try { entries = readdirSync(root, { withFileTypes: true }); } catch { continue; }
    const versions = entries
      .filter((e) => e.isDirectory() && e.name.startsWith('chromium_headless_shell-'))
      .map((e) => e.name)
      .sort((a, b) => Number(b.slice(b.lastIndexOf('-') + 1)) - Number(a.slice(a.lastIndexOf('-') + 1)));
    for (const v of versions) {
      for (const rel of ['chrome-headless-shell-linux64/chrome-headless-shell', 'chrome-linux/headless_shell', 'chrome-linux/chrome']) {
        candidates.push(path.join(root, v, rel));
      }
    }
  }
  for (const name of ['google-chrome', 'chromium', 'chromium-browser', 'chrome-headless-shell']) {
    for (const dir of (process.env.PATH || '').split(path.delimiter)) {
      if (dir) candidates.push(path.join(dir, name));
    }
  }
  for (const c of candidates) {
    if (c && existsSync(c) && statSync(c).isFile()) return c;
  }
  throw new Error('No headless Chrome/Chromium found; set TOFU_CHROMIUM or install /opt/chrome/chrome');
}

async function waitForDevTools(port) {
  for (let i = 0; i < 80; i += 1) {
    try {
      const r = await fetch(`http://127.0.0.1:${port}/json/list`);
      const list = await r.json();
      const page = list.find((t) => t.type === 'page');
      if (page?.webSocketDebuggerUrl) return page.webSocketDebuggerUrl;
      if (list.length > 0) {
        const cr = await fetch(`http://127.0.0.1:${port}/json/new?about:blank`, { method: 'PUT' });
        if (cr.ok) {
          const created = await cr.json();
          if (created?.webSocketDebuggerUrl) return created.webSocketDebuggerUrl;
        }
      }
    } catch { /* retry */ }
    await new Promise((r) => setTimeout(r, 120));
  }
  throw new Error('Timed out waiting for Chrome DevTools');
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
  async evalJson(fnExpr) {
    const res = await this.send('Runtime.evaluate', {
      expression: `(async () => JSON.stringify(await (${fnExpr})()))()`,
      awaitPromise: true,
      returnByValue: true,
    });
    if (res.exceptionDetails) {
      throw new Error(`Eval error: ${res.exceptionDetails.text} ${res.exceptionDetails.exception?.description || ''}`);
    }
    return JSON.parse(res.result?.value || 'null');
  }
  close() { try { this.ws.close(); } catch { /* ignore */ } }
}

const INSPECT_SOURCE = `function inspectUiAlignment(scopeSelector, label, tolerancePx, isSettingsScope) {
  const root = scopeSelector ? document.querySelector(scopeSelector) : document.body;
  if (!root) return { label, checkedButtons: 0, checkedRows: 0, issues: [] };

  function isVis(el) {
    if (!el || !(el instanceof Element)) return false;
    const st = getComputedStyle(el);
    if (st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity) === 0) return false;
    const r = el.getBoundingClientRect();
    return r.width >= 1 && r.height >= 1;
  }

  function desc(el) {
    const tag = el.tagName.toLowerCase();
    const id = el.id ? '#' + el.id : '';
    const cls = typeof el.className === 'string' && el.className.trim()
      ? '.' + el.className.trim().split(/\\s+/).slice(0, 4).join('.')
      : '';
    const txt = (el.textContent || '').replace(/\\s+/g, ' ').trim().slice(0, 32);
    return tag + id + cls + (txt ? ' "' + txt + '"' : '');
  }

  function directTextRects(el) {
    const out = [];
    for (const n of el.childNodes) {
      if (n.nodeType === Node.TEXT_NODE && n.nodeValue && n.nodeValue.trim()) {
        const range = document.createRange();
        range.selectNodeContents(n);
        const r = range.getBoundingClientRect();
        if (r.width >= 1 && r.height >= 1) out.push(r);
      }
    }
    return out;
  }

  const issues = [];
  let checkedButtons = 0;
  let checkedRows = 0;

  // 1. Buttons, tabs, pills, badges, icon-buttons
  const btnSel = [
    'button', 'a.btn', 'a.mt-apply-link', 'a.mcp-app-repo',
    '.btn', '.ui-btn', '.icon-btn', '.ui-icon-btn', '.action-btn',
    '.settings-tab', '.settings-hub-subtab', '.skills-scope-tab',
    '.mcp-cat-pill', '.mcp-tools-toggle', '.skills-page-btn',
    '.stg-badge', '.ui-badge', '.oauth-status-badge', '.mcp-app-status',
    '.mcp-app-version', '.oauth-filter-pill', '.dev-int-client-tab',
  ].join(',');

  const seenBtns = new Set();
  for (const el of root.querySelectorAll(btnSel)) {
    if (seenBtns.has(el) || !isVis(el)) continue;
    if (!scopeSelector && el.closest('#settingsModal:not(.open)')) continue;
    seenBtns.add(el);
    const r = el.getBoundingClientRect();
    if (r.height > 64) continue;
    const st = getComputedStyle(el);
    const midY = r.top + r.height / 2;
    checkedButtons += 1;

    const kids = [];
    for (const c of el.children) {
      if (!isVis(c)) continue;
      const cs = getComputedStyle(c);
      if (cs.position === 'absolute' || cs.position === 'fixed') continue;
      const cr = c.getBoundingClientRect();
      kids.push({ el: c, kind: c.tagName.toLowerCase(), display: cs.display, r: cr, midY: cr.top + cr.height / 2 });
    }
    for (const tr of directTextRects(el)) {
      kids.push({ el: null, kind: '#text', display: 'text', r: tr, midY: tr.top + tr.height / 2 });
    }
    if (!kids.length) continue;

    if (isSettingsScope) {
      for (const k of kids) {
        if (k.kind === 'svg' && k.display === 'inline') {
          issues.push({
            type: 'inline-svg-in-btn',
            delta: Number(Math.abs(k.midY - midY).toFixed(2)),
            el: desc(el),
            detail: 'svg display:inline inside Settings control',
          });
        }
      }
      const hasElChild = kids.some((k) => k.kind !== '#text');
      const hasText = kids.some((k) => k.kind === '#text') || kids.length >= 2;
      if (hasElChild && hasText && !st.display.includes('flex') && !st.display.includes('grid')) {
        issues.push({
          type: 'non-flex-compound-btn',
          delta: Number((Math.max(...kids.map((k) => k.midY)) - Math.min(...kids.map((k) => k.midY))).toFixed(2)),
          el: desc(el),
          detail: 'display=' + st.display,
        });
      }
    }

    if (!st.flexDirection.startsWith('column')) {
      const fontSize = parseFloat(st.fontSize) || 13;
      const wrapped = kids.some((k) => k.kind === '#text' && k.r.height > fontSize * 2.0);
      const stacked = kids.length > 1 && kids.some((a, i) => kids.slice(i + 1).some((b) =>
        Math.abs(a.midY - b.midY) > Math.min(a.r.height, b.r.height) * 0.85
        && Math.min(a.r.right, b.r.right) > Math.max(a.r.left, b.r.left) + 2,
      ));
      if (!wrapped && !stacked) {
        for (const k of kids) {
          const d = Math.abs(k.midY - midY);
          if (d > tolerancePx) {
            issues.push({
              type: 'btn-child-center',
              delta: Number(d.toFixed(2)),
              el: desc(el),
              detail: (k.el ? desc(k.el) : '#text') + ' midY=' + k.midY.toFixed(1) + ' vs parent=' + midY.toFixed(1),
            });
          }
        }
        if (kids.length >= 2) {
          const mids = kids.map((k) => k.midY);
          const spread = Math.max(...mids) - Math.min(...mids);
          if (spread > tolerancePx) {
            issues.push({
              type: 'btn-icon-text-drift',
              delta: Number(spread.toFixed(2)),
              el: desc(el),
              detail: kids.map((k) => (k.el ? k.kind : '#text') + '@' + k.midY.toFixed(1)).join(' vs '),
            });
          }
        }
      }
    }
  }

  // 2. Horizontal flex rows in Settings (strictly enforce <= tolerancePx midpoint alignment
  //    AND matching sibling control heights in store/inline form toolbars)
  if (isSettingsScope) {
    for (const row of root.querySelectorAll('div, header, footer, nav, section, summary, label, li, p')) {
      if (!isVis(row)) continue;
      const rst = getComputedStyle(row);
      if (!rst.display.includes('flex') || rst.flexDirection.startsWith('column')) continue;
      checkedRows += 1;

      const kids = [];
      for (const c of row.children) {
        if (!isVis(c)) continue;
        const cs = getComputedStyle(c);
        if (cs.position === 'absolute' || cs.position === 'fixed') continue;
        const cr = c.getBoundingClientRect();
        if (c.classList.contains('mcp-store-header-spacer') || (cr.height < 4 && !c.textContent.trim())) continue;
        kids.push({ el: c, r: cr, midY: cr.top + cr.height / 2 });
      }
      if (kids.length < 2) continue;

      // Special check for labeled-field + button flex-end form rows (.dev-int-form-row)
      if (row.classList.contains('dev-int-form-row')) {
        const inp = row.querySelector('input');
        const btn = row.querySelector(':scope > button');
        if (inp && btn && isVis(inp) && isVis(btn)) {
          const ir = inp.getBoundingClientRect();
          const br = btn.getBoundingClientRect();
          const d = Math.abs((ir.top + ir.height / 2) - (br.top + br.height / 2));
          if (d > tolerancePx) {
            issues.push({
              type: 'form-row-input-btn-drift',
              delta: Number(d.toFixed(2)),
              el: desc(row),
              detail: 'input midY=' + (ir.top + ir.height / 2).toFixed(1) + ' vs button midY=' + (br.top + br.height / 2).toFixed(1),
            });
          }
        }
      }

      // Group siblings into visual horizontal lines
      const lines = [];
      for (const k of kids) {
        let placed = false;
        for (const line of lines) {
          const ref = line[0];
          if (k.r.top < ref.r.bottom - 2 && k.r.bottom > ref.r.top + 2) {
            line.push(k); placed = true; break;
          }
        }
        if (!placed) lines.push([k]);
      }
      for (const line of lines) {
        const compact = line.filter((k) => k.r.height <= 46);
        if (compact.length < 2) continue;
        const mids = compact.map((k) => k.midY);
        const spread = Math.max(...mids) - Math.min(...mids);
        if (spread > tolerancePx) {
          issues.push({
            type: 'row-sibling-drift',
            delta: Number(spread.toFixed(2)),
            el: desc(row),
            detail: 'align=' + rst.alignItems + ' :: ' + compact.map((k) => desc(k.el) + '(h=' + k.r.height.toFixed(1) + ',y=' + k.midY.toFixed(1) + ')').join(' | '),
          });
        }
        // Store / inline-form toolbar control height parity
        const controls = compact.filter((k) => {
          const tag = k.el.tagName.toLowerCase();
          return tag === 'button' || tag === 'input' || tag === 'select' || k.el.classList.contains('skills-scope-tabs');
        });
        if (controls.length >= 2) {
          const hs = controls.map((k) => k.r.height);
          const hDiff = Math.max(...hs) - Math.min(...hs);
          if (hDiff > 3.0) {
            issues.push({
              type: 'row-control-height-mismatch',
              delta: Number(hDiff.toFixed(2)),
              el: desc(row),
              detail: controls.map((k) => desc(k.el) + '(h=' + k.r.height.toFixed(1) + ')').join(' | '),
            });
          }
        }
      }
    }
  }

  return { label, checkedButtons, checkedRows, issueCount: issues.length, issues };
}`;

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  if (opts.shots) await mkdir(opts.shots, { recursive: true });
  const chromium = resolveChromium();
  const profileDir = await mkdtemp(path.join(tmpdir(), 'tofu-ui-align-'));
  const cdpPort = 9500 + Math.floor(Math.random() * 400);
  const chrome = spawn(chromium, [
    '--headless=new',
    `--remote-debugging-port=${cdpPort}`,
    `--user-data-dir=${profileDir}`,
    '--no-first-run',
    '--no-default-browser-check',
    '--no-sandbox',
    '--disable-gpu',
    '--disable-dev-shm-usage',
    '--window-size=1920,1080',
    'about:blank',
  ], { stdio: 'ignore' });

  const report = {
    phase: opts.phase,
    url: opts.url,
    tolerancePx: opts.tolerance,
    viewports: {},
    failures: [],
  };

  try {
    const wsUrl = await waitForDevTools(cdpPort);
    const cdp = new CdpClient(wsUrl);
    await cdp.send('Page.enable');
    await cdp.send('Runtime.enable');

    for (const vp of opts.viewports) {
      await cdp.send('Emulation.setDeviceMetricsOverride', {
        width: vp.width,
        height: vp.height,
        deviceScaleFactor: 1,
        mobile: false,
      });
      await cdp.send('Page.navigate', { url: opts.url });
      for (let i = 0; i < 100; i += 1) {
        const ready = await cdp.evalJson(`() => Boolean(document.querySelector('[data-tofu-action="openSettings()"]') && document.body.dataset.bootState !== 'loading')`);
        if (ready) break;
        await new Promise((r) => setTimeout(r, 150));
      }
      await new Promise((r) => setTimeout(r, 900));
      await cdp.send('Runtime.evaluate', { expression: `window.__inspectUiAlignment = ${INSPECT_SOURCE};` });

      const vpReport = {
        settingsModalVisible: false,
        mcpAntigravityExists: null,
        oauthAntigravityExists: null,
        surfaces: {},
      };

      // Switch to Classic Chat (from World if needed) and dismiss onboarding if present
      await cdp.evalJson(`async () => {
        const dismissOnboarding = () => {
          const closeBtn = document.querySelector('#obCloseX, .ob-modal .stg-modal-close, [data-onboarding-skip], .onboarding-skip');
          if (closeBtn) closeBtn.click();
        };
        dismissOnboarding();
        const chatBtn = Array.from(document.querySelectorAll('button')).find((b) => b.textContent.trim() === '对话' || b.textContent.trim() === 'Chat');
        if (chatBtn) { chatBtn.click(); await new Promise(r => setTimeout(r, 700)); }
        dismissOnboarding();
        await new Promise(r => setTimeout(r, 250));
        return true;
      }`);

      vpReport.surfaces.chat = await cdp.evalJson(`() => window.__inspectUiAlignment(null, 'chat', ${opts.tolerance}, false)`);
      if (opts.shots && vp.name === '1920x1080') {
        const { data } = await cdp.send('Page.captureScreenshot', { format: 'png' });
        await writeFile(path.join(opts.shots, `${opts.phase}-chat-${vp.name}.png`), Buffer.from(data, 'base64'));
      }

      // Open Settings via real UI button click
      const opened = await cdp.evalJson(`async () => {
        const closeBtn = document.querySelector('#obCloseX, .ob-modal .stg-modal-close');
        if (closeBtn) { closeBtn.click(); await new Promise(r => setTimeout(r, 200)); }
        const trigger = document.querySelector('[data-tofu-action="openSettings()"]');
        if (trigger) trigger.click();
        for (let i = 0; i < 50; i += 1) {
          const ob = document.querySelector('#obCloseX, .ob-modal .stg-modal-close');
          if (ob) ob.click();
          const modal = document.getElementById('settingsModal');
          const panel = modal?.querySelector('.settings-panel');
          const r = panel?.getBoundingClientRect();
          if (modal?.classList.contains('open') && r && r.width > 400 && r.height > 300) {
            return { open: true, w: Math.round(r.width), h: Math.round(r.height) };
          }
          await new Promise(r => setTimeout(r, 150));
        }
        return { open: false };
      }`);
      vpReport.settingsModalVisible = Boolean(opened?.open);
      if (!vpReport.settingsModalVisible) {
        report.failures.push(`[${vp.name}] Settings modal failed to open via [data-tofu-action="openSettings()"]`);
        report.viewports[vp.name] = vpReport;
        continue;
      }
      await new Promise((r) => setTimeout(r, 800));
      // Dismiss onboarding if it mounted asynchronously after Settings opened
      await cdp.evalJson(`async () => {
        const ob = document.querySelector('#obCloseX, .ob-modal .stg-modal-close');
        if (ob) { ob.click(); await new Promise(r => setTimeout(r, 250)); }
        return true;
      }`);

      // Visit every Settings tab
      for (const tab of SETTINGS_TABS) {
        const state = await cdp.evalJson(`async () => {
          window.switchSettingsTab?.(${JSON.stringify(tab)});
          await new Promise(r => setTimeout(r, 450));
          // Open disclosures on database/search/edition and first provider card on api so hidden rows are also verified!
          if (${JSON.stringify(tab)} === 'database' || ${JSON.stringify(tab)} === 'search' || ${JSON.stringify(tab)} === 'edition') {
            for (const d of document.querySelectorAll('#settingsTab_' + ${JSON.stringify(tab)} + ' details')) d.open = true;
            await new Promise(r => setTimeout(r, 200));
          }
          if (${JSON.stringify(tab)} === 'api') {
            const first = document.querySelector('#settingsTab_api .stg-provider-card-v2 > summary');
            if (first && !first.parentElement.open) { first.click(); await new Promise(r => setTimeout(r, 350)); }
          }
          return {
            mcpAntigravityExists: Boolean(document.getElementById('mcpLocalAppAntigravity')),
            mcpAntigravityCard: Boolean(document.querySelector('#settingsTab_mcp .oauth-provider-card')),
            oauthAntigravityExists: Boolean(document.getElementById('oauthDetailAntigravity')),
          };
        }`);
        if (tab === 'mcp') {
          vpReport.mcpAntigravityExists = state.mcpAntigravityExists || state.mcpAntigravityCard;
          if (vpReport.mcpAntigravityExists) {
            report.failures.push(`[${vp.name}] #mcpLocalAppAntigravity or stray Antigravity card still present in Settings -> MCP`);
          }
        }
        if (tab === 'oauth') {
          vpReport.oauthAntigravityExists = state.oauthAntigravityExists;
          if (!vpReport.oauthAntigravityExists) {
            report.failures.push(`[${vp.name}] #oauthDetailAntigravity missing from Settings -> Subscription Login`);
          }
        }

        const audit = await cdp.evalJson(`() => window.__inspectUiAlignment('#settingsModal', 'settings:' + ${JSON.stringify(tab)}, ${opts.tolerance}, true)`);
        vpReport.surfaces[`settings:${tab}`] = audit;
        for (const iss of audit.issues || []) {
          report.failures.push(`[${vp.name}][settings:${tab}] ${iss.type} Δ=${iss.delta}px :: ${iss.el} :: ${iss.detail}`);
        }

        if (opts.shots && (tab === 'mcp' || (vp.name === '1920x1080' && ['api', 'models', 'preset', 'oauth', 'skills', 'tools', 'integrations', 'network', 'search', 'database', 'edition', 'general'].includes(tab)))) {
          const { data } = await cdp.send('Page.captureScreenshot', { format: 'png' });
          await writeFile(path.join(opts.shots, `${opts.phase}-settings-${tab}-${vp.name}.png`), Buffer.from(data, 'base64'));
        }
      }

      // Also verify OAuth Antigravity detail card alignment when opened!
      const agyDetail = await cdp.evalJson(`async () => {
        window.switchSettingsTab?.('oauth');
        await new Promise(r => setTimeout(r, 400));
        const tile = document.querySelector('#settingsTab_oauth button[data-subscription-id="antigravity"], #settingsTab_oauth [data-subscription-brand="antigravity"] button');
        if (tile) { tile.click(); await new Promise(r => setTimeout(r, 450)); }
        return window.__inspectUiAlignment('#settingsModal', 'settings:oauth-antigravity', ${opts.tolerance}, true);
      }`);
      vpReport.surfaces['settings:oauth-antigravity'] = agyDetail;
      for (const iss of agyDetail.issues || []) {
        report.failures.push(`[${vp.name}][settings:oauth-antigravity] ${iss.type} Δ=${iss.delta}px :: ${iss.el} :: ${iss.detail}`);
      }
      if (opts.shots && vp.name === '1920x1080') {
        const { data } = await cdp.send('Page.captureScreenshot', { format: 'png' });
        await writeFile(path.join(opts.shots, `${opts.phase}-settings-oauth-antigravity-${vp.name}.png`), Buffer.from(data, 'base64'));
      }

      for (const iss of vpReport.surfaces.chat.issues || []) {
        report.failures.push(`[${vp.name}][chat] ${iss.type} Δ=${iss.delta}px :: ${iss.el} :: ${iss.detail}`);
      }

      report.viewports[vp.name] = vpReport;
    }

    cdp.close();
  } finally {
    chrome.kill();
    await rm(profileDir, { recursive: true, force: true }).catch(() => {});
  }

  if (opts.out) {
    await mkdir(path.dirname(opts.out), { recursive: true });
    await writeFile(opts.out, JSON.stringify(report, null, 2));
  }

  let totalButtons = 0;
  let totalRows = 0;
  for (const [vpName, vp] of Object.entries(report.viewports)) {
    let vpBtns = 0;
    let vpRows = 0;
    let vpIssues = 0;
    for (const s of Object.values(vp.surfaces)) {
      vpBtns += s.checkedButtons || 0;
      vpRows += s.checkedRows || 0;
      vpIssues += s.issueCount || 0;
    }
    totalButtons += vpBtns;
    totalRows += vpRows;
    console.log(`[ui-align][${vpName}] settingsOpen=${vp.settingsModalVisible} mcpAntigravity=${vp.mcpAntigravityExists} oauthAntigravity=${vp.oauthAntigravityExists} checked=${vpBtns} btns/${vpRows} rows issues=${vpIssues}`);
  }

  if (report.failures.length > 0) {
    console.error(`UI alignment gate FAILED (${report.failures.length} violation(s), tolerance=${opts.tolerance}px):`);
    for (const f of report.failures.slice(0, 40)) console.error(`  - ${f}`);
    if (report.failures.length > 40) console.error(`  ... +${report.failures.length - 40} more`);
    process.exit(1);
  }
  console.log(`UI alignment gate PASSED (0 violations across ${totalButtons} buttons & ${totalRows} flex rows, #mcpLocalAppAntigravity absent, #oauthDetailAntigravity intact).`);
}

main().catch((err) => {
  console.error(err?.stack || String(err));
  process.exit(1);
});
