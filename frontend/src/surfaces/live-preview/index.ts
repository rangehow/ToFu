/**
 * Live Browser / Dev-Server Preview Pane (`⌘⇧J`) — lazy declarative `lit-html`
 * right-docked modal drawer with `⌘L` URL focus, `⌘R` reload, responsive viewport
 * presets (Desktop / 768px / 390px), and 1-click "Attach to Agent".
 */
import './surface.css';
import { bindDialogBackdrop } from '../../ui/dialog-backdrop';
import { defineSurface, type SurfaceHandle } from '../runtime';
import {
  renderLivePreviewView,
  type LivePreviewViewPorts,
  type LivePreviewViewProps,
  type PreviewViewportPreset,
} from './view';

export type { PreviewViewportPreset } from './view';

const STORAGE_URL_KEY = 'tofu_live_preview_last_url';

const DEFAULT_PRESETS = Object.freeze([
  { label: 'Vite :5173', url: 'http://127.0.0.1:5173' },
  { label: 'Next / React :3000', url: 'http://127.0.0.1:3000' },
  { label: 'Web :8080', url: 'http://127.0.0.1:8080' },
  { label: 'API / App :8000', url: 'http://127.0.0.1:8000' },
]);

export interface LivePreviewPorts {
  readonly document?: Document;
  readonly lang?: () => string;
  readonly initialUrl?: string;
  readonly onSendToAgent?: (text: string) => void;
  readonly onClose?: () => void;
}

export function normalizePreviewUrl(
  raw: string,
  baseOrigin?: string,
): { ok: true; url: string } | { ok: false; error: string } {
  const trimmed = raw.trim();
  if (!trimmed) return { ok: false, error: 'URL cannot be empty' };
  const candidate = /^https?:\/\//i.test(trimmed) ? trimmed : `http://${trimmed}`;
  try {
    const parsed = new URL(candidate);
    if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
      return { ok: false, error: 'Only http:// and https:// URLs are allowed in preview' };
    }
    const ownOrigin = baseOrigin ?? (typeof location !== 'undefined' ? location.origin : '');
    if (ownOrigin && ownOrigin !== 'null' && parsed.origin === ownOrigin) {
      return { ok: false, error: 'Same-origin URLs cannot be framed inside Live Preview' };
    }
    return { ok: true, url: parsed.toString().replace(/\/$/, '') };
  } catch {
    return { ok: false, error: `Invalid URL: ${trimmed}` };
  }
}

const previewSurface = defineSurface<LivePreviewViewProps, LivePreviewViewPorts>({
  id: 'live-preview',
  owner: 'frontend/src/surfaces/live-preview/index.ts',
  render: renderLivePreviewView,
});

let activePreview: { dialog: HTMLDialogElement; navigate: (raw: string) => void; cleanup: () => void } | null = null;

export function closeLivePreview(): void {
  if (!activePreview) return;
  const cur = activePreview;
  activePreview = null;
  cur.cleanup();
}

export function openLivePreview(ports: LivePreviewPorts = {}): () => void {
  const doc = ports.document ?? document;
  const ownOrigin = doc.defaultView?.location?.origin || '';
  if (activePreview?.dialog.isConnected) {
    if (ports.initialUrl && ports.initialUrl.trim()) {
      activePreview.navigate(ports.initialUrl);
      return activePreview.cleanup;
    }
    closeLivePreview();
    return closeLivePreview;
  }

  const previousFocus = doc.activeElement instanceof HTMLElement ? doc.activeElement : null;
  const lang = ports.lang?.() || (doc.documentElement.lang?.startsWith('zh') ? 'zh' : 'en');
  let stored = '';
  try {
    stored = doc.defaultView?.localStorage?.getItem(STORAGE_URL_KEY) || '';
  } catch { /* ignore */ }

  const validPreviewUrl = (raw: string | undefined): string => {
    if (!raw || !raw.trim()) return '';
    const res = normalizePreviewUrl(raw, ownOrigin);
    return res.ok ? res.url : '';
  };

  let url = validPreviewUrl(ports.initialUrl) || validPreviewUrl(stored);
  let urlInput = url || 'http://127.0.0.1:5173';
  let viewport: PreviewViewportPreset = 'desktop';
  let reloadKey = 0;
  let error: string | null = null;
  let closed = false;

  const dialog = doc.createElement('dialog');
  dialog.className = 'lp-dialog';
  dialog.setAttribute('aria-label', lang === 'zh' ? '应用实时预览' : 'Live Application Preview');
  const host = doc.createElement('div');
  dialog.appendChild(host);
  doc.body.appendChild(dialog);

  const paint = (): void => {
    if (closed) return;
    handle.update({
      lang,
      url,
      urlInput,
      viewport,
      reloadKey,
      presets: DEFAULT_PRESETS,
      error,
    });
  };

  const navigate = (raw: string): void => {
    const res = normalizePreviewUrl(raw, ownOrigin);
    if (!res.ok) {
      error = res.error;
      paint();
      return;
    }
    error = null;
    url = res.url;
    urlInput = res.url;
    reloadKey = 0;
    try { doc.defaultView?.localStorage?.setItem(STORAGE_URL_KEY, res.url); } catch { /* ignore */ }
    paint();
  };

  const cleanup = (): void => {
    if (closed) return;
    closed = true;
    dialog.removeEventListener('keydown', onKeyDown);
    dialog.removeEventListener('close', onNativeClose);
    handle.dispose();
    if (dialog.open && typeof dialog.close === 'function') dialog.close();
    dialog.remove();
    if (activePreview?.dialog === dialog) activePreview = null;
    if (previousFocus?.isConnected && typeof previousFocus.focus === 'function') {
      previousFocus.focus();
    }
    ports.onClose?.();
  };

  const onNativeClose = (): void => cleanup();
  const onKeyDown = (e: KeyboardEvent): void => {
    const mod = e.metaKey || e.ctrlKey;
    const key = e.key.toLowerCase();
    if (e.key === 'Escape') {
      e.preventDefault();
      cleanup();
      return;
    }
    if (mod && key === 'l') {
      e.preventDefault();
      const input = dialog.querySelector<HTMLInputElement>('#lpUrlInput');
      input?.focus();
      input?.select();
      return;
    }
    if (mod && key === 'r') {
      e.preventDefault();
      if (url) {
        reloadKey += 1;
        paint();
      }
    }
  };

  const handle: SurfaceHandle<LivePreviewViewProps> = previewSurface.mount(
    host,
    { lang, url, urlInput, viewport, reloadKey, presets: DEFAULT_PRESETS, error },
    {
      onUrlInput: (val) => {
        urlInput = val;
        paint();
      },
      onNavigate: navigate,
      onReload: () => {
        if (!url) return;
        reloadKey += 1;
        paint();
      },
      onSelectViewport: (vp) => {
        viewport = vp;
        paint();
      },
      onSendToAgent: () => {
        if (!url) return;
        const msg = lang === 'zh'
          ? `当前实时预览地址：${url}（视口：${viewport}），请检查页面呈现并优化：`
          : `Inspecting live preview at ${url} (viewport: ${viewport}):`;
        cleanup();
        if (ports.onSendToAgent) {
          ports.onSendToAgent(msg);
        } else {
          const input = doc.getElementById('userInput') as HTMLTextAreaElement | null;
          if (input) {
            input.value = input.value.trim() ? `${input.value.trim()}\n\n${msg}` : msg;
            input.dispatchEvent(new Event('input', { bubbles: true }));
            input.focus();
          }
        }
      },
      onClose: cleanup,
    },
  );

  dialog.addEventListener('keydown', onKeyDown);
  bindDialogBackdrop(dialog, () => cleanup());
  dialog.addEventListener('close', onNativeClose);

  if (typeof dialog.showModal === 'function') {
    try { dialog.showModal(); } catch { dialog.setAttribute('open', ''); }
  } else {
    dialog.setAttribute('open', '');
  }

  activePreview = { dialog, navigate, cleanup };
  queueMicrotask(() => {
    dialog.querySelector<HTMLInputElement>('#lpUrlInput')?.focus();
  });

  return cleanup;
}
