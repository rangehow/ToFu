// @vitest-environment jsdom
/** Unit specs for compaction-viewer.js close button i18n and clipboard-unavailable toast. */
import { afterEach, describe, expect, it, vi } from 'vitest';

const { readFileSync } = await vi.importActual<{
  readFileSync(path: string, encoding: string): string;
}>('node:fs');
const { resolve } = await vi.importActual<{
  resolve(...paths: string[]): string;
}>('node:path');
const { cwd } = await vi.importActual<{ cwd(): string }>('node:process');

const viewerSource = readFileSync(
  resolve(cwd(), 'frontend/src/runtime/sections/compaction-viewer.js'),
  'utf8',
);

const originalClipboardDescriptor = Object.getOwnPropertyDescriptor(navigator, 'clipboard');
const activeCleanups: Array<() => void> = [];

afterEach(() => {
  while (activeCleanups.length > 0) activeCleanups.pop()?.();
  document.body.innerHTML = '';
  if (originalClipboardDescriptor) {
    Object.defineProperty(navigator, 'clipboard', originalClipboardDescriptor);
  } else {
    delete (navigator as unknown as Record<string, unknown>).clipboard;
  }
  vi.restoreAllMocks();
});

function createViewerHarness() {
  const showToast = vi.fn();
  const labels: Record<string, string> = {
    'common.close': 'Fermer "le tiroir"',
    'convLifecycle.copyFailed': 'Échec de la copie',
    'compactionViewer.copyFailed': 'Échec de la copie : {err}',
    'compactionViewer.copied': 'JSON copié',
    'compactionViewer.noCompaction': 'None',
  };
  const translate = (key: string, params?: Record<string, string>) => {
    const raw = labels[key] ?? key;
    if (!params) return raw;
    return raw.replace(/\{(\w+)\}/g, (_m, k) => (k in params ? params[k] : `{${k}}`));
  };
  const escapeHtml = (value: unknown) => String(value ?? '')
    .replaceAll('&', '&amp;')
    .replaceAll('<', '&lt;')
    .replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;');

  const addedWindowListeners: Array<{ type: string; fn: EventListenerOrEventListenerObject }> = [];
  const origWinAdd = window.addEventListener.bind(window);
  vi.spyOn(window, 'addEventListener').mockImplementation((type, fn, opts) => {
    if (fn) addedWindowListeners.push({ type, fn });
    return origWinAdd(type, fn, opts);
  });

  const addedDocListeners: Array<{ type: string; fn: EventListenerOrEventListenerObject }> = [];
  const origDocAdd = document.addEventListener.bind(document);
  vi.spyOn(document, 'addEventListener').mockImplementation((type, fn, opts) => {
    if (fn) addedDocListeners.push({ type, fn });
    return origDocAdd(type, fn, opts);
  });

  const factory = new Function(
    'window', 'document', 'navigator', 'runtimeScope', 'escapeHtml', 't', '_applyI18n',
    'showToast', 'Api', 'CompactionHistoryState',
    'compactionMessageKinds', 'compactionPostExport', 'jumpToCompactionSummary',
    `${viewerSource}
    return {
      _ensureDrawer,
      _copyTextWithFeedback,
      _copyJson,
      setState: (next) => { _state = next; },
    };`,
  );

  const api = factory(
    window, document, navigator, {}, escapeHtml, translate, undefined,
    showToast, {}, {}, () => [], () => ({ ok: true }), vi.fn(),
  ) as {
    _ensureDrawer(): HTMLElement;
    _copyTextWithFeedback(text: string, btn?: HTMLElement): void;
    _copyJson(): Promise<void>;
    setState(next: unknown): void;
  };

  activeCleanups.push(() => {
    for (const rec of addedWindowListeners) window.removeEventListener(rec.type, rec.fn);
    for (const rec of addedDocListeners) document.removeEventListener(rec.type, rec.fn);
  });

  return { api, showToast };
}

describe('compaction-viewer i18n and clipboard fallback', () => {
  it('renders localized, escaped common.close aria-label on the drawer close button', () => {
    const { api } = createViewerHarness();
    const drawer = api._ensureDrawer();
    const closeBtn = drawer.querySelector('.compaction-drawer-close');
    expect(closeBtn).not.toBeNull();
    expect(closeBtn!.getAttribute('aria-label')).toBe('Fermer "le tiroir"');
    expect(closeBtn!.getAttribute('data-i18n-aria-label')).toBe('common.close');
  });

  it.each([
    ['missing navigator.clipboard', undefined],
    ['navigator.clipboard without writeText', {}],
  ])('emits localized copyFailed toast without raw "Clipboard unavailable" when %s', async (_label, clipboardValue) => {
    Object.defineProperty(navigator, 'clipboard', { value: clipboardValue, configurable: true });
    const { api, showToast } = createViewerHarness();

    api._copyTextWithFeedback('hello world');
    expect(showToast).toHaveBeenLastCalledWith('Échec de la copie', 'error');

    api.setState({
      convId: 'c1',
      archiveId: 'a1',
      selectionVersion: 1,
      activeArchive: { id: 'a1' },
      activeMessages: [],
      postSnapshot: null,
    });
    await api._copyJson();
    expect(showToast).toHaveBeenCalledTimes(2);
    expect(showToast).toHaveBeenLastCalledWith('Échec de la copie', 'error');

    for (const call of showToast.mock.calls) {
      expect(String(call[0])).not.toContain('Clipboard unavailable');
    }
  });
});
