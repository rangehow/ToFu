/**
 * Shared lazy `lit-html` + native `<dialog>` surface host for on-demand modals.
 *
 * Problem: `index.html` previously shipped hundreds of lines of static
 * `.modal-overlay` markup for demand-only dialogs (Memory, My Day, Browser
 * Extension, Apply Code) without native top-layer focus trapping or backdrop.
 * Decision: mount each modal on first open via `lit-html` into a native
 * `<dialog>` element (`showModal()`, native Escape via `cancel`, backdrop
 * click dismiss, focus restoration, and `_applyI18n(dialog)` localization).
 */
import { render, type TemplateResult } from 'lit-html';
import { _applyI18n } from '../i18n';

export interface LazyDialogSpec {
  readonly id: string;
  readonly surfaceId: string;
  readonly owner: string;
  readonly className?: string;
  readonly ariaLabel?: string;
  readonly renderBody: () => TemplateResult;
  readonly onRequestClose: () => void;
}

const openersByDialog = new WeakMap<HTMLDialogElement, HTMLElement | null>();

export function ensureLazyDialog(
  spec: LazyDialogSpec,
  doc: Document = document,
): HTMLDialogElement {
  const existing = doc.getElementById(spec.id);
  if (existing instanceof HTMLDialogElement) {
    _applyI18n(existing);
    return existing;
  }
  const dialog = doc.createElement('dialog');
  dialog.id = spec.id;
  dialog.className = `ui-lazy-dialog${spec.className ? ` ${spec.className}` : ''}`;
  dialog.dataset.surface = spec.surfaceId;
  dialog.dataset.surfaceOwner = spec.owner;
  if (spec.ariaLabel) dialog.setAttribute('aria-label', spec.ariaLabel);

  render(spec.renderBody(), dialog);
  _applyI18n(dialog);

  dialog.addEventListener('cancel', (event) => {
    event.preventDefault();
    spec.onRequestClose();
  });
  dialog.addEventListener('click', (event) => {
    if (event.target === dialog) spec.onRequestClose();
  });

  doc.body.appendChild(dialog);
  return dialog;
}

export function openLazyDialog(dialog: HTMLDialogElement): void {
  const doc = dialog.ownerDocument;
  openersByDialog.set(dialog, doc.activeElement as HTMLElement | null);
  dialog.classList.add('open');
  if (!dialog.open) {
    if (typeof dialog.showModal === 'function') {
      try {
        dialog.showModal();
      } catch {
        dialog.setAttribute('open', '');
      }
    } else {
      dialog.setAttribute('open', '');
    }
  }
}

export function closeLazyDialog(dialog: HTMLDialogElement | null | undefined): void {
  if (!dialog) return;
  dialog.classList.remove('open');
  if (dialog.open) {
    if (typeof dialog.close === 'function') {
      try {
        dialog.close();
      } catch {
        dialog.removeAttribute('open');
      }
    } else {
      dialog.removeAttribute('open');
    }
  }
  const opener = openersByDialog.get(dialog);
  openersByDialog.delete(dialog);
  if (opener?.isConnected && typeof opener.focus === 'function') {
    opener.focus();
  }
}
