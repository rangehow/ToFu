import assert from 'node:assert/strict';

import { readFileSync } from 'node:fs';

import {
  McpSession,
  parseRetryAfter,
  parseSSE,
  requireDesktopApiCompatibility,
  SSELineFramer,
  SSEParseError,
  Tofu,
  TofuError,
  VERSION,
} from './dist/index.js';


const packageMetadata = JSON.parse(readFileSync(new URL('./package.json', import.meta.url), 'utf8'));
const packageLock = JSON.parse(readFileSync(new URL('./package-lock.json', import.meta.url), 'utf8'));
assert.equal(VERSION, packageMetadata.version);
assert.equal(packageLock.version, packageMetadata.version);
assert.equal(packageLock.packages[''].version, packageMetadata.version);

const apiMeta = {
  data: {
    apiMajor: 4,
    schemaVersion: 28,
    serverBuild: '0.17.0',
    minDesktopBuild: '0.16.0',
    minAndroidBuild: 17,
  },
  meta: { requestId: 'typescript-live-minimum', serverTimeMs: 1 },
};
assert.equal(requireDesktopApiCompatibility(apiMeta, '0.17.0'), apiMeta);
assert.throws(
  () => requireDesktopApiCompatibility({
    ...apiMeta,
    data: { ...apiMeta.data, minDesktopBuild: '99.0.0' },
  }, '0.17.0'),
  /below server minimum/,
);
assert.throws(
  () => requireDesktopApiCompatibility({
    ...apiMeta,
    data: { ...apiMeta.data, minDesktopBuild: 'latest' },
  }, '0.17.0'),
  /dotted numeric/,
);

function success(body, status = 200) {
  const { ok, ...data } = body;
  return new Response(JSON.stringify({ data, meta: { requestId: 'sdk-test', serverTimeMs: 1 } }),
    { status, headers: { 'Content-Type': 'application/json' } });
}

let lastChosenOption = null;
const requests = [];
const fetchImpl = async (url, init = {}) => {
  const parsedUrl = new URL(String(url));
  const path = parsedUrl.pathname;
  const search = parsedUrl.search;
  const body = init.body ? JSON.parse(String(init.body)) : null;
  const headers = new Headers(init.headers || {});
  requests.push({ path, search, body, headers });

  assert.equal(headers.get('Authorization'), 'Bearer sidecar-token');
  if (path === '/api/v4/agent/run' && body.async === true) {
    return success({
      task_id: 'task-stream',
      status: 'running',
      location: '/api/v4/tasks/task-stream',
    }, 202);
  }
  if (path === '/api/v4/agent/run') {
    return success({
      task_id: 'task-blocking',
      status: 'done',
      model: 'managed-model',
      finish_reason: 'stop',
      content: 'sdk-ok',
      output: 'sdk-ok',
      usage: {},
      trajectory: { mode: 'summary', steps: [{ round: 1, role: 'assistant' }] },
    });
  }
  if (path === '/api/v4/tasks/task-stream/stream') {
    return new Response(
      'id: 0\ndata: {"type":"delta","content":"sdk-"}\n\n'
      + 'id: 1\ndata: {"type":"done","finishReason":"stop"}\n\n',
      { headers: { 'Content-Type': 'text/event-stream' } },
    );
  }
  if (path === '/api/v4/projects/topology-board') {
    return success({
      ok: true,
      topology: {
        dagRevision: 2,
        saturation: {
          runningOrVerifyingCount: 1, maxParallelSlots: 2, saturationPct: 50,
          readyWaitingQuotaCount: 0, waitingDepsCount: 0, waitingRedlineCount: 1,
          isolatedWorktreesActive: 0, succeededCount: 0, failedCount: 0,
        },
        waves: [{ waveIndex: 0, nodes: [] }],
      },
      activeRedlineInbox: [{
        decisionId: 'dec:0123456789abcdef0123456789abcdef',
        ownerId: 1,
        projectPath: '/workspace/p1',
        coordinatorConvId: 'conv-c1',
        taskNodeId: 'n1',
        category: 'destructive_data_delete',
        redlineEvidence: 'DROP COLUMN x (irreversible)',
        questionTitle: 'Drop?',
        options: [
          { optionId: 'keep', label: 'Keep', impactSummary: 'Safe' },
          { optionId: 'drop', label: 'Drop', impactSummary: 'Frees space' },
        ],
        timeoutFallback: { mode: 'skip_as_safe_noop', fallback_note: 'Kept' },
        expectedDagRevision: 2,
        contextSha256: 'ctx',
        createdAtMs: 1,
        state: { state: 'pending_owner', expires_at_ms: 2, presenter_surface: 'studio_unified_inbox' },
      }],
      optimisticMemos: [],
      recentDirectives: [],
      projectPath: '/workspace/p1',
      dagRevision: 2,
      contextSha256: 'a'.repeat(64),
    });
  }
  if (path === '/api/v4/projects/decisions/dec:0123456789abcdef0123456789abcdef/resolve') {
    return success({
      ok: true,
      decision: {
        decisionId: 'dec:0123456789abcdef0123456789abcdef',
        ownerId: 1,
        projectPath: '/workspace/p1',
        coordinatorConvId: 'conv-c1',
        taskNodeId: 'n1',
        category: 'destructive_data_delete',
        redlineEvidence: 'DROP COLUMN x (irreversible)',
        questionTitle: 'Drop?',
        options: [
          { optionId: 'keep', label: 'Keep', impactSummary: 'Safe' },
          { optionId: 'drop', label: 'Drop', impactSummary: 'Frees space' },
        ],
        timeoutFallback: { mode: 'skip_as_safe_noop', fallback_note: 'Kept' },
        expectedDagRevision: 2,
        contextSha256: 'ctx',
        createdAtMs: 1,
        state: { state: 'resolved_by_owner', chosen_option_id: lastChosenOption, resolved_at_ms: 3 },
      },
      topology: {
        dagRevision: 2,
        saturation: {
          runningOrVerifyingCount: 1, maxParallelSlots: 2, saturationPct: 50,
          readyWaitingQuotaCount: 0, waitingDepsCount: 0, waitingRedlineCount: 0,
          isolatedWorktreesActive: 0, succeededCount: 0, failedCount: 0,
        },
        waves: [],
      },
      effects: { spawnCommands: [], abortCommands: [], coordinatorWake: null },
    });
  }
  if (path === '/api/v4/projects/memos/memo:0123456789abcdef01234567/rework') {
    return success({
      ok: true,
      directive: {
        directiveId: 'dir:0123456789abcdef0123456789abcdef',
        ownerId: 1,
        sourceRouterConvId: 'conv-r0',
        sourceTurnId: 'turn-1',
        targetProjectPath: '/workspace/p1',
        cleanObjective: 'Switch card layout to Spacious',
        constraints: [],
        originKind: { kind: 'optimistic_memo_rework', memo_id: 'memo:0123456789abcdef01234567' },
        createdAtMs: 4,
        revokedAtMs: null,
        revokeReason: null,
      },
      memo: undefined,
      projectPath: '/workspace/p1',
    });
  }
  if (path === '/api/v4/projects/directives/dir:0123456789abcdef0123456789abcdef/revoke') {
    return success({
      ok: true,
      receipt: { action: 'directive_revoked', directive_id: 'dir:0123456789abcdef0123456789abcdef' },
      directive: {
        directiveId: 'dir:0123456789abcdef0123456789abcdef',
        ownerId: 1,
        sourceRouterConvId: 'conv-r0',
        sourceTurnId: 'turn-1',
        targetProjectPath: '/workspace/p1',
        cleanObjective: 'Work',
        constraints: [],
        originKind: { kind: 'global_router_triage' },
        createdAtMs: 1,
        revokedAtMs: 5,
        revokeReason: 'owner changed direction',
      },
      projectPath: '/workspace/p1',
    });
  }
  throw new Error(`unexpected request: ${path}`);
};

const client = new Tofu({
  baseUrl: 'https://tofu.example/',
  apiKey: 'sidecar-token',
  fetchImpl,
});

const result = await client.agents.run({
  messages: [{ role: 'user', content: 'hello' }],
  trajectory: 'summary',
}, { idempotencyKey: 'stable-run-key', maxRetries: 0 });
assert.equal(result.content, 'sdk-ok');
assert.equal(result.output, 'sdk-ok');
assert.equal(result.task_id, 'task-blocking');
assert.equal(result.trajectory.mode, 'summary');
assert.equal(requests[0].body.trajectory, 'summary');
assert.equal(result.ok, true);
assert.equal(requests[0].body.model, undefined);
assert.equal(requests[0].body.stream, false);
assert.equal(requests[0].headers.get('Idempotency-Key'), 'stable-run-key');

assert.equal(requests[0].headers.get('User-Agent'), `tofu-sdk-ts/${packageMetadata.version}`);

const structuredModel = { creator_id: 'anthropic', model_id: 'claude' };
await client.agents.run({
  messages: [{ role: 'user', content: 'structured' }],
  model: structuredModel,
}, { maxRetries: 0 });
structuredModel.model_id = 'mutated-after-submit';
assert.deepEqual(requests[1].body.model, {
  creator_id: 'anthropic',
  model_id: 'claude',
});
assert.throws(
  () => client.agents.run({
    messages: [{ role: 'user', content: 'legacy' }],
    provider: { api_key: 'must-not-send' },
  }, { maxRetries: 0 }),
  /inline provider blocks were removed/,
);
assert.throws(
  () => client.chat({
    messages: [{ role: 'user', content: 'legacy chat' }],
    model: 'claude',
  }),
  /model must be/,
);

const events = [];
for await (const event of client.agents.stream({
  messages: [{ role: 'user', content: 'stream' }],
}, { idempotencyKey: 'stable-stream-key', maxReconnects: 0 })) {
  events.push(event);
}
assert.deepEqual(events.map(event => event.type), ['delta', 'done']);
assert.deepEqual(events.map(event => event.seq), [0, 1]);
assert.equal(requests[2].headers.get('Idempotency-Key'), 'stable-stream-key');
assert.equal(requests[2].headers.get('Prefer'), 'respond-async');

const failing = new Tofu({
  baseUrl: 'https://tofu.example',
  fetchImpl: async () => new Response('plain upstream failure', { status: 400 }),
});
await assert.rejects(
  failing.agents.run({
    messages: [{ role: 'user', content: 'fail' }],
  }, { maxRetries: 0 }),
  error => error instanceof TofuError && error.body === 'plain upstream failure',
);


const board = await client.projectDispatch.topologyBoard('/workspace/p1');
assert.equal(board.topology.saturation.saturationPct, 50);
assert.equal(board.activeRedlineInbox.length, 1);
assert.equal(board.activeRedlineInbox[0].decisionId, 'dec:0123456789abcdef0123456789abcdef');
assert.equal(requests.at(-1).path, '/api/v4/projects/topology-board');
assert.equal(board.contextSha256, 'a'.repeat(64));

lastChosenOption = 'keep';
const resolved = await client.projectDispatch.resolveDecision(
  '/workspace/p1', 'dec:0123456789abcdef0123456789abcdef', 'keep');
assert.equal(resolved.decision.state.state, 'resolved_by_owner');
assert.equal(requests.at(-1).body.chosenOptionId, 'keep');
assert.ok(requests.at(-1).path.endsWith('/resolve'));
assert.equal(requests.at(-1).search, `?project_path=${encodeURIComponent('/workspace/p1')}`);

const rework = await client.projectDispatch.reworkMemo(
  '/workspace/p1', 'memo:0123456789abcdef01234567', 'spacious', 'conv-r0');
assert.equal(rework.directive.cleanObjective, 'Switch card layout to Spacious');
assert.equal(requests.at(-1).body.chosenOptionId, 'spacious');
assert.equal(requests.at(-1).body.sourceRouterConvId, 'conv-r0');

const revoked = await client.projectDispatch.revokeDirective(
  '/workspace/p1', 'dir:0123456789abcdef0123456789abcdef', 'owner changed direction');
assert.equal(revoked.receipt.action, 'directive_revoked');
assert.equal(requests.at(-1).body.reason, 'owner changed direction');

const untrusted = new Tofu({
  baseUrl: 'https://tofu.example',
  fetchImpl: async () => success({ ok: true, topology: {}, activeRedlineInbox: [] }),
});
await assert.rejects(
  untrusted.projectDispatch.topologyBoard('/workspace/p1'),
  /Project dispatch DTO requires|Topology board/,
);

console.log('TypeScript SDK contract: ok');

// Public methods restore the historical success discriminator once only.
for (const [data, expected] of [
  [{ status: 'connected' }, { ok: true, status: 'connected' }],
  [{ ok: false }, { ok: false }],
  [{ data: { value: 1 }, meta: { domain: true } },
   { ok: true, data: { value: 1 }, meta: { domain: true } }],
]) {
  const sdk = new Tofu({ baseUrl: 'https://tofu.example', fetchImpl: async () =>
    new Response(JSON.stringify({ data, meta: {} })) });
  assert.deepEqual(await sdk.capabilities(), expected);
}
const errorBody = { status: 403, code: 'permission_denied', data: { private: 'shape' }, meta: {} };
const rejectedSdk = new Tofu({ baseUrl: 'https://tofu.example', fetchImpl: async () =>
  new Response(JSON.stringify(errorBody), { status: 403 }) });
await assert.rejects(rejectedSdk.capabilities(), error => {
  assert.ok(error instanceof TofuError);
  assert.deepEqual(error.body, errorBody);
  return true;
});

// ── New ecosystem domain facades: conversations, knowledge, research, office,
//    skills, mcp (Streamable HTTP + client), modelRouting (/v1/models & /v1/responses),
//    and webhook PATCH / test / deliveries ───────────────────────────────
const ecoCalls = [];
const ecoClient = new Tofu({
  baseUrl: 'https://tofu.example',
  apiKey: 'tofu_live_eco_test',
  fetchImpl: async (url, init = {}) => {
    const parsed = new URL(url);
    const headers = new Headers(init.headers);
    const bodyText = typeof init.body === 'string' ? init.body : null;
    ecoCalls.push({
      method: init.method || 'GET',
      path: parsed.pathname,
      search: parsed.search,
      headers,
      body: bodyText ? JSON.parse(bodyText) : null,
    });
    if (parsed.pathname === '/mcp' && init.method === 'POST') {
      const rpc = JSON.parse(bodyText);
      const h = new Headers({ 'Content-Type': 'application/json', 'Mcp-Session-Id': 'mcp_sess_1' });
      if (rpc.method === 'initialize') {
        return new Response(JSON.stringify({ jsonrpc: '2.0', id: rpc.id, result: { protocolVersion: '2025-03-26', serverInfo: { name: 'tofu-mcp' } } }), { headers: h });
      }
      if (rpc.method === 'tools/list') {
        return new Response(JSON.stringify({ jsonrpc: '2.0', id: rpc.id, result: { tools: [{ name: 'web_search' }] } }), { headers: h });
      }
      if (rpc.method === 'tools/call') {
        return new Response(JSON.stringify({ jsonrpc: '2.0', id: rpc.id, result: { content: [{ type: 'text', text: 'ok' }] } }), { headers: h });
      }
      return new Response(JSON.stringify({ jsonrpc: '2.0', id: rpc.id, result: { resources: [] } }), { headers: h });
    }
    if (parsed.pathname === '/mcp' && init.method === 'DELETE') {
      return new Response(null, { status: 204 });
    }
    if (parsed.pathname === '/v1/responses' && JSON.parse(bodyText || '{}').stream) {
      return new Response(
        'event: response.output_text.delta\ndata: {"type":"response.output_text.delta","delta":"hi"}\n\nevent: response.completed\ndata: {"type":"response.completed","response":{"id":"resp_1","status":"completed"}}\n\n',
        { headers: { 'Content-Type': 'text/event-stream' } },
      );
    }
    if (parsed.pathname === '/v1/responses') {
      return new Response(JSON.stringify({ id: 'resp_1', object: 'response', status: 'completed', output_text: 'hello' }), { headers: { 'Content-Type': 'application/json' } });
    }
    if (parsed.pathname === '/v1/models') {
      return new Response(JSON.stringify({ object: 'list', data: [{ id: 'gpt-4o', object: 'model' }] }), { headers: { 'Content-Type': 'application/json' } });
    }
    if (parsed.pathname === '/api/v4/conversations/watch-events') {
      return new Response(
        'id: evt-1\ndata: {"type":"done","conv_id":"c1"}\n\n'
        + 'id: evt-2\ndata: {"type":"error","conv_id":"c2"}\n\n'
        + 'id: evt-3\ndata: {"type":"waiting_for_user","conv_id":"c3"}\n\n',
        { headers: { 'Content-Type': 'text/event-stream' } },
      );
    }
    return new Response(JSON.stringify({ data: { ok: true, path: parsed.pathname }, meta: { requestId: 'eco' } }), {
      headers: { 'Content-Type': 'application/json' },
    });
  },
});

// Conversations & 5 conv-supervision primitives (canonical live server wire schema)
await ecoClient.conversations.snapshot({
  states: ['running', 'waiting_for_user'],
  active_only: true,
  project_path: '/repo',
  conv_ids: ['conv-1', 'conv-2'],
  prefix: 'sup',
  limit: 10,
});
assert.equal(ecoCalls.at(-1).path, '/api/v4/conversations/snapshot');
assert.equal(
  ecoCalls.at(-1).search,
  '?project_path=%2Frepo&states=running%2Cwaiting_for_user&conv_ids=conv-1%2Cconv-2&prefix=sup&active_only=true&limit=10',
);
// Legacy alias mapping must emit canonical query params, never `status` / `attention_only`.
await ecoClient.conversations.snapshot({ status: 'running', attention_only: true, limit: 5 });
assert.equal(ecoCalls.at(-1).search, '?states=running&active_only=true&limit=5');

await ecoClient.conversations.tail('conv-1', { turns: 5, include_tool_details: true });
assert.equal(ecoCalls.at(-1).path, '/api/v4/conversations/conv-1/tail');
assert.equal(ecoCalls.at(-1).search, '?turns=5&include_tool_details=true');
await ecoClient.conversations.tail('conv-1', { limit: 3 });
assert.equal(ecoCalls.at(-1).search, '?turns=3');

await ecoClient.conversations.create({
  title: 'New',
  initial_message: 'hello',
  project_path: '/workspace/p1',
  caller_conv_id: 'conv-sup',
  idempotency_key: 'idem-1',
});
assert.equal(ecoCalls.at(-1).method, 'POST');
assert.equal(ecoCalls.at(-1).path, '/api/v4/conversations');
assert.equal(ecoCalls.at(-1).body.project_path, '/workspace/p1');
assert.equal(ecoCalls.at(-1).body.initial_message, 'hello');
await ecoClient.conversations.create({ title: 'Legacy', workspace_path: '/legacy/p2', message: 'hi' });
assert.equal(ecoCalls.at(-1).body.project_path, '/legacy/p2');
assert.equal(ecoCalls.at(-1).body.initial_message, 'hi');
assert.equal('workspace_path' in ecoCalls.at(-1).body, false);

await ecoClient.conversations.intervene('conv-1', { action: 'steer', message: 'focus' });
assert.equal(ecoCalls.at(-1).path, '/api/v4/conversations/conv-1/intervene');
assert.equal(ecoCalls.at(-1).body.action, 'steer');

assert.throws(
  () => ecoClient.conversations.createWatch({ conv_ids: ['conv-1'] }),
  /subscriber_conv_id is required/,
);
await ecoClient.conversations.createWatch({
  subscriber_conv_id: 'conv-sup',
  conv_ids: ['conv-1'],
  events: ['waiting_for_user', 'completed'],
  once: false,
});
assert.equal(ecoCalls.at(-1).path, '/api/v4/conversations/watches');
assert.deepEqual(ecoCalls.at(-1).body, {
  subscriber_conv_id: 'conv-sup',
  conv_ids: ['conv-1'],
  events: ['waiting_for_user', 'completed'],
  once: false,
});
// watchEvents MUST use conv_ids/events/once and MUST NOT terminate early on `done`/`error` events!
const watched = [];
for await (const ev of ecoClient.conversations.watchEvents({
  conv_ids: ['c1', 'c2'],
  events: ['completed', 'failed'],
  once: false,
})) {
  watched.push(ev);
}
assert.equal(ecoCalls.at(-1).path, '/api/v4/conversations/watch-events');
assert.equal(ecoCalls.at(-1).search, '?conv_ids=c1%2Cc2&events=completed%2Cfailed&once=false');
assert.deepEqual(watched.map(e => e.conv_id), ['c1', 'c2', 'c3']);

// Knowledge, Research, Office, Skills
await ecoClient.knowledge.search('transformer', { limit: 4 });
assert.equal(ecoCalls.at(-1).path, '/api/v4/knowledge/search');
assert.equal(ecoCalls.at(-1).body.query, 'transformer');

await ecoClient.research.records();
assert.equal(ecoCalls.at(-1).path, '/api/v4/research/records');
await ecoClient.research.searchArxiv('attention', { max_results: 3 });
assert.equal(ecoCalls.at(-1).path, '/api/v4/paper/search-arxiv');

await ecoClient.office.board();
assert.equal(ecoCalls.at(-1).path, '/api/v4/router/office');
await ecoClient.office.goals();
assert.equal(ecoCalls.at(-1).path, '/api/v4/myday/goals');

await ecoClient.skills.list({ project_path: '/repo' });
assert.equal(ecoCalls.at(-1).path, '/api/v4/skills');
await ecoClient.skills.setEnv('my-skill', 'API_KEY', 'sk-live');
assert.equal(ecoCalls.at(-1).method, 'PUT');
assert.equal(ecoCalls.at(-1).path, '/api/v4/skills/my-skill/env');
assert.deepEqual(ecoCalls.at(-1).body, { name: 'API_KEY', value: 'sk-live' });
const beforeBatch = ecoCalls.length;
await ecoClient.skills.setEnv('my-skill', { FOO: '1', BAR: '2' });
assert.equal(ecoCalls.length - beforeBatch, 2);
assert.deepEqual(ecoCalls.slice(beforeBatch).map(c => c.body), [
  { name: 'FOO', value: '1' },
  { name: 'BAR', value: '2' },
]);
await ecoClient.skills.toggle('my-skill', true);
assert.equal(ecoCalls.at(-1).path, '/api/v4/skills/my-skill/toggle');

// Webhooks PATCH / test / deliveries & Keys create/PATCH (expires_at, never expires_in_days)
await ecoClient.webhooks.update('wh_1', { disabled: true });
assert.equal(ecoCalls.at(-1).method, 'PATCH');
assert.equal(ecoCalls.at(-1).path, '/api/v4/webhooks/wh_1');
await ecoClient.webhooks.test('wh_1');
assert.equal(ecoCalls.at(-1).path, '/api/v4/webhooks/wh_1/test');
await ecoClient.webhooks.deliveries('wh_1', { limit: 5 });
assert.equal(ecoCalls.at(-1).path, '/api/v4/webhooks/wh_1/deliveries');
assert.equal(ecoCalls.at(-1).search, '?limit=5');
await ecoClient.keys.create({
  name: 'ci-key',
  scopes: ['agents:run'],
  expires_in_days: 7,
  metadata: { env: 'ci' },
});
assert.equal(ecoCalls.at(-1).method, 'POST');
assert.equal(ecoCalls.at(-1).path, '/api/v4/keys');
assert.equal('expires_in_days' in ecoCalls.at(-1).body, false);
assert.equal(typeof ecoCalls.at(-1).body.expires_at, 'number');
assert.deepEqual(ecoCalls.at(-1).body.metadata, { env: 'ci' });
await ecoClient.keys.update('key_1', { rate_limit_rpm: 120, expires_at: '2027-01-01T00:00:00Z' });
assert.equal(ecoCalls.at(-1).method, 'PATCH');
assert.equal(ecoCalls.at(-1).body.expires_at, Math.floor(Date.parse('2027-01-01T00:00:00Z') / 1000));

// MCP Streamable HTTP session lifecycle: VERSION, protocol header, isolated sessions, 204/SSE
const initRes = await ecoClient.mcp.initialize({ profile: 'search' });
assert.equal(initRes.protocolVersion, '2025-03-26');
assert.equal(ecoCalls.at(-1).headers.get('Mcp-Protocol-Version'), '2025-03-26');
assert.equal(ecoCalls.at(-1).body.params.clientInfo.version, VERSION);
const toolsRes = await ecoClient.mcp.listRemoteTools();
assert.equal(ecoCalls.at(-1).headers.get('Mcp-Session-Id'), 'mcp_sess_1');
assert.equal(toolsRes.tools[0].name, 'web_search');
await ecoClient.mcp.callRemoteTool('web_search', { query: 'rust' });
await ecoClient.mcp.closeSession();
assert.equal(ecoCalls.at(-1).method, 'DELETE');
assert.equal(ecoCalls.at(-1).path, '/mcp');

// Scoped McpSession isolates concurrent profiles without cross-talk.
let mcpSeq = 0;
const mcpMultiClient = new Tofu({
  baseUrl: 'https://tofu.example',
  fetchImpl: async (url, init = {}) => {
    const parsed = new URL(url);
    const headers = new Headers(init.headers);
    const profile = parsed.searchParams.get('profile') || 'default';
    if (init.method === 'DELETE') return new Response(null, { status: 204 });
    const rpc = JSON.parse(String(init.body));
    if (rpc.method === 'notifications/initialized') {
      return new Response(null, { status: 202 });
    }
    if (rpc.method === 'sse/echo') {
      return new Response(
        `data: ${JSON.stringify({ jsonrpc: '2.0', id: rpc.id, result: { via: 'sse', sid: headers.get('Mcp-Session-Id') } })}\n\n`,
        { headers: { 'Content-Type': 'text/event-stream' } },
      );
    }
    const sid = headers.get('Mcp-Session-Id') || `sid_${profile}_${++mcpSeq}`;
    return new Response(
      JSON.stringify({ jsonrpc: '2.0', id: rpc.id, result: { profile, seenSid: headers.get('Mcp-Session-Id') } }),
      { headers: { 'Content-Type': 'application/json', 'Mcp-Session-Id': sid } },
    );
  },
});
const sessA = mcpMultiClient.mcp.connectSession({ profile: 'memory' });
const sessB = mcpMultiClient.mcp.connectSession({ profile: 'research' });
assert.ok(sessA instanceof McpSession);
await sessA.initialize();
await sessB.initialize();
assert.notEqual(sessA.sessionId, sessB.sessionId);
const resA = await sessA.listTools();
const resB = await sessB.listTools();
assert.equal(resA.seenSid, sessA.sessionId);
assert.equal(resB.seenSid, sessB.sessionId);
assert.deepEqual(await sessA.rpc('notifications/initialized'), {});
const sseRpc = await sessA.rpc('sse/echo');
assert.equal(sseRpc.via, 'sse');
assert.equal(sseRpc.sid, sessA.sessionId);
await sessA.close();
assert.equal(sessA.sessionId, null);
assert.ok(sessB.sessionId);

// Model routing: catalogStatus, catalogSync, catalog alias, /v1/models, /v1/responses (blocking & SSE)
await ecoClient.modelRouting.catalogStatus();
assert.equal(ecoCalls.at(-1).method, 'GET');
assert.equal(ecoCalls.at(-1).path, '/api/v4/model-routing/catalog/status');
await ecoClient.modelRouting.catalogSync({ force: true });
assert.equal(ecoCalls.at(-1).method, 'POST');
assert.equal(ecoCalls.at(-1).path, '/api/v4/model-routing/catalog/sync');
await ecoClient.modelRouting.catalog();
assert.equal(ecoCalls.at(-1).path, '/api/v4/model-routing/catalog/status');

const v1Models = await ecoClient.modelRouting.models();
assert.equal(v1Models.data[0].id, 'gpt-4o');
const respObj = await ecoClient.modelRouting.responses({ model: 'gpt-4o', input: 'hi' });
assert.equal(respObj.output_text, 'hello');
const respEvents = [];
for await (const ev of ecoClient.modelRouting.responsesStream({ model: 'gpt-4o', input: 'hi' })) {
  respEvents.push(ev);
}
assert.deepEqual(respEvents.map(e => e.type), ['response.output_text.delta', 'response.completed']);

// AgentsAPI.translateAndWait / paperReportAndWait terminal states & paged event aggregation
let paperPollCount = 0;
const waitClient = new Tofu({
  baseUrl: 'https://tofu.example',
  fetchImpl: async (url) => {
    const u = new URL(url);
    if (u.pathname === '/api/v4/agents/translate') {
      return success({ task_id: 'tr-aborted' });
    }
    if (u.pathname === '/api/v4/agents/translate/poll/tr-aborted') {
      return success({ status: 'aborted' });
    }
    if (u.pathname === '/api/v4/agents/paper/report') {
      return success({ task_id: 'pr-1' });
    }
    if (u.pathname === '/api/v4/agents/paper/report/poll') {
      paperPollCount += 1;
      if (paperPollCount === 1) {
        return success({ status: 'running', next_cursor: 2, events: [{ id: 1 }, { id: 2 }] });
      }
      return success({ status: 'done', next_cursor: 3, events: [{ id: 3 }], report: 'final' });
    }
    if (u.pathname === '/api/v4/agents/memory/search') {
      return success({ results: '# Memory\n- item 1', count: 17 });
    }
    throw new Error(`unexpected waitClient request: ${u.pathname}`);
  },
});
await assert.rejects(
  waitClient.agents.translateAndWait({ text: 'hello', pollIntervalMs: 5, timeoutMs: 500 }),
  err => err instanceof TofuError && err.status === 422 && String(err.body).includes('aborted'),
);
const prFinal = await waitClient.agents.paperReportAndWait({
  paper_text: 'abstract',
  pollIntervalMs: 5,
  timeoutMs: 500,
});
assert.equal(prFinal.report, 'final');
assert.deepEqual(prFinal.events, [{ id: 1 }, { id: 2 }, { id: 3 }]);
const memRes = await waitClient.agents.memorySearch({ query: 'rust' });
assert.equal(typeof memRes.results, 'string');
assert.equal(memRes.count, 17);

// RFC 7807 TofuError & HTTP-date Retry-After
const futureDate = new Date(Date.now() + 12_000).toUTCString();
const rfcHeaders = new Headers({
  'Retry-After': futureDate,
  'X-Request-ID': 'req-hdr-1',
});
const rfcErr = new TofuError(429, {
  type: 'urn:tofu:problem:rate_limited',
  title: 'Too Many Requests',
  status: 429,
  detail: 'Slow down',
  instance: '/api/v4/agent/run',
  code: 'rate_limited',
  requestId: 'req-body-9',
}, rfcHeaders);
assert.equal(rfcErr.code, 'rate_limited');
assert.equal(rfcErr.title, 'Too Many Requests');
assert.equal(rfcErr.detail, 'Slow down');
assert.equal(rfcErr.instance, '/api/v4/agent/run');
assert.equal(rfcErr.requestId, 'req-body-9');
assert.equal(rfcErr.retryable, true);
assert.ok(rfcErr.retryAfter !== null && rfcErr.retryAfter > 0 && rfcErr.retryAfter <= 15);
assert.equal(parseRetryAfter('42'), 42);

// SSELineFramer.flush(), WHATWG whitespace, retry:, id:, and explicit SSEParseError
const framer = new SSELineFramer();
assert.deepEqual(Array.from(framer.feed(new TextEncoder().encode('data: {"a":1}'))), []);
assert.deepEqual(Array.from(framer.flush()), ['data: {"a":1}']);

const seenIds = [];
const seenRetries = [];
const wsResp = new Response(
  'retry: 1500\nid: custom-id-1\ndata: {"text":"  padded  "}\n\n'
  + 'data:   {"keepLeading":true}\n\n'
  + 'data: {"tail":true}',
  { headers: { 'Content-Type': 'text/event-stream' } },
);
const parsedWs = [];
for await (const ev of parseSSE(wsResp, {
  flushOnEof: true,
  isTerminal: null,
  onEventId: id => seenIds.push(id),
  onRetry: ms => seenRetries.push(ms),
})) {
  parsedWs.push(ev);
}
assert.deepEqual(seenIds, ['custom-id-1']);
assert.deepEqual(seenRetries, [1500]);
assert.deepEqual(parsedWs, [{ text: '  padded  ' }, { keepLeading: true }, { tail: true }]);

const badJsonResp = new Response('data: {not-json}\n\n', {
  headers: { 'Content-Type': 'text/event-stream' },
});
await assert.rejects(async () => {
  for await (const _ev of parseSSE(badJsonResp)) {}
}, err => err instanceof SSEParseError && err.raw === '{not-json}');

console.log('TypeScript SDK ecosystem extensions: ok');
