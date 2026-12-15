/** Read archived or provider market history on explicit demand. */

import { t } from './i18n';
import type { TradingPluginApiHostV1 } from './trading-plugin-host';

export function mountTradingMarketHistory(root: HTMLElement, host: TradingPluginApiHostV1): void {
  const details = root.querySelector<HTMLDetailsElement>('#tradingMarketHistory');
  const form = details?.querySelector<HTMLFormElement>('#tradingMarketHistoryQuery');
  const submit = form?.querySelector<HTMLButtonElement>('button');
  const status = details?.querySelector<HTMLElement>('#tradingMarketHistoryStatus');
  const content = details?.querySelector<HTMLElement>('#tradingMarketHistoryContent');
  const rows = content?.querySelector<HTMLTableSectionElement>('#tradingMarketHistoryRows');
  if (!details || !form || !submit || !status || !content || !rows) return;
  const market = form.querySelector<HTMLSelectElement>('select[name="market"]');
  const startDate = form.querySelector<HTMLInputElement>('input[name="start_date"]');
  const endDate = form.querySelector<HTMLInputElement>('input[name="end_date"]');
  market?.addEventListener('change', () => {
    if (startDate) startDate.required = market.value !== '';
    if (endDate) endDate.required = market.value !== '';
  });
  let pending: AbortController | null = null;

  const load = async (): Promise<void> => {
    pending?.abort();
    const controls = new FormData(form);
    const code = String(controls.get('code') ?? '').trim();
    const start = String(controls.get('start_date') ?? '');
    const end = String(controls.get('end_date') ?? '');
    const venue = controls.get('market');
    const listed = venue === 'SH' || venue === 'SZ' || venue === 'fund' ? venue : null;
    const controller = new AbortController();
    pending = controller;
    submit.disabled = true;
    content.hidden = true;
    status.textContent = t('compactionViewer.loading');
    try {
      const report = listed
        ? await host.api.trading.providerMarketHistory(code, listed, start, end, controller.signal)
        : await host.api.trading.marketHistory(code, start, end, controller.signal);
      const { history } = report;
      if (controller.signal.aborted) return;
      const doc = rows.ownerDocument;
      const fragment = doc.createDocumentFragment();
      for (const day of history) {
        const row = doc.createElement('tr');
        for (const value of [day.date, day.nav, day.open]) {
          const cell = doc.createElement('td');
          cell.textContent = value === null ? '—' : String(value);
          row.append(cell);
        }
        fragment.append(row);
      }
      rows.replaceChildren(fragment);
      content.hidden = history.length === 0;
      if (history.length === 0) status.textContent = t('trading.historyEmpty');
      else if (report.source === 'eastmoney') {
        status.textContent = t(report.price_basis === 'published_nav'
          ? 'trading.marketPublishedNav'
          : 'trading.marketRawClose');
      } else status.textContent = '';
    } catch (error) {
      if (!controller.signal.aborted) {
        status.textContent = error instanceof Error ? error.message : t('context.loadFailed');
      }
    } finally {
      if (pending === controller) {
        pending = null;
        submit.disabled = false;
        if (controller.signal.aborted) status.textContent = '';
      }
    }
  };
  form.addEventListener('submit', (event) => {
    event.preventDefault();
    void load();
  });
  details.addEventListener('toggle', () => {
    if (!details.open) pending?.abort();
  });
  window.addEventListener('pagehide', () => pending?.abort());
}
