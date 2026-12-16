import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { featureRegistry } from '../feature-registry';
import {
  ingestTaskReplayPage,
  observePushFirstTask,
  type TaskPushState,
  type TaskWireEvent,
} from './task-event-transport';

describe('canonical push-first task event transport', () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
    delete (featureRegistry as Record<string, unknown>).pushSubscribe;
    delete (featureRegistry as Record<string, unknown>).pushUnsubscribe;
    delete (featureRegistry as Record<string, unknown>).pushIsConnected;
    delete (featureRegistry as Record<string, unknown>).pushOnReconnect;
    delete (featureRegistry as Record<string, unknown>).pushOnStatusChange;
    delete (featureRegistry as Record<string, unknown>).ConversationTurnStore;
  });

  it('arms zero polling timers while PushHub is connected and settles on terminal push', async () => {
    let pushHandler!: (event: TaskWireEvent) => void;
    const unsubscribe = vi.fn();
    const wakeConversation = vi.fn();

    (featureRegistry as Record<string, unknown>).pushSubscribe = vi.fn(
      (_channel: string, _taskId: string, handler: (event: TaskWireEvent) => void) => {
        pushHandler = handler;
      },
    );
    (featureRegistry as Record<string, unknown>).pushUnsubscribe = unsubscribe;
    (featureRegistry as Record<string, unknown>).pushIsConnected = () => true;
    (featureRegistry as Record<string, unknown>).pushOnReconnect = vi.fn(() => () => {});
    (featureRegistry as Record<string, unknown>).ConversationTurnStore = { wakeConversation };

    const state: TaskPushState = {};
    const received: TaskWireEvent[] = [];
    const readPage = vi.fn()
      .mockResolvedValueOnce(Response.json({
        ok: true, status: 'running', done: false, events: [], next_cursor: 0,
      }))
      .mockResolvedValueOnce(Response.json({
        ok: true, status: 'done', done: true,
        events: [{ seq: 0, type: 'delta', delta: 'hello' }, { seq: 1, type: 'done' }],
        next_cursor: 2,
      }));

    const taskPromise = observePushFirstTask({
      channel: 'paper',
      taskId: 'paper-1',
      conversationId: 'paper-session:abc',
      state,
      isCurrent: () => true,
      readPage,
      onPushEvent: (event) => {
        if (event.type === 'delta') received.push(event);
      },
      onPage: (page, cursor) => {
        const replay = ingestTaskReplayPage(state, page, (_s, ev) => {
          received.push(ev);
          return true;
        }, cursor);
        return { nextCursor: replay.nextCursor, settled: replay.done };
      },
    });

    await vi.advanceTimersByTimeAsync(0);
    expect(readPage).toHaveBeenCalledTimes(1);
    // Zero polling timers armed while PushHub is connected!
    expect(vi.getTimerCount()).toBe(0);
    await vi.advanceTimersByTimeAsync(10_000);
    expect(readPage).toHaveBeenCalledTimes(1);

    pushHandler({ seq: 0, type: 'delta', delta: 'hello' });
    pushHandler({ seq: 1, type: 'done' });
    await taskPromise;

    expect(readPage).toHaveBeenCalledTimes(2);
    expect(wakeConversation).toHaveBeenCalledWith({ id: 'paper-session:abc' });
    expect(unsubscribe).toHaveBeenCalledTimes(1);
    expect(vi.getTimerCount()).toBe(0);
  });

  it('reconciles once on PushHub reconnect when connected', async () => {
    let reconnectListener!: () => void;
    (featureRegistry as Record<string, unknown>).pushSubscribe = vi.fn();
    (featureRegistry as Record<string, unknown>).pushUnsubscribe = vi.fn();
    (featureRegistry as Record<string, unknown>).pushIsConnected = () => true;
    (featureRegistry as Record<string, unknown>).pushOnReconnect = vi.fn((fn: () => void) => {
      reconnectListener = fn;
      return () => {};
    });

    const state: TaskPushState = {};
    const readPage = vi.fn()
      .mockResolvedValueOnce(Response.json({ ok: true, status: 'running', done: false, events: [], next_cursor: 0 }))
      .mockResolvedValueOnce(Response.json({ ok: true, status: 'done', done: true, events: [], next_cursor: 1 }));

    const taskPromise = observePushFirstTask({
      channel: 'paper',
      taskId: 'paper-2',
      state,
      isCurrent: () => true,
      readPage,
      onPage: (page, cursor) => {
        const replay = ingestTaskReplayPage(state, page, () => true, cursor);
        return { nextCursor: replay.nextCursor, settled: replay.done };
      },
    });

    await vi.advanceTimersByTimeAsync(0);
    expect(readPage).toHaveBeenCalledTimes(1);
    expect(vi.getTimerCount()).toBe(0);

    reconnectListener();
    await taskPromise;
    expect(readPage).toHaveBeenCalledTimes(2);
  });

  it('arms fallback polling immediately when PushHub drops mid-flight and cancels it on reconnect', async () => {
    let connected = true;
    const statusListeners = new Set<(up: boolean) => void>();
    const reconnectListeners = new Set<() => void>();
    const setConnected = (up: boolean): void => {
      if (connected === up) return;
      connected = up;
      for (const fn of statusListeners) fn(up);
      if (up) for (const fn of reconnectListeners) fn();
    };
    (featureRegistry as Record<string, unknown>).pushSubscribe = vi.fn();
    (featureRegistry as Record<string, unknown>).pushUnsubscribe = vi.fn();
    (featureRegistry as Record<string, unknown>).pushIsConnected = () => connected;
    (featureRegistry as Record<string, unknown>).pushOnReconnect = vi.fn((fn: () => void) => {
      reconnectListeners.add(fn);
      return () => reconnectListeners.delete(fn);
    });
    (featureRegistry as Record<string, unknown>).pushOnStatusChange = vi.fn((fn: (up: boolean) => void) => {
      statusListeners.add(fn);
      return () => statusListeners.delete(fn);
    });

    const state: TaskPushState = {};
    const readPage = vi.fn()
      .mockResolvedValueOnce(Response.json({ ok: true, status: 'running', done: false, events: [], next_cursor: 0 }))
      .mockResolvedValueOnce(Response.json({ ok: true, status: 'running', done: false, events: [], next_cursor: 0 }))
      .mockResolvedValueOnce(Response.json({ ok: true, status: 'done', done: true, events: [], next_cursor: 1 }));

    const taskPromise = observePushFirstTask({
      channel: 'paper',
      taskId: 'paper-drop-1',
      fallbackIntervalMs: 500,
      state,
      isCurrent: () => true,
      readPage,
      onPage: (page, cursor) => {
        const replay = ingestTaskReplayPage(state, page, () => true, cursor);
        return { nextCursor: replay.nextCursor, settled: replay.done };
      },
    });

    // Starts connected -> zero timers armed.
    await vi.advanceTimersByTimeAsync(0);
    expect(readPage).toHaveBeenCalledTimes(1);
    expect(vi.getTimerCount()).toBe(0);

    // Mid-flight push drop -> fallback timer MUST be armed immediately so observer never hangs.
    setConnected(false);
    expect(vi.getTimerCount()).toBe(1);

    await vi.advanceTimersByTimeAsync(500);
    expect(readPage).toHaveBeenCalledTimes(2);
    // Still disconnected -> arms next fallback timer.
    expect(vi.getTimerCount()).toBe(1);

    // Push recovers -> cancels fallback timer and reconciles once -> settles.
    setConnected(true);
    await taskPromise;
    expect(readPage).toHaveBeenCalledTimes(3);
    expect(vi.getTimerCount()).toBe(0);
    expect(statusListeners.size).toBe(0);
    expect(reconnectListeners.size).toBe(0);
  });
});
