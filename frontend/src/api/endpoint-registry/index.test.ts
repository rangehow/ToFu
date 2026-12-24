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
  vi.doUnmock('./client-error');
  vi.doUnmock('./artifacts');
  vi.doUnmock('./motion');
  vi.doUnmock('./conversations');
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
    'conversations',
    'chat',
    'translate',
    'serverConfig',
    'providers',
    'health',
    'clientCrash',
    'clientError',
    'artifacts',
    'motion',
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

  it('serves artifacts and motion sync URL builders without loading modules and matches loaded outputs', async () => {
    const { transport, requests } = createFakeTransport();
    const api = createEndpointRegistry(transport, () => 'en');
    const initialArtifacts = api.artifacts;
    const initialMotion = api.motion;

    const preArtifacts = {
      raw: api.artifacts.rawUrl('a/1?b=c'),
      view: api.artifacts.viewUrl('a/1?b=c'),
      download: api.artifacts.downloadUrl('a/1?b=c'),
      exportPdf: api.artifacts.exportPdfUrl('a/1?b=c'),
    };
    expect(preArtifacts).toEqual({
      raw: '/prefix/api/artifacts/a%2F1%3Fb%3Dc/raw',
      view: '/prefix/api/artifacts/a%2F1%3Fb%3Dc/view',
      download: '/prefix/api/artifacts/a%2F1%3Fb%3Dc/download',
      exportPdf: '/prefix/api/artifacts/a%2F1%3Fb%3Dc/export?format=pdf',
    });

    const preMotion = {
      fileWithPart: api.motion.fileUrl('m/1', 'video/mp4'),
      fileEmptyPart: api.motion.fileUrl('m/1', ''),
      fileOmittedPart: api.motion.fileUrl('m/1', undefined as unknown as string),
      sceneFile: api.motion.sceneFileUrl('m/1', 'scene/2'),
      cinemaFile: api.motion.cinemaFileUrl('c/1', 'dir/a b.mp4'),
      slidesNoRev: api.motion.cinemaSlidesPageHtmlUrl('c/1', 'deck/1.html', 2),
      slidesZeroRev: api.motion.cinemaSlidesPageHtmlUrl('c/1', 'deck/1.html', 2, 0),
      slidesWithRev: api.motion.cinemaSlidesPageHtmlUrl('c/1', 'deck/1.html', 2, 7),
    };
    expect(preMotion).toEqual({
      fileWithPart: '/prefix/api/v4/motion/videos/m%2F1/file?part=video%2Fmp4',
      fileEmptyPart: '/prefix/api/v4/motion/videos/m%2F1/file',
      fileOmittedPart: '/prefix/api/v4/motion/videos/m%2F1/file',
      sceneFile: '/prefix/api/v4/motion/videos/m%2F1/scenes/scene%2F2/file',
      cinemaFile: '/prefix/api/v4/motion/cinema/file?conv_id=c%2F1&path=dir%2Fa%20b.mp4',
      slidesNoRev: '/prefix/api/v4/slides/page-html?conv_id=c%2F1&path=deck%2F1.html&page=2',
      slidesZeroRev: '/prefix/api/v4/slides/page-html?conv_id=c%2F1&path=deck%2F1.html&page=2',
      slidesWithRev: '/prefix/api/v4/slides/page-html?conv_id=c%2F1&path=deck%2F1.html&page=2&v=7',
    });

    await Promise.resolve();
    expect(api.artifacts).toBe(initialArtifacts);
    expect(api.motion).toBe(initialMotion);
    expect(Object.keys(api.artifacts)).toEqual([]);
    expect(Object.keys(api.motion)).toEqual([]);
    expect(requests).toEqual([]);

    await api.artifacts.meta('a/1');
    await api.motion.status();
    expect(api.artifacts).not.toBe(initialArtifacts);
    expect(api.motion).not.toBe(initialMotion);
    expect(Object.keys(api.artifacts)).toContain('rawUrl');
    expect(Object.keys(api.motion)).toContain('fileUrl');

    expect({
      raw: api.artifacts.rawUrl('a/1?b=c'),
      view: api.artifacts.viewUrl('a/1?b=c'),
      download: api.artifacts.downloadUrl('a/1?b=c'),
      exportPdf: api.artifacts.exportPdfUrl('a/1?b=c'),
    }).toEqual(preArtifacts);
    expect({
      fileWithPart: api.motion.fileUrl('m/1', 'video/mp4'),
      fileEmptyPart: api.motion.fileUrl('m/1', ''),
      fileOmittedPart: api.motion.fileUrl('m/1', undefined as unknown as string),
      sceneFile: api.motion.sceneFileUrl('m/1', 'scene/2'),
      cinemaFile: api.motion.cinemaFileUrl('c/1', 'dir/a b.mp4'),
      slidesNoRev: api.motion.cinemaSlidesPageHtmlUrl('c/1', 'deck/1.html', 2),
      slidesZeroRev: api.motion.cinemaSlidesPageHtmlUrl('c/1', 'deck/1.html', 2, 0),
      slidesWithRev: api.motion.cinemaSlidesPageHtmlUrl('c/1', 'deck/1.html', 2, 7),
    }).toEqual(preMotion);
  });

  it('serves conversations.exportMarkdownUrl synchronously without loading or prefixing and matches loaded output', async () => {
    const { transport, requests } = createFakeTransport();
    const api = createEndpointRegistry(transport, () => 'en');
    const initialConversations = api.conversations;

    const preUrl = api.conversations.exportMarkdownUrl('c/1?a=b');
    expect(preUrl).toBe('/api/v4/conversations/c%2F1%3Fa%3Db/export?format=markdown');
    expect(transport.resolvePath).not.toHaveBeenCalled();

    await Promise.resolve();
    expect(api.conversations).toBe(initialConversations);
    expect(Object.keys(api.conversations)).toEqual([]);
    expect(requests).toEqual([]);

    await api.conversations.preview('c/1');
    expect(api.conversations).not.toBe(initialConversations);
    expect(Object.keys(api.conversations)).toContain('exportMarkdownUrl');
    expect(api.conversations.exportMarkdownUrl('c/1?a=b')).toBe(preUrl);
  });

  it('resolves, forwards arguments, and replaces registry slots for all 13 lazy domains', async () => {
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

    const conversationsProxy = api.conversations;
    setResponse({ id: 'conv/1', title: 'Hello' });
    await expect(api.conversations.preview('conv/1')).resolves.toEqual({ id: 'conv/1', title: 'Hello' });
    expect(api.conversations).not.toBe(conversationsProxy);
    const conversationsLoaded = api.conversations;
    await api.conversations.dismissPendingResume(['conv/1']);
    expect(api.conversations).toBe(conversationsLoaded);
    expect(requests.at(-2)).toEqual({
      path: '/api/v4/conversations/conv%2F1/preview',
      options: { method: 'GET', onError: 'null' },
    });
    expect(requests.at(-1)).toEqual({
      path: '/api/v4/conversations/pending-resume/dismiss',
      options: { method: 'POST', json: { conversationIds: ['conv/1'] }, onError: 'null' },
    });

    const chatProxy = api.chat;
    setResponse({ ok: true });
    await api.chat.humanResponse('g-1', 'yes', 'c-1');
    expect(api.chat).not.toBe(chatProxy);
    expect(requests.at(-1)).toEqual({
      path: '/api/v4/chat/human-response',
      options: { method: 'POST', json: { guidanceId: 'g-1', response: 'yes' }, convId: 'c-1' },
    });

    setResponse({ ok: true, scope: 'pending', removedCount: 150, remainingActiveCount: 1 });
    await expect(api.chat.queueClearPending('conv/1')).resolves.toEqual({
      ok: true,
      scope: 'pending',
      removedCount: 150,
      remainingActiveCount: 1,
    });
    expect(requests.at(-1)).toEqual({
      path: '/api/v4/chat/queue/conv%2F1',
      options: { method: 'DELETE', query: { scope: 'pending' }, onError: 'throw', convId: 'conv/1' },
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

    const clientErrorProxy = api.clientError;
    setResponse(null);
    await expect(api.clientError.report({ message: 'audit' })).resolves.toBeNull();
    expect(api.clientError).not.toBe(clientErrorProxy);
    expect(requests.at(-1)).toEqual({
      path: '/api/client-error',
      options: { method: 'POST', json: { message: 'audit' }, onError: 'null', parse: 'none' },
    });

    const artifactsProxy = api.artifacts;
    setResponse({ id: 'a/1' });
    await expect(api.artifacts.meta('a/1')).resolves.toEqual({ id: 'a/1' });
    expect(api.artifacts).not.toBe(artifactsProxy);
    expect(requests.at(-1)).toEqual({
      path: '/api/v4/artifacts/a%2F1',
      options: { method: 'GET', onError: 'null' },
    });

    const motionProxy = api.motion;
    setResponse({ ready: true });
    await expect(api.motion.status()).resolves.toEqual({ ready: true });
    expect(api.motion).not.toBe(motionProxy);
    expect(requests.at(-1)).toEqual({
      path: '/api/v4/motion/status',
      options: { method: 'GET', onError: 'null' },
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

  it('defers importing conversations, client-error, artifacts, and motion and lets rejections retry cleanly', async () => {
    vi.resetModules();
    let conversationsAttempts = 0;
    let clientErrorAttempts = 0;
    let artifactsLoads = 0;
    let motionLoads = 0;
    const preview = vi.fn(async () => ({ id: 'c/1' }));
    const report = vi.fn(async () => null);
    vi.doMock('./conversations', () => {
      conversationsAttempts += 1;
      if (conversationsAttempts === 1) throw new Error('offline conversations chunk');
      return { createConversationsEndpoints: () => ({ preview }) };
    });
    vi.doMock('./client-error', () => {
      clientErrorAttempts += 1;
      if (clientErrorAttempts === 1) throw new Error('offline client-error chunk');
      return { createClientErrorEndpoints: () => ({ report }) };
    });
    vi.doMock('./artifacts', () => {
      artifactsLoads += 1;
      return { createArtifactsEndpoints: () => ({ meta: async () => null }) };
    });
    vi.doMock('./motion', () => {
      motionLoads += 1;
      return { createMotionEndpoints: () => ({ status: async () => null }) };
    });

    const { createEndpointRegistry: freshCreateRegistry } = await import('./index');
    const { transport } = createFakeTransport();
    const api = freshCreateRegistry(transport, () => 'en');
    const initialClientError = api.clientError;
    const initialConversations = api.conversations;

    expect(api.conversations.exportMarkdownUrl('c/1')).toBe('/api/v4/conversations/c%2F1/export?format=markdown');
    api.artifacts.rawUrl('a/1');
    api.artifacts.viewUrl('a/1');
    api.artifacts.downloadUrl('a/1');
    api.artifacts.exportPdfUrl('a/1');
    api.motion.fileUrl('m/1', 'video');
    api.motion.sceneFileUrl('m/1', 's/1');
    api.motion.cinemaFileUrl('c/1', 'p');
    api.motion.cinemaSlidesPageHtmlUrl('c/1', 'p', 1, 2);
    await Promise.resolve();
    expect(conversationsAttempts).toBe(0);
    expect(clientErrorAttempts).toBe(0);
    expect(artifactsLoads).toBe(0);
    expect(motionLoads).toBe(0);

    const convFailure = await api.conversations.preview('c/1').then(
      () => null,
      (error: unknown) => error as { message?: string; cause?: { message?: string } },
    );
    expect(convFailure?.cause?.message ?? convFailure?.message).toContain('offline conversations chunk');
    expect(api.conversations).toBe(initialConversations);
    await expect(api.conversations.preview('c/1')).resolves.toEqual({ id: 'c/1' });
    expect(conversationsAttempts).toBe(2);
    expect(preview).toHaveBeenCalledWith('c/1');
    expect(api.conversations).not.toBe(initialConversations);

    let caught: unknown = null;
    const settled = await Promise.resolve(api.clientError.report({ message: 'offline' })).catch((error: unknown) => {
      caught = error;
      return 'caught';
    });
    expect(settled).toBe('caught');
    const err = caught as { message?: string; cause?: { message?: string } } | null;
    expect(err?.cause?.message ?? err?.message).toContain('offline client-error chunk');
    expect(api.clientError).toBe(initialClientError);

    await expect(Promise.resolve(api.clientError.report({ message: 'retry' })).catch(() => 'unexpected')).resolves.toBeNull();
    expect(clientErrorAttempts).toBe(2);
    expect(report).toHaveBeenCalledWith({ message: 'retry' });
    expect(api.clientError).not.toBe(initialClientError);
  });

  it('keeps boot-path domains eagerly instantiated', () => {
    const { transport } = createFakeTransport();
    const api = createEndpointRegistry(transport, () => 'en');

    expect(Object.keys(api.bootstrap)).toContain('get');
    expect(Object.keys(api.users)).toContain('me');
    expect(Object.keys(api.folders)).toContain('list');
    expect(Object.keys(api.activity).length).toBeGreaterThan(0);
  });
});
