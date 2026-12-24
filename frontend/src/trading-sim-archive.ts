/** Retained simulator sessions and decision journal, scoped by the plugin API. */

import { t } from './i18n';
import type { TradingPluginApiHostV1 } from './trading-plugin-host';

const STATUS_LABEL = {
  running: 'projectCoordination.status.running',
  completed: 'projectCoordination.status.done',
  complete: 'projectCoordination.status.done',
  cancelled: 'projectCoordination.status.cancelled',
} as const;

export function mountTradingSimArchive(root: HTMLElement, host: TradingPluginApiHostV1): void {
  const panel = root.querySelector<HTMLDetailsElement>('#tradingSimArchive');
  const form = panel?.querySelector<HTMLFormElement>('#tradingSimQuery');
  const input = form?.querySelector<HTMLInputElement>('input[name="session_id"]');
  const submit = form?.querySelector<HTMLButtonElement>('button[type="submit"]');
  const options = form?.querySelector<HTMLDataListElement>('#tradingSimSessions');
  const listStatus = panel?.querySelector<HTMLElement>('#tradingSimCatalogStatus');
  const status = panel?.querySelector<HTMLElement>('#tradingSimStatus');
  const result = panel?.querySelector<HTMLElement>('#tradingSimResult');
  const profit = result?.querySelector<HTMLElement>('#tradingSimProfit');
  const trades = result?.querySelector<HTMLElement>('#tradingSimTrades');
  const fees = result?.querySelector<HTMLElement>('#tradingSimFees');
  const report = result?.querySelector<HTMLElement>('#tradingSimReport');
  const empty = result?.querySelector<HTMLElement>('#tradingSimJournalEmpty');
  const journal = result?.querySelector<HTMLElement>('#tradingSimJournal');
  const rows = journal?.querySelector<HTMLTableSectionElement>('#tradingSimJournalRows');
  if (!panel || !form || !input || !submit || !options || !listStatus || !status || !result ||
      !profit || !trades || !fees || !report || !empty || !journal || !rows) return;

  const doc = root.ownerDocument;
  let catalog: AbortController | null = null;
  let session: AbortController | null = null;
  let catalogLoaded = false;

  const readCatalog = async (): Promise<void> => {
    if (catalog || catalogLoaded) return;
    const request = new AbortController();
    catalog = request;
    listStatus.textContent = t('compactionViewer.loading');
    try {
      const {sessions} = await host.api.trading.simulationSessions(request.signal);
      if (request.signal.aborted) return;
      options.replaceChildren(...sessions.map(({session, strategy}) => {
        const option = doc.createElement('option');
        option.value = session.session_id;
        option.label = [session.start_date, session.end_date, strategy].filter(Boolean).join(' · ');
        return option;
      }));
      listStatus.textContent = sessions.length ? '' : t('trading.simEmpty');
      catalogLoaded = true;
    } catch (error) {
      if (!request.signal.aborted) {
        listStatus.textContent = error instanceof Error ? error.message : t('context.loadFailed');
      }
    } finally {
      if (catalog === request) catalog = null;
    }
  };

  const readSession = async (id: string): Promise<void> => {
    session?.abort();
    void readCatalog();
    const request = new AbortController();
    session = request;
    submit.disabled = true;
    status.textContent = t('compactionViewer.loading');
    result.hidden = true;
    try {
      const [stats, {journal: entries}] = await Promise.all([
        host.api.trading.simulationSession(id, request.signal),
        host.api.trading.simulationJournal(id, request.signal),
      ]);
      if (request.signal.aborted) return;
      const archivedStatus = stats.session.status;
      const state = Object.hasOwn(STATUS_LABEL, archivedStatus)
        ? STATUS_LABEL[archivedStatus as keyof typeof STATUS_LABEL] : null;
      status.textContent = state ? t(state) : stats.session.status;
      profit.textContent = String(stats.total_pnl);
      trades.textContent = String(stats.trade_count);
      fees.textContent = String(stats.total_fees);
      report.textContent = JSON.stringify(stats, null, 2);
      const fragment = doc.createDocumentFragment();
      for (const entry of entries) {
        const row = doc.createElement('tr');
        const action = entry.action === 'buy' ? t('trading.buy')
          : entry.action === 'sell' ? t('trading.sell') : entry.action || entry.entry_type;
        for (const value of [entry.sim_date, entry.symbol, action, entry.reasoning]) {
          const cell = doc.createElement('td');
          cell.textContent = value || '—';
          row.append(cell);
        }
        fragment.append(row);
      }
      rows.replaceChildren(fragment);
      journal.hidden = entries.length === 0;
      empty.hidden = entries.length !== 0;
      result.hidden = false;
      const url = new URL(window.location.href);
      url.searchParams.set('sim', stats.session.session_id);
      window.history.replaceState(null, '', url);
    } catch (error) {
      if (!request.signal.aborted) {
        status.textContent = error instanceof Error ? error.message : t('context.loadFailed');
        request.abort();
      }
    } finally {
      if (session === request) {
        session = null;
        submit.disabled = false;
      }
    }
  };

  const stop = (): void => {
    catalog?.abort();
    catalog = null;
    catalogLoaded = false;
    if (session) {
      session.abort();
      session = null;
      submit.disabled = false;
      status.textContent = '';
    }
  };
  form.addEventListener('submit', event => {
    event.preventDefault();
    const id = input.value.trim();
    if (id) void readSession(id);
  });
  panel.addEventListener('toggle', () => {
    if (panel.open) void readCatalog();
    else stop();
  });
  window.addEventListener('pagehide', stop);
  const deepLink = new URLSearchParams(window.location.search).get('sim');
  if (deepLink) {
    input.value = deepLink;
    panel.open = true;
    void readSession(deepLink);
  } else if (panel.open) {
    void readCatalog();
  }
}
