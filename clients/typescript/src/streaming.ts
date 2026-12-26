/** SSE object events with bounded UTF-8 framing; owns reader and response release until exit. */
import { SDK_SSE_OVERFLOW_STATUS, SDK_SSE_OVERFLOW_CODE } from './api-v4.generated.js';
import { SSELineFramer, SSELimitError } from './sse-framer.js';
import { TofuError, chatTerminal, parseSequence } from './protocol.js';
import { releaseResponse } from './transport.js';

export class SSEParseError extends SyntaxError {
  readonly raw: string;

  constructor(message: string, opts: { raw: string; cause?: unknown }) {
    super(message, opts.cause !== undefined ? { cause: opts.cause } : undefined);
    this.name = 'SSEParseError';
    this.raw = opts.raw;
  }
}

export interface ParseSSEOptions {
  signal?: AbortSignal | null;
  /**
   * Stream-protocol termination predicate. Pass `null` for open-ended streams
   * such as `conversations.watchEvents` that must not stop on `taskTerminal`.
   * Defaults to `chatTerminal` (task terminal events + Anthropic `message_stop`).
   */
  isTerminal?: ((event: Record<string, unknown>) => boolean) | null;
  /**
   * Whether to dispatch a buffered trailing event frame lacking a final blank
   * line on stream EOF. Defaults to `false` per WHATWG HTML §9.2.6 (and the
   * shared `incomplete-frame` contract fixture).
   */
  flushOnEof?: boolean;
  /**
   * Behavior when a `data:` frame is not valid JSON. Defaults to `'throw'`
   * (`SSEParseError`), surfacing protocol corruption instead of silently dropping frames.
   */
  onMalformedJson?: 'throw' | 'ignore' | ((raw: string, error: unknown) => void);
  /** Invoked when a valid WHATWG `retry:` directive (digits-only ms) arrives. */
  onRetry?: (retryMs: number) => void;
  /** Invoked whenever an `id:` field updates the persistent WHATWG `lastEventId`. */
  onEventId?: (lastEventId: string) => void;
}

export async function* parseSSE(
  response: Response,
  options: ParseSSEOptions = {},
): AsyncIterable<Record<string, unknown>> {
  const signal = options.signal ?? null;
  if (signal?.aborted) {
    releaseResponse(response);
    throw signal.reason;
  }
  if (!response.body) {
    releaseResponse(response);
    throw new Error('streaming requires a Response.body');
  }
  let reader: ReadableStreamDefaultReader<Uint8Array>;
  try {
    reader = response.body.getReader();
  } catch (error) {
    releaseResponse(response);
    throw error;
  }

  const onAbort = () => {
    void reader.cancel(signal?.reason).catch(() => {});
  };
  signal?.addEventListener('abort', onAbort, { once: true });

  const framer = new SSELineFramer();
  const isTerminal = options.isTerminal === undefined ? chatTerminal : options.isTerminal;
  const onMalformedJson = options.onMalformedJson ?? 'throw';
  const flushOnEof = options.flushOnEof === true;

  let eventName = '';
  let lastEventId = '';
  let frameEventId: string | undefined;
  let dataLines: string[] = [];

  const parseField = (line: string): void => {
    if (line.startsWith(':')) return;
    const colon = line.indexOf(':');
    let field: string;
    let value: string;
    if (colon === -1) {
      field = line;
      value = '';
    } else {
      field = line.slice(0, colon);
      value = line.slice(colon + 1);
      // WHATWG SSE §9.2.6: strip at most ONE leading U+0020 space after ':'.
      if (value.startsWith(' ')) value = value.slice(1);
    }
    if (field === 'event') {
      eventName = value;
      return;
    }
    if (field === 'data') {
      dataLines.push(value);
      return;
    }
    if (field === 'id') {
      if (!value.includes('\0')) {
        lastEventId = value;
        frameEventId = value;
        options.onEventId?.(lastEventId);
      }
      return;
    }
    if (field === 'retry') {
      if (/^[0-9]+$/.test(value)) {
        const ms = Number(value);
        if (Number.isSafeInteger(ms)) options.onRetry?.(ms);
      }
    }
  };

  type DispatchResult =
    | { kind: 'empty' }
    | { kind: 'done' }
    | { kind: 'event'; event: Record<string, unknown> };

  const flushFrame = (): DispatchResult => {
    const hasData = dataLines.length > 0;
    const data = dataLines.join('\n');
    const frameName = eventName;
    const frameSeq = frameEventId !== undefined ? parseSequence(frameEventId) : undefined;
    eventName = '';
    frameEventId = undefined;
    dataLines = [];
    if (!hasData || !data) return { kind: 'empty' };
    if (data === '[DONE]') return { kind: 'done' };
    let payload: unknown;
    try {
      payload = JSON.parse(data);
    } catch (error) {
      if (onMalformedJson === 'ignore') return { kind: 'empty' };
      if (typeof onMalformedJson === 'function') {
        onMalformedJson(data, error);
        return { kind: 'empty' };
      }
      throw new SSEParseError('Malformed JSON in SSE data frame', { raw: data, cause: error });
    }
    if (!payload || typeof payload !== 'object' || Array.isArray(payload)) {
      return { kind: 'empty' };
    }
    const event = payload as Record<string, unknown>;
    if (frameName && event.event === undefined) event.event = frameName;
    if (frameSeq !== undefined && event.seq === undefined) event.seq = frameSeq;
    return { kind: 'event', event };
  };

  try {
    while (true) {
      if (signal?.aborted) throw signal.reason;
      const { value, done } = await reader.read();
      if (done) {
        if (signal?.aborted) throw signal.reason;
        for (const line of framer.flush()) {
          if (line !== '') parseField(line);
        }
        if (flushOnEof && dataLines.length > 0) {
          const outcome = flushFrame();
          if (outcome.kind === 'event') {
            yield outcome.event;
          }
        }
        break;
      }
      for (const line of framer.feed(value)) {
        if (line !== '') {
          parseField(line);
          continue;
        }
        const outcome = flushFrame();
        if (outcome.kind === 'empty') continue;
        if (outcome.kind === 'done') return;
        yield outcome.event;
        if (isTerminal && isTerminal(outcome.event)) return;
      }
    }
  } catch (error) {
    if (signal?.aborted) throw signal.reason;
    if (error instanceof SSELimitError) {
      throw new TofuError(SDK_SSE_OVERFLOW_STATUS, { error: {
        kind: SDK_SSE_OVERFLOW_CODE, message: error.message, source: 'sdk',
      } }, response.headers);
    }
    throw error;
  } finally {
    signal?.removeEventListener('abort', onAbort);
    try {
      await reader.cancel();
    } catch {
      // Ignore stream cancellation failures on close/abort.
    }
    try {
      reader.releaseLock();
    } catch {
      // Lock may already be released if reader errored.
    }
    releaseResponse(response);
  }
}
