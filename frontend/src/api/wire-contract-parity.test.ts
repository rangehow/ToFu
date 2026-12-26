// @vitest-environment jsdom
/**
 * End-to-end wire-contract parity tests between Rust tofu-front-host error
 * payloads, outer code-server gateway rejections, transport observers,
 * path resolution, and the unified connectivity banner host.
 */
import { afterEach, describe, expect, it, vi } from 'vitest';
import { normalizeErrorEnvelope, readHttpFailure } from './errors';
import {
  observeAuthExpired,
  observeHttpFailure,
  observeStorageUnavailable,
  registerUrlResolver,
  resolvePath,
} from './transport';
import { isGatewayAuthRejection, isSessionAuthExpired } from '../core/native-bridge';
import {
  AUTH_EXPIRED_BANNER_ID,
  CONNECTIVITY_HOST_ID,
  cleanupConnectivityHostIfEmpty,
  mountConnectivityBanner,
  showAuthExpiredBanner,
} from '../connectivity-banner-host';
import { createStorageAvailabilityMonitor } from '../storage-availability-monitor';

describe('frontend-backend wire-contract parity', () => {
  afterEach(() => {
    observeStorageUnavailable(null);
    observeAuthExpired(null);
    registerUrlResolver(null);
    document.body.innerHTML = '';
  });

  it('detects outer code-server gateway 401 {"error":"Unauthorized"} via readHttpFailure -> observeHttpFailure', async () => {
    const authEvents: Array<{ status: number; method: string; url: string }> = [];
    observeAuthExpired((detail) => authEvents.push(detail));

    const response = new Response(JSON.stringify({ error: 'Unauthorized' }), {
      status: 401,
      headers: { 'content-type': 'application/json' },
    });
    const err = await readHttpFailure(response, {
      method: 'GET',
      url: '/api/v4/conversations',
      requestId: 'test-parity-req',
      onFailure: observeHttpFailure,
    });

    expect(err.status).toBe(401);
    expect(isGatewayAuthRejection(401, err.envelope, err.problem)).toBe(true);
    expect(authEvents).toHaveLength(1);
    expect(authEvents[0]).toMatchObject({ status: 401, method: 'GET' });
  });

  it('does NOT misclassify a genuine Tofu RFC 7807 401 problem+json as an outer gateway rejection', async () => {
    const authEvents: unknown[] = [];
    observeAuthExpired((detail) => authEvents.push(detail));

    const response = new Response(JSON.stringify({
      type: 'urn:tofu:problem:unauthorized',
      title: 'Unauthorized',
      status: 401,
      detail: 'API token invalid',
      instance: '/api/v4/conversations',
      code: 'unauthorized',
      requestId: 'rid-123',
    }), {
      status: 401,
      headers: { 'content-type': 'application/problem+json' },
    });
    const err = await readHttpFailure(response, {
      method: 'GET',
      url: '/api/v4/conversations',
      requestId: 'test-parity-req',
      onFailure: observeHttpFailure,
    });

    expect(isGatewayAuthRejection(401, err.envelope, err.problem)).toBe(false);
    expect(isSessionAuthExpired(401, err.envelope, err.problem)).toBe(true);
    expect(authEvents).toHaveLength(1);
  });

  it('preserves Rust native_storage_error_response (no error.message) and triggers storageUnavailableObserver', async () => {
    const storageNotified = vi.fn();
    observeStorageUnavailable(storageNotified);

    const rustStoragePayload = {
      error: {
        kind: 'storage_unavailable',
        detail: '数据库暂时无法完成请求，请稍后重试',
        context: 'conversations.list',
        retryable: true,
        source: 'tofu-front-host',
        extensions: { storageCode: 'database_unavailable' },
      },
    };
    const env = normalizeErrorEnvelope(rustStoragePayload.error);
    expect(env?.kind).toBe('storage_unavailable');
    expect(env?.storageCode).toBe('database_unavailable');
    expect(env?.message).toContain('数据库暂时无法完成请求');
    expect(env?.message).not.toBe('Unknown error');

    const response = new Response(JSON.stringify(rustStoragePayload), {
      status: 503,
      headers: { 'content-type': 'application/json' },
    });
    const err = await readHttpFailure(response, {
      method: 'GET',
      url: '/api/v4/conversations',
      requestId: 'test-parity-req',
      onFailure: observeHttpFailure,
    });

    expect(err.code).toBe('storage_unavailable');
    expect(err.message).not.toContain('Unknown error');
    expect(storageNotified).toHaveBeenCalledTimes(1);
  });

  it('does not report a storage outage for a database_timeout or database_busy refusal', async () => {
    const storageNotified = vi.fn();
    observeStorageUnavailable(storageNotified);

    for (const storageCode of ['database_timeout', 'database_busy']) {
      const response = new Response(JSON.stringify({
        error: {
          kind: 'storage_unavailable',
          detail: 'request deadline elapsed',
          context: 'conversations.list',
          retryable: true,
          source: 'tofu-front-host',
          extensions: { storageCode },
        },
      }), { status: 503, headers: { 'content-type': 'application/json' } });
      await readHttpFailure(response, {
        method: 'GET',
        url: '/api/v4/conversations',
        requestId: 'test-parity-timeout',
        onFailure: observeHttpFailure,
      });
    }
    expect(storageNotified).not.toHaveBeenCalled();
  });

  it('triggers storageUnavailableObserver on RFC 7807 problem+json storage_unavailable & database_unavailable', async () => {
    const storageNotified = vi.fn();
    observeStorageUnavailable(storageNotified);

    const res1 = new Response(JSON.stringify({
      type: 'urn:tofu:problem:storage_unavailable',
      title: 'Service unavailable',
      status: 503,
      detail: 'TofuDB sidecar fenced',
      instance: '/api/v4/conversations',
      code: 'storage_unavailable',
      requestId: 'rid-s1',
    }), { status: 503, headers: { 'content-type': 'application/problem+json' } });

    await readHttpFailure(res1, {
      method: 'GET',
      url: '/api/v4/conversations',
      requestId: 'test-parity-req',
      onFailure: observeHttpFailure,
    });

    const res2 = new Response(JSON.stringify({
      type: 'urn:tofu:problem:service_unavailable',
      title: 'Service unavailable',
      status: 503,
      detail: 'database_unavailable',
      instance: '/api/v4/conversations',
      code: 'service_unavailable',
      requestId: 'rid-s2',
    }), { status: 503, headers: { 'content-type': 'application/problem+json' } });

    await readHttpFailure(res2, {
      method: 'GET',
      url: '/api/v4/conversations',
      requestId: 'test-parity-req',
      onFailure: observeHttpFailure,
    });

    expect(storageNotified).toHaveBeenCalledTimes(2);
  });

  it('keeps resolvePath idempotent under reverse-proxy subpaths', () => {
    // Simulate a reverse-proxy subpath /proxy/8080/index.html
    window.history.replaceState(null, '', '/proxy/8080/index.html');
    const once = resolvePath('/api/v4/conversations');
    const twice = resolvePath(once);
    expect(once).toBe('/proxy/8080/api/v4/conversations');
    expect(twice).toBe('/proxy/8080/api/v4/conversations');
    window.history.replaceState(null, '', '/');
  });

  it('stacks multiple banners in one connectivity host and removes host once empty', () => {
    const b1 = document.createElement('div');
    b1.id = 'test-banner-1';
    mountConnectivityBanner(document, b1);
    const b2 = showAuthExpiredBanner({ document });

    const host = document.getElementById(CONNECTIVITY_HOST_ID);
    expect(host).not.toBeNull();
    expect(host?.getAttribute('data-surface')).toBe('connectivity-status');
    expect(host?.children).toHaveLength(2);
    expect(document.getElementById(AUTH_EXPIRED_BANNER_ID)).toBe(b2);

    b1.remove();
    b2.remove();
    cleanupConnectivityHostIfEmpty(document);
    expect(document.getElementById(CONNECTIVITY_HOST_ID)).toBeNull();
  });

  it('reportUnavailable surfaces storage warning immediately even when liveness /api/health reports ready', async () => {
    const timers: Array<() => void> = [];
    const monitor = createStorageAvailabilityMonitor({
      document,
      schedule: {
        now: () => Date.now(),
        setTimeout: (cb) => { timers.push(cb); return timers.length; },
        clearTimeout: () => {},
        setInterval: (cb) => { timers.push(cb); return timers.length; },
        clearInterval: () => {},
      },
      log: { debug: () => {}, info: () => {}, warn: () => {}, error: () => {} },
      warningIconHtml: () => '!',
      isVisible: () => true,
      probeHealth: async () => ({
        ok: true,
        status: 200,
        json: async () => ({ storage: { ready: true } }),
      }),
      copy: {
        unavailableTitle: () => 'Storage unavailable',
        unavailableDescription: () => 'Writes paused',
        unavailableSince: () => '12:00',
        restartRequired: () => 'Restart needed',
        dismiss: () => 'Dismiss',
      },
    });

    monitor.reportUnavailable('database_unavailable');
    await vi.waitFor(() => {
      expect(document.getElementById('storage-warning-banner')).not.toBeNull();
    });
    const banner = document.getElementById('storage-warning-banner');
    expect(banner?.textContent).toContain('database_unavailable');
    expect(document.getElementById(CONNECTIVITY_HOST_ID)?.contains(banner)).toBe(true);

    // Explicit recovery check clears the warning once storage is ready again.
    await monitor.check();
    expect(document.getElementById('storage-warning-banner')).toBeNull();
    expect(document.getElementById(CONNECTIVITY_HOST_ID)).toBeNull();
    monitor.destroy();
  });
});

function createDeferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function createFakeSchedule() {
  let now = 1_000_000;
  let nextId = 1;
  const timers = new Map<number, { cb: () => void; delay: number; active: boolean }>();
  const add = (cb: () => void, delay: number) => {
    const id = nextId++;
    timers.set(id, { cb, delay, active: true });
    return id;
  };
  const clear = (id: number) => {
    const entry = timers.get(id);
    if (entry) entry.active = false;
  };
  return {
    port: { now: () => now, setTimeout: add, clearTimeout: clear, setInterval: add, clearInterval: clear },
    fire(delay: number) {
      const entry = [...timers.values()].reverse().find((t) => t.active && t.delay === delay);
      if (!entry) return false;
      entry.active = false;
      entry.cb();
      return true;
    },
    advance(ms: number) { now += ms; },
  };
}

const flushMicrotasks = async () => {
  for (let i = 0; i < 8; i += 1) await Promise.resolve();
};

const flushTask = () => new Promise<void>((resolve) => {
  globalThis.setTimeout(resolve, 0);
});

describe('lazy connectivity-banner-host loading in availability monitors', () => {
  afterEach(() => {
    vi.doUnmock('../connectivity-banner-host');
    vi.resetModules();
    vi.restoreAllMocks();
    document.body.innerHTML = '';
  });

  it('skips importing connectivity-banner-host when storage monitor never warns and ignores stale mounts racing clear/destroy', async () => {
    vi.resetModules();
    let loads = 0;
    let shouldFailFirst = false;
    let deferLoad = false;
    const gate = createDeferred<{
      mountConnectivityBanner: typeof mountConnectivityBanner;
      cleanupConnectivityHostIfEmpty: typeof cleanupConnectivityHostIfEmpty;
    }>();
    const mountSpy = vi.fn((doc: Document, banner: HTMLElement) => mountConnectivityBanner(doc, banner));
    const cleanupSpy = vi.fn((doc: Document) => cleanupConnectivityHostIfEmpty(doc));
    vi.doMock('../connectivity-banner-host', () => {
      loads += 1;
      if (shouldFailFirst) {
        shouldFailFirst = false;
        return Promise.reject(new Error('offline banner chunk'));
      }
      return deferLoad
        ? gate.promise
        : { mountConnectivityBanner: mountSpy, cleanupConnectivityHostIfEmpty: cleanupSpy };
    });

    const { createStorageAvailabilityMonitor: createFreshStorage } = await import('../storage-availability-monitor');
    expect(loads).toBe(0);
    deferLoad = true;
    const warn = vi.fn();
    const schedule = createFakeSchedule();
    const makeMonitor = () => createFreshStorage({
      document,
      schedule: schedule.port,
      log: { debug: () => {}, info: () => {}, warn, error: () => {} },
      warningIconHtml: () => '!',
      isVisible: () => true,
      probeHealth: async () => ({
        ok: true,
        status: 200,
        json: async () => ({ storage: { ready: true } }),
      }),
      copy: {
        unavailableTitle: () => 'Storage unavailable',
        unavailableDescription: () => 'Writes paused',
        unavailableSince: () => '12:00',
        restartRequired: () => 'Restart needed',
        dismiss: () => 'Dismiss',
      },
    });

    const healthy = makeMonitor();
    await healthy.check();
    healthy.destroy();
    await flushTask();
    expect(loads).toBe(0);

    // Import rejection degrades cleanly to inline fallback without latching the monitor broken.
    shouldFailFirst = true;
    const m1 = makeMonitor();
    m1.reportUnavailable('first_failure');
    await vi.waitFor(() => {
      expect(loads).toBe(1);
      expect(warn).toHaveBeenCalledTimes(1);
    });
    expect(document.getElementById('storage-warning-banner')).not.toBeNull();
    expect(document.getElementById('storage-warning-banner')?.textContent).toContain('first_failure');
    m1.destroy();
    expect(document.getElementById('storage-warning-banner')).toBeNull();
    expect(document.getElementById(CONNECTIVITY_HOST_ID)).toBeNull();

    // Coalescing updates pending detail; destroy racing an in-flight import suppresses mount.
    const m1b = makeMonitor();
    m1b.reportUnavailable('racing_failure');
    m1b.reportUnavailable('updated_cause');
    await vi.waitFor(() => expect(loads).toBe(2));
    expect(document.getElementById('storage-warning-banner')).toBeNull();
    m1b.destroy();
    gate.resolve({ mountConnectivityBanner: mountSpy, cleanupConnectivityHostIfEmpty: cleanupSpy });
    await flushTask();
    await flushMicrotasks();
    expect(mountSpy).not.toHaveBeenCalled();
    expect(cleanupSpy).not.toHaveBeenCalled();
    expect(document.getElementById('storage-warning-banner')).toBeNull();
    expect(document.getElementById(CONNECTIVITY_HOST_ID)).toBeNull();

    // Once resolved, a subsequent report mounts with detail and recovery clears banner and host.
    const m2 = makeMonitor();
    m2.reportUnavailable('recovered_then_down');
    await vi.waitFor(() => {
      expect(document.getElementById('storage-warning-banner')).not.toBeNull();
    });
    expect(document.getElementById('storage-warning-banner')?.textContent).toContain('recovered_then_down');
    await m2.check();
    expect(document.getElementById('storage-warning-banner')).toBeNull();
    expect(document.getElementById(CONNECTIVITY_HOST_ID)).toBeNull();
    m2.destroy();
  });

  it('skips importing connectivity-banner-host when backend monitor stays online and ignores stale mounts racing snooze/destroy', async () => {
    vi.resetModules();
    let loads = 0;
    let deferLoad = false;
    const gate = createDeferred<{
      mountConnectivityBanner: typeof mountConnectivityBanner;
      cleanupConnectivityHostIfEmpty: typeof cleanupConnectivityHostIfEmpty;
    }>();
    const mountSpy = vi.fn((doc: Document, banner: HTMLElement) => mountConnectivityBanner(doc, banner));
    const cleanupSpy = vi.fn((doc: Document) => cleanupConnectivityHostIfEmpty(doc));
    vi.doMock('../connectivity-banner-host', () => {
      loads += 1;
      return deferLoad
        ? gate.promise
        : { mountConnectivityBanner: mountSpy, cleanupConnectivityHostIfEmpty: cleanupSpy };
    });

    const { createBackendAvailabilityMonitor: createFreshBackend } = await import('../backend-availability-monitor');
    expect(loads).toBe(0);
    deferLoad = true;
    const schedule = createFakeSchedule();
    const pushListeners = new Set<(reading: { connected: boolean; everConnected: boolean; downReason: string }) => void>();
    const monitor = createFreshBackend({
      document,
      browserEvents: new EventTarget(),
      schedule: schedule.port,
      log: { debug: () => {}, info: () => {}, warn: () => {}, error: () => {} },
      offlineIconHtml: () => '',
      isVisible: () => true,
      isNetworkOnline: () => true,
      probeHealth: async () => ({ ok: false, status: 503 }),
      subscribePushReading: (listener) => {
        pushListeners.add(listener as never);
        return () => pushListeners.delete(listener as never);
      },
      subscribePushReconnect: () => () => {},
      nudgePushConnection: () => {},
      probeStuckStreams: () => {},
      recoverOfflineConversations: () => {},
      revalidateOnResume: () => {},
      notifyRecovery: () => {},
      copy: new Proxy({}, { get: () => () => '' }) as never,
    });

    monitor.start();
    monitor.destroy();
    await flushTask();
    expect(loads).toBe(0);

    monitor.start();
    for (const listener of pushListeners) {
      listener({ connected: false, everConnected: true, downReason: 'dropped' });
    }
    await flushMicrotasks();
    await flushTask();
    expect(loads).toBe(0);
    expect(schedule.fire(4_000)).toBe(true);
    await flushMicrotasks();
    expect(monitor.snapshot().phase).toBe('offline');
    await vi.waitFor(() => expect(loads).toBe(1));
    expect(document.getElementById('backend-offline-banner')).toBeNull();

    // Snooze before import resolves cancels the pending banner mount.
    monitor.snooze();
    gate.resolve({ mountConnectivityBanner: mountSpy, cleanupConnectivityHostIfEmpty: cleanupSpy });
    await flushTask();
    await flushMicrotasks();
    expect(mountSpy).not.toHaveBeenCalled();
    expect(cleanupSpy).not.toHaveBeenCalled();
    expect(document.getElementById('backend-offline-banner')).toBeNull();
    expect(document.getElementById(CONNECTIVITY_HOST_ID)).toBeNull();

    // After snooze expires, the now-cached host mounts the banner and destroy cleans up.
    schedule.advance(60_000);
    expect(schedule.fire(1_000)).toBe(true);
    await vi.waitFor(() => {
      expect(document.getElementById('backend-offline-banner')).not.toBeNull();
    });
    monitor.destroy();
    expect(document.getElementById('backend-offline-banner')).toBeNull();
    expect(document.getElementById(CONNECTIVITY_HOST_ID)).toBeNull();
  });
});
