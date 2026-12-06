/** Submit immutable historical scenarios and observe their durable resident jobs. */

import type { JsonObject } from './api/endpoint-registry/contracts';
import type { TradingReplayJob } from './api/endpoint-registry/trading';
import { t } from './i18n';
import type { PluginHostV1 } from './plugins/ports';

const labels = {
  queued: 'trading.replayQueued',
  running: 'projectCoordination.status.running',
  complete: 'projectCoordination.status.done',
  failed: 'projectCoordination.status.failed',
  cancelled: 'projectCoordination.status.cancelled',
} as const;

export function mountTradingReplayJob(root: HTMLElement, host: PluginHostV1): void {
  const panel = root.querySelector<HTMLDetailsElement>('#tradingManagedReplay');
  const form = panel?.querySelector<HTMLFormElement>('#tradingManagedReplayForm');
  const file = form?.querySelector<HTMLInputElement>('input[type="file"]');
  const start = form?.querySelector<HTMLButtonElement>('button[type="submit"]');
  const status = panel?.querySelector<HTMLElement>('#tradingManagedReplayStatus');
  const actions = panel?.querySelector<HTMLElement>('#tradingManagedReplayActions');
  const refresh = panel?.querySelector<HTMLButtonElement>('#tradingManagedReplayRefresh');
  const cancel = panel?.querySelector<HTMLButtonElement>('#tradingManagedReplayCancel');
  const open = panel?.querySelector<HTMLAnchorElement>('#tradingManagedReplayOpen');
  if (!panel || !form || !file || !start || !status || !actions || !refresh || !cancel || !open) return;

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
    open.hidden = job.status !== 'complete';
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
    void perform(async (signal) => {
      let parsed: unknown;
      try {
        parsed = JSON.parse(await input.text());
      } catch {
        throw new Error(t('trading.invalidScenarioFile'));
      }
      if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) throw new Error(t('trading.invalidScenarioFile'));
      return host.api.trading.startReplay(parsed as JsonObject, signal);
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
