// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import { createCoalescedBootRequest, type BootstrapReadyPayload } from './boot-coalesce';
import { createBootstrapEndpoints } from '../../api/endpoint-registry/bootstrap';
import type { EndpointPorts } from '../../api/endpoint-registry/contracts';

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

  it('passes exclude query param on bootstrap endpoint and coalesces when modelRouting is excluded', async () => {
    const get = vi.fn(async () => ({ ready: { ok: true, storageReady: true, status: 200 }, modelRouting: null }));
    const endpoints = createBootstrapEndpoints({ get } as unknown as EndpointPorts);

    await endpoints.get({ timeout: 15000, exclude: ['modelRouting'] });
    expect(get).toHaveBeenLastCalledWith('/api/v4/bootstrap', {
      onError: 'null',
      coalesce: true,
      timeout: 15000,
      query: { exclude: 'modelRouting' },
    });

    await endpoints.get({ timeout: 15000 });
    expect(get).toHaveBeenLastCalledWith('/api/v4/bootstrap', {
      onError: 'null',
      coalesce: true,
      timeout: 15000,
    });

    const transport = vi.fn(async () => ({ status: 'running' }));
    const req = createCoalescedBootRequest({
      request: transport as <T = unknown>(path: string, options?: Record<string, unknown>) => Promise<T>,
      getBootstrapPromise: () => Promise.resolve({
        ready: { ok: true, storageReady: true, status: 200 },
        modelRouting: null,
      } as BootstrapReadyPayload),
    });
    const boot = await req<{ status: string }>('/api/v4/boot', { timeout: 3000 });
    expect(boot.status).toBe('ready');
    expect(transport).not.toHaveBeenCalled();
  });

  it('api.js excludes modelRouting only when world hides classic chrome and setup=1 is absent', async () => {
    const { readFileSync } = await vi.importActual<{
      readFileSync(path: string, encoding: string): string;
    }>('node:fs');
    const { resolve } = await vi.importActual<{
      resolve(...paths: string[]): string;
    }>('node:path');
    const { cwd } = await vi.importActual<{ cwd(): string }>('node:process');
    const apiSource = readFileSync(resolve(cwd(), 'frontend/src/runtime/sections/api.js'), 'utf8');
    const runApi = new Function(
      'runtimeScope',
      'requiredApiTransport',
      'location',
      '_worldHidesClassicChrome',
      'createEndpointRegistry',
      'startWorkspaceBootstrap',
      apiSource,
    );
    const runApiSection = (worldHidden: boolean, search = '') => {
      const bootstrapCalls: unknown[] = [];
      const startOptions: unknown[] = [];
      runApi(
        {},
        {},
        { search },
        () => worldHidden,
        () => ({
          bootstrap: {
            get: (opts: unknown) => {
              bootstrapCalls.push(opts);
              return Promise.resolve(null);
            },
          },
        }),
        (loader: () => Promise<unknown>, opts?: unknown) => {
          startOptions.push(opts);
          return loader();
        },
      );
      return { bootstrapCalls, startOptions };
    };

    const worldBoot = runApiSection(true);
    expect(worldBoot.bootstrapCalls).toEqual([{ onError: 'null', timeout: 15000, exclude: ['modelRouting'] }]);
    expect(worldBoot.startOptions).toEqual([{ exclude: ['modelRouting'] }]);

    const chatBoot = runApiSection(false);
    expect(chatBoot.bootstrapCalls).toEqual([{ onError: 'null', timeout: 15000 }]);
    expect(chatBoot.startOptions).toEqual([undefined]);

    const setupBoot = runApiSection(true, '?setup=1');
    expect(setupBoot.bootstrapCalls).toEqual([{ onError: 'null', timeout: 15000 }]);
    expect(setupBoot.startOptions).toEqual([undefined]);
  });
});
