/** Public client assembly and chat entry points. Transport and resource owners have independent lifecycles. */
import type { TofuOptions, ChatRequest, ChatCompletion, RequestSignalOptions } from './types.js';
import { FetchTransport, responseBody } from './transport.js';
import { TofuError, chatTerminal, nativeRequest } from './protocol.js';
import { parseSSE } from './streaming.js';
import { TasksAPI } from './tasks.js';
import { AgentsAPI } from './agents.js';
import { KeysAPI, WebhooksAPI } from './accounts.js';
import { ProjectDispatchAPI } from './project-dispatch.js';
import {
  ConversationsAPI,
  KnowledgeAPI,
  McpAPI,
  ModelRoutingAPI,
  OfficeAPI,
  ResearchAPI,
  SkillsAPI,
} from './domains.js';

export class Tofu extends FetchTransport {

  readonly tasks: TasksAPI;
  readonly agents: AgentsAPI;
  readonly keys: KeysAPI;
  readonly webhooks: WebhooksAPI;
  readonly projectDispatch: ProjectDispatchAPI;
  readonly conversations: ConversationsAPI;
  readonly knowledge: KnowledgeAPI;
  readonly research: ResearchAPI;
  readonly office: OfficeAPI;
  readonly skills: SkillsAPI;
  readonly mcp: McpAPI;
  readonly modelRouting: ModelRoutingAPI;

  constructor(opts: TofuOptions) {
    super(opts);
    this.tasks = new TasksAPI(this);
    this.agents = new AgentsAPI(this);
    this.keys = new KeysAPI(this);
    this.webhooks = new WebhooksAPI(this);
    this.projectDispatch = new ProjectDispatchAPI(this);
    this.conversations = new ConversationsAPI(this);
    this.knowledge = new KnowledgeAPI(this);
    this.research = new ResearchAPI(this);
    this.office = new OfficeAPI(this);
    this.skills = new SkillsAPI(this);
    this.mcp = new McpAPI(this);
    this.modelRouting = new ModelRoutingAPI(this);
  }


  // ── Capabilities ──────────────────────────────────────────────

  capabilities(opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this._json('GET', '/api/v4/capabilities', { signal: opts?.signal });
  }

  // ── Chat ──────────────────────────────────────────────────────

  chat(req: ChatRequest, opts?: RequestSignalOptions): Promise<ChatCompletion> {
    return this._json<ChatCompletion>(
      'POST', '/api/v4/chat/completions', {
        json: nativeRequest(req, { modelRequired: true }),
        signal: opts?.signal,
      });
  }

  /** Stream chat completion as parsed SSE events. */
  async *stream(
    req: ChatRequest,
    opts?: RequestSignalOptions,
  ): AsyncIterable<Record<string, unknown>> {
    const resp = await this._request('POST', '/api/v4/chat/completions', {
      json: {
        ...nativeRequest(req, { modelRequired: true }),
        stream: true,
      },
      headers: { Accept: 'text/event-stream' },
      signal: opts?.signal,
      stream: true,
    });
    if (!resp.ok) {
      const err = await responseBody(resp);
      throw new TofuError(resp.status, err, resp.headers);
    }
    yield* parseSSE(resp, { signal: opts?.signal, isTerminal: chatTerminal });
  }
}
