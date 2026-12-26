/** Native agent submission and feature convenience routes; reuses task replay and transport policies. */
import type { Tofu } from './client.js';
import type { AgentRunRequest, AgentRunResult, AgentTaskAccepted, RequestSignalOptions } from './types.js';
import { TofuError, nativeRequest, newIdempotencyKey } from './protocol.js';
import { delay } from './transport.js';

const TERMINAL_FAILURE_STATUSES = new Set(['error', 'aborted', 'not_found']);

async function pollUntilTerminal(
  taskLabel: string,
  taskId: string,
  step: () => Promise<Record<string, unknown>>,
  opts: { pollIntervalMs: number; timeoutMs: number; signal?: AbortSignal },
): Promise<Record<string, unknown>> {
  const deadline = Date.now() + opts.timeoutMs;
  for (;;) {
    if (opts.signal?.aborted) throw opts.signal.reason;
    const result = await step();
    const status = String(result.status || '');
    if (status === 'done') return result;
    if (TERMINAL_FAILURE_STATUSES.has(status)) {
      throw new TofuError(422, result.error || `${taskLabel} ${status}`);
    }
    if (Date.now() >= deadline) {
      throw new Error(`${taskLabel} task ${taskId} did not finish`);
    }
    await delay(Math.min(opts.pollIntervalMs, Math.max(0, deadline - Date.now())), opts.signal);
  }
}

export class AgentsAPI {
  constructor(private c: Tofu) {}

  /** Run a blocking Agent request using the selected or server-configured model. */
  run(
    request: AgentRunRequest,
    opts: { idempotencyKey?: string; maxRetries?: number; signal?: AbortSignal } = {},
  ): Promise<AgentRunResult> {
    const key = opts.idempotencyKey || newIdempotencyKey();
    return this.c._jsonWithRetry<AgentRunResult>(
      'POST', '/api/v4/agent/run', {
        json: {
          ...nativeRequest(request, { modelRequired: false }),
          stream: false,
        },
        headers: { 'Idempotency-Key': key },
        signal: opts.signal,
      }, opts.maxRetries ?? 0);
  }

  /** Submit the run and return a task handle immediately (HTTP 202). */
  start(
    request: AgentRunRequest,
    opts: { idempotencyKey?: string; maxRetries?: number; signal?: AbortSignal } = {},
  ): Promise<AgentTaskAccepted> {
    const key = opts.idempotencyKey || newIdempotencyKey();
    return this.c._jsonWithRetry(
      'POST', '/api/v4/agent/run', {
        json: {
          ...nativeRequest(request, { modelRequired: false }),
          async: true,
        },
        headers: {
          'Idempotency-Key': key,
          Prefer: 'respond-async',
        },
        signal: opts.signal,
      }, opts.maxRetries ?? 0);
  }

  /** Start once, then resume the task SSE stream after transport drops. */
  async *stream(
    request: AgentRunRequest,
    opts: {
      idempotencyKey?: string;
      cursor?: number;
      reconnect?: boolean;
      maxReconnects?: number;
      signal?: AbortSignal;
    } = {},
  ): AsyncIterable<Record<string, unknown>> {
    const started = await this.start(request, {
      idempotencyKey: opts.idempotencyKey,
      signal: opts.signal,
    });
    if (!started.task_id) {
      throw new Error(`agent.run did not return task_id: ${JSON.stringify(started)}`);
    }
    yield* this.c.tasks.stream(started.task_id, opts.cursor ?? 0, {
      reconnect: opts.reconnect,
      maxReconnects: opts.maxReconnects,
      signal: opts.signal,
    });
  }

  runStream(
    request: AgentRunRequest,
    opts: {
      idempotencyKey?: string;
      cursor?: number;
      reconnect?: boolean;
      maxReconnects?: number;
      signal?: AbortSignal;
    } = {},
  ): AsyncIterable<Record<string, unknown>> {
    return this.stream(request, opts);
  }

  paperReport(params: Record<string, unknown>, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/api/v4/agents/paper/report', { json: params, signal: opts?.signal });
  }
  paperTranslate(params: Record<string, unknown>, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/api/v4/agents/paper/translate', { json: params, signal: opts?.signal });
  }
  translate(
    params: { text: string; target_lang?: string; source_lang?: string; model?: string },
    opts?: RequestSignalOptions,
  ): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/api/v4/agents/translate', {
      json: { target_lang: 'zh', ...params },
      signal: opts?.signal,
    });
  }
  imageGen(
    params: { prompt: string; model?: string; aspect_ratio?: string; resolution?: string },
    opts?: RequestSignalOptions,
  ): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/api/v4/agents/image-gen', { json: params, signal: opts?.signal });
  }
  memorySearch(
    params: { query: string; top_k?: number },
    opts?: RequestSignalOptions,
  ): Promise<{ results: string; count: number }> {
    return this.c._json('POST', '/api/v4/agents/memory/search', {
      json: { top_k: 30, ...params },
      signal: opts?.signal,
    });
  }
  fetch(
    params: { url: string },
    opts?: RequestSignalOptions,
  ): Promise<{ url: string; text: string; length: number }> {
    return this.c._json('POST', '/api/v4/agents/browser/fetch', { json: params, signal: opts?.signal });
  }
  /** Server-side log noise detection (mirrors the UI's banner heuristic). */
  cleanLog(params: { text: string }, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/api/v4/logs/clean', { json: params, signal: opts?.signal });
  }
  /** Extract file-change summary from a tool-rounds blob (matches UI). */
  extractFileChanges(
    params: { toolRounds: Record<string, unknown>[] },
    opts?: RequestSignalOptions,
  ): Promise<{ files: Record<string, unknown>[] }> {
    return this.c._json('POST', '/api/v4/messages/extract-file-changes', {
      json: params,
      signal: opts?.signal,
    });
  }

  // Feature-shaped poll surfaces — generic event replay is via
  // client.tasks.events(id) / .stream(id). These return the structured
  // shapes the UI consumes ({translated, partial, …} for translate;
  // {events, next_cursor, status, …} for paper).
  pollTranslate(taskId: string, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET',
      `/api/v4/agents/translate/poll/${encodeURIComponent(taskId)}`,
      { signal: opts?.signal });
  }

  pollTranslateBatch(taskIds: string[], opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/api/v4/agents/translate/poll/batch', {
      json: { taskIds },
      signal: opts?.signal,
    });
  }

  pollPaperReport(taskId: string, cursor = 0, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET',
      `/api/v4/agents/paper/report/poll?task_id=${encodeURIComponent(taskId)}&cursor=${cursor}`,
      { signal: opts?.signal });
  }

  pollPaperTranslate(taskId: string, cursor = 0, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET',
      `/api/v4/agents/paper/translate/poll?task_id=${encodeURIComponent(taskId)}&cursor=${cursor}`,
      { signal: opts?.signal });
  }

  // ── Web search ─────────────────────────────────────────────────

  search(
    params: { query: string; max_results?: number; freshness?: string; include_summary?: boolean },
    opts?: RequestSignalOptions,
  ): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/api/v4/agents/search', {
      json: { max_results: 10, ...params },
      signal: opts?.signal,
    });
  }

  searchAsync(
    params: { query: string; max_results?: number; freshness?: string; include_summary?: boolean },
    opts?: RequestSignalOptions,
  ): Promise<{ task_id: string; status: string }> {
    return this.c._json('POST', '/api/v4/agents/search/async', {
      json: { max_results: 10, ...params },
      signal: opts?.signal,
    });
  }

  // ── Feature-shaped polling convenience helpers ─────────────────

  async translateAndWait(params: {
    text: string;
    target_lang?: string;
    source_lang?: string;
    model?: string;
    pollIntervalMs?: number;
    timeoutMs?: number;
    signal?: AbortSignal;
  }): Promise<Record<string, unknown>> {
    const started = await this.translate({
      text: params.text,
      target_lang: params.target_lang || 'zh',
      source_lang: params.source_lang,
      model: params.model,
    }, { signal: params.signal });
    const taskId = String(started.task_id || started.taskId || '');
    if (!taskId) throw new Error('translate did not return a taskId');
    return pollUntilTerminal(
      'translate',
      taskId,
      () => this.pollTranslate(taskId, { signal: params.signal }),
      {
        pollIntervalMs: params.pollIntervalMs ?? 2000,
        timeoutMs: params.timeoutMs ?? 180_000,
        signal: params.signal,
      },
    );
  }

  async paperReportAndWait(params: {
    paper_text?: string;
    lang?: string;
    pollIntervalMs?: number;
    timeoutMs?: number;
    signal?: AbortSignal;
    [k: string]: unknown;
  }): Promise<Record<string, unknown>> {
    const { pollIntervalMs, timeoutMs, signal, ...rest } = params;
    const started = await this.paperReport(rest, { signal });
    const taskId = String(started.task_id || started.taskId || '');
    if (!taskId) throw new Error('paperReport did not return a taskId');
    let cursor = 0;
    const allEvents: unknown[] = [];
    const finalResult = await pollUntilTerminal(
      'paper-report',
      taskId,
      async () => {
        const page = await this.pollPaperReport(taskId, cursor, { signal });
        if (typeof page.next_cursor === 'number' && Number.isFinite(page.next_cursor)) {
          cursor = page.next_cursor;
        }
        if (Array.isArray(page.events)) {
          allEvents.push(...page.events);
        }
        return page;
      },
      {
        pollIntervalMs: pollIntervalMs ?? 2000,
        timeoutMs: timeoutMs ?? 600_000,
        signal,
      },
    );
    return { ...finalResult, events: allEvents };
  }
}
