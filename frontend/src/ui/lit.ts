/**
 * Declarative `lit-html` bridge for tofu-ui primitives (`30-ui-kit.css`).
 *
 * Responsibility: expose typed `lit-html` template helpers emitting the exact
 * `.ui-*` DOM & ARIA contract from `30-ui-kit.css`, so declarative surfaces
 * under `frontend/src/surfaces/` share one design-system vocabulary without
 * hand-writing `.ui-*` class strings.
 *
 * Bundle rule: NEVER re-export this module from `frontend/src/ui/index.ts`.
 * `ui/index.ts` is imported by startup code (`main.ts`), which must stay
 * `lit-html`-free; only lazy declarative surfaces import `ui/lit`.
 *
 * Entry points: uiButtonTpl, uiBadgeTpl, uiAlertTpl, uiEmptyStateTpl,
 *   uiSpinnerTpl.
 * Dependencies: `lit-html`; CSS classes in `30-ui-kit.css`.
 */

import { html, nothing, render, type RootPart, type TemplateResult } from 'lit-html';
import type { AlertVariant } from './alert';
import type { ButtonSize, ButtonVariant } from './button';

export type BadgeVariant = 'neutral' | 'info' | 'success' | 'warning' | 'error';

export interface UiButtonTemplateOptions {
  label: string;
  variant?: ButtonVariant;
  size?: ButtonSize;
  type?: 'button' | 'submit' | 'reset';
  disabled?: boolean;
  title?: string;
  ariaLabel?: string;
  focusKey?: string;
  extraClass?: string;
  onClick?: (event: MouseEvent) => void;
}

export interface UiBadgeTemplateOptions {
  label: string;
  variant?: BadgeVariant;
  extraClass?: string;
}

export interface UiAlertTemplateOptions {
  variant: AlertVariant;
  title: string;
  body?: string;
  dismissible?: boolean;
  dismissLabel?: string;
  onDismiss?: () => void;
  extraClass?: string;
}

export interface UiEmptyStateTemplateOptions {
  title: string;
  description?: string;
  icon?: TemplateResult | string;
  action?: UiButtonTemplateOptions;
  extraClass?: string;
}

export interface UiSpinnerTemplateOptions {
  size?: 'sm' | 'md' | 'lg';
  label?: string;
}

function joinClasses(...parts: Array<string | false | null | undefined>): string {
  return parts.filter(Boolean).join(' ');
}

export function uiButtonTpl(options: UiButtonTemplateOptions): TemplateResult {
  const variant = options.variant ?? 'secondary';
  const size = options.size ?? 'md';
  const cls = joinClasses(
    'ui-btn',
    `ui-btn--${variant}`,
    size !== 'md' && `ui-btn--${size}`,
    options.extraClass,
  );
  return html`
    <button
      type=${options.type ?? 'button'}
      class=${cls}
      ?disabled=${Boolean(options.disabled)}
      title=${options.title ?? nothing}
      aria-label=${options.ariaLabel ?? nothing}
      data-focus-key=${options.focusKey ?? nothing}
      @click=${options.onClick ?? nothing}
    >${options.label}</button>
  `;
}

export function uiBadgeTpl(options: UiBadgeTemplateOptions): TemplateResult {
  const variant = options.variant ?? 'neutral';
  const cls = joinClasses(
    'ui-badge',
    variant !== 'neutral' && `ui-badge--${variant}`,
    options.extraClass,
  );
  return html`<span class=${cls}>${options.label}</span>`;
}

export function uiAlertTpl(options: UiAlertTemplateOptions): TemplateResult {
  const cls = joinClasses('ui-alert', `ui-alert--${options.variant}`, options.extraClass);
  const role = options.variant === 'error' ? 'alert' : 'status';
  return html`
    <div class=${cls} role=${role}>
      <div class="ui-alert__title">${options.title}</div>
      ${options.body ? html`<div>${options.body}</div>` : nothing}
      ${options.dismissible
        ? html`
            <button
              type="button"
              class="ui-icon-btn ui-icon-btn--sm ui-alert__dismiss"
              aria-label=${options.dismissLabel ?? 'Dismiss'}
              @click=${options.onDismiss ?? nothing}
            >
              <svg width="12" height="12" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true">
                <path d="M4 4l8 8M12 4l-8 8"></path>
              </svg>
            </button>
          `
        : nothing}
    </div>
  `;
}

export function uiEmptyStateTpl(options: UiEmptyStateTemplateOptions): TemplateResult {
  const cls = joinClasses('ui-empty', options.extraClass);
  return html`
    <div class=${cls}>
      ${options.icon ? html`<div class="ui-empty__icon">${options.icon}</div>` : nothing}
      <div class="ui-empty__title">${options.title}</div>
      ${options.description
        ? html`<div class="ui-empty__description">${options.description}</div>`
        : nothing}
      ${options.action
        ? html`<div class="ui-empty__action">${uiButtonTpl(options.action)}</div>`
        : nothing}
    </div>
  `;
}

export function uiSpinnerTpl(options: UiSpinnerTemplateOptions = {}): TemplateResult {
  const size = options.size ?? 'md';
  const cls = joinClasses('ui-spinner', size !== 'md' && `ui-spinner--${size}`);
  return html`<span class=${cls} role="status" aria-label=${options.label ?? 'Loading'}></span>`;
}

type LitHostElement = HTMLElement & { _$litPart$?: RootPart & { startNode?: Node | null } };

/**
 * Render a `lit-html` template into `container`, detaching stale markers when
 * external DOM mutations replaced the container and passing `creationScope`
 * for cross-document / happy-dom safety.
 */
export function safeLitRender(
  template: unknown,
  container: HTMLElement,
): RootPart {
  const host = container as LitHostElement;
  const part = host._$litPart$;
  if (part && part.startNode?.parentNode !== container) {
    delete host._$litPart$;
  }
  if (!host._$litPart$ && container.childNodes.length > 0) {
    container.replaceChildren();
  }
  try {
    return render(template, container, { creationScope: container.ownerDocument });
  } catch {
    container.replaceChildren();
    delete host._$litPart$;
    return render(template, container, { creationScope: container.ownerDocument });
  }
}
