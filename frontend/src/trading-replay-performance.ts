/** Terminal equity and risk statistics for the selected replay. */

import type { TradingPluginApiHostV1 } from './trading-plugin-host';
import { mountTerminalReplayReport, renderReplayReportRows } from './trading-replay-report';

export function mountTradingReplayPerformance(root: HTMLElement, host: TradingPluginApiHostV1) {
  const panel = root.querySelector<HTMLDetailsElement>('#tradingReplayPerformance');
  return mountTerminalReplayReport(panel, host.api.trading.replayPerformance, (result, data) => {
    const risk = result.querySelector<HTMLElement>('#tradingReplayRisk');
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
    const table = result.querySelector<HTMLTableSectionElement>('tbody');
    if (table) renderReplayReportRows(table, data.equity_curve.map(point => [
      point.date, point.equity, point.cash,
    ]));
  });
}
