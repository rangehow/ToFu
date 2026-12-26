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
    if (maxHighlightedBlocks === 0) {
      asyncTokens.delete(key);
      return;
    }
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
        } else {
          asyncTokens.delete(key);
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
      .catch((error) => {
        asyncTokens.delete(key);
        report(error);
      })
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
      if (!html.includes('<pre') || !environment.document) return { html, cacheable: true };
      const doc = environment.document;
      if (!scratch || scratch.ownerDocument !== doc) scratch = doc.createElement('div');
      const node = scratch;
      let cacheable = true;
      try {
        node.innerHTML = html;
        let headerTpl: HTMLTemplateElement | null = null;
        for (const pre of node.querySelectorAll('pre')) {
          const code = Array.from(pre.children).find(
            (child): child is HTMLElement => child.tagName === 'CODE',
          );
          if (!code) continue;
          const langMatch = code.className.match(/\blanguage-([\w+-]+)/);
          const langLabel = langMatch?.[1] || 'code';
          if (langMatch) {
            code.className = `language-${langMatch[1]}`;
          } else if (code.className === 'hljs') {
            code.removeAttribute('class');
          }
          let header = Array.from(pre.children).find(
            (child): child is HTMLElement => child.classList.contains('code-header'),
          );
          if (!header) {
            if (!headerTpl) {
              headerTpl = doc.createElement('template');
            }
            headerTpl.innerHTML = '<div class="code-header"><span></span><button class="copy-btn" data-tofu-action="copyCode(this)">Copy</button></div>';
            header = headerTpl.content.firstElementChild as HTMLElement;
            const labelSpan = header.querySelector('span');
            if (labelSpan) labelSpan.textContent = langLabel;
            pre.insertBefore(header, code);
          }
          const highlighter = environment.highlighter;
          if (!streaming && (highlighter || ports.highlightCodeAsync)) {
            const language = langMatch?.[1];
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
          if (environment.projectActive && header) {
            const language = header.querySelector('span')?.textContent?.trim().toLowerCase() ?? '';
            if (!applyExcludedLanguages.has(language) && (code.textContent ?? '').trim().split('\n').length > 3) {
              const button = doc.createElement('button');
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
              const button = doc.createElement('button');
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
