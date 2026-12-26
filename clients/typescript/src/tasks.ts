/** Task submission, polling, abort and replay cursors. Network lifetime belongs to the transport. */
import type { Tofu } from './client.js';
import type { RequestSignalOptions, TaskState } from './types.js';
import { TofuError, parseSequence, taskTerminal } from './protocol.js';
import { delay, isRetryableTransportError, responseBody } from './transport.js';
import { parseSSE } from './streaming.js';

export class TasksAPI {
  constructor(private c: Tofu) {}

  // Public for introspection — what kinds the SDK knows how to start.
  static readonly KIND_ROUTES: Record<string, string> = {
    'paper-report': '/api/v4/agents/paper/report',
    'paper-translate': '/api/v4/agents/paper/translate',
    'translate': '/api/v4/agents/translate',
    'image-gen': '/api/v4/agents/image-gen',
    'memory-search': '/api/v4/agents/memory/search',
    'search': '/api/v4/agents/search/async',
  };

  start(
    kind: string,
    params: Record<string, unknown> = {},
    opts?: RequestSignalOptions,
  ): Promise<{ task_id?: string; taskId?: string } & Record<string, unknown>> {
    const path = TasksAPI.KIND_ROUTES[kind];
    if (!path) {
      throw new Error(
        `Unknown task kind: ${kind}. Known: ${Object.keys(TasksAPI.KIND_ROUTES).join(', ')}`);
    }
    return this.c._json('POST', path, { json: params, signal: opts?.signal });
  }

  /** Start a task and block until terminal. Returns the final task state. */
  async run(
    kind: string,
    params: Record<string, unknown> = {},
    opts: { pollIntervalMs?: number; timeoutMs?: number; signal?: AbortSignal } = {},
  ): Promise<TaskState> {
    const started = await this.start(kind, params, { signal: opts.signal });
    const taskId = String(started.task_id || started.taskId || '');
    if (!taskId) {
      throw new Error(`Started task did not return a task_id: ${JSON.stringify(started)}`);
    }
    return this.wait(taskId, opts);
  }

  /** Start a task and yield SSE events as they arrive. */
  async *startAndStream(
    kind: string,
    params: Record<string, unknown> = {},
    opts: { reconnect?: boolean; maxReconnects?: number; signal?: AbortSignal } = {},
  ): AsyncIterable<Record<string, unknown>> {
    const started = await this.start(kind, params, { signal: opts.signal });
    const taskId = String(started.task_id || started.taskId || '');
    if (!taskId) {
      throw new Error(`Started task did not return a task_id: ${JSON.stringify(started)}`);
    }
    yield { type: 'started', task_id: taskId, started };
    yield* this.stream(taskId, 0, opts);
  }

  get(taskId: string, opts?: RequestSignalOptions): Promise<TaskState> {
    return this.c._jsonWithRetry('GET',
      `/api/v4/tasks/${encodeURIComponent(taskId)}`, { signal: opts?.signal });
  }

  list(
    opts: { kind?: string; status?: string; limit?: number; signal?: AbortSignal } = {},
  ): Promise<{ tasks: TaskState[]; total: number }> {
    const qs = new URLSearchParams();
    if (opts.kind) qs.set('kind', opts.kind);
    if (opts.status) qs.set('status', opts.status);
    qs.set('limit', String(opts.limit ?? 50));
    return this.c._json('GET', `/api/v4/tasks?${qs}`, { signal: opts.signal });
  }

  events(
    taskId: string,
    cursor = 0,
    opts?: RequestSignalOptions,
  ): Promise<{ events: unknown[]; status: string }> {
    return this.c._jsonWithRetry('GET',
      `/api/v4/tasks/${encodeURIComponent(taskId)}/events?cursor=${cursor}`,
      { signal: opts?.signal });
  }

  async *stream(
    taskId: string,
    cursor = 0,
    opts: { reconnect?: boolean; maxReconnects?: number; signal?: AbortSignal } = {},
  ): AsyncIterable<Record<string, unknown>> {
    let nextCursor = Math.max(0, Math.trunc(cursor));
    let attempts = 0;
    let serverRetryMs: number | null = null;
    let lastError: unknown = undefined;
    const reconnect = opts.reconnect ?? true;
    const maxReconnects = Math.max(0, opts.maxReconnects ?? 3);
    const signal = opts.signal;

    for (;;) {
      if (signal?.aborted) throw signal.reason;
      let retryAfterMs: number | null = null;
      try {
        // Single retry loop: use `_request` directly (never nested `_requestWithRetry`)
        // so failures do not amplify quadratically.
        const response = await this.c._request(
          'GET',
          `/api/v4/tasks/${encodeURIComponent(taskId)}/stream?cursor=${nextCursor}`,
          {
            headers: { Accept: 'text/event-stream' },
            signal,
            stream: true,
          },
        );
        if (!response.ok) {
          const body = await responseBody(response);
          throw new TofuError(response.status, body, response.headers);
        }
        for await (const event of parseSSE(response, {
          signal,
          isTerminal: taskTerminal,
          onRetry: (ms) => { serverRetryMs = ms; },
        })) {
          attempts = 0;
          lastError = undefined;
          const sequence = parseSequence(event.seq);
          if (sequence !== undefined) {
            nextCursor = Math.max(nextCursor, sequence + 1);
          }
          yield event;
          if (taskTerminal(event)) return;
        }
        // Stream reached EOF without emitting a terminal SSE frame.
        const state = await this.get(taskId, { signal });
        if (['done', 'error', 'aborted'].includes(state.status)) {
          yield {
            type: state.status,
            status: state.status,
            task_id: taskId,
            result: state.result,
            finished_at: state.finished_at,
            synthesized: true,
          };
          return;
        }
      } catch (error) {
        if (signal?.aborted) throw signal.reason;
        if (!reconnect || !isRetryableTransportError(error)) {
          throw error;
        }
        lastError = error;
        if (error instanceof TofuError && error.retryAfter !== null) {
          retryAfterMs = error.retryAfter * 1000;
        }
      }
      attempts += 1;
      if (!reconnect || attempts > maxReconnects) {
        throw new TofuError(599, {
          error: { kind: 'stream_disconnected', message: 'task stream reconnect limit exceeded' },
          task_id: taskId,
          cursor: nextCursor,
        }, { cause: lastError });
      }
      const backoffMs = Math.max(
        retryAfterMs ?? 0,
        serverRetryMs ?? 0,
        Math.min(500 * (2 ** (attempts - 1)), 5_000),
      );
      await delay(backoffMs, signal);
    }
  }

  abort(taskId: string, opts?: RequestSignalOptions): Promise<{ taskId: string; status: string }> {
    return this.c._jsonWithRetry('POST',
      `/api/v4/tasks/${encodeURIComponent(taskId)}/abort`, { signal: opts?.signal });
  }

  async wait(
    taskId: string,
    opts: { pollIntervalMs?: number; timeoutMs?: number; signal?: AbortSignal } = {},
  ): Promise<TaskState> {
    const interval = opts.pollIntervalMs ?? 1000;
    const deadline = Date.now() + (opts.timeoutMs ?? 600_000);
    for (;;) {
      if (opts.signal?.aborted) throw opts.signal.reason;
      const t = await this.get(taskId, { signal: opts.signal });
      if (t.status === 'done' || t.status === 'error' || t.status === 'aborted') return t;
      if (Date.now() >= deadline) throw new Error(`task ${taskId} did not finish`);
      await delay(Math.min(interval, Math.max(0, deadline - Date.now())), opts.signal);
    }
  }
}
