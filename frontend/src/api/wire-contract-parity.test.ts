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
import { isGatewayAuthRejection } from '../core/native-bridge';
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
    expect(authEvents).toHaveLength(0);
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
    const banner = document.getElementById('storage-warning-banner');
    expect(banner).not.toBeNull();
    expect(banner?.textContent).toContain('database_unavailable');

    // Explicit recovery check clears the warning once storage is ready again.
    await monitor.check();
    expect(document.getElementById('storage-warning-banner')).toBeNull();
    monitor.destroy();
  });
});
