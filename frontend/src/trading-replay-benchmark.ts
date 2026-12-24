/** Display the index comparison for the currently selected terminal replay. */

import { t } from './i18n';
import type { TradingPluginApiHostV1 } from './trading-plugin-host';
import { mountTerminalReplayReport, renderReplayReportRows } from './trading-replay-report';

export function mountTradingReplayBenchmark(root: HTMLElement, host: TradingPluginApiHostV1) {
  const panel = root.querySelector<HTMLDetailsElement>('#tradingReplayBenchmark');
  return mountTerminalReplayReport(panel, host.api.trading.replayBenchmark, (result, data) => {
    const locale = root.ownerDocument.documentElement.lang || undefined;
    const percentage = new Intl.NumberFormat(locale, {style: 'percent', maximumFractionDigits: 2});
    const values = {
      index: data.index_name,
      replay: data.replay_return_pct,
      benchmark: data.benchmark_return_pct,
      alpha: data.alpha_pct,
    };
    for (const [field, value] of Object.entries(values)) {
      const target = result.querySelector<HTMLElement>(`[data-field="${field}"]`);
      if (target) target.textContent = typeof value === 'number' ? percentage.format(value / 100) : value ?? '—';
    }
    const empty = result.querySelector<HTMLElement>('[data-benchmark-empty]');
    if (empty) {
      empty.hidden = data.curve.length > 0;
      empty.textContent = t('trading.replayBenchmarkEmpty');
    }
    const table = result.querySelector<HTMLTableSectionElement>('tbody');
    if (table) renderReplayReportRows(table, data.curve.map(point => [
      point.date, point.equity, point.index_close, point.index_equity ?? '—',
    ]));
  });
}
