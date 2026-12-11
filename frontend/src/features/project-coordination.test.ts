// @vitest-environment jsdom
import { beforeEach, describe, expect, it, vi } from 'vitest';
vi.mock('../i18n', () => ({ t: (key: string, params?: { n?: number }) => params?.n === undefined ? key : `${key}:${params.n}` }));
import { openProjectCoordination, projectCoordinationWorkGroups, type ProjectCoordinationPorts } from './project-coordination';
import type { CoordinatorConversationPage } from '../api/project-coordination.generated';
import type { CoordinatorUsageState } from '../api/project-dispatch.generated';

beforeEach(() => {
  document.body.replaceChildren();
  HTMLDialogElement.prototype.showModal = function () { this.open = true; };
  HTMLDialogElement.prototype.close = function () { this.open = false; this.dispatchEvent(new Event('close')); };
});
function ports(): ProjectCoordinationPorts {
  return {
    path: '/project', currentConversationId: 'worker', currentPath: () => '/project',
    binding: vi.fn(async () => ({ projectPath: '/project', conversationId: 'coord', revision: 1,
      availability: 'available' as const, capabilities: { assign: false as const, sendMessage: false as const, steerSubagent: false as const } })),
    board: vi.fn(async () => ({ active: [{ id: 'work', conversationId: 'worker', title: '<unsafe>', status: 'active' as const }],
      recentOutcomes: [{ id: 'done', title: 'Done', status: 'completed' as const }] })),
    bind: vi.fn(), navigate: vi.fn(), openEvidence: vi.fn(),
  };
}
async function rendered() {
  await vi.waitFor(() => expect(document.body.textContent).toContain('projectCoordination.openCoordinator'));
}
describe('project workspace', () => {
  it('projects actual status without treating completion as delivery', () => {
    const groups = projectCoordinationWorkGroups([{ id: 'bad', status: 'completed' }], [{ id: 'bad', status: 'active' }]);
    expect(groups).toEqual({ active: [], recent: [] });
  });
  it('escapes text and navigates in the ordinary canvas', async () => {
    const p = ports(); const run = openProjectCoordination(p);
    await rendered();
    expect(document.body.textContent).toContain('<unsafe>');
    expect(document.body.querySelector('unsafe')).toBeNull();
    expect(document.querySelector('.coordination-workspace')).not.toBeNull();
    const button = [...document.querySelectorAll('button')].find(n => n.textContent === 'projectCoordination.openWorker')!;
    button.click(); await run;
    expect(p.navigate).toHaveBeenCalledWith('worker');
    expect(document.querySelector('dialog')).toBeNull();
  });
  it('closes a stale project response without rendering another scope', async () => {
    const p = ports(); let resolve!: (value: Awaited<ReturnType<typeof p.binding>>) => void;
    const value = await p.binding('/project');
    p.binding = () => new Promise(r => { resolve = r; });
    const run = openProjectCoordination(p);
    p.currentPath = () => '/other'; resolve(value); await run;
    expect(document.querySelector('dialog')).toBeNull();
    expect(p.navigate).not.toHaveBeenCalled();
  });
  it('shows an unavailable board instead of a fabricated empty roster', async () => {
    const p = ports(); p.board = async () => null;
    const run = openProjectCoordination(p); await rendered();
    expect(document.body.textContent).toContain('projectCoordination.boardUnavailable');
    expect(document.querySelector('[role=tabpanel]:not([hidden])')?.textContent).not.toContain('projectCoordination.empty');
    document.querySelector('dialog')!.close(); await run;
  });
});

it('renders tasks without roster or usage reads and finds completed work in older history', async () => {
  const p = ports();
  p.board = vi.fn(async () => ({ active: [], recentOutcomes: [] }));
  let refresh!: () => void;
  p.subscribe = callback => { refresh = callback; return vi.fn(); };
  p.workerConversations = vi.fn(() => new Promise<CoordinatorConversationPage>(() => {}));
  const budgetRead = vi.fn(() => new Promise<CoordinatorUsageState>(() => {}));
  p.budget = { read: budgetRead };
  p.dispatch = { list: vi.fn(async (_path, _command, options) => options?.cursor
    ? { assignments: [{ assignmentId: 'finished', request: { projectPath: '/project', coordinatorId: 'coord', recipientId: 'old-worker', brief: 'Finished work' },
      grantRevision: 1, revoked: false, canonicalDelivery: false, review: null,
      execution: { turnId: 'turn', attemptId: 'attempt', taskId: 'task', status: 'completed', resultRevision: 1 } }], olderCursor: null, newerCursor: 'newer' }
    : { assignments: [{ assignmentId: 'running', request: { projectPath: '/project', coordinatorId: 'coord', recipientId: 'worker', brief: 'Current work' },
      grantRevision: 1, revoked: false, canonicalDelivery: false, review: null,
      execution: { turnId: 'turn', attemptId: 'attempt', taskId: 'task', status: 'running', resultRevision: 1 } }], olderCursor: 'older', newerCursor: null }) } as unknown as NonNullable<ProjectCoordinationPorts['dispatch']>;
  const run = openProjectCoordination(p); await rendered();
  expect(p.workerConversations).not.toHaveBeenCalled();
  expect(budgetRead).not.toHaveBeenCalled();
  const overview = document.querySelector<HTMLElement>('[role=tabpanel]:not([hidden])')!;
  expect(overview.querySelectorAll('.coordination-work-row')).toHaveLength(1);
  overview.querySelector<HTMLButtonElement>('[data-work-filter="completed"]')!.click();
  await vi.waitFor(() => expect(overview.textContent).toContain('Finished work'));
  expect(overview.querySelectorAll('.coordination-work-row')).toHaveLength(1);
  expect(overview.textContent).not.toContain('Current work');
  expect(p.dispatch!.list).toHaveBeenLastCalledWith('/project', undefined, { cursor: 'older' }, expect.any(AbortSignal));
  const originalList = p.dispatch!.list;
  vi.mocked(p.dispatch!.list).mockImplementation(async (path, command, options) => options?.cursor
    ? originalList(path, command, options)
    : { assignments: [], olderCursor: 'older', newerCursor: null });
  refresh();
  await vi.waitFor(() => expect(overview.textContent).toContain('Finished work'));
  await vi.waitFor(() => expect(p.dispatch!.list).toHaveBeenLastCalledWith('/project', undefined, { cursor: 'older' }, expect.any(AbortSignal)));
  expect(overview.textContent).toContain('Finished work');
  document.querySelector('dialog')!.close(); await run;
});

it('shows project teammates even before their first work record and keeps controls demand-only', async () => {
  const p = ports();
  p.conversations = () => [{ id: 'idle-worker', title: 'Available teammate' }];
  p.messages = vi.fn(async () => ({ messages: [], next_before_id: null }));
  const dispose = vi.fn(); p.subscribe = vi.fn(() => dispose);
  const run = openProjectCoordination(p); await rendered();
  expect(p.messages).not.toHaveBeenCalled();
  const team = document.querySelectorAll<HTMLButtonElement>('[role=tab]')[1]; team.click();
  const visible = document.querySelector<HTMLElement>('[role=tabpanel]:not([hidden])')!;
  expect(visible.textContent).toContain('Available teammate');
  visible.querySelector('button')!.click(); await run;
  expect(p.navigate).toHaveBeenCalledWith('idle-worker');
  expect(dispose).toHaveBeenCalledTimes(1);
});

it('keeps a coordinator entrance when the work endpoint fails', async () => {
  const p = ports(); p.board = vi.fn(async () => { throw new Error('offline'); });
  const run = openProjectCoordination(p); await rendered();
  expect(document.body.textContent).toContain('projectCoordination.boardUnavailable');
  document.querySelector('dialog')!.close(); await run;
});

it('does not replace another tab with a late background overview read', async () => {
  vi.useFakeTimers();
  try {
    const p = ports(); let refresh!: () => void;
    p.subscribe = callback => { refresh = callback; return vi.fn(); };
    const run = openProjectCoordination(p);
    await vi.advanceTimersByTimeAsync(0);
    let resolve!: (value: Awaited<ReturnType<typeof p.board>>) => void;
    p.board = () => new Promise(r => { resolve = r; });
    refresh(); await vi.advanceTimersByTimeAsync(300);
    document.querySelectorAll<HTMLButtonElement>('[role=tab]')[1].click();
    const originalTeam = document.querySelector('[role=tabpanel]:not([hidden])');
    resolve({ active: [], recentOutcomes: [] }); await vi.advanceTimersByTimeAsync(0);
    expect(document.querySelector('[role=tabpanel]:not([hidden])')).toBe(originalTeam);
    p.board = vi.fn(async () => ({ active: [{ id: 'latest', title: 'Latest work', status: 'active' as const }], recentOutcomes: [] }));
    document.querySelectorAll<HTMLButtonElement>('[role=tab]')[0].click();
    await vi.advanceTimersByTimeAsync(300);
    expect(p.board).toHaveBeenCalledTimes(1);
    expect(document.querySelector('[role=tabpanel]:not([hidden])')?.textContent).toContain('Latest work');
    document.querySelector('dialog')!.close(); await run;
  } finally { vi.useRealTimers(); }
});

it('remembers events outside the overview and preserves the mounted message view on return', async () => {
  vi.useFakeTimers();
  try {
    const p = ports(); let refresh!: () => void;
    p.subscribe = callback => { refresh = callback; return vi.fn(); };
    const run = openProjectCoordination(p); await vi.advanceTimersByTimeAsync(0);
    const tabs = document.querySelectorAll<HTMLButtonElement>('[role=tab]');
    advancedTab().click(); const messages = document.querySelector<HTMLDetailsElement>('.coordination-connections')!;
    messages.open = true; messages.dispatchEvent(new Event('toggle'));
    vi.mocked(p.board).mockResolvedValue({ active: [{ id: 'new', title: 'New work', status: 'active' }], recentOutcomes: [] });
    refresh(); refresh(); await vi.advanceTimersByTimeAsync(1000);
    expect(p.board).toHaveBeenCalledTimes(1);
    tabs[0].click(); await vi.advanceTimersByTimeAsync(300);
    expect(p.board).toHaveBeenCalledTimes(2);
    expect(document.querySelector('[role=tabpanel]:not([hidden])')?.textContent).toContain('New work');
    advancedTab().click(); expect(document.querySelector('.coordination-connections')).toBe(messages);
    document.querySelector('dialog')!.close(); await run;
  } finally { vi.useRealTimers(); }
});

it('bounds refresh concurrency without starving a continuous event stream and disposes pending demand', async () => {
  vi.useFakeTimers();
  try {
    const p = ports(); let refresh!: () => void;
    const unsubscribe = vi.fn(); p.subscribe = callback => { refresh = callback; return unsubscribe; };
    const run = openProjectCoordination(p); await vi.advanceTimersByTimeAsync(0);
    let resolve!: (value: Awaited<ReturnType<typeof p.board>>) => void;
    vi.mocked(p.board).mockImplementationOnce(() => new Promise(r => { resolve = r; }));
    for (let i = 0; i < 10; i++) { refresh(); await vi.advanceTimersByTimeAsync(100); }
    expect(p.board).toHaveBeenCalledTimes(2); // One initial read plus one slow refresh.
    resolve({ active: [], recentOutcomes: [] }); await vi.advanceTimersByTimeAsync(0);
    await vi.advanceTimersByTimeAsync(300);
    expect(p.board).toHaveBeenCalledTimes(3); // All events during the read share one follow-up.
    refresh(); document.querySelector('dialog')!.close(); await run;
    await vi.advanceTimersByTimeAsync(1000); refresh(); await vi.advanceTimersByTimeAsync(1000);
    expect(p.board).toHaveBeenCalledTimes(3);
    expect(unsubscribe).toHaveBeenCalledTimes(1);
  } finally { vi.useRealTimers(); }
});

it('retains usable content and keyboard focus across background failures, retries and changed work', async () => {
  vi.useFakeTimers();
  try {
    const p = ports(); let refresh!: () => void;
    p.subscribe = callback => { refresh = callback; return vi.fn(); };
    const run = openProjectCoordination(p); await vi.advanceTimersByTimeAsync(0);
    const worker = document.querySelector<HTMLButtonElement>('[data-coordination-focus]')!;
    vi.mocked(p.board).mockResolvedValueOnce({
      active: [Object.assign({ id: 'work', conversationId: 'worker', title: '<unsafe>', status: 'active' as const }, { observedAt: 123 })],
      recentOutcomes: [{ id: 'done', title: 'Done', status: 'completed' }],
    });
    worker.focus(); refresh(); await vi.advanceTimersByTimeAsync(300);
    expect(document.activeElement).toBe(worker); // Identical facts do not replace DOM.
    const tabs = document.querySelector('[role=tablist]');
    vi.mocked(p.binding).mockRejectedValueOnce(new Error('temporarily offline'));
    refresh(); await vi.advanceTimersByTimeAsync(300);
    expect(document.querySelector('[role=tablist]')).toBe(tabs);
    expect(document.activeElement).toBe(worker);
    expect(document.body.textContent).toContain('temporarily offline');
    const retry = [...document.querySelectorAll('button')].find(button => button.textContent === 'projectCoordination.retry')!;
    retry.click(); await vi.advanceTimersByTimeAsync(0);
    expect(document.body.textContent).not.toContain('temporarily offline');
    vi.mocked(p.board).mockResolvedValue({ active: [{ id: 'work', conversationId: 'worker', title: 'Updated', status: 'active' }], recentOutcomes: [] });
    worker.focus(); refresh(); await vi.advanceTimersByTimeAsync(300);
    expect(document.activeElement?.getAttribute('data-coordination-focus')).toBe(worker.dataset.coordinationFocus);
    expect(document.body.textContent).toContain('Updated');
    document.querySelector('dialog')!.close(); await run;
  } finally { vi.useRealTimers(); }
});

it('creates an empty replacement explicitly instead of offering historical conversation binding', async () => {
  const p = ports();
  p.conversations = () => [{ id: 'old-worker', title: 'Old worker conversation' }];
  p.create = vi.fn(async () => ({ projectPath: '/project', conversationId: 'fresh', revision: 2,
    availability: 'available' as const, capabilities: { assign: false as const, sendMessage: false as const, steerSubagent: false as const } }));
  const run = openProjectCoordination(p); await rendered();
  expect(p.create).not.toHaveBeenCalled();
  expect(document.querySelector('.coordination-entry')?.textContent).not.toContain('Old worker conversation');
  const create = [...document.querySelectorAll('button')].find(button => button.textContent === 'projectCoordination.replace')!;
  advancedTab().click();
  create.click();
  expect(p.create).not.toHaveBeenCalled();
  const confirmation = document.querySelectorAll('dialog')[1];
  expect(confirmation.textContent).toContain('projectCoordination.replacement.impact');
  [...confirmation.querySelectorAll('button')].find(button => button.textContent === 'projectCoordination.replacement.confirm')!.click();
  await vi.waitFor(() => expect(p.create).toHaveBeenCalledWith('/project', 1));
  expect(p.bind).not.toHaveBeenCalled();
  document.querySelector('dialog')!.close(); await run;
});

const buttonNamed = (label: string, root: ParentNode = document) => [...root.querySelectorAll<HTMLButtonElement>('button')].find(button => button.textContent === label)!;
const advancedTab = () => [...document.querySelectorAll<HTMLButtonElement>('[role=tab]')].find(button => button.textContent === 'projectCoordination.controls')!;

it('keeps replacement in Manage, cancels safely, and fences a binding changed during confirmation', async () => {
  const p = ports(); p.create = vi.fn();
  const run = openProjectCoordination(p); await rendered();
  expect(document.querySelector('[role=tabpanel]:not([hidden])')?.textContent).not.toContain('projectCoordination.replace');
  advancedTab().click();
  buttonNamed('projectCoordination.replace').click();
  buttonNamed('projectCoordination.replacement.cancel').click();
  await vi.waitFor(() => expect(document.querySelectorAll('dialog')).toHaveLength(1));
  expect(p.create).not.toHaveBeenCalled();
  buttonNamed('projectCoordination.replace').click();
  const old = await p.binding('/project');
  vi.mocked(p.binding).mockResolvedValue({ ...old, revision: 2, conversationId: 'someone-else' });
  buttonNamed('projectCoordination.replacement.confirm').click();
  await vi.waitFor(() => expect(document.body.textContent).toContain('projectCoordination.replacement.changed'));
  expect(p.create).not.toHaveBeenCalled();
  expect(buttonNamed('projectCoordination.replace').disabled).toBe(true);
  document.querySelector('dialog')!.close(); await run;
});

it('reads replacement status after an uncertain response instead of repeating the write', async () => {
  const p = ports(); p.create = vi.fn(async () => { throw new Error('response lost'); });
  const run = openProjectCoordination(p); await rendered();
  advancedTab().click();
  buttonNamed('projectCoordination.replace').click(); buttonNamed('projectCoordination.replacement.confirm').click();
  await vi.waitFor(() => expect(document.body.textContent).toContain('response lost'));
  expect(p.create).toHaveBeenCalledTimes(1);
  buttonNamed('projectCoordination.retry').click();
  await vi.waitFor(() => expect(buttonNamed('projectCoordination.replace').disabled).toBe(false));
  expect(p.create).toHaveBeenCalledTimes(1); expect(p.bind).not.toHaveBeenCalled();
  expect(document.body.textContent).toContain('projectCoordination.context.unavailable');
  document.querySelector('dialog')!.close(); await run;
});

it('keeps authorization form drafts, disclosures and focus mounted during manual refresh', async () => {
  const p = ports(); p.currentConversationId = 'coord';
  p.dispatch = { recipients: () => [], humanTurns: () => [], commandId: () => 'command',
    list: vi.fn(async () => ({ assignments: [], olderCursor: null, newerCursor: null })) } as unknown as NonNullable<ProjectCoordinationPorts['dispatch']>;
  const run = openProjectCoordination(p); await rendered();
  advancedTab().click();
  const authorization = document.querySelector<HTMLDetailsElement>('.coordination-authorization')!;
  authorization.open = true; authorization.dispatchEvent(new Event('toggle'));
  const field = document.querySelector<HTMLInputElement>('input[name="brief"]')!;
  field.value = 'Keep this human draft'; field.focus();
  const disclosure = field.closest('details')!; disclosure.open = true;
  const tabs = document.querySelector('[role=tablist]');
  buttonNamed('projectCoordination.refresh').click();
  await vi.waitFor(() => expect(p.board).toHaveBeenCalledTimes(2));
  expect(document.querySelector('[role=tablist]')).toBe(tabs);
  expect(document.querySelector('input[name="brief"]')).toBe(field);
  expect(field.value).toBe('Keep this human draft'); expect(disclosure.open).toBe(true);
  expect(document.activeElement).toBe(field);
  document.querySelector('dialog')!.close(); await run;
});

it('pages an empty matching roster page without hiding its next-page action and includes assignment recipients', async () => {
  const p = ports();
  p.workerConversations = vi.fn(async (_path, cursor) => cursor
    ? { conversations: [{ conversationId: 'new-shell', title: 'Not yet started', turnCount: 0, coordinatorId: 'coord', folderId: null }], nextCursor: null, coverage: 'complete' as const }
    : { conversations: [], nextCursor: 'next-page', coverage: 'page' as const });
  const run = openProjectCoordination(p); await rendered();
  document.querySelectorAll<HTMLButtonElement>('[role=tab]')[1].click();
  await vi.waitFor(() => expect(p.workerConversations).toHaveBeenCalled());
  const panel = document.querySelector<HTMLElement>('[role=tabpanel]:not([hidden])')!;
  await vi.waitFor(() => expect(buttonNamed('projectCoordination.roster.more', panel)).not.toBeUndefined());
  expect(panel.textContent).toContain('<unsafe>'); // Board-only conversation remains reachable.
  buttonNamed('projectCoordination.roster.more', panel).click();
  await vi.waitFor(() => expect(p.workerConversations).toHaveBeenLastCalledWith('/project', 'next-page'));
  await vi.waitFor(() => expect(panel.textContent).toContain('Not yet started'));
  expect(panel.textContent).toContain('projectCoordination.shell.not_started');
  expect(panel.textContent).not.toContain('projectCoordination.graph.status.queued');
  document.querySelector('dialog')!.close(); await run;
});

it('keeps Overview and hidden Team reference disclosure and focus independent after refresh', async () => {
  vi.useFakeTimers();
  try {
    const p = ports(); let refresh!: () => void;
    p.conversations = () => [{ id: 'worker', title: 'Worker conversation' }];
    p.subscribe = callback => { refresh = callback; return vi.fn(); };
    const run = openProjectCoordination(p); await vi.advanceTimersByTimeAsync(0);
    const panels = document.querySelectorAll<HTMLElement>('[role=tabpanel]');
    const overview = panels[0], team = panels[1];
    const reference = overview.querySelector<HTMLDetailsElement>('article .coordination-reference details')!;
    const teamReference = team.querySelector<HTMLDetailsElement>('article details')!;
    reference.open = true;
    reference.querySelector('summary')!.focus();
    const focus = (document.activeElement as HTMLElement).dataset.coordinationFocus;
    expect(teamReference.open).toBe(false);
    vi.mocked(p.board).mockResolvedValue({ active: [{ id: 'work', conversationId: 'worker', title: 'Updated work', status: 'active' }], recentOutcomes: [] });
    refresh(); await vi.advanceTimersByTimeAsync(300);
    expect(overview.querySelector<HTMLDetailsElement>('article .coordination-reference details')!.open).toBe(true);
    expect(team.querySelector<HTMLDetailsElement>('article details')!.open).toBe(false);
    expect((document.activeElement as HTMLElement).dataset.coordinationFocus).toBe(focus);
    expect(overview.contains(document.activeElement)).toBe(true);
    document.querySelector('dialog')!.close(); await run;
  } finally { vi.useRealTimers(); }
});


it('shows binding failure and permits retry without waiting for an unrelated stuck work read', async () => {
  const p = ports();
  let oldWork!: (value: Awaited<ReturnType<typeof p.board>>) => void;
  vi.mocked(p.board).mockImplementationOnce(() => new Promise(resolve => { oldWork = resolve; }));
  vi.mocked(p.binding).mockRejectedValueOnce(Object.assign(new Error('HTTP 500'), { status: 500 }));
  const run = openProjectCoordination(p);
  try {
    await vi.waitFor(() => expect(document.body.textContent).toContain('HTTP 500'));
    const retry = [...document.querySelectorAll<HTMLButtonElement>('button')]
      .find(button => button.textContent === 'projectCoordination.retry')!;
    expect(retry).toBeDefined(); retry.click();
    await vi.waitFor(() => expect(document.body.textContent).toContain('projectCoordination.openCoordinator'));
    oldWork({ active: [{ id: 'stale', title: 'stale', status: 'active' }], recentOutcomes: [] });
    await Promise.resolve();
    expect(document.body.textContent).not.toContain('stale');
  } finally {
    document.querySelector('dialog')?.close(); oldWork?.(null); await run;
  }
});


it('settles a closed workspace while its abandoned binding ignores cancellation', async () => {
  const p = ports();
  let resolve!: (value: Awaited<ReturnType<typeof p.binding>>) => void;
  vi.mocked(p.binding).mockImplementationOnce(() => new Promise(done => { resolve = done; }));
  const run = openProjectCoordination(p);
  const signal = vi.mocked(p.binding).mock.calls[0][1]!;
  document.querySelector('dialog')!.close();
  await run;
  expect(signal.aborted).toBe(true);
  resolve({ projectPath: '/project', conversationId: 'stale', revision: 1, availability: 'available',
    capabilities: { assign: false, sendMessage: false, steerSubagent: false } });
  await Promise.resolve();
  expect(document.querySelector('dialog')).toBeNull();
  expect(p.navigate).not.toHaveBeenCalled();
});


it('withdraws the workspace after a binding permission denial, while keeping drafts mounted for recovery', async () => {
  const p = ports();
  const run = openProjectCoordination(p);
  try {
    await rendered();
    const entry = document.querySelector<HTMLElement>('.coordination-entry')!;
    const tabs = document.querySelector<HTMLElement>('[role="tablist"]')!;
    vi.mocked(p.binding).mockRejectedValueOnce(Object.assign(new Error('Forbidden'), { status: 403 }));
    [...document.querySelectorAll<HTMLButtonElement>('button')].find(button => button.textContent === 'projectCoordination.refresh')!.click();
    await vi.waitFor(() => expect(document.querySelector('.coordination-refresh-feedback')?.textContent).toContain('Forbidden'));
    expect(entry.hidden).toBe(true);
    expect(entry.inert).toBe(true);
    expect(tabs.closest<HTMLElement>('[hidden]')).not.toBeNull();
    const retry = [...document.querySelectorAll<HTMLButtonElement>('.coordination-refresh-feedback button')]
      .find(button => button.textContent === 'projectCoordination.retry')!;
    expect(document.activeElement).toBe(retry);
    retry.click();
    await vi.waitFor(() => expect(entry.hidden).toBe(false));
    expect(Boolean(entry.inert)).toBe(false);
    expect(document.querySelector('[role="tablist"]')).toBe(tabs);
    expect(document.querySelector('.coordination-refresh-feedback')?.textContent).not.toContain('Forbidden');
  } finally { document.querySelector('dialog')?.close(); await run; }
});


it('hides the previous Coordinator work until the new binding has its own board snapshot', async () => {
  const p = ports();
  const A = { projectPath: '/project', conversationId: 'coord-a', revision: 1, availability: 'available' as const,
    capabilities: { assign: false as const, sendMessage: false as const, steerSubagent: false as const } };
  const B = { ...A, conversationId: 'coord-b', revision: 2 };
  let bindingCalls = 0, boardCalls = 0, resolveOldBoard!: (value: Awaited<ReturnType<typeof p.board>>) => void;
  let resolveNewBoard!: (value: Awaited<ReturnType<typeof p.board>>) => void;
  p.binding = vi.fn(async () => (++bindingCalls === 1 ? A : B));
  p.board = vi.fn((): Promise<Awaited<ReturnType<typeof p.board>>> => {
    boardCalls++;
    if (boardCalls === 1) return Promise.resolve({ active: [{ id: 'work-a', conversationId: 'conv-a', title: 'A work', status: 'active' }], recentOutcomes: [] });
    if (boardCalls === 2) return new Promise(resolve => { resolveOldBoard = resolve; }); // pre-binding read
    return new Promise(resolve => { resolveNewBoard = resolve; });
  });
  const run = openProjectCoordination(p);
  try {
    await rendered();
    expect(document.body.textContent).toContain('A work');
    document.querySelector<HTMLButtonElement>('.coordination-workspace-heading button')!.click();
    await vi.waitFor(() => expect(bindingCalls).toBe(2));
    await vi.waitFor(() => expect(document.querySelector<HTMLElement>('.coordination-entry')?.hidden).toBe(true));
    expect(document.querySelector('.coordination-refresh-feedback')?.textContent).toContain('projectCoordination.loadingTasks');
    expect(document.querySelector<HTMLElement>('.coordination-entry')?.inert).toBe(true);
    resolveNewBoard({ active: [{ id: 'work-b', conversationId: 'conv-b', title: 'B work', status: 'active' }], recentOutcomes: [] });
    await vi.waitFor(() => expect(document.querySelector<HTMLElement>('.coordination-entry')?.hidden).toBe(false));
    const visible = document.querySelector<HTMLElement>('[role=tabpanel]:not([hidden])')!;
    expect(visible.textContent).toContain('B work');
    expect(visible.textContent).not.toContain('A work');
    resolveOldBoard({ active: [{ id: 'work-a', conversationId: 'conv-a', title: 'A work', status: 'active' }], recentOutcomes: [] });
    await new Promise(resolve => setTimeout(resolve, 0));
    expect(visible.textContent).toContain('B work');
    expect(visible.textContent).not.toContain('A work');
    const openB = [...visible.querySelectorAll<HTMLButtonElement>('button')]
      .find(button => button.dataset.coordinationFocus === 'work-open:work:work-b');
    openB!.click();
    expect(p.navigate).toHaveBeenCalledWith('conv-b');
    expect(p.navigate).not.toHaveBeenCalledWith('conv-a');
  } finally { document.querySelector('dialog')?.close(); await run; }
});

it('restores the same confirmed workspace and its mounted controls after a 401 retry', async () => {
  const p = ports();
  const run = openProjectCoordination(p);
  try {
    await rendered();
    const tabs = document.querySelector<HTMLElement>('[role=tablist]')!;
    const entry = document.querySelector<HTMLElement>('.coordination-entry')!;
    vi.mocked(p.binding).mockRejectedValueOnce(Object.assign(new Error('Forbidden'), { status: 403 }));
    document.querySelector<HTMLButtonElement>('.coordination-workspace-heading button')!.click();
    await vi.waitFor(() => expect(entry.hidden).toBe(true));
    document.querySelector<HTMLButtonElement>('.coordination-refresh-feedback button')!.click();
    await vi.waitFor(() => expect(entry.hidden).toBe(false));
    expect(document.querySelector('[role=tablist]')).toBe(tabs);
    expect(document.querySelector('.coordination-entry')).toBe(entry);
    expect(document.querySelector('[role=tabpanel]:not([hidden])')?.textContent).toContain('unsafe');
  } finally { document.querySelector('dialog')?.close(); await run; }
});

it('lazy-loads the project memory tab only when selected', async () => {
  const p = ports();
  const readMemory = vi.fn(async () => ({
    projectPath: '/project',
    initialized: true,
    boundCoordinatorConversationId: 'coord',
    counts: { active: 0, pendingReview: 0, inactive: 0, rules: 0, trash: 0, stale: 0 },
    manifest: {
      project_uid: 'proj_coord_test', project_name: 'project',
      git_mode: 'tracked' as const, revision: 1, content_digest: 'sha256:abc', updated_at: '2026-12-11T00:00:00Z',
    },
    state: {
      revision: 1, updated_at: '2026-12-11T00:00:00Z', updated_by: 'owner',
      objective: 'Keep portable memory', active_focus: [], open_threads: [], blockers: [],
      recent_milestones: [], compaction_snapshot: '',
    },
    rules: [],
    items: [],
    trashItems: [],
    staleAnchorsById: {},
  }));
  p.memory = {
    read: readMemory,
    mutate: vi.fn(),
    sync: vi.fn(),
    exportBundle: vi.fn(),
    importBundle: vi.fn(),
  };
  const run = openProjectCoordination(p);
  try {
    await rendered();
    expect(readMemory).not.toHaveBeenCalled();
    const memoryTab = [...document.querySelectorAll<HTMLButtonElement>('[role=tab]')]
      .find(button => button.textContent === 'projectCoordination.memory')!;
    expect(memoryTab).toBeTruthy();
    memoryTab.click();
    await vi.waitFor(() => expect(readMemory).toHaveBeenCalledWith('/project', expect.any(AbortSignal)));
    expect(document.querySelector('[role=tabpanel]:not([hidden])')?.textContent).toContain('proj_coord_test');
  } finally { document.querySelector('dialog')?.close(); await run; }
});
