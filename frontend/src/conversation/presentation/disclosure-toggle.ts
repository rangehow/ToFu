/**
 * The one fold control inside conversation cards: the tool rows' chevron,
 * pointing right when closed and turning down when open (09-tool-cards.css
 * `.ptool-coord-toggle`). Entry point: disclosureToggleHtml. Callers pass
 * escaped label markup and an optional plain-text accessible name.
 */
import { escapeHtmlText } from '../../html-safety';
import { TOOL_ROUND_CHEVRON_RIGHT_SVG } from './tool-round-icons';

export function disclosureToggleHtml(labelHtml: string, ariaLabel?: string): string {
  const name = ariaLabel ? ` aria-label="${escapeHtmlText(ariaLabel)}"` : '';
  return `<summary class="ptool-coord-toggle"${name}>${TOOL_ROUND_CHEVRON_RIGHT_SVG}<span>${labelHtml}</span></summary>`;
}
