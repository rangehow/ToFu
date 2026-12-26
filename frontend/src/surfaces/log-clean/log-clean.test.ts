// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import { getMountedSurfaces } from '../runtime';
import {
  createLogCleanController,
  type LogCleanPorts,
  type LogCleanResult,
} from './index';

function mountFixtureDom(): HTMLTextAreaElement {
  document.body.innerHTML = `
    <div class="log-clean-banner" id="logCleanBanner" style="display:none">
      <div id="logCleanInfo"></div>
      <div id="logCleanDetails"></div>
      <button id="aiCompressBtn">AI压缩</button>
    </div>
    <textarea id="userInput"></textarea>
    <div id="previewModal"><div id="previewBody"></div></div>
  `;
  return document.getElementById('userInput') as HTMLTextAreaElement;
}

const SAMPLE_LOG = Array.from({ length: 6 }, (_, i) => `INFO line ${i} <script>alert(1)</script>`).join('\n');
const SAMPLE_RESULT: LogCleanResult = {
  originalText: SAMPLE_LOG,
  cleanedText: 'INFO summary line',
  savedChars: 120,
  savedPct: 68,
  totalLines: 6,
  ops: [
    { desc: 'Removed ANSI & <img onerror=x> noise' },
    { desc: 'Collapsed 4 repeated lines' },
  ],
};

describe('LogCleanSurface', () => {
  afterEach(() => {
    document.body.innerHTML = '';
  });

  it('fast-paths short inputs, drops superseded detection requests, renders safely with lit-html, and applies cleanup', async () => {
    const resolvers: Array<(v: LogCleanResult | null) => void> = [];
    const cleanLog = vi.fn(() => new Promise<LogCleanResult | null>(resolve => { resolvers.push(resolve); }));
    const compressLog = vi.fn(async () => ({ compressed: 'compact log', model: 'haiku' }));
    const debugLog = vi.fn();
    let mirroredPending: LogCleanResult | null = null;

    const input = mountFixtureDom();
    input.value = `prefix\n${SAMPLE_LOG}\nsuffix`;

    const ports: LogCleanPorts = {
      t: (key, vars) => {
        if (key === 'logClean.banner') {
          return `Save <strong>${vars?.chars}</strong> (<strong>${vars?.pct}%</strong>)`;
        }
        return vars ? `${key}|${JSON.stringify(vars)}` : key;
      },
      cleanLog,
      compressLog,
      debugLog,
      onPendingChange: p => { mirroredPending = p; },
    };

    const ctrl = createLogCleanController(ports);

    // Short text never invokes backend
    expect(await ctrl.detectLogNoise('a\nb\nc')).toBeNull();
    expect(cleanLog).not.toHaveBeenCalled();

    // Generation guard drops superseded in-flight responses
    const first = ctrl.detectLogNoise(SAMPLE_LOG);
    const second = ctrl.detectLogNoise(`${SAMPLE_LOG}\nextra`);
    resolvers[1](SAMPLE_RESULT);
    resolvers[0]({ ...SAMPLE_RESULT, savedChars: 999 });
    expect(await second).toEqual(SAMPLE_RESULT);
    expect(await first).toBeNull();

    // Banner mounts with provenance, safe <strong> formatting, and escaped op text
    ctrl.showLogCleanBanner(SAMPLE_RESULT);
    const banner = document.getElementById('logCleanBanner')!;
    expect(banner.style.display).toBe('flex');
    expect(banner.dataset.surface).toBe('log-clean');
    expect(banner.dataset.surfaceOwner).toBe('frontend/src/surfaces/log-clean/index.ts');
    expect(document.getElementById('logCleanInfo')!.querySelectorAll('strong').length).toBe(2);
    expect(document.getElementById('logCleanDetails')!.querySelectorAll('img').length).toBe(0);
    expect(document.getElementById('logCleanDetails')!.textContent).toContain('<img onerror=x>');
    expect(mirroredPending).toEqual(SAMPLE_RESULT);

    // Preview opens declarative lit-html surface without executing HTML in logs
    ctrl.previewLogClean();
    expect(document.getElementById('previewModal')!.classList.contains('open')).toBe(true);
    expect(getMountedSurfaces().some(entry => entry.id === 'log-clean-preview')).toBe(true);
    expect(document.getElementById('previewBody')!.querySelectorAll('script').length).toBe(0);
    expect(document.getElementById('previewBody')!.textContent).toContain('<script>alert(1)</script>');

    // Apply replaces original log slice in textarea and hides banner + disposes preview
    ctrl.applyLogClean();
    expect(input.value).toBe('prefix\nINFO summary line\nsuffix');
    expect(banner.style.display).toBe('none');
    expect(mirroredPending).toBeNull();
    expect(getMountedSurfaces().some(entry => entry.id === 'log-clean-preview')).toBe(false);
    expect(debugLog).toHaveBeenCalledWith(expect.stringContaining('saved 120 chars'), 'success');
  });

  it('handles AI compression success and retry state on failure', async () => {
    const input = mountFixtureDom();
    input.value = SAMPLE_LOG;
    const debugLog = vi.fn();
    let shouldFail = true;
    const compressLog = vi.fn(async () => {
      if (shouldFail) throw new Error('rate limited');
      return { compressed: 'condensed', model: 'fast-model' };
    });

    const ctrl = createLogCleanController({
      t: key => key,
      cleanLog: async () => SAMPLE_RESULT,
      compressLog,
      debugLog,
    });

    ctrl.showLogCleanBanner(SAMPLE_RESULT);
    await ctrl.aiCompressLog();
    const btn = document.getElementById('aiCompressBtn') as HTMLButtonElement;
    expect(btn.disabled).toBe(false);
    expect(btn.textContent).toContain('logClean.retry');
    expect(debugLog).toHaveBeenCalledWith(expect.stringContaining('rate limited'), 'error');

    shouldFail = false;
    await ctrl.aiCompressLog();
    expect(input.value).toBe('condensed');
    expect(document.getElementById('logCleanBanner')!.style.display).toBe('none');
  });

  it('preserves $&, $\x27, and $$ literally during replacement and dispatches an input event', () => {
    const input = mountFixtureDom();
    const inputEvents = vi.fn();
    input.addEventListener('input', inputEvents);
    input.value = `before\n${SAMPLE_LOG}\nafter`;
    const ctrl = createLogCleanController({
      t: key => key,
      cleanLog: async () => SAMPLE_RESULT,
      compressLog: async () => null,
    });
    ctrl.showLogCleanBanner({
      ...SAMPLE_RESULT,
      cleanedText: "awk '{print $& $$ $1}'",
    });
    ctrl.applyLogClean();
    expect(input.value).toBe("before\nawk '{print $& $$ $1}'\nafter");
    expect(inputEvents).toHaveBeenCalledTimes(1);
  });
});
