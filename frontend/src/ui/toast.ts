/**
 * tofu-ui toast notifications — single accessible toast authority.
 *
 * Responsibility: transient, bounded (MAX_VISIBLE) status messages in one
 * shared aria-live region appended to <body> on first use. Supports typed
 * variants, detail & guidance hints, source-conversation badges, click/keyboard
 * navigation (e.g. jump to conversation), hover pause, and 7-language close labels.
 * Entry points: toast, dismissAllToasts.
 * Dependencies: createButton / createIconButton (button.ts), t (i18n);
 * styles from 30-ui-kit.css.
 */

import { uiTranslate } from './i18n-port';
import { createButton, createIconButton } from './button';

export type ToastVariant = 'default' | 'success' | 'warning' | 'error' | 'info';

export interface ToastSourceBadge {
  label: string;
  title: string;
}

export interface ToastOptions {
  variant?: ToastVariant;
  title?: string;
  detail?: string;
  hint?: string;
  source?: ToastSourceBadge;
  /** ms before auto-dismiss; 0 keeps the toast until dismissed manually. */
  duration?: number;
  action?: { label: string; onClick: () => void };
  /** Whole-toast click / Enter / Space action (e.g. jump to source conversation). */
  onClick?: () => void;
}

export interface ToastHandle {
  el: HTMLDivElement;
  dismiss: () => void;
}

const MAX_VISIBLE = 4;
const DEFAULT_DURATION = 4000;
const RESUME_AFTER_HOVER_MS = 1500;

let region: HTMLDivElement | null = null;
const activeTimers = new Map<HTMLElement, ReturnType<typeof setTimeout>>();
const dismissByElement = new WeakMap<Element, () => void>();

function clearToastTimer(el: Element | null | undefined): void {
  if (!el) return;
  const timer = activeTimers.get(el as HTMLElement);
  if (timer !== undefined) {
    clearTimeout(timer);
    activeTimers.delete(el as HTMLElement);
  }
}

function promoteToastTopLayer(el: HTMLElement): void {
  el.setAttribute('popover', 'manual');
  const popoverEl = el as HTMLElement & {
    showPopover?: () => void;
    hidePopover?: () => void;
  };
  if (typeof popoverEl.showPopover !== 'function') return;
  try {
    // Re-promote whenever an open native <dialog> could otherwise sit above
    // an earlier top-layer popover.
    if (document.querySelector('dialog[open]') && typeof popoverEl.hidePopover === 'function') {
      try { popoverEl.hidePopover(); } catch { /* not open yet */ }
    }
    popoverEl.showPopover();
  } catch {
    // Already open or unsupported in headless test DOM.
  }
}

function toastRegion(): HTMLDivElement {
  if (!region || !region.isConnected) {
    region = document.createElement('div');
    region.className = 'ui-toast-region';
    region.setAttribute('role', 'status');
    region.setAttribute('aria-live', 'polite');
    document.body.appendChild(region);
  }
  promoteToastTopLayer(region);
  return region;
}

const VARIANT_ICON_SVG: Readonly<Record<Exclude<ToastVariant, 'default'>, string>> = {
  success: '<svg viewBox="0 0 24 24" width="15" height="15" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polyline points="20 6 9 17 4 12"/></svg>',
  error: '<svg viewBox="0 0 24 24" width="15" height="15" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>',
  warning: '<svg viewBox="0 0 24 24" width="15" height="15" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M10.29 3.86 1.82 18a2 2 0 0 0 1.71 3h16.94a2 2 0 0 0 1.71-3L13.71 3.86a2 2 0 0 0-3.42 0z"/><line x1="12" y1="9" x2="12" y2="13"/><line x1="12" y1="17" x2="12.01" y2="17"/></svg>',
  info: '<svg viewBox="0 0 24 24" width="15" height="15" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="10"/><line x1="12" y1="16" x2="12" y2="12"/><line x1="12" y1="8" x2="12.01" y2="8"/></svg>',
};

const SOURCE_ICON_SVG =
  '<svg viewBox="0 0 24 24" width="12" height="12" fill="none" stroke="currentColor" ' +
  'stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">' +
  '<path d="M21 11.5a8.38 8.38 0 0 1-.9 3.8 8.5 8.5 0 0 1-7.6 4.7 8.38 8.38 0 0 1-3.8-.9L3 21l1.9-5.7a8.38 8.38 0 0 1-.9-3.8 8.5 8.5 0 0 1 4.7-7.6 8.38 8.38 0 0 1 3.8-.9h.5a8.48 8.48 0 0 1 8 8v.5z"/></svg>';

const CLOSE_ICON_SVG =
  '<svg width="12" height="12" viewBox="0 0 16 16" fill="none" stroke="currentColor" ' +
  'stroke-width="2" stroke-linecap="round" aria-hidden="true"><path d="M4 4l8 8M12 4l-8 8"/></svg>';

export function toast(message: string, options: ToastOptions = {}): ToastHandle {
  const container = toastRegion();

  const el = document.createElement('div');
  const variant = options.variant ?? 'default';
  const clickable = typeof options.onClick === 'function';
  el.className = `ui-toast${variant === 'default' ? '' : ` ui-toast--${variant}`}${clickable ? ' ui-toast--clickable' : ''}`;
  if (variant === 'error') el.setAttribute('role', 'alert');

  if (variant !== 'default') {
    const iconWrap = document.createElement('span');
    iconWrap.className = 'ui-toast__icon';
    iconWrap.setAttribute('aria-hidden', 'true');
    iconWrap.innerHTML = VARIANT_ICON_SVG[variant];
    el.appendChild(iconWrap);
  }

  const body = document.createElement('div');
  body.className = 'ui-toast__body';

  if (options.source?.title) {
    const src = document.createElement('span');
    src.className = 'ui-toast__source';
    src.innerHTML = SOURCE_ICON_SVG;
    const srcLabel = document.createElement('span');
    srcLabel.className = 'ui-toast__source-label';
    srcLabel.textContent = options.source.label;
    const srcTitle = document.createElement('span');
    srcTitle.className = 'ui-toast__source-title';
    srcTitle.textContent = options.source.title;
    src.append(srcLabel, srcTitle);
    body.appendChild(src);
  }

  if (options.title) {
    const title = document.createElement('div');
    title.className = 'ui-toast__title';
    title.textContent = options.title;
    body.appendChild(title);
  }

  if (message) {
    const text = document.createElement('div');
    text.className = options.title ? 'ui-toast__detail' : 'ui-toast__message';
    text.textContent = message;
    body.appendChild(text);
  }

  if (options.detail) {
    const detailEl = document.createElement('div');
    detailEl.className = 'ui-toast__detail';
    detailEl.textContent = options.detail;
    body.appendChild(detailEl);
  }

  if (options.hint) {
    const hintEl = document.createElement('div');
    hintEl.className = 'ui-toast__hint';
    hintEl.textContent = options.hint;
    body.appendChild(hintEl);
  }

  el.appendChild(body);

  let dismissed = false;
  const dismiss = (): void => {
    if (dismissed) return;
    dismissed = true;
    clearToastTimer(el);
    el.remove();
  };
  dismissByElement.set(el, dismiss);

  const action = options.action;
  if (action) {
    const button = createButton({
      label: action.label,
      size: 'sm',
      variant: 'secondary',
      wrap: true,
      onClick: () => { action.onClick(); dismiss(); },
    });
    button.classList.add('ui-toast__action');
    button.addEventListener('click', (event) => event.stopPropagation());
    el.appendChild(button);
  }

  const icon = document.createElement('span');
  icon.innerHTML = CLOSE_ICON_SVG;
  const closeButton = createIconButton({
    icon: icon.firstElementChild ?? icon,
    label: uiTranslate('common.close', 'Close'),
    size: 'sm',
    onClick: () => dismiss(),
  });
  closeButton.classList.add('ui-toast__close');
  closeButton.addEventListener('click', (event) => event.stopPropagation());
  el.appendChild(closeButton);

  if (clickable && options.onClick) {
    const runClick = (event: Event) => {
      const target = event.target as Element | null;
      if (target?.closest('.ui-toast__close, .ui-toast__action')) return;
      try {
        options.onClick?.();
      } catch (err) {
        console.warn('[toast] click action failed', err);
      }
      dismiss();
    };
    el.addEventListener('click', runClick);
    body.setAttribute('role', 'button');
    body.setAttribute('tabindex', '0');
    body.addEventListener('keydown', (event) => {
      if (event.key === 'Enter' || event.key === ' ') {
        event.preventDefault();
        runClick(event);
      }
    });
  }

  const duration = options.duration ?? DEFAULT_DURATION;
  const scheduleDismiss = (ms: number) => {
    if (ms <= 0 || dismissed) return;
    clearToastTimer(el);
    const timer = setTimeout(dismiss, ms);
    activeTimers.set(el, timer);
  };
  if (duration > 0) {
    scheduleDismiss(duration);
    el.addEventListener('mouseenter', () => { clearToastTimer(el); });
    el.addEventListener('mouseleave', () => { scheduleDismiss(RESUME_AFTER_HOVER_MS); });
    el.addEventListener('focusin', () => { clearToastTimer(el); });
    el.addEventListener('focusout', () => { scheduleDismiss(RESUME_AFTER_HOVER_MS); });
  }

  // Bounded stream: drop the oldest when the region is full, marking it
  // dismissed and cancelling its timer so hover/focus listeners cannot re-arm it.
  while (container.children.length >= MAX_VISIBLE) {
    const oldest = container.firstElementChild;
    const oldestDismiss = oldest ? dismissByElement.get(oldest) : undefined;
    if (oldestDismiss) {
      oldestDismiss();
    } else {
      clearToastTimer(oldest);
      oldest?.remove();
    }
  }
  container.appendChild(el);
  return { el, dismiss };
}

/** Test/teardown hook: cancel every pending dismiss timer, remove every toast and detach the region. */
export function dismissAllToasts(): void {
  for (const timer of activeTimers.values()) clearTimeout(timer);
  activeTimers.clear();
  region?.remove();
  region = null;
}
