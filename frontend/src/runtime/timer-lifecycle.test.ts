// @vitest-environment jsdom
/** Unit specs for timer.js lifecycle disposal, idempotency, and log-dialog i18n. */
import { afterEach, describe, expect, it, vi } from 'vitest';

const { readFileSync } = await vi.importActual<{
  readFileSync(path: string, encoding: string): string;
}>('node:fs');
const { resolve } = await vi.importActual<{
  resolve(...paths: string[]): string;
}>('node:path');
const { cwd } = await vi.importActual<{ cwd(): string }>('node:process');

const timerSource = readFileSync(
  resolve(cwd(), 'frontend/src/runtime/sections/timer.js'),
  'utf8',
);

interface ListenerRecord {
  target: 'document' | 'window';
  type: string;
  listener: EventListenerOrEventListenerObject;
}

interface HarnessOptions {
  withWakeCoordinator?: boolean;
  withCompositionCleanup?: boolean;
  listHandler?: (summaryOnly: boolean) => Promise<unknown>;
  statusHandler?: (timerId: string, limit: number) => Promise<unknown>;
}

const activeCleanups: Array<() => void> = [];

afterEach(() => {
  while (activeCleanups.length > 0) {
    activeCleanups.pop()?.();
  }
  document.body.innerHTML = '';
  vi.restoreAllMocks();
});

function createTimerHarness(options: HarnessOptions = {}) {
  const withWake = options.withWakeCoordinator ?? true;
  const withCleanup = options.withCompositionCleanup ?? true;

  document.body.innerHTML = `
    <div id="timerBadge"><span id="timerCount"></span></div>
    <div id="timerPanel"><div id="timerPanelContent"></div></div>
  `;

  const listeners = new Set<ListenerRecord>();
  const wrapListenerTarget = (target: EventTarget, name: 'document' | 'window') => {
    const origAdd = target.addEventListener.bind(target);
    const origRemove = target.removeEventListener.bind(target);
    const addSpy = vi.spyOn(target, 'addEventListener').mockImplementation((type, listener, opts) => {
      if (listener) listeners.add({ target: name, type, listener });
      return origAdd(type, listener, opts);
    });
    const removeSpy = vi.spyOn(target, 'removeEventListener').mockImplementation((type, listener, opts) => {
      if (listener) {
        for (const rec of listeners) {
          if (rec.target === name && rec.type === type && rec.listener === listener) {
            listeners.delete(rec);
            break;
          }
        }
      }
      return origRemove(type, listener, opts);
    });
    return { addSpy, removeSpy, origRemove };
  };
  const docWrap = wrapListenerTarget(document, 'document');
  const winWrap = wrapListenerTarget(window, 'window');

  let nextTimerId = 1;
  const activeIntervals = new Map<number, () => void>();
  const activeTimeouts = new Map<number, { fn: () => void; ms: number }>();
  const setIntervalSpy = vi.fn((fn: () => void) => {
    const id = nextTimerId++;
    activeIntervals.set(id, fn);
    return id;
  });
  const clearIntervalSpy = vi.fn((id: number) => {
    activeIntervals.delete(id);
  });
  const setTimeoutSpy = vi.fn((fn: () => void, ms = 0) => {
    const id = nextTimerId++;
    activeTimeouts.set(id, { fn, ms });
    return id;
  });
  const clearTimeoutSpy = vi.fn((id: number) => {
    activeTimeouts.delete(id);
  });

  const pushHandlers: Array<{ channel: string; taskId: string; handler: (frame: unknown) => void }> = [];
  const pushSubscribe = vi.fn((channel: string, taskId: string, handler: (frame: unknown) => void) => {
    pushHandlers.push({ channel, taskId, handler });
  });
  const pushUnsubscribe = vi.fn((channel: string, taskId: string, handler: (frame: unknown) => void) => {
    const idx = pushHandlers.findIndex(
      (entry) => entry.channel === channel && entry.taskId === taskId && entry.handler === handler,
    );
    if (idx >= 0) pushHandlers.splice(idx, 1);
  });

  const reconnectUnsubs: Array<ReturnType<typeof vi.fn>> = [];
  const pushOnReconnect = vi.fn(() => {
    const unsub = vi.fn();
    reconnectUnsubs.push(unsub);
    return unsub;
  });

  const wakeUnsubs: Array<ReturnType<typeof vi.fn>> = [];
  const onWake = vi.fn(() => {
    const unsub = vi.fn();
    wakeUnsubs.push(unsub);
    return unsub;
  });

  const compositionCleanups: Array<() => void> = [];
  const runtimeScope: Record<string, unknown> = {};
  if (withWake) {
    runtimeScope.PageWakeCoordinator = { onWake };
  }
  if (withCleanup) {
    runtimeScope._registerCompositionCleanup = vi.fn((fn: () => void) => {
      compositionCleanups.push(fn);
    });
  }

  const Api = {
    timer: {
      list: vi.fn(options.listHandler ?? (async () => ({ ok: true, timers: [], active_count: 0 }))),
      status: vi.fn(options.statusHandler ?? (async () => ({ ok: true, poll_log: [] }))),
    },
  };

  const labels: Record<string, string> = {
    'common.close': 'Schließen "Dialog"',
    'timer.logTitle': 'Poll log',
    'timer.logEmpty': 'No polls yet',
    'timer.empty': 'No timers',
    'timer.logError': 'Log error',
  };
  const translate = (key: string) => labels[key] ?? key;
  const escapeHtml = (value: unknown) => String(value ?? '')
    .replaceAll('&', '&amp;')
    .replaceAll('<', '&lt;')
    .replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;');

  const factory = new Function(
    'window', 'document', 'runtimeScope', 'Api', 'Icon', 'IconDot', 't', 'escapeHtml',
    'pushSubscribe', 'pushUnsubscribe', 'pushOnReconnect', 'pushIsConnected',
    'debugLog', 'showToast', 'showConfirm', 'showPrompt', 'getConvById', 'loadConversation',
    '_safeClipboardWrite', '_onReady', 'ensureTemplateMounted',
    'setInterval', 'clearInterval', 'setTimeout', 'clearTimeout',
    `${timerSource}
    return {
      _viewTimerLog,
      _scheduleTimerRefresh,
      _disposeTimerPanel: typeof _disposeTimerPanel === 'function' ? _disposeTimerPanel : undefined,
      _initTimerRuntime: typeof _initTimerRuntime === 'function' ? _initTimerRuntime : undefined,
    };`,
  );

  const api = factory(
    window, document, runtimeScope, Api, () => '<svg></svg>', () => '', translate, escapeHtml,
    pushSubscribe, pushUnsubscribe, pushOnReconnect, () => true,
    vi.fn(), vi.fn(), vi.fn(), vi.fn(), () => null, vi.fn(),
    vi.fn(), vi.fn(), vi.fn(),
    setIntervalSpy, clearIntervalSpy, setTimeoutSpy, clearTimeoutSpy,
  ) as {
    _viewTimerLog(timerId: string): Promise<void>;
    _scheduleTimerRefresh(): void;
    _disposeTimerPanel?: () => void;
    _initTimerRuntime?: () => void;
  };

  activeCleanups.push(() => {
    api._disposeTimerPanel?.();
    for (const rec of [...listeners]) {
      if (rec.target === 'document') docWrap.origRemove(rec.type, rec.listener);
      else winWrap.origRemove(rec.type, rec.listener);
    }
    listeners.clear();
  });

  return {
    api,
    Api,
    runtimeScope,
    listeners,
    activeIntervals,
    activeTimeouts,
    setIntervalSpy,
    clearIntervalSpy,
    setTimeoutSpy,
    clearTimeoutSpy,
    pushHandlers,
    pushSubscribe,
    pushUnsubscribe,
    pushOnReconnect,
    reconnectUnsubs,
    onWake,
    wakeUnsubs,
    compositionCleanups,
  };
}

describe('timer.js runtime lifecycle', () => {
  it('registers composition cleanup and releases all timers, listeners, and push subscriptions on dispose', async () => {
    const h = createTimerHarness({ withWakeCoordinator: true, withCompositionCleanup: true });

    expect(typeof h.api._disposeTimerPanel).toBe('function');
    expect(h.runtimeScope._disposeTimerPanel).toBe(h.api._disposeTimerPanel);
    expect(h.compositionCleanups).toHaveLength(1);
    expect(h.pushSubscribe).toHaveBeenCalledTimes(1);
    expect(h.pushHandlers).toHaveLength(1);
    expect(h.pushOnReconnect).toHaveBeenCalledTimes(1);
    expect(h.onWake).toHaveBeenCalledTimes(1);
    expect(h.activeIntervals.size).toBe(1);
    expect(h.activeTimeouts.size).toBe(1); // initial 3000ms badge timeout

    // Also queue a debounced 100ms refresh timeout and open a log dialog (adds document keydown).
    h.pushHandlers[0].handler({ type: 'timer_changed', change: 'created' });
    expect(h.activeTimeouts.size).toBe(2);
    await h.api._viewTimerLog('tmr_1');
    expect(document.getElementById('_timerLogDialog')).not.toBeNull();
    expect([...h.listeners].filter((r) => r.target === 'document').length).toBeGreaterThanOrEqual(2);

    const subscribedHandler = h.pushHandlers[0].handler;
    h.compositionCleanups[0]();

    expect(h.pushUnsubscribe).toHaveBeenCalledTimes(1);
    expect(h.pushUnsubscribe).toHaveBeenCalledWith('timer', '*', subscribedHandler);
    expect(h.pushHandlers).toHaveLength(0);
    expect(h.reconnectUnsubs[0]).toHaveBeenCalledTimes(1);
    expect(h.wakeUnsubs[0]).toHaveBeenCalledTimes(1);
    expect(h.activeIntervals.size).toBe(0);
    expect(h.activeTimeouts.size).toBe(0);
    expect([...h.listeners]).toHaveLength(0);
    expect(document.getElementById('_timerLogDialog')).toBeNull();

    // Scheduling after dispose must not arm a new timeout.
    h.api._scheduleTimerRefresh();
    expect(h.activeTimeouts.size).toBe(0);
  });

  it('uses visibilitychange and non-persisted pagehide fallbacks when shared coordinators are absent', () => {
    const h = createTimerHarness({ withWakeCoordinator: false, withCompositionCleanup: false });

    expect([...h.listeners].some((r) => r.target === 'document' && r.type === 'visibilitychange')).toBe(true);
    expect([...h.listeners].some((r) => r.target === 'window' && r.type === 'pagehide')).toBe(true);

    // Persisted pagehide (bfcache) must keep timer runtime alive.
    const persisted = new Event('pagehide');
    Object.defineProperty(persisted, 'persisted', { value: true });
    window.dispatchEvent(persisted);
    expect(h.activeIntervals.size).toBe(1);
    expect(h.pushHandlers).toHaveLength(1);

    // Non-persisted pagehide disposes cleanly and removes all listeners including pagehide itself.
    const unload = new Event('pagehide');
    Object.defineProperty(unload, 'persisted', { value: false });
    window.dispatchEvent(unload);
    expect(h.activeIntervals.size).toBe(0);
    expect(h.activeTimeouts.size).toBe(0);
    expect(h.pushHandlers).toHaveLength(0);
    expect([...h.listeners]).toHaveLength(0);
  });

  it('treats repeated init and dispose calls as idempotent', () => {
    const h = createTimerHarness({ withWakeCoordinator: true, withCompositionCleanup: true });

    expect(typeof h.api._initTimerRuntime).toBe('function');
    expect(typeof h.api._disposeTimerPanel).toBe('function');

    // Second init while active must be a no-op.
    h.api._initTimerRuntime!();
    expect(h.pushSubscribe).toHaveBeenCalledTimes(1);
    expect(h.pushOnReconnect).toHaveBeenCalledTimes(1);
    expect(h.onWake).toHaveBeenCalledTimes(1);
    expect(h.activeIntervals.size).toBe(1);
    expect(h.activeTimeouts.size).toBe(1);
    expect(h.compositionCleanups).toHaveLength(1);

    // Double dispose must be a no-op on the second call.
    h.api._disposeTimerPanel!();
    h.api._disposeTimerPanel!();
    expect(h.pushUnsubscribe).toHaveBeenCalledTimes(1);
    expect(h.reconnectUnsubs[0]).toHaveBeenCalledTimes(1);
    expect(h.wakeUnsubs[0]).toHaveBeenCalledTimes(1);
    expect([...h.listeners]).toHaveLength(0);

    // Re-init after dispose and dispose again leaves zero leaks.
    h.api._initTimerRuntime!();
    expect(h.pushHandlers).toHaveLength(1);
    expect(h.activeIntervals.size).toBe(1);
    expect(h.activeTimeouts.size).toBe(1);
    h.api._disposeTimerPanel!();
    expect(h.pushHandlers).toHaveLength(0);
    expect(h.activeIntervals.size).toBe(0);
    expect(h.activeTimeouts.size).toBe(0);
    expect([...h.listeners]).toHaveLength(0);
  });

  it('localizes and escapes the timer log dialog close button aria-label with common.close', async () => {
    const h = createTimerHarness();
    await h.api._viewTimerLog('tmr_42');
    const closeBtn = document.getElementById('_timerLogClose');
    expect(closeBtn).not.toBeNull();
    expect(closeBtn!.getAttribute('aria-label')).toBe('Schließen "Dialog"');
    expect(closeBtn!.getAttribute('data-i18n-aria-label')).toBe('common.close');
  });
});
