/** First-class domain API facades for Conversations & Conv-Supervision,
 * Knowledge Studio, Paper/Research Pipeline, Office Board, Skills, MCP
 * (client management + unified Streamable HTTP `/mcp`), and Model Routing
 * (including OpenAI-compatible `/v1/models` and `/v1/responses`).
 */
import type { Tofu } from './client.js';
import { TofuError } from './protocol.js';
import { parseSSE } from './streaming.js';
import { discardResponse, responseBody } from './transport.js';

export type ConvInterventionAction = 'follow_up' | 'steer' | 'answer' | 'resume' | 'stop';

export interface ConvInterveneRequest {
  action: ConvInterventionAction;
  message?: string;
  guidance_id?: string;
  reason?: string;
  model?: string;
  idempotency_key?: string;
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

export class ConversationsAPI {
  constructor(private c: Tofu) {}

  list(params?: { limit?: number; cursor?: string; folder_id?: string }): Promise<Record<string, unknown>> {
    return this.c._json('GET', `/api/v4/conversations${queryString(params)}`);
  }

  get(convId: string): Promise<Record<string, unknown>> {
    return this.c._json('GET', `/api/v4/conversations/${encodeURIComponent(convId)}`);
  }

  delete(convId: string): Promise<Record<string, unknown>> {
    return this.c._json('DELETE', `/api/v4/conversations/${encodeURIComponent(convId)}`);
  }

  /** Conv-Supervision Primitive 1: batch live state snapshot across conversations. */
  snapshot(params?: { status?: string; limit?: number; attention_only?: boolean }): Promise<Record<string, unknown>> {
    return this.c._json('GET', `/api/v4/conversations/snapshot${queryString(params)}`);
  }

  /** Conv-Supervision Primitive 2: bounded tail of turns, tools, and pending guidance. */
  tail(convId: string, params?: { limit?: number }): Promise<Record<string, unknown>> {
    return this.c._json('GET', `/api/v4/conversations/${encodeURIComponent(convId)}/tail${queryString(params)}`);
  }

  /** Conv-Supervision Primitive 3: create and optionally launch a conversation. */
  create(params: { title?: string; message?: string; model?: string; workspace_path?: string; [key: string]: unknown }): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/api/v4/conversations', { json: params });
  }

  /** Conv-Supervision Primitive 4: follow_up, steer, answer, resume, or stop. */
  intervene(convId: string, req: ConvInterveneRequest): Promise<Record<string, unknown>> {
    return this.c._json('POST', `/api/v4/conversations/${encodeURIComponent(convId)}/intervene`, {
      json: req,
    });
  }

  /** Conv-Supervision Primitive 5a: list active watches. */
  listWatches(): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/conversations/watches');
  }

  /** Conv-Supervision Primitive 5b: register a conversation watch. */
  createWatch(params: { conv_ids?: string[]; events?: string[]; [key: string]: unknown }): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/api/v4/conversations/watches', { json: params });
  }

  /** Conv-Supervision Primitive 5c: delete a conversation watch. */
  deleteWatch(watchId: string): Promise<Record<string, unknown>> {
    return this.c._json('DELETE', `/api/v4/conversations/watches/${encodeURIComponent(watchId)}`);
  }

  /** Conv-Supervision Primitive 5d: real-time SSE transition stream. */
  async *watchEvents(params?: { watch_id?: string }): AsyncIterable<Record<string, unknown>> {
    const resp = await this.c._request('GET', `/api/v4/conversations/watch-events${queryString(params)}`, {
      headers: { Accept: 'text/event-stream' },
    });
    if (!resp.ok) {
      throw new TofuError(resp.status, await responseBody(resp));
    }
    yield* parseSSE(resp);
  }
}

export class KnowledgeAPI {
  constructor(private c: Tofu) {}

  status(): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/knowledge');
  }

  search(query: string, opts?: { limit?: number }): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/api/v4/knowledge/search', {
      json: { query, ...(opts || {}) },
    });
  }

  activity(): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/knowledge/activity');
  }

  getDocumentContent(documentId: string): Promise<Record<string, unknown>> {
    return this.c._json('GET', `/api/v4/knowledge/documents/${encodeURIComponent(documentId)}/content`);
  }

  deleteDocument(documentId: string): Promise<Record<string, unknown>> {
    return this.c._json('DELETE', `/api/v4/knowledge/documents/${encodeURIComponent(documentId)}`);
  }

  reindexDocument(documentId: string): Promise<Record<string, unknown>> {
    return this.c._json('POST', `/api/v4/knowledge/documents/${encodeURIComponent(documentId)}/reindex`, {
      json: {},
    });
  }

  updateSettings(settings: Record<string, unknown>): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/api/v4/knowledge/settings', { json: settings });
  }
}

export class ResearchAPI {
  constructor(private c: Tofu) {}

  list(): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/research/list');
  }

  lookup(params?: { workspace_path?: string; conversation_id?: string }): Promise<Record<string, unknown>> {
    return this.c._json('GET', `/api/v4/research/lookup${queryString(params)}`);
  }

  workspace(params?: { workspace_path?: string }): Promise<Record<string, unknown>> {
    return this.c._json('GET', `/api/v4/research/workspace${queryString(params)}`);
  }

  updateWorkspace(body: Record<string, unknown>): Promise<Record<string, unknown>> {
    return this.c._json('PUT', '/api/v4/research/workspace', { json: body });
  }

  capabilities(): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/research/capabilities');
  }

  records(): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/research/records');
  }

  getRecord(taskId: string): Promise<Record<string, unknown>> {
    return this.c._json('GET', `/api/v4/research/records/${encodeURIComponent(taskId)}`);
  }

  resumeRecord(taskId: string, body?: Record<string, unknown>): Promise<Record<string, unknown>> {
    return this.c._json('POST', `/api/v4/research/records/${encodeURIComponent(taskId)}/resume`, {
      json: body || {},
    });
  }

  paperLibrary(params?: { folder_id?: string }): Promise<Record<string, unknown>> {
    return this.c._json('GET', `/api/v4/paper/library${queryString(params)}`);
  }

  searchArxiv(query: string, opts?: { max_results?: number }): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/api/v4/paper/search-arxiv', {
      json: { query, ...(opts || {}) },
    });
  }

  fetchArxiv(arxivId: string): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/api/v4/paper/fetch-arxiv', {
      json: { arxiv_id: arxivId },
    });
  }
}

export class OfficeAPI {
  constructor(private c: Tofu) {}

  board(): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/router/office');
  }

  payroll(): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/router/office/payroll');
  }

  router(): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/router');
  }

  portfolio(): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/router/portfolio');
  }

  instructions(): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/router/instructions');
  }

  goals(): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/myday/goals');
  }

  createGoal(goal: { title: string; description?: string; [key: string]: unknown }): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/api/v4/myday/goals', { json: goal });
  }
}

export class SkillsAPI {
  constructor(private c: Tofu) {}

  list(params?: { project_path?: string }): Promise<Record<string, unknown>> {
    return this.c._json('GET', `/api/v4/skills${queryString(params)}`);
  }

  catalog(): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/skills/catalog');
  }

  searchCatalog(query: string): Promise<Record<string, unknown>> {
    return this.c._json('GET', `/api/v4/skills/catalog/search${queryString({ q: query })}`);
  }

  installFromCatalog(params: { id: string; scope?: string; [key: string]: unknown }): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/api/v4/skills/catalog/install', { json: params });
  }

  files(skillId: string): Promise<Record<string, unknown>> {
    return this.c._json('GET', `/api/v4/skills/${encodeURIComponent(skillId)}/files`);
  }

  getEnv(skillId: string): Promise<Record<string, unknown>> {
    return this.c._json('GET', `/api/v4/skills/${encodeURIComponent(skillId)}/env`);
  }

  setEnv(skillId: string, env: Record<string, string>): Promise<Record<string, unknown>> {
    return this.c._json('PUT', `/api/v4/skills/${encodeURIComponent(skillId)}/env`, { json: { env } });
  }

  deleteEnv(skillId: string, envName: string): Promise<Record<string, unknown>> {
    return this.c._json('DELETE', `/api/v4/skills/${encodeURIComponent(skillId)}/env/${encodeURIComponent(envName)}`);
  }

  toggle(skillId: string, enabled?: boolean): Promise<Record<string, unknown>> {
    return this.c._json('POST', `/api/v4/skills/${encodeURIComponent(skillId)}/toggle`, {
      json: enabled === undefined ? {} : { enabled },
    });
  }

  setScope(skillId: string, scope: string): Promise<Record<string, unknown>> {
    return this.c._json('POST', `/api/v4/skills/${encodeURIComponent(skillId)}/scope`, { json: { scope } });
  }

  uninstall(skillId: string): Promise<Record<string, unknown>> {
    return this.c._json('DELETE', `/api/v4/skills/${encodeURIComponent(skillId)}`);
  }
}

export class McpAPI {
  private _sessionId: string | null = null;
  private _nextRpcId = 1;

  constructor(private c: Tofu) {}

  // Outbound MCP client management (/api/v4/mcp/*)
  listServers(): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/mcp/servers');
  }

  addServer(server: Record<string, unknown>): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/api/v4/mcp/servers', { json: server });
  }

  removeServer(name: string): Promise<Record<string, unknown>> {
    return this.c._json('DELETE', `/api/v4/mcp/servers/${encodeURIComponent(name)}`);
  }

  connect(names?: string[]): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/api/v4/mcp/connect', { json: names ? { names } : {} });
  }

  disconnect(names?: string[]): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/api/v4/mcp/disconnect', { json: names ? { names } : {} });
  }

  listTools(): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/mcp/tools');
  }

  catalog(): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/mcp/catalog');
  }

  // Unified ToFu Streamable HTTP MCP Server (/mcp)
  async rpc(method: string, params?: Record<string, unknown>, opts?: { profile?: string; sessionId?: string }): Promise<Record<string, unknown>> {
    const id = this._nextRpcId++;
    const path = `/mcp${queryString({ profile: opts?.profile })}`;
    const headers: Record<string, string> = { Accept: 'application/json' };
    const sid = opts?.sessionId ?? this._sessionId;
    if (sid) headers['Mcp-Session-Id'] = sid;
    const resp = await this.c._request('POST', path, {
      json: { jsonrpc: '2.0', id, method, params: params ?? {} },
      headers,
    });
    const returnedSid = resp.headers.get('mcp-session-id');
    if (returnedSid) this._sessionId = returnedSid;
    const payload = (await responseBody(resp)) as Record<string, unknown>;
    if (!resp.ok) {
      throw new TofuError(resp.status, payload);
    }
    if (payload.error && typeof payload.error === 'object') {
      throw new TofuError(400, payload);
    }
    return (payload.result ?? payload) as Record<string, unknown>;
  }

  initialize(opts?: { profile?: string; clientName?: string; clientVersion?: string }): Promise<Record<string, unknown>> {
    return this.rpc(
      'initialize',
      {
        protocolVersion: '2025-03-26',
        capabilities: {},
        clientInfo: { name: opts?.clientName ?? 'tofu-sdk-ts', version: opts?.clientVersion ?? '1.0.0' },
      },
      { profile: opts?.profile },
    );
  }

  listRemoteTools(opts?: { profile?: string }): Promise<Record<string, unknown>> {
    return this.rpc('tools/list', {}, opts);
  }

  callRemoteTool(name: string, args?: Record<string, unknown>, opts?: { profile?: string }): Promise<Record<string, unknown>> {
    return this.rpc('tools/call', { name, arguments: args ?? {} }, opts);
  }

  listRemoteResources(opts?: { profile?: string }): Promise<Record<string, unknown>> {
    return this.rpc('resources/list', {}, opts);
  }

  readRemoteResource(uri: string, opts?: { profile?: string }): Promise<Record<string, unknown>> {
    return this.rpc('resources/read', { uri }, opts);
  }

  async closeSession(sessionId?: string): Promise<void> {
    const sid = sessionId ?? this._sessionId;
    if (!sid) return;
    const resp = await this.c._request('DELETE', '/mcp', {
      headers: { 'Mcp-Session-Id': sid },
    });
    if (!resp.ok && resp.status !== 404) {
      throw new TofuError(resp.status, await responseBody(resp));
    }
    discardResponse(resp);
    if (sid === this._sessionId) this._sessionId = null;
  }
}

export class ModelRoutingAPI {
  constructor(private c: Tofu) {}

  get(): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/model-routing');
  }

  update(document: Record<string, unknown>): Promise<Record<string, unknown>> {
    return this.c._json('PUT', '/api/v4/model-routing', { json: document });
  }

  catalog(): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/model-routing/catalog');
  }

  /** OpenAI-compatible model inventory (`GET /v1/models`). */
  models(): Promise<{ object: 'list'; data: Array<Record<string, unknown>> }> {
    return this.c._json('GET', '/v1/models');
  }

  /** OpenAI-compatible Responses API (`POST /v1/responses`). */
  responses(req: ResponsesRequest): Promise<Record<string, unknown>> {
    return this.c._json('POST', '/v1/responses', { json: { ...req, stream: false } });
  }

  /** Streaming OpenAI-compatible Responses API (`POST /v1/responses`, SSE). */
  async *responsesStream(req: ResponsesRequest): AsyncIterable<Record<string, unknown>> {
    const resp = await this.c._request('POST', '/v1/responses', {
      json: { ...req, stream: true },
      headers: { Accept: 'text/event-stream' },
    });
    if (!resp.ok) {
      throw new TofuError(resp.status, await responseBody(resp));
    }
    yield* parseSSE(resp);
  }
}
