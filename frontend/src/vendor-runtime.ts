import { DOMPurify, marked } from './markdown-vendors';
// highlight.js ships as core + per-language grammars. The eager set below is
// reserved for grammars a conversation is likely to paint immediately; every
// other `common` grammar (including css, markdown, ini, and sql) registers on
// demand via ensureHljsLanguage(), so the main chunk does not pay for grammars
// a session may never render. Lazy grammars still highlight: the code-block
// projection re-highlights mounted blocks once the shared chunk arrives.
import hljs from 'highlight.js/lib/core';
import hljsJavascript from 'highlight.js/lib/languages/javascript';
import hljsJson from 'highlight.js/lib/languages/json';
import hljsPlaintext from 'highlight.js/lib/languages/plaintext';
// Syntax-highlight styles are owned by 00-design-tokens.css (--syntax-*) and
// 39-shell-polish.css (.hljs*) across Dark, Light, and Tofu themes, keeping
// highlight.js/styles/github-dark.css out of the main bundle.

hljs.registerLanguage('javascript', hljsJavascript);
hljs.registerLanguage('json', hljsJson);
hljs.registerLanguage('plaintext', hljsPlaintext);

const lazyHljsLanguageNames = new Set([
  'bash', 'c', 'console', 'cpp', 'csharp', 'css', 'diff', 'go', 'graphql',
  'html', 'ini', 'java', 'kotlin', 'latex', 'less', 'lua', 'makefile',
  'markdown', 'objectivec', 'patch', 'perl', 'php', 'php-template', 'py',
  'python', 'python-repl', 'r', 'ruby', 'rust', 'scala', 'scss', 'sh', 'shell',
  'sql', 'svg', 'swift', 'ts', 'typescript', 'vbnet', 'wasm', 'xml', 'yaml',
  'yml', 'zsh',
]);

let lazyHljsChunkPromise: Promise<typeof import('./hljs-lazy-langs')> | undefined;

/** Closed grammar admission before rendering reserves lazy-load work. */
export function canEnsureHljsLanguage(lang: string): boolean {
  return Boolean(hljs.getLanguage(lang)) || lazyHljsLanguageNames.has(lang);
}

/** Register a lazy highlight.js grammar exactly once; false when unknown. */
export function ensureHljsLanguage(lang: string): Promise<boolean> {
  if (hljs.getLanguage(lang)) return Promise.resolve(true);
  if (!lazyHljsLanguageNames.has(lang)) return Promise.resolve(false);
  if (!lazyHljsChunkPromise) {
    const pending = import('./hljs-lazy-langs').catch((error: unknown) => {
      if (lazyHljsChunkPromise === pending) lazyHljsChunkPromise = undefined;
      throw error;
    });
    lazyHljsChunkPromise = pending;
  }
  return lazyHljsChunkPromise.then(({ lazyHljsGrammars }) => {
    const grammar = lazyHljsGrammars[lang as keyof typeof lazyHljsGrammars];
    if (!grammar || hljs.getLanguage(lang)) return Boolean(grammar);
    hljs.registerLanguage(lang, grammar);
    return true;
  }).catch(() => false);
}

export { DOMPurify, hljs, marked };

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
