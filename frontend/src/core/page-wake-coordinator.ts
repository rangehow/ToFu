/**
 * Unified page wake coordinator (`visibilitychange` + `online`).
 *
 * Installs a single `visibilitychange` listener on `document` and a single
 * `online` listener on `window`, coalescing simultaneous wake bursts (for
 * example waking a laptop from sleep where `visibilitychange` and `online`
 * fire in the same turn) into one microtask pass per subscriber.
 */

export type PageWakeReason = 'visible' | 'hidden' | 'online';

export interface PageWakeEvent {
  readonly visible: boolean;
  readonly online: boolean;
  readonly reasons: ReadonlySet<PageWakeReason>;
}

export type PageWakeListener = (event: PageWakeEvent) => void;

export interface PageWakeCoordinatorPorts {
  readonly document?: Pick<Document, 'hidden' | 'visibilityState' | 'addEventListener' | 'removeEventListener'> | null;
  readonly window?: Pick<Window, 'addEventListener' | 'removeEventListener'> | null;
  readonly navigator?: Pick<Navigator, 'onLine'> | null;
}

export interface PageWakeSubscribeOptions {
  /** Deliver the first wake event in a turn synchronously while coalescing subsequent
   * events in the same microtask turn (preserves synchronous visibilitychange callers). */
  readonly immediate?: boolean;
}

export interface PageWakeCoordinator {
  /** Subscribe to coalesced visibility/online transitions. Returns an unsubscribe handle. */
  subscribe(listener: PageWakeListener, options?: PageWakeSubscribeOptions): () => void;
  /** Subscribe specifically to wake events (`visible` when tab becomes visible, or `online`). */
  onWake(listener: (event: PageWakeEvent) => void, options?: PageWakeSubscribeOptions): () => void;
  /** Current number of active subscribers (for diagnostics & tests). */
  subscriberCount(): number;
  /** Detach the underlying DOM listeners and clear subscribers. */
  dispose(): void;
}

export function createPageWakeCoordinator(
  ports: PageWakeCoordinatorPorts = {},
): PageWakeCoordinator {
  const doc = ports.document !== undefined
    ? ports.document
    : (typeof document !== 'undefined' ? document : null);
  const win = ports.window !== undefined
    ? ports.window
    : (typeof window !== 'undefined' ? window : null);
  const nav = ports.navigator !== undefined
    ? ports.navigator
    : (typeof navigator !== 'undefined' ? navigator : null);

  interface SubscriberEntry {
    readonly immediate: boolean;
    readonly wakeOnly: boolean;
  }
  const listeners = new Map<PageWakeListener, SubscriberEntry>();
  const deliveredInTurn = new Set<PageWakeListener>();
  const pendingReasons = new Set<PageWakeReason>();
  let flushQueued = false;
  let attached = false;
  let disposed = false;

  const isVisible = (): boolean => {
    if (!doc) return true;
    if (doc.visibilityState === 'visible') return true;
    if (doc.visibilityState === 'hidden') return false;
    return !doc.hidden;
  };

  const isOnline = (): boolean => (nav?.onLine !== false);

  const invokeListener = (listener: PageWakeListener, event: PageWakeEvent): void => {
    try {
      listener(event);
    } catch (error) {
      console.debug('[PageWakeCoordinator] listener failed:', error);
    }
  };

  const flush = (): void => {
    flushQueued = false;
    if (disposed || pendingReasons.size === 0) {
      pendingReasons.clear();
      deliveredInTurn.clear();
      return;
    }
    const reasons = new Set(pendingReasons);
    pendingReasons.clear();
    const alreadyDelivered = new Set(deliveredInTurn);
    deliveredInTurn.clear();
    const hasWakeReason = reasons.has('visible') || reasons.has('online');
    const event: PageWakeEvent = {
      visible: isVisible(),
      online: isOnline(),
      reasons,
    };
    for (const [listener, entry] of [...listeners.entries()]) {
      if (!listeners.has(listener) || alreadyDelivered.has(listener)) continue;
      if (entry.wakeOnly && !hasWakeReason) continue;
      invokeListener(listener, event);
    }
  };

  const enqueue = (reason: PageWakeReason): void => {
    if (disposed) return;
    pendingReasons.add(reason);
    const isWakeReason = reason === 'visible' || reason === 'online';
    const immediateEvent: PageWakeEvent = {
      visible: isVisible(),
      online: isOnline(),
      reasons: new Set<PageWakeReason>([reason]),
    };
    for (const [listener, entry] of [...listeners.entries()]) {
      if (!entry.immediate || !listeners.has(listener) || deliveredInTurn.has(listener)) continue;
      if (entry.wakeOnly && !isWakeReason) continue;
      deliveredInTurn.add(listener);
      invokeListener(listener, immediateEvent);
    }
    if (flushQueued) return;
    flushQueued = true;
    queueMicrotask(flush);
  };

  const onVisibilityChange = (): void => {
    enqueue(isVisible() ? 'visible' : 'hidden');
  };

  const onOnline = (): void => {
    enqueue('online');
  };

  const ensureAttached = (): void => {
    if (attached || disposed) return;
    attached = true;
    doc?.addEventListener?.('visibilitychange', onVisibilityChange);
    win?.addEventListener?.('online', onOnline);
  };

  const detachIfIdle = (): void => {
    if (!attached || listeners.size > 0) return;
    attached = false;
    doc?.removeEventListener?.('visibilitychange', onVisibilityChange);
    win?.removeEventListener?.('online', onOnline);
  };

  const addSubscriber = (
    listener: PageWakeListener,
    entry: SubscriberEntry,
  ): (() => void) => {
    if (disposed) return () => {};
    listeners.set(listener, entry);
    ensureAttached();
    return () => {
      listeners.delete(listener);
      deliveredInTurn.delete(listener);
      detachIfIdle();
    };
  };

  return {
    subscribe(listener, options) {
      return addSubscriber(listener, {
        immediate: options?.immediate === true,
        wakeOnly: false,
      });
    },
    onWake(listener, options) {
      return addSubscriber(listener, {
        immediate: options?.immediate === true,
        wakeOnly: true,
      });
    },
    subscriberCount: () => listeners.size,
    dispose() {
      if (disposed) return;
      disposed = true;
      listeners.clear();
      deliveredInTurn.clear();
      pendingReasons.clear();
      if (attached) {
        attached = false;
        doc?.removeEventListener?.('visibilitychange', onVisibilityChange);
        win?.removeEventListener?.('online', onOnline);
      }
    },
  };
}

let sharedCoordinator: PageWakeCoordinator | null = null;

/** Process-wide shared page wake coordinator for browser runtime modules. */
export function getSharedPageWakeCoordinator(): PageWakeCoordinator {
  if (!sharedCoordinator) {
    sharedCoordinator = createPageWakeCoordinator();
  }
  return sharedCoordinator;
}
