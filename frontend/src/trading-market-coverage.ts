/** Archived data coverage from the same owned trading API as replay. */

import { t } from './i18n';
import type { TradingPluginApiHostV1 } from './trading-plugin-host';

export function mountTradingCoverage(root: HTMLElement, host: TradingPluginApiHostV1): void {
  const panel = root.querySelector<HTMLDetailsElement>('#tradingCoverage');
  const form = panel?.querySelector<HTMLFormElement>('#tradingCoverageQuery');
  const symbols = form?.querySelector<HTMLInputElement>('input[name=symbols]');
  const start = form?.querySelector<HTMLInputElement>('input[name=start]');
  const end = form?.querySelector<HTMLInputElement>('input[name=end]');
  const submit = form?.querySelector<HTMLButtonElement>('button[type=submit]');
  const status = panel?.querySelector<HTMLElement>('#tradingCoverageStatus');
  const result = panel?.querySelector<HTMLElement>('#tradingCoverageResult');
  const intel = result?.querySelector<HTMLElement>('#tradingCoverageIntel');
  const rows = result?.querySelector<HTMLTableSectionElement>('#tradingCoverageRows');
  if (!panel || !form || !symbols || !start || !end || !submit || !status || !result || !intel || !rows) return;

  let pending: AbortController | null = null;
  const load = async (): Promise<void> => {
    pending?.abort();
    const request = new AbortController();
    pending = request;
    submit.disabled = true;
    result.hidden = true;
    status.textContent = t('compactionViewer.loading');
    try {
      const report = await host.api.trading.simulationCoverage(symbols.value, start.value, end.value, request.signal);
      if (request.signal.aborted) return;
      const doc = rows.ownerDocument;
      const fragment = doc.createDocumentFragment();
      const output = (label: string, count: number, first?: string | null, last?: string | null): void => {
        const row = doc.createElement('tr');
        const dataset = doc.createElement('th');
        dataset.scope = 'row';
        dataset.textContent = label;
        row.append(dataset);
        for (const value of [String(count), first ?? '—', last ?? '—']) {
          const cell = doc.createElement('td');
          cell.textContent = value;
          row.append(cell);
        }
        fragment.append(row);
      };
      for (const [symbol, data] of Object.entries(report.prices)) output(symbol, data.count, data.first, data.last);
      for (const [label, data] of Object.entries(report.indices)) output(label, data.count);
      for (const [indicator, data] of Object.entries(report.macro)) output(indicator.toUpperCase(), data.count);
      output(t('trading.coverageIntel'), report.intel.total_items);
      intel.textContent = t('trading.coverageIntelDays', {
        covered: report.intel.dates_covered,
        days: report.intel.total_days,
        percentage: report.intel.coverage_pct,
      });
      rows.replaceChildren(fragment);
      status.textContent = '';
      result.hidden = false;
    } catch (error) {
      if (!request.signal.aborted) {
        status.textContent = error instanceof Error ? error.message : t('context.loadFailed');
      }
    } finally {
      if (pending === request) {
        pending = null;
        submit.disabled = false;
      }
    }
  };
  form.addEventListener('submit', event => {
    event.preventDefault();
    if (symbols.value.trim() && start.value && end.value) void load();
  });
  panel.addEventListener('toggle', () => {
    if (!panel.open) pending?.abort();
  });
  window.addEventListener('pagehide', () => pending?.abort());
}
