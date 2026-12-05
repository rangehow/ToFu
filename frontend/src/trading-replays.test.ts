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

it('loads and safely renders the owner portfolio under the app mount', async () => {
  window.history.replaceState(null, '', '/proxy/15000/trading.html');
  const markup = new DOMParser().parseFromString(shell, 'text/html');
  document.body.replaceChildren(...markup.body.childNodes);
  const fetch = vi.fn(async (path: RequestInfo | URL) => {
    expect(String(path)).toBe('/proxy/15000/api/v4/trading/holdings');
    const data = {
      available_cash: 503.25, cash_version: '3',
      holdings: [{
        id: '7', symbol: '600519', asset_name: 'Owned asset', shares: 2.5,
        buy_price: 15, buy_date: '2024-01-08', note: '<img src=x onerror=alert(1)>',
      }],
    };
    return new Response(JSON.stringify({ data, meta: { requestId: 'portfolio-test' } }), {
      headers: { 'Content-Type': 'application/json' },
    });
  });
  vi.stubGlobal('fetch', fetch);

  mountTradingReplay(document.getElementById('tradingReplay')!, createPluginHost(document));
  expect(fetch).not.toHaveBeenCalled();
  document.querySelector<HTMLDetailsElement>('#tradingPortfolio')!.open = true;

  await vi.waitFor(() => expect(document.getElementById('tradingPortfolioContent')?.hidden).toBe(false));
  expect(document.querySelector<HTMLInputElement>('#tradingPortfolioCash')?.value).toBe('503.25');
  const rows = document.getElementById('tradingPortfolioRows');
  expect(Array.from(rows?.querySelectorAll('td') || [], (cell) => cell.textContent)).toEqual([
    '600519 Owned asset', '2.5', '15', '2024-01-08', '<img src=x onerror=alert(1)>',
  ]);
  expect(rows?.querySelector('img')).toBeNull();
});

it('submits a cash edit with the last accepted version under the proxy mount', async () => {
  window.history.replaceState(null, '', '/proxy/15000/trading.html');
  const markup = new DOMParser().parseFromString(shell, 'text/html');
  document.body.replaceChildren(...markup.body.childNodes);
  const fetch = vi.fn(async (path: RequestInfo | URL, init?: RequestInit) => {
    let data: object = { available_cash: 100, cash_version: '5', holdings: [] };
    if (init?.method === 'POST') {
      expect(String(path)).toBe('/proxy/15000/api/v4/trading/cash');
      expect(JSON.parse(String(init.body))).toEqual({ amount: '125.5', expected_version: '5' });
      data = { cash: 125.5, version: '6' };
    }
    return new Response(JSON.stringify({ data, meta: { requestId: 'cash-test' } }), {
      headers: { 'Content-Type': 'application/json' },
    });
  });
  vi.stubGlobal('fetch', fetch);
  mountTradingReplay(document.getElementById('tradingReplay')!, createPluginHost(document));
  document.querySelector<HTMLDetailsElement>('#tradingPortfolio')!.open = true;
  const form = document.querySelector<HTMLFormElement>('#tradingPortfolioCashForm')!;
  const cash = form.querySelector<HTMLInputElement>('#tradingPortfolioCash')!;
  const button = form.querySelector<HTMLButtonElement>('button')!;
  await vi.waitFor(() => expect(button.disabled).toBe(false));
  cash.value = '125.5';
  form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }));
  await vi.waitFor(() => expect(fetch).toHaveBeenCalledTimes(2));
  await vi.waitFor(() => expect(button.disabled).toBe(false));
  expect(document.getElementById('tradingPortfolioStatus')?.textContent).toBe('');
  expect(cash.value).toBe('125.5');
});

it('reads the owned transaction history when its disclosure opens', async () => {
  window.history.replaceState(null, '', '/proxy/15000/trading.html');
  const markup = new DOMParser().parseFromString(shell, 'text/html');
  document.body.replaceChildren(...markup.body.childNodes);
  const fetch = vi.fn(async (path: RequestInfo | URL) => {
    expect(String(path)).toBe('/proxy/15000/api/v4/trading/transactions');
    return new Response(JSON.stringify({ data: { transactions: [{
      id: '7', symbol: '600519', asset_name: 'Archive asset', type: 'buy',
      shares: 2.5, price: 15, amount: 37.5, tx_date: '2024-01-08',
      created_at: 1704720000000, note: '<img src=x onerror=alert(1)>',
    }] }, meta: { requestId: 'transaction-test' } }), {
      headers: { 'Content-Type': 'application/json' },
    });
  });
  vi.stubGlobal('fetch', fetch);
  mountTradingReplay(document.getElementById('tradingReplay')!, createPluginHost(document));
  expect(fetch).not.toHaveBeenCalled();
  document.querySelector<HTMLDetailsElement>('#tradingTransactions')!.open = true;

  await vi.waitFor(() => expect(document.getElementById('tradingTransactionsContent')?.hidden).toBe(false));
  const rows = document.getElementById('tradingTransactionRows');
  const cells = Array.from(rows?.querySelectorAll('td') || [], (cell) => cell.textContent);
  expect(cells.filter((_, index) => index !== 1)).toEqual([
    '600519 Archive asset', '2.5', '15', '37.5', '2024-01-08', '<img src=x onerror=alert(1)>',
  ]);
  expect(rows?.querySelector('img')).toBeNull();
});

it('retries a new holding with the same idempotency key and reloads the book', async () => {
  window.history.replaceState(null, '', '/proxy/15000/trading.html');
  const markup = new DOMParser().parseFromString(shell, 'text/html');
  document.body.replaceChildren(...markup.body.childNodes);
  let created = false;
  let pendingKey = '';
  let writes = 0;
  const holding = {symbol:'600519', asset_name:'Owned', shares:2, buy_price:13, buy_date:'2024-01-09', note:''};
  const fetch = vi.fn(async (path: RequestInfo | URL, init?: RequestInit) => {
    expect(String(path)).toBe('/proxy/15000/api/v4/trading/holdings');
    let data: object;
    if (init?.method === 'POST') {
      expect(JSON.parse(String(init.body))).toEqual(holding);
      const key = new Headers(init.headers).get('Idempotency-Key')!;
      expect(key).toBeTruthy();
      writes++;
      if (writes === 1) {
        pendingKey = key;
        throw new Error('fixture lost acknowledgement');
      }
      expect(key).toBe(pendingKey);
      created = true;
      data = { holding_id: '7' };
    } else {
      data = { holdings: created ? [{id:'7', ...holding}] : [], available_cash: 0, cash_version: '0' };
    }
    return new Response(JSON.stringify({ data, meta: { requestId: 'holding-add-test' } }), {
      headers: { 'Content-Type': 'application/json' },
    });
  });
  vi.stubGlobal('fetch', fetch);
  mountTradingReplay(document.getElementById('tradingReplay')!, createPluginHost(document));
  document.querySelector<HTMLDetailsElement>('#tradingPortfolio')!.open = true;
  await vi.waitFor(() => expect(document.getElementById('tradingPortfolioContent')?.hidden).toBe(false));

  const form = document.querySelector<HTMLFormElement>('#tradingAddHolding')!;
  for (const [name, value] of Object.entries(holding)) form.querySelector<HTMLInputElement>(`[name="${name}"]`)!.value = String(value);
  const submit = () => form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }));
  submit();
  await vi.waitFor(() => expect(document.getElementById('tradingPortfolioStatus')?.textContent).toContain('fixture lost'));
  submit();
  await vi.waitFor(() => expect(document.getElementById('tradingPortfolioRows')?.textContent).toContain('600519 Owned'));
  expect(writes).toBe(2);
  expect(form.querySelector<HTMLInputElement>('[name="symbol"]')?.value).toBe('');
});
