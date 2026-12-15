// @vitest-environment jsdom
import { afterEach, expect, it, vi } from 'vitest';
import shell from './application-shell/trading-replays.html?raw';
import { createTradingPluginHost } from './trading-plugin-host';
import { mountTradingMarketHistory } from './trading-market-history';

afterEach(() => {
  window.dispatchEvent(new Event('pagehide'));
  document.body.replaceChildren();
  vi.unstubAllGlobals();
});

it('reads the chosen archived date range through the mounted application and renders missing opens', async () => {
  window.history.replaceState(null, '', '/proxy/15000/trading.html');
  const markup = new DOMParser().parseFromString(shell, 'text/html');
  document.body.replaceChildren(...markup.body.childNodes);
  const fetch = vi.fn(async (path: RequestInfo | URL, init?: RequestInit) => {
    expect(String(path)).toBe('/proxy/15000/api/v4/trading/nav_history?code=FUND&start_date=2024-01-05&end_date=2024-01-08');
    expect(init?.method).toBe('GET');
    return new Response(JSON.stringify({ data: {code: 'FUND', source: 'retained_archive', history: [
      {date: '2024-01-05', nav: 1.15, open: null, acc_nav: 1.25, change_pct: -0.25},
      {date: '2024-01-08', nav: 1.2, open: 1.18, acc_nav: null, change_pct: null},
    ]}, meta: {requestId: 'market-history-test'}}), {headers: {'Content-Type': 'application/json'}});
  });
  vi.stubGlobal('fetch', fetch);
  mountTradingMarketHistory(document.getElementById('tradingReplay')!, createTradingPluginHost(document));
  expect(fetch).not.toHaveBeenCalled();
  document.querySelector<HTMLDetailsElement>('#tradingMarketHistory')!.open = true;
  const form = document.querySelector<HTMLFormElement>('#tradingMarketHistoryQuery')!;
  form.querySelector<HTMLInputElement>('input[name=code]')!.value = 'FUND';
  form.querySelector<HTMLInputElement>('input[name=start_date]')!.value = '2024-01-05';
  form.querySelector<HTMLInputElement>('input[name=end_date]')!.value = '2024-01-08';
  form.dispatchEvent(new Event('submit', {bubbles: true, cancelable: true}));
  await vi.waitFor(() => expect(document.getElementById('tradingMarketHistoryContent')?.hidden).toBe(false));
  expect(Array.from(document.querySelectorAll('#tradingMarketHistoryRows td'), cell => cell.textContent)).toEqual([
    '2024-01-05', '1.15', '—', '2024-01-08', '1.2', '1.18',
  ]);
  expect(fetch).toHaveBeenCalledTimes(1);
});

it('requests an exact fund market and renders published NAV without an opening price', async () => {
  window.history.replaceState(null, '', '/proxy/15000/trading.html');
  const markup = new DOMParser().parseFromString(shell, 'text/html');
  document.body.replaceChildren(...markup.body.childNodes);
  const fetch = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    expect(String(input)).toBe(
      '/proxy/15000/api/v4/trading/market/history?code=000001&market=fund&start_date=2024-01-05&end_date=2024-01-08',
    );
    expect(init?.method).toBe('GET');
    return new Response(JSON.stringify({data: {
      code: '000001', market: 'fund', source: 'eastmoney', price_basis: 'published_nav',
      history: [{date: '2024-01-08', nav: 1.2, open: null, acc_nav: 1.7, change_pct: -0.2}],
    }, meta: {requestId: 'market-provider-test'}}), {headers: {'Content-Type': 'application/json'}});
  });
  vi.stubGlobal('fetch', fetch);
  mountTradingMarketHistory(document.getElementById('tradingReplay')!, createTradingPluginHost(document));
  document.querySelector<HTMLDetailsElement>('#tradingMarketHistory')!.open = true;
  const form = document.querySelector<HTMLFormElement>('#tradingMarketHistoryQuery')!;
  const source = form.querySelector<HTMLSelectElement>('select[name="market"]')!;
  source.value = 'fund';
  source.dispatchEvent(new Event('change', {bubbles: true}));
  expect(form.querySelector<HTMLInputElement>('input[name="start_date"]')?.required).toBe(true);
  form.querySelector<HTMLInputElement>('input[name="code"]')!.value = '000001';
  form.querySelector<HTMLInputElement>('input[name="start_date"]')!.value = '2024-01-05';
  form.querySelector<HTMLInputElement>('input[name="end_date"]')!.value = '2024-01-08';
  form.dispatchEvent(new Event('submit', {bubbles: true, cancelable: true}));
  await vi.waitFor(() => expect(document.getElementById('tradingMarketHistoryContent')?.hidden).toBe(false));
  expect(Array.from(document.querySelectorAll('#tradingMarketHistoryRows td'), cell => cell.textContent)).toEqual([
    '2024-01-08', '1.2', '—',
  ]);
  expect(document.getElementById('tradingMarketHistoryStatus')?.textContent).toBeTruthy();
});
