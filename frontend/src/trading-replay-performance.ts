/** Terminal equity report. Requests follow the currently selected replay. */

import { t } from './i18n';
import type { PluginHostV1 } from './plugins/ports';

export function mountTradingReplayPerformance(root: HTMLElement, host: PluginHostV1) {
  const panel = root.querySelector<HTMLDetailsElement>('#tradingReplayPerformance');
  const status = panel?.querySelector<HTMLElement>('[role="status"]');
  const result = panel?.querySelector<HTMLElement>('section');
  const table = panel?.querySelector<HTMLTableSectionElement>('tbody');
  const risk = panel?.querySelector<HTMLElement>('#tradingReplayRisk');
  if (!panel || !status || !result || !table) return (_run: string | null) => {};

  let currentRun: string | null = null;
  let pending: AbortController | null = null;
  let loaded = false;

  const load = async (run: string): Promise<void> => {
    const controller = new AbortController();
    pending = controller;
    status.textContent = t('compactionViewer.loading');
    try {
      const data = await host.api.trading.replayPerformance(run, controller.signal);
      if (controller.signal.aborted) return;
      if (data.run_id !== run) throw new Error(t('context.loadFailed'));
      const locale = root.ownerDocument.documentElement.lang || undefined;
      const percentage = new Intl.NumberFormat(locale, {style: 'percent', maximumFractionDigits: 2});
      const ratio = new Intl.NumberFormat(locale, {maximumFractionDigits: 3});
      const percent = (value: number | null) => value === null ? '—' : percentage.format(value / 100);
      const values = {
        equity: data.final_equity ?? '—',
        return: percent(data.total_return_pct),
        drawdown: percent(data.drawdown?.percent ?? null),
        fees: data.total_fees,
      };
      for (const [field, value] of Object.entries(values)) {
        const target = result.querySelector<HTMLElement>(`[data-field="${field}"]`);
        if (target) target.textContent = String(value);
      }
      if (risk) {
        risk.hidden = !data.risk;
        if (data.risk) {
          for (const target of risk.querySelectorAll<HTMLElement>('[data-field]')) {
            const field = target.dataset.field as keyof NonNullable<typeof data.risk>;
            const value = data.risk[field];
            target.textContent = field.endsWith('_pct') ? percent(value)
              : value === null ? '—' : ratio.format(value);
          }
        }
      }
      const rows = root.ownerDocument.createDocumentFragment();
      for (const point of data.equity_curve) {
        const row = root.ownerDocument.createElement('tr');
        for (const value of [point.date, point.equity, point.cash]) {
          row.insertCell().textContent = String(value);
        }
        rows.append(row);
      }
      table.replaceChildren(rows);
      status.textContent = '';
      result.hidden = false;
      loaded = true;
    } catch (error) {
      if (!controller.signal.aborted) {
        status.textContent = error instanceof Error ? error.message : t('context.loadFailed');
      }
    } finally {
      if (pending === controller) pending = null;
    }
  };

  const readIfOpen = () => {
    if (panel.open && currentRun && !loaded && !pending) void load(currentRun);
  };
  panel.addEventListener('toggle', readIfOpen);
  window.addEventListener('pagehide', () => pending?.abort());
  return (run: string | null) => {
    if (currentRun === run) return;
    pending?.abort();
    pending = null;
    currentRun = run;
    loaded = false;
    panel.hidden = run === null;
    status.textContent = '';
    result.hidden = true;
    readIfOpen();
  };
}
