export interface ApiErrorOptions {
  status?: number;
  code?: string | number | null;
  body?: unknown;
  url?: string | null;
  requestId?: string | null;
  clientRequestId?: string | null;
  serverRequestId?: string | null;
  envelope?: ErrorEnvelope | null;
  problem?: ApiProblemDetails | null;
}

export class ApiError extends Error {
  status: number;
  code: string | number | null;
  body: unknown;
  url: string | null;
  requestId: string | null;
  clientRequestId: string | null;
  serverRequestId: string | null;
  envelope: ErrorEnvelope | null;
  problem: ApiProblemDetails | null;

  constructor(message: string, options: ApiErrorOptions = {}) {
    super(message);
    this.name = 'ApiError';
    this.status = options.status || 0;
    this.code = options.code ?? null;
    this.body = options.body === undefined ? null : options.body;
    this.url = options.url || null;
    this.requestId = options.requestId || null;
    this.clientRequestId = options.clientRequestId || null;
    this.serverRequestId = options.serverRequestId || null;
    this.envelope = options.envelope || null;
    this.problem = options.problem || null;
  }
}

export interface ErrorEnvelope {
  kind: string;
  message: string;
  severity: 'warning' | 'error' | string;
  retryable: boolean;
  hint: string;
  detail: string;
  model: string;
  context: string;
  source: string;
  raw: unknown;
  statusCode?: number;
  [key: string]: unknown;
}

/** Structured execution context stamped on a terminal failure envelope by
 * the backend (`failureAttribution` extension). Every field is best-effort:
 * present only when the failing seam knew it. */
export interface ErrorFailureAttribution {
  roundNum?: number;
  phase?: string;
  toolName?: string;
  toolCallId?: string;
}

/** Typed read of the additive `failureAttribution` extension. The envelope
 * normalizer passes unknown keys through, so this never re-derives — it only
 * narrows what the backend already stamped. */
export function errorFailureAttribution(
  envelope: ErrorEnvelope | null | undefined,
): ErrorFailureAttribution | null {
  const candidate = envelope?.failureAttribution;
  if (!candidate || typeof candidate !== 'object' || Array.isArray(candidate)) {
    return null;
  }
  const record = candidate as Record<string, unknown>;
  const attribution: ErrorFailureAttribution = {};
  if (Number.isInteger(record.roundNum) && (record.roundNum as number) > 0) {
    attribution.roundNum = record.roundNum as number;
  }
  if (typeof record.phase === 'string' && record.phase) {
    attribution.phase = record.phase;
  }
  if (typeof record.toolName === 'string' && record.toolName) {
    attribution.toolName = record.toolName;
  }
  if (typeof record.toolCallId === 'string' && record.toolCallId) {
    attribution.toolCallId = record.toolCallId;
  }
  return Object.keys(attribution).length ? attribution : null;
}

/** One live task entry in a lifecycle restart refusal receipt. */
export interface ApiProblemRunningTask {
  taskId?: string;
  convId?: string;
  elapsed?: number;
}

/** RFC 7807 plus the extensions required by Tofu's API v4 contract. */
export interface ApiProblemDetails {
  type: string;
  title: string;
  status: number;
  detail: string;
  instance: string;
  code: string;
  requestId: string;
  upgradeUrl?: string;
  /** Lifecycle receipts declared in contracts/api_v4.yaml (update routes). */
  needsForce?: boolean;
  runningTasks?: ApiProblemRunningTask[];
  restartPreflightFailed?: boolean;
  retryAfterSec?: number;
  restartPending?: boolean;
  action_url?: string;
  expected_redirect_uri?: string;
  reason?: string;
}

const API_PROBLEM_REQUIRED_KEYS = [
  'type', 'title', 'status', 'detail', 'instance', 'code', 'requestId',
] as const;
const API_PROBLEM_ALLOWED_KEYS = new Set<string>([
  ...API_PROBLEM_REQUIRED_KEYS,
  'upgradeUrl',
  'needsForce',
  'runningTasks',
  'restartPreflightFailed',
  'retryAfterSec',
  'restartPending', 'action_url', 'expected_redirect_uri', 'reason',
]);

export function normalizeApiProblemDetails(value: unknown): ApiProblemDetails | null {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return null;
  const candidate = value as Record<string, unknown>;
  if (!API_PROBLEM_REQUIRED_KEYS.every((key) => Object.hasOwn(candidate, key))
      || !Object.keys(candidate).every((key) => API_PROBLEM_ALLOWED_KEYS.has(key))) {
    return null;
  }
  if (typeof candidate.type !== 'string' || !candidate.type
      || typeof candidate.title !== 'string' || !candidate.title
      || !Number.isInteger(candidate.status)
      || (candidate.status as number) < 400 || (candidate.status as number) > 599
      || typeof candidate.detail !== 'string' || !candidate.detail
      || typeof candidate.instance !== 'string' || !candidate.instance
      || typeof candidate.code !== 'string'
      || !/^([a-z][a-z0-9_]*|COLAB_API_DISABLED|INVALID_CLIENT_CONFIG|REDIRECT_URI_MISMATCH|ACCESS_DENIED_TEST_USER)$/.test(candidate.code)
      || ['action_url', 'expected_redirect_uri', 'reason'].some(key =>
        Object.hasOwn(candidate, key) && (typeof candidate[key] !== 'string' || !candidate[key]))
      || typeof candidate.requestId !== 'string' || !candidate.requestId
      || (Object.hasOwn(candidate, 'upgradeUrl')
        && (typeof candidate.upgradeUrl !== 'string' || !candidate.upgradeUrl))
      || (Object.hasOwn(candidate, 'needsForce')
        && typeof candidate.needsForce !== 'boolean')
      || (Object.hasOwn(candidate, 'runningTasks')
        && (!Array.isArray(candidate.runningTasks)
          || !(candidate.runningTasks as unknown[]).every(
            (entry) => !!entry && typeof entry === 'object' && !Array.isArray(entry))))
      || (Object.hasOwn(candidate, 'restartPreflightFailed')
        && typeof candidate.restartPreflightFailed !== 'boolean')
      || (Object.hasOwn(candidate, 'retryAfterSec')
        && (!Number.isInteger(candidate.retryAfterSec)
          || (candidate.retryAfterSec as number) < 0))
      || (Object.hasOwn(candidate, 'restartPending')
        && typeof candidate.restartPending !== 'boolean')) {
    return null;
  }
  return candidate as unknown as ApiProblemDetails;
}

export function isErrorEnvelope(value: unknown): value is ErrorEnvelope {
  if (!value || typeof value !== 'object') return false;
  const candidate = value as Record<string, unknown>;
  return typeof candidate.kind === 'string'
    && typeof candidate.message === 'string'
    && typeof candidate.severity === 'string'
    && typeof candidate.retryable === 'boolean'
    && typeof candidate.hint === 'string'
    && typeof candidate.detail === 'string'
    && typeof candidate.model === 'string'
    && typeof candidate.context === 'string'
    && typeof candidate.source === 'string'
    && Object.hasOwn(candidate, 'raw');
}

export function normalizeErrorEnvelope(value: unknown): ErrorEnvelope | null {
  if (value == null || value === '') return null;
  if (isErrorEnvelope(value)) return value;
  if (typeof value === 'object' && !Array.isArray(value)) {
    const candidate = value as Record<string, unknown>;
    const rawMessage = typeof candidate.message === 'string' && candidate.message.trim()
      ? candidate.message
      : (typeof candidate.detail === 'string' && candidate.detail.trim()
        ? candidate.detail
        : (typeof candidate.title === 'string' && candidate.title.trim() ? candidate.title : null));
    if (typeof candidate.kind === 'string' && rawMessage !== null) {
      let serialized = '';
      try { serialized = JSON.stringify(candidate); } catch { /* no-op */ }
      const ext = candidate.extensions && typeof candidate.extensions === 'object' && !Array.isArray(candidate.extensions)
        ? candidate.extensions as Record<string, unknown>
        : null;
      const storageCode = typeof candidate.storageCode === 'string'
        ? candidate.storageCode
        : (typeof ext?.storageCode === 'string' ? ext.storageCode : undefined);
      return {
        ...candidate,
        ...(storageCode ? { storageCode } : {}),
        kind: candidate.kind,
        severity: typeof candidate.severity === 'string'
          ? candidate.severity : 'error',
        retryable: typeof candidate.retryable === 'boolean'
          ? candidate.retryable : false,
        message: rawMessage,
        hint: typeof candidate.hint === 'string' ? candidate.hint : '',
        // A legacy partial envelope has no occurrence detail. Keep its raw
        // serialization for diagnostics, never invent JSON for user text.
        detail: typeof candidate.detail === 'string'
          ? candidate.detail : '',
        model: typeof candidate.model === 'string' ? candidate.model : '',
        context: typeof candidate.context === 'string' ? candidate.context : '',
        source: typeof candidate.source === 'string'
          ? candidate.source : 'frontend-normalizer',
        raw: Object.hasOwn(candidate, 'raw') ? candidate.raw : serialized,
      };
    }
  }
  if (typeof value === 'string') {
    const offline = /server offline/i.test(value);
    return {
      kind: offline ? 'server_offline' : 'generic',
      severity: 'warning',
      retryable: offline,
      message: value,
      hint: '',
      detail: value,
      model: '',
      context: '',
      source: 'frontend-legacy',
      raw: value,
    };
  }
  let detail = '';
  try { detail = JSON.stringify(value); } catch { /* non-serializable input */ }
  return {
    kind: 'generic',
    severity: 'error',
    retryable: false,
    message: 'Unknown error',
    hint: '',
    detail,
    model: '',
    context: '',
    source: 'frontend-unknown',
    raw: '',
  };
}

/**
 * Compact identity for the fields that can change an error's presentation.
 *
 * Retained render gates used to read ``error.length``. That works for legacy
 * strings but produces ``undefined`` for the structured envelopes emitted by
 * the current API, so two visibly different failures could be mistaken for
 * the same render. Keep shape normalization and fingerprint semantics in the
 * same typed owner instead of teaching every renderer both wire formats.
 */
export function errorEnvelopeFingerprint(value: unknown): string {
  const envelope = normalizeErrorEnvelope(value);
  if (!envelope) return '';
  return [
    envelope.kind,
    envelope.severity,
    envelope.retryable ? '1' : '0',
    envelope.message,
    envelope.hint,
    envelope.detail,
    envelope.model,
    envelope.context,
    envelope.source,
    Number.isInteger(envelope.statusCode) ? envelope.statusCode : '',
  ].map((part) => String(part ?? '')).join('\u001f');
}

export interface ApiFailure {
  message: string;
  status: number;
  code: string | number | null;
  requestId: string | null;
  clientRequestId: string | null;
  serverRequestId: string | null;
  envelope: ErrorEnvelope | null;
  problem: ApiProblemDetails | null;
  cause: unknown;
}

export function apiFailure(error: unknown): ApiFailure {
  const candidate = error && typeof error === 'object'
    ? error as Record<string, unknown>
    : {};
  const body = candidate.body && typeof candidate.body === 'object'
    ? candidate.body as Record<string, unknown>
    : null;
  const problemInput = Object.hasOwn(candidate, 'problem')
    ? candidate.problem : body;
  const envelopeInput = Object.hasOwn(candidate, 'envelope')
    ? candidate.envelope : body?.error;
  const problem = normalizeApiProblemDetails(problemInput);
  const envelope = normalizeErrorEnvelope(envelopeInput);
  const candidateCode = candidate.code;
  return {
    message: error instanceof Error ? error.message : String(error || 'Unknown error'),
    status: typeof candidate.status === 'number' ? candidate.status : 0,
    code: typeof candidateCode === 'string' || typeof candidateCode === 'number'
      ? candidateCode : problem?.code ?? envelope?.kind ?? null,
    requestId: typeof candidate.requestId === 'string' ? candidate.requestId : null,
    clientRequestId: typeof candidate.clientRequestId === 'string' ? candidate.clientRequestId : null,
    serverRequestId: typeof candidate.serverRequestId === 'string' ? candidate.serverRequestId : null,
    envelope,
    problem,
    cause: error,
  };
}

/** One readable, copyable diagnosis for any failed API call.
 *
 * `readHttpFailure` already composes problem detail, envelope detail/hint and
 * request IDs onto `Error.message`; normalizing the same fields here covers
 * legacy string errors and raw envelope objects. A wire object is never
 * stringified, so no caller can display `[object Object]`.
 */
export function apiFailureMessage(error: unknown): string {
  const failure = apiFailure(error);
  const lines: string[] = [];
  const add = (value: unknown): void => {
    if (typeof value !== 'string') return;
    const text = value.trim();
    if (!text || text === '[object Object]') return;
    if (lines.some(line => line.includes(text))) return;
    const broader = lines.findIndex(line => text.includes(line));
    if (broader !== -1) { lines[broader] = text; return; }
    lines.push(text);
  };
  if (error instanceof Error) add(error.message);
  add(failure.problem?.detail);
  add(failure.envelope?.detail);
  add(failure.envelope?.message);
  add(failure.envelope?.hint);
  const cause = error && typeof error === 'object'
    ? error as Record<string, unknown> : {};
  const body = cause.body && typeof cause.body === 'object'
    ? cause.body as Record<string, unknown> : null;
  if (typeof body?.error === 'string') add(body.error);
  return lines.join('\n') || 'Unknown error';
}

const STATUS_ERROR_CODES: Readonly<Record<number, string>> = {
  400: 'bad_request', 401: 'unauthorized', 402: 'payment_required', 403: 'forbidden',
  404: 'not_found', 405: 'method_not_allowed', 409: 'conflict', 413: 'payload_too_large',
  422: 'unprocessable_content', 426: 'api_version_upgrade_required', 429: 'rate_limited',
  500: 'internal_error', 502: 'bad_gateway', 503: 'service_unavailable', 504: 'gateway_timeout',
};

function errorObject(value: unknown): Record<string, unknown> | null {
  return value && typeof value === 'object' && !Array.isArray(value)
    ? value as Record<string, unknown> : null;
}

function errorCode(value: unknown): string | number | null {
  if (typeof value === 'number' && Number.isFinite(value)) return value;
  if (typeof value === 'string' && value.trim()) return value.trim();
  return null;
}

export async function readHttpFailure(
  response: Response,
  context: {
    method: string;
    url: string;
    requestId: string;
    onFailure?: (
      status: number,
      envelope: ErrorEnvelope | null,
      problem: ApiProblemDetails | null,
      method: string,
      url: string,
    ) => void;
  },
): Promise<ApiError> {
  const { method, url, requestId } = context;
  let bodyData: unknown = null;
  let bodyParseFailed = false;
  const contentType = response.headers.get('content-type') || '';
  try {
    const mediaType = contentType.split(';', 1)[0].trim().toLowerCase();
    bodyData = mediaType === 'application/json' || mediaType.endsWith('+json')
      ? await response.json() : await response.text();
  } catch (error) {
    bodyParseFailed = true;
    console.warn('[Api] failed to parse error body for %s %s (HTTP %s): %s',
      method, url, response.status, error instanceof Error ? error.message : String(error));
  }
  const body = errorObject(bodyData);
  const declaredProblem = contentType.split(';', 1)[0].trim().toLowerCase() === 'application/problem+json';
  const parsedProblem = normalizeApiProblemDetails(bodyData);
  const problem = declaredProblem && parsedProblem?.status === response.status ? parsedProblem : null;
  const envelope = problem ? null : normalizeErrorEnvelope(body?.error);
  let code: string | number | null = null;
  for (const candidate of [problem?.code, body?.error_code, body?.error_kind, body?.code]) {
    code = errorCode(candidate);
    if (code !== null) break;
  }
  if (code === null && typeof body?.error === 'string'
      && /^[a-z][a-z0-9_]*(?:[.:-][a-z0-9_]+)*$/.test(body.error.trim())) {
    code = body.error.trim();
  }
  code ??= envelope?.kind || STATUS_ERROR_CODES[response.status] || 'http_error';
  if (bodyParseFailed) code = 'invalid_error_body';
  else if (declaredProblem && !problem) code = 'invalid_problem';
  const serverRequestId = response.headers.get('X-Request-ID');
  const responseRequestId = problem?.requestId || (typeof body?.request_id === 'string' ? body.request_id : '')
    || (typeof body?.requestId === 'string' ? body.requestId : '') || serverRequestId || requestId;
  const error = errorObject(body?.error);
  const text = (...values: unknown[]) => values.find(
    (value): value is string => typeof value === 'string' && !!value.trim())?.trim() || '';
  const headline = problem ? (response.status === 500 ? problem.title : problem.detail)
    : text(error?.message, body?.message, envelope?.message,
      typeof body?.error === 'string' ? body.error : null, body?.title);
  const detail = problem ? (response.status === 500 ? problem.detail : '')
    : text(error?.detail, body?.detail);
  const hint = problem ? '' : text(error?.hint, body?.hint);
  const parts: string[] = [];
  const title = response.status === 500 && headline === 'internal_error'
    ? 'Internal server error' : headline;
  if (title) parts.push(title);
  for (const value of [body?.message, detail, hint]) {
    const part = text(value);
    if (part && !parts.some((existing) => existing.includes(part))) parts.push(part);
  }
  if (!parts.length) parts.push(`HTTP ${response.status} on ${method} ${url}`);
  if (response.status === 500 && responseRequestId) parts.push(`Request ID: ${responseRequestId}`);
  const failure = new ApiError(
    bodyParseFailed ? `Could not parse HTTP ${response.status} error response`
      : declaredProblem && !problem ? `Invalid API problem response for HTTP ${response.status}`
        : parts.join('\n'),
    { status: response.status, code, body: bodyData, url, envelope, problem,
      clientRequestId: requestId, serverRequestId, requestId: responseRequestId },
  );
  context.onFailure?.(response.status, envelope, problem, method, url);
  return failure;
}

/* "Try again later" answers. A 500 qualifies only when nothing attributes it
 * to the backend (no response request ID, no structured error body): then a
 * proxy or a replaced worker answered. A backend 500 is a real failure and
 * must reach the user instead of being repeated forever. */
const TRANSIENT_HTTP_STATUSES = new Set([408, 429, 502, 503, 504]);
const TRANSIENT_STORAGE_CODES = new Set(['database_busy', 'database_unavailable', 'database_timeout']);

function failureRecord(value: unknown): Record<string, unknown> {
  return value && typeof value === 'object' ? value as Record<string, unknown> : {};
}

/** A transport or availability failure that an identical repeat can outlive.
 * User cancellation and every definitive rejection are not transient. */
export function isTransientApiFailure(error: unknown): boolean {
  const failure = failureRecord(error);
  const status = Number(failure.status || 0);
  if (status === 0) return failure.code === 'network' || failure.code === 'timeout';
  if (TRANSIENT_HTTP_STATUSES.has(status)) return true;
  const body = failureRecord(failure.body);
  if (status === 500) {
    return !failure.serverRequestId && !failure.envelope && !failure.problem && !body.error;
  }
  return TRANSIENT_STORAGE_CODES.has(String(failureRecord(failure.envelope).storageCode
    ?? failureRecord(body.error).storageCode ?? body.storageCode ?? ''));
}

/** Extract a concise human-readable message from any thrown value. */
export function errorMessage(error: unknown, fallback = 'Request failed'): string {
  if (error instanceof Error && error.message.trim()) return error.message.trim();
  if (typeof error === 'string' && error.trim()) return error.trim();
  if (error && typeof error === 'object') {
    const rec = error as Record<string, unknown>;
    for (const key of ['message', 'detail', 'error', 'title']) {
      const val = rec[key];
      if (typeof val === 'string' && val.trim()) return val.trim();
    }
  }
  return fallback;
}
