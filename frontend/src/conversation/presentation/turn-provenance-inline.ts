/**
 * Minimal inline Markdown formatter shared by turn provenance and synchronous
 * retained-runtime callers without pulling the full provenance presenter into
 * the eager application bundle.
 * Dependencies: html-safety. No DOM or browser state.
 */
import { escapeHtmlText } from '../../html-safety';

export function renderInlineMarkdown(text: unknown): string {
  return String(text ?? '').split(/(`[^`]+`)/g).map((part) => {
    if (part.length >= 2 && part.startsWith('`') && part.endsWith('`')) {
      return `<code>${escapeHtmlText(part.slice(1, -1))}</code>`;
    }
    return escapeHtmlText(part)
      .replace(/\*\*([^*]+)\*\*/g, '<strong>$1</strong>')
      .replace(/(^|[^*])\*([^*\n]+)\*(?!\*)/g, '$1<em>$2</em>');
  }).join('');
}
