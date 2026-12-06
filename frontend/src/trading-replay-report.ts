/** Load the selected terminal replay only while its report has been requested. */

import { t } from './i18n';

export function mountTerminalReplayReport<T extends {run_id: string}>(
  panel: HTMLDetailsElement | null,
  read: (run: string, signal: AbortSignal) => Promise<T>,
  render: (result: HTMLElement, data: T) => void,
) {
  const status = panel?.querySelector<HTMLElement>('[role="status"]');
  const result = panel?.querySelector<HTMLElement>('section');
  if (!panel || !status || !result) return (_run: string | null) => {};

  let currentRun: string | null = null;
  let pending: AbortController | null = null;
  let loaded = false;
  const load = async (run: string) => {
    const controller = new AbortController();
    pending = controller;
    status.textContent = t('compactionViewer.loading');
    try {
      const data = await read(run, controller.signal);
      if (controller.signal.aborted) return;
      if (data.run_id !== run) throw new Error(t('context.loadFailed'));
      render(result, data);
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

export function renderReplayReportRows(table: HTMLTableSectionElement, rows: Array<Array<string | number>>) {
  const doc = table.ownerDocument;
  const content = doc.createDocumentFragment();
  for (const values of rows) {
    const row = doc.createElement('tr');
    for (const value of values) row.insertCell().textContent = String(value);
    content.append(row);
  }
  table.replaceChildren(content);
}
