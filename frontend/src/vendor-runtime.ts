import type { HLJSApi, HighlightOptions } from 'highlight.js';
import { escapeHtml } from './html-safety';
import { installMarkdownPolicy } from './markdown-policy';

export type MarkdownVendorsModule = typeof import('./markdown-vendors');
export type MarkedModule = MarkdownVendorsModule['marked'];
export type DOMPurifyInstance = MarkdownVendorsModule['DOMPurify'];

let loadedMarked: MarkedModule | null = null;
let loadedDOMPurify: DOMPurifyInstance | null = null;
let markdownPolicyInstalled = false;
let markdownVendorsPromise: Promise<void> | undefined;

/** Return the demand-loaded `marked` module once ready, or null before load. */
export function getLoadedMarked(): MarkedModule | null {
  return loadedMarked;
}

/** Return the demand-loaded `DOMPurify` instance once ready, or null before load. */
export function getLoadedDOMPurify(): DOMPurifyInstance | null {
  return loadedDOMPurify;
}

/** Load `marked` and `DOMPurify` once (singleflight) and install policy before publishing. */
export function ensureMarkdownVendors(): Promise<void> {
  if (loadedMarked && loadedDOMPurify) return Promise.resolve();
  if (!markdownVendorsPromise) {
    const pending = import('./markdown-vendors')
      .then((mod) => {
        if (!markdownPolicyInstalled) {
          installMarkdownPolicy(mod.marked);
          markdownPolicyInstalled = true;
        }
        loadedMarked = mod.marked;
        loadedDOMPurify = mod.DOMPurify;
      })
      .catch((error: unknown) => {
        if (markdownVendorsPromise === pending) markdownVendorsPromise = undefined;
        throw error;
      });
    markdownVendorsPromise = pending;
  }
  return markdownVendorsPromise;
}
// highlight.js core + every grammar live in the single lazy `hljs-lazy-langs`
// chunk (browsers also highlight off the main thread in `highlight-worker.ts`).
// Syntax-highlight styles are owned by 00-design-tokens.css (--syntax-*) and
// 39-shell-polish.css (.hljs*) across Dark, Light, and Tofu themes.
const lazyHljsLanguageNames = new Set([
  'bash', 'c', 'console', 'cpp', 'csharp', 'css', 'diff', 'go', 'graphql',
  'html', 'ini', 'java', 'javascript', 'js', 'json', 'kotlin', 'latex', 'less',
  'lua', 'makefile', 'markdown', 'objectivec', 'patch', 'perl', 'php',
  'php-template', 'plaintext', 'py', 'python', 'python-repl', 'r', 'ruby',
  'rust', 'scala', 'scss', 'sh', 'shell', 'sql', 'svg', 'swift', 'text', 'ts',
  'txt', 'typescript', 'vbnet', 'wasm', 'xml', 'yaml', 'yml', 'zsh',
]);

let loadedHljs: HLJSApi | null = null;
let lazyHljsChunkPromise: Promise<typeof import('./hljs-lazy-langs')> | undefined;

/** Synchronous facade over the demand-loaded highlight.js core. */
const hljs = {
  getLanguage(name: string) {
    return loadedHljs?.getLanguage(name);
  },
  highlight(code: string, options: HighlightOptions) {
    if (loadedHljs) return loadedHljs.highlight(code, options);
    return { value: escapeHtml(code) };
  },
  highlightAuto(code: string, languageSubset?: string[]) {
    if (loadedHljs) return loadedHljs.highlightAuto(code, languageSubset);
    return { value: escapeHtml(code) };
  },
  registerLanguage(languageName: string, language: Parameters<HLJSApi['registerLanguage']>[1]) {
    loadedHljs?.registerLanguage(languageName, language);
  },
};

/** Closed grammar admission before rendering reserves lazy-load work. */
export function canEnsureHljsLanguage(lang: string): boolean {
  return Boolean(loadedHljs?.getLanguage(lang)) || lazyHljsLanguageNames.has(lang);
}

/** Register a lazy highlight.js grammar exactly once; false when unknown. */
export function ensureHljsLanguage(lang: string): Promise<boolean> {
  if (loadedHljs?.getLanguage(lang)) return Promise.resolve(true);
  if (!lazyHljsLanguageNames.has(lang)) return Promise.resolve(false);
  if (!lazyHljsChunkPromise) {
    const pending = import('./hljs-lazy-langs').catch((error: unknown) => {
      if (lazyHljsChunkPromise === pending) lazyHljsChunkPromise = undefined;
      throw error;
    });
    lazyHljsChunkPromise = pending;
  }
  return lazyHljsChunkPromise.then(({ hljs: core, lazyHljsGrammars }) => {
    loadedHljs = core;
    if (core.getLanguage(lang)) return true;
    const grammar = lazyHljsGrammars[lang as keyof typeof lazyHljsGrammars];
    if (!grammar) return false;
    core.registerLanguage(lang, grammar);
    return true;
  }).catch(() => false);
}

export { hljs };

let sharedHighlightWorkerPromise:
  | Promise<import('./markdown/highlight-worker-client').HighlightWorkerClient>
  | undefined;

/** Off-main-thread syntax highlighting via a lazy Web Worker; returns null when unavailable. */
export function highlightCodeInWorker(code: string, language?: string): Promise<string | null> {
  if (typeof Worker !== 'function') return Promise.resolve(null);
  if (!sharedHighlightWorkerPromise) {
    const pending = import('./markdown/highlight-worker-client')
      .then(({ createHighlightWorkerClient }) => createHighlightWorkerClient())
      .catch((error: unknown) => {
        if (sharedHighlightWorkerPromise === pending) sharedHighlightWorkerPromise = undefined;
        throw error;
      });
    sharedHighlightWorkerPromise = pending;
  }
  return sharedHighlightWorkerPromise
    .then((client) => client.highlight(code, language))
    .catch(() => null);
}

export type KatexModule = typeof import('katex');
export type Html2Canvas = typeof import('html2canvas')['default'];

let katexPromise: Promise<KatexModule> | undefined;
let html2canvasPromise: Promise<Html2Canvas> | undefined;

export function loadKatex(): Promise<KatexModule> {
  // KaTeX's stylesheet travels with its lazy chunk: Vite extracts the CSS and
  // injects it before the chunk evaluates, replacing the legacy eager
  // static/vendor/katex/katex.min.css link on the shell page.
  if (!katexPromise) {
    const pending = Promise.all([
      import('katex'),
      import('katex/dist/katex.min.css'),
    ]).then(([module]) => module).catch((error: unknown) => {
      if (katexPromise === pending) katexPromise = undefined;
      throw error;
    });
    katexPromise = pending;
  }
  return katexPromise;
}

export function loadHtml2Canvas(): Promise<Html2Canvas> {
  if (!html2canvasPromise) {
    const pending = import('html2canvas')
      .then((module) => module.default)
      .catch((error: unknown) => {
        if (html2canvasPromise === pending) html2canvasPromise = undefined;
        throw error;
      });
    html2canvasPromise = pending;
  }
  return html2canvasPromise;
}
