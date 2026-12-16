// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import { createCoalescedBootRequest, type BootstrapReadyPayload } from './boot-coalesce';

describe('cold-boot /api/v4/boot <-> /api/v4/bootstrap coalescing', () => {
  afterEach(() => {
    vi.useRealTimers();
  });

  it('coalesces the first GET /api/v4/boot probe when bootstrap reports storageReady', async () => {
    const transport = vi.fn(async (path: string) => ({ from: path }));
    const req = createCoalescedBootRequest({
      request: transport as <T = unknown>(path: string, options?: Record<string, unknown>) => Promise<T>,
      getBootstrapPromise: () => Promise.resolve({ ready: { ok: true, storageReady: true, status: 200 } }),
      now: () => 1_760_000_000_000,
    });

    const first = await req<{ status: string; readyAt: number }>('/api/v4/boot', { timeout: 3000, onError: 'throw' });
    expect(transport).not.toHaveBeenCalled();
    expect(first.status).toBe('ready');
    expect(first.readyAt).toBe(1_760_000_000_000);

    // Any subsequent probe goes directly to the real /api/v4/boot endpoint.
    await req('/api/v4/boot', { timeout: 3000 });
    expect(transport).toHaveBeenCalledTimes(1);
    expect(transport).toHaveBeenCalledWith('/api/v4/boot', { timeout: 3000 });
  });

  it('falls through to GET /api/v4/boot when bootstrap reports storage not ready or fails', async () => {
    const transport = vi.fn(async () => ({ status: 'running', phaseTotal: 9, phases: [] }));
    const notReadyReq = createCoalescedBootRequest({
      request: transport as <T = unknown>(path: string, options?: Record<string, unknown>) => Promise<T>,
      getBootstrapPromise: () => Promise.resolve({ ready: { ok: false, storageReady: false, status: 503 } }),
    });

    const res1 = await notReadyReq<{ status: string }>('/api/v4/boot', { timeout: 3000 });
    expect(res1.status).toBe('running');
    expect(transport).toHaveBeenCalledTimes(1);

    const rejectedReq = createCoalescedBootRequest({
      request: transport as <T = unknown>(path: string, options?: Record<string, unknown>) => Promise<T>,
      getBootstrapPromise: () => Promise.reject(new Error('network down')),
    });
    const res2 = await rejectedReq<{ status: string }>('/api/v4/boot', { timeout: 3000 });
    expect(res2.status).toBe('running');
    expect(transport).toHaveBeenCalledTimes(2);
  });

  it('never coalesces POST /api/v4/boot/retry or non-boot requests', async () => {
    const transport = vi.fn(async (path: string) => ({ ok: true, path }));
    const req = createCoalescedBootRequest({
      request: transport as <T = unknown>(path: string, options?: Record<string, unknown>) => Promise<T>,
      getBootstrapPromise: () => Promise.resolve({ ready: { ok: true, storageReady: true } }),
    });

    await req('/api/v4/boot/retry', { method: 'POST', timeout: 3000 });
    await req('/api/health', { timeout: 3000 });
    expect(transport).toHaveBeenCalledTimes(2);
    expect(transport).toHaveBeenNthCalledWith(1, '/api/v4/boot/retry', { method: 'POST', timeout: 3000 });
    expect(transport).toHaveBeenNthCalledWith(2, '/api/health', { timeout: 3000 });
  });

  it('falls through to GET /api/v4/boot if bootstrap stalls past the probe timeout', async () => {
    vi.useFakeTimers();
    const transport = vi.fn(async () => ({ status: 'running', phases: [] }));
    const neverSettling = new Promise<BootstrapReadyPayload | null>(() => {});
    const req = createCoalescedBootRequest({
      request: transport as <T = unknown>(path: string, options?: Record<string, unknown>) => Promise<T>,
      getBootstrapPromise: () => neverSettling,
    });

    const pending = req<{ status: string }>('/api/v4/boot', { timeout: 500 });
    await vi.advanceTimersByTimeAsync(500);
    const result = await pending;
    expect(result.status).toBe('running');
    expect(transport).toHaveBeenCalledTimes(1);
  });
});
