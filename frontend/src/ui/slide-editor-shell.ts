/**
 * Shared accessible native `<dialog>` shell for both Slide Editors
 * (`features/slides/` and `conversation/ui/cinema-director/slide-studio.ts`).
 *
 * Problem: both slide editors previously built separate custom `<div role="dialog">`
 * overlays with mismatched z-index/backdrop styling, duplicated Escape handlers,
 * and missing focus restoration.
 * Decision: centralize native `<dialog>` lifecycle (`showModal()`, native Escape
 * via `cancel`, backdrop-click dismiss, and focus restoration) in one Calm Editorial
 * top-layer primitive shared by both editors.
 */
export interface SlideEditorDialogOptions {
  doc: Document;
  id?: string;
  className?: string;
  ariaLabel: string;
  onRequestClose: () => void;
}

export interface SlideEditorDialogHandle {
  dialog: HTMLDialogElement;
  open: () => void;
  close: () => void;
}

export function createSlideEditorDialog(options: SlideEditorDialogOptions): SlideEditorDialogHandle {
  const { doc } = options;
  const dialog = doc.createElement('dialog');
  if (options.id) dialog.id = options.id;
  dialog.className = `ui-slide-dialog${options.className ? ` ${options.className}` : ''}`;
  dialog.setAttribute('aria-label', options.ariaLabel);

  let opener: HTMLElement | null = null;
  let closed = false;

  dialog.addEventListener('cancel', (event) => {
    event.preventDefault();
    options.onRequestClose();
  });
  dialog.addEventListener('click', (event) => {
    if (event.target === dialog) options.onRequestClose();
  });

  const open = (): void => {
    closed = false;
    opener = doc.activeElement as HTMLElement | null;
    if (!dialog.isConnected) doc.body.appendChild(dialog);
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
  };

  const close = (): void => {
    if (closed) return;
    closed = true;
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
    dialog.remove();
    if (opener?.isConnected && typeof opener.focus === 'function') {
      opener.focus();
    }
    opener = null;
  };

  return { dialog, open, close };
}
