/** Owner-scoped book positions loaded when the portfolio is opened. */

import { t } from './i18n';
import type { PluginHostV1 } from './plugins/ports';

export function mountTradingHoldings(root: HTMLElement, host: PluginHostV1): void {
  const details = root.querySelector<HTMLDetailsElement>('#tradingPortfolio');
  const status = root.querySelector<HTMLElement>('#tradingPortfolioStatus');
  const content = root.querySelector<HTMLElement>('#tradingPortfolioContent');
  const cashForm = root.querySelector<HTMLFormElement>('#tradingPortfolioCashForm');
  const cash = cashForm?.querySelector<HTMLInputElement>('#tradingPortfolioCash');
  const save = cashForm?.querySelector<HTMLButtonElement>('button');
  const rows = root.querySelector<HTMLTableSectionElement>('#tradingPortfolioRows');
  if (!details || !status || !content || !cashForm || !cash || !save || !rows) return;

  let pending: AbortController | null = null;
  let cashVersion: string | null = null;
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
      cash.value = String(result.available_cash);
      cashVersion = result.cash_version;
      save.disabled = false;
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

  cashForm.addEventListener('submit', (event) => {
    event.preventDefault();
    if (pending || cashVersion === null || !cash.value) return;
    const controller = new AbortController();
    pending = controller;
    save.disabled = true;
    status.textContent = '';
    void host.api.trading.setCash(cash.value, cashVersion, controller.signal).then((saved) => {
      if (controller.signal.aborted) return;
      cash.value = String(saved.cash);
      cashVersion = saved.version;
    }).catch((error: unknown) => {
      if (!controller.signal.aborted) {
        status.textContent = error instanceof Error ? error.message : t('context.saveFailed');
      }
    }).finally(() => {
      if (pending === controller) {
        pending = null;
        save.disabled = false;
      }
    });
  });
  details.addEventListener('toggle', () => void load());
  window.addEventListener('pagehide', () => pending?.abort());
  if (details.open) void load();
}
