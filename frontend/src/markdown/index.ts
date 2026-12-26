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
  findStreamingOpenFence,
  findStreamingPrefixEnd,
  findStreamingTightListSplit,
  streamingPrefixApplies,
  type StreamingOpenFence,
  type StreamingPrefixSnapshot,
} from './streaming-prefix';
import { sameRenderEnvironment, type MarkdownRendererPorts, type MarkdownRenderEnvironment, type MarkdownOptions } from './ports';
import { createDeferredEnrichment } from './deferred-enrichment';
export type { MarkdownRendererPorts, MarkdownRenderEnvironment, MarkdownOptions } from './ports';

const APPLY_EXCLUDED_LANGUAGES = new Set(['bash', 'shell', 'sh', 'console', 'terminal', 'cmd', 'powershell', 'zsh']);

/** Canonical HTML5 text-node escaping (`&`, `<`, `>`), matching `code.innerHTML` serialization. */
function escapeCodeText(value: string): string {
  if (!value) return '';
  let out = '';
  let last = 0;
  for (let i = 0; i < value.length; i += 1) {
    const ch = value.charCodeAt(i);
    if (ch === 38) { out += value.slice(last, i) + '&amp;'; last = i + 1; }
    else if (ch === 60) { out += value.slice(last, i) + '&lt;'; last = i + 1; }
    else if (ch === 62) { out += value.slice(last, i) + '&gt;'; last = i + 1; }
  }
  return last === 0 ? value : out + value.slice(last);
}

interface StreamingOpenFenceSnapshot {
  escaped: boolean;
  baseSourcePrefix: string;
  baseHtmlPrefix: string;
  fenceHeaderRaw: string;
  fenceChar: '`' | '~';
  fenceLen: number;
  lang: string;
  rawBody: string;
  escapedBody: string;
  currentLineIndex: number;
  firstNonWsLine: number;
  lastNonWsLine: number;
  curLineSpaces: number;
  curLineFenceRun: number;
  curLineTrailWs: boolean;
  curLineInvalid: boolean;
}

/** Advance an open-fence snapshot by `delta` in O(delta). Returns false when `delta`
 * introduces a closing fence line, `\r`, or NUL (falling back to full parser). */
function advanceOpenFenceSnapshot(snap: StreamingOpenFenceSnapshot, delta: string): boolean {
  if (delta.includes('\r') || delta.includes('\u0000')) return false;
  const targetCode = snap.fenceChar.charCodeAt(0);
  let {
    currentLineIndex, firstNonWsLine, lastNonWsLine,
    curLineSpaces, curLineFenceRun, curLineTrailWs, curLineInvalid,
  } = snap;
  for (let i = 0; i < delta.length; i += 1) {
    const ch = delta.charCodeAt(i);
    if (ch === 10) {
      if (!curLineInvalid && curLineFenceRun >= snap.fenceLen) return false;
      currentLineIndex += 1;
      curLineSpaces = 0;
      curLineFenceRun = 0;
      curLineTrailWs = false;
      curLineInvalid = false;
      continue;
    }
    if (ch !== 32 && ch !== 9 && ch !== 12 && ch !== 11) {
      if (firstNonWsLine < 0) firstNonWsLine = currentLineIndex;
      lastNonWsLine = currentLineIndex;
    }
    if (curLineInvalid) continue;
    if (curLineFenceRun === 0) {
      if (ch === 32 && curLineSpaces < 3) curLineSpaces += 1;
      else if (ch === targetCode) curLineFenceRun = 1;
      else curLineInvalid = true;
    } else if (!curLineTrailWs) {
      if (ch === targetCode) curLineFenceRun += 1;
      else if (ch === 32 || ch === 9) curLineTrailWs = true;
      else curLineInvalid = true;
    } else if (ch !== 32 && ch !== 9) {
      curLineInvalid = true;
    }
  }
  if (!curLineInvalid && curLineFenceRun >= snap.fenceLen) return false;
  snap.rawBody += delta;
  snap.escapedBody += escapeCodeText(delta);
  snap.currentLineIndex = currentLineIndex;
  snap.firstNonWsLine = firstNonWsLine;
  snap.lastNonWsLine = lastNonWsLine;
  snap.curLineSpaces = curLineSpaces;
  snap.curLineFenceRun = curLineFenceRun;
  snap.curLineTrailWs = curLineTrailWs;
  snap.curLineInvalid = curLineInvalid;
  return true;
}

function createOpenFenceSnapshot(
  open: StreamingOpenFence,
  escaped: boolean,
  baseSourcePrefix: string,
  baseHtmlPrefix: string,
): StreamingOpenFenceSnapshot | null {
  const snap: StreamingOpenFenceSnapshot = {
    escaped,
    baseSourcePrefix,
    baseHtmlPrefix,
    fenceHeaderRaw: open.fenceHeaderRaw,
    fenceChar: open.fenceChar,
    fenceLen: open.fenceLen,
    lang: open.lang,
    rawBody: '',
    escapedBody: '',
    currentLineIndex: 0,
    firstNonWsLine: -1,
    lastNonWsLine: -1,
    curLineSpaces: 0,
    curLineFenceRun: 0,
    curLineTrailWs: false,
    curLineInvalid: false,
  };
  return advanceOpenFenceSnapshot(snap, open.body) ? snap : null;
}

function renderOpenFenceHtml(
  snap: StreamingOpenFenceSnapshot,
  environment: MarkdownRenderEnvironment,
): string {
  const label = snap.lang || 'code';
  const hasDoc = Boolean(environment.document);
  // Match marked's fences tokenizer + code renderer normalization: strip up to
  // two trailing newlines (tokenizer captures one trailing \n, code renderer
  // strips one trailing \n) and terminate with exactly one \n.
  const endsWithTwoNl = snap.escapedBody.endsWith('\n\n');
  const endsWithOneNl = !endsWithTwoNl && snap.escapedBody.endsWith('\n');
  const normalizedBody = endsWithTwoNl
    ? snap.escapedBody.slice(0, -1)
    : endsWithOneNl
      ? snap.escapedBody
      : `${snap.escapedBody}\n`;
  const lineCount = endsWithTwoNl
    ? Math.max(1, snap.currentLineIndex - 1)
    : endsWithOneNl
      ? Math.max(1, snap.currentLineIndex)
      : snap.currentLineIndex + 1;
  const isLong = hasDoc && lineCount > 15;
  const trimmedLineCount = snap.firstNonWsLine >= 0
    ? (snap.lastNonWsLine - snap.firstNonWsLine + 1)
    : 0;
  const showApply = hasDoc && Boolean(environment.projectActive)
    && !APPLY_EXCLUDED_LANGUAGES.has(label.toLowerCase())
    && trimmedLineCount > 3;
  const preOpen = isLong ? '<pre class="code-long" data-collapsed="true">' : '<pre>';
  const titleText = isLong ? `${label} · ${lineCount} lines` : label;
  const collapseBtn = isLong
    ? '<button class="code-collapse-btn" data-tofu-action="toggleCodeBlock(this)">Expand</button>'
    : '';
  const applyBtn = showApply
    ? '<button class="apply-btn" data-tofu-action="openApplyModal(this)">Apply</button>'
    : '';
  const codeOpen = snap.lang ? `<code class="language-${snap.lang}">` : '<code>';
  return `${snap.baseHtmlPrefix}${preOpen}<div class="code-header"><span>${titleText}</span>${collapseBtn}<button class="copy-btn" data-tofu-action="copyCode(this)">Copy</button>${applyBtn}</div>${codeOpen}${normalizedBody}</code></pre>\n`;
}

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
    listTag: 'ul' | 'ol';
    marker: string;
    start?: number;
    settledListSource: string;
    settledItemsHtml: string;
  }
  let listSnap: StreamingListSnapshot | null = null;
  let fenceSnap: StreamingOpenFenceSnapshot | null = null;
  const extractTightListInnerHtml = (listHtml: string, listTag: 'ul' | 'ol'): string | null => {
    const trimmed = listHtml.trim();
    if (listTag === 'ul') {
      if (!trimmed.startsWith('<ul>') || !trimmed.endsWith('</ul>')) return null;
      return trimmed.slice(4, -5).trim();
    }
    const olMatch = /^<ol(?:\s+start="\d+")?>([\s\S]*)<\/ol>$/.exec(trimmed);
    return olMatch ? olMatch[1].trim() : null;
  };
  const wrapTightListHtml = (
    baseHtmlPrefix: string,
    listTag: 'ul' | 'ol',
    start: number | undefined,
    settledItemsHtml: string,
    activeInner: string,
  ): string => {
    const openTag = listTag === 'ol' && start !== undefined && start !== 1
      ? `<ol start="${start}">`
      : `<${listTag}>`;
    return `${baseHtmlPrefix}${openTag}\n${settledItemsHtml}\n${activeInner}\n</${listTag}>\n`;
  };
  const dropMatchingPrefixes = (text: string, escaped: boolean): void => {
    for (let i = prefixes.length - 1; i >= 0; i -= 1) {
      if (streamingPrefixApplies(prefixes[i], text, escaped)) prefixes.splice(i, 1);
    }
    if (listSnap && listSnap.escaped === escaped
        && text.startsWith(listSnap.baseSourcePrefix + listSnap.settledListSource)) {
      listSnap = null;
    }
    if (fenceSnap && fenceSnap.escaped === escaped
        && text.startsWith(fenceSnap.baseSourcePrefix + fenceSnap.fenceHeaderRaw)) {
      fenceSnap = null;
    }
  };

  function wrapTablesInDom(html: string, doc: Document | null): string {
    if (!doc || !/<table\b/i.test(html)) return html;
    const tpl = doc.createElement('template');
    tpl.innerHTML = html;
    const tables = Array.from(tpl.content.querySelectorAll('table'));
    if (tables.length === 0) return html;
    const wrapTpl = doc.createElement('template');
    let wrapped = false;
    for (const table of tables) {
      if (table.parentElement?.classList.contains('md-table-wrapper')) continue;
      wrapTpl.innerHTML = '<div class="md-table-wrapper"><div class="table-header"><span>table</span><button class="copy-btn" data-tofu-action="copyTableMarkdown(this)">Copy</button></div></div>';
      const wrapper = wrapTpl.content.firstElementChild as HTMLElement;
      table.replaceWith(wrapper);
      wrapper.appendChild(table);
      wrapped = true;
    }
    return wrapped ? tpl.innerHTML : html;
  }

  function project(source: string, environment: MarkdownRenderEnvironment,
    streaming: boolean): { html: string; cacheable: boolean } {
    const sanitized = projectMarkdownHtml(environment.parser!.parse(source), environment);
    const projectedCode = code.render(sanitized, environment, streaming);
    const html = wrapTablesInDom(projectedCode.html, environment.document);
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
          fenceSnap = null;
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
          const baseSourcePrefix = reuse?.sourcePrefix ?? '';
          const baseHtmlPrefix = reuse?.htmlPrefix ?? '';
          // O(delta) continuation for an active open trailing fenced code block:
          // bypasses findStreamingPrefixEnd, marked.parse, DOMPurify.sanitize, and
          // scratch.innerHTML completely until the closing fence arrives.
          if (fenceSnap
              && fenceSnap.escaped === escaped
              && fenceSnap.baseSourcePrefix === baseSourcePrefix
              && rawTail.startsWith(fenceSnap.fenceHeaderRaw)
              && rawTail.startsWith(fenceSnap.rawBody, fenceSnap.fenceHeaderRaw.length)) {
            const delta = rawTail.slice(fenceSnap.fenceHeaderRaw.length + fenceSnap.rawBody.length);
            if (advanceOpenFenceSnapshot(fenceSnap, delta)) {
              if (reuse && reuseIndex > 0) {
                prefixes.splice(reuseIndex, 1);
                prefixes.unshift(reuse);
              }
              return renderOpenFenceHtml(fenceSnap, environment);
            }
            fenceSnap = null;
          }
          // Compute settled prefix boundary BEFORE projecting so each settled
          // block is parsed and sanitized once instead of twice.
          const prefixEnd = findStreamingPrefixEnd(rawTail, { escapeRawHtml: escaped });
          let html: string;
          let nextSnap = reuse;
          if (prefixEnd > 0) {
            listSnap = null;
            fenceSnap = null;
            const grownRaw = rawTail.slice(0, prefixEnd);
            const grownPrepared = prepareMarkdownSource(grownRaw, escaped);
            const grownProjected = project(grownPrepared.source, environment, true);
            if (grownPrepared.math.length && !environment.mathRenderer) ensureMath(environment);
            const grownHtml = renderMathFragments(
              grownProjected.html,
              grownPrepared.math,
              environment,
              true,
              code.owner,
              grownPrepared.mathTokenStart,
              grownPrepared.mathTokenEnd,
            );
            const htmlPrefix = baseHtmlPrefix + grownHtml;
            nextSnap = {
              escaped,
              sourcePrefix: baseSourcePrefix + grownRaw,
              htmlPrefix,
            };
            const remainingRaw = rawTail.slice(prefixEnd);
            if (remainingRaw) {
              const openFence = findStreamingOpenFence(remainingRaw);
              const seededFence = openFence
                ? createOpenFenceSnapshot(openFence, escaped, nextSnap.sourcePrefix, htmlPrefix)
                : null;
              if (seededFence) {
                fenceSnap = seededFence;
                html = renderOpenFenceHtml(seededFence, environment);
              } else {
                const remPrepared = prepareMarkdownSource(remainingRaw, escaped);
                const remProjected = project(remPrepared.source, environment, true);
                if (remPrepared.math.length && !environment.mathRenderer) ensureMath(environment);
                html = htmlPrefix + renderMathFragments(
                  remProjected.html,
                  remPrepared.math,
                  environment,
                  true,
                  code.owner,
                  remPrepared.mathTokenStart,
                  remPrepared.mathTokenEnd,
                );
              }
            } else {
              html = htmlPrefix;
            }
          } else {
            // Check if the trailing unclosed block is a fresh open fenced code block.
            const openFence = findStreamingOpenFence(rawTail);
            const seededFence = openFence
              ? createOpenFenceSnapshot(openFence, escaped, baseSourcePrefix, baseHtmlPrefix)
              : null;
            if (seededFence) {
              listSnap = null;
              fenceSnap = seededFence;
              html = renderOpenFenceHtml(seededFence, environment);
            } else {
              if (fenceSnap) fenceSnap = null;
              // Incremental prefix reuse for a growing tight single-level unordered or ordered list:
              // seal completed leading items once so each token parses O(1) trailing items.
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
                return renderMathFragments(
                  proj.html,
                  prep.math,
                  environment,
                  true,
                  code.owner,
                  prep.mathTokenStart,
                  prep.mathTokenEnd,
                );
              };
              const listMatches = reuseList && (
                (tightSplit?.listTag === reuseList.listTag && tightSplit.marker === reuseList.marker)
                || (singleItemContinues?.listTag === reuseList.listTag && singleItemContinues.marker === reuseList.marker)
              );
              if (reuseList && listMatches) {
                let settledSource = reuseList.settledListSource;
                let settledItemsHtml = reuseList.settledItemsHtml;
                let activeRaw = listTailRaw;
                let ok = true;
                if (tightSplit && tightSplit.settledEnd > 0) {
                  const newlySettledRaw = listTailRaw.slice(0, tightSplit.settledEnd);
                  const inner = extractTightListInnerHtml(projectFragment(newlySettledRaw), reuseList.listTag);
                  if (inner !== null) {
                    settledSource += newlySettledRaw;
                    settledItemsHtml = settledItemsHtml ? `${settledItemsHtml}\n${inner}` : inner;
                    activeRaw = listTailRaw.slice(tightSplit.settledEnd);
                  } else {
                    ok = false;
                  }
                }
                const activeInner = ok ? extractTightListInnerHtml(projectFragment(activeRaw), reuseList.listTag) : null;
                if (ok && activeInner !== null) {
                  listSnap = {
                    escaped,
                    baseSourcePrefix,
                    baseHtmlPrefix,
                    listTag: reuseList.listTag,
                    marker: reuseList.marker,
                    start: reuseList.start,
                    settledListSource: settledSource,
                    settledItemsHtml,
                  };
                  html = wrapTightListHtml(baseHtmlPrefix, reuseList.listTag, reuseList.start, settledItemsHtml, activeInner);
                } else {
                  listSnap = null;
                  const tailHtml = projectFragment(rawTail);
                  html = reuse ? reuse.htmlPrefix + tailHtml : tailHtml;
                }
              } else if (!reuseList && tightSplit && tightSplit.settledEnd > 0) {
                const settledRaw = rawTail.slice(0, tightSplit.settledEnd);
                const activeRaw = rawTail.slice(tightSplit.settledEnd);
                const settledInner = extractTightListInnerHtml(projectFragment(settledRaw), tightSplit.listTag);
                const activeInner = settledInner !== null
                  ? extractTightListInnerHtml(projectFragment(activeRaw), tightSplit.listTag)
                  : null;
                if (settledInner !== null && activeInner !== null) {
                  listSnap = {
                    escaped,
                    baseSourcePrefix,
                    baseHtmlPrefix,
                    listTag: tightSplit.listTag,
                    marker: tightSplit.marker,
                    start: tightSplit.start,
                    settledListSource: settledRaw,
                    settledItemsHtml: settledInner,
                  };
                  html = wrapTightListHtml(baseHtmlPrefix, tightSplit.listTag, tightSplit.start, settledInner, activeInner);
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
        const tailHtml = renderMathFragments(
          tail.html,
          prepared.math,
          environment,
          false,
          code.owner,
          prepared.mathTokenStart,
          prepared.mathTokenEnd,
        );
        const html = reuse ? reuse.htmlPrefix + tailHtml : tailHtml;
        dropMatchingPrefixes(text, escaped);
        if (tail.cacheable) cache.set(text, escaped, html);
        return html;
      } catch (error) { reportFailure(error); return '<pre>' + escapeHtml(text) + '</pre>'; }
    },
    clearCache(): void { cache.clear(); prefixes.length = 0; listSnap = null; fenceSnap = null; },
    cacheStats: () => cache.stats(),
    dispose(): void { disposed = true; cache.clear(); prefixes.length = 0; listSnap = null; fenceSnap = null; previousEnvironment = null; code.dispose(); enrichment.clear(); },
  };
}
