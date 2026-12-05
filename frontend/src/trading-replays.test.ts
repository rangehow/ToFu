// @vitest-environment jsdom
import { afterEach, expect, it, vi } from 'vitest';
import shell from './application-shell/trading-replays.html?raw';
import { createPluginHost } from './plugins/ports';
import { mountTradingReplay } from './trading-replays';

afterEach(() => {
  window.dispatchEvent(new Event('pagehide'));
  document.body.replaceChildren();
  vi.unstubAllGlobals();
});

it('opens an owner replay and renders its retained day from a proxied deep link', async () => {
  const run = '00000000-0000-0000-0000-000000000007';
  const date = '2024-01-08';
  window.history.replaceState(null, '', `/proxy/15000/trading.html?run=${run}&date=${date}`);
  const markup = new DOMParser().parseFromString(shell, 'text/html');
  document.body.replaceChildren(...markup.body.childNodes);
  const fetch = vi.fn(async (input: RequestInfo | URL) => {
    const data = String(input).endsWith(date)
      ? { run_id: run, date, status: 'complete', report: { cash: 940, executions: [] } }
      : { run_id: run, status: 'complete' };
    return new Response(JSON.stringify({ data, meta: { requestId: 'native-replay-test' } }), {
      headers: { 'Content-Type': 'application/json' },
    });
  });
  vi.stubGlobal('fetch', fetch);

  mountTradingReplay(document.getElementById('tradingReplay')!, createPluginHost(document));

  await vi.waitFor(() => expect(document.getElementById('tradingReplayResult')?.hidden).toBe(false));
  expect(document.getElementById('tradingReplayCash')?.textContent).toBe('940');
  expect(document.getElementById('tradingReplayReport')?.textContent).toContain('"executions": []');
  expect(fetch.mock.calls.map(([path]) => String(path))).toEqual([
    `/proxy/15000/api/v4/trading/replays/${run}`,
    `/proxy/15000/api/v4/trading/replays/${run}/days/${date}`,
  ]);
});
