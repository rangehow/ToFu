/** Fetch transport owns deadlines, abort forwarding, retries and response cleanup. No domain routes. */
import type { TofuOptions } from './types.js';
import { TofuError, isRetryableHttpStatus, parseRetryAfter, unwrapEnvelope } from './protocol.js';
import { VERSION } from './version.js';

export interface TransportRequestInit extends RequestInit {
  json?: unknown;
  /**
   * When true, `timeoutMs` applies only until response headers arrive (connect/TTFB);
   * once the SSE response opens, the body remains governed by caller `signal` rather
   * than being killed by the initial HTTP request timeout.
   */
  stream?: boolean;
}

export function delay(ms: number, signal?: AbortSignal | null): Promise<void> {
  if (signal?.aborted) return Promise.reject(signal.reason);
  return new Promise((resolve, reject) => {
    const abort = () => { clearTimeout(timer); reject(signal?.reason); };
    const timer = setTimeout(() => {
      signal?.removeEventListener('abort', abort);
      resolve();
    }, ms);
    signal?.addEventListener('abort', abort, { once: true });
  });
}

// Transport lifetime belongs to the response until its body is consumed or
// explicitly discarded. Weak keys cannot retain completed response objects.
const responseLifetimes = new WeakMap<Response, () => void>();
export function releaseResponse(response: Response): void {
  responseLifetimes.get(response)?.();
  responseLifetimes.delete(response);
}
export function discardResponse(response: Response): void {
  // Cancellation may depend on an unresponsive peer; cleanup must not await it.
  void response.body?.cancel().catch(() => {});
  releaseResponse(response);
}

export async function responseBody(response: Response): Promise<unknown> {
  try {
    const text = await response.text();
    if (!text) return null;
    try {
      const body: unknown = JSON.parse(text);
      return response.ok ? unwrapEnvelope(body) : body;
    } catch { return text; }
  } finally {
    releaseResponse(response);
  }
}

class PreFetchClientError extends Error {
  constructor(readonly original: unknown) {
    super('Pre-fetch client error', { cause: original });
    this.name = 'PreFetchClientError';
  }
}

export function isRetryableTransportError(error: unknown): boolean {
  if (!error || typeof error !== 'object') return false;
  if (error instanceof PreFetchClientError) return false;
  if (error instanceof TofuError) return error.retryable;
  const name = (error as { name?: unknown }).name;
  if (
    name === 'TimeoutError'
    || name === 'AbortError'
    || name === 'SyntaxError'
    || name === 'SSEParseError'
    || name === 'SSELimitError'
    || name === 'RangeError'
    || name === 'URIError'
    || name === 'ReferenceError'
  ) {
    return false;
  }
  if (error instanceof TypeError) {
    // Only retry TypeErrors originating from fetch network/transport failures,
    // never client-side programming TypeErrors (bad URL, invalid header, etc.).
    const hasCause = 'cause' in error && (error as { cause?: unknown }).cause !== undefined;
    return hasCause || /fetch|network|socket|connect|reset|econn|etimedout|closed|dropped|eof|dns/i.test(error.message);
  }
  return true;
}

export class FetchTransport {
  readonly baseUrl: string;
  readonly apiKey: string;
  private readonly baseOrigin: string;
  private readonly timeoutMs: number;
  private readonly userAgent: string;
  private readonly _fetch: typeof fetch;

  constructor(opts: TofuOptions) {
    if (!opts.baseUrl) throw new Error('baseUrl required');
    const normalized = opts.baseUrl.replace(/\/+$/, '');
    let parsedBase: URL;
    try {
      parsedBase = new URL(normalized);
    } catch (error) {
      throw new TypeError(`Invalid baseUrl: ${opts.baseUrl}`, { cause: error });
    }
    if (!['http:', 'https:'].includes(parsedBase.protocol)) {
      throw new TypeError(`baseUrl must use http:// or https://: ${opts.baseUrl}`);
    }
    if (opts.timeoutMs !== undefined && (!Number.isFinite(opts.timeoutMs) || opts.timeoutMs <= 0)) {
      throw new RangeError('timeoutMs must be a positive finite number');
    }
    const fetchFn = opts.fetchImpl ?? (typeof globalThis.fetch === 'function' ? globalThis.fetch.bind(globalThis) : null);
    if (!fetchFn) throw new Error('fetch implementation is required');

    this.baseUrl = normalized;
    this.baseOrigin = parsedBase.origin;
    this.apiKey = opts.apiKey ?? '';
    this.timeoutMs = opts.timeoutMs ?? 600_000;
    this.userAgent = opts.userAgent ?? `tofu-sdk-ts/${VERSION}`;
    this._fetch = fetchFn;
  }

  /** @internal — the SDK speaks API v4; legacy `/api/v1/*` paths are
   * rewritten onto `/api/v4/*` for caller compatibility, and the envelope is
   * unwrapped in `responseBody`. */
  _url(path: string): string {
    if (/^https?:\/\//i.test(path)) return path;
    const resolved = path.startsWith('/api/v1/')
      ? `/api/v4/${path.slice('/api/v1/'.length)}`
      : path;
    return this.baseUrl + (resolved.startsWith('/') ? resolved : '/' + resolved);
  }

  /** @internal */
  async _request(
    method: string,
    path: string,
    init: TransportRequestInit = {},
  ): Promise<Response> {
    let targetUrl: string;
    let headers: Headers;
    let body: BodyInit | null | undefined;
    try {
      targetUrl = this._url(path);
      const parsedTarget = new URL(targetUrl);
      const sameOrigin = parsedTarget.origin === this.baseOrigin;

      headers = new Headers(init.headers || {});
      if (sameOrigin) {
        if (this.apiKey && !headers.has('Authorization')) {
          headers.set('Authorization', `Bearer ${this.apiKey}`);
        }
      } else {
        // Never leak the client's Bearer apiKey to a cross-origin target.
        headers.delete('Authorization');
      }
      headers.set('User-Agent', this.userAgent);
      if (!headers.has('Accept')) headers.set('Accept', 'application/json');
      body = init.body;
      if (init.json !== undefined) {
        headers.set('Content-Type', 'application/json');
        body = JSON.stringify(init.json);
      }
    } catch (error) {
      throw new PreFetchClientError(error);
    }

    const ctrl = new AbortController();
    const external = init.signal;
    if (external?.aborted) throw external.reason;
    const forwardAbort = () => ctrl.abort(external?.reason);
    external?.addEventListener('abort', forwardAbort, { once: true });
    let timer: ReturnType<typeof setTimeout> | null = setTimeout(() => {
      timer = null;
      ctrl.abort(new DOMException('Request deadline exceeded', 'TimeoutError'));
    }, this.timeoutMs);
    const clearDeadline = () => {
      if (timer !== null) {
        clearTimeout(timer);
        timer = null;
      }
    };
    const cleanup = () => {
      clearDeadline();
      external?.removeEventListener('abort', forwardAbort);
      ctrl.signal.removeEventListener('abort', cleanup);
    };
    ctrl.signal.addEventListener('abort', cleanup, { once: true });
    try {
      const { json: _json, stream, ...fetchInit } = init;
      const response = await this._fetch(targetUrl, {
        ...fetchInit,
        method,
        headers,
        body,
        signal: ctrl.signal,
      });
      if (stream) {
        // Decouple connect/header timeout from long-lived SSE stream lifetime.
        clearDeadline();
      }
      responseLifetimes.set(response, cleanup);
      return response;
    } catch (error) {
      cleanup();
      throw error;
    }
  }

  /** @internal */
  async _json<T = unknown>(method: string, path: string, init: TransportRequestInit = {}): Promise<T> {
    let resp: Response;
    try {
      resp = await this._request(method, path, init);
    } catch (error) {
      if (error instanceof PreFetchClientError) throw error.original;
      throw error;
    }
    const body = await responseBody(resp);
    if (!resp.ok) throw new TofuError(resp.status, body, resp.headers);
    return body as T;
  }

  /** @internal — callers select safe GETs or idempotent operations (including task abort). */
  async _requestWithRetry(
    method: string,
    path: string,
    init: TransportRequestInit = {},
    maxRetries = 3,
  ): Promise<Response> {
    for (let attempt = 0; ; attempt += 1) {
      try {
        const response = await this._request(method, path, init);
        const transient = isRetryableHttpStatus(response.status);
        if (!transient || attempt >= maxRetries) return response;
        const retryAfterSec = parseRetryAfter(response.headers.get('Retry-After')) ?? 0;
        discardResponse(response);
        await delay(Math.min(Math.max(
          retryAfterSec * 1000, 500 * (2 ** attempt)), 30_000), init.signal);
      } catch (error) {
        if (error instanceof PreFetchClientError) throw error.original;
        if (init.signal?.aborted) throw init.signal.reason;
        if (!isRetryableTransportError(error) || attempt >= maxRetries) throw error;
        await delay(Math.min(500 * (2 ** attempt), 10_000), init.signal);
      }
    }
  }

  /** @internal */
  async _jsonWithRetry<T = unknown>(
    method: string,
    path: string,
    init: TransportRequestInit = {},
    maxRetries = 3,
  ): Promise<T> {
    const response = await this._requestWithRetry(method, path, init, maxRetries);
    const body = await responseBody(response);
    if (!response.ok) throw new TofuError(response.status, body, response.headers);
    return body as T;
  }
}
