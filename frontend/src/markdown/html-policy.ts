/** Sanitized HTML navigation/asset policy and math projection.
 * Entry points: projectMarkdownHtml, renderMathFragments, completePendingMath.
 * Dependencies: html-safety, prepare-source, ports. No persistent state.
 *
 * Security invariant: post-DOMPurify HTML is NEVER rewritten with string regexes
 * because WHATWG HTML5 fragment serialization decodes `&lt;`/`&gt;` inside
 * double-quoted attribute values. All post-sanitization element upgrades and
 * math placeholder expansions operate strictly on parsed `<template>` DOM nodes
 * (`querySelectorAll` for elements, `TreeWalker` over `NodeFilter.SHOW_TEXT`
 * for math tokens), never mutating attribute values.
 */
import { escapeHtml } from '../html-safety';
import type { MarkdownMathFragment } from './prepare-source';
import type { MarkdownRenderEnvironment } from './ports';
import { selectionIntersects } from './deferred-enrichment';
import { explainWorkspaceLinks } from './workspace-links';
import { projectMarkdownImagesInRoot } from './images';

const UI_JUMP_HREF_RE = /^(setting|page):([A-Za-z0-9_-]+)$/;
const APP_ASSET_PATH_RE = /^\/(?:api|static|uploads)\//;

function escapeRegExp(value: string): string {
  return value.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

export function projectMarkdownHtml(parsed: string, environment: MarkdownRenderEnvironment): string {
  // Optional-library failure must never promote model HTML to trusted UI.
  if (!environment.sanitizer) return escapeHtml(parsed);
  const doc = environment.document;
  if (doc && (parsed.includes('setting:') || parsed.includes('page:'))) {
    const preTpl = doc.createElement('template');
    preTpl.innerHTML = parsed;
    let promoted = false;
    for (const anchor of Array.from(preTpl.content.querySelectorAll<HTMLAnchorElement>('a[href]'))) {
      const match = UI_JUMP_HREF_RE.exec(anchor.getAttribute('href') ?? '');
      if (!match) continue;
      const btn = doc.createElement('button');
      btn.type = 'button';
      btn.className = 'md-ui-jump';
      btn.setAttribute('value', `${match[1]}:${match[2]}`);
      while (anchor.firstChild) btn.appendChild(anchor.firstChild);
      anchor.replaceWith(btn);
      promoted = true;
    }
    if (promoted) parsed = preTpl.innerHTML;
  }
  parsed = explainWorkspaceLinks(parsed, doc, environment.basePath, environment.text);
  // data-* is the application's delegated control channel (data-tofu-action*,
  // preview and Turn/block identity); authored markup never carries it.
  const html = environment.sanitizer.sanitize(parsed, { ALLOW_DATA_ATTR: false });
  if (!doc) return html;
  const needsDomPass = html.includes('<a') || html.includes('<img')
    || html.includes('<button') || html.includes('<A') || html.includes('<IMG') || html.includes('<BUTTON');
  if (!needsDomPass) return html;

  const tpl = doc.createElement('template');
  tpl.innerHTML = html;
  for (const btn of tpl.content.querySelectorAll<HTMLButtonElement>('button.md-ui-jump[value]')) {
    const match = UI_JUMP_HREF_RE.exec(btn.getAttribute('value') ?? '');
    if (!match) continue;
    btn.removeAttribute('value');
    const actionFn = match[1] === 'page' ? 'jumpToPage' : 'jumpToSetting';
    btn.setAttribute('data-tofu-action', `${actionFn}('${match[2]}')`);
  }
  if (environment.basePath) {
    for (const el of tpl.content.querySelectorAll('img[src], a[href]')) {
      const attr = el.tagName === 'IMG' ? 'src' : 'href';
      const val = el.getAttribute(attr) ?? '';
      if (APP_ASSET_PATH_RE.test(val)) {
        el.setAttribute(attr, environment.basePath + val);
      }
    }
  }
  for (const anchor of tpl.content.querySelectorAll<HTMLAnchorElement>('a[href]')) {
    if (anchor.hasAttribute('target')) continue;
    const href = anchor.getAttribute('href') ?? '';
    if (!href || href.startsWith('#') || href.startsWith('mailto:')) continue;
    anchor.setAttribute('target', '_blank');
    anchor.setAttribute('rel', 'noopener noreferrer');
  }
  if (tpl.content.querySelector('img')) {
    projectMarkdownImagesInRoot(tpl.content, environment);
  }
  return tpl.innerHTML;
}

export function renderMathFragments(
  html: string,
  math: readonly MarkdownMathFragment[],
  environment: MarkdownRenderEnvironment,
  streaming: boolean,
  owner: string,
  tokenStart = '\x02',
  tokenEnd = '\x03',
): string {
  if (math.length === 0) return html;
  const markerPrefix = `${tokenStart}MATH`;
  if (!html.includes(markerPrefix)) return html;

  const canRender = !streaming && Boolean(environment.mathRenderer);
  const renderedCache = new Map<number, string>();
  const renderOne = (index: number): string => {
    let cached = renderedCache.get(index);
    if (cached === undefined) {
      const { tex, display } = math[index];
      if (canRender && environment.mathRenderer) {
        try {
          cached = environment.mathRenderer.renderToString(tex, { displayMode: display, throwOnError: false });
        } catch {
          cached = `<code class="math-error">${escapeHtml(tex)}</code>`;
        }
      } else {
        cached = `<code class="math-pending" data-markdown-math="${owner}" data-math-display="${display}" data-math-streaming="${streaming}">${escapeHtml(tex)}</code>`;
      }
      renderedCache.set(index, cached);
    }
    return cached;
  };

  const doc = environment.document;
  const tokenRe = new RegExp(`${escapeRegExp(tokenStart)}MATH(\\d+)${escapeRegExp(tokenEnd)}`, 'g');
  if (!doc) {
    // Headless fallback (no DOM parser): explainWorkspaceLinks already escaped
    // all raw HTML when `document` is null, so plain text substitution is safe.
    return html.replace(tokenRe, (match, rawIndex: string) => {
      const index = Number(rawIndex);
      if (index < 0 || index >= math.length) return match;
      return renderOne(index);
    });
  }

  const tpl = doc.createElement('template');
  tpl.innerHTML = html;
  const walker = doc.createTreeWalker(tpl.content, 4 /* NodeFilter.SHOW_TEXT */);
  const textNodes: Text[] = [];
  let current = walker.nextNode();
  while (current) {
    if (current.nodeValue && current.nodeValue.includes(markerPrefix)) {
      textNodes.push(current as Text);
    }
    current = walker.nextNode();
  }
  if (textNodes.length === 0) return html;

  const mathTpl = doc.createElement('template');
  for (const textNode of textNodes) {
    const value = textNode.nodeValue ?? '';
    tokenRe.lastIndex = 0;
    const matches = Array.from(value.matchAll(tokenRe));
    if (matches.length === 0) continue;

    // Display math occupying an entire `<p>` unwraps the `<p>` once KaTeX renders.
    const parent = textNode.parentElement;
    if (
      canRender
      && matches.length === 1
      && parent?.tagName === 'P'
      && parent.childNodes.length === 1
      && value.trim() === matches[0][0]
    ) {
      const index = Number(matches[0][1]);
      if (index >= 0 && index < math.length && math[index].display) {
        mathTpl.innerHTML = renderOne(index);
        parent.replaceWith(mathTpl.content);
        continue;
      }
    }

    const fragment = doc.createDocumentFragment();
    let cursor = 0;
    for (const m of matches) {
      const matchStart = m.index ?? 0;
      const index = Number(m[1]);
      if (matchStart > cursor) {
        fragment.append(doc.createTextNode(value.slice(cursor, matchStart)));
      }
      if (index >= 0 && index < math.length) {
        mathTpl.innerHTML = renderOne(index);
        fragment.append(mathTpl.content);
      } else {
        fragment.append(doc.createTextNode(m[0]));
      }
      cursor = matchStart + m[0].length;
    }
    if (cursor < value.length) {
      fragment.append(doc.createTextNode(value.slice(cursor)));
    }
    textNode.replaceWith(fragment);
  }
  return tpl.innerHTML;
}

/** Complete only this renderer's mounted terminal math; current text wins. */
export function completePendingMath(environment: MarkdownRenderEnvironment, owner: string): boolean {
  const document = environment.document, renderer = environment.mathRenderer;
  if (!document || !renderer) return true;
  let selected = false;
  for (const code of document.querySelectorAll<HTMLElement>(`code[data-markdown-math="${owner}"]`)) {
    if (!code.isConnected || code.dataset.mathStreaming === 'true') continue;
    if (selectionIntersects(code)) { selected = true; continue; }
    const display = code.dataset.mathDisplay === 'true', tex = code.textContent ?? '';
    const template = document.createElement('template');
    try { template.innerHTML = renderer.renderToString(tex, { displayMode: display, throwOnError: false }); }
    catch { template.innerHTML = `<code class="math-error">${escapeHtml(tex)}</code>`; }
    const parent = code.parentElement;
    const target = display && parent?.tagName === 'P' && parent.childNodes.length === 1 ? parent : code;
    target.replaceWith(template.content);
  }
  return !selected;
}
