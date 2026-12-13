/** Markdown composition: exact cache identity, streaming policy and teardown.
 * Entry point: createMarkdownRenderer. Dependencies: ports, source preparation,
 * HTML/math projection, code projection and render cache. No ambient globals.
 */
import { escapeHtml } from '../html-safety';
import { createMarkdownRenderCache } from './render-cache';
import { createMarkdownCodeProjection } from './code-blocks';
import { prepareMarkdownSource } from './prepare-source';
import { projectMarkdownHtml, renderMathFragments, completePendingMath } from './html-policy';
import {
  findStreamingPrefixEnd, streamingPrefixApplies, type StreamingPrefixSnapshot,
} from './streaming-prefix';
import { sameRenderEnvironment, type MarkdownRendererPorts, type MarkdownRenderEnvironment, type MarkdownOptions } from './ports';
import { createDeferredEnrichment } from './deferred-enrichment';
export type { MarkdownRendererPorts, MarkdownRenderEnvironment, MarkdownOptions } from './ports';

export function createMarkdownRenderer(ports: MarkdownRendererPorts) {
  const cache = createMarkdownRenderCache(ports.maximumCacheEntries);
  const reportFailure = ports.reportFailure ?? ((error: unknown) => console.warn('Markdown rendering failed; showing escaped source', error));
  const enrichment = createDeferredEnrichment(reportFailure);
  const code = createMarkdownCodeProjection(ports, () => cache.clear(), enrichment.run);
  let previousEnvironment: MarkdownRenderEnvironment | null = null;
  let disposed = false;
  let mathLoad: Promise<void> | null = null;

  function ensureMath(environment: MarkdownRenderEnvironment): void {
    if (mathLoad) return;
    mathLoad = Promise.resolve().then(() => disposed ? undefined : ports.ensureMath()).then(() => {
      if (disposed) return;
      cache.clear();
      const current = ports.getEnvironment();
      if (current.document && current.document === environment.document) {
        enrichment.run(current.document, () => {
          const latest = ports.getEnvironment();
          return latest.document !== current.document || completePendingMath(latest, code.owner);
        });
      }
    }).catch(reportFailure).finally(() => { mathLoad = null; });
  }

  const maxPrefixes = Math.max(2, Math.floor(ports.maximumCacheEntries || 0));
  const prefixes: StreamingPrefixSnapshot[] = [];
  const dropMatchingPrefixes = (text: string, escaped: boolean): void => {
    for (let i = prefixes.length - 1; i >= 0; i -= 1) {
      if (streamingPrefixApplies(prefixes[i], text, escaped)) prefixes.splice(i, 1);
    }
  };

  function project(source: string, environment: MarkdownRenderEnvironment,
    streaming: boolean): { html: string; cacheable: boolean } {
    let html = projectMarkdownHtml(environment.parser!.parse(source), environment);
    const projectedCode = code.render(html, environment, streaming);
    html = projectedCode.html.replace(/<table>/g,
      '<div class="md-table-wrapper"><div class="table-header"><span>table</span><button class="copy-btn" data-tofu-action="copyTableMarkdown(this)">Copy</button></div><table>')
      .replace(/<\/table>/g, '</table></div>');
    return { html, cacheable: projectedCode.cacheable };
  }

  return {
    render(text: string, options: MarkdownOptions = {}): string {
      if (disposed) throw new Error('Markdown renderer has been disposed');
      if (!text) return '';
      try {
        const environment = ports.getEnvironment();
        if (previousEnvironment && previousEnvironment.document !== environment.document) enrichment.clear();
        if (previousEnvironment && !sameRenderEnvironment(previousEnvironment, environment)) {
          cache.clear();
          prefixes.length = 0;
        }
        previousEnvironment = environment;
        if (!environment.parser || !environment.sanitizer) return '<pre style="white-space:pre-wrap">' + escapeHtml(text) + '</pre>';
        const streaming = Boolean(options.streaming);
        const escaped = Boolean(options.escapeRawHtml);
        if (!streaming) {
          const cached = cache.get(text, escaped);
          if (cached !== undefined) { dropMatchingPrefixes(text, escaped); return cached; }
        }
        let reuseIndex = -1;
        if (streaming) {
          let bestLen = -1;
          for (let i = 0; i < prefixes.length; i += 1) {
            if (streamingPrefixApplies(prefixes[i], text, escaped) && prefixes[i].sourcePrefix.length > bestLen) {
              reuseIndex = i; bestLen = prefixes[i].sourcePrefix.length;
            }
          }
        }
        const reuse = reuseIndex >= 0 ? prefixes[reuseIndex] : null;
        const rawTail = reuse ? text.slice(reuse.sourcePrefix.length) : text;
        const prepared = prepareMarkdownSource(rawTail, escaped);
        const tail = project(prepared.source, environment, streaming);
        if (prepared.math.length && !environment.mathRenderer) ensureMath(environment);
        const tailHtml = renderMathFragments(tail.html, prepared.math, environment, streaming, code.owner);
        const html = reuse ? reuse.htmlPrefix + tailHtml : tailHtml;
        if (streaming) {
          const prefixEnd = findStreamingPrefixEnd(rawTail, { escapeRawHtml: escaped });
          let nextSnap = reuse;
          if (prefixEnd > 0) {
            const grownRaw = rawTail.slice(0, prefixEnd);
            const grownPrepared = prepareMarkdownSource(grownRaw, escaped);
            const grownProjected = project(grownPrepared.source, environment, streaming);
            nextSnap = {
              escaped,
              sourcePrefix: (reuse?.sourcePrefix ?? '') + grownRaw,
              htmlPrefix: (reuse?.htmlPrefix ?? '') + renderMathFragments(
                grownProjected.html, grownPrepared.math, environment, streaming, code.owner,
              ),
            };
          }
          if (nextSnap) {
            if (reuseIndex >= 0) prefixes.splice(reuseIndex, 1);
            prefixes.unshift(nextSnap);
            if (prefixes.length > maxPrefixes) prefixes.length = maxPrefixes;
          }
        } else {
          dropMatchingPrefixes(text, escaped);
          if (tail.cacheable) cache.set(text, escaped, html);
        }
        return html;
      } catch (error) { reportFailure(error); return '<pre>' + escapeHtml(text) + '</pre>'; }
    },
    clearCache(): void { cache.clear(); prefixes.length = 0; },
    cacheStats: () => cache.stats(),
    dispose(): void { disposed = true; cache.clear(); prefixes.length = 0; previousEnvironment = null; code.dispose(); enrichment.clear(); },
  };
}
