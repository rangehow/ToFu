/** Owner-scoped book positions loaded when the portfolio is opened. */

import { t } from './i18n';
import type { PluginHostV1 } from './plugins/ports';

export function mountTradingHoldings(root: HTMLElement, host: PluginHostV1): void {
  const details = root.querySelector<HTMLDetailsElement>('#tradingPortfolio');
  const status = root.querySelector<HTMLElement>('#tradingPortfolioStatus');
  const content = root.querySelector<HTMLElement>('#tradingPortfolioContent');
  const cash = root.querySelector<HTMLElement>('#tradingPortfolioCash');
  const rows = root.querySelector<HTMLTableSectionElement>('#tradingPortfolioRows');
  if (!details || !status || !content || !cash || !rows) return;

  let pending: AbortController | null = null;
  const load = async (): Promise<void> => {
    pending?.abort();
    if (!details.open) return;
    const controller = new AbortController();
    pending = controller;
    content.hidden = true;
    status.textContent = t('compactionViewer.loading');
    try {
      const result = await host.api.trading.holdings(controller.signal);
      if (controller.signal.aborted) return;
      cash.textContent = String(result.available_cash);
      const doc = rows.ownerDocument;
      const fragment = doc.createDocumentFragment();
      for (const holding of result.holdings) {
        const row = doc.createElement('tr');
        const fields = [
          [holding.symbol, holding.asset_name].filter(Boolean).join(' '),
          String(holding.shares),
          String(holding.buy_price),
          holding.buy_date,
          holding.note,
        ];
        for (const value of fields) {
          const cell = doc.createElement('td');
          cell.textContent = value || '—';
          row.append(cell);
        }
        fragment.append(row);
      }
      rows.replaceChildren(fragment);
      status.textContent = result.holdings.length === 0 ? t('trading.empty') : '';
      content.hidden = false;
    } catch (error) {
      if (controller.signal.aborted) return;
      status.textContent = error instanceof Error ? error.message : t('context.loadFailed');
    } finally {
      if (pending === controller) pending = null;
    }
  };

  details.addEventListener('toggle', () => void load());
  window.addEventListener('pagehide', () => pending?.abort());
  if (details.open) void load();
}
