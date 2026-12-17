import { afterEach, describe, expect, it, vi } from 'vitest';
import type { ApiTransport, RequestOptions } from '../transport';
import type { EndpointPorts, JsonObject } from './contracts';
import { createEndpointRegistry, createLazyAsyncDomain } from './index';

class FakeApiError extends Error {
  status?: number;
  code?: string;
  constructor(message: string, props: { status?: number; code?: string } = {}) {
    super(message);
    Object.assign(this, props);
  }
}

interface RecordedRequest {
  path: string;
  options: RequestOptions;
}

function createFakeTransport() {
  const requests: RecordedRequest[] = [];
  const affinityCalls: Array<[unknown, unknown, unknown]> = [];
  let nextResponse: unknown = { ok: true, items: [] };
  const transport = {
    request: vi.fn(async <T = JsonObject | null>(path: string, options: RequestOptions = {}) => {
      requests.push({ path, options });
      return nextResponse as T;
    }),
    resolvePath: vi.fn((path: string) => `/prefix${path}`),
    pageRequestId: 'req-test',
    ApiError: FakeApiError,
    newIdempotencyKey: vi.fn(() => 'idem-1'),
    observeHttpFailure: vi.fn(),
    taskStartAffinityOptions: vi.fn((_body: unknown, opts?: RequestOptions) => opts ?? {}),
    bindTaskAffinity: vi.fn((taskId: unknown, convId?: unknown, explicitKey?: unknown) => {
      affinityCalls.push([taskId, convId, explicitKey]);
      return String(explicitKey ?? convId ?? taskId ?? '');
    }),
  } as unknown as ApiTransport;
  return {
    transport,
    requests,
    affinityCalls,
    setResponse(value: unknown) { nextResponse = value; },
  };
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

afterEach(() => {
  vi.restoreAllMocks();
  vi.resetModules();
  vi.doUnmock('./tasks');
  vi.doUnmock('./chat');
  vi.doUnmock('./translate');
  vi.doUnmock('./server-config');
  vi.doUnmock('./providers');
  vi.doUnmock('./health');
  vi.doUnmock('./client-crash');
  vi.doUnmock('./features');
  vi.doUnmock('./network');
});

describe('createLazyAsyncDomain', () => {
  const fakePorts = { readLanguage: () => 'en' } as unknown as EndpointPorts;

  it('defers loading until invocation, stays non-thenable, and exposes function members', () => {
    const owner: Record<string, unknown> = {};
    const load = vi.fn(async () => () => ({ ping: async () => 'pong' }));
    const proxy = createLazyAsyncDomain(owner, fakePorts, 'sample', load);
    owner.sample = proxy;

    expect(load).not.toHaveBeenCalled();
    expect((proxy as unknown as { then?: unknown }).then).toBeUndefined();
    expect(typeof proxy.ping).toBe('function');
    expect(Object.keys(proxy)).toEqual([]);
    expect(load).not.toHaveBeenCalled();
  });

  it('coalesces concurrent calls, preserves arguments and replaces the owner slot', async () => {
    const owner: Record<string, unknown> = {};
    const gate = deferred<(ports: EndpointPorts) => {
      tag: string;
      echo(this: { tag: string }, value: string, count: number): Promise<string>;
      notFn: number;
    }>();
    const load = vi.fn(() => gate.promise);
    const factory = vi.fn(() => ({
      tag: 'loaded',
      async echo(this: { tag: string }, value: string, count: number) {
        return `${this.tag}:${value}:${count}`;
      },
      notFn: 42,
    }));

    const proxy = createLazyAsyncDomain(owner, fakePorts, 'sample', load);
    owner.sample = proxy;

    const first = proxy.echo('a', 1);
    const second = proxy.echo('b', 2);
    expect(load).toHaveBeenCalledTimes(1);
    expect(owner.sample).toBe(proxy);

    gate.resolve(factory);
    await expect(Promise.all([first, second])).resolves.toEqual(['loaded:a:1', 'loaded:b:2']);
    expect(factory).toHaveBeenCalledTimes(1);
    expect(factory).toHaveBeenCalledWith(fakePorts);

    const instance = owner.sample as { echo(v: string, c: number): Promise<string>; notFn: number };
    expect(instance).not.toBe(proxy);
    await expect(instance.echo('c', 3)).resolves.toBe('loaded:c:3');
    expect(proxy.notFn).toBe(42);
    expect(load).toHaveBeenCalledTimes(1);
  });

  it('rejects with TypeError if an invoked member is not a function on the loaded domain', async () => {
    const owner: Record<string, unknown> = {};
    const proxy = createLazyAsyncDomain(
      owner,
      fakePorts,
      'sample',
      async () => () => ({ value: 'constant' as unknown as () => Promise<void> }),
    );
    owner.sample = proxy;

    await expect(proxy.value()).rejects.toThrow(TypeError);
  });

  it('resets pending load on import rejection or factory throw so a later call retries cleanly', async () => {
    const owner: Record<string, unknown> = {};
    const networkError = new Error('chunk offline');
    const factoryError = new Error('factory boom');
    const load = vi.fn<() => Promise<(ports: EndpointPorts) => { ping(): Promise<string> }>>()
      .mockRejectedValueOnce(networkError)
      .mockResolvedValueOnce(() => { throw factoryError; })
      .mockResolvedValueOnce(() => ({ ping: async () => 'ok' }));

    const proxy = createLazyAsyncDomain(owner, fakePorts, 'sample', load);
    owner.sample = proxy;

    await expect(Promise.allSettled([proxy.ping(), proxy.ping()])).resolves.toEqual([
      { status: 'rejected', reason: networkError },
      { status: 'rejected', reason: networkError },
    ]);
    expect(owner.sample).toBe(proxy);
    expect(load).toHaveBeenCalledTimes(1);

    await expect(proxy.ping()).rejects.toBe(factoryError);
    expect(owner.sample).toBe(proxy);
    expect(load).toHaveBeenCalledTimes(2);

    await expect(proxy.ping()).resolves.toBe('ok');
    expect(owner.sample).not.toBe(proxy);
    expect(load).toHaveBeenCalledTimes(3);
  });

  it('serves declared syncMembers synchronously without triggering module load', async () => {
    const owner: Record<string, unknown> = {};
    const load = vi.fn(async () => () => ({
      syncFn: (x: string) => `loaded:${x}`,
      asyncFn: async (x: string) => `async:${x}`,
    }));
    const proxy = createLazyAsyncDomain(owner, fakePorts, 'sample', load, {
      syncFn: (x: string) => `sync:${x}`,
    });
    owner.sample = proxy;

    expect(proxy.syncFn('k')).toBe('sync:k');
    expect(load).not.toHaveBeenCalled();
    expect(owner.sample).toBe(proxy);

    await expect(proxy.asyncFn('m')).resolves.toBe('async:m');
    expect(load).toHaveBeenCalledTimes(1);
    expect(owner.sample).not.toBe(proxy);
    expect((owner.sample as { syncFn(x: string): string }).syncFn('k')).toBe('loaded:k');
  });
});

describe('createEndpointRegistry lazy and eager domains', () => {
  const lazyKeys = [
    'tasks',
    'chat',
    'translate',
    'serverConfig',
    'providers',
    'health',
    'clientCrash',
    'features',
    'network',
  ] as const;

  it('does not instantiate newly converted lazy domains during construction and keeps them non-thenable', () => {
    const { transport } = createFakeTransport();
    const api = createEndpointRegistry(transport, () => 'en');

    for (const key of lazyKeys) {
      const domain = api[key] as unknown as Record<PropertyKey, unknown>;
      expect(domain.then, `${key}.then`).toBeUndefined();
      expect(Object.keys(domain), `${key} own keys before load`).toEqual([]);
    }
    // Matches request_inspector.js:41 runtime capability check.
    expect(typeof api.tasks.convWire).toBe('function');
  });

  it('forwards chat.bindTaskAffinity synchronously without loading chat, then stays synchronous after load', async () => {
    const { transport, affinityCalls } = createFakeTransport();
    const api = createEndpointRegistry(transport, () => 'en');
    const initialChat = api.chat;

    expect(typeof api.chat.bindTaskAffinity).toBe('function');
    expect(api.chat.bindTaskAffinity('t-1', 'c-1', 'key-1')).toBe('key-1');
    expect(affinityCalls).toEqual([['t-1', 'c-1', 'key-1']]);
    expect(api.chat).toBe(initialChat);

    await api.chat.abortConv('c-1');
    expect(api.chat).not.toBe(initialChat);
    expect(api.chat.bindTaskAffinity('t-2', 'c-2', 'key-2')).toBe('key-2');
    expect(affinityCalls).toEqual([
      ['t-1', 'c-1', 'key-1'],
      ['t-2', 'c-2', 'key-2'],
    ]);
  });

  it('resolves, forwards arguments, and replaces registry slots for all 9 newly lazy domains', async () => {
    const { transport, requests, setResponse } = createFakeTransport();
    const api = createEndpointRegistry(transport, () => 'en');

    const tasksProxy = api.tasks;
    setResponse({ turns: [] });
    await expect(api.tasks.convWire('conv/1')).resolves.toEqual({ turns: [] });
    expect(api.tasks).not.toBe(tasksProxy);
    const tasksLoaded = api.tasks;
    await api.tasks.abort('task-9');
    expect(api.tasks).toBe(tasksLoaded);
    expect(requests.at(-2)?.path).toBe('/api/v4/tasks/conv-wire/conv%2F1');
    expect(requests.at(-1)).toEqual({
      path: '/api/v4/tasks/task-9/abort',
      options: { method: 'POST', json: undefined, onError: 'null' },
    });

    const chatProxy = api.chat;
    setResponse({ ok: true });
    await api.chat.humanResponse('g-1', 'yes', 'c-1');
    expect(api.chat).not.toBe(chatProxy);
    expect(requests.at(-1)).toEqual({
      path: '/api/v4/chat/human-response',
      options: { method: 'POST', json: { guidanceId: 'g-1', response: 'yes' }, convId: 'c-1' },
    });

    const translateProxy = api.translate;
    setResponse({ items: [{ id: 'tr-1' }] });
    await expect(api.translate.pollBatch(['tr-1'])).resolves.toEqual([{ id: 'tr-1' }]);
    expect(api.translate).not.toBe(translateProxy);
    expect(requests.at(-1)).toEqual({
      path: '/api/v4/translate/poll-batch',
      options: { method: 'POST', json: { taskIds: ['tr-1'] }, onError: 'null' },
    });

    const healthProxy = api.health;
    setResponse({ status: 'ok' });
    await expect(api.health.info({ timeout: 4000 })).resolves.toEqual({ status: 'ok' });
    expect(api.health).not.toBe(healthProxy);
    expect(requests.at(-1)).toEqual({
      path: '/api/health',
      options: { method: 'GET', onError: 'null', timeout: 4000 },
    });

    const serverConfigProxy = api.serverConfig;
    setResponse({ prompt: 'base' });
    await expect(api.serverConfig.defaultSystemPrompt(true, false)).resolves.toEqual({ prompt: 'base' });
    expect(api.serverConfig).not.toBe(serverConfigProxy);
    expect(requests.at(-1)?.path).toBe('/api/v4/system-prompt/default?project=1&tools=0');

    const providersProxy = api.providers;
    setResponse({ ok: true, items: [{ key: 'openai' }] });
    await expect(api.providers.templates()).resolves.toEqual([{ key: 'openai' }]);
    expect(api.providers).not.toBe(providersProxy);
    expect(requests.at(-1)?.path).toBe('/api/v4/providers/templates');

    const clientCrashProxy = api.clientCrash;
    setResponse({ stored: true });
    await expect(api.clientCrash.report({ schema: 'tofu.client-crash/v1' })).resolves.toEqual({ stored: true });
    expect(api.clientCrash).not.toBe(clientCrashProxy);
    expect(requests.at(-1)).toEqual({
      path: '/api/v4/client/crash-report',
      options: { method: 'POST', json: { schema: 'tofu.client-crash/v1' }, onError: 'throw' },
    });

    const featuresProxy = api.features;
    setResponse(null);
    await api.features.set({ debug_mode: true });
    expect(api.features).not.toBe(featuresProxy);
    expect(requests.at(-1)).toEqual({
      path: '/api/v4/features',
      options: { method: 'POST', json: { debug_mode: true }, parse: 'response' },
    });

    const networkProxy = api.network;
    setResponse({ any_ok: true });
    await expect(api.network.proxyTest({ url: 'http://127.0.0.1:8080' })).resolves.toEqual({ any_ok: true });
    expect(api.network).not.toBe(networkProxy);
    expect(requests.at(-1)).toEqual({
      path: '/api/v4/network/proxy-test',
      options: { method: 'POST', json: { url: 'http://127.0.0.1:8080' } },
    });
  });

  it('retries cleanly when a dynamic domain import fails in createEndpointRegistry', async () => {
    vi.resetModules();
    let attempts = 0;
    const createHealthEndpoints = vi.fn(() => ({
      info: vi.fn(async () => ({ ok: true })),
    }));
    vi.doMock('./health', () => {
      attempts += 1;
      if (attempts === 1) throw new Error('offline health chunk');
      return { createHealthEndpoints };
    });

    const { createEndpointRegistry: freshCreateRegistry } = await import('./index');
    const { transport } = createFakeTransport();
    const api = freshCreateRegistry(transport, () => 'en');
    const initialHealth = api.health;

    expect(attempts).toBe(0);
    const firstFailure = await api.health.info().then(
      () => null,
      (error: unknown) => error as { message?: string; cause?: { message?: string } },
    );
    expect(firstFailure?.cause?.message ?? firstFailure?.message).toContain('offline health chunk');
    expect(api.health).toBe(initialHealth);

    await expect(api.health.info()).resolves.toEqual({ ok: true });
    expect(attempts).toBe(2);
    expect(createHealthEndpoints).toHaveBeenCalledTimes(1);
    expect(api.health).not.toBe(initialHealth);
  });

  it('keeps boot-path, sync-URL, and fire-and-forget clientError domains eagerly instantiated', async () => {
    const { transport, requests } = createFakeTransport();
    const api = createEndpointRegistry(transport, () => 'en');

    expect(Object.keys(api.bootstrap)).toContain('get');
    expect(Object.keys(api.users)).toContain('me');
    expect(Object.keys(api.folders)).toContain('list');
    expect(Object.keys(api.activity).length).toBeGreaterThan(0);
    expect(Object.keys(api.artifacts)).toContain('rawUrl');
    expect(Object.keys(api.motion)).toContain('fileUrl');
    expect(Object.keys(api.conversations)).toContain('exportMarkdownUrl');
    // Kept eager because artifacts.js:926 calls Api.clientError.report() without .catch().
    expect(Object.keys(api.clientError)).toEqual(['report']);

    expect(api.artifacts.rawUrl('a/1')).toBe('/prefix/api/artifacts/a%2F1/raw');
    expect(api.motion.fileUrl('m-1', 'video')).toBe('/prefix/api/v4/motion/videos/m-1/file?part=video');
    expect(typeof api.conversations.exportMarkdownUrl('c-1')).toBe('string');

    const initialClientError = api.clientError;
    await api.clientError.report({ message: 'audit' });
    expect(api.clientError).toBe(initialClientError);
    expect(requests.at(-1)).toEqual({
      path: '/api/client-error',
      options: { method: 'POST', json: { message: 'audit' }, onError: 'null', parse: 'none' },
    });
  });
});
