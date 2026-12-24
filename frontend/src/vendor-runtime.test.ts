// @vitest-environment jsdom
/** The application and sandboxed artifacts share the locked math renderer. */
import artifactSource from '../../static/vendor/katex/katex.min.js?raw';
import lock from '../../package-lock.json';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { createMarkdownRenderer, type MarkdownRenderEnvironment } from './markdown';
import markdownSectionSource from './runtime/sections/core/markdown.js?raw';
import {
  canEnsureHljsLanguage,
  ensureHljsLanguage,
  hljs,
  loadKatex,
  type KatexModule,
} from './vendor-runtime';

function artifactKatex(): KatexModule {
  const sandbox = {} as { katex: KatexModule };
  // Exercise the browser UMD branch with an isolated global binding.
  new Function('self', 'exports', 'module', 'define', artifactSource)(sandbox);
  return sandbox.katex;
}

describe('math dependency delivery', () => {
  it('uses the same locked version in the application and artifact renderer', async () => {
    const app = await loadKatex();
    expect(app.version).toBe(lock.packages['node_modules/katex'].version);
    expect(artifactKatex().version).toBe(app.version);
  });

  it.each(['application', 'artifact'] as const)('%s ignores inherited trust permission', async (surface) => {
    const renderer = surface === 'application' ? await loadKatex() : artifactKatex();
    const options = Object.create({ trust: true });
    options.throwOnError = false;
    const host = document.createElement('div');
    host.innerHTML = renderer.renderToString('\\href{javascript:alert(1)}{untrusted}', options);
    expect(host.querySelector('[href^="javascript:"]')).toBeNull();
    expect(host.textContent).toContain('untrusted');
  });
});

describe('highlight.js lazy grammar delivery', () => {
  it('registers sql on demand without taxing the eager startup graph', async () => {
    expect(canEnsureHljsLanguage('sql')).toBe(true);
    expect(await ensureHljsLanguage('sql')).toBe(true);
    expect(hljs.getLanguage('sql')).toBeDefined();
  });
});

interface Deferred<T> {
  promise: Promise<T>;
  resolve(value: T): void;
  reject(reason?: unknown): void;
}

function createDeferred<T>(): Deferred<T> {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

async function flushMicrotasks(turns = 6): Promise<void> {
  for (let i = 0; i < turns; i += 1) {
    await Promise.resolve();
  }
}

describe('markdown vendor lazy delivery', () => {
  afterEach(() => {
    vi.doUnmock('./markdown-vendors');
    vi.doUnmock('./markdown-policy');
    vi.resetModules();
    vi.restoreAllMocks();
  });

  it('starts null, removes static exports, loads singleflight, and installs policy once before publishing', async () => {
    vi.resetModules();
    const fakeMarked = {
      setOptions: vi.fn(),
      use: vi.fn(),
      parse: vi.fn((src: string) => `<p>${src}</p>`),
    };
    const fakeDOMPurify = {
      sanitize: vi.fn((html: string) => html),
    };
    let allowLoad = false;
    const factoryStarted = createDeferred<void>();
    const vendorLoad = createDeferred<{ marked: typeof fakeMarked; DOMPurify: typeof fakeDOMPurify }>();
    const vendorFactory = vi.fn(() => {
      if (!allowLoad) throw new Error('markdown-vendors must not be imported eagerly');
      factoryStarted.resolve();
      return vendorLoad.promise;
    });
    vi.doMock('./markdown-vendors', vendorFactory);

    const policyOrder: Array<{ markedBefore: unknown; purifyBefore: unknown }> = [];
    const installMarkdownPolicy = vi.fn(() => {
      policyOrder.push({
        markedBefore: mod.getLoadedMarked(),
        purifyBefore: mod.getLoadedDOMPurify(),
      });
      return true;
    });
    vi.doMock('./markdown-policy', () => ({ installMarkdownPolicy }));

    const mod = await import('./vendor-runtime');
    expect('marked' in mod).toBe(false);
    expect('DOMPurify' in mod).toBe(false);
    expect(mod.getLoadedMarked()).toBeNull();
    expect(mod.getLoadedDOMPurify()).toBeNull();
    expect(vendorFactory).not.toHaveBeenCalled();

    allowLoad = true;
    const first = mod.ensureMarkdownVendors();
    const second = mod.ensureMarkdownVendors();
    expect(first).toBe(second);
    await factoryStarted.promise;
    expect(vendorFactory).toHaveBeenCalledTimes(1);
    expect(mod.getLoadedMarked()).toBeNull();
    expect(mod.getLoadedDOMPurify()).toBeNull();

    vendorLoad.resolve({ marked: fakeMarked, DOMPurify: fakeDOMPurify });
    await Promise.all([first, second]);

    expect(installMarkdownPolicy).toHaveBeenCalledTimes(1);
    expect(installMarkdownPolicy).toHaveBeenCalledWith(fakeMarked);
    expect(policyOrder).toEqual([{ markedBefore: null, purifyBefore: null }]);
    expect(mod.getLoadedMarked()).toBe(fakeMarked);
    expect(mod.getLoadedDOMPurify()).toBe(fakeDOMPurify);

    await mod.ensureMarkdownVendors();
    expect(vendorFactory).toHaveBeenCalledTimes(1);
    expect(installMarkdownPolicy).toHaveBeenCalledTimes(1);
  });

  it('clears the cached promise on load or policy rejection so a subsequent retry succeeds', async () => {
    vi.resetModules();
    const fakeMarked = {
      setOptions: vi.fn(),
      use: vi.fn(),
      parse: vi.fn((src: string) => `<p>${src}</p>`),
    };
    const fakeDOMPurify = {
      sanitize: vi.fn((html: string) => html),
    };
    let attempts = 0;
    vi.doMock('./markdown-vendors', async () => {
      attempts += 1;
      if (attempts === 1) throw new Error('chunk fetch failed');
      return { marked: fakeMarked, DOMPurify: fakeDOMPurify };
    });
    let policyAttempts = 0;
    const installMarkdownPolicy = vi.fn(() => {
      policyAttempts += 1;
      if (policyAttempts === 1) throw new Error('policy init failed');
      return true;
    });
    vi.doMock('./markdown-policy', () => ({ installMarkdownPolicy }));

    const mod = await import('./vendor-runtime');
    const firstAttempt = mod.ensureMarkdownVendors();
    await expect(firstAttempt).rejects.toMatchObject({
      cause: expect.objectContaining({ message: 'chunk fetch failed' }),
    });
    expect(mod.getLoadedMarked()).toBeNull();
    expect(mod.getLoadedDOMPurify()).toBeNull();
    expect(installMarkdownPolicy).not.toHaveBeenCalled();

    // Vitest caches a resolved vi.doMock factory once imported; simulate a
    // second rejection inside installMarkdownPolicy and verify retry resets too.
    const secondAttempt = mod.ensureMarkdownVendors();
    expect(secondAttempt).not.toBe(firstAttempt);
    await expect(secondAttempt).rejects.toThrow('policy init failed');
    expect(mod.getLoadedMarked()).toBeNull();
    expect(mod.getLoadedDOMPurify()).toBeNull();

    const thirdAttempt = mod.ensureMarkdownVendors();
    expect(thirdAttempt).not.toBe(secondAttempt);
    await thirdAttempt;
    expect(attempts).toBe(2);
    expect(installMarkdownPolicy).toHaveBeenCalledTimes(2);
    expect(mod.getLoadedMarked()).toBe(fakeMarked);
    expect(mod.getLoadedDOMPurify()).toBe(fakeDOMPurify);
  });

  it('fails closed to escaped <pre> before load and upgrades to sanitized policy HTML once loaded', async () => {
    vi.resetModules();
    const mod = await import('./vendor-runtime');
    expect(mod.getLoadedMarked()).toBeNull();
    expect(mod.getLoadedDOMPurify()).toBeNull();

    const renderer = createMarkdownRenderer({
      maximumCacheEntries: 16,
      getEnvironment: () => ({
        document,
        parser: mod.getLoadedMarked() as unknown as MarkdownRenderEnvironment['parser'],
        sanitizer: mod.getLoadedDOMPurify(),
        highlighter: null,
        mathRenderer: null,
        basePath: '',
        projectActive: false,
      }),
      ensureMath: () => undefined,
    });

    const sample = '**hi** <script>alert(1)</script><img src=x onerror=alert(1)> ~keep~ ~~gone~~';
    expect(renderer.render('')).toBe('');
    const fallback = renderer.render(sample);
    expect(fallback).toMatch(/^<pre style="white-space:pre-wrap">[\s\S]*<\/pre>$/);
    expect(fallback).toContain('&lt;script&gt;');
    expect(fallback).toContain('&lt;img');
    expect(fallback).not.toContain('<script');
    expect(fallback).not.toContain('<img');
    expect(mod.getLoadedMarked()).toBeNull();

    await mod.ensureMarkdownVendors();
    expect(mod.getLoadedMarked()).not.toBeNull();
    expect(mod.getLoadedDOMPurify()).not.toBeNull();

    const upgraded = renderer.render(sample);
    expect(upgraded).toContain('<strong>hi</strong>');
    expect(upgraded).toContain('~keep~');
    expect(upgraded).toContain('<del>gone</del>');
    expect(upgraded).not.toContain('<script');
    expect(upgraded).not.toContain('onerror');
    renderer.dispose();
  });

  it('coalesces lazy loads in core/markdown.js, re-renders mounted active conversation once, skips hidden world, and retries after failure', async () => {
    const instantiate = (opts: {
      worldHidden: () => boolean;
      activeConvId: () => string | null;
      isMounted: (id: string) => boolean;
    }) => {
      let parser: { parse(src: string): string } | null = null;
      let sanitizer: { sanitize(html: string): string } | null = null;
      let currentDeferred: Deferred<void> | null = null;
      const ensureMarkdownVendors = vi.fn(() => {
        if (parser && sanitizer) return Promise.resolve();
        if (!currentDeferred) {
          currentDeferred = createDeferred<void>();
        }
        return currentDeferred.promise;
      });
      const requestAuthoritativeConversationRender = vi.fn();
      const disposeConversation = vi.fn();
      const runtimeScope: Record<string, unknown> = {
        requestAuthoritativeConversationRender,
      };
      Object.defineProperty(runtimeScope, 'activeConvId', {
        get: () => opts.activeConvId(),
      });
      const _conversationSurfaceController = {
        isMounted: vi.fn((id: string) => opts.isMounted(id)),
        disposeConversation,
      };
      const build = new Function(
        'createMarkdownRenderer',
        'getLoadedMarked',
        'getLoadedDOMPurify',
        'ensureMarkdownVendors',
        'runtimeScope',
        '_worldHidesClassicChrome',
        '_conversationSurfaceController',
        '_i18nLang',
        't',
        `${markdownSectionSource}\nreturn { renderMarkdown, markdownRenderer };`,
      );
      const { renderMarkdown, markdownRenderer } = build(
        createMarkdownRenderer,
        () => parser,
        () => sanitizer,
        ensureMarkdownVendors,
        runtimeScope,
        opts.worldHidden,
        _conversationSurfaceController,
        'en',
        (key: string) => key,
      ) as {
        renderMarkdown: (text: string, options?: Record<string, unknown>) => string;
        markdownRenderer: { dispose(): void };
      };
      return {
        renderMarkdown,
        markdownRenderer,
        ensureMarkdownVendors,
        requestAuthoritativeConversationRender,
        disposeConversation,
        resolveVendors() {
          parser = { parse: (src) => `<p>${src}</p>` };
          sanitizer = { sanitize: (html) => html };
          currentDeferred?.resolve();
        },
        rejectVendors(error: Error) {
          const d = currentDeferred;
          currentDeferred = null;
          d?.reject(error);
        },
      };
    };

    const warnSpy = vi.spyOn(console, 'warn').mockImplementation(() => {});
    let active: string | null = 'conv-1';
    let worldHidden = false;
    const mounted = new Set(['conv-1']);
    const harness = instantiate({
      worldHidden: () => worldHidden,
      activeConvId: () => active,
      isMounted: (id) => mounted.has(id),
    });

    expect(harness.renderMarkdown('')).toBe('');
    expect(harness.ensureMarkdownVendors).not.toHaveBeenCalled();

    const first = harness.renderMarkdown('<b>one</b>');
    const second = harness.renderMarkdown('<b>two</b>');
    expect(first).toBe('<pre style="white-space:pre-wrap">&lt;b&gt;one&lt;/b&gt;</pre>');
    expect(second).toBe('<pre style="white-space:pre-wrap">&lt;b&gt;two&lt;/b&gt;</pre>');
    expect(harness.ensureMarkdownVendors).toHaveBeenCalledTimes(1);

    harness.rejectVendors(new Error('offline'));
    await flushMicrotasks();
    expect(warnSpy).toHaveBeenCalledTimes(1);
    expect(harness.requestAuthoritativeConversationRender).not.toHaveBeenCalled();
    expect(harness.disposeConversation).not.toHaveBeenCalled();

    harness.renderMarkdown('retry-1');
    harness.renderMarkdown('retry-2');
    expect(harness.ensureMarkdownVendors).toHaveBeenCalledTimes(2);
    harness.resolveVendors();
    await flushMicrotasks();

    expect(harness.disposeConversation).toHaveBeenCalledTimes(1);
    expect(harness.disposeConversation).toHaveBeenCalledWith('conv-1');
    expect(harness.requestAuthoritativeConversationRender).toHaveBeenCalledTimes(1);
    expect(harness.requestAuthoritativeConversationRender).toHaveBeenCalledWith(
      'conv-1',
      { force: true, forceScroll: false, hydrate: false },
    );
    expect(harness.renderMarkdown('after')).toBe('<p>after</p>');
    expect(harness.ensureMarkdownVendors).toHaveBeenCalledTimes(2);
    harness.markdownRenderer.dispose();

    // Hidden `#/world` desktop/office view still loads vendors on demand without
    // disposing or repainting the hidden chat column.
    worldHidden = true;
    const worldHarness = instantiate({
      worldHidden: () => worldHidden,
      activeConvId: () => 'conv-world',
      isMounted: () => true,
    });
    expect(worldHarness.renderMarkdown('deliverable')).toBe(
      '<pre style="white-space:pre-wrap">deliverable</pre>',
    );
    worldHarness.resolveVendors();
    await flushMicrotasks();
    expect(worldHarness.disposeConversation).not.toHaveBeenCalled();
    expect(worldHarness.requestAuthoritativeConversationRender).not.toHaveBeenCalled();
    expect(worldHarness.renderMarkdown('deliverable')).toBe('<p>deliverable</p>');
    worldHarness.markdownRenderer.dispose();
  });
});
