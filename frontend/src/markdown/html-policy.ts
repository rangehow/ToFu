/** Sanitized HTML navigation/asset policy and math projection.
 * Entry points: projectMarkdownHtml, renderMathFragments.
 * Dependencies: html-safety, prepare-source, ports. No persistent state.
 */
import { escapeHtml } from '../html-safety';
import type { MarkdownMathFragment } from './prepare-source';
import type { MarkdownRenderEnvironment } from './ports';
import { selectionIntersects } from './deferred-enrichment';
import { explainWorkspaceLinks } from './workspace-links';

import { projectMarkdownImages } from './images';

export function projectMarkdownHtml(parsed: string, environment: MarkdownRenderEnvironment): string {
  // Optional-library failure must never promote model HTML to trusted UI.
  if (!environment.sanitizer) return escapeHtml(parsed);
  if (parsed.includes('setting:') || parsed.includes('page:')) {
    parsed = parsed.replace(
      /<a href="(setting|page):([A-Za-z0-9_-]+)"[^>]*>([\s\S]*?)<\/a>/g,
      (_, scheme, key, label) => `<button type="button" class="md-ui-jump" value="${scheme}:${key}">${label}</button>`,
    );
  }
  parsed = explainWorkspaceLinks(parsed, environment.document, environment.basePath, environment.text);
  // data-* is the application's delegated control channel (data-tofu-action*,
  // preview and Turn/block identity); authored markup never carries it.
  let html = environment.sanitizer.sanitize(parsed, { ALLOW_DATA_ATTR: false });
  html = html.replace(/<button type="button" class="md-ui-jump" value="(setting|page):([A-Za-z0-9_-]+)">/g,
    (_, scheme, key) => '<button type="button" class="md-ui-jump" data-tofu-action="'
      + (scheme === 'page' ? 'jumpToPage' : 'jumpToSetting') + "('" + key + "')\">");

  if (environment.basePath) {
    html = html.replace(/(<(?:img|a)\b[^>]*?\s(?:src|href)=["'])(\/(?:api|static|uploads)\/)/g,
      '$1' + environment.basePath + '$2');
  }
  html = html.replace(/<a\b[^>]*>/g, tag => {
    if (/\starget=/.test(tag)) return tag;
    const match = tag.match(/\shref="([^"]*)"/);
    if (!match || match[1].startsWith('#') || match[1].startsWith('mailto:')) return tag;
    return tag.replace(/^<a\b/, '<a target="_blank" rel="noopener noreferrer"');
  });
  return projectMarkdownImages(html, environment);
}

export function renderMathFragments(html: string, math: readonly MarkdownMathFragment[],
  environment: MarkdownRenderEnvironment, streaming: boolean, owner: string): string {
  if (math.length === 0) return html;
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
  // eslint-disable-next-line no-control-regex
  return html.replace(/(<p>)?\x02MATH(\d+)\x03(<\/p>)?/g, (
    match,
    openP: string | undefined,
    rawIndex: string,
    closeP: string | undefined,
  ) => {
    const index = Number(rawIndex);
    if (index < 0 || index >= math.length) return match;
    const rendered = renderOne(index);
    if (canRender && math[index].display && openP && closeP) return rendered;
    return `${openP || ''}${rendered}${closeP || ''}`;
  });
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
