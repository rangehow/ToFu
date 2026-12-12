/**
 * Lazy Web Worker client for off-main-thread syntax highlighting.
 *
 * Instantiates the worker on first request only when `Worker` is available;
 * deduplicates concurrent identical `(language, code)` requests and falls back
 * cleanly to `null` (caller uses synchronous fallback) on worker failure or
 * restricted hosts.
 */
import type { HighlightWorkerRequest, HighlightWorkerResponse } from './highlight-worker';

export interface HighlightWorkerClient {
  highlight(code: string, language?: string): Promise<string | null>;
  dispose(): void;
}

interface PendingJob {
  readonly key: string;
  readonly resolve: (html: string | null) => void;
}

export function createHighlightWorkerClient(
  createWorker: () => Worker = () =>
    new Worker(new URL('./highlight-worker.ts', import.meta.url), { type: 'module' }),
): HighlightWorkerClient {
  let worker: Worker | null = null;
  let disabled = false;
  let disposed = false;
  let nextId = 0;
  const pending = new Map<number, PendingJob>();
  const inflightByKey = new Map<string, Promise<string | null>>();

  function failAll(): void {
    const jobs = Array.from(pending.values());
    pending.clear();
    inflightByKey.clear();
    for (const job of jobs) job.resolve(null);
  }

  function ensureWorker(): Worker | null {
    if (disposed || disabled) return null;
    if (worker) return worker;
    if (typeof Worker !== 'function') {
      disabled = true;
      return null;
    }
    try {
      const instance = createWorker();
      instance.onmessage = (event: MessageEvent<HighlightWorkerResponse>) => {
        const { id, html } = event.data;
        const job = pending.get(id);
        if (!job) return;
        pending.delete(id);
        inflightByKey.delete(job.key);
        job.resolve(typeof html === 'string' ? html : null);
      };
      instance.onerror = () => {
        disabled = true;
        try { instance.terminate(); } catch { /* best-effort teardown */ }
        if (worker === instance) worker = null;
        failAll();
      };
      worker = instance;
      return instance;
    } catch {
      disabled = true;
      return null;
    }
  }

  return {
    highlight(code: string, language?: string): Promise<string | null> {
      if (disposed || disabled) return Promise.resolve(null);
      const key = `${language ?? ''}\u0000${code}`;
      const existing = inflightByKey.get(key);
      if (existing) return existing;
      const instance = ensureWorker();
      if (!instance) return Promise.resolve(null);
      const id = ++nextId;
      const promise = new Promise<string | null>((resolve) => {
        pending.set(id, { key, resolve });
        const payload: HighlightWorkerRequest = language === undefined
          ? { id, code }
          : { id, code, language };
        try {
          instance.postMessage(payload);
        } catch {
          pending.delete(id);
          inflightByKey.delete(key);
          disabled = true;
          try { instance.terminate(); } catch { /* best-effort teardown */ }
          if (worker === instance) worker = null;
          resolve(null);
        }
      });
      inflightByKey.set(key, promise);
      return promise;
    },
    dispose(): void {
      disposed = true;
      const instance = worker;
      worker = null;
      if (instance) {
        try { instance.terminate(); } catch { /* best-effort teardown */ }
      }
      failAll();
    },
  };
}
