// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import { apiTransport } from '../transport';
import { createEndpointPorts } from './ports';
import { createProjectEndpoints } from './project';

afterEach(() => {
  vi.unstubAllGlobals();
});

function mockPostJson(data: unknown = { ok: true }) {
  const calls: Array<{ url: string; body: Record<string, unknown> }> = [];
  vi.stubGlobal('fetch', vi.fn(async (url: string, init?: RequestInit) => {
    calls.push({
      url: String(url),
      body: JSON.parse(String(init?.body ?? '{}')) as Record<string, unknown>,
    });
    return new Response(JSON.stringify({ meta: {}, data }), {
      status: 200,
      headers: { 'content-type': 'application/json' },
    });
  }));
  return calls;
}

describe('project endpoint registry — setRouterWorkerModel', () => {
  it('forwards optional fastWorkerModel, reviewerModel and workerThinkingDepth=xhigh', async () => {
    const calls = mockPostJson({
      projectPath: '/work/app',
      workerModel: 'claude-opus',
      fastWorkerModel: 'claude-haiku',
      reviewerModel: 'claude-sonnet',
      workerThinkingDepth: 'xhigh',
    });
    const api = createProjectEndpoints(createEndpointPorts(apiTransport, () => 'en'));

    await api.setRouterWorkerModel('/work/app', 'claude-opus', {
      fastWorkerModel: 'claude-haiku',
      reviewerModel: 'claude-sonnet',
      workerThinkingDepth: 'xhigh',
    });

    expect(calls).toHaveLength(1);
    expect(calls[0].url).toContain('/api/v4/router/worker-model');
    expect(calls[0].body).toEqual({
      path: '/work/app',
      workerModel: 'claude-opus',
      fastWorkerModel: 'claude-haiku',
      reviewerModel: 'claude-sonnet',
      workerThinkingDepth: 'xhigh',
    });
  });

  it('supports policy object overload and legacy 2-argument call without extraneous undefined fields', async () => {
    const calls = mockPostJson({ projectPath: '/work/app', workerModel: 'fast-model' });
    const api = createProjectEndpoints(createEndpointPorts(apiTransport, () => 'en'));

    await api.setRouterWorkerModel('/work/app', {
      fastWorkerModel: null,
      workerThinkingDepth: 'xhigh',
    });
    await api.setRouterWorkerModel('/work/app', null);

    expect(calls[0].body).toEqual({
      path: '/work/app',
      fastWorkerModel: null,
      workerThinkingDepth: 'xhigh',
    });
    expect(calls[1].body).toEqual({
      path: '/work/app',
      workerModel: null,
    });
  });
});
