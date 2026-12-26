/** Pure wire projection, typed errors and native request validation; no network ownership. */
import type { NativeModelSelection, RoutingPolicy } from './types.js';

export interface TofuErrorOptions {
  headers?: Headers | Record<string, string | null | undefined> | null;
  cause?: unknown;
}

/**
 * Parse an HTTP `Retry-After` value (RFC 9110 §10.2.3): either non-negative
 * delta-seconds or an IMF-fixdate / HTTP-date timestamp. Returns positive
 * seconds remaining, or `null` when absent/unparseable/non-positive.
 */
export function parseRetryAfter(
  value: string | number | null | undefined,
  nowMs: number = Date.now(),
): number | null {
  if (value === null || value === undefined) return null;
  if (typeof value === 'number') {
    return Number.isFinite(value) && value > 0 ? value : null;
  }
  const trimmed = String(value).trim();
  if (!trimmed) return null;
  if (/^\d+(?:\.\d+)?$/.test(trimmed)) {
    const seconds = Number(trimmed);
    return Number.isFinite(seconds) && seconds > 0 ? seconds : null;
  }
  const parsedDateMs = Date.parse(trimmed);
  if (Number.isFinite(parsedDateMs)) {
    const deltaSeconds = (parsedDateMs - nowMs) / 1000;
    return deltaSeconds > 0 ? deltaSeconds : null;
  }
  return null;
}

function toHeaders(
  input?: Headers | Record<string, string | null | undefined> | null,
): Headers | null {
  if (!input) return null;
  if (input instanceof Headers) return input;
  const out = new Headers();
  for (const [k, v] of Object.entries(input)) {
    if (v !== null && v !== undefined) out.set(k, String(v));
  }
  return out;
}

function positiveSeconds(value: unknown, scale = 1): number | null {
  if (value === null || value === undefined || value === '') return null;
  const n = typeof value === 'number' ? value : Number(value);
  if (!Number.isFinite(n) || n <= 0) return null;
  return n * scale;
}

export function isRetryableHttpStatus(status: number): boolean {
  return status === 429 || (status >= 500 && status !== 501 && status !== 505);
}

export class TofuError extends Error {
  readonly kind: string;
  readonly code: string;
  readonly title: string;
  readonly detail: string;
  readonly instance: string;
  readonly problemType: string;
  readonly requestId: string;
  readonly retryable: boolean;
  readonly retryAfter: number | null;
  readonly retryAfterSec: number | null;
  readonly headers: Headers | null;

  constructor(
    public status: number,
    public body: unknown,
    headersOrOpts?: Headers | TofuErrorOptions | null,
  ) {
    const opts: TofuErrorOptions = headersOrOpts instanceof Headers
      ? { headers: headersOrOpts }
      : (headersOrOpts ?? {});
    super(
      `Tofu API error ${status}: ${typeof body === 'string' ? body : JSON.stringify(body)}`,
      opts.cause !== undefined ? { cause: opts.cause } : undefined,
    );
    this.name = 'TofuError';
    this.headers = toHeaders(opts.headers);

    const payload = body && typeof body === 'object' && !Array.isArray(body)
      ? body as Record<string, unknown> : {};
    const nested = payload.error && typeof payload.error === 'object' && !Array.isArray(payload.error)
      ? payload.error as Record<string, unknown> : null;

    const nestedKind = nested && typeof nested.kind === 'string' ? nested.kind : '';
    const nestedCode = nested && typeof nested.code === 'string' ? nested.code : '';
    this.kind = String(nestedKind || payload.error_kind || payload.code || '');
    this.code = String(payload.code || nestedCode || this.kind || '');
    this.title = typeof payload.title === 'string' ? payload.title : '';
    this.problemType = typeof payload.type === 'string' ? payload.type : '';
    this.instance = typeof payload.instance === 'string' ? payload.instance : '';

    const detailCandidate = typeof payload.detail === 'string' && payload.detail
      ? payload.detail
      : (nested && typeof nested.detail === 'string' && nested.detail)
        ? nested.detail
        : (nested && typeof nested.message === 'string' && nested.message)
          ? nested.message
          : (typeof payload.error === 'string' ? payload.error : '');
    this.detail = detailCandidate;

    const bodyRequestId = typeof payload.requestId === 'string' && payload.requestId
      ? payload.requestId
      : (typeof payload.request_id === 'string' ? payload.request_id : '');
    this.requestId = bodyRequestId || this.headers?.get('x-request-id') || '';

    this.retryable = nested && typeof nested.retryable === 'boolean'
      ? nested.retryable
      : isRetryableHttpStatus(status);

    const retryAfter = parseRetryAfter(this.headers?.get('retry-after'))
      ?? positiveSeconds(payload.retryAfterSec)
      ?? positiveSeconds(payload.retryAfter)
      ?? positiveSeconds(payload.retry_after)
      ?? positiveSeconds(payload.retryAfterMs, 1 / 1000)
      ?? positiveSeconds(nested?.retryAfterSec)
      ?? positiveSeconds(nested?.retryAfter)
      ?? positiveSeconds(nested?.retry_after)
      ?? positiveSeconds(nested?.retryAfterMs, 1 / 1000);
    this.retryAfter = retryAfter;
    this.retryAfterSec = retryAfter;
  }
}

export function taskTerminal(payload: Record<string, unknown>): boolean {
  const terminal = ['done', 'error', 'aborted'];
  return terminal.includes(String(payload.type || ''))
    || terminal.includes(String(payload.event || ''));
}

export function chatTerminal(payload: Record<string, unknown>): boolean {
  return taskTerminal(payload)
    || payload.event === 'message_stop'
    || payload.type === 'message_stop';
}

export function responsesTerminal(payload: Record<string, unknown>): boolean {
  const terminal = ['response.completed', 'response.incomplete', 'response.failed'];
  return terminal.includes(String(payload.type || ''))
    || terminal.includes(String(payload.event || ''));
}

export function parseSequence(value: unknown): number | undefined {
  const numeric = typeof value === 'number' ? value
    : typeof value === 'string' && /^[+-]?[0-9]+$/.test(value.trim()) ? Number(value) : NaN;
  return Number.isInteger(numeric) ? numeric : undefined;
}

export function unwrapEnvelope(body: unknown): unknown {
  if (body && typeof body === 'object' && !Array.isArray(body)
        && 'data' in body && 'meta' in body && body.meta
        && typeof body.meta === 'object' && !Array.isArray(body.meta)) {
    const data = (body as { data: unknown }).data;
    return data && typeof data === 'object' && !Array.isArray(data)
      ? { ok: true, ...data } : data;
  }
  return body;
}

export function newIdempotencyKey(): string {
  const cryptoValue = globalThis.crypto as Crypto | undefined;
  if (cryptoValue?.randomUUID) return cryptoValue.randomUUID();
  return `tofu-${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`;
}

export function normalizeNativeModelSelection(value: unknown): NativeModelSelection {
  if (!value || typeof value !== 'object' || Array.isArray(value)) {
    throw new TypeError(
      'model must be {creator_id, model_id} or {provider_id, offering_id}');
  }
  const source = value as Record<string, unknown>;
  const keys = Object.keys(source).sort();
  const official = keys.join(',') === 'creator_id,model_id';
  const providerScoped = keys.join(',') === 'offering_id,provider_id';
  if (!official && !providerScoped) {
    throw new TypeError(
      'model must contain exactly creator_id+model_id or provider_id+offering_id');
  }
  const normalized = Object.fromEntries(
    keys.map(key => [key, String(source[key] ?? '').trim()]),
  ) as Record<string, string>;
  if (Object.values(normalized).some(valuePart => !valuePart)) {
    throw new TypeError('model identity fields must be non-empty strings');
  }
  return normalized as NativeModelSelection;
}

export function nativeRequest<T extends {
  model?: NativeModelSelection;
  routing?: RoutingPolicy;
}>(
  request: T,
  options: { modelRequired: boolean },
): T {
  const wire = { ...request } as T & Record<string, unknown>;
  if (Object.prototype.hasOwnProperty.call(wire, 'provider')) {
    throw new TypeError(
      'inline provider blocks were removed; configure model-routing v2');
  }
  if (wire.model === undefined) {
    if (options.modelRequired) throw new TypeError('model is required');
  } else {
    wire.model = normalizeNativeModelSelection(wire.model);
  }
  if (wire.routing !== undefined) {
    if (!wire.routing || typeof wire.routing !== 'object'
        || Array.isArray(wire.routing)) {
      throw new TypeError('routing must be an object');
    }
    wire.routing = { ...(wire.routing as Record<string, unknown>) };
  }
  return wire;
}
