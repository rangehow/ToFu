/** Display archived strategy definitions and measured historical results. */

import { t } from './i18n';
import { createDisclosureSummary } from './ui/disclosure';
import type { TradingPluginApiHostV1 } from './trading-plugin-host';

function percent(value: number | null | undefined): string {
  return typeof value === 'number' && Number.isFinite(value) ? String(value) + '%' : '—';
}

export function mountTradingStrategyArchive(root: HTMLElement, host: TradingPluginApiHostV1): void {
  const panel = root.querySelector<HTMLDetailsElement>('#tradingStrategyArchive');
  const status = panel?.querySelector<HTMLElement>('#tradingStrategyStatus');
  const table = panel?.querySelector<HTMLElement>('#tradingStrategyContent');
  const rows = table?.querySelector<HTMLTableSectionElement>('#tradingStrategyRows');
  if (!panel || !status || !table || !rows) return;

  const doc = root.ownerDocument;
  let pending: AbortController | null = null;
  const load = async (): Promise<void> => {
    pending?.abort();
    if (!panel.open) return;
    const request = new AbortController();
    pending = request;
    status.textContent = t('compactionViewer.loading');
    table.hidden = true;
    try {
      const archive = await host.api.trading.strategyArchive(request.signal);
      if (request.signal.aborted) return;
      const fragment = doc.createDocumentFragment();
      for (const strategy of archive.strategies) {
        const report = archive.performance[strategy.id];
        const row = doc.createElement('tr');
        const identity = doc.createElement('th');
        identity.scope = 'row';
        const descriptions = [strategy.logic, strategy.scenario].filter(Boolean);
        const title = strategy.name || strategy.id;
        if (descriptions.length) {
          const details = doc.createElement('details');
          details.append(createDisclosureSummary(doc, title));
          for (const description of descriptions) {
            const paragraph = doc.createElement('p');
            paragraph.textContent = description;
            details.append(paragraph);
          }
          identity.append(details);
        } else {
          identity.textContent = title;
        }
        row.append(identity);
        for (const value of [strategy.status, percent(report?.win_rate),
          percent(report?.avg_return), String(report?.total_uses ?? 0)]) {
          const cell = doc.createElement('td');
          cell.textContent = value || '—';
          row.append(cell);
        }
        fragment.append(row);
      }
      rows.replaceChildren(fragment);
      table.hidden = archive.strategies.length === 0;
      status.textContent = table.hidden ? t('trading.strategyEmpty') : '';
    } catch (error) {
      if (!request.signal.aborted) {
        status.textContent = error instanceof Error ? error.message : t('context.loadFailed');
      }
    } finally {
      if (pending === request) pending = null;
    }
  };
  panel.addEventListener('toggle', () => void load());
  window.addEventListener('pagehide', () => pending?.abort());
  if (panel.open) void load();
}
