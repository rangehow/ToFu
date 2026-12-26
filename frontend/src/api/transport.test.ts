// @vitest-environment jsdom
/**
 * Backend-availability gate: once the availability monitor has confirmed the
 * backend is offline, transport fails fast locally instead of firing fetch
 * attempts that each surface as a browser ERR_CONNECTION_REFUSED line.
 * The health probe stays exempt so recovery can always be detected, and a
 * throwing predicate fails open to the plain fetch path.
 */
import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  ApiError,
  observeAuthExpired,
  observeBackendUnavailable,
  request,
} from './transport';

function stubFetchOk(payload: unknown = { ok: true }) {
  const fetchMock = vi.fn(async () => new Response(
    JSON.stringify(payload),
    { status: 200, headers: { 'content-type': 'application/json' } },
  ));
  vi.stubGlobal('fetch', fetchMock);
  return fetchMock;
}

describe('backend-unavailable transport gate', () => {
  afterEach(() => {
    observeBackendUnavailable(null);
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it('fails fast without calling fetch while the backend is confirmed offline', async () => {
    observeBackendUnavailable(() => true);
    const fetchMock = stubFetchOk();

    await expect(request('/api/v4/conversations')).rejects.toMatchObject({
      status: 0,
      code: 'network',
      message: 'backend unavailable',
      body: { backendUnavailable: true },
    });
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it('resolves null silently for onError:null callers without touching the network', async () => {
    observeBackendUnavailable(() => true);
    const fetchMock = stubFetchOk();
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined);

    await expect(
      request('/api/v4/features', { onError: 'null' }),
    ).resolves.toBeNull();
    expect(fetchMock).not.toHaveBeenCalled();
    expect(warn).not.toHaveBeenCalled();
  });

  it('keeps the health probe exempt so recovery stays detectable', async () => {
    observeBackendUnavailable(() => true);
    const fetchMock = stubFetchOk({ ok: true });

    await expect(request('/api/health')).resolves.toEqual({ ok: true });
    expect(fetchMock).toHaveBeenCalledOnce();
  });

  it('fails open to fetch when the predicate throws', async () => {
    observeBackendUnavailable(() => { throw new Error('predicate broken'); });
    const fetchMock = stubFetchOk({ ok: true });

    await expect(request('/api/v4/features')).resolves.toEqual({ ok: true });
    expect(fetchMock).toHaveBeenCalledOnce();
  });

  it('passes through normally when the backend is available', async () => {
    observeBackendUnavailable(() => false);
    const fetchMock = stubFetchOk({ ok: true });

    await expect(request('/api/v4/features')).resolves.toEqual({ ok: true });
    expect(fetchMock).toHaveBeenCalledOnce();
  });

  it('honours an already-aborted caller signal over the gate', async () => {
    observeBackendUnavailable(() => true);
    const fetchMock = stubFetchOk();
    const controller = new AbortController();
    controller.abort();

    await expect(request('/api/v4/features', {
      signal: controller.signal,
    })).rejects.toMatchObject({ name: 'AbortError' });
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it('gated failures stay transient network failures for retry classification', async () => {
    observeBackendUnavailable(() => true);
    stubFetchOk();

    const failure = await request('/api/v4/features').catch((error: unknown) => error);
    expect(failure).toBeInstanceOf(ApiError);
    expect((failure as ApiError).code).toBe('network');
  });

  it('coalesces concurrent signal-bearing GETs without aborting remaining waiters', async () => {
    let resolveFetch!: (response: Response) => void;
    const fetchMock = vi.fn(() => new Promise<Response>((resolve) => {
      resolveFetch = resolve;
    }));
    vi.stubGlobal('fetch', fetchMock);

    const a = new AbortController();
    const b = new AbortController();
    const reqA = request('/api/v4/router', { coalesce: true, signal: a.signal });
    const reqB = request('/api/v4/router', { coalesce: true, signal: b.signal });

    expect(fetchMock).toHaveBeenCalledTimes(1);
    a.abort(new DOMException('caller a left', 'AbortError'));
    await expect(reqA).rejects.toMatchObject({ name: 'AbortError' });

    resolveFetch(new Response(JSON.stringify({ ok: true, availability: 'available' }), {
      status: 200,
      headers: { 'content-type': 'application/json' },
    }));
    await expect(reqB).resolves.toEqual({ ok: true, availability: 'available' });
  });
});

describe('Colab problem recovery fields', () => {
  afterEach(() => vi.unstubAllGlobals());
  it('keeps the action URL and provider-specific code in the typed problem', async () => {
    const endpoint = '/api/v4/resources/colab';
    const problem = { type: 'urn:tofu:problem:COLAB_API_DISABLED', title: 'Google Colab',
      status: 409, code: 'COLAB_API_DISABLED', detail: 'Enable Colab', instance: endpoint, requestId: 'test',
      action_url: 'https://console.cloud.google.com/apis/library/colaboratory.googleapis.com?project=demo' };
    vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify(problem),
      { status: 409, headers: { 'content-type': 'application/problem+json' } })));
    await expect(request(endpoint, { onError: 'throw' })).rejects.toMatchObject({ problem });
  });
});

describe('onError:null warning filtering', () => {
  afterEach(() => {
    observeBackendUnavailable(null);
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  function stubAbortableFetch() {
    const fetchMock = vi.fn((_input: RequestInfo | URL, init?: RequestInit) => new Promise<Response>((_resolve, reject) => {
      const rejectAbort = () => reject(
        init?.signal?.reason ?? new DOMException('signal is aborted without reason', 'AbortError'),
      );
      if (init?.signal?.aborted) {
        rejectAbort();
        return;
      }
      init?.signal?.addEventListener('abort', rejectAbort, { once: true });
    }));
    vi.stubGlobal('fetch', fetchMock);
    return fetchMock;
  }

  it('returns null without calling console.warn when the caller aborts userSignal', async () => {
    stubAbortableFetch();
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined);

    const controller = new AbortController();
    const pending = request('/api/v4/paper/project-asset', {
      onError: 'null',
      signal: controller.signal,
    });
    controller.abort();
    await expect(pending).resolves.toBeNull();
    expect(warn).not.toHaveBeenCalled();

    const preAborted = new AbortController();
    preAborted.abort(new DOMException('signal is aborted without reason', 'AbortError'));
    await expect(request('/api/v4/paper/project-asset', {
      onError: 'null',
      signal: preAborted.signal,
    })).resolves.toBeNull();
    expect(warn).not.toHaveBeenCalled();
  });

  it('still calls console.warn for timeout, network, HTTP error, and non-caller AbortError', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined);

    // 1. Timeout (with an active caller signal that did NOT abort)
    vi.useFakeTimers();
    stubAbortableFetch();
    const activeController = new AbortController();
    const timedOut = request('/api/v4/items', {
      onError: 'null',
      timeout: 10,
      signal: activeController.signal,
    });
    await vi.advanceTimersByTimeAsync(10);
    await expect(timedOut).resolves.toBeNull();
    expect(warn).toHaveBeenCalledTimes(1);
    vi.useRealTimers();

    // 2. Caller signal aborted with TimeoutError reason (classified as timeout, not aborted)
    warn.mockClear();
    stubAbortableFetch();
    const timeoutReasonController = new AbortController();
    const timeoutReasonReq = request('/api/v4/items', {
      onError: 'null',
      signal: timeoutReasonController.signal,
    });
    timeoutReasonController.abort(new DOMException('signal timed out', 'TimeoutError'));
    await expect(timeoutReasonReq).resolves.toBeNull();
    expect(warn).toHaveBeenCalledTimes(1);

    // 3. Network error
    warn.mockClear();
    vi.stubGlobal('fetch', vi.fn(async () => { throw new TypeError('Failed to fetch'); }));
    await expect(request('/api/v4/items', { onError: 'null' })).resolves.toBeNull();
    expect(warn).toHaveBeenCalledTimes(1);

    // 4. HTTP error
    warn.mockClear();
    vi.stubGlobal('fetch', vi.fn(async () => new Response('boom', { status: 500 })));
    await expect(request('/api/v4/items', { onError: 'null' })).resolves.toBeNull();
    expect(warn).toHaveBeenCalledTimes(1);

    // 5. Non-caller AbortError (no signal, and unaborted caller signal)
    warn.mockClear();
    vi.stubGlobal('fetch', vi.fn(async () => {
      throw new DOMException('The operation was aborted', 'AbortError');
    }));
    await expect(request('/api/v4/items', { onError: 'null' })).resolves.toBeNull();
    expect(warn).toHaveBeenCalledTimes(1);

    warn.mockClear();
    const unaborted = new AbortController();
    await expect(request('/api/v4/items', {
      onError: 'null',
      signal: unaborted.signal,
    })).resolves.toBeNull();
    expect(warn).toHaveBeenCalledTimes(1);
  });
});

describe('RFC 7807 401 session-expiry notification', () => {
  afterEach(() => {
    observeAuthExpired(null);
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it('notifies authExpiredObserver on ToFu RFC 7807 HTTP 401 unauthorized problem', async () => {
    const expired = vi.fn();
    observeAuthExpired(expired);
    const problem = {
      type: 'urn:tofu:problem:unauthorized',
      title: 'Unauthorized',
      status: 401,
      code: 'unauthorized',
      detail: 'Session expired',
      instance: '/api/v4/conversations',
      requestId: 'req-401',
    };
    vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify(problem), {
      status: 401,
      headers: { 'content-type': 'application/problem+json' },
    })));
    await expect(request('/api/v4/conversations', { onError: 'throw' })).rejects.toMatchObject({
      status: 401,
      code: 'unauthorized',
    });
    expect(expired).toHaveBeenCalledTimes(1);
    expect(expired).toHaveBeenCalledWith(expect.objectContaining({ status: 401, method: 'GET' }));
  });

  it('does not invoke TofuNative.requestReauth for ToFu RFC 7807 401 problems', async () => {
    const requestReauth = vi.fn();
    const expired = vi.fn();
    (window as Window & { TofuNative?: { requestReauth: (r: string) => void } }).TofuNative = { requestReauth };
    observeAuthExpired(expired);
    const problem = {
      type: 'urn:tofu:problem:session_expired',
      title: 'Unauthorized',
      status: 401,
      code: 'session_expired',
      detail: 'Session expired',
      instance: '/api/v4/conversations',
      requestId: 'req-401b',
    };
    vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify(problem), {
      status: 401,
      headers: { 'content-type': 'application/problem+json' },
    })));
    await expect(request('/api/v4/conversations', { onError: 'throw' })).rejects.toMatchObject({ status: 401 });
    expect(requestReauth).not.toHaveBeenCalled();
    expect(expired).toHaveBeenCalledTimes(1);
    delete (window as Window & { TofuNative?: unknown }).TofuNative;
  });
});
