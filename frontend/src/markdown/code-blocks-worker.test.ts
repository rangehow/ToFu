// @vitest-environment jsdom

import { describe, expect, it, vi } from 'vitest';
import { createMarkdownRenderer } from './index';
import { createHighlightWorkerClient } from './highlight-worker-client';

function createDeferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((r) => { resolve = r; });
  return { promise, resolve };
}

describe('async Web Worker code highlighting', () => {
  it('offloads highlighting off the render call, upgrades mounted DOM, and serves exact cache hits synchronously', async () => {
    const deferred = createDeferred<string | null>();
    const highlightCodeAsync = vi.fn().mockReturnValue(deferred.promise);
    const syncHighlight = vi.fn().mockReturnValue({ value: '<span class="sync">sync</span>' });

    const renderer = createMarkdownRenderer({
      maximumCacheEntries: 16,
      ensureMath: () => {},
      highlightCodeAsync,
      getEnvironment: () => ({
        document,
        parser: {
          parse: (src: string) => `<pre><code class="language-rust">${src}</code></pre>`,
        },
        sanitizer: { sanitize: (html: string) => html },
        highlighter: {
          getLanguage: () => true,
          highlight: syncHighlight,
          highlightAuto: syncHighlight,
        },
        mathRenderer: null,
        basePath: '',
        projectActive: false,
      }),
    });

    const host = document.createElement('div');
    document.body.appendChild(host);
    try {
      const initial = renderer.render('fn main() {}');
      expect(syncHighlight).not.toHaveBeenCalled();
      host.innerHTML = initial;
      const codeEl = host.querySelector('code')!;
      expect(codeEl.dataset.markdownHlToken).toBe('1');
      expect(codeEl.textContent).toBe('fn main() {}');
      await Promise.resolve();
      expect(highlightCodeAsync).toHaveBeenCalledTimes(1);

      deferred.resolve('<span class="hljs-keyword">fn</span> main() {}');
      await new Promise((resolve) => setTimeout(resolve, 0));

      expect(codeEl.innerHTML).toBe('<span class="hljs-keyword">fn</span> main() {}');
      expect(codeEl.dataset.markdownHlToken).toBeUndefined();

      // Subsequent render reuses cached highlighted HTML synchronously without re-querying worker.
      const second = renderer.render('fn main() {}');
      expect(second).toContain('<span class="hljs-keyword">fn</span> main() {}');
      expect(highlightCodeAsync).toHaveBeenCalledTimes(1);
    } finally {
      renderer.dispose();
      host.remove();
    }
  });

  it('falls back to synchronous highlighter when async worker returns null', async () => {
    const syncHighlight = vi.fn().mockReturnValue({ value: '<span class="fallback">ok</span>' });
    const renderer = createMarkdownRenderer({
      maximumCacheEntries: 8,
      ensureMath: () => {},
      highlightCodeAsync: async () => null,
      getEnvironment: () => ({
        document,
        parser: {
          parse: (src: string) => `<pre><code class="language-ts">${src}</code></pre>`,
        },
        sanitizer: { sanitize: (html: string) => html },
        highlighter: {
          getLanguage: () => true,
          highlight: syncHighlight,
          highlightAuto: syncHighlight,
        },
        mathRenderer: null,
        basePath: '',
        projectActive: false,
      }),
    });

    const host = document.createElement('div');
    document.body.appendChild(host);
    try {
      host.innerHTML = renderer.render('const x = 1;');
      await new Promise((resolve) => setTimeout(resolve, 0));
      expect(syncHighlight).toHaveBeenCalledTimes(1);
      expect(host.querySelector('code')!.innerHTML).toBe('<span class="fallback">ok</span>');
    } finally {
      renderer.dispose();
      host.remove();
    }
  });

  it('deduplicates concurrent requests and cleans up on dispose', async () => {
    const posted: unknown[] = [];
    const fakeWorker = {
      onmessage: null as ((event: MessageEvent) => void) | null,
      onerror: null as (() => void) | null,
      postMessage(msg: unknown) { posted.push(msg); },
      terminate: vi.fn(),
    };
    const originalWorker = globalThis.Worker;
    globalThis.Worker = function FakeWorker() {} as unknown as typeof Worker;
    try {
      const client = createHighlightWorkerClient(() => fakeWorker as unknown as Worker);
      const p1 = client.highlight('let a = 1;', 'js');
      const p2 = client.highlight('let a = 1;', 'js');
      expect(posted).toHaveLength(1);
      fakeWorker.onmessage?.({ data: { id: 1, html: '<span>let</span> a = 1;' } } as MessageEvent);
      expect(await Promise.all([p1, p2])).toEqual([
        '<span>let</span> a = 1;',
        '<span>let</span> a = 1;',
      ]);

      const pending = client.highlight('let b = 2;', 'js');
      client.dispose();
      expect(fakeWorker.terminate).toHaveBeenCalledTimes(1);
      expect(await pending).toBeNull();
    } finally {
      globalThis.Worker = originalWorker;
    }
  });
});
