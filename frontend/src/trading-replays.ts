/** Historical replay page. Reads immutable owner-scoped records through the plugin host. */

import './styles/application/42-trading-replays.css';
import { readBrowserStorage } from './core/browser-storage';
import { _applyI18n, ready, t } from './i18n';
import { createTradingPluginHost, type TradingPluginApiHostV1 } from './trading-plugin-host';
import { mountTradingHoldings } from './trading-holdings';
import { mountTradingReplayJob } from './trading-replay-jobs';
import { mountTradingReplayBenchmark } from './trading-replay-benchmark';
import { mountTradingReplayPerformance } from './trading-replay-performance';
import { mountTradingTransactions } from './trading-transactions';
import { mountTradingStrategyArchive } from './trading-strategy-archive';
import { mountTradingSimArchive } from './trading-sim-archive';
import { mountTradingCoverage } from './trading-market-coverage';
import { mountTradingMarketHistory } from './trading-market-history';

const STATUS_LABEL = {
  running: 'projectCoordination.status.running',
  complete: 'projectCoordination.status.done',
  cancelled: 'projectCoordination.status.cancelled',
} as const;

export function mountTradingReplay(root: HTMLElement, host: TradingPluginApiHostV1): void {
  const refreshJournal = mountTradingTransactions(root, host);
  mountTradingHoldings(root, host, refreshJournal);
  mountTradingStrategyArchive(root, host);
  mountTradingSimArchive(root, host);
  mountTradingCoverage(root, host);
  mountTradingMarketHistory(root, host);
  mountTradingReplayJob(root, host);
  const selectPerformance = mountTradingReplayPerformance(root, host);
  const selectBenchmark = mountTradingReplayBenchmark(root, host);
  const form = root.querySelector<HTMLFormElement>('#tradingReplayQuery');
  const run = form?.querySelector<HTMLInputElement>('[name="run"]');
  const date = form?.querySelector<HTMLInputElement>('[name="date"]');
  const submit = form?.querySelector<HTMLButtonElement>('button');
  const status = root.querySelector<HTMLElement>('#tradingReplayStatus');
  const result = root.querySelector<HTMLElement>('#tradingReplayResult');
  const cash = root.querySelector<HTMLElement>('#tradingReplayCash');
  const report = root.querySelector<HTMLElement>('#tradingReplayReport');
  if (!form || !run || !date || !submit || !status || !result || !cash || !report) return;

  const query = new URLSearchParams(window.location.search);
  run.value = query.get('run') ?? '';
  date.value = query.get('date') ?? '';
  let pending: AbortController | null = null;

  const readReplay = async (runId: string, day: string): Promise<void> => {
    pending?.abort();
    const controller = new AbortController();
    pending = controller;
    submit.disabled = true;
    status.textContent = t('compactionViewer.loading');
    result.hidden = true;
    selectPerformance(null);
    selectBenchmark(null);
    try {
      const [replay, receipt] = await Promise.all([
        host.api.trading.replayStatus(runId, controller.signal),
        day ? host.api.trading.replayDay(runId, day, controller.signal) : null,
      ]);
      if (controller.signal.aborted) return;
      status.textContent = t(STATUS_LABEL[replay.status]);
      if (replay.status !== 'running') {
        selectPerformance(replay.run_id);
        selectBenchmark(replay.run_id);
      }
      if (receipt) {
        const balance = receipt.report.cash;
        cash.textContent = typeof balance === 'number' && Number.isFinite(balance) ? String(balance) : '—';
        report.textContent = JSON.stringify(receipt.report, null, 2);
        result.hidden = false;
      }
      const url = new URL(window.location.href);
      url.searchParams.set('run', replay.run_id);
      if (day) url.searchParams.set('date', day);
      else url.searchParams.delete('date');
      window.history.replaceState(null, '', url);
    } catch (error) {
      if (controller.signal.aborted) return;
      status.textContent = error instanceof Error ? error.message : t('context.loadFailed');
      controller.abort();
    } finally {
      if (pending === controller) {
        submit.disabled = false;
        pending = null;
      }
    }
  };

  form.addEventListener('submit', (event) => {
    event.preventDefault();
    const runId = run.value.trim();
    if (runId) void readReplay(runId, date.value);
  });
  window.addEventListener('pagehide', () => pending?.abort());
  if (run.value) void readReplay(run.value, date.value);
}

const root = document.getElementById('tradingReplay');
if (root) {
  document.documentElement.dataset.theme = readBrowserStorage('claude_ui_theme') || 'tofu';
  void ready().then(() => {
    _applyI18n();
    mountTradingReplay(root, createTradingPluginHost(document));
  }).catch((error: unknown) => {
    console.error('[TradingReplays] failed to initialize:', error);
  });
}
