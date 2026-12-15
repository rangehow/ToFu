// @vitest-environment jsdom

import { afterEach, expect, it, vi } from 'vitest';
import shell from './application-shell/trading-replays.html?raw';
import { createTradingPluginHost } from './trading-plugin-host';
import { mountTradingHoldings } from './trading-holdings';

const page = '/proxy/15000/trading.html';
const storageKey = 'tofu.trading.clear:' + page;

afterEach(() => {
  window.dispatchEvent(new Event('pagehide'));
  window.sessionStorage.removeItem(storageKey);
  document.body.replaceChildren();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

function mount(refresh: () => Promise<void>): HTMLButtonElement {
  const markup = new DOMParser().parseFromString(shell, 'text/html');
  document.body.replaceChildren(...markup.body.childNodes);
  const root = document.getElementById('tradingReplay')!;
  mountTradingHoldings(root, createTradingPluginHost(document), refresh);
  root.querySelector<HTMLDetailsElement>('#tradingPortfolio')!.open = true;
  return root.querySelector<HTMLButtonElement>('#tradingClearHoldings')!;
}

it('confirms the displayed versions and resumes their stored plan after a reload without resending the selection', async () => {
  window.history.replaceState(null, '', page);
  const confirm = vi.spyOn(window, 'confirm').mockReturnValueOnce(false).mockReturnValue(true);
  const refresh = vi.fn(async () => {});
  const writes: Array<{key: string | null; body: BodyInit | null | undefined}> = [];
  const fetch = vi.fn(async (path: RequestInfo | URL, init?: RequestInit) => {
    if (init?.method === 'DELETE') {
      expect(String(path)).toBe('/proxy/15000/api/v4/trading/holdings/all');
      writes.push({key: new Headers(init.headers).get('Idempotency-Key'), body: init.body});
      if (writes.length === 1) {
        return Response.json({title: 'Retry', detail: 'Connection lost', code: 'database_unavailable'}, {status: 503});
      }
      return Response.json({data: {deleted: 1, conflicts: []}, meta: {requestId: 'bulk-holdings-retry'}});
    }
    return Response.json({
      data: {available_cash: 0, cash_version: '0', holdings: writes.length > 1 ? [] : [{
        id: '7', version: '2', symbol: 'FUND', asset_name: 'FUND', shares: 1,
        buy_price: 2, buy_date: '2024-01-08', note: '',
      }]},
      meta: {requestId: 'bulk-holdings-view'},
    });
  });
  vi.stubGlobal('fetch', fetch);
  let button = mount(refresh);
  await vi.waitFor(() => expect(button.disabled).toBe(false));
  button.click();
  expect(writes).toHaveLength(0);
  button.click();
  await vi.waitFor(() => expect(writes).toHaveLength(1));
  await vi.waitFor(() => expect(button.disabled).toBe(false));
  expect(JSON.parse(String(writes[0].body))).toEqual({holdings: [{holding_id: '7', expected_version: '2'}]});
  expect(window.sessionStorage.getItem(storageKey)).toBe(writes[0].key);

  window.dispatchEvent(new Event('pagehide'));
  button = mount(refresh);
  await vi.waitFor(() => expect(button.disabled).toBe(false));
  expect(button.dataset.i18n).toBe('trading.resumeClearHoldings');
  button.click();
  await vi.waitFor(() => expect(refresh).toHaveBeenCalledOnce());
  expect(writes[1]).toEqual({key: writes[0].key, body: undefined});
  expect(window.sessionStorage.getItem(storageKey)).toBeNull();
  expect(confirm).toHaveBeenCalledTimes(2);
});
