// @vitest-environment jsdom
import { afterEach, expect, it, vi } from 'vitest';
import { createPluginHost } from './markdown-host';
import { createTradingPluginHost } from '../trading-plugin-host';

afterEach(() => vi.unstubAllGlobals());

it('exposes generic namespace clients and plugin slots without hardcoded domain APIs', async () => {
  window.history.replaceState({}, '', '/proxy/15000/index.html');
  const fetch = vi.fn(async (_input: RequestInfo | URL, _init?: RequestInit) => new Response(JSON.stringify({
    data: { items: [{ id: 'demo-1' }] }, meta: { requestId: 'plugin-slot-test' },
  }), { headers: { 'Content-Type': 'application/json' } }));
  vi.stubGlobal('fetch', fetch);
  const host = createPluginHost(document);
  expect('trading' in host.api).toBe(false);

  const custom = host.slots.client('custom-ext');
  host.slots.register('custom-ext', custom);
  expect(host.slots.has('custom-ext')).toBe(true);
  expect(host.slots.list()).toEqual(['custom-ext']);
  expect(await custom.call('/items')).toMatchObject({ items: [{ id: 'demo-1' }] });
  expect(String(fetch.mock.calls[0]?.[0])).toBe('/proxy/15000/api/v4/custom-ext/items');
});

it('attaches trading endpoints through the dedicated trading plugin host slot', async () => {
  window.history.replaceState({}, '', '/proxy/15000/trading.html');
  const runId = '00000000-0000-0000-0000-000000000007';
  const date = '2024-01-08';
  const fetch = vi.fn(async (input: RequestInfo | URL) => new Response(JSON.stringify({
    data: String(input).includes('/days/')
      ? { run_id: runId, date, status: 'complete', report: { equity: 940 } }
      : { run_id: runId, status: 'complete' },
    meta: { requestId: 'trading-test' },
  }), { headers: { 'Content-Type': 'application/json' } }));
  vi.stubGlobal('fetch', fetch);
  const host = createTradingPluginHost(document);
  expect(host.slots.has('trading')).toBe(true);
  const { trading } = host.api;
  expect(await trading.replayStatus(runId)).toEqual({ ok: true, run_id: runId, status: 'complete' });
  expect(await trading.replayDay(runId, date)).toMatchObject({ report: { equity: 940 } });
  expect(fetch.mock.calls.map(([path]) => String(path))).toEqual([
    `/proxy/15000/api/v4/trading/replays/${runId}`,
    `/proxy/15000/api/v4/trading/replays/${runId}/days/${date}`,
  ]);
});

it('parses formatted Markdown and sanitizes executable content with the shared dependency', () => {
  const host = createPluginHost(document);
  const element = document.createElement('div');
  element.innerHTML = host.markdown.sanitize(host.markdown.parse(
    '**Readable**\n\n<img src="x" onerror="alert(1)"><script>alert(1)</script>',
  ));
  expect(element.querySelector('strong')?.textContent).toBe('Readable');
  expect(element.querySelector('[onerror],script')).toBeNull();
  expect(host.version).toBe(1);
  expect(Object.isFrozen(host)).toBe(true);
});

it('keeps backend error details and request identity through the common transport', async () => {
  vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify({
    type: 'urn:tofu:problem:bad_request', title: 'Bad request', status: 400,
    detail: 'symbol required', instance: '/api/v4/demo/items',
    code: 'bad_request', requestId: 'plugin-request',
  }), { status: 400, headers: { 'Content-Type': 'application/problem+json' } })));
  await expect(createPluginHost(document).slots.client('demo').call('/items', {
    method: 'POST', body: '{}',
  })).rejects.toMatchObject({
    name: 'ApiError', status: 400, code: 'bad_request',
    requestId: 'plugin-request', message: 'symbol required',
  });
});

it('leaves the raw streaming body with its caller', async () => {
  const response = new Response('data: {"thinking":"working"}\n\ndata: {"done":true}\n\n', {
    headers: { 'Content-Type': 'text/event-stream' },
  });
  vi.stubGlobal('fetch', vi.fn(async () => response));
  const raw = await createPluginHost(document).slots.client('demo').raw('/stream', {
    method: 'POST', body: '{}',
  });
  expect(raw?.bodyUsed).toBe(false);
  expect(await raw?.text()).toBe('data: {"thinking":"working"}\n\ndata: {"done":true}\n\n');
});
