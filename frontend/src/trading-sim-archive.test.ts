// @vitest-environment jsdom

import { afterEach, expect, it, vi } from 'vitest';
import shell from './application-shell/trading-replays.html?raw';
import { createTradingPluginHost } from './trading-plugin-host';
import { mountTradingSimArchive } from './trading-sim-archive';

afterEach(() => {
  window.dispatchEvent(new Event('pagehide'));
  document.body.replaceChildren();
  vi.unstubAllGlobals();
});

function mount(path: string): HTMLElement {
  window.history.replaceState(null, '', path);
  const markup = new DOMParser().parseFromString(shell, 'text/html');
  document.body.replaceChildren(...markup.body.childNodes);
  const root = document.getElementById('tradingReplay')!;
  mountTradingSimArchive(root, createTradingPluginHost(document));
  return root;
}

it('opens a retained simulation, loads the scoped journal under the proxy, and renders archived notes as text', async () => {
  const session = {session_id: 'legacy+123', status: 'completed', start_date: '2024-01-05',
    end_date: '2024-01-08', initial_capital: 100};
  const data: Record<string, object> = {
    '/sim/sessions': {sessions: [{session, strategy: 'balanced'}]},
    '/sim/session/legacy%2B123': {session, total_pnl: -2.5, trade_count: 3, total_fees: 0.125},
    '/sim/journal/legacy%2B123': {journal: [{sim_date: '2024-01-08', symbol: 'FUND',
      action: 'sell', entry_type: 'sell', reasoning: '<img src=x>'}]},
  };
  const prefix = '/proxy/15000/api/v4/trading';
  const fetch = vi.fn(async (path: RequestInfo | URL, init?: RequestInit) => {
    expect(init?.method).toBe('GET');
    expect(String(path)).toMatch(new RegExp('^' + prefix));
    const value = data[String(path).slice(prefix.length)];
    expect(value).toBeDefined();
    return Response.json({data: value, meta: {requestId: 'retained-simulation-test'}});
  });
  vi.stubGlobal('fetch', fetch);
  const root = mount('/proxy/15000/trading.html');
  expect(fetch).not.toHaveBeenCalled();
  root.querySelector<HTMLDetailsElement>('#tradingSimArchive')!.open = true;
  await vi.waitFor(() => expect(root.querySelector('datalist option')?.getAttribute('value')).toBe('legacy+123'));
  root.querySelector<HTMLInputElement>('#tradingSimQuery input')!.value = session.session_id;
  root.querySelector('#tradingSimQuery')!.dispatchEvent(new Event('submit', {bubbles: true, cancelable: true}));
  await vi.waitFor(() => expect(root.querySelector<HTMLElement>('#tradingSimResult')?.hidden).toBe(false));
  expect(root.querySelector('#tradingSimProfit')?.textContent).toBe('-2.5');
  expect(root.querySelector('#tradingSimTrades')?.textContent).toBe('3');
  expect(root.querySelector('#tradingSimFees')?.textContent).toBe('0.125');
  expect(root.querySelector('#tradingSimJournalRows td:last-child')?.textContent).toBe('<img src=x>');
  expect(root.querySelector('#tradingSimJournalRows img')).toBeNull();
  expect(new URLSearchParams(window.location.search).get('sim')).toBe('legacy+123');
  expect(fetch).toHaveBeenCalledTimes(3);
});

it('restores a bookmarked simulation and cancels all of its pending reads when the panel closes', async () => {
  const fetch = vi.fn((_: RequestInfo | URL, init?: RequestInit) => new Promise<Response>((_resolve, reject) => {
    init?.signal?.addEventListener('abort', () => reject(init.signal?.reason));
  }));
  vi.stubGlobal('fetch', fetch);
  const root = mount('/trading.html?sim=legacy%2B123');
  const panel = root.querySelector<HTMLDetailsElement>('#tradingSimArchive')!;
  expect(panel.open).toBe(true);
  expect(root.querySelector<HTMLInputElement>('#tradingSimQuery input')!.value).toBe('legacy+123');
  await vi.waitFor(() => expect(fetch).toHaveBeenCalledTimes(3));
  panel.open = false;
  await vi.waitFor(() => expect(fetch.mock.calls.every(([, init]) => init?.signal?.aborted)).toBe(true));
  expect(root.querySelector<HTMLButtonElement>('#tradingSimQuery button')!.disabled).toBe(false);
  expect(root.querySelector<HTMLElement>('#tradingSimResult')?.hidden).toBe(true);
});
