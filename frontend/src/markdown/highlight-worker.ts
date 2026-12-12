/**
 * Dedicated Web Worker for off-main-thread highlight.js tokenization.
 *
 * Registers the same eager grammar set as the main runtime and lazily imports
 * `../hljs-lazy-langs` inside the worker on demand, so heavy code blocks never
 * stall main-thread layout or scrolling.
 */
import hljs from 'highlight.js/lib/core';
import hljsBash from 'highlight.js/lib/languages/bash';
import hljsDiff from 'highlight.js/lib/languages/diff';
import hljsJavascript from 'highlight.js/lib/languages/javascript';
import hljsJson from 'highlight.js/lib/languages/json';
import hljsPlaintext from 'highlight.js/lib/languages/plaintext';
import hljsPython from 'highlight.js/lib/languages/python';
import hljsShell from 'highlight.js/lib/languages/shell';
import hljsTypescript from 'highlight.js/lib/languages/typescript';
import hljsXml from 'highlight.js/lib/languages/xml';
import hljsYaml from 'highlight.js/lib/languages/yaml';

hljs.registerLanguage('python', hljsPython);
hljs.registerLanguage('javascript', hljsJavascript);
hljs.registerLanguage('typescript', hljsTypescript);
hljs.registerLanguage('bash', hljsBash);
hljs.registerLanguage('shell', hljsShell);
hljs.registerLanguage('json', hljsJson);
hljs.registerLanguage('yaml', hljsYaml);
hljs.registerLanguage('xml', hljsXml);
hljs.registerLanguage('diff', hljsDiff);
hljs.registerLanguage('plaintext', hljsPlaintext);

const lazyLanguageNames = new Set([
  'c', 'cpp', 'csharp', 'css', 'diff', 'go', 'graphql', 'ini', 'java', 'kotlin',
  'latex', 'less', 'lua', 'makefile', 'markdown', 'objectivec', 'patch', 'perl', 'php',
  'php-template', 'python-repl', 'r', 'ruby', 'rust', 'scala', 'scss', 'sql',
  'swift', 'vbnet', 'wasm', 'yaml', 'yml',
]);

let lazyChunkPromise: Promise<typeof import('../hljs-lazy-langs')> | undefined;

async function ensureGrammar(language: string): Promise<boolean> {
  if (hljs.getLanguage(language)) return true;
  if (!lazyLanguageNames.has(language)) return false;
  if (!lazyChunkPromise) {
    const pending = import('../hljs-lazy-langs').catch((error: unknown) => {
      if (lazyChunkPromise === pending) lazyChunkPromise = undefined;
      throw error;
    });
    lazyChunkPromise = pending;
  }
  try {
    const { lazyHljsGrammars } = await lazyChunkPromise;
    const grammar = lazyHljsGrammars[language as keyof typeof lazyHljsGrammars];
    if (!grammar) return false;
    if (!hljs.getLanguage(language)) hljs.registerLanguage(language, grammar);
    return true;
  } catch {
    return false;
  }
}

export interface HighlightWorkerRequest {
  readonly id: number;
  readonly code: string;
  readonly language?: string;
}

export interface HighlightWorkerResponse {
  readonly id: number;
  readonly html: string | null;
}

interface WorkerGlobalLike {
  onmessage: ((event: MessageEvent<HighlightWorkerRequest>) => void) | null;
  postMessage(message: HighlightWorkerResponse): void;
}

const workerScope = globalThis as unknown as WorkerGlobalLike;

workerScope.onmessage = (event: MessageEvent<HighlightWorkerRequest>) => {
  const { id, code, language } = event.data;
  void (async () => {
    try {
      if (language) {
        const ready = await ensureGrammar(language);
        if (ready) {
          workerScope.postMessage({ id, html: hljs.highlight(code, { language }).value });
          return;
        }
      }
      workerScope.postMessage({ id, html: hljs.highlightAuto(code).value });
    } catch {
      workerScope.postMessage({ id, html: null });
    }
  })();
};
