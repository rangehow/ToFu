// @vitest-environment jsdom

import { afterEach, expect, it, vi } from 'vitest';
import shell from './application-shell/trading-replays.html?raw';
import { createTradingPluginHost } from './trading-plugin-host';
import { mountTradingStrategyArchive } from './trading-strategy-archive';

afterEach(() => {
  window.dispatchEvent(new Event('pagehide'));
  document.body.replaceChildren();
  vi.unstubAllGlobals();
});

it('loads archived strategy records on demand and distinguishes zero from an unknown return', async () => {
  window.history.replaceState(null, '', '/proxy/15000/trading.html');
  const markup = new DOMParser().parseFromString(shell, 'text/html');
  document.body.replaceChildren(...markup.body.childNodes);
  const fetch = vi.fn(async (url: RequestInfo | URL, init?: RequestInit) => {
    expect(String(url)).toBe('/proxy/15000/api/v4/trading/sim/strategies');
    expect(init?.method).toBe('GET');
    return Response.json({
      meta: {requestId: 'trading-strategy-fixture'},
      data: {
        strategies: [
          {id: '31', name: 'Archived allocation', logic: '<img src=unsafe>', status: 'active'},
          {id: '32', name: 'Unmeasured exit', status: 'inactive'},
        ],
        performance: {
          '31': {win_rate: 0, avg_return: -3.5, total_uses: 2},
        },
      },
    });
  });
  vi.stubGlobal('fetch', fetch);
  const root = document.getElementById('tradingReplay')!;
  mountTradingStrategyArchive(root, createTradingPluginHost(document));
  expect(fetch).not.toHaveBeenCalled();
  root.querySelector<HTMLDetailsElement>('#tradingStrategyArchive')!.open = true;
  await vi.waitFor(() => expect(root.querySelector<HTMLElement>('#tradingStrategyContent')?.hidden).toBe(false));
  const rows = Array.from(root.querySelectorAll('#tradingStrategyRows tr'));
  expect(rows.length).toBe(2);
  expect(Array.from(rows[0].querySelectorAll('td'), cell => cell.textContent)).toEqual([
    'active', '0%', '-3.5%', '2',
  ]);
  expect(Array.from(rows[1].querySelectorAll('td'), cell => cell.textContent)).toEqual([
    'inactive', '—', '—', '0',
  ]);
  expect(rows[0].querySelector('p')?.textContent).toBe('<img src=unsafe>');
  expect(rows[0].querySelector('img')).toBeNull();
  expect(fetch).toHaveBeenCalledTimes(1);
});
