/** First-class domain API facades for Conversations & Conv-Supervision,
 * Knowledge Studio, Paper/Research Pipeline, Office Board, Skills, MCP
 * (client management + unified Streamable HTTP `/mcp`), and Model Routing
 * (including OpenAI-compatible `/v1/models` and `/v1/responses`).
 */
import type { Tofu } from './client.js';
import type { RequestSignalOptions } from './types.js';
import { TofuError, responsesTerminal } from './protocol.js';
import { parseSSE } from './streaming.js';
import { discardResponse, responseBody } from './transport.js';
import { VERSION } from './version.js';

const MCP_PROTOCOL_VERSION = '2025-03-26';

export type ConvInterventionAction = 'follow_up' | 'steer' | 'answer' | 'resume' | 'stop' | 'abort';

export interface ConvInterveneRequest {
  action: ConvInterventionAction;
  message?: string;
  instruction?: string;
  response?: string;
  guidance_id?: string;
  reason?: string;
  model?: string;
  caller_conv_id?: string;
  idempotency_key?: string;
}

export interface ConvSnapshotParams {
  project_path?: string;
  states?: string | string[];
  conv_ids?: string | string[];
  prefix?: string;
  active_only?: boolean;
  limit?: number;
  /** @deprecated Use `states` instead. Mapped onto `states` on the wire. */
  status?: string;
  /** @deprecated Use `active_only` instead. Mapped onto `active_only` on the wire. */
  attention_only?: boolean;
}

export interface ConvTailParams {
  turns?: number;
  include_tool_details?: boolean;
  /** @deprecated Use `turns` instead. Mapped onto `turns` on the wire. */
  limit?: number;
}

export interface ConvCreateRequest {
  title?: string;
  project_path?: string;
  model?: string;
  initial_message?: string;
  caller_conv_id?: string;
  idempotency_key?: string;
  /** @deprecated Use `project_path` instead. Mapped onto `project_path` on the wire. */
  workspace_path?: string;
  /** @deprecated Use `initial_message` instead. Mapped onto `initial_message` on the wire. */
  message?: string;
  [key: string]: unknown;
}

export interface ConvWatchCreateRequest {
  subscriber_conv_id: string;
  conv_ids?: string[];
  events?: string[];
  once?: boolean;
}

export interface ConvWatchEventsParams {
  conv_ids?: string | string[];
  events?: string | string[];
  once?: boolean;
}

export interface ResponsesRequest {
  model?: string;
  input: string | Array<Record<string, unknown>>;
  instructions?: string;
  tools?: Array<Record<string, unknown>>;
  tool_choice?: string | Record<string, unknown>;
  parallel_tool_calls?: boolean;
  max_output_tokens?: number;
  temperature?: number;
  top_p?: number;
  reasoning?: Record<string, unknown>;
  text?: Record<string, unknown>;
  metadata?: Record<string, unknown>;
  store?: boolean;
  [key: string]: unknown;
}

function queryString(params?: Record<string, string | number | boolean | undefined>): string {
  if (!params) return '';
  const sp = new URLSearchParams();
  for (const [k, v] of Object.entries(params)) {
    if (v !== undefined && v !== '') sp.set(k, String(v));
  }
  const encoded = sp.toString();
  return encoded ? `?${encoded}` : '';
}

function csvParam(value?: string | string[]): string | undefined {
  if (value === undefined) return undefined;
  if (Array.isArray(value)) {
    const cleaned = value.map(s => String(s).trim()).filter(Boolean);
    return cleaned.length ? cleaned.join(',') : undefined;
  }
  const trimmed = String(value).trim();
  return trimmed || undefined;
}

export class ConversationsAPI {
  constructor(private c: Tofu) {}

  list(
    params?: { limit?: number; cursor?: string; folder_id?: string },
    opts?: RequestSignalOptions,
  ): Promise<Record<string, unknown>> {
    return this.c._json('GET', `/api/v4/conversations${queryString(params)}`, {
      signal: opts?.signal,
    });
  }

  get(convId: string, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET', `/api/v4/conversations/${encodeURIComponent(convId)}`, {
      signal: opts?.signal,
    });
  }

  delete(convId: string, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('DELETE', `/api/v4/conversations/${encodeURIComponent(convId)}`, {
      signal: opts?.signal,
    });
  }

  /** Conv-Supervision Primitive 1: batch live state snapshot across conversations. */
  snapshot(params?: ConvSnapshotParams, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    const wire = params ? {
      project_path: params.project_path,
      states: csvParam(params.states ?? params.status),
      conv_ids: csvParam(params.conv_ids),
      prefix: params.prefix,
      active_only: params.active_only ?? params.attention_only,
      limit: params.limit,
    } : undefined;
    return this.c._json('GET', `/api/v4/conversations/snapshot${queryString(wire)}`, {
      signal: opts?.signal,
    });
  }

  /** Conv-Supervision Primitive 2: bounded tail of turns, tools, and pending guidance. */
  tail(
    convId: string,
    params?: ConvTailParams,
    opts?: RequestSignalOptions,
  ): Promise<Record<string, unknown>> {
    const wire = params ? {
      turns: params.turns ?? params.limit,
      include_tool_details: params.include_tool_details,
    } : undefined;
    return this.c._json('GET', `/api/v4/conversations/${encodeURIComponent(convId)}/tail${queryString(wire)}`, {
      signal: opts?.signal,
    });
  }

  /** Conv-Supervision Primitive 3: create and optionally launch a conversation. */
  create(params: ConvCreateRequest = {}, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    const { workspace_path, message, ...rest } = params;
    const wire: Record<string, unknown> = { ...rest };
    if (wire.project_path === undefined && workspace_path !== undefined) {
      wire.project_path = workspace_path;
    }
    if (wire.initial_message === undefined && message !== undefined) {
      wire.initial_message = message;
    }
    return this.c._json('POST', '/api/v4/conversations', { json: wire, signal: opts?.signal });
  }

  /** Conv-Supervision Primitive 4: follow_up, steer, answer, resume, stop, or abort. */
  intervene(
    convId: string,
    req: ConvInterveneRequest,
    opts?: RequestSignalOptions,
  ): Promise<Record<string, unknown>> {
    return this.c._json('POST', `/api/v4/conversations/${encodeURIComponent(convId)}/intervene`, {
      json: req,
      signal: opts?.signal,
    });
  }

  /** Conv-Supervision Primitive 5a: list active watches. */
  listWatches(
    params?: { subscriber_conv_id?: string },
    opts?: RequestSignalOptions,
  ): Promise<Record<string, unknown>> {
    return this.c._json('GET', `/api/v4/conversations/watches${queryString(params)}`, {
      signal: opts?.signal,
    });
  }

  /** Conv-Supervision Primitive 5b: register a conversation watch. */
  createWatch(
    params: ConvWatchCreateRequest,
    opts?: RequestSignalOptions,
  ): Promise<Record<string, unknown>> {
    const subscriberConvId = typeof params?.subscriber_conv_id === 'string'
      ? params.subscriber_conv_id.trim() : '';
    if (!subscriberConvId) {
      throw new TypeError('subscriber_conv_id is required to create a conversation watch');
    }
    const wire: Record<string, unknown> = { subscriber_conv_id: subscriberConvId };
    if (params.conv_ids !== undefined) wire.conv_ids = params.conv_ids;
    if (params.events !== undefined) wire.events = params.events;
    if (params.once !== undefined) wire.once = params.once;
    return this.c._json('POST', '/api/v4/conversations/watches', {
      json: wire,
      signal: opts?.signal,
    });
  }

  /** Conv-Supervision Primitive 5c: delete a conversation watch. */
  deleteWatch(watchId: string, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('DELETE', `/api/v4/conversations/watches/${encodeURIComponent(watchId)}`, {
      signal: opts?.signal,
    });
  }

  /** Conv-Supervision Primitive 5d: real-time SSE transition stream (long-lived). */
  async *watchEvents(
    params?: ConvWatchEventsParams,
    opts?: RequestSignalOptions,
  ): AsyncIterable<Record<string, unknown>> {
    const wire = params ? {
      conv_ids: csvParam(params.conv_ids),
      events: csvParam(params.events),
      once: params.once,
    } : undefined;
    const resp = await this.c._request('GET', `/api/v4/conversations/watch-events${queryString(wire)}`, {
      headers: { Accept: 'text/event-stream' },
      signal: opts?.signal,
      stream: true,
    });
    if (!resp.ok) {
      throw new TofuError(resp.status, await responseBody(resp), resp.headers);
    }
    // Never auto-stop watchEvents on taskTerminal: supervised conversations emit
    // terminal lifecycle transitions while the watch stream stays open.
    yield* parseSSE(resp, { signal: opts?.signal, isTerminal: null });
  }
}

export class KnowledgeAPI {
  constructor(private c: Tofu) {}

  status(opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/knowledge', { signal: opts?.signal });
  }

  search(
    query: string,
    opts?: { limit?: number; signal?: AbortSignal },
  ): Promise<Record<string, unknown>> {
    const { signal, ...rest } = opts || {};
    return this.c._json('POST', '/api/v4/knowledge/search', {
      json: { query, ...rest },
      signal,
    });
  }

  activity(opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/knowledge/activity', { signal: opts?.signal });
  }

  getDocumentContent(documentId: string, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET', `/api/v4/knowledge/documents/${encodeURIComponent(documentId)}/content`, {
      signal: opts?.signal,
    });
  }

  deleteDocument(documentId: string, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('DELETE', `/api/v4/knowledge/documents/${encodeURIComponent(documentId)}`, {
      signal: opts?.signal,
    });
  }

  reindexDocument(documentId: string, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('POST', `/api/v4/knowledge/documents/${encodeURIComponent(documentId)}/reindex`, {
      json: {},
      signal: opts?.signal,
    });
  }

  updateSettings(settings: Record<string, unknown>, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/api/v4/knowledge/settings', {
      json: settings,
      signal: opts?.signal,
    });
  }
}

export class ResearchAPI {
  constructor(private c: Tofu) {}

  list(opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/research/list', { signal: opts?.signal });
  }

  lookup(
    params?: { workspace_path?: string; conversation_id?: string },
    opts?: RequestSignalOptions,
  ): Promise<Record<string, unknown>> {
    return this.c._json('GET', `/api/v4/research/lookup${queryString(params)}`, {
      signal: opts?.signal,
    });
  }

  workspace(
    params?: { workspace_path?: string },
    opts?: RequestSignalOptions,
  ): Promise<Record<string, unknown>> {
    return this.c._json('GET', `/api/v4/research/workspace${queryString(params)}`, {
      signal: opts?.signal,
    });
  }

  updateWorkspace(body: Record<string, unknown>, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('PUT', '/api/v4/research/workspace', { json: body, signal: opts?.signal });
  }

  capabilities(opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/research/capabilities', { signal: opts?.signal });
  }

  records(opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/research/records', { signal: opts?.signal });
  }

  getRecord(taskId: string, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET', `/api/v4/research/records/${encodeURIComponent(taskId)}`, {
      signal: opts?.signal,
    });
  }

  resumeRecord(
    taskId: string,
    body?: Record<string, unknown>,
    opts?: RequestSignalOptions,
  ): Promise<Record<string, unknown>> {
    return this.c._json('POST', `/api/v4/research/records/${encodeURIComponent(taskId)}/resume`, {
      json: body || {},
      signal: opts?.signal,
    });
  }

  paperLibrary(
    params?: { folder_id?: string },
    opts?: RequestSignalOptions,
  ): Promise<Record<string, unknown>> {
    return this.c._json('GET', `/api/v4/paper/library${queryString(params)}`, {
      signal: opts?.signal,
    });
  }

  searchArxiv(
    query: string,
    opts?: { max_results?: number; signal?: AbortSignal },
  ): Promise<Record<string, unknown>> {
    const { signal, ...rest } = opts || {};
    return this.c._json('POST', '/api/v4/paper/search-arxiv', {
      json: { query, ...rest },
      signal,
    });
  }

  fetchArxiv(arxivId: string, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/api/v4/paper/fetch-arxiv', {
      json: { arxiv_id: arxivId },
      signal: opts?.signal,
    });
  }
}

export class OfficeAPI {
  constructor(private c: Tofu) {}

  board(opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/router/office', { signal: opts?.signal });
  }

  payroll(opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/router/office/payroll', { signal: opts?.signal });
  }

  router(opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/router', { signal: opts?.signal });
  }

  portfolio(opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/router/portfolio', { signal: opts?.signal });
  }

  instructions(opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/router/instructions', { signal: opts?.signal });
  }

  goals(opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/myday/goals', { signal: opts?.signal });
  }

  createGoal(
    goal: { title: string; description?: string; [key: string]: unknown },
    opts?: RequestSignalOptions,
  ): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/api/v4/myday/goals', { json: goal, signal: opts?.signal });
  }
}

export class SkillsAPI {
  constructor(private c: Tofu) {}

  list(params?: { project_path?: string }, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET', `/api/v4/skills${queryString(params)}`, { signal: opts?.signal });
  }

  catalog(opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/skills/catalog', { signal: opts?.signal });
  }

  searchCatalog(query: string, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET', `/api/v4/skills/catalog/search${queryString({ q: query })}`, {
      signal: opts?.signal,
    });
  }

  installFromCatalog(
    params: { id: string; scope?: string; [key: string]: unknown },
    opts?: RequestSignalOptions,
  ): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/api/v4/skills/catalog/install', {
      json: params,
      signal: opts?.signal,
    });
  }

  files(skillId: string, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET', `/api/v4/skills/${encodeURIComponent(skillId)}/files`, {
      signal: opts?.signal,
    });
  }

  getEnv(skillId: string, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET', `/api/v4/skills/${encodeURIComponent(skillId)}/env`, {
      signal: opts?.signal,
    });
  }

  /** Set a single skill env var (`{ name, value }`) or apply each entry of a record. */
  setEnv(
    skillId: string,
    name: string,
    value: string,
    opts?: RequestSignalOptions,
  ): Promise<Record<string, unknown>>;
  setEnv(
    skillId: string,
    env: Record<string, string>,
    opts?: RequestSignalOptions,
  ): Promise<Record<string, unknown>>;
  async setEnv(
    skillId: string,
    nameOrEnv: string | Record<string, string>,
    valueOrOpts?: string | RequestSignalOptions,
    maybeOpts?: RequestSignalOptions,
  ): Promise<Record<string, unknown>> {
    const path = `/api/v4/skills/${encodeURIComponent(skillId)}/env`;
    if (typeof nameOrEnv === 'string') {
      return this.c._json('PUT', path, {
        json: { name: nameOrEnv, value: String(valueOrOpts ?? '') },
        signal: maybeOpts?.signal,
      });
    }
    const entries = Object.entries(nameOrEnv || {});
    if (entries.length === 0) {
      throw new TypeError('setEnv requires at least one environment variable entry');
    }
    const signal = (valueOrOpts && typeof valueOrOpts === 'object') ? valueOrOpts.signal : undefined;
    let last: Record<string, unknown> = { ok: true };
    const updated: string[] = [];
    for (const [name, value] of entries) {
      last = await this.c._json('PUT', path, {
        json: { name, value },
        signal,
      });
      updated.push(name);
    }
    return entries.length === 1 ? last : { ...last, updated };
  }

  deleteEnv(skillId: string, envName: string, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('DELETE', `/api/v4/skills/${encodeURIComponent(skillId)}/env/${encodeURIComponent(envName)}`, {
      signal: opts?.signal,
    });
  }

  toggle(skillId: string, enabled?: boolean, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('POST', `/api/v4/skills/${encodeURIComponent(skillId)}/toggle`, {
      json: enabled === undefined ? {} : { enabled },
      signal: opts?.signal,
    });
  }

  setScope(skillId: string, scope: string, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('POST', `/api/v4/skills/${encodeURIComponent(skillId)}/scope`, {
      json: { scope },
      signal: opts?.signal,
    });
  }

  uninstall(skillId: string, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('DELETE', `/api/v4/skills/${encodeURIComponent(skillId)}`, {
      signal: opts?.signal,
    });
  }
}

async function mcpRpcRequest(
  c: Tofu,
  id: number,
  method: string,
  params: Record<string, unknown> | undefined,
  opts: {
    profile?: string;
    sessionId?: string | null;
    signal?: AbortSignal;
    onSessionId?: (sid: string) => void;
  } = {},
): Promise<Record<string, unknown>> {
  const path = `/mcp${queryString({ profile: opts.profile })}`;
  const headers: Record<string, string> = {
    Accept: 'application/json, text/event-stream',
    'Mcp-Protocol-Version': MCP_PROTOCOL_VERSION,
  };
  if (opts.sessionId) headers['Mcp-Session-Id'] = opts.sessionId;
  const resp = await c._request('POST', path, {
    json: { jsonrpc: '2.0', id, method, params: params ?? {} },
    headers,
    signal: opts.signal,
  });
  const returnedSid = resp.headers.get('mcp-session-id');
  if (returnedSid) opts.onSessionId?.(returnedSid);

  if (!resp.ok) {
    const errBody = await responseBody(resp);
    throw new TofuError(resp.status, errBody, resp.headers);
  }
  if (resp.status === 202 || resp.status === 204) {
    discardResponse(resp);
    return {};
  }

  const contentType = (resp.headers.get('content-type') || '').toLowerCase();
  let payload: Record<string, unknown> | null = null;
  if (contentType.includes('text/event-stream')) {
    for await (const event of parseSSE(resp, { signal: opts.signal, isTerminal: null })) {
      payload = event;
      if (event.id === id || event.result !== undefined || event.error !== undefined) {
        break;
      }
    }
  } else {
    const raw = await responseBody(resp);
    if (raw && typeof raw === 'object' && !Array.isArray(raw)) {
      payload = raw as Record<string, unknown>;
    }
  }

  if (!payload) return {};
  if (payload.error && typeof payload.error === 'object') {
    throw new TofuError(400, payload, resp.headers);
  }
  return (payload.result ?? payload) as Record<string, unknown>;
}

/** Isolated Streamable HTTP MCP session handle with its own session ID. */
export class McpSession {
  readonly profile?: string;
  private _sessionId: string | null;
  private _nextRpcId = 1;

  constructor(
    private c: Tofu,
    opts?: { profile?: string; sessionId?: string | null },
  ) {
    this.profile = opts?.profile;
    this._sessionId = opts?.sessionId ?? null;
  }

  get sessionId(): string | null {
    return this._sessionId;
  }

  rpc(
    method: string,
    params?: Record<string, unknown>,
    opts?: RequestSignalOptions,
  ): Promise<Record<string, unknown>> {
    const id = this._nextRpcId++;
    return mcpRpcRequest(this.c, id, method, params, {
      profile: this.profile,
      sessionId: this._sessionId,
      signal: opts?.signal,
      onSessionId: (sid) => { this._sessionId = sid; },
    });
  }

  initialize(
    opts?: { clientName?: string; clientVersion?: string; signal?: AbortSignal },
  ): Promise<Record<string, unknown>> {
    return this.rpc(
      'initialize',
      {
        protocolVersion: MCP_PROTOCOL_VERSION,
        capabilities: {},
        clientInfo: {
          name: opts?.clientName ?? 'tofu-sdk-ts',
          version: opts?.clientVersion ?? VERSION,
        },
      },
      { signal: opts?.signal },
    );
  }

  listTools(opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.rpc('tools/list', {}, opts);
  }

  callTool(
    name: string,
    args?: Record<string, unknown>,
    opts?: RequestSignalOptions,
  ): Promise<Record<string, unknown>> {
    return this.rpc('tools/call', { name, arguments: args ?? {} }, opts);
  }

  listResources(opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.rpc('resources/list', {}, opts);
  }

  readResource(uri: string, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.rpc('resources/read', { uri }, opts);
  }

  async close(opts?: RequestSignalOptions): Promise<void> {
    const sid = this._sessionId;
    if (!sid) return;
    const resp = await this.c._request('DELETE', '/mcp', {
      headers: {
        'Mcp-Session-Id': sid,
        'Mcp-Protocol-Version': MCP_PROTOCOL_VERSION,
      },
      signal: opts?.signal,
    });
    if (!resp.ok && resp.status !== 404) {
      throw new TofuError(resp.status, await responseBody(resp), resp.headers);
    }
    discardResponse(resp);
    this._sessionId = null;
  }
}

export class McpAPI {
  private _sessionsByProfile = new Map<string, string>();
  private _defaultSessionId: string | null = null;
  private _nextRpcId = 1;

  constructor(private c: Tofu) {}

  /** Create an isolated, scoped MCP session handle that never shares mutable session state. */
  connectSession(opts?: { profile?: string; sessionId?: string }): McpSession {
    return new McpSession(this.c, opts);
  }

  // Outbound MCP client management (/api/v4/mcp/*)
  listServers(opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/mcp/servers', { signal: opts?.signal });
  }

  addServer(server: Record<string, unknown>, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/api/v4/mcp/servers', { json: server, signal: opts?.signal });
  }

  removeServer(name: string, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('DELETE', `/api/v4/mcp/servers/${encodeURIComponent(name)}`, {
      signal: opts?.signal,
    });
  }

  connect(names?: string[], opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/api/v4/mcp/connect', {
      json: names ? { names } : {},
      signal: opts?.signal,
    });
  }

  disconnect(names?: string[], opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/api/v4/mcp/disconnect', {
      json: names ? { names } : {},
      signal: opts?.signal,
    });
  }

  listTools(opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/mcp/tools', { signal: opts?.signal });
  }

  catalog(opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/mcp/catalog', { signal: opts?.signal });
  }

  // Unified ToFu Streamable HTTP MCP Server (/mcp)
  async rpc(
    method: string,
    params?: Record<string, unknown>,
    opts?: { profile?: string; sessionId?: string; signal?: AbortSignal },
  ): Promise<Record<string, unknown>> {
    const id = this._nextRpcId++;
    const profileKey = opts?.profile ?? '';
    const sid = opts?.sessionId
      ?? (opts?.profile !== undefined
        ? this._sessionsByProfile.get(profileKey)
        : (this._sessionsByProfile.get('') ?? this._defaultSessionId))
      ?? null;
    return mcpRpcRequest(this.c, id, method, params, {
      profile: opts?.profile,
      sessionId: sid,
      signal: opts?.signal,
      onSessionId: (returnedSid) => {
        if (!opts?.sessionId) {
          this._sessionsByProfile.set(profileKey, returnedSid);
          if (opts?.profile === undefined || this._defaultSessionId === null) {
            this._defaultSessionId = returnedSid;
          }
        }
      },
    });
  }

  initialize(
    opts?: { profile?: string; clientName?: string; clientVersion?: string; signal?: AbortSignal },
  ): Promise<Record<string, unknown>> {
    return this.rpc(
      'initialize',
      {
        protocolVersion: MCP_PROTOCOL_VERSION,
        capabilities: {},
        clientInfo: {
          name: opts?.clientName ?? 'tofu-sdk-ts',
          version: opts?.clientVersion ?? VERSION,
        },
      },
      { profile: opts?.profile, signal: opts?.signal },
    );
  }

  listRemoteTools(opts?: { profile?: string; sessionId?: string; signal?: AbortSignal }): Promise<Record<string, unknown>> {
    return this.rpc('tools/list', {}, opts);
  }

  callRemoteTool(
    name: string,
    args?: Record<string, unknown>,
    opts?: { profile?: string; sessionId?: string; signal?: AbortSignal },
  ): Promise<Record<string, unknown>> {
    return this.rpc('tools/call', { name, arguments: args ?? {} }, opts);
  }

  listRemoteResources(opts?: { profile?: string; sessionId?: string; signal?: AbortSignal }): Promise<Record<string, unknown>> {
    return this.rpc('resources/list', {}, opts);
  }

  readRemoteResource(
    uri: string,
    opts?: { profile?: string; sessionId?: string; signal?: AbortSignal },
  ): Promise<Record<string, unknown>> {
    return this.rpc('resources/read', { uri }, opts);
  }

  async closeSession(
    sessionIdOrOpts?: string | { profile?: string; sessionId?: string; signal?: AbortSignal },
  ): Promise<void> {
    const opts = typeof sessionIdOrOpts === 'string'
      ? { sessionId: sessionIdOrOpts }
      : (sessionIdOrOpts ?? {});
    const profileKey = opts.profile ?? '';
    const sid = opts.sessionId
      ?? (opts.profile !== undefined
        ? this._sessionsByProfile.get(profileKey)
        : (this._sessionsByProfile.get('') ?? this._defaultSessionId));
    if (!sid) return;
    const resp = await this.c._request('DELETE', '/mcp', {
      headers: {
        'Mcp-Session-Id': sid,
        'Mcp-Protocol-Version': MCP_PROTOCOL_VERSION,
      },
      signal: opts.signal,
    });
    if (!resp.ok && resp.status !== 404) {
      throw new TofuError(resp.status, await responseBody(resp), resp.headers);
    }
    discardResponse(resp);
    for (const [k, v] of this._sessionsByProfile.entries()) {
      if (v === sid) this._sessionsByProfile.delete(k);
    }
    if (this._defaultSessionId === sid) {
      this._defaultSessionId = this._sessionsByProfile.values().next().value ?? null;
    }
  }
}

export class ModelRoutingAPI {
  constructor(private c: Tofu) {}

  get(opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/model-routing', { signal: opts?.signal });
  }

  update(document: Record<string, unknown>, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('PUT', '/api/v4/model-routing', { json: document, signal: opts?.signal });
  }

  /** Read official model catalog sync status (`GET /api/v4/model-routing/catalog/status`). */
  catalogStatus(opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/model-routing/catalog/status', { signal: opts?.signal });
  }

  /** Trigger official model catalog sync (`POST /api/v4/model-routing/catalog/sync`). */
  catalogSync(body?: Record<string, unknown>, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/api/v4/model-routing/catalog/sync', {
      json: body ?? {},
      signal: opts?.signal,
    });
  }

  /** @deprecated Use `catalogStatus()` instead. Calls `GET /api/v4/model-routing/catalog/status`. */
  catalog(opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.catalogStatus(opts);
  }

  /** OpenAI-compatible model inventory (`GET /v1/models`). */
  models(opts?: RequestSignalOptions): Promise<{ object: 'list'; data: Array<Record<string, unknown>> }> {
    return this.c._json('GET', '/v1/models', { signal: opts?.signal });
  }

  /** OpenAI-compatible Responses API (`POST /v1/responses`). */
  responses(req: ResponsesRequest, opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/v1/responses', {
      json: { ...req, stream: false },
      signal: opts?.signal,
    });
  }

  /** Streaming OpenAI-compatible Responses API (`POST /v1/responses`, SSE). */
  async *responsesStream(
    req: ResponsesRequest,
    opts?: RequestSignalOptions,
  ): AsyncIterable<Record<string, unknown>> {
    const resp = await this.c._request('POST', '/v1/responses', {
      json: { ...req, stream: true },
      headers: { Accept: 'text/event-stream' },
      signal: opts?.signal,
      stream: true,
    });
    if (!resp.ok) {
      throw new TofuError(resp.status, await responseBody(resp), resp.headers);
    }
    yield* parseSSE(resp, { signal: opts?.signal, isTerminal: responsesTerminal });
  }
}
