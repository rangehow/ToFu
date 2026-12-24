/** Submit immutable historical scenarios and observe their durable resident jobs. */

import type { JsonObject } from './api/endpoint-registry/contracts';
import type { TradingReplayJob } from './api/endpoint-registry/trading';
import { t } from './i18n';
import type { TradingPluginApiHostV1 } from './trading-plugin-host';

const labels = {
  queued: 'trading.replayQueued',
  running: 'projectCoordination.status.running',
  complete: 'projectCoordination.status.done',
  failed: 'projectCoordination.status.failed',
  cancelled: 'projectCoordination.status.cancelled',
} as const;

export function mountTradingReplayJob(root: HTMLElement, host: TradingPluginApiHostV1): void {
  const panel = root.querySelector<HTMLDetailsElement>('#tradingManagedReplay');
  const form = panel?.querySelector<HTMLFormElement>('#tradingManagedReplayForm');
  const file = form?.querySelector<HTMLInputElement>('input[type="file"]');
  const savePrices = form?.querySelector<HTMLInputElement>('input[name="save_prices"]');
  const start = form?.querySelector<HTMLButtonElement>('button[type="submit"]');
  const status = panel?.querySelector<HTMLElement>('#tradingManagedReplayStatus');
  const actions = panel?.querySelector<HTMLElement>('#tradingManagedReplayActions');
  const refresh = panel?.querySelector<HTMLButtonElement>('#tradingManagedReplayRefresh');
  const cancel = panel?.querySelector<HTMLButtonElement>('#tradingManagedReplayCancel');
  const open = panel?.querySelector<HTMLAnchorElement>('#tradingManagedReplayOpen');
  if (!panel || !form || !file || !savePrices || !start || !status || !actions || !refresh || !cancel || !open) return;

  mountActiveReplayJobs(panel, host);

  let run = new URLSearchParams(window.location.search).get('job') || '';
  let pending: AbortController | null = null;
  let last: TradingReplayJob | null = null;
  const updateButtons = (): void => {
    start.disabled = pending !== null;
    refresh.disabled = pending !== null;
    cancel.disabled = pending !== null || !last || last.cancel_requested
      || (last.status !== 'queued' && last.status !== 'running');
  };
  const show = (job: TradingReplayJob): void => {
    last = job;
    run = job.run_id;
    const label = t(labels[job.status]);
    status.textContent = job.cancel_requested && (job.status === 'queued' || job.status === 'running')
      ? `${label} · ${t('trading.replayCancelRequested')}` : label;
    actions.hidden = false;
    const url = new URL(window.location.href);
    url.searchParams.set('job', job.run_id);
    window.history.replaceState(null, '', url);
    url.searchParams.set('run', job.run_id);
    url.searchParams.delete('date');
    open.href = url.href;
    open.hidden = job.status !== 'complete' && job.report_available !== true;
  };
  const perform = async (request: (signal: AbortSignal) => Promise<TradingReplayJob>): Promise<void> => {
    if (pending) return;
    const controller = new AbortController();
    pending = controller;
    updateButtons();
    status.textContent = t('compactionViewer.loading');
    try {
      const job = await request(controller.signal);
      if (!controller.signal.aborted) show(job);
    } catch (error) {
      if (!controller.signal.aborted) status.textContent = error instanceof Error ? error.message : t('context.loadFailed');
    } finally {
      pending = null;
      updateButtons();
    }
  };
  const lookup = () => { if (run) void perform(signal => host.api.trading.replayJob(run, signal)); };
  form.addEventListener('submit', (event) => {
    event.preventDefault();
    const input = file.files?.[0];
    if (!input) return;
    const save = savePrices.checked;
    void perform(async (signal) => {
      let parsed: unknown;
      try {
        parsed = JSON.parse(await input.text());
      } catch {
        throw new Error(t('trading.invalidScenarioFile'));
      }
      if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) throw new Error(t('trading.invalidScenarioFile'));
      const scenario = parsed as JsonObject;
      if (!save) return host.api.trading.startReplay(scenario, signal);
      const {provider_assets: assets, config, run_id: snapshotId, ...rest} = scenario;
      if (!Array.isArray(assets) || !assets.length || typeof snapshotId !== 'string'
          || !config || typeof config !== 'object' || Array.isArray(config)
          || [rest.bars, rest.archive_symbols, rest.price_snapshot_id].some(value => value != null)) {
        throw new Error(t('trading.replayProviderHint'));
      }
      const {start_date, end_date} = config as JsonObject;
      const snapshot = await host.api.trading.acquirePriceSnapshot({
        snapshot_id: snapshotId, assets, start_date, end_date,
      }, signal);
      if (!snapshot.snapshot_id || snapshot.status !== 'ready') {
        throw new Error(t('context.loadFailed'));
      }
      return host.api.trading.startReplay({
        ...rest, config, run_id: snapshotId, price_snapshot_id: snapshot.snapshot_id,
      }, signal);
    });
  });
  refresh.addEventListener('click', lookup);
  cancel.addEventListener('click', () => { if (run) void perform(signal => host.api.trading.cancelReplay(run, signal)); });
  window.addEventListener('pagehide', () => pending?.abort());
  if (run) {
    panel.open = true;
    actions.hidden = false;
    lookup();
  }
}

function mountActiveReplayJobs(root: HTMLElement, host: TradingPluginApiHostV1): void {
  const list = root.querySelector<HTMLDetailsElement>('#tradingActiveReplayJobs');
  const status = list?.querySelector<HTMLElement>('#tradingActiveReplayStatus');
  const rows = list?.querySelector<HTMLUListElement>('#tradingActiveReplayRows');
  if (!list || !status || !rows) return;

  let pending: AbortController | null = null;
  const load = async (): Promise<void> => {
    pending?.abort();
    if (!list.open) return;
    const request = new AbortController();
    pending = request;
    rows.replaceChildren();
    status.textContent = t('compactionViewer.loading');
    try {
      const {jobs} = await host.api.trading.activeReplayJobs(request.signal);
      if (request.signal.aborted) return;
      const doc = rows.ownerDocument;
      const fragment = doc.createDocumentFragment();
      for (const job of jobs) {
        const item = doc.createElement('li');
        const link = doc.createElement('a');
        const url = new URL(window.location.href);
        url.searchParams.set('job', job.run_id);
        link.href = url.href;
        link.textContent = job.run_id;
        item.append(link, ' · ', t(labels[job.status]));
        fragment.append(item);
      }
      rows.replaceChildren(fragment);
      status.textContent = jobs.length ? '' : t('trading.activeReplayEmpty');
    } catch (error) {
      if (!request.signal.aborted) {
        status.textContent = error instanceof Error ? error.message : t('context.loadFailed');
      }
    } finally {
      if (pending === request) pending = null;
    }
  };
  list.addEventListener('toggle', () => void load());
  window.addEventListener('pagehide', () => pending?.abort());
  if (list.open) void load();
}
