/**
 * tofu-ui toast notifications.
 *
 * Responsibility: transient, bounded (MAX_VISIBLE) status messages in a
 * single shared aria-live region appended to <body> on first use.
 * Entry points: toast, dismissAllToasts.
 * Dependencies: createIconButton (button.ts); styles from 30-ui-kit.css.
 */

import { createButton, createIconButton } from './button';

export type ToastVariant = 'default' | 'success' | 'warning' | 'error' | 'info';

export interface ToastOptions {
  variant?: ToastVariant;
  title?: string;
  /** ms before auto-dismiss; 0 keeps the toast until dismissed manually. */
  duration?: number;
  action?: { label: string; onClick: () => void };
}

export interface ToastHandle {
  el: HTMLDivElement;
  dismiss: () => void;
}

const MAX_VISIBLE = 4;
const DEFAULT_DURATION = 4000;

let region: HTMLDivElement | null = null;
const activeTimers = new Map<HTMLElement, ReturnType<typeof setTimeout>>();

function clearToastTimer(el: Element | null | undefined): void {
  if (!el) return;
  const timer = activeTimers.get(el as HTMLElement);
  if (timer !== undefined) {
    clearTimeout(timer);
    activeTimers.delete(el as HTMLElement);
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
  return region;
}

const CLOSE_ICON_SVG =
  '<svg width="12" height="12" viewBox="0 0 16 16" fill="none" stroke="currentColor" ' +
  'stroke-width="2" stroke-linecap="round"><path d="M4 4l8 8M12 4l-8 8"/></svg>';

export function toast(message: string, options: ToastOptions = {}): ToastHandle {
  const container = toastRegion();

  const el = document.createElement('div');
  const variant = options.variant ?? 'default';
  el.className = `ui-toast${variant === 'default' ? '' : ` ui-toast--${variant}`}`;

  const body = document.createElement('div');
  body.className = 'ui-toast__body';
  if (options.title) {
    const title = document.createElement('div');
    title.className = 'ui-toast__title';
    title.textContent = options.title;
    body.appendChild(title);
  }
  const text = document.createElement('div');
  text.textContent = message;
  body.appendChild(text);
  el.appendChild(body);

  const dismiss = (): void => {
    clearToastTimer(el);
    el.remove();
  };

  const action = options.action;
  if (action) {
    const button = createButton({label: action.label, size: 'sm', variant: 'secondary', wrap: true,
      onClick: () => { action.onClick(); dismiss(); },
    });
    button.classList.add('ui-toast__action');
    body.appendChild(button);
  }

  const icon = document.createElement('span');
  icon.innerHTML = CLOSE_ICON_SVG;
  const closeButton = createIconButton({
    icon: icon.firstElementChild ?? icon,
    label: '关闭通知',
    size: 'sm',
    onClick: dismiss,
  });
  el.appendChild(closeButton);

  const duration = options.duration ?? DEFAULT_DURATION;
  if (duration > 0) {
    const timer = setTimeout(dismiss, duration);
    activeTimers.set(el, timer);
  }

  // Bounded stream: drop the oldest when the region is full, cancelling its timer.
  while (container.children.length >= MAX_VISIBLE) {
    const oldest = container.firstElementChild;
    clearToastTimer(oldest);
    oldest?.remove();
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
