// @vitest-environment jsdom
import { afterEach, expect, it, vi } from 'vitest';
import shell from './application-shell/trading-replays.html?raw';
import { createTradingPluginHost } from './trading-plugin-host';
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

  mountTradingReplay(document.getElementById('tradingReplay')!, createTradingPluginHost(document));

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
        id: '7', version: '1', symbol: '600519', asset_name: 'Owned asset', shares: 2.5,
        buy_price: 15, buy_date: '2024-01-08', note: '<img src=x onerror=alert(1)>',
      }],
    };
    return new Response(JSON.stringify({ data, meta: { requestId: 'portfolio-test' } }), {
      headers: { 'Content-Type': 'application/json' },
    });
  });
  vi.stubGlobal('fetch', fetch);

  mountTradingReplay(document.getElementById('tradingReplay')!, createTradingPluginHost(document));
  expect(fetch).not.toHaveBeenCalled();
  document.querySelector<HTMLDetailsElement>('#tradingPortfolio')!.open = true;

  await vi.waitFor(() => expect(document.getElementById('tradingPortfolioContent')?.hidden).toBe(false));
  expect(document.querySelector<HTMLInputElement>('#tradingPortfolioCash')?.value).toBe('503.25');
  const rows = document.getElementById('tradingPortfolioRows');
  expect(Array.from(rows?.querySelectorAll('td') || [], (cell) => cell.textContent).slice(0, 5)).toEqual([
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
  mountTradingReplay(document.getElementById('tradingReplay')!, createTradingPluginHost(document));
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
  mountTradingReplay(document.getElementById('tradingReplay')!, createTradingPluginHost(document));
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
      data = { holdings: created ? [{id:'7', version:'1', ...holding}] : [], available_cash: 0, cash_version: '0' };
    }
    return new Response(JSON.stringify({ data, meta: { requestId: 'holding-add-test' } }), {
      headers: { 'Content-Type': 'application/json' },
    });
  });
  vi.stubGlobal('fetch', fetch);
  mountTradingReplay(document.getElementById('tradingReplay')!, createTradingPluginHost(document));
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

it('edits a retained holding with its original version and reloads the new position', async () => {
  window.history.replaceState(null, '', '/proxy/15000/trading.html');
  const markup = new DOMParser().parseFromString(shell, 'text/html');
  document.body.replaceChildren(...markup.body.childNodes);
  let saved = false;
  const id = '9223372036854775807';
  const fetch = vi.fn(async (path: RequestInfo | URL, init?: RequestInit) => {
    let data: object;
    if (init?.method === 'PUT') {
      expect(String(path)).toBe(`/proxy/15000/api/v4/trading/holdings/${id}`);
      expect(JSON.parse(String(init.body))).toEqual({
        shares: 5, buy_price: 15, buy_date: '2024-01-08', note: 'Corrected', expected_version: '17',
      });
      expect(new Headers(init.headers).get('Idempotency-Key')).toBeTruthy();
      saved = true;
      data = { holding_id: id };
    } else {
      expect(String(path)).toBe('/proxy/15000/api/v4/trading/holdings');
      data = { available_cash: 0, cash_version: '0', holdings: [{
        id, version: saved ? '18' : '17', symbol: '600519', asset_name: 'Retained asset',
        shares: saved ? 5 : 3, buy_price: 15, buy_date: '2024-01-08', note: saved ? 'Corrected' : '',
      }] };
    }
    return new Response(JSON.stringify({ data, meta: { requestId: 'native-holding-edit' } }), {
      headers: { 'Content-Type': 'application/json' },
    });
  });
  vi.stubGlobal('fetch', fetch);
  mountTradingReplay(document.getElementById('tradingReplay')!, createTradingPluginHost(document));
  document.querySelector<HTMLDetailsElement>('#tradingPortfolio')!.open = true;
  const edit = (): HTMLButtonElement | null => document.querySelector('#tradingPortfolioRows button');
  await vi.waitFor(() => expect(edit()).not.toBeNull());

  edit()!.click();
  expect(document.querySelector<HTMLDetailsElement>('#tradingHoldingEditor')?.open).toBe(true);
  const form = document.querySelector<HTMLFormElement>('#tradingAddHolding')!;
  const input = (name: string): HTMLInputElement => form.querySelector(`input[name="${name}"]`)!;
  expect(input('symbol').readOnly).toBe(true);
  expect(input('symbol').value).toBe('600519');
  expect(input('shares').value).toBe('3');
  input('shares').value = '5';
  input('note').value = 'Corrected';
  form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }));
  await vi.waitFor(() => expect(document.getElementById('tradingPortfolioRows')?.textContent).toContain('Corrected'));
  expect(input('symbol').readOnly).toBe(false);
  expect(fetch.mock.calls.map(([, init]) => init?.method)).toEqual(['GET', 'PUT', 'GET']);
});

it('uses the same removal key after a lost response and refreshes the owner book', async () => {
  window.history.replaceState(null, '', '/proxy/15000/trading.html');
  const markup = new DOMParser().parseFromString(shell, 'text/html');
  document.body.replaceChildren(...markup.body.childNodes);
  const confirm = vi.fn(() => false);
  vi.stubGlobal('confirm', confirm);
  const keys: string[] = [];
  let removed = false;
  const fetch = vi.fn(async (path: RequestInfo | URL, init?: RequestInit) => {
    let data: object;
    if (String(path).endsWith('/transactions')) {
      data = { transactions: removed ? [{
        id:'3', symbol:'FUND', asset_name:'Owned', type:'sell',
        shares:2, price:13, amount:26, tx_date:'2024-01-09', created_at:1704758400000, note:'settled sale',
      }] : [] };
    } else if (init?.method === 'DELETE') {
      expect(String(path)).toBe('/proxy/15000/api/v4/trading/holdings/7?expected_version=12');
      const key = new Headers(init.headers).get('Idempotency-Key');
      expect(key).toBeTruthy();
      keys.push(key!);
      removed = true;
      if (keys.length === 1) throw new Error('fixture lost the removal response');
      data = { holding_id: '7' };
    } else {
      expect(String(path)).toBe('/proxy/15000/api/v4/trading/holdings');
      data = { available_cash: 12, cash_version: '2', holdings: removed ? [] : [{
        id: '7', version: '12', symbol:'FUND', asset_name:'Owned', shares:2, buy_price:13,
        buy_date:'2024-01-09', note:'',
      }] };
    }
    return new Response(JSON.stringify({ data, meta: { requestId: 'native-holding-removal' } }), {
      headers: { 'Content-Type': 'application/json' },
    });
  });
  vi.stubGlobal('fetch', fetch);
  mountTradingReplay(document.getElementById('tradingReplay')!, createTradingPluginHost(document));
  document.querySelector<HTMLDetailsElement>('#tradingPortfolio')!.open = true;
  document.querySelector<HTMLDetailsElement>('#tradingTransactions')!.open = true;
  const rows = document.getElementById('tradingPortfolioRows')!;
  const remove = (): HTMLButtonElement | undefined => Array.from(rows.querySelectorAll('button'))[1];
  await vi.waitFor(() => expect(remove()).toBeTruthy());
  remove()!.click();
  expect(confirm).toHaveBeenCalledTimes(1);
  expect(keys).toHaveLength(0);
  confirm.mockReturnValue(true);
  remove()!.click();
  await vi.waitFor(() => expect(document.getElementById('tradingPortfolioStatus')?.textContent).toContain('fixture lost'));
  remove()!.click();
  await vi.waitFor(() => expect(rows.querySelector('tr')).toBeNull());
  expect(keys).toHaveLength(2);
  expect(keys[0]).toBe(keys[1]);
  await vi.waitFor(() => expect(document.getElementById('tradingTransactionRows')?.textContent).toContain('settled sale'));
});

it('searches public assets through the app mount and fills the unsaved holding draft', async () => {
  window.history.replaceState(null, '', '/proxy/15000/trading.html');
  const markup = new DOMParser().parseFromString(shell, 'text/html');
  document.body.replaceChildren(...markup.body.childNodes);
  const fetch = vi.fn(async (path: RequestInfo | URL, init?: RequestInit) => {
    let data: object = {available_cash: 100, cash_version: '1', holdings: []};
    if (String(path).includes('/search?')) {
      expect(init?.method).toBe('GET');
      expect(String(path)).toBe('/proxy/15000/api/v4/trading/search?q=000001');
      data = {
        results: [
          {code: '000001', name: '平安银行', market: 'SZ', type: '股票'},
          {code: '000001', name: '<b>华夏成长</b>', market: 'fund', type: '基金'},
        ],
        unavailable_sources: [],
      };
    }
    return new Response(JSON.stringify({data, meta: {requestId: 'asset-search-test'}}), {
      headers: {'Content-Type': 'application/json'},
    });
  });
  vi.stubGlobal('fetch', fetch);
  mountTradingReplay(document.getElementById('tradingReplay')!, createTradingPluginHost(document));
  document.querySelector<HTMLDetailsElement>('#tradingPortfolio')!.open = true;
  await vi.waitFor(() => expect(document.getElementById('tradingPortfolioContent')?.hidden).toBe(false));

  const panel = document.querySelector<HTMLDetailsElement>('#tradingAssetSearch')!;
  const search = panel.querySelector('form')!;
  search.querySelector('input')!.value = '000001';
  search.dispatchEvent(new Event('submit', {bubbles: true, cancelable: true}));
  await vi.waitFor(() => expect(panel.querySelectorAll('li')).toHaveLength(2));
  expect(panel.querySelector('ul b')).toBeNull();
  panel.querySelector<HTMLButtonElement>('li:last-child button')!.click();
  expect(document.querySelector<HTMLInputElement>('#tradingAddHolding [name="symbol"]')?.value).toBe('000001');
  expect(document.querySelector<HTMLInputElement>('#tradingAddHolding [name="asset_name"]')?.value).toBe('<b>华夏成长</b>');
  expect(fetch.mock.calls.every(([, options]) => options?.method === 'GET')).toBe(true);
});

it('reads and renders terminal performance on disclosure for the selected proxied replay', async () => {
  const run = '00000000-0000-0000-0000-000000000701';
  window.history.replaceState(null, '', `/proxy/15000/trading.html?run=${run}`);
  const markup = new DOMParser().parseFromString(shell, 'text/html');
  document.body.replaceChildren(...markup.body.childNodes);
  const fetch = vi.fn(async (input: RequestInfo | URL) => {
    const data = String(input).endsWith('/performance')
      ? {
        run_id: run, status: 'complete', first_equity: 100, final_equity: 85,
        total_return_pct: -15, drawdown: {percent: 20}, total_fees: 2,
        risk: {
          annualized_return_pct: -18.52, annualized_volatility_pct: 15.25, sharpe_ratio: -0.521,
          sortino_ratio: -0.411, calmar_ratio: -0.926, profit_factor: null, win_rate_pct: 25,
        },
        equity_curve: [
          {date: '2024-01-05', equity: 100, cash: 100},
          {date: '2024-01-08', equity: 85, cash: 85},
        ],
      }
      : {run_id: run, status: 'complete'};
    return new Response(JSON.stringify({data, meta: {requestId: 'performance-test'}}), {
      headers: {'Content-Type': 'application/json'},
    });
  });
  vi.stubGlobal('fetch', fetch);
  mountTradingReplay(document.getElementById('tradingReplay')!, createTradingPluginHost(document));

  const panel = document.querySelector<HTMLDetailsElement>('#tradingReplayPerformance')!;
  await vi.waitFor(() => expect(panel.hidden).toBe(false));
  expect(fetch).toHaveBeenCalledTimes(1);
  panel.open = true;
  await vi.waitFor(() => expect(panel.querySelector('section')?.hidden).toBe(false));
  expect(panel.querySelector('[data-field="equity"]')?.textContent).toBe('85');
  expect(panel.querySelector<HTMLElement>('#tradingReplayRisk')?.hidden).toBe(false);
  expect(panel.querySelector('[data-field="profit_factor"]')?.textContent).toBe('—');
  expect(panel.querySelector('[data-field="annualized_volatility_pct"]')?.textContent).toBe('15.25%');
  expect(panel.querySelector('tbody tr:last-child')?.textContent).toBe('2024-01-088585');
  expect(fetch.mock.calls.map(([path]) => String(path))).toEqual([
    `/proxy/15000/api/v4/trading/replays/${run}`,
    `/proxy/15000/api/v4/trading/replays/${run}/performance`,
  ]);
});

it('loads the benchmark separately and ignores a response for the previous replay', async () => {
  const first = '00000000-0000-0000-0000-000000000701';
  const second = '00000000-0000-0000-0000-000000000702';
  window.history.replaceState(null, '', `/proxy/15000/trading.html?run=${first}`);
  const markup = new DOMParser().parseFromString(shell, 'text/html');
  document.body.replaceChildren(...markup.body.childNodes);
  const response = (data: object) => new Response(JSON.stringify({data, meta: {requestId: 'benchmark-test'}}), {
    headers: {'Content-Type': 'application/json'},
  });
  let finishFirst: (value: Response) => void = () => {};
  const fetch = vi.fn(async (input: RequestInfo | URL) => {
    const path = String(input);
    const run = path.includes(first) ? first : second;
    if (!path.endsWith('/benchmark')) return response({run_id: run, status: 'complete'});
    if (run === first) return new Promise<Response>(resolve => { finishFirst = resolve; });
    return response({
      run_id: run, index_id: '1.000300', index_name: 'CSI 300', source: 'retained_archive',
      benchmark_return_pct: 10, replay_return_pct: 8, alpha_pct: -2,
      curve: [{date: '2024-01-05', equity: 108, index_close: 330, index_equity: 110}],
    });
  });
  vi.stubGlobal('fetch', fetch);
  mountTradingReplay(document.getElementById('tradingReplay')!, createTradingPluginHost(document));

  const panel = document.querySelector<HTMLDetailsElement>('#tradingReplayBenchmark')!;
  await vi.waitFor(() => expect(panel.hidden).toBe(false));
  expect(fetch).toHaveBeenCalledTimes(1);
  panel.open = true;
  await vi.waitFor(() => expect(fetch.mock.calls.some(([path]) => String(path).endsWith('/benchmark'))).toBe(true));
  const form = document.querySelector<HTMLFormElement>('#tradingReplayQuery')!;
  form.querySelector<HTMLInputElement>('input[name="run"]')!.value = second;
  form.dispatchEvent(new Event('submit', {cancelable: true}));
  await vi.waitFor(() => expect(panel.querySelector('[data-field="index"]')?.textContent).toBe('CSI 300'));
  finishFirst(response({run_id: first, index_name: 'Obsolete'}));
  await vi.waitFor(() => expect(panel.querySelector('tbody tr')?.textContent).toBe('2024-01-05108330110'));
  expect(panel.querySelector('[data-field="index"]')?.textContent).toBe('CSI 300');
  expect(panel.querySelector('[data-field="alpha"]')?.textContent).toBe('-2%');
  expect(fetch.mock.calls.map(([path]) => String(path))).toEqual([
    `/proxy/15000/api/v4/trading/replays/${first}`,
    `/proxy/15000/api/v4/trading/replays/${first}/benchmark`,
    `/proxy/15000/api/v4/trading/replays/${second}`,
    `/proxy/15000/api/v4/trading/replays/${second}/benchmark`,
  ]);
});
