/**
 * Responsibility: pure declarative lit-html view for composer `@`-mention
 * conversation reference chips (`#conv-ref-container`).
 * Entry points: renderConvRefChips, ConvRefChipItem, ConvRefsViewPorts.
 * Dependencies: ../runtime (lit-html).
 */
import { html, type TemplateResult } from '../runtime';

export interface ConvRefChipItem {
  id: string;
  title: string;
  subtitle: string;
}

export interface ConvRefsState {
  items: readonly ConvRefChipItem[];
  removeLabel: string;
}

export interface ConvRefsViewPorts {
  onRemove(index: number): void;
}

function truncateTitle(title: string): string {
  return title.length > 45 ? `${title.slice(0, 42)}…` : title;
}

export function renderConvRefChips(
  state: ConvRefsState,
  ports: ConvRefsViewPorts,
): TemplateResult {
  return html`
    ${state.items.map((item, index) => html`
      <div class="conv-ref-chip" data-part="chip" data-index=${index}>
        <span class="conv-ref-chip-icon" aria-hidden="true">@</span>
        <span class="conv-ref-chip-info">
          <span class="conv-ref-chip-title">${truncateTitle(item.title)}</span>
          <span class="conv-ref-chip-id">${item.subtitle}</span>
        </span>
        <button
          type="button"
          class="conv-ref-chip-remove"
          data-index=${index}
          title=${state.removeLabel}
          aria-label=${state.removeLabel}
          @click=${(event: MouseEvent) => {
            event.stopPropagation();
            ports.onRemove(index);
          }}
        >
          ×
        </button>
      </div>
    `)}
  `;
}
