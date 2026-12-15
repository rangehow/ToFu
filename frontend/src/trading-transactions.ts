/** Owner-scoped journal display. Transaction notes are plain text. */

import { t } from './i18n';
import type { TradingPluginApiHostV1 } from './trading-plugin-host';

export function mountTradingTransactions(root: HTMLElement, host: TradingPluginApiHostV1): (() => Promise<void>) | undefined {
  const details = root.querySelector<HTMLDetailsElement>('#tradingTransactions');
  const status = root.querySelector<HTMLElement>('#tradingTransactionsStatus');
  const content = root.querySelector<HTMLElement>('#tradingTransactionsContent');
  const rows = root.querySelector<HTMLTableSectionElement>('#tradingTransactionRows');
  if (!details || !status || !content || !rows) return;

  let pending: AbortController | null = null;
  const load = async (): Promise<void> => {
    pending?.abort();
    if (!details.open) return;
    const controller = new AbortController();
    pending = controller;
    content.hidden = true;
    status.textContent = t('compactionViewer.loading');
    try {
      const { transactions } = await host.api.trading.transactions(controller.signal);
      if (controller.signal.aborted) return;
      const doc = rows.ownerDocument;
      const fragment = doc.createDocumentFragment();
      for (const transaction of transactions) {
        const row = doc.createElement('tr');
        const side = transaction.type === 'buy' ? t('trading.buy')
          : transaction.type === 'sell' ? t('trading.sell') : transaction.type;
        const values = [
          [transaction.symbol, transaction.asset_name].filter(Boolean).join(' '),
          side, String(transaction.shares), String(transaction.price), String(transaction.amount),
          transaction.tx_date, transaction.note,
        ];
        for (const value of values) {
          const cell = doc.createElement('td');
          cell.textContent = value || '—';
          row.append(cell);
        }
        fragment.append(row);
      }
      rows.replaceChildren(fragment);
      status.textContent = transactions.length ? '' : t('trading.transactionsEmpty');
      content.hidden = transactions.length === 0;
    } catch (error) {
      if (!controller.signal.aborted) {
        status.textContent = error instanceof Error ? error.message : t('context.loadFailed');
      }
    } finally {
      if (pending === controller) pending = null;
    }
  };

  details.addEventListener('toggle', () => void load());
  window.addEventListener('pagehide', () => pending?.abort());
  if (details.open) void load();
  return load;
}
