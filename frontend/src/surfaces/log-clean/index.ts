/**
 * Responsibility: lazy declarative lit-html surface owner for Log Noise
 * Detection & Cleaning (banner, rule-based replacement, AI compression, and
 * before/after preview modal). Keeps server-side heuristics authoritative via
 * POST /api/v4/logs/clean and POST /api/v4/logs/compress.
 * Entry points: LogCleanPreviewSurface, createLogCleanController, runtime helpers.
 * Dependencies: ../runtime, ./view, ../../i18n, ../../feature-registry.
 */
import '../../styles/application/10-log-clean.css';
import { render } from 'lit-html';
import { t as defaultT } from '../../i18n';
import { getFeatureBinding, writeLiveRuntimeBinding } from '../../feature-registry';
import { markSurface } from '../provenance';
import { defineSurface, type SurfaceHandle } from '../runtime';
import {
  renderAiCompressButton,
  renderLogCleanDetails,
  renderLogCleanInfo,
  renderLogCleanPreview,
  type AiCompressStatus,
  type LogCleanResult,
  type LogCleanTranslate,
} from './view';

export type { LogCleanOperation, LogCleanResult } from './view';

export interface LogCleanPorts {
  t?: LogCleanTranslate;
  doc?: Document;
  cleanLog(text: string): Promise<LogCleanResult | null>;
  compressLog(text: string): Promise<{ compressed?: string; model?: string } | null>;
  debugLog?(message: string, level: 'success' | 'warn' | 'error'): void;
  onPendingChange?(pending: LogCleanResult | null): void;
}

export const LogCleanPreviewSurface = defineSurface<LogCleanResult, { t: LogCleanTranslate }>({
  id: 'log-clean-preview',
  owner: 'frontend/src/surfaces/log-clean/index.ts',
  render: (result, ports) => renderLogCleanPreview(result, ports.t),
});

export function createLogCleanController(ports: LogCleanPorts) {
  const fallbackT = defaultT as LogCleanTranslate;
  const translate: LogCleanTranslate = ports.t || ((key, vars) => fallbackT(key, vars));
  const doc = ports.doc || document;

  let pending: LogCleanResult | null = null;
  let reqGen = 0;
  let previewHandle: SurfaceHandle<LogCleanResult> | null = null;

  function setPending(next: LogCleanResult | null): void {
    pending = next;
    ports.onPendingChange?.(next);
  }

  function getActiveTextarea(): HTMLTextAreaElement | null {
    return doc.getElementById('userInput') as HTMLTextAreaElement | null;
  }

  function syncAiButton(status: AiCompressStatus, disabled: boolean): void {
    const btn = doc.getElementById('aiCompressBtn') as HTMLButtonElement | null;
    if (!btn) return;
    btn.disabled = disabled;
    render(renderAiCompressButton(status, translate), btn);
  }

  async function detectLogNoise(text: unknown): Promise<LogCleanResult | null> {
    if (!text || typeof text !== 'string') return null;
    // Fast-path: avoid round-trips for trivially short input.
    if (text.split('\n').length < 5) return null;

    const myGen = ++reqGen;
    try {
      const body = await ports.cleanLog(text);
      if (myGen !== reqGen) return null;
      if (!body || body.no_noise || !body.cleanedText) return null;
      return body;
    } catch (error) {
      if (myGen !== reqGen) return null;
      const msg = error instanceof Error ? error.message : String(error);
      ports.debugLog?.(`[LogClean] detection failed: ${msg}`, 'warn');
      return null;
    }
  }

  function showLogCleanBanner(result: LogCleanResult): void {
    setPending(result);
    const banner = doc.getElementById('logCleanBanner');
    const info = doc.getElementById('logCleanInfo');
    const details = doc.getElementById('logCleanDetails');
    if (!banner || !info || !details) return;

    markSurface(banner, 'log-clean', 'frontend/src/surfaces/log-clean/index.ts');
    render(renderLogCleanInfo(result, translate), info);
    render(renderLogCleanDetails(result), details);
    syncAiButton('idle', false);
    banner.style.display = 'flex';
  }

  function hideLogCleanBanner(): void {
    reqGen += 1;
    const banner = doc.getElementById('logCleanBanner');
    if (banner) banner.style.display = 'none';
    if (previewHandle) {
      previewHandle.dispose();
      previewHandle = null;
    }
    setPending(null);
  }

  function applyLogClean(): void {
    if (!pending) return;
    const input = getActiveTextarea();
    if (!input) return;
    const replacement = pending.cleanedText;
    input.value = input.value.replace(pending.originalText, () => replacement);
    input.dispatchEvent(new Event('input', { bubbles: true }));
    input.style.height = 'auto';
    input.style.height = `${Math.min(input.scrollHeight, 200)}px`;
    ports.debugLog?.(
      `Log noise cleaned: saved ${pending.savedChars} chars (${pending.savedPct}%)`,
      'success',
    );
    hideLogCleanBanner();
  }

  async function aiCompressLog(): Promise<void> {
    if (!pending) return;
    const btn = doc.getElementById('aiCompressBtn') as HTMLButtonElement | null;
    if (!btn) return;
    const originalText = pending.originalText;
    const expectedPending = pending;
    const myGen = ++reqGen;

    syncAiButton('compressing', true);

    try {
      const data = await ports.compressLog(originalText);
      if (myGen !== reqGen || pending !== expectedPending) return;
      const compressed = data?.compressed || '';
      if (!compressed.trim()) throw new Error('LLM returned empty result');

      const input = getActiveTextarea();
      if (!input) throw new Error('No active textarea');
      input.value = input.value.replace(originalText, () => compressed);
      input.dispatchEvent(new Event('input', { bubbles: true }));
      input.style.height = 'auto';
      input.style.height = `${Math.min(input.scrollHeight, 200)}px`;

      const savedChars = originalText.length - compressed.length;
      const savedPct = Math.round((savedChars / originalText.length) * 100);
      ports.debugLog?.(
        `AI log compress: ${originalText.length} → ${compressed.length} chars (saved ${savedPct}%, model: ${data?.model || '?'})`,
        'success',
      );
      hideLogCleanBanner();
    } catch (error) {
      if (myGen !== reqGen) return;
      const msg = error instanceof Error ? error.message : String(error);
      ports.debugLog?.(`[AI Compress] failed: ${msg}`, 'error');
      syncAiButton('retry', false);
    }
  }

  function previewLogClean(): void {
    if (!pending) return;
    const previewBody = doc.getElementById('previewBody');
    const previewModal = doc.getElementById('previewModal');
    if (!previewBody || !previewModal) return;

    if (previewHandle) {
      previewHandle.dispose();
      previewHandle = null;
    }
    previewBody.textContent = '';
    previewHandle = LogCleanPreviewSurface.mount(previewBody, pending, { t: translate });
    previewModal.classList.add('open');
  }

  return {
    detectLogNoise,
    showLogCleanBanner,
    hideLogCleanBanner,
    applyLogClean,
    aiCompressLog,
    previewLogClean,
    getPending: () => pending,
  };
}

let sharedController: ReturnType<typeof createLogCleanController> | null = null;

function runtimePorts(): LogCleanPorts {
  return {
    cleanLog: async (text: string) => {
      const api = getFeatureBinding('Api') as {
        logs?: { clean(value: string): Promise<LogCleanResult | null> };
      } | undefined;
      return api?.logs ? api.logs.clean(text) : null;
    },
    compressLog: async (text: string) => {
      const api = getFeatureBinding('Api') as {
        logs?: { compress(value: string): Promise<{ compressed?: string; model?: string } | null> };
      } | undefined;
      if (!api?.logs) throw new Error('logs API unavailable');
      return api.logs.compress(text);
    },
    debugLog: (message, level) => {
      const fn = getFeatureBinding('debugLog');
      if (typeof fn === 'function') (fn as (m: string, l: string) => void)(message, level);
    },
    onPendingChange: pending => {
      writeLiveRuntimeBinding('_pendingLogClean', pending);
    },
  };
}

export function getLogCleanController(): ReturnType<typeof createLogCleanController> {
  if (!sharedController) {
    sharedController = createLogCleanController(runtimePorts());
  }
  return sharedController;
}
