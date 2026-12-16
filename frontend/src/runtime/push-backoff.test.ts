// @vitest-environment jsdom
/** Verify push.js equal-jitter backoff floor, passive connect preservation, and status-change edge notifications. */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import PUSH_SOURCE from './sections/push.js?raw';

interface FakeSocket {
  url: string;
  protocols?: string | string[];
  readyState: number;
  onopen: (() => void) | null;
  onmessage: ((ev: { data: string }) => void) | null;
  onerror: (() => void) | null;
  onclose: ((ev: { code: number }) => void) | null;
  sent: string[];
  send(data: string): void;
  close(): void;
}

function loadPush() {
  const sockets: FakeSocket[] = [];
  class MockWebSocket {
    static CONNECTING = 0;
    static OPEN = 1;
    static CLOSING = 2;
    static CLOSED = 3;
    url: string;
    protocols?: string | string[];
    readyState = 0;
    onopen: (() => void) | null = null;
    onmessage: ((ev: { data: string }) => void) | null = null;
    onerror: (() => void) | null = null;
    onclose: ((ev: { code: number }) => void) | null = null;
    sent: string[] = [];
    constructor(url: string, protocols?: string | string[]) {
      this.url = url;
      this.protocols = protocols;
      sockets.push(this);
    }
    send(data: string) { this.sent.push(data); }
    close() { this.readyState = 3; }
  }
  const runtimeScope: Record<string, unknown> = {};
  const fn = new Function(
    'window', 'document', 'WebSocket', 'apiUrl', 'runtimeScope', 'setTimeout', 'clearTimeout', 'setInterval', 'clearInterval', 'console',
    `${PUSH_SOURCE}\nreturn { pushConnect, pushSubscribe, pushUnsubscribe, pushIsConnected, pushGetLatency, pushOnLatency, pushOnReconnect, pushOnStatusChange, pushRpcRequest, _push };`,
  );
  const api = fn(
    window,
    document,
    MockWebSocket,
    (p: string) => p,
    runtimeScope,
    globalThis.setTimeout,
    globalThis.clearTimeout,
    globalThis.setInterval,
    globalThis.clearInterval,
    { info() {}, warn() {}, error() {}, debug() {} },
  );
  return { api, sockets, runtimeScope };
}

describe('push.js reconnect backoff floor and status transitions', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.spyOn(Math, 'random').mockReturnValue(0);
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.useRealTimers();
  });

  it('enforces a >=500ms equal-jitter floor and ignores passive subscribe/rpc during backoff', async () => {
    const { api, sockets } = loadPush();
    api.pushConnect();
    expect(sockets).toHaveLength(1);

    // Simulate immediate 403 handshake failure (never opened).
    sockets[0].readyState = 3;
    sockets[0].onclose?.({ code: 1006 });
    expect(api.pushGetLatency()).toMatchObject({
      connected: false,
      everConnected: false,
      downReason: 'handshake',
    });

    // Even with Math.random() === 0, delay must be >= 500ms (0.5 * 1000ms), never 0-50ms.
    vi.advanceTimersByTime(499);
    expect(sockets).toHaveLength(1);

    // Passive callers during backoff must NOT clobber _reconnectTimer or open new sockets.
    api.pushSubscribe('project', '*', () => {});
    api.pushSubscribe('notify', '*', () => {});
    api._push.send({ action: 'ping' });
    await expect(api.pushRpcRequest('test.method', {})).rejects.toThrow();
    expect(sockets).toHaveLength(1);

    // Once the 500ms floor elapses, exactly one retry opens.
    vi.advanceTimersByTime(2);
    expect(sockets).toHaveLength(2);

    // Second failure backs off further: 0.5 * 1500ms = 750ms floor.
    sockets[1].readyState = 3;
    sockets[1].onclose?.({ code: 1006 });
    vi.advanceTimersByTime(749);
    expect(sockets).toHaveLength(2);
    vi.advanceTimersByTime(2);
    expect(sockets).toHaveLength(3);
  });

  it('emits pushOnStatusChange on connected -> disconnected -> connected edges', () => {
    const { api, sockets } = loadPush();
    const transitions: boolean[] = [];
    const unsub = api.pushOnStatusChange((connected: boolean) => transitions.push(connected));

    api.pushConnect();
    sockets[0].readyState = 1;
    sockets[0].onopen?.();
    expect(transitions).toEqual([true]);

    sockets[0].readyState = 3;
    sockets[0].onclose?.({ code: 1006 });
    expect(transitions).toEqual([true, false]);
    expect(api.pushGetLatency()).toMatchObject({
      connected: false,
      everConnected: true,
      downReason: 'dropped',
    });

    // Repeated handshake failure while already disconnected does not duplicate `false`.
    vi.advanceTimersByTime(1000);
    sockets[1].readyState = 3;
    sockets[1].onclose?.({ code: 1006 });
    expect(transitions).toEqual([true, false]);

    // Reopen emits `true`.
    vi.advanceTimersByTime(2000);
    sockets[2].readyState = 1;
    sockets[2].onopen?.();
    expect(transitions).toEqual([true, false, true]);

    unsub();
  });
});
