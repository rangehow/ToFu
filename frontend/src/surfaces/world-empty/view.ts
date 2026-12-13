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
  title: string;
  subtitle?: string;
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
  const hasActivate = Boolean(!props.loadFailed && ports.onActivate && props.activateLabel);
  return html`
    <h2 class="w-empty-title" data-part="title">${props.title}</h2>
    ${!props.loadFailed && props.subtitle
      ? html`<p class="w-empty-subtitle" data-part="subtitle">${props.subtitle}</p>`
      : nothing}
    <div class="w-empty-actions" data-part="actions">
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
        class=${hasActivate || props.loadFailed ? 'ui-btn ui-btn--sm w-empty-retry' : 'ui-btn ui-btn--sm w-empty-primary'}
        data-world-enter-chat
        @click=${() => ports.onClassic()}
      >
        ${props.classicLabel}
      </button>
      ${!props.loadFailed && ports.onOpenPaper && props.openPaperLabel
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
      ${!props.loadFailed && ports.onConnectSubs && props.connectSubsLabel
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
      <button
        type="button"
        class="ui-btn ui-btn--sm w-empty-primary"
        data-office-discovery-retry
        ?hidden=${!props.loadFailed}
        @click=${() => ports.onRetry()}
      >
        ${props.retryLabel}
      </button>
    </div>
  `;
}
