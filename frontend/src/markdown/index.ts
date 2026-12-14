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
  findStreamingPrefixEnd,
  findStreamingTightListSplit,
  streamingPrefixApplies,
  type StreamingPrefixSnapshot,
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
  interface StreamingListSnapshot {
    escaped: boolean;
    baseSourcePrefix: string;
    baseHtmlPrefix: string;
    marker: string;
    settledListSource: string;
    settledItemsHtml: string;
  }
  let listSnap: StreamingListSnapshot | null = null;
  const extractTightListInnerHtml = (ulHtml: string): string | null => {
    const trimmed = ulHtml.trim();
    if (!trimmed.startsWith('<ul>') || !trimmed.endsWith('</ul>')) return null;
    return trimmed.slice(4, -5).trim();
  };
  const dropMatchingPrefixes = (text: string, escaped: boolean): void => {
    for (let i = prefixes.length - 1; i >= 0; i -= 1) {
      if (streamingPrefixApplies(prefixes[i], text, escaped)) prefixes.splice(i, 1);
    }
    if (listSnap && listSnap.escaped === escaped
        && text.startsWith(listSnap.baseSourcePrefix + listSnap.settledListSource)) {
      listSnap = null;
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
          listSnap = null;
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
        if (streaming) {
          // Compute settled prefix boundary BEFORE projecting so each settled
          // block is parsed and sanitized once instead of twice.
          const prefixEnd = findStreamingPrefixEnd(rawTail, { escapeRawHtml: escaped });
          let html: string;
          let nextSnap = reuse;
          if (prefixEnd > 0) {
            const grownRaw = rawTail.slice(0, prefixEnd);
            const grownPrepared = prepareMarkdownSource(grownRaw, escaped);
            const grownProjected = project(grownPrepared.source, environment, true);
            if (grownPrepared.math.length && !environment.mathRenderer) ensureMath(environment);
            const grownHtml = renderMathFragments(
              grownProjected.html, grownPrepared.math, environment, true, code.owner,
            );
            const htmlPrefix = (reuse?.htmlPrefix ?? '') + grownHtml;
            nextSnap = {
              escaped,
              sourcePrefix: (reuse?.sourcePrefix ?? '') + grownRaw,
              htmlPrefix,
            };
            const remainingRaw = rawTail.slice(prefixEnd);
            if (remainingRaw) {
              const remPrepared = prepareMarkdownSource(remainingRaw, escaped);
              const remProjected = project(remPrepared.source, environment, true);
              if (remPrepared.math.length && !environment.mathRenderer) ensureMath(environment);
              html = htmlPrefix + renderMathFragments(
                remProjected.html, remPrepared.math, environment, true, code.owner,
              );
            } else {
              html = htmlPrefix;
            }
          } else {
            // Incremental prefix reuse for a growing tight single-level unordered list:
            // seal completed leading items once so each token parses O(1) trailing items.
            const baseSourcePrefix = reuse?.sourcePrefix ?? '';
            const baseHtmlPrefix = reuse?.htmlPrefix ?? '';
            const reuseList = listSnap
              && listSnap.escaped === escaped
              && listSnap.baseSourcePrefix === baseSourcePrefix
              && rawTail.startsWith(listSnap.settledListSource)
              ? listSnap
              : null;
            const listTailRaw = reuseList
              ? rawTail.slice(reuseList.settledListSource.length)
              : rawTail;
            const tightSplit = listTailRaw
              ? findStreamingTightListSplit(listTailRaw, {
                escapeRawHtml: escaped,
                allowLeadingBlankLines: !reuseList,
              })
              : null;
            const singleItemContinues = reuseList && !tightSplit && listTailRaw
              ? findStreamingTightListSplit(`${reuseList.marker}x\n${listTailRaw}`, {
                escapeRawHtml: escaped,
                allowLeadingBlankLines: false,
              })
              : null;
            const projectFragment = (src: string): string => {
              const prep = prepareMarkdownSource(src, escaped);
              const proj = project(prep.source, environment, true);
              if (prep.math.length && !environment.mathRenderer) ensureMath(environment);
              return renderMathFragments(proj.html, prep.math, environment, true, code.owner);
            };
            if (reuseList && (tightSplit?.marker === reuseList.marker || singleItemContinues?.marker === reuseList.marker)) {
              let settledSource = reuseList.settledListSource;
              let settledItemsHtml = reuseList.settledItemsHtml;
              let activeRaw = listTailRaw;
              let ok = true;
              if (tightSplit && tightSplit.settledEnd > 0) {
                const newlySettledRaw = listTailRaw.slice(0, tightSplit.settledEnd);
                const inner = extractTightListInnerHtml(projectFragment(newlySettledRaw));
                if (inner !== null) {
                  settledSource += newlySettledRaw;
                  settledItemsHtml = settledItemsHtml ? `${settledItemsHtml}\n${inner}` : inner;
                  activeRaw = listTailRaw.slice(tightSplit.settledEnd);
                } else {
                  ok = false;
                }
              }
              const activeInner = ok ? extractTightListInnerHtml(projectFragment(activeRaw)) : null;
              if (ok && activeInner !== null) {
                listSnap = {
                  escaped,
                  baseSourcePrefix,
                  baseHtmlPrefix,
                  marker: reuseList.marker,
                  settledListSource: settledSource,
                  settledItemsHtml,
                };
                html = `${baseHtmlPrefix}<ul>\n${settledItemsHtml}\n${activeInner}\n</ul>\n`;
              } else {
                listSnap = null;
                const tailHtml = projectFragment(rawTail);
                html = reuse ? reuse.htmlPrefix + tailHtml : tailHtml;
              }
            } else if (!reuseList && tightSplit && tightSplit.settledEnd > 0) {
              const settledRaw = rawTail.slice(0, tightSplit.settledEnd);
              const activeRaw = rawTail.slice(tightSplit.settledEnd);
              const settledInner = extractTightListInnerHtml(projectFragment(settledRaw));
              const activeInner = settledInner !== null
                ? extractTightListInnerHtml(projectFragment(activeRaw))
                : null;
              if (settledInner !== null && activeInner !== null) {
                listSnap = {
                  escaped,
                  baseSourcePrefix,
                  baseHtmlPrefix,
                  marker: tightSplit.marker,
                  settledListSource: settledRaw,
                  settledItemsHtml: settledInner,
                };
                html = `${baseHtmlPrefix}<ul>\n${settledInner}\n${activeInner}\n</ul>\n`;
              } else {
                listSnap = null;
                const tailHtml = projectFragment(rawTail);
                html = reuse ? reuse.htmlPrefix + tailHtml : tailHtml;
              }
            } else {
              if (reuseList) listSnap = null;
              const tailHtml = projectFragment(rawTail);
              html = reuse ? reuse.htmlPrefix + tailHtml : tailHtml;
            }
          }
          if (nextSnap) {
            if (reuseIndex >= 0) prefixes.splice(reuseIndex, 1);
            prefixes.unshift(nextSnap);
            if (prefixes.length > maxPrefixes) prefixes.length = maxPrefixes;
          }
          return html;
        }
        const prepared = prepareMarkdownSource(rawTail, escaped);
        const tail = project(prepared.source, environment, false);
        if (prepared.math.length && !environment.mathRenderer) ensureMath(environment);
        const tailHtml = renderMathFragments(tail.html, prepared.math, environment, false, code.owner);
        const html = reuse ? reuse.htmlPrefix + tailHtml : tailHtml;
        dropMatchingPrefixes(text, escaped);
        if (tail.cacheable) cache.set(text, escaped, html);
        return html;
      } catch (error) { reportFailure(error); return '<pre>' + escapeHtml(text) + '</pre>'; }
    },
    clearCache(): void { cache.clear(); prefixes.length = 0; listSnap = null; },
    cacheStats: () => cache.stats(),
    dispose(): void { disposed = true; cache.clear(); prefixes.length = 0; listSnap = null; previousEnvironment = null; code.dispose(); enrichment.clear(); },
  };
}
