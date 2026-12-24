// @vitest-environment jsdom

import { afterEach, expect, it, vi } from 'vitest';
import shell from './application-shell/trading-replays.html?raw';
import { ready } from './i18n';
import locale from './i18n/generated/zh.generated.json';
import { createTradingPluginHost } from './trading-plugin-host';
import { mountTradingCoverage } from './trading-market-coverage';

afterEach(() => {
  window.dispatchEvent(new Event('pagehide'));
  document.body.replaceChildren();
  vi.unstubAllGlobals();
});

it('fetches the selected archive range on demand and displays unknown dates and intelligence coverage', async () => {
  window.history.replaceState(null, '', '/proxy/15000/trading.html');
  const markup = new DOMParser().parseFromString(shell, 'text/html');
  document.body.replaceChildren(...markup.body.childNodes);
  const fetch = vi.fn(async (url: RequestInfo | URL, init?: RequestInit) => {
    expect(String(url)).toBe('/proxy/15000/api/v4/trading/sim/coverage?symbols=FUND%2CEMPTY&start_date=2024-01-30&end_date=2024-02-03');
    expect(init?.method).toBe('GET');
    return Response.json({meta: {requestId: 'coverage-test'}, data: {
      source: 'retained_archive',
      date_range: {start: '2024-01-30', end: '2024-02-03'},
      prices: {
        FUND: {count: 2, first: '2024-01-30', last: '2024-02-03'},
        EMPTY: {count: 0, first: null, last: null},
      },
      indices: {'沪深300': {count: 1}},
      macro: {ppi: {count: 1}},
      intel: {total_items: 3, dates_covered: 2, total_days: 5, coverage_pct: 40, avg_items_per_day: 1.5},
    }});
  });
  vi.stubGlobal('fetch', (url: RequestInfo | URL, init?: RequestInit) =>
    String(url).includes('/i18n/generated/')
      ? Promise.resolve(Response.json(locale))
      : fetch(url, init));
  await ready();
  const root = document.getElementById('tradingReplay')!;
  mountTradingCoverage(root, createTradingPluginHost(document));
  expect(fetch).not.toHaveBeenCalled();
  root.querySelector<HTMLDetailsElement>('#tradingCoverage')!.open = true;
  const form = root.querySelector<HTMLFormElement>('#tradingCoverageQuery')!;
  form.querySelector<HTMLInputElement>('input[name=symbols]')!.value = 'FUND,EMPTY';
  form.querySelector<HTMLInputElement>('input[name=start]')!.value = '2024-01-30';
  form.querySelector<HTMLInputElement>('input[name=end]')!.value = '2024-02-03';
  form.dispatchEvent(new Event('submit', {bubbles: true, cancelable: true}));
  await vi.waitFor(() => expect(root.querySelector<HTMLElement>('#tradingCoverageResult')?.hidden).toBe(false));
  const rows = Array.from(root.querySelectorAll('#tradingCoverageRows tr'));
  const values = (row: Element) => Array.from(row.children, cell => cell.textContent);
  expect(values(rows[0])).toEqual(['FUND', '2', '2024-01-30', '2024-02-03']);
  expect(values(rows[1])).toEqual(['EMPTY', '0', '—', '—']);
  expect(values(rows[3])).toEqual(['PPI', '1', '—', '—']);
  expect(root.querySelector('#tradingCoverageIntel')?.textContent).toContain('40');
  expect(fetch).toHaveBeenCalledTimes(1);
});
