// @vitest-environment jsdom
import { expect, it, vi } from 'vitest';
import source from './sections/optimizer.js?raw';

type OptimizerRuntime = {
  _refreshOptimizerPanel(): Promise<void>;
  _optimizerReadEvidence(button: HTMLButtonElement): Promise<void>;
  _optReject(id: string): Promise<void>;
};
const vm = await vi.importActual<{
  createContext(globals: object): OptimizerRuntime;
  runInContext(code: string, context: OptimizerRuntime): unknown;
}>('node:vm');

it('renders native proposals and loads scoped evidence only on request', async () => {
  const content = document.createElement('div');
  content.id = 'optimizerPanelContent';
  const count = document.createElement('span');
  count.id = 'optimizerCount';
  document.body.replaceChildren(content, count);
  const optimizer = {
    proposals: vi.fn(async () => ({proposals: [{
      id: 'history-1', title: 'Retained proposal', status: 'pending_review',
      created_at: new Date().toISOString(),
    }]})),
    evidence: vi.fn(async () => ({
      source_coverage: {latest_cost_date: '2026-12-05'},
      failing_scheduled_tasks: [{}], idle_proactive_tasks: [], prior_actions: [{}, {}],
    })),
    reject: vi.fn(async () => ({status: 'rejected'})),
  };
  const debugLog = vi.fn();
  const showPrompt = vi.fn().mockResolvedValueOnce(null).mockResolvedValueOnce('reviewed');
  const context = vm.createContext({
    document,
    window,
    runtimeScope: {},
    Api: {optimizer},
    Icon: () => '',
    IconDot: () => '',
    escapeHtml: (value: string) => value.replaceAll('<', '&lt;').replaceAll('"', '&quot;'),
    t: (key: string, values?: object) => values ? JSON.stringify(values) : key,
    setTimeout: vi.fn(), setInterval: vi.fn(),
    debugLog, showPrompt, console,
  });
  vm.runInContext(source, context);

  await context._refreshOptimizerPanel();
  expect(content.textContent).toContain('Retained proposal');
  expect(count.textContent).toBe('1');
  expect(optimizer.evidence).not.toHaveBeenCalled();
  const evidenceButton = content.querySelector<HTMLButtonElement>('[data-tofu-action="_optimizerReadEvidence(this)"]')!;
  await context._optimizerReadEvidence(evidenceButton);
  expect(content.querySelector('[role="status"]')?.textContent)
    .toBe('{"failing":1,"idle":0,"date":"2026-12-05","actions":2}');
  expect(evidenceButton.disabled).toBe(false);

  await context._optReject('history-1');
  expect(optimizer.reject).not.toHaveBeenCalled();
  await context._optReject('history-1');
  expect(optimizer.reject).toHaveBeenCalledWith('history-1', 'reviewed');
  expect(debugLog).toHaveBeenCalledWith(expect.stringContaining('rejected'), 'info');
});
