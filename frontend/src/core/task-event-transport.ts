/**
 * Single canonical push/SSE-first task transport and replay sequence gate.
 *
 * Shared across Paper Studio, Orchestration runs, and async Turn tasks so
 * domains never re-implement parallel seq-gated replay buffers or blind
 * setInterval/setTimeout polling loops while PushHub or Conversation Sync v3
 * multiplexed SSE is live.
 */
import { featureRegistry } from '../feature-registry';

export interface TaskWireEvent extends Record<string, unknown> {
  seq?: number;
  type?: string;
}

export type TaskPushHandler = (event: TaskWireEvent) => void;

export interface TaskPushState {
  _seqSeen?: number;
  _pushTaskId?: string;
  _pushHandler?: TaskPushHandler;
  _pushChannel?: string;
  _pushReconnectUnsub?: (() => void) | null;
  _pushStatusUnsub?: (() => void) | null;
  _replayCursor?: number;
}

export interface TaskPushOptions {
  channel?: string;
  isCurrent?: () => boolean;
  onEvent: TaskPushHandler;
  onReconnect?: () => void;
  onStatusChange?: (connected: boolean) => void;
  isTerminal?: (event: TaskWireEvent) => boolean;
}

export interface TaskReplayPageInput {
  events?: unknown;
  next_cursor?: unknown;
  cursor?: unknown;
  cursorInfo?: unknown;
  status?: unknown;
  done?: unknown;
}

export interface TaskReplayIngestResult {
  nextCursor: number;
  status: string;
  done: boolean;
  cursorReset: boolean;
  accepted: number;
  changed: boolean;
}

type TransportBridge = {
  pushSubscribe?: (channel: string, taskId: string, handler: TaskPushHandler) => void;
  pushUnsubscribe?: (channel: string, taskId: string, handler?: TaskPushHandler) => void;
  pushIsConnected?: () => boolean;
  pushOnReconnect?: (listener: () => void) => (() => void) | void;
  pushOnStatusChange?: (listener: (connected: boolean) => void) => (() => void) | void;
  ConversationTurnStore?: {
    wakeConversation?: (conversation: { id: string }) => unknown;
    hydrateConversation?: (conversation: { id: string }) => Promise<unknown>;
  };
};

function transportBridge(): TransportBridge {
  return featureRegistry as unknown as TransportBridge;
}

export function isTaskTerminalEvent(event: TaskWireEvent | null | undefined): boolean {
  const kind = event?.type;
  return kind === 'done' || kind === 'error' || kind === 'aborted';
}

export function isTaskPushConnected(): boolean {
  try {
    const fn = transportBridge().pushIsConnected;
    return typeof fn === 'function' && fn() === true;
  } catch {
    return false;
  }
}

export function subscribeTaskPushReconnect(listener: () => void): () => void {
  try {
    const register = transportBridge().pushOnReconnect;
    if (typeof register !== 'function') return () => {};
    const unsub = register(listener);
    return typeof unsub === 'function' ? unsub : () => {};
  } catch {
    return () => {};
  }
}

export function subscribeTaskPushStatusChange(
  listener: (connected: boolean) => void,
): () => void {
  try {
    const register = transportBridge().pushOnStatusChange;
    if (typeof register !== 'function') return () => {};
    const unsub = register(listener);
    return typeof unsub === 'function' ? unsub : () => {};
  } catch {
    return () => {};
  }
}

export function wakeHeadlessConversation(conversationId: string | null | undefined): void {
  const id = typeof conversationId === 'string' ? conversationId.trim() : '';
  if (!id) return;
  try {
    const store = transportBridge().ConversationTurnStore;
    if (typeof store?.wakeConversation === 'function') {
      void store.wakeConversation({ id });
    }
  } catch {
    // Best-effort sync wake when ConversationTurnStore is mounted.
  }
}

/** Ordered, exactly-once ingest gate shared by live push and cursor replay. */
export function ingestTaskEvent<TState extends TaskPushState, TResult>(
  state: TState | null | undefined,
  event: TaskWireEvent | null | undefined,
  apply: ((state: TState, event: TaskWireEvent) => TResult) | null | undefined,
): TResult | false {
  if (!state || !event || typeof apply !== 'function') return false;
  if (typeof event.seq === 'number') {
    if (state._seqSeen == null) state._seqSeen = -1;
    if (event.seq <= state._seqSeen) return false;
    state._seqSeen = event.seq;
  }
  return apply(state, event);
}

function replayNumber(value: unknown, fallback: number): number {
  const number = Number(value);
  return Number.isFinite(number) && number >= 0 ? Math.floor(number) : fallback;
}

/** Fold one producer-owned tofu.task-replay/v1 page through the shared seq gate. */
export function ingestTaskReplayPage<TState extends TaskPushState>(
  state: TState,
  page: TaskReplayPageInput | null | undefined,
  apply: (state: TState, event: TaskWireEvent) => unknown,
  requestedCursor = state._replayCursor ?? 0,
): TaskReplayIngestResult {
  const events = Array.isArray(page?.events)
    ? page.events.filter((event): event is TaskWireEvent => Boolean(
      event && typeof event === 'object',
    ))
    : [];
  const cursorObject = page?.cursor && typeof page.cursor === 'object'
    ? page.cursor as Record<string, unknown>
    : page?.cursorInfo && typeof page.cursorInfo === 'object'
      ? page.cursorInfo as Record<string, unknown>
      : null;
  const fallbackNext = typeof page?.cursor === 'number'
    ? page.cursor
    : requestedCursor;
  const nextCursor = replayNumber(
    cursorObject?.next ?? page?.next_cursor,
    replayNumber(fallbackNext, requestedCursor),
  );
  const cursorReset = cursorObject?.reset === true;
  if (cursorReset) {
    const firstSequence = events.find(event => typeof event.seq === 'number')?.seq;
    state._seqSeen = Math.max(-1, (firstSequence ?? nextCursor) - 1);
  }

  let accepted = 0;
  let changed = false;
  for (const event of events) {
    const before = state._seqSeen;
    const result = ingestTaskEvent(state, event, apply);
    if (typeof event.seq !== 'number' || state._seqSeen !== before) accepted += 1;
    if (result) changed = true;
  }
  state._replayCursor = nextCursor;
  const status = typeof page?.status === 'string' ? page.status : '';
  return {
    nextCursor,
    status,
    done: page?.done === true || isTaskTerminalEvent({ type: status }),
    cursorReset,
    accepted,
    changed,
  };
}

/** Bind a PushHub channel idempotently for one state/task pair. */
export function attachTaskPush(
  state: TaskPushState | null | undefined,
  taskId: string,
  options: TaskPushOptions | null | undefined,
): void {
  if (!state || !taskId || !options || typeof options.onEvent !== 'function') {
    return;
  }
  const transport = transportBridge();
  if (typeof transport.pushSubscribe !== 'function') return;
  if (state._pushTaskId === taskId) return;
  detachTaskPush(state);

  const isCurrent = options.isCurrent ?? (() => true);
  const isTerminal = options.isTerminal ?? isTaskTerminalEvent;
  const channel = options.channel ?? 'paper';
  const handler: TaskPushHandler = (event) => {
    if (!isCurrent() || !event?.type) return;
    try {
      options.onEvent(event);
    } catch (error: unknown) {
      console.debug(`[TaskPush:${channel}] handler failed:`, error);
    }
    if (isTerminal(event)) detachTaskPush(state);
  };

  try {
    transport.pushSubscribe(channel, taskId, handler);
    state._pushTaskId = taskId;
    state._pushHandler = handler;
    state._pushChannel = channel;
    if (typeof options.onReconnect === 'function') {
      const onReconnect = options.onReconnect;
      state._pushReconnectUnsub = subscribeTaskPushReconnect(() => {
        if (!isCurrent()) {
          detachTaskPush(state);
          return;
        }
        onReconnect();
      });
    }
    if (typeof options.onStatusChange === 'function') {
      const onStatusChange = options.onStatusChange;
      state._pushStatusUnsub = subscribeTaskPushStatusChange((connected) => {
        if (!isCurrent()) {
          detachTaskPush(state);
          return;
        }
        onStatusChange(connected);
      });
    }
  } catch (error: unknown) {
    console.debug(`[TaskPush:${channel}] subscribe failed:`, error);
  }
}

/** Release only the subscription owned by this state. */
export function detachTaskPush(
  state: TaskPushState | null | undefined,
): void {
  if (typeof state?._pushReconnectUnsub === 'function') {
    try {
      state._pushReconnectUnsub();
    } catch {
      // Ignore detach cleanup error.
    }
    state._pushReconnectUnsub = null;
  }
  if (typeof state?._pushStatusUnsub === 'function') {
    try {
      state._pushStatusUnsub();
    } catch {
      // Ignore detach cleanup error.
    }
    state._pushStatusUnsub = null;
  }
  if (!state?._pushTaskId) return;
  const taskId = state._pushTaskId;
  const handler = state._pushHandler;
  const channel = state._pushChannel ?? 'paper';
  try {
    const transport = transportBridge();
    if (typeof transport.pushUnsubscribe === 'function') {
      transport.pushUnsubscribe(channel, taskId, handler);
    }
  } catch (error: unknown) {
    console.debug(`[TaskPush:${channel}] unsubscribe failed:`, error);
  }
  state._pushTaskId = '';
  state._pushHandler = undefined;
  state._pushChannel = undefined;
}

export interface PushFirstTaskObserverOptions<TState extends TaskPushState, TPage extends Record<string, unknown>> {
  channel: string;
  taskId: string;
  state: TState;
  conversationId?: string;
  fallbackIntervalMs?: number;
  isCurrent: () => boolean;
  readPage: (taskId: string, cursor: number) => Promise<{ ok: boolean; status?: number; json(): Promise<TPage> } | null | undefined>;
  onPushEvent?: (event: TaskWireEvent) => void;
  onPage: (page: TPage, cursor: number) => {
    nextCursor: number;
    settled: boolean;
  } | Promise<{ nextCursor: number; settled: boolean }>;
  onNotFound?: () => void;
  onStop?: () => void;
  registerWake?: (wake: () => void) => void;
  setTimeoutFn?: (callback: () => void, delay: number) => ReturnType<typeof setTimeout>;
  clearTimeoutFn?: (timer: ReturnType<typeof setTimeout>) => void;
}

/**
 * Push-first async task observer:
 *  - Attaches PushHub + reconnect hook immediately.
 *  - Fetches one initial cursor-replay page to close the start/subscribe race.
 *  - While PushHub is connected, arms ZERO periodic polling timers; waits
 *    passively until a terminal push frame, reconnect, or explicit wake fires.
 *  - When PushHub is offline/unavailable, falls back to bounded cursor replay
 *    until settled or push reconnects.
 */
export async function observePushFirstTask<
  TState extends TaskPushState,
  TPage extends Record<string, unknown>,
>(options: PushFirstTaskObserverOptions<TState, TPage>): Promise<void> {
  const {
    channel,
    taskId,
    state,
    conversationId,
    isCurrent,
    readPage,
    onPushEvent,
    onPage,
    onNotFound,
    onStop,
  } = options;
  const fallbackMs = Math.max(50, Number(options.fallbackIntervalMs ?? 700));
  const setTimer = options.setTimeoutFn
    ?? ((cb, ms) => globalThis.setTimeout(cb, ms));
  const clearTimer = options.clearTimeoutFn
    ?? ((timer) => globalThis.clearTimeout(timer));

  let cursor = state._replayCursor ?? 0;
  let wakeResolve: (() => void) | null = null;
  let wakeTimer: ReturnType<typeof setTimeout> | null = null;
  let pendingWake = false;

  const wake = (): void => {
    if (wakeTimer != null) {
      clearTimer(wakeTimer);
      wakeTimer = null;
    }
    if (wakeResolve) {
      const resolve = wakeResolve;
      wakeResolve = null;
      resolve();
    } else {
      pendingWake = true;
    }
  };

  options.registerWake?.(wake);

  const armFallbackTimer = (): void => {
    if (!wakeResolve || wakeTimer != null) return;
    const expected = wakeResolve;
    wakeTimer = setTimer(() => {
      wakeTimer = null;
      if (wakeResolve === expected) {
        wakeResolve = null;
        expected();
      }
    }, fallbackMs);
  };

  const cancelFallbackTimer = (): void => {
    if (wakeTimer != null) {
      clearTimer(wakeTimer);
      wakeTimer = null;
    }
  };

  attachTaskPush(state, taskId, {
    channel,
    isCurrent,
    isTerminal: () => false,
    onReconnect: () => {
      wake();
    },
    onStatusChange: (connected) => {
      if (!connected) armFallbackTimer();
      else cancelFallbackTimer();
    },
    onEvent(event) {
      onPushEvent?.(event);
      if (isTaskTerminalEvent(event)) {
        wake();
      }
    },
  });

  try {
    while (isCurrent()) {
      pendingWake = false;
      const response = await readPage(taskId, cursor);
      if (!isCurrent()) break;
      if (!response?.ok) {
        if (response?.status === 404) {
          onNotFound?.();
          break;
        }
        throw new Error(`HTTP ${response?.status ?? '?'}`);
      }
      let data: unknown;
      try {
        data = await response.json();
      } catch {
        throw new Error(`Invalid JSON payload (HTTP ${response.status})`);
      }
      if (!data || typeof data !== 'object' || Array.isArray(data)) {
        throw new Error(`Unexpected task event payload (HTTP ${response.status})`);
      }
      if (!isCurrent()) break;
      const result = await onPage(data as TPage, cursor);
      cursor = result.nextCursor;
      state._replayCursor = cursor;
      if (result.settled) {
        wakeHeadlessConversation(conversationId);
        break;
      }
      if (!isCurrent()) break;
      if (pendingWake) continue;

      await new Promise<void>((resolve) => {
        wakeResolve = resolve;
        // When PushHub is connected, live push frames + pushOnReconnect drive
        // progress with zero periodic polling timer. Only fall back to timed
        // replay when the push transport is disconnected (or drops mid-flight
        // via onStatusChange above).
        if (!isTaskPushConnected()) {
          armFallbackTimer();
        }
      });
    }
  } finally {
    if (wakeTimer != null) {
      clearTimer(wakeTimer);
      wakeTimer = null;
    }
    wakeResolve = null;
    detachTaskPush(state);
    onStop?.();
  }
}
