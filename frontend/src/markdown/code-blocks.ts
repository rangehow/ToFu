/** Single-pass code DOM projection with an empty scratch tree after each call.
 * Entry point: createMarkdownCodeProjection. Dependencies: ports.
 * Lazy grammar completion upgrades this renderer's mounted, terminal code only.
 */
import type { MarkdownRenderEnvironment, MarkdownRendererPorts } from './ports';
import { selectionIntersects } from './deferred-enrichment';

const applyExcludedLanguages = new Set(['bash', 'shell', 'sh', 'console', 'terminal', 'cmd', 'powershell', 'zsh']);
let rendererSequence = 0;

export function createMarkdownCodeProjection(ports: MarkdownRendererPorts, invalidateCache: () => void,
  defer: (document: Document, job: () => boolean) => void) {
  const owner = String(++rendererSequence);
  const pendingLanguages = new Map<string, Promise<void>>();
  const pendingAsyncBlocks = new Set<string>();
  const asyncHighlightedHtml = new Map<string, string>();
  const asyncTokens = new Map<string, string>();
  let nextAsyncToken = 0;
  const maxHighlightedBlocks = Math.max(0, ports.maximumCacheEntries);
  let scratch: HTMLDivElement | null = null;
  let disposed = false;
  const report = (error: unknown) => ports.reportFailure?.(error);

  function tokenFor(key: string): string {
    let token = asyncTokens.get(key);
    if (!token) {
      token = String(++nextAsyncToken);
      asyncTokens.set(key, token);
    }
    return token;
  }

  function rememberAsyncHighlight(key: string, html: string): void {
    if (maxHighlightedBlocks === 0) return;
    if (asyncHighlightedHtml.has(key)) asyncHighlightedHtml.delete(key);
    asyncHighlightedHtml.set(key, html);
    while (asyncHighlightedHtml.size > maxHighlightedBlocks) {
      const oldest = asyncHighlightedHtml.keys().next().value;
      if (oldest === undefined) break;
      asyncHighlightedHtml.delete(oldest);
      asyncTokens.delete(oldest);
    }
  }

  function requestAsyncHighlight(
    key: string,
    token: string,
    text: string,
    language: string | undefined,
    environment: MarkdownRenderEnvironment,
  ): void {
    if (!ports.highlightCodeAsync || pendingAsyncBlocks.has(key)) return;
    pendingAsyncBlocks.add(key);
    void Promise.resolve()
      .then(() => (disposed ? null : ports.highlightCodeAsync!(text, language)))
      .then((highlighted) => {
        if (disposed) return;
        const current = ports.getEnvironment();
        if (current.document !== environment.document) return;
        if (highlighted !== null) {
          rememberAsyncHighlight(key, highlighted);
          // Unhighlighted blocks already returned `cacheable: false`, so they were
          // never stored in the outer markdown LRU cache. Do not wipe unrelated
          // cached markdown entries when one code block finishes async highlighting.
        }
        if (!environment.document) return;
        defer(environment.document, () => {
          const latest = ports.getEnvironment();
          if (latest.document !== environment.document) return true;
          let selected = false;
          for (const code of environment.document!.querySelectorAll<HTMLElement>(
            `code[data-markdown-renderer="${owner}"][data-markdown-hl-token="${token}"]`,
          )) {
            if (!code.isConnected || code.dataset.markdownStreaming === 'true') continue;
            if ((code.textContent ?? '') !== text) {
              delete code.dataset.markdownRenderer;
              delete code.dataset.markdownHlToken;
              continue;
            }
            if (selectionIntersects(code)) { selected = true; continue; }
            if (highlighted !== null) {
              code.innerHTML = highlighted;
            } else if (latest.highlighter) {
              try {
                code.innerHTML = language && latest.highlighter.getLanguage(language)
                  ? latest.highlighter.highlight(text, { language }).value
                  : latest.highlighter.highlightAuto(text).value;
              } catch (error) { report(error); }
            }
            delete code.dataset.markdownRenderer;
            delete code.dataset.markdownHlToken;
          }
          return !selected;
        });
      })
      .catch(report)
      .finally(() => { pendingAsyncBlocks.delete(key); });
  }

  function requestLanguage(language: string, environment: MarkdownRenderEnvironment): void {
    if (!ports.ensureHighlightLanguage || pendingLanguages.has(language)) return;
    const request = Promise.resolve().then(() => disposed ? false : ports.ensureHighlightLanguage!(language)).then(ready => {
      if (!ready || disposed) return;
      const current = ports.getEnvironment();
      if (current.document !== environment.document
        || current.highlighter !== environment.highlighter) return;
      invalidateCache();
      const highlighter = environment.highlighter;
      if (!highlighter?.getLanguage(language)) return;
      if (!environment.document) return;
      defer(environment.document, () => {
        const current = ports.getEnvironment();
        if (current.document !== environment.document || current.highlighter !== highlighter) return true;
        let selected = false;
        for (const code of environment.document!.querySelectorAll<HTMLElement>(
          `code[data-markdown-renderer="${owner}"]`)) {
          if (!code.isConnected || code.dataset.markdownStreaming === 'true'
            || !code.classList.contains(`language-${language}`)) continue;
          if (selectionIntersects(code)) { selected = true; continue; }
          try { code.innerHTML = highlighter.highlight(code.textContent ?? '', { language }).value; }
          catch (error) { report(error); }
          delete code.dataset.markdownRenderer;
        }
        return !selected;
      });
    }).catch(report).finally(() => pendingLanguages.delete(language));
    pendingLanguages.set(language, request);
  }

  return {
    owner,
    render(html: string, environment: MarkdownRenderEnvironment, streaming: boolean) {
      html = html.replace(/<pre><code class="language-([\w+-]+)[^"]*">/g,
        '<pre><div class="code-header"><span>$1</span><button class="copy-btn" data-tofu-action="copyCode(this)">Copy</button></div><code class="language-$1">')
        .replace(/<pre><code class="hljs">/g,
          '<pre><div class="code-header"><span>code</span><button class="copy-btn" data-tofu-action="copyCode(this)">Copy</button></div><code>')
        .replace(/<pre><code>/g,
          '<pre><div class="code-header"><span>code</span><button class="copy-btn" data-tofu-action="copyCode(this)">Copy</button></div><code>');
      if (!html.includes('<pre') || !environment.document) return { html, cacheable: true };
      if (!scratch || scratch.ownerDocument !== environment.document) scratch = environment.document.createElement('div');
      const node = scratch;
      let cacheable = true;
      try {
        node.innerHTML = html;
        for (const pre of node.querySelectorAll('pre')) {
          const code = pre.querySelector('code');
          if (!code) continue;
          const highlighter = environment.highlighter;
          if (!streaming && (highlighter || ports.highlightCodeAsync)) {
            const language = code.className.match(/language-([\w+-]+)/)?.[1];
            const text = code.textContent ?? '';
            if (ports.highlightCodeAsync) {
              const key = `${language ?? ''}\u0000${text}`;
              const cached = asyncHighlightedHtml.get(key);
              if (cached !== undefined) {
                asyncHighlightedHtml.delete(key);
                asyncHighlightedHtml.set(key, cached);
                code.innerHTML = cached;
              } else {
                const token = tokenFor(key);
                code.dataset.markdownRenderer = owner;
                code.dataset.markdownStreaming = 'false';
                code.dataset.markdownHlToken = token;
                cacheable = false;
                requestAsyncHighlight(key, token, text, language, environment);
              }
              code.classList.add('hljs');
            } else if (highlighter) {
              try {
                if (language && highlighter.getLanguage(language)) {
                  code.innerHTML = highlighter.highlight(text, { language }).value;
                } else if (language && ports.ensureHighlightLanguage
                  && (ports.canEnsureHighlightLanguage?.(language) ?? true)) {
                  // Skip synchronous multi-grammar highlightAuto() when the
                  // exact requested grammar is being lazy-loaded and will
                  // upgrade this node as soon as its bundle resolves.
                  code.dataset.markdownRenderer = owner;
                  code.dataset.markdownStreaming = 'false';
                  cacheable = false;
                  requestLanguage(language, environment);
                } else {
                  code.innerHTML = highlighter.highlightAuto(text).value;
                }
              } catch (error) { cacheable = false; report(error); }
              code.classList.add('hljs');
            }
          }
          const header = pre.querySelector('.code-header');
          if (environment.projectActive && header) {
            const language = header.querySelector('span')?.textContent?.trim().toLowerCase() ?? '';
            if (!applyExcludedLanguages.has(language) && (code.textContent ?? '').trim().split('\n').length > 3) {
              const button = environment.document.createElement('button');
              button.className = 'apply-btn'; button.textContent = 'Apply';
              button.setAttribute('data-tofu-action', 'openApplyModal(this)'); header.append(button);
            }
          }
          const rawCodeText = code.textContent ?? '';
          const lineCount = (rawCodeText.endsWith('\n') ? rawCodeText.slice(0, -1) : rawCodeText).split('\n').length;
          if (lineCount > 15) {
            pre.classList.add('code-long'); pre.dataset.collapsed = 'true';
            if (header) {
              const title = header.querySelector('span');
              if (title) title.textContent += ` · ${lineCount} lines`;
              const button = environment.document.createElement('button');
              button.className = 'code-collapse-btn'; button.textContent = 'Expand';
              button.setAttribute('data-tofu-action', 'toggleCodeBlock(this)');
              header.insertBefore(button, header.querySelector('.copy-btn'));
            }
          }
        }
        return { html: node.innerHTML, cacheable };
      } finally { node.replaceChildren(); }
    },
    dispose(): void {
      disposed = true;
      pendingLanguages.clear();
      pendingAsyncBlocks.clear();
      asyncHighlightedHtml.clear();
      asyncTokens.clear();
      scratch?.replaceChildren();
      scratch = null;
    },
  };
}
