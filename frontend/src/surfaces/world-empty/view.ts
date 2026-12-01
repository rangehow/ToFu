/**
 * Responsibility: pure declarative lit-html view for the Office World empty
 * and discovery-failure state card.
 * Entry points: renderWorldEmpty, WorldEmptyProps, WorldEmptyPorts.
 * Dependencies: ../runtime (lit-html).
 */
import { html, nothing, type TemplateResult } from '../runtime';

export interface WorldEmptyProps {
  visible: boolean;
  loadFailed: boolean;
  eyebrow: string;
  title: string;
  description: string;
  classicLabel: string;
  retryLabel: string;
}

export interface WorldEmptyPorts {
  onClassic(): void;
  onRetry(): void;
}

export function renderWorldEmpty(
  props: WorldEmptyProps,
  ports: WorldEmptyPorts,
): TemplateResult {
  return html`
    <div class="w-empty-badge" data-part="eyebrow">${props.eyebrow}</div>
    <h2 class="w-empty-title" data-part="title">${props.title}</h2>
    <p class="w-empty-copy" data-part="copy">${props.description}</p>
    <div class="w-empty-actions" data-part="actions">
      <button
        type="button"
        class="ui-btn ui-btn--sm w-empty-primary"
        data-world-enter-chat
        @click=${() => ports.onClassic()}
      >
        ${props.classicLabel}
      </button>
      ${props.loadFailed
        ? html`
            <button
              type="button"
              class="ui-btn ui-btn--secondary ui-btn--sm w-empty-retry"
              data-office-discovery-retry
              @click=${() => ports.onRetry()}
            >
              ${props.retryLabel}
            </button>
          `
        : nothing}
    </div>
  `;
}
