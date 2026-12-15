// @vitest-environment jsdom
import { afterEach, expect, it, vi } from 'vitest';
import shell from './application-shell/trading-replays.html?raw';
import { createTradingPluginHost } from './trading-plugin-host';
import { mountTradingReplayJob } from './trading-replay-jobs';

afterEach(() => {
  window.dispatchEvent(new Event('pagehide'));
  document.body.replaceChildren();
  vi.unstubAllGlobals();
});

it.each([
  ['archive', {archive_symbols: ['600519']}],
  ['provider', {provider_assets: [{market: 'SH', code: '600519'}]}],
])('submits a %s scenario, restores its URL and cancels only that run', async (_source, market) => {
  window.history.replaceState(null, '', '/proxy/15000/trading.html');
  const markup = new DOMParser().parseFromString(shell, 'text/html');
  document.body.replaceChildren(...markup.body.childNodes);
  const run = '00000000-0000-0000-0000-000000000007';
  const scenario = {run_id: run, config: {start_date: '2024-01-05', end_date: '2024-01-09'}, ...market};
  const requests: string[] = [];
  const fetch = vi.fn(async (path: RequestInfo | URL, init?: RequestInit) => {
    requests.push(String(path));
    let status = 'queued';
    if (String(path).endsWith('/replays')) {
      expect(init?.method).toBe('POST');
      expect(JSON.parse(String(init?.body))).toEqual(scenario);
    } else if (String(path).endsWith('/cancel')) {
      expect(init?.method).toBe('POST');
      status = 'cancelled';
    } else {
      expect(init?.method).toBe('GET');
      status = 'running';
    }
    return new Response(JSON.stringify({data: {run_id: run, status, cancel_requested: status === 'cancelled'}, meta: {requestId: 'replay-job-browser'}}),
      {headers: {'Content-Type': 'application/json'}});
  });
  vi.stubGlobal('fetch', fetch);
  mountTradingReplayJob(document.getElementById('tradingReplay')!, createTradingPluginHost(document));
  const form = document.querySelector<HTMLFormElement>('#tradingManagedReplayForm')!;
  const file = form.querySelector<HTMLInputElement>('input[type=file]')!;
  Object.defineProperty(file, 'files', {value: [{text: async () => JSON.stringify(scenario)}]});
  form.dispatchEvent(new Event('submit', {bubbles:true, cancelable:true}));
  const cancel = document.querySelector<HTMLButtonElement>('#tradingManagedReplayCancel')!;
  const refresh = document.querySelector<HTMLButtonElement>('#tradingManagedReplayRefresh')!;
  await vi.waitFor(() => expect(new URLSearchParams(window.location.search).get('job')).toBe(run));
  refresh.click();
  await vi.waitFor(() => expect(requests).toHaveLength(2));
  await vi.waitFor(() => expect(cancel.disabled).toBe(false));
  cancel.click();
  await vi.waitFor(() => expect(requests).toHaveLength(3));
  await vi.waitFor(() => expect(cancel.disabled).toBe(true));
  expect(requests).toEqual([
    '/proxy/15000/api/v4/trading/replays',
    `/proxy/15000/api/v4/trading/replay-jobs/${run}`,
    `/proxy/15000/api/v4/trading/replay-jobs/${run}/cancel`,
  ]);
});

it('lists active owned replay IDs on demand and links them to their durable status', async () => {
  window.history.replaceState(null, '', '/proxy/15000/trading.html');
  const markup = new DOMParser().parseFromString(shell, 'text/html');
  document.body.replaceChildren(...markup.body.childNodes);
  const run = '00000000-0000-0000-0000-000000000008';
  const fetch = vi.fn(async (path: RequestInfo | URL, init?: RequestInit) => {
    expect(String(path)).toBe('/proxy/15000/api/v4/trading/replay-jobs');
    expect(init?.method).toBe('GET');
    return Response.json({
      data: {jobs: [{run_id: run, status: 'queued', created_at_ms: 1720000000000}]},
      meta: {requestId: 'active-replay-job-browser'},
    });
  });
  vi.stubGlobal('fetch', fetch);
  const root = document.getElementById('tradingReplay')!;
  mountTradingReplayJob(root, createTradingPluginHost(document));
  expect(fetch).not.toHaveBeenCalled();
  root.querySelector<HTMLDetailsElement>('#tradingManagedReplay')!.open = true;
  root.querySelector<HTMLDetailsElement>('#tradingActiveReplayJobs')!.open = true;
  await vi.waitFor(() => expect(root.querySelector('#tradingActiveReplayRows a')?.textContent).toBe(run));
  const link = root.querySelector<HTMLAnchorElement>('#tradingActiveReplayRows a')!;
  expect(new URL(link.href).pathname).toBe('/proxy/15000/trading.html');
  expect(new URL(link.href).searchParams.get('job')).toBe(run);
  expect(fetch).toHaveBeenCalledTimes(1);
});

it('saves the requested listed prices before submitting a replay that reuses them', async () => {
  window.history.replaceState(null, '', '/proxy/15000/trading.html');
  const markup = new DOMParser().parseFromString(shell, 'text/html');
  document.body.replaceChildren(...markup.body.childNodes);
  const run = '00000000-0000-0000-0000-000000000009';
  const config = {start_date: '2024-01-05', end_date: '2024-01-09'};
  const assets = [{market: 'SH', code: '600519'}];
  const requests: Array<[string, unknown]> = [];
  const fetch = vi.fn(async (path: RequestInfo | URL, init?: RequestInit) => {
    expect(init?.method).toBe('POST');
    requests.push([String(path), JSON.parse(String(init?.body))]);
    const data = String(path).endsWith('/sim/fetch-data')
      ? {snapshot_id: run, status: 'ready', assets: [{symbol: 'SH.600519', bar_count: 3}], ...config}
      : {run_id: run, status: 'queued', cancel_requested: false};
    return Response.json({data, meta: {requestId: 'price-snapshot-browser'}});
  });
  vi.stubGlobal('fetch', fetch);
  mountTradingReplayJob(document.getElementById('tradingReplay')!, createTradingPluginHost(document));
  const form = document.querySelector<HTMLFormElement>('#tradingManagedReplayForm')!;
  const file = form.querySelector<HTMLInputElement>('input[type=file]')!;
  Object.defineProperty(file, 'files', {value: [{text: async () => JSON.stringify({
    run_id: run, config, provider_assets: assets, zero_cost: false,
  })}]});
  form.querySelector<HTMLInputElement>('input[name=save_prices]')!.checked = true;
  form.dispatchEvent(new Event('submit', {bubbles: true, cancelable: true}));
  await vi.waitFor(() => expect(new URLSearchParams(window.location.search).get('job')).toBe(run));
  expect(requests).toEqual([
    ['/proxy/15000/api/v4/trading/sim/fetch-data', {snapshot_id: run, assets, ...config}],
    ['/proxy/15000/api/v4/trading/replays', {run_id: run, config, price_snapshot_id: run, zero_cost: false}],
  ]);
});

it('opens the retained report from an inspected cancelled job', async () => {
  const run = '00000000-0000-0000-0000-000000000007';
  window.history.replaceState(null, '', `/proxy/15000/trading.html?job=${run}`);
  const markup = new DOMParser().parseFromString(shell, 'text/html');
  document.body.replaceChildren(...markup.body.childNodes);
  const fetch = vi.fn(async (path: RequestInfo | URL) => {
    expect(String(path)).toBe(`/proxy/15000/api/v4/trading/replay-jobs/${run}`);
    return Response.json({
      data: {run_id: run, status: 'cancelled', cancel_requested: true, report_available: true},
      meta: {requestId: 'retained-cancelled-replay'},
    });
  });
  vi.stubGlobal('fetch', fetch);
  mountTradingReplayJob(document.getElementById('tradingReplay')!, createTradingPluginHost(document));
  const anchor = document.querySelector<HTMLAnchorElement>('#tradingManagedReplayOpen')!;
  await vi.waitFor(() => expect(anchor.hidden).toBe(false));
  const url = new URL(anchor.href);
  expect(url.pathname).toBe('/proxy/15000/trading.html');
  expect(url.searchParams.get('run')).toBe(run);
  expect(fetch).toHaveBeenCalledTimes(1);
});
