/**
 * Responsibility: pure declarative lit-html view for the Office World empty,
 * first-run Studio launchpad, and discovery-failure state card.
 * Entry points: renderWorldEmpty, WorldEmptyProps, WorldEmptyPorts.
 * Dependencies: ../runtime (lit-html).
 */
import { html, nothing, type TemplateResult } from '../runtime';

export interface WorldEmptyProps {
  visible: boolean;
  loadFailed: boolean;
  activating?: boolean;
  eyebrow: string;
  title: string;
  description: string;
  classicLabel: string;
  retryLabel: string;
  activateLabel?: string;
  activatingLabel?: string;
  openPaperLabel?: string;
  connectSubsLabel?: string;
}

export interface WorldEmptyPorts {
  onClassic(): void;
  onRetry(): void;
  onActivate?(): void;
  onOpenPaper?(): void;
  onConnectSubs?(): void;
}

export function renderWorldEmpty(
  props: WorldEmptyProps,
  ports: WorldEmptyPorts,
): TemplateResult {
  const hasActivate = Boolean(ports.onActivate && props.activateLabel);
  return html`
    <div class="w-empty-badge" data-part="eyebrow">${props.eyebrow}</div>
    <h2 class="w-empty-title" data-part="title">${props.title}</h2>
    <p class="w-empty-copy" data-part="copy">${props.description}</p>
    <div class="w-empty-actions" data-part="actions" ?hidden=${props.loadFailed}>
      ${hasActivate
        ? html`
            <button
              type="button"
              class="ui-btn ui-btn--sm w-empty-primary"
              data-office-activate
              ?disabled=${Boolean(props.activating)}
              @click=${() => ports.onActivate?.()}
            >
              ${props.activating
                ? (props.activatingLabel || props.activateLabel)
                : props.activateLabel}
            </button>
          `
        : nothing}
      <button
        type="button"
        class=${hasActivate ? 'ui-btn ui-btn--sm w-empty-retry' : 'ui-btn ui-btn--sm w-empty-primary'}
        data-world-enter-chat
        @click=${() => ports.onClassic()}
      >
        ${props.classicLabel}
      </button>
      ${ports.onOpenPaper && props.openPaperLabel
        ? html`
            <button
              type="button"
              class="ui-btn ui-btn--sm w-empty-retry"
              data-office-open-paper
              @click=${() => ports.onOpenPaper?.()}
            >
              ${props.openPaperLabel}
            </button>
          `
        : nothing}
      ${ports.onConnectSubs && props.connectSubsLabel
        ? html`
            <button
              type="button"
              class="ui-btn ui-btn--sm w-empty-retry"
              data-office-connect-subs
              @click=${() => ports.onConnectSubs?.()}
            >
              ${props.connectSubsLabel}
            </button>
          `
        : nothing}
    </div>
    <button
      type="button"
      class="ui-btn ui-btn--secondary ui-btn--sm w-empty-retry"
      data-office-discovery-retry
      ?hidden=${!props.loadFailed}
      @click=${() => ports.onRetry()}
    >
      ${props.retryLabel}
    </button>
  `;
}
