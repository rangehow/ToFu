/**
 * Unified owner Attention Center reactive store (shared by Classic Mode and Game UI Mode).
 *
 * Design invariants:
 * - Zero `lit-html` dependency so it adds negligible bytes to `main.ts` startup.
 * - Single authoritative source: `GET /api/v4/attention` + `POST /api/v4/attention/act`.
 * - Zero polling timers: invalidation arrives via PushHub (`notify:__attention__` /
 *   `attention.changed`), PushHub reconnect, and PageWakeCoordinator (`visible` / `online`).
 * - Single-flight read coalescing: concurrent invalidations while a read is in flight
 *   schedule at most one trailing refresh when the in-flight read completes.
 */
import { request as transportRequest } from '../api/transport';
import {
  EMPTY_ATTENTION_COUNTS,
  EMPTY_ATTENTION_SNAPSHOT,
  type AttentionActRequest,
  type AttentionCounts,
  type AttentionItem,
  type AttentionSnapshot,
} from '../api/endpoint-registry/attention';
import { readLiveRuntimeBinding } from '../feature-registry';
import { getSharedPageWakeCoordinator, type PageWakeCoordinator } from './page-wake-coordinator';

export type AttentionStoreStatus = 'idle' | 'loading' | 'ready' | 'error';

export interface AttentionStoreState {
  readonly status: AttentionStoreStatus;
  readonly snapshot: AttentionSnapshot;
  readonly counts: AttentionCounts;
  readonly error: string | null;
  readonly busyItemIds: ReadonlySet<string>;
}

export interface AttentionPushAdapter {
  subscribe(channel: string, taskId: string, handler: (frame: unknown) => void): () => void;
  onReconnect(listener: () => void): () => void;
}

export interface AttentionStorePorts {
  readonly read?: (signal?: AbortSignal) => Promise<AttentionSnapshot | null>;
  readonly act?: (payload: AttentionActRequest) => Promise<Record<string, unknown> | null>;
  readonly resolvePush?: () => AttentionPushAdapter | null;
  readonly wakeCoordinator?: PageWakeCoordinator | null;
}

export interface AttentionStore {
  getState(): AttentionStoreState;
  subscribe(listener: (state: AttentionStoreState) => void): () => void;
  connect(): void;
  refresh(force?: boolean): Promise<AttentionSnapshot | null>;
  act(itemId: string, payload: AttentionActRequest): Promise<Record<string, unknown> | null>;
  itemsForConversation(conversationId: string): readonly AttentionItem[];
  itemsForProject(projectPath: string): readonly AttentionItem[];
  itemForTask(conversationId: string, taskKey: string): AttentionItem | undefined;
  itemByGuidanceId(guidanceId: string): AttentionItem | undefined;
  dispose(): void;
}

const normPath = (path: string | undefined): string => String(path || '').replace(/[/\\]+$/, '');

function normalizeSnapshot(raw: unknown): AttentionSnapshot {
  if (!raw || typeof raw !== 'object') return EMPTY_ATTENTION_SNAPSHOT;
  const obj = raw as Record<string, unknown>;
  const data = (obj.data && typeof obj.data === 'object' ? obj.data : obj) as Record<string, unknown>;
  const items = Array.isArray(data.items) ? (data.items as AttentionItem[]) : [];
  const rawCounts = data.counts && typeof data.counts === 'object'
    ? (data.counts as Partial<AttentionCounts>)
    : null;
  const counts: AttentionCounts = rawCounts
    ? {
        blockingGate: Number(rawCounts.blockingGate) || 0,
        decision: Number(rawCounts.decision) || 0,
        ownerAction: Number(rawCounts.ownerAction) || 0,
        exception: Number(rawCounts.exception) || 0,
        deliverable: Number(rawCounts.deliverable) || 0,
        actionRequired: Number(rawCounts.actionRequired) || 0,
        updates: Number(rawCounts.updates) || 0,
        total: Number(rawCounts.total) || items.length,
      }
    : EMPTY_ATTENTION_COUNTS;
  return {
    generatedAt: Number(data.generatedAt) || 0,
    items,
    counts,
  };
}

function defaultResolvePush(): AttentionPushAdapter | null {
  const subscribe = readLiveRuntimeBinding('pushSubscribe') as
    | ((channel: string, taskId: string, handler: (frame: unknown) => void) => void)
    | undefined;
  const unsubscribe = readLiveRuntimeBinding('pushUnsubscribe') as
    | ((channel: string, taskId: string, handler: (frame: unknown) => void) => void)
    | undefined;
  const onReconnect = readLiveRuntimeBinding('pushOnReconnect') as
    | ((listener: () => void) => () => void)
    | undefined;
  if (typeof subscribe !== 'function' || typeof unsubscribe !== 'function') return null;
  return {
    subscribe(channel, taskId, handler) {
      subscribe(channel, taskId, handler);
      return () => unsubscribe(channel, taskId, handler);
    },
    onReconnect(listener) {
      return typeof onReconnect === 'function' ? onReconnect(listener) : () => {};
    },
  };
}

function nextAttentionIdempotencyKey(): string {
  if (typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function') {
    return `att-${crypto.randomUUID()}`;
  }
  return `att-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
}

export function createAttentionStore(ports: AttentionStorePorts = {}): AttentionStore {
  const readFn = ports.read ?? ((signal?: AbortSignal) =>
    transportRequest<AttentionSnapshot>('/api/v4/attention', {
      method: 'GET',
      coalesce: true,
      onError: 'throw',
      ...(signal ? { signal } : {}),
    }));
  const actFn = ports.act ?? ((payload: AttentionActRequest) =>
    transportRequest<Record<string, unknown>>('/api/v4/attention/act', {
      method: 'POST',
      json: payload,
      onError: 'throw',
      headers: {
        'Idempotency-Key': nextAttentionIdempotencyKey(),
      },
    }));
  const resolvePush = ports.resolvePush ?? defaultResolvePush;
  const wake = ports.wakeCoordinator === undefined ? getSharedPageWakeCoordinator() : ports.wakeCoordinator;

  let status: AttentionStoreStatus = 'idle';
  let snapshot: AttentionSnapshot = EMPTY_ATTENTION_SNAPSHOT;
  let error: string | null = null;
  const busyItemIds = new Set<string>();
  const listeners = new Set<(state: AttentionStoreState) => void>();

  let connected = false;
  let disposed = false;
  let inFlight: Promise<AttentionSnapshot | null> | null = null;
  let activeAbort: AbortController | null = null;
  let pendingRefetch = false;
  let pushUnsub: (() => void) | null = null;
  let reconnectUnsub: (() => void) | null = null;
  let wakeUnsub: (() => void) | null = null;

  const getState = (): AttentionStoreState => ({
    status,
    snapshot,
    counts: snapshot.counts,
    error,
    busyItemIds: new Set(busyItemIds),
  });

  const emit = (): void => {
    if (disposed) return;
    const state = getState();
    for (const listener of [...listeners]) {
      try {
        listener(state);
      } catch (err) {
        console.warn('[AttentionStore] listener failed', err);
      }
    }
  };

  const attachPush = (): void => {
    if (disposed || pushUnsub) return;
    const push = resolvePush();
    if (!push) return;
    pushUnsub = push.subscribe('notify', '__attention__', (frame) => {
      if (disposed) return;
      const type = frame && typeof frame === 'object' ? (frame as { type?: unknown }).type : undefined;
      if (type && type !== 'attention.changed') return;
      void refresh(true);
    });
    reconnectUnsub = push.onReconnect(() => {
      if (!disposed) void refresh(true);
    });
  };

  const refresh = (force = false): Promise<AttentionSnapshot | null> => {
    if (disposed) return Promise.resolve(null);
    attachPush();
    if (inFlight) {
      if (force) pendingRefetch = true;
      return inFlight;
    }
    if (!force && status === 'ready') {
      return Promise.resolve(snapshot);
    }
    if (status === 'idle') {
      status = 'loading';
      emit();
    }
    const ctrl = new AbortController();
    activeAbort = ctrl;
    let flight: Promise<AttentionSnapshot | null> | null = null;
    flight = (async (): Promise<AttentionSnapshot | null> => {
      try {
        const raw = await readFn(ctrl.signal);
        if (disposed || ctrl.signal.aborted) return null;
        snapshot = normalizeSnapshot(raw);
        status = 'ready';
        error = null;
        emit();
        return snapshot;
      } catch (err) {
        if (disposed || ctrl.signal.aborted) return null;
        error = err instanceof Error ? err.message : String(err);
        if (status === 'loading') status = 'error';
        emit();
        return null;
      } finally {
        if (activeAbort === ctrl) activeAbort = null;
        if (inFlight === flight) inFlight = null;
        if (!disposed && pendingRefetch) {
          pendingRefetch = false;
          void refresh(true);
        }
      }
    })();
    inFlight = flight;
    return flight;
  };

  const connect = (): void => {
    if (disposed) return;
    attachPush();
    if (!connected) {
      connected = true;
      if (wake && typeof wake.onWake === 'function') {
        wakeUnsub = wake.onWake(() => {
          if (!disposed) {
            attachPush();
            void refresh(true);
          }
        });
      }
    }
    if (status === 'idle' || status === 'error') {
      void refresh(true);
    }
  };

  const act = async (
    itemId: string,
    payload: AttentionActRequest,
  ): Promise<Record<string, unknown> | null> => {
    if (disposed) return null;
    busyItemIds.add(itemId);
    emit();
    try {
      const result = await actFn(payload);
      if (!disposed) {
        await refresh(true);
      }
      return result;
    } finally {
      busyItemIds.delete(itemId);
      if (!disposed) emit();
    }
  };

  return {
    getState,
    subscribe(listener) {
      if (disposed) return () => {};
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    connect,
    refresh,
    act,
    itemsForConversation(conversationId) {
      if (!conversationId) return [];
      return snapshot.items.filter((item) => item.source.conversationId === conversationId);
    },
    itemsForProject(projectPath) {
      const norm = normPath(projectPath);
      if (!norm) return [];
      return snapshot.items.filter((item) => normPath(item.source.projectPath) === norm);
    },
    itemForTask(conversationId, taskKey) {
      if (!taskKey) return undefined;
      return snapshot.items.find(
        (item) =>
          item.source.taskKey === taskKey
          && (!conversationId || item.source.conversationId === conversationId),
      );
    },
    itemByGuidanceId(guidanceId) {
      const id = guidanceId.trim();
      if (!id) return undefined;
      return snapshot.items.find((item) => item.source.guidanceId === id);
    },
    dispose() {
      if (disposed) return;
      disposed = true;
      activeAbort?.abort();
      activeAbort = null;
      inFlight = null;
      pendingRefetch = false;
      pushUnsub?.();
      pushUnsub = null;
      reconnectUnsub?.();
      reconnectUnsub = null;
      wakeUnsub?.();
      wakeUnsub = null;
      listeners.clear();
      busyItemIds.clear();
    },
  };
}

let sharedStore: AttentionStore | null = null;

/** Singleton store shared by Classic Mode topbar/drawer/boards and Game UI Mode HUD/inbox. */
export function getSharedAttentionStore(): AttentionStore {
  if (!sharedStore) {
    sharedStore = createAttentionStore();
  }
  return sharedStore;
}
