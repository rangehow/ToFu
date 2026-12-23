// @vitest-environment jsdom
import { expect, it, vi } from 'vitest';
import { createProjectCoordinationSurface } from './project-coordination-surface';
import type { ProjectCoordinationPorts } from './project-coordination';
import type { CoordinatorProgressBoard, CoordinatorProgressState, CoordinatorReportState } from '../api/project-coordination.generated';
import type { CoordinationSummary } from '../api/endpoint-registry/project';
const locale = vi.hoisted(() => ({ language: 'en' }));
vi.mock('../i18n', () => ({ t: (key: string) => (locale.language === 'en' ? key : `${locale.language}:${key}`) }));
const BOARD: CoordinatorProgressBoard = { revision: 3, updatedAt: Date.UTC(2026, 10, 2, 8, 30), summary: 'Folder fix verified; trip research underway.',
  tasks: [{ title: 'Fix folder creation', status: 'completed', progress: 'Merged and verified.' },
    { title: 'Research New Year homestays', status: 'in_progress', progress: 'Comparing four platforms.' }] };
function progressState(board: CoordinatorProgressBoard | null = BOARD, revision = 4): CoordinatorProgressState {
  return { projectPath: '/project', conversationId: 'leader', bindingRevision: revision, board };
}
function fixture(
  mode?: 'sidebar' | 'canvas',
  owner?: (path: string) => { kind: 'router' | 'watchdog' | 'project'; folderName?: string },
  summary?: () => Promise<CoordinationSummary>,
) {
  const sidebar = document.createElement('div'), canvas = document.createElement('div');
  document.body.replaceChildren(sidebar, canvas);
  let current = 'leader', path = '/project';
  let wake: (reason?: 'reconnect') => void = () => {};
  const unsubscribe = vi.fn(), details = vi.fn(), history = vi.fn(), create = vi.fn();
  const ports: ProjectCoordinationPorts = {
    path, currentConversationId: current, currentPath: () => path, currentConversation: () => current,
    binding: vi.fn(async () => ({ projectPath: path, conversationId: 'leader', revision: 4,
      availability: 'available' as const, capabilities: { assign: false as const, sendMessage: false as const, steerSubagent: false } })),
    board: vi.fn(async () => ({ active: [], recentOutcomes: [] })),
    progress: { read: vi.fn(async () => progressState()) },
    ...(summary ? { summary } : {}),
    conversations: () => [{ id: 'worker', title: 'Worker', turnCount: 2, coordinatorId: 'leader' }],
    bind: vi.fn(), navigate: vi.fn(), openEvidence: vi.fn(), subscribe: fn => { wake = fn; return unsubscribe; },
  };
  const surface = createProjectCoordinationSurface({ sidebar, canvas, mode, owner, scope: () => ({ ...ports, path, currentConversationId: current }),
    sidebarPath: () => path, details, history, create });
  return { surface, sidebar, canvas, ports, details, history, create, unsubscribe, wake: (reason?: 'reconnect') => wake(reason),
    conversation: (id: string) => { current = id; }, path: (value: string) => { path = value; } };
}

it('copies a project Coordinator ID and preserves it for manual copying if the clipboard fails', async () => {
  const writeText = vi.fn(async (_value: string) => {});
  const original = Object.getOwnPropertyDescriptor(navigator, 'clipboard');
  Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText } });
  const f = fixture('sidebar');
  try {
    await f.surface.refresh();
    const copy = f.sidebar.querySelector<HTMLButtonElement>('[data-coordination-focus="copy-coordinator-id"]')!;
    expect(copy).not.toBeNull();
    expect(copy.getAttribute('aria-label')).toBe('sidebar.copyConvId');
    copy.dispatchEvent(new KeyboardEvent('keydown', { key: ' ', bubbles: true }));
    copy.click();
    await vi.waitFor(() => expect(writeText).toHaveBeenCalledWith('leader'));
    expect(f.ports.navigate).not.toHaveBeenCalled();
    expect(f.create).not.toHaveBeenCalled();
    await vi.waitFor(() => expect(copy.disabled).toBe(false));
    writeText.mockRejectedValueOnce(new Error('permission denied'));
    copy.click();
    await vi.waitFor(() => expect(document.querySelector('.ui-toast--warning')?.textContent).toContain('leader'));
    expect(document.querySelector('.ui-toast--warning')?.textContent).toContain('projectCoordination.referenceCopyFailed');
    expect(f.ports.navigate).not.toHaveBeenCalled();
  } finally {
    f.surface.destroy();
    if (original) Object.defineProperty(navigator, 'clipboard', original);
    else Reflect.deleteProperty(navigator, 'clipboard');
  }
});

it('opens the sidebar Coordinator as soon as its binding resolves while details are stalled', async () => {
  const f = fixture('sidebar');
  let finish!: (value: CoordinatorProgressState) => void;
  vi.mocked(f.ports.progress!.read).mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
  const flight = f.surface.refresh();
  try {
    await vi.waitFor(() => expect(f.sidebar.querySelector('[role="button"]')?.getAttribute('data-coordinator-id')).toBe('leader'));
    const row = f.sidebar.querySelector<HTMLElement>('.coordination-leader')!;
    expect(row.getAttribute('aria-busy')).toBeNull();
    row.click();
    expect(f.ports.navigate).toHaveBeenCalledWith('leader');
    expect(f.canvas.childElementCount).toBe(0);
  } finally { f.surface.destroy(); finish(progressState()); await flight; }
});

it('exposes binding failure and retry without waiting for a stalled work board', async () => {
  const f = fixture('sidebar');
  let finish!: (value: CoordinatorProgressState) => void;
  vi.mocked(f.ports.binding).mockRejectedValueOnce(new Error('offline'));
  vi.mocked(f.ports.progress!.read).mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
  const flight = f.surface.refresh();
  try {
    await vi.waitFor(() => expect(f.sidebar.querySelector('.coordination-read-error')).not.toBeNull());
    expect(f.sidebar.querySelector('[aria-busy="true"]')).toBeNull();
    f.sidebar.querySelector<HTMLButtonElement>('.coordination-read-error button')!.click();
    await vi.waitFor(() => expect(f.sidebar.querySelector('[role="button"]')).not.toBeNull());
    expect(f.ports.binding).toHaveBeenCalledTimes(2);
  } finally { f.surface.destroy(); finish(progressState()); await flight; }
});

it.each(['online', 'visible'])('recovers a failed binding when the browser becomes %s, without polling', async event => {
  const f = fixture('sidebar');
  vi.mocked(f.ports.binding).mockRejectedValueOnce(new Error('offline'));
  try {
    await f.surface.refresh();
    expect(f.sidebar.querySelector('.coordination-read-error')).not.toBeNull();
    await f.surface.refresh();
    expect(f.ports.binding).toHaveBeenCalledTimes(1);
    if (event === 'online') window.dispatchEvent(new Event('online'));
    else {
      const visibility = vi.spyOn(document, 'visibilityState', 'get');
      visibility.mockReturnValue('hidden');
      document.dispatchEvent(new Event('visibilitychange'));
      expect(f.ports.binding).toHaveBeenCalledTimes(1);
      visibility.mockRestore();
      document.dispatchEvent(new Event('visibilitychange'));
    }
    await vi.waitFor(() => expect(f.sidebar.querySelector('[role="button"]')).not.toBeNull());
    expect(f.sidebar.querySelector('.coordination-read-error')).toBeNull();
    expect(f.ports.binding).toHaveBeenCalledTimes(2);
    window.dispatchEvent(new Event('online'));
    document.dispatchEvent(new Event('visibilitychange'));
    expect(f.ports.binding).toHaveBeenCalledTimes(2);
  } finally { f.surface.destroy(); }
  window.dispatchEvent(new Event('online'));
  document.dispatchEvent(new Event('visibilitychange'));
  expect(f.ports.binding).toHaveBeenCalledTimes(2);
});

it('retries a timed-out first binding read on the shared revalidation, once per signal and never without a failure', async () => {
  const f = fixture('sidebar');
  const warning = vi.spyOn(console, 'warn').mockImplementation(() => {});
  vi.mocked(f.ports.binding).mockRejectedValueOnce(Object.assign(new Error('timed out'), { code: 'timeout', status: 0 }));
  try {
    await f.surface.refresh();
    expect(f.sidebar.textContent).toContain('err.k.timeout.chip');
    // The shared revalidation and this surface's own listener hear one visibility signal.
    f.surface.recover();
    document.dispatchEvent(new Event('visibilitychange'));
    await vi.waitFor(() => expect(f.sidebar.querySelector('[role="button"]')).not.toBeNull());
    expect(f.sidebar.querySelector('.coordination-read-error')).toBeNull();
    await f.surface.refresh();
    expect(f.ports.binding).toHaveBeenCalledTimes(2);
    f.surface.recover();
    await f.surface.refresh();
    expect(f.ports.binding).toHaveBeenCalledTimes(2);
  } finally { f.surface.destroy(); warning.mockRestore(); }
  f.surface.recover();
  expect(f.ports.binding).toHaveBeenCalledTimes(2);
});

it('keeps a failed recovery explicit without spinning retries and reports a safe request witness', async () => {
  const f = fixture('sidebar');
  const warning = vi.spyOn(console, 'warn').mockImplementation(() => {});
  vi.mocked(f.ports.binding).mockRejectedValue(Object.assign(new Error('private transport details'), {
    code: 'timeout', status: 0, requestId: 'binding-request-17', body: { secret: 'must-not-log' },
  }));
  try {
    await f.surface.refresh();
    expect(f.sidebar.textContent).toContain('err.k.timeout.chip');
    expect(f.sidebar.textContent).not.toContain('private transport details');
    expect(warning).toHaveBeenCalledWith('[ProjectCoordination] Binding read failed: code=timeout status=0 requestId=binding-request-17');
    window.dispatchEvent(new Event('online'));
    await vi.waitFor(() => expect(warning).toHaveBeenCalledTimes(2));
    await f.surface.refresh();
    expect(f.ports.binding).toHaveBeenCalledTimes(2);
    expect(f.sidebar.querySelector('.coordination-read-error')).not.toBeNull();
    expect(f.sidebar.querySelector('[role="button"]')).toBeNull();
    expect(JSON.stringify(warning.mock.calls)).not.toContain('must-not-log');
  } finally { f.surface.destroy(); warning.mockRestore(); }
});

it('clears a recovered binding warning before optional detail reads finish', async () => {
  const f = fixture('sidebar');
  let finish!: (value: CoordinatorProgressState) => void;
  try {
    await f.surface.refresh();
    vi.mocked(f.ports.binding).mockRejectedValueOnce(new Error('offline'));
    await f.surface.refresh(true);
    expect(f.sidebar.querySelector('.coordination-read-error')).not.toBeNull();
    vi.mocked(f.ports.progress!.read).mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
    const retry = f.surface.refresh(true);
    await vi.waitFor(() => expect(f.ports.binding).toHaveBeenCalledTimes(3));
    await vi.waitFor(() => expect(f.sidebar.querySelector('.coordination-read-error')).toBeNull());
    f.sidebar.querySelector<HTMLElement>('[role="button"]')!.click();
    expect(f.ports.navigate).toHaveBeenCalledWith('leader');
    finish(progressState()); await retry;
  } finally { f.surface.destroy(); finish?.(progressState()); }
});

it('loads a new project without waiting for the previous binding and fences its late response', async () => {
  const f = fixture('sidebar');
  let finish!: (value: Awaited<ReturnType<ProjectCoordinationPorts['binding']>>) => void;
  const oldBinding = await f.ports.binding('/project');
  vi.mocked(f.ports.binding).mockClear().mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
  const first = f.surface.refresh();
  await Promise.resolve();
  f.path('/other');
  vi.mocked(f.ports.binding).mockResolvedValue({ ...oldBinding, projectPath: '/other', conversationId: 'other-leader' });
  await f.surface.refresh();
  try {
    expect(vi.mocked(f.ports.binding).mock.calls[0][1]?.aborted).toBe(true);
    expect(f.sidebar.querySelector('[role="button"]')?.getAttribute('data-coordinator-id')).toBe('other-leader');
    finish(oldBinding); await first;
    expect(f.sidebar.querySelector('[data-coordinator-id]')?.getAttribute('data-coordinator-id')).toBe('other-leader');
  } finally { f.surface.destroy(); finish(oldBinding); await first; }
});

it('keeps the resolved sidebar row usable through conversation switches and cancels reads on teardown', async () => {
  const f = fixture('sidebar'); await f.surface.refresh();
  const row = f.sidebar.querySelector<HTMLElement>('.coordination-leader')!;
  let finish!: (value: Awaited<ReturnType<ProjectCoordinationPorts['binding']>>) => void;
  const binding = await f.ports.binding('/project');
  vi.mocked(f.ports.binding).mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
  f.conversation('ordinary'); const flight = f.surface.refresh();
  expect(f.sidebar.querySelector('.coordination-leader')).toBe(row);
  row.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter' }));
  expect(f.ports.navigate).toHaveBeenCalledWith('leader');
  const signal = vi.mocked(f.ports.binding).mock.lastCall![1]!;
  expect(signal.aborted).toBe(false);
  f.surface.destroy();
  expect(signal.aborted).toBe(true);
  finish(binding); await flight;
  expect(f.sidebar.childElementCount).toBe(0);
});

function reportState(turnId = 'report-A', unread = true): CoordinatorReportState {
  return { projectPath: '/project', conversationId: 'leader', bindingRevision: 4, unread,
    latest: { turnId, ordinal: turnId === 'report-A' ? 1 : 2, createdAt: 1,
      title: `Delivered ${turnId}`, kind: 'delivery', content: 'The fix is merged.' } };
}

it('previews an unread message in the sidebar without reading it there', async () => {
  const f = fixture('sidebar'), read = vi.fn(async () => reportState()), markRead = vi.fn();
  f.ports.reports = { read, markRead }; await f.surface.refresh();
  expect(f.sidebar.querySelector('[data-unread="true"]')?.textContent).toContain('Delivered report-A');
  expect(f.sidebar.querySelector('.coordination-leader-unread')?.getAttribute('aria-label')).toBe('projectCoordination.report.unread');
  read.mockRejectedValueOnce(new Error('offline'));
  await f.surface.refresh(true);
  expect(f.sidebar.querySelector('[data-unread="true"]')).not.toBeNull();
  expect(markRead).not.toHaveBeenCalled();
  // A stale cached report cannot follow a replacement binding.
  vi.mocked(f.ports.binding).mockResolvedValue({ ...(await f.ports.binding('/project'))!, revision: 5 });
  read.mockRejectedValueOnce(new Error('offline'));
  await f.surface.refresh(true);
  expect(f.sidebar.querySelector('[data-unread="true"]')).toBeNull(); f.surface.destroy();
});

it('reads the exact latest message when the Coordinator chat is open and visible, like a messaging app', async () => {
  const f = fixture(); let state = reportState();
  const markRead = vi.fn(async (request: { turnId: string }) => { state = reportState(request.turnId, false); return state; });
  f.ports.reports = { read: vi.fn(async () => state), markRead };
  await f.surface.refresh();
  expect(markRead).toHaveBeenCalledWith({ path: '/project', conversationId: 'leader', bindingRevision: 4, turnId: 'report-A' });
  await vi.waitFor(() => expect(f.sidebar.querySelector('[data-unread="true"]')).toBeNull());
  // A newer message arriving while the chat stays open is read on its own Turn ID.
  state = reportState('report-B'); f.wake();
  await vi.waitFor(() => expect(markRead).toHaveBeenLastCalledWith(expect.objectContaining({ turnId: 'report-B' })));
  expect(markRead).toHaveBeenCalledTimes(2);
  // Reading never happens from another conversation of the project.
  state = reportState('report-C'); f.conversation('ordinary'); await f.surface.refresh();
  expect(markRead).toHaveBeenCalledTimes(2);
  f.surface.destroy();
});

it('never reads a report while the Coordinator chat is mounted but not rendered', async () => {
  const f = fixture(); const state = reportState();
  const markRead = vi.fn(async () => reportState('report-A', false));
  f.ports.reports = { read: vi.fn(async () => state), markRead };
  let rendered = false;
  Object.defineProperty(f.canvas, 'checkVisibility', { configurable: true, value: () => rendered });
  try {
    await f.surface.refresh();
    expect(markRead).not.toHaveBeenCalled();
    rendered = true;
    document.dispatchEvent(new Event('visibilitychange'));
    expect(markRead).toHaveBeenCalledTimes(1);
  } finally { f.surface.destroy(); }
});

it('waits for a hidden tab to become visible before reading and retries a failed read', async () => {
  const f = fixture(); const state = reportState();
  const markRead = vi.fn().mockRejectedValueOnce(new Error('offline')).mockResolvedValue(reportState('report-A', false));
  f.ports.reports = { read: vi.fn(async () => state), markRead };
  const visibility = vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('hidden');
  try {
    await f.surface.refresh();
    expect(markRead).not.toHaveBeenCalled();
    visibility.mockReturnValue('visible');
    document.dispatchEvent(new Event('visibilitychange'));
    expect(markRead).toHaveBeenCalledTimes(1);
    await new Promise(resolve => setTimeout(resolve, 0));
    document.dispatchEvent(new Event('visibilitychange'));
    await vi.waitFor(() => expect(markRead).toHaveBeenCalledTimes(2));
  } finally { visibility.mockRestore(); f.surface.destroy(); }
});

it('pins only the task board atop the Coordinator chat: no sessions, references, graphs or usage', async () => {
  const f = fixture(); await f.surface.refresh();
  expect(f.sidebar.querySelector('[data-coordinator-id]')?.getAttribute('data-coordinator-id')).toBe('leader');
  const card = f.canvas.querySelector<HTMLDetailsElement>('.coordinator-progress')!;
  expect(f.canvas.firstElementChild).toBe(card);
  // Folded to its one-line head by default: the sidebar already lists the work.
  expect(card.open).toBe(false);
  expect(card.querySelector('.coordinator-progress-summary')?.textContent).toBe(BOARD.summary);
  card.open = true; card.dispatchEvent(new Event('toggle'));
  const finishedFold = card.querySelector<HTMLDetailsElement>('.coordinator-progress-finished')!;
  finishedFold.open = true; finishedFold.dispatchEvent(new Event('toggle'));
  expect([...card.querySelectorAll('.coordinator-progress-task-title')].map(node => node.textContent))
    .toEqual(['Research New Year homestays', 'Fix folder creation']);
  for (const retired of ['.coordination-work-list', '.coordination-topology', '.coordination-reference',
    '.coordinator-budget', '.coordinator-plan', '.coordination-report']) expect(f.canvas.querySelector(retired)).toBeNull();
  expect(f.ports.board).not.toHaveBeenCalled();
  // The sidebar summarizes the board and retains its diagnostic copy action.
  const row = f.sidebar.querySelector<HTMLElement>('.coordination-leader')!;
  expect([...row.querySelectorAll('button')].map(button => button.getAttribute('aria-label'))).toEqual(['sidebar.copyConvId']);
  expect(row.querySelector('.coordination-leader-meta')?.textContent).toBe('coordinatorProgress.sidebar.active');
  expect(row.title).toContain(BOARD.summary);
  row.click();
  expect(f.details).not.toHaveBeenCalled();
  expect(f.ports.navigate).toHaveBeenCalledWith('leader');
  f.conversation('ordinary'); await f.surface.refresh();
  expect(f.canvas.childElementCount).toBe(0);
  f.conversation('worker'); await f.surface.refresh();
  expect(f.canvas.textContent).toContain('returnCoordinator');
  f.canvas.querySelector('button')!.click(); expect(f.ports.navigate).toHaveBeenCalledWith('leader');
  f.surface.destroy();
});

it('keeps fold state and focus across live board updates and opens the task history only explicitly', async () => {
  const f = fixture(); await f.surface.refresh();
  const card = f.canvas.querySelector<HTMLDetailsElement>('.coordinator-progress')!;
  card.open = true; card.dispatchEvent(new Event('toggle'));
  const finished = f.canvas.querySelector<HTMLDetailsElement>('.coordinator-progress-finished')!;
  finished.open = true; finished.dispatchEvent(new Event('toggle'));
  const open = [...f.canvas.querySelectorAll('button')].find(button => button.textContent === 'coordinatorProgress.history')!;
  open.focus();
  vi.mocked(f.ports.progress!.read).mockResolvedValue(progressState({ ...BOARD, revision: 4, summary: 'Research done.',
    tasks: BOARD.tasks.map(task => ({ ...task, status: 'completed' as const })) }));
  f.wake();
  await vi.waitFor(() => expect(f.canvas.querySelector('.coordinator-progress-summary')?.textContent).toBe('Research done.'));
  // A live update repaints the same card in place.
  expect(f.canvas.querySelector('.coordinator-progress')).toBe(card);
  expect(f.canvas.querySelector<HTMLDetailsElement>('.coordinator-progress')?.open).toBe(true);
  expect(f.canvas.querySelector<HTMLDetailsElement>('.coordinator-progress-finished')?.open).toBe(true);
  expect(document.activeElement?.textContent).toBe('coordinatorProgress.history');
  expect(f.sidebar.querySelector('.coordination-leader-meta')?.textContent).toBe('coordinatorProgress.sidebar.allDone');
  (document.activeElement as HTMLButtonElement).click();
  expect(f.history).toHaveBeenCalledWith(expect.objectContaining({ path: '/project' }), expect.anything());
  // The board's button is the history, never the project workspace (still the sidebar's setup).
  expect(f.details).not.toHaveBeenCalled();
  expect(f.ports.navigate).not.toHaveBeenCalled();
  // An open history hears each newer board revision of this chat once, until it unsubscribes.
  const changed = vi.fn();
  const unsubscribe = f.history.mock.calls[0][1].subscribe(changed);
  vi.mocked(f.ports.progress!.read).mockResolvedValue(progressState({ ...BOARD, revision: 5, summary: 'Notes written.' }));
  f.wake();
  await vi.waitFor(() => expect(f.canvas.querySelector('.coordinator-progress-summary')?.textContent).toBe('Notes written.'));
  expect(changed).toHaveBeenCalledOnce();
  f.wake(); await vi.waitFor(() => expect(f.ports.progress!.read).toHaveBeenCalledTimes(4));
  await Promise.resolve();
  expect(changed).toHaveBeenCalledOnce();
  unsubscribe();
  vi.mocked(f.ports.progress!.read).mockResolvedValue(progressState({ ...BOARD, revision: 6, summary: 'Closed.' }));
  f.wake();
  await vi.waitFor(() => expect(f.canvas.querySelector('.coordinator-progress-summary')?.textContent).toBe('Closed.'));
  expect(changed).toHaveBeenCalledOnce();
  f.surface.destroy();
});

it('shows the board in its display translation once the server attaches one, in the chat and the sidebar tooltip', async () => {
  const f = fixture('sidebar'), chat = fixture('canvas');
  for (const surface of [f, chat]) {
    await surface.surface.refresh();
    vi.mocked(surface.ports.progress!.read).mockResolvedValue({ ...progressState(), translation: { target: 'Chinese', texts: [
      { source: BOARD.summary, text: '文件夹修复已验证；正在调研行程。' },
      { source: 'Research New Year homestays', text: '调研新年民宿' }] } });
    surface.wake();
  }
  await vi.waitFor(() => expect(chat.canvas.querySelector('.coordinator-progress-summary')?.textContent)
    .toBe('文件夹修复已验证；正在调研行程。'));
  const chatCard = chat.canvas.querySelector<HTMLDetailsElement>('.coordinator-progress')!;
  chatCard.open = true; chatCard.dispatchEvent(new Event('toggle'));
  const finishedFold = chat.canvas.querySelector<HTMLDetailsElement>('.coordinator-progress-finished')!;
  finishedFold.open = true; finishedFold.dispatchEvent(new Event('toggle'));
  expect([...chat.canvas.querySelectorAll('.coordinator-progress-task-title')].map(node => node.textContent))
    .toEqual(['调研新年民宿', 'Fix folder creation']);
  await vi.waitFor(() => expect(f.sidebar.querySelector<HTMLElement>('.coordination-leader')?.title)
    .toBe('projectCoordination.openCoordinator · 文件夹修复已验证；正在调研行程。'));
  f.surface.destroy(); chat.surface.destroy();
});

it("shows an empty or unavailable board explicitly and never a previous binding's board", async () => {
  const f = fixture();
  vi.mocked(f.ports.progress!.read).mockResolvedValue(progressState(null));
  await f.surface.refresh();
  expect(f.canvas.querySelector('.coordinator-progress')?.getAttribute('data-state')).toBe('empty');
  expect(f.sidebar.querySelector('.coordination-leader-meta')?.textContent).toBe('projectCoordination.sidebarIdle');
  vi.mocked(f.ports.progress!.read).mockResolvedValue(progressState(BOARD, 3));
  await f.surface.refresh(true);
  expect(f.canvas.querySelector('.coordinator-progress')?.getAttribute('data-state')).toBe('unavailable');
  vi.mocked(f.ports.progress!.read).mockRejectedValueOnce(new Error('offline'));
  await f.surface.refresh(true);
  expect(f.canvas.querySelector('.coordinator-progress')?.getAttribute('data-state')).toBe('unavailable');
  expect(f.sidebar.querySelector('.coordination-leader-meta')?.textContent).toBe('projectCoordination.boardUnavailable');
  vi.mocked(f.ports.progress!.read).mockResolvedValue(progressState());
  const unavailableCard = f.canvas.querySelector<HTMLDetailsElement>('.coordinator-progress')!;
  unavailableCard.open = true; unavailableCard.dispatchEvent(new Event('toggle'));
  [...f.canvas.querySelectorAll('button')].find(button => button.textContent === 'projectCoordination.retry')!.click();
  await vi.waitFor(() => expect(f.canvas.querySelector('.coordinator-progress')?.getAttribute('data-state')).toBe('board'));
  f.surface.destroy();
});
it('re-reads the board when its Coordinator conversation shows a newer progress write, without a push or navigation', async () => {
  const f = fixture(), sidebar = fixture('sidebar');
  await f.surface.refresh(); await sidebar.surface.refresh();
  const card = f.canvas.querySelector('.coordinator-progress');
  const seen = (change: Partial<{ conversationId: string; bindingRevision: number; revision: number }>) => {
    const progress = { projectPath: '/project', conversationId: 'leader', bindingRevision: 4, revision: 4, ...change };
    f.surface.observeProgress(progress); sidebar.surface.observeProgress(progress);
  };
  // Writes already shown, older ones and another binding's never read.
  for (const change of [{ revision: 3 }, { revision: 1 }, { conversationId: 'replaced' }, { bindingRevision: 3 }]) seen(change);
  await Promise.resolve();
  expect(f.ports.progress!.read).toHaveBeenCalledTimes(1);
  expect(sidebar.ports.progress!.read).toHaveBeenCalledTimes(1);
  for (const surface of [f, sidebar]) vi.mocked(surface.ports.progress!.read).mockResolvedValue(progressState({
    ...BOARD, revision: 4, summary: 'Research done.', tasks: BOARD.tasks.map(task => ({ ...task, status: 'completed' as const })) }));
  seen({});
  await vi.waitFor(() => expect(f.canvas.querySelector('.coordinator-progress-summary')?.textContent).toBe('Research done.'));
  expect(f.canvas.querySelector('.coordinator-progress')).toBe(card);
  await vi.waitFor(() => expect(sidebar.sidebar.querySelector('.coordination-leader-meta')?.textContent)
    .toBe('coordinatorProgress.sidebar.allDone'));
  // The same write seen again (its round re-rendering) reads nothing more.
  seen({});
  await Promise.resolve();
  expect(f.ports.progress!.read).toHaveBeenCalledTimes(2);
  // A failed re-read is not retried by repeats of the write that requested it.
  vi.mocked(f.ports.progress!.read).mockRejectedValue(new Error('offline'));
  seen({ revision: 5 });
  await vi.waitFor(() => expect(f.canvas.querySelector('.coordinator-progress')?.getAttribute('data-state')).toBe('unavailable'));
  seen({ revision: 5 });
  await Promise.resolve();
  expect(f.ports.progress!.read).toHaveBeenCalledTimes(3);
  f.surface.destroy(); sidebar.surface.destroy();
});

it('offers explicit setup without a mutation and never navigates an unavailable binding', async () => {
  const f = fixture();
  vi.mocked(f.ports.binding).mockResolvedValue({ projectPath: '/project', conversationId: 'removed', revision: 5, availability: 'unavailable', capabilities: { assign: false, sendMessage: false, steerSubagent: false } });
  await f.surface.refresh();
  const setup = [...f.sidebar.querySelectorAll('button')].find(button => button.textContent === 'projectCoordination.setup')!;
  setup.click();
  expect(f.details).toHaveBeenCalledOnce(); expect(f.ports.navigate).not.toHaveBeenCalled(); expect(f.ports.bind).not.toHaveBeenCalled();
  expect(f.history).not.toHaveBeenCalled();
  expect(f.sidebar.textContent).toContain('projectCoordination.unavailable'); f.surface.destroy();
});
it('coalesces in-flight push reads, waits for all reads after failure, and fences disposal', async () => {
  const f = fixture(); let resolve!: (value: CoordinatorProgressState) => void;
  vi.mocked(f.ports.progress!.read).mockImplementationOnce(() => new Promise(done => { resolve = done; }));
  vi.mocked(f.ports.binding).mockRejectedValueOnce(new Error('offline'));
  const flight = f.surface.refresh(); await Promise.resolve();
  f.wake(); f.wake();
  expect(f.ports.progress!.read).toHaveBeenCalledTimes(1);
  expect(f.ports.binding).toHaveBeenCalledTimes(1);
  f.surface.destroy(); resolve(progressState()); await flight;
  expect(f.ports.progress!.read).toHaveBeenCalledTimes(1); expect(f.canvas.childElementCount).toBe(0); expect(f.unsubscribe).toHaveBeenCalledOnce();
  expect(f.ports.board).not.toHaveBeenCalled();
});
it('fences a previous project response and refreshes the new scope once', async () => {
  const f = fixture(); let resolve!: (value: CoordinatorProgressState) => void;
  vi.mocked(f.ports.progress!.read).mockImplementationOnce(() => new Promise(done => { resolve = done; }));
  const flight = f.surface.refresh(); f.path('/other'); void f.surface.refresh();
  /* The stale identity is gone, but the row itself stays: only its identity
   * is withdrawn until the new scope's binding read settles. */
  expect(f.sidebar.childElementCount).toBe(1);
  expect(f.sidebar.querySelector('[data-coordinator-id="leader"]')).toBeNull();
  expect(f.sidebar.querySelector('.coordination-leader')?.getAttribute('aria-busy')).toBe('true');
  resolve(progressState()); await flight;
  await vi.waitFor(() => expect(f.ports.binding).toHaveBeenCalledTimes(2));
  expect(f.ports.binding).toHaveBeenLastCalledWith('/other', expect.any(AbortSignal)); f.surface.destroy();
});

it('does not tear down the sidebar coordinator row when switching conversations in one project', async () => {
  const f = fixture(); await f.surface.refresh();
  /* The row must stay mounted through the refresh cycle — the bug was that a
   * same-project conversation switch cleared the container and left it empty
   * until the async read resolved, so the conversation list shifted up and
   * back down on every click. Assert the row never disappears mid-refresh. */
  expect(f.sidebar.querySelector('[data-coordinator-id]')).not.toBeNull();
  const heightBefore = f.sidebar.childElementCount;
  f.conversation('worker');
  const pending = f.surface.refresh();
  // The Coordinator's task board never follows into a worker chat.
  expect(f.canvas.querySelector('.coordinator-progress')).toBeNull();
  expect(f.sidebar.querySelector('[data-coordinator-id]')).not.toBeNull();
  expect(f.sidebar.childElementCount).toBe(heightBefore);
  await pending;
  expect(f.sidebar.querySelector('[data-coordinator-id]')?.getAttribute('data-coordinator-id')).toBe('leader');
  expect(f.sidebar.childElementCount).toBe(heightBefore);
  f.conversation('ordinary'); await f.surface.refresh();
  expect(f.sidebar.querySelector('[data-coordinator-id]')).not.toBeNull();
  expect(f.sidebar.childElementCount).toBe(heightBefore);
  f.surface.destroy();
});
it('keeps folder navigation separate from the active conversation canvas', async () => {
  const f = fixture(); await f.surface.refresh();
  const otherSidebar = document.createElement('div'), unusedCanvas = document.createElement('div');
  const other = createProjectCoordinationSurface({ sidebar: otherSidebar, canvas: unusedCanvas, mode: 'sidebar',
    scope: () => ({ ...f.ports, path: '/other', currentPath: () => '/other', currentConversationId: '', currentConversation: () => '',
      binding: async () => ({ projectPath: '/other', conversationId: 'other-leader', revision: 1, availability: 'available', capabilities: { assign: false, sendMessage: false, steerSubagent: false } }) }),
    sidebarPath: () => '/other', details: vi.fn(), history: vi.fn(), create: vi.fn() });
  await other.refresh();
  expect(otherSidebar.querySelector('[data-coordinator-id]')?.getAttribute('data-coordinator-id')).toBe('other-leader');
  expect(unusedCanvas.childElementCount).toBe(0);
  expect(f.canvas.querySelector('.coordinator-progress')).not.toBeNull();
  other.destroy(); f.surface.destroy();
});

it('paints the coordinator row synchronously on a folder switch and reuses the cached binding', async () => {
  const f = fixture(); await f.surface.refresh();
  expect(f.sidebar.querySelector('[data-coordinator-id="leader"]')).not.toBeNull();
  /* A folder switch used to clear the container and wait for the binding
   * read, so the row appeared late and pushed the list down. The shell must
   * be in the DOM on the first frame of the new scope. */
  f.path('/other');
  const pending = f.surface.refresh();
  const row = f.sidebar.querySelector<HTMLElement>('.coordination-leader')!;
  expect(row).not.toBeNull();
  expect(row.getAttribute('aria-busy')).toBe('true');
  expect(row.dataset.coordinatorId).toBe('');
  await pending;
  expect(f.sidebar.querySelector('[data-coordinator-id]')).not.toBeNull();
  expect(f.sidebar.querySelector('.coordination-leader')?.getAttribute('aria-busy')).toBeNull();
  f.path('/project');
  vi.mocked(f.ports.binding).mockImplementationOnce(() => new Promise(() => {}));
  void f.surface.refresh();
  /* Returning to a known project restores the identity before the read lands,
   * so the conversation list filters the same chat on the first render. */
  const cached = f.sidebar.querySelector<HTMLElement>('[data-coordinator-id="leader"]')!;
  expect(cached.getAttribute('aria-busy')).toBe('true');
  expect(cached.getAttribute('role')).toBe('button');
  cached.click();
  expect(f.ports.navigate).toHaveBeenCalledWith('leader');
  f.surface.destroy();
});

it('keeps the pre-painted row and reports the read failure instead of collapsing the sidebar', async () => {
  const sidebar = document.createElement('div'), canvas = document.createElement('div');
  let path = '/project';
  const surface = createProjectCoordinationSurface({ sidebar, canvas, mode: 'sidebar',
    scope: () => ({ path, currentConversationId: '', currentPath: () => path, currentConversation: () => '',
      binding: vi.fn(async () => { throw new Error('offline'); }), board: vi.fn(async () => null),
      bind: vi.fn(), navigate: vi.fn(), openEvidence: vi.fn() }),
    sidebarPath: () => path, details: vi.fn(), history: vi.fn(), create: vi.fn() });
  await surface.refresh();
  const row = sidebar.querySelector<HTMLElement>('.coordination-leader')!;
  expect(row.getAttribute('aria-busy')).toBeNull();
  expect(row.dataset.coordinatorId).toBe('');
  expect(row.textContent).toContain('projectCoordination.error');
  expect(sidebar.querySelector('.coordination-read-error')).not.toBeNull();
  surface.destroy();
});
it('keeps the pre-painted row and reports the read failure instead of collapsing the sidebar', async () => {
  const sidebar = document.createElement('div'), canvas = document.createElement('div');
  let path = '/project';
  const binding = vi.fn(async () => { throw new Error('offline'); }), changed = vi.fn();
  let surface!: ReturnType<typeof createProjectCoordinationSurface>;
  surface = createProjectCoordinationSurface({ sidebar, canvas, mode: 'sidebar',
    scope: () => ({ path, currentConversationId: '', currentPath: () => path, currentConversation: () => '',
      binding, board: vi.fn(async () => null),
      bind: vi.fn(), navigate: vi.fn(), openEvidence: vi.fn() }),
    sidebarPath: () => path, details: vi.fn(), history: vi.fn(), create: vi.fn(),
    /* Production wiring: re-rendering the conversation list refreshes this very
     * surface through presenceRefresh. */
    changed: () => { changed(); void surface.refresh(); } });
  await surface.refresh();
  const row = sidebar.querySelector<HTMLElement>('.coordination-leader')!;
  expect(row.getAttribute('aria-busy')).toBeNull();
  expect(row.dataset.coordinatorId).toBe('');
  expect(row.textContent).toContain('projectCoordination.error');
  expect(sidebar.querySelector('.coordination-read-error')).not.toBeNull();
  await Promise.resolve();
  /* Dropping the cached identity must re-render the conversation list, but the
   * re-render may not queue another read: a persistent failure would then
   * retry forever. */
  expect(changed).toHaveBeenCalledTimes(1);
  expect(binding).toHaveBeenCalledTimes(1);
  surface.destroy();
});

it('creates only on explicit action, coalesces clicks, and exposes failure for retry', async () => {
  const f = fixture();
  vi.mocked(f.ports.binding).mockResolvedValue({ projectPath: '/project', conversationId: '', revision: 0,
    availability: 'unbound', capabilities: { assign: false, sendMessage: false, steerSubagent: false } });
  let reject!: (error: Error) => void;
  f.create.mockImplementationOnce(() => new Promise((_done, fail) => { reject = fail; }));
  await f.surface.refresh();
  expect(f.create).not.toHaveBeenCalled(); expect(f.ports.bind).not.toHaveBeenCalled();
  const button = [...f.sidebar.querySelectorAll('button')].find(node => node.textContent === 'projectCoordination.create')!;
  button.click(); button.click();
  expect(f.create).toHaveBeenCalledTimes(1); expect(button.disabled).toBe(true);
  reject(new Error('creation offline'));
  await vi.waitFor(() => expect(f.sidebar.querySelector('[role=alert]')?.textContent).toBe('creation offline'));
  expect(button.disabled).toBe(false);
  button.click(); await vi.waitFor(() => expect(f.create).toHaveBeenCalledTimes(2));
  expect(f.ports.bind).not.toHaveBeenCalled(); f.surface.destroy();
});

it('re-evaluates Create when the folder of the painted project is selected, without another read', async () => {
  const sidebar = document.createElement('div'), canvas = document.createElement('div');
  document.body.replaceChildren(sidebar, canvas);
  let folderSelected = false;
  const binding = vi.fn(async () => ({ projectPath: '/project', conversationId: '', revision: 0,
    availability: 'unbound' as const, capabilities: { assign: false as const, sendMessage: false as const, steerSubagent: false } }));
  const surface = createProjectCoordinationSurface({ sidebar, canvas, mode: 'sidebar',
    scope: () => ({ path: '/project', currentConversationId: 'ordinary', currentPath: () => '/project',
      currentConversation: () => 'ordinary', binding, board: vi.fn(async () => ({ active: [], recentOutcomes: [] })),
      bind: vi.fn(), navigate: vi.fn(), openEvidence: vi.fn() }),
    sidebarPath: () => '/project', details: vi.fn(), history: vi.fn(), create: vi.fn(), canCreate: () => folderSelected });
  try {
    await surface.refresh();
    const create = [...sidebar.querySelectorAll('button')].find(node => node.textContent === 'projectCoordination.create')!;
    const hint = [...sidebar.querySelectorAll('small')].find(node => node.textContent === 'projectCoordination.selectFolder')!;
    expect([create.disabled, hint.hidden]).toEqual([true, false]);
    /* The conversation already showed this project, so selecting its folder
     * changes neither the read key nor the painted facts. */
    folderSelected = true; await surface.refresh();
    expect([create.isConnected, create.disabled, hint.hidden]).toEqual([true, false, true]);
    folderSelected = false; await surface.refresh();
    expect([create.disabled, hint.hidden]).toEqual([true, false]);
    expect(binding).toHaveBeenCalledTimes(1);
  } finally { surface.destroy(); }
});

it('leaves an ordinary conversation canvas free of project entry and Worker labels', async () => {
  const f = fixture(); f.conversation('ordinary'); await f.surface.refresh();
  expect(f.canvas.childElementCount).toBe(0); expect(f.canvas.textContent).not.toContain('Worker');
  expect(f.sidebar.querySelector('[data-coordinator-id="leader"]')).not.toBeNull();
  f.surface.destroy();
});

it('does not navigate through a stale Coordinator entry after switching projects', async () => {
  const f = fixture(); await f.surface.refresh();
  f.path('/other');
  f.sidebar.querySelector<HTMLElement>('.coordination-leader')!.click();
  expect(f.ports.navigate).not.toHaveBeenCalled();
  expect(f.details).not.toHaveBeenCalled();
  f.surface.destroy();
});

it('gives an unstarted Worker shell the same return route without reading its roster', async () => {
  const f = fixture();
  f.ports.conversations = () => [{ id: 'shell', title: 'New worker', turnCount: 0, coordinatorId: 'leader' }];
  f.ports.workerConversations = vi.fn();
  f.conversation('shell'); await f.surface.refresh();
  expect(f.canvas.textContent).toContain('projectCoordination.returnCoordinator');
  f.canvas.querySelector('button')!.click(); expect(f.ports.navigate).toHaveBeenCalledWith('leader');
  expect(f.ports.workerConversations).not.toHaveBeenCalled(); f.surface.destroy();
});

it('retains the painted board on binding failure; retry only reads status', async () => {
  const f = fixture(); await f.surface.refresh();
  const board = f.canvas.querySelector('.coordinator-progress');
  vi.mocked(f.ports.binding).mockRejectedValueOnce(new Error('offline'));
  await f.surface.refresh(true);
  expect(f.canvas.querySelector('.coordinator-progress')).toBe(board);
  expect(f.canvas.querySelector('.coordination-read-error[role=status]')?.textContent).toContain('projectCoordination.error');
  f.canvas.querySelector<HTMLButtonElement>('.coordination-read-error button')!.click();
  await vi.waitFor(() => expect(f.canvas.querySelector('.coordination-read-error')).toBeNull());
  expect(f.ports.bind).not.toHaveBeenCalled(); expect(f.create).not.toHaveBeenCalled(); f.surface.destroy();
});


it('keeps a confirmed sidebar Coordinator through a transient re-read failure until a recovery signal re-reads it', async () => {
  const f = fixture('sidebar');
  const warning = vi.spyOn(console, 'warn').mockImplementation(() => {});
  let finish!: (value: CoordinatorProgressState) => void;
  try {
    await f.surface.refresh();
    const row = f.sidebar.querySelector<HTMLElement>('.coordination-leader')!;
    const meta = row.querySelector('.coordination-leader-meta')!.textContent;
    expect(meta).toBe('coordinatorProgress.sidebar.active');
    /* A stalled read settles as code=timeout status=0: the server never
     * answered, so nothing says the confirmed binding changed. */
    vi.mocked(f.ports.binding).mockRejectedValueOnce(Object.assign(new Error('timeout'),
      { code: 'timeout', status: 0, requestId: 'binding-request-9' }));
    await f.surface.refresh(true);
    expect(warning).toHaveBeenCalledWith('[ProjectCoordination] Binding read failed: code=timeout status=0 requestId=binding-request-9');
    expect(f.sidebar.querySelector('.coordination-read-error')).toBeNull();
    expect(f.sidebar.querySelector('.coordination-leader')).toBe(row);
    expect(row.dataset.coordinatorId).toBe('leader');
    expect(row.querySelector('.coordination-leader-meta')!.textContent).toBe(meta);
    row.click(); expect(f.ports.navigate).toHaveBeenCalledWith('leader');
    await f.surface.refresh();
    expect(f.ports.binding).toHaveBeenCalledTimes(2);
    // Recovery re-reads without flashing the intact row back to a loading state.
    vi.mocked(f.ports.progress!.read).mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
    window.dispatchEvent(new Event('online'));
    await vi.waitFor(() => expect(f.ports.progress!.read).toHaveBeenCalledTimes(3));
    await new Promise(resolve => setTimeout(resolve, 0));
    expect(f.ports.binding).toHaveBeenCalledTimes(3);
    expect(f.sidebar.querySelector('.coordination-leader')).toBe(row);
    expect(row.querySelector('.coordination-leader-meta')!.textContent).toBe(meta);
  } finally { warning.mockRestore(); f.surface.destroy(); finish?.(progressState()); }
});

it('keeps the confirmed Coordinator canvas on a transport failure but surfaces a definitive rejection', async () => {
  const f = fixture();
  const warning = vi.spyOn(console, 'warn').mockImplementation(() => {});
  try {
    await f.surface.refresh();
    const board = f.canvas.querySelector('.coordinator-progress');
    vi.mocked(f.ports.binding).mockRejectedValueOnce(Object.assign(new Error('Failed to fetch'), { code: 'network', status: 0 }));
    await f.surface.refresh(true);
    expect(f.canvas.querySelector('.coordinator-progress')).toBe(board);
    expect(f.canvas.querySelector('.coordination-read-error')).toBeNull();
    vi.mocked(f.ports.binding).mockRejectedValueOnce(Object.assign(new Error('Forbidden'), { code: 'forbidden', status: 403 }));
    await f.surface.refresh(true);
    expect(f.canvas.querySelector('.coordinator-progress')).toBeNull();
    expect(f.canvas.querySelector('.coordination-read-error[role=status]')?.textContent).toContain('projectCoordination.error · Forbidden');
  } finally { warning.mockRestore(); f.surface.destroy(); }
});
it('repaints the canvas from settled project reads on a same-project switch, never leaving it blank meanwhile', async () => {
  const f = fixture('canvas');
  const changed = vi.fn();
  const surface = createProjectCoordinationSurface({ sidebar: f.sidebar, canvas: f.canvas, mode: 'canvas',
    scope: () => ({ ...f.ports, currentConversationId: f.ports.currentConversation!() }),
    sidebarPath: () => '/project', details: f.details, history: f.history, create: f.create, changed });
  f.surface.destroy();
  f.ports.conversations = () => [{ id: 'worker', title: 'Worker', turnCount: 2, coordinatorId: 'leader' },
    { id: 'worker-2', title: 'Second worker', turnCount: 1, coordinatorId: 'leader' }];
  f.conversation('worker'); await surface.refresh();
  expect(f.canvas.textContent).toContain('projectCoordination.returnCoordinator');
  changed.mockClear();
  // The strip above the transcript keeps its geometry while fresh reads stall.
  vi.mocked(f.ports.binding).mockImplementationOnce(() => new Promise(() => {}));
  f.conversation('worker-2'); void surface.refresh();
  expect(f.canvas.textContent).toContain('projectCoordination.returnCoordinator');
  f.canvas.querySelector('button')!.click();
  expect(f.ports.navigate).toHaveBeenCalledWith('leader');
  expect(changed).not.toHaveBeenCalled();
  // An unrelated chat drops the route at once rather than after its reads.
  f.conversation('ordinary'); void surface.refresh();
  expect(f.canvas.childElementCount).toBe(0);
  await vi.waitFor(() => expect(f.ports.binding).toHaveBeenCalledTimes(3));
  // The board belongs to the binding: arriving at the Coordinator shows it at
  // once, never a worker's route, and identical fresh reads keep the same node.
  f.conversation('worker'); await surface.refresh();
  f.conversation('leader'); const coordinator = surface.refresh();
  const board = f.canvas.querySelector('.coordinator-progress');
  expect(board?.textContent).toContain(BOARD.summary);
  expect(f.canvas.textContent).not.toContain('projectCoordination.returnCoordinator');
  await coordinator;
  expect(f.canvas.querySelector('.coordinator-progress')).toBe(board);
  // The board never follows back into a worker chat.
  f.conversation('worker'); void surface.refresh();
  expect(f.canvas.querySelector('.coordinator-progress')).toBeNull();
  surface.destroy();
});
it("names the shown project's bound Coordinator only from that project's settled binding read", async () => {
  const f = fixture('canvas');
  expect(f.surface.coordinatorId()).toBe('');
  await f.surface.refresh();
  expect(f.surface.coordinatorId()).toBe('leader');
  // The binding is a project fact: a chat switch inside the project keeps it.
  f.conversation('worker'); await f.surface.refresh();
  expect(f.surface.coordinatorId()).toBe('leader');
  const binding = await f.ports.binding('/project');
  let finish!: (value: typeof binding) => void;
  vi.mocked(f.ports.binding).mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
  f.path('/other'); const flight = f.surface.refresh();
  expect(f.surface.coordinatorId()).toBe('');
  finish({ ...binding, projectPath: '/other', conversationId: 'other-leader' }); await flight;
  expect(f.surface.coordinatorId()).toBe('other-leader');
  vi.mocked(f.ports.binding).mockResolvedValueOnce({ ...binding, projectPath: '/other', conversationId: '', availability: 'unbound' });
  await f.surface.refresh(true);
  expect(f.surface.coordinatorId()).toBe('');
  f.surface.destroy();
  expect(f.surface.coordinatorId()).toBe('');
});

it('a language switch repaints the sidebar row and the pinned task board in the new language', async () => {
  const f = fixture(); await f.surface.refresh();
  const card = f.canvas.querySelector<HTMLDetailsElement>('.coordinator-progress')!;
  // Owner fallback when no owner port/summary names one: the project directory name.
  expect(card.querySelector('.coordinator-progress-title')?.textContent).toBe('coordinatorProgress.title · project');
  locale.language = 'zh';
  try {
    window.dispatchEvent(new CustomEvent('tofu:language-change', { detail: { language: 'zh' } }));
    await vi.waitFor(() => expect(card.querySelector('.coordinator-progress-title')?.textContent).toBe('zh:coordinatorProgress.title · project'));
    // The same card stays mounted (fold and scroll survive); only its copy changes.
    expect(f.canvas.querySelector('.coordinator-progress')).toBe(card);
    expect(card.querySelector('.coordinator-progress-tally')?.textContent).toBe('zh:coordinatorProgress.sidebar.active');
    card.open = true; card.dispatchEvent(new Event('toggle'));
    expect(card.querySelector('.coordinator-progress-task-status')?.textContent).toMatch(/^zh:coordinatorProgress\.status\./);
    expect([...card.querySelectorAll('.coordinator-progress-commands button')].map(button => button.textContent))
      .toEqual(['zh:chat.bilingualOriginal', 'zh:coordinatorProgress.pruneAction', 'zh:coordinatorProgress.history']);
    const row = f.sidebar.querySelector<HTMLElement>('.coordination-leader')!;
    expect(row.querySelector('.coordination-leader-label')?.textContent).toBe('project');
    expect(row.querySelector('.coordination-leader-meta')?.textContent).toBe('zh:coordinatorProgress.sidebar.active');
    expect(row.title).toMatch(/^zh:projectCoordination\.openCoordinator/);
  } finally { locale.language = 'en'; f.surface.destroy(); }
});

it('replaces request-scoped receipts, clears stale evidence during reads, and rejects late navigation responses', async () => {
  const f = fixture('canvas');
  const key = 'a'.repeat(32);
  const state = (request: string, worker: string): CoordinatorProgressState => ({ ...progressState(), taskKeys: ['b'.repeat(32), key],
    workEvidence: { scope: 'latest_request', coverage: 'unknown', requestId: request, sourceTurnId: `turn-${request}`,
      rows: [{ assignmentId: `assignment-${request}`, conversationId: worker, taskKeys: [key], phase: 'active' }] } });
  vi.mocked(f.ports.progress!.read).mockResolvedValueOnce(state('a', 'worker-a'));
  try {
    await f.surface.refresh();
    const card = f.canvas.querySelector<HTMLDetailsElement>('.coordinator-progress')!;
    card.open = true; card.dispatchEvent(new Event('toggle'));
    expect(f.canvas.querySelector('[data-assignment-id="assignment-a"]')).not.toBeNull();
    vi.mocked(f.ports.progress!.read).mockResolvedValueOnce(state('a', 'worker-a'));
    await f.surface.refresh(true);
    expect(f.canvas.querySelector('[data-assignment-id="assignment-a"]')).not.toBeNull();
    let finish!: (value: CoordinatorProgressState) => void;
    vi.mocked(f.ports.progress!.read).mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
    const waiting = f.surface.refresh(true);
    expect(f.canvas.querySelector('[data-assignment-id]')).toBeNull();
    finish(state('b', 'worker-b')); await waiting;
    expect(f.canvas.querySelector('[data-assignment-id="assignment-a"]')).toBeNull();
    expect(f.canvas.querySelector('[data-assignment-id="assignment-b"]')).not.toBeNull();
    f.canvas.querySelector<HTMLButtonElement>('.coordinator-progress-workers button')!.click();
    expect(f.ports.navigate).toHaveBeenCalledWith('worker-b');
    vi.mocked(f.ports.progress!.read).mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
    const retired = f.surface.refresh(true);
    f.conversation('worker-b'); await f.surface.refresh();
    finish(state('late', 'worker-late')); await retired;
    expect(f.canvas.querySelector('[data-assignment-id]')).toBeNull();
  } finally { f.surface.destroy(); }
});

it('passes per-task progress evidence to the board card', async () => {
  const f = fixture('canvas');
  const key = 'a'.repeat(32);
  vi.mocked(f.ports.progress!.read).mockResolvedValue({ ...progressState(), taskKeys: ['b'.repeat(32), key],
    progressEvidence: [{ taskKey: key, status: 'in_progress', phase: 'active', assignmentId: 'assignment',
      conversationId: 'worker', source: 'active_dispatch' }] });
  try {
    await f.surface.refresh();
    const card = f.canvas.querySelector<HTMLDetailsElement>('.coordinator-progress')!;
    card.open = true; card.dispatchEvent(new Event('toggle'));
    expect(f.canvas.querySelector('[data-assignment-id="assignment"]')).not.toBeNull();
    expect(f.canvas.querySelector('.coordinator-progress-workers > summary')?.textContent)
      .toBe('projectCoordination.graph.status.running');
  } finally { f.surface.destroy(); }
});

it.each(['network', 'timeout'])('retires receipts without losing confirmed binding during a transient %s failure', async code => {
  const f = fixture('canvas');
  const warning = vi.spyOn(console, 'warn').mockImplementation(() => {});
  const state: CoordinatorProgressState = { ...progressState(), taskKeys: ['b'.repeat(32), 'a'.repeat(32)],
    workEvidence: { scope: 'latest_request', coverage: 'unknown', requestId: 'request', sourceTurnId: 'source',
      rows: [{ assignmentId: 'assignment', conversationId: 'worker', taskKeys: ['a'.repeat(32)], phase: 'active' }] } };
  vi.mocked(f.ports.progress!.read).mockResolvedValue(state);
  try {
    await f.surface.refresh();
    const card = f.canvas.querySelector<HTMLDetailsElement>('.coordinator-progress')!;
    card.open = true; card.dispatchEvent(new Event('toggle'));
    expect(f.canvas.querySelector('[data-assignment-id]')).not.toBeNull();
    vi.mocked(f.ports.binding).mockRejectedValueOnce(Object.assign(new Error(code), { code, status: 0 }));
    await f.surface.refresh(true);
    expect(f.canvas.querySelector('[data-assignment-id]')).toBeNull();
    expect(f.canvas.querySelector('.coordination-read-error')).toBeNull();
    expect(f.canvas.querySelector('.coordinator-progress')).not.toBeNull();
    expect(f.canvas.querySelectorAll('.coordinator-progress-workers')).toHaveLength(0);
    expect(f.canvas.textContent).toContain('projectCoordination.graph.assignmentsUnavailable');
    expect(f.surface.recover()).toBe(true);
    await vi.waitFor(() => expect(f.canvas.querySelector('[data-assignment-id]')).not.toBeNull());
  } finally { f.surface.destroy(); warning.mockRestore(); }
});


it('keeps real board data while a report is pending, then adopts its exact unread report', async () => {
  const f = fixture('sidebar');
  let resolve!: (value: CoordinatorReportState) => void;
  const read = vi.fn(() => new Promise<CoordinatorReportState>(done => { resolve = done; }));
  f.ports.reports = { read, markRead: vi.fn() };
  const flight = f.surface.refresh();
  try {
    await vi.waitFor(() => expect(f.sidebar.querySelector('.coordination-leader-meta')?.textContent).toBe('coordinatorProgress.sidebar.active'));
    expect(f.sidebar.querySelector('[data-unread="true"]')).toBeNull();
    resolve(reportState()); await flight;
    expect(f.sidebar.querySelector('[data-unread="true"]')?.textContent).toContain('Delivered report-A');
    expect(read).toHaveBeenCalledTimes(1);
  } finally { f.surface.destroy(); resolve?.(reportState()); }
});

it.each([404, 500])('keeps the board but reports HTTP %s rather than pretending a report read succeeded', async status => {
  const f = fixture('sidebar');
  f.ports.reports = { read: vi.fn(async () => { throw Object.assign(new Error(`HTTP ${status}`), { status }); }), markRead: vi.fn() };
  try {
    await f.surface.refresh();
    expect(f.sidebar.querySelector('.coordination-leader-meta')?.textContent).toBe('coordinatorProgress.sidebar.active');
    expect(f.sidebar.querySelector('.coordination-read-error')?.textContent).toContain(`HTTP ${status}`);
    expect(f.sidebar.querySelector('.coordination-read-error button')).not.toBeNull();
    await f.surface.refresh(true);
    expect(f.sidebar.querySelector('.coordination-read-error')?.textContent).toContain(`HTTP ${status}`);
  } finally { f.surface.destroy(); }
});

it('fences an uncooperative old response on reconnect, coalesces repeat reconnects and adopts the new report', async () => {
  const f = fixture('sidebar');
  let oldResolve!: (value: CoordinatorReportState) => void, nextResolve!: (value: CoordinatorReportState) => void;
  const old = new Promise<CoordinatorReportState>(resolve => { oldResolve = resolve; });
  const next = new Promise<CoordinatorReportState>(resolve => { nextResolve = resolve; });
  const read = vi.fn().mockImplementationOnce(() => old).mockImplementationOnce(() => next).mockResolvedValue(reportState('report-B'));
  f.ports.reports = { read, markRead: vi.fn() };
  const first = f.surface.refresh();
  try {
    await vi.waitFor(() => expect(f.sidebar.querySelector('.coordination-leader-meta')?.textContent).toBe('coordinatorProgress.sidebar.active'));
    const oldSignal = read.mock.calls[0][1] as AbortSignal;
    f.wake('reconnect'); f.wake('reconnect'); f.wake('reconnect');
    await vi.waitFor(() => expect(read).toHaveBeenCalledTimes(2));
    expect(oldSignal.aborted).toBe(true);
    oldResolve(reportState('report-A')); await Promise.resolve();
    expect(f.sidebar.textContent).not.toContain('Delivered report-A');
    nextResolve(reportState('report-B'));
    await vi.waitFor(() => expect(f.sidebar.textContent).toContain('Delivered report-B'));
    await vi.waitFor(() => expect(read).toHaveBeenCalledTimes(3));
    expect(f.sidebar.textContent).not.toContain('Delivered report-A');
    console.info('synthetic-classic-reconnect', JSON.stringify({ initial: 1, recovery: 1, coalescedFollowup: 1, oldAborted: oldSignal.aborted }));
  } finally { f.surface.destroy(); oldResolve(reportState()); nextResolve(reportState()); await first; }
});

it('removes a previously visible coordinator row on a definitive permission denial', async () => {
  const f = fixture('sidebar');
  const warning = vi.spyOn(console, 'warn').mockImplementation(() => {});
  try {
    await f.surface.refresh();
    f.sidebar.querySelector<HTMLElement>('[role="button"]')!.focus();
    vi.mocked(f.ports.binding).mockRejectedValueOnce(Object.assign(new Error('Forbidden'), { status: 403, code: 'forbidden' }));
    await f.surface.refresh(true);
    expect(document.activeElement).toBe(f.sidebar.querySelector('.coordination-read-error button'));
    expect(f.sidebar.querySelector('[data-coordinator-id="leader"]')).toBeNull();
    expect(f.sidebar.querySelector('[role="button"]')).toBeNull();
    expect(f.sidebar.textContent).toContain('Forbidden');
    expect(f.surface.coordinatorId()).toBe('');
  } finally { f.surface.destroy(); warning.mockRestore(); }
});

it('does not adopt board or unread metadata from a different project even if the leader id and revision match', async () => {
  const f = fixture('sidebar');
  f.path('/other');
  f.ports.reports = { read: vi.fn(async () => reportState()), markRead: vi.fn() };
  try {
    await f.surface.refresh();
    expect(f.sidebar.textContent).not.toContain('Delivered report-A');
    expect(f.sidebar.querySelector('.coordination-leader-meta')?.textContent).toBe('projectCoordination.boardUnavailable');
  } finally { f.surface.destroy(); }
});


it('settles an empty report separately from a completed nonempty board', async () => {
  const f = fixture('sidebar');
  f.ports.reports = { read: vi.fn(async () => ({ projectPath: '/project', conversationId: 'leader', bindingRevision: 4,
    latest: null, unread: false })), markRead: vi.fn() };
  try {
    await f.surface.refresh();
    expect(f.sidebar.querySelector('.coordination-leader-meta')?.textContent).toBe('coordinatorProgress.sidebar.active');
    expect(f.sidebar.querySelector('[data-unread="true"], .coordination-read-error')).toBeNull();
  } finally { f.surface.destroy(); }
});

it('ignores the old project report when it arrives after switching to another project', async () => {
  const f = fixture('sidebar');
  let oldResolve!: (state: CoordinatorReportState) => void;
  const old = new Promise<CoordinatorReportState>(resolve => { oldResolve = resolve; });
  f.ports.reports = { read: vi.fn((path: string) => path === '/project' ? old
    : Promise.resolve({ ...reportState('report-B'), projectPath: '/other' })), markRead: vi.fn() };
  const first = f.surface.refresh();
  try {
    await vi.waitFor(() => expect(f.sidebar.querySelector('.coordination-leader-meta')?.textContent).toBe('coordinatorProgress.sidebar.active'));
    f.path('/other');
    await f.surface.refresh();
    expect(f.sidebar.textContent).toContain('Delivered report-B');
    oldResolve(reportState('report-A')); await first;
    expect(f.sidebar.textContent).toContain('Delivered report-B');
    expect(f.sidebar.textContent).not.toContain('Delivered report-A');
  } finally { f.surface.destroy(); oldResolve(reportState()); }
});


it('preserves keyboard focus on the leader when independently arriving work data repaints the row', async () => {
  const f = fixture('sidebar');
  let finish!: (value: CoordinatorProgressState) => void;
  vi.mocked(f.ports.progress!.read).mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
  let report!: (value: CoordinatorReportState) => void;
  f.ports.reports = { read: vi.fn(() => new Promise<CoordinatorReportState>(resolve => { report = resolve; })), markRead: vi.fn() };
  const flight = f.surface.refresh();
  try {
    await vi.waitFor(() => expect(f.sidebar.querySelector('[role="button"]')).not.toBeNull());
    f.sidebar.querySelector<HTMLElement>('[role="button"]')!.focus();
    finish(progressState());
    await vi.waitFor(() => expect(f.sidebar.querySelector('.coordination-leader-meta')?.textContent).toBe('coordinatorProgress.sidebar.active'));
    const row = f.sidebar.querySelector<HTMLElement>('[role="button"]')!;
    expect(document.activeElement).toBe(row);
    row.dispatchEvent(new KeyboardEvent('keydown', { key: ' ', bubbles: true }));
    expect(f.ports.navigate).toHaveBeenCalledWith('leader');
    report(reportState()); await flight;
    expect(document.activeElement).toBe(f.sidebar.querySelector('[role="button"]'));
  } finally { f.surface.destroy(); finish?.(progressState()); report?.(reportState()); }
});


it('withdraws a previously visible report immediately on a denial, without waiting for a slow board', async () => {
  const f = fixture('sidebar');
  let finishProgress!: (value: CoordinatorProgressState) => void;
  const read = vi.fn().mockResolvedValueOnce(reportState())
    .mockRejectedValueOnce(Object.assign(new Error('Forbidden'), { status: 403 }));
  f.ports.reports = { read, markRead: vi.fn() };
  try {
    await f.surface.refresh();
    expect(f.sidebar.querySelector('[data-unread="true"]')?.textContent).toContain('Delivered report-A');
    vi.mocked(f.ports.progress!.read).mockImplementationOnce(() => new Promise(resolve => { finishProgress = resolve; }));
    const flight = f.surface.refresh(true);
    await vi.waitFor(() => expect(read).toHaveBeenCalledTimes(2));
    await vi.waitFor(() => expect(f.sidebar.querySelector('.coordination-read-error')?.textContent).toContain('Forbidden'));
    expect(f.sidebar.querySelector('[data-unread="true"]')).toBeNull();
    expect(f.sidebar.textContent).not.toContain('Delivered report-A');
    expect(f.sidebar.querySelector('.coordination-leader-meta')?.textContent).toBe('coordinatorProgress.sidebar.active');
    finishProgress(progressState()); await flight;
    expect(f.sidebar.querySelector('.coordination-read-error')?.textContent).toContain('Forbidden');
  } finally { f.surface.destroy(); finishProgress?.(progressState()); }
});

it('publishes the authorized Coordinator identity while report metadata is still pending', async () => {
  const f = fixture('sidebar');
  let finishReport!: (value: CoordinatorReportState) => void;
  f.ports.reports = { read: vi.fn(() => new Promise<CoordinatorReportState>(resolve => { finishReport = resolve; })), markRead: vi.fn() };
  const flight = f.surface.refresh();
  try {
    await vi.waitFor(() => expect(f.surface.coordinatorId()).toBe('leader'));
    expect(f.sidebar.querySelector('[data-coordinator-id="leader"]')).not.toBeNull();
    finishReport(reportState()); await flight;
    expect(f.surface.coordinatorId()).toBe('leader');
  } finally { f.surface.destroy(); finishReport?.(reportState()); }
});

it('surfaces stalled in_progress counts in the sidebar headline when progressEvidence proves tasks stalled', async () => {
  const f = fixture('sidebar');
  const KEY_1 = '1'.repeat(32), KEY_2 = '2'.repeat(32);
  const stalledBoard: CoordinatorProgressBoard = {
    revision: 5, updatedAt: Date.UTC(2026, 10, 2, 9, 0), summary: 'One running, one stalled.',
    tasks: [
      { title: 'Running work', status: 'in_progress' },
      { title: 'Dead worker row', status: 'in_progress' },
    ],
  };
  vi.mocked(f.ports.progress!.read).mockResolvedValue({
    projectPath: '/project', conversationId: 'leader', bindingRevision: 4, board: stalledBoard,
    taskKeys: [KEY_1, KEY_2],
    progressEvidence: [
      { taskKey: KEY_1, status: 'in_progress', phase: 'active', assignmentId: 'a1', conversationId: 'w1' },
      { taskKey: KEY_2, status: 'in_progress', phase: 'ended', assignmentId: 'a2', conversationId: 'w2' },
    ],
  });
  try {
    await f.surface.refresh();
    expect(f.sidebar.querySelector('.coordination-leader-meta')?.textContent)
      .toBe('coordinatorProgress.sidebar.active · coordinatorProgress.sidebar.stalled');
  } finally { f.surface.destroy(); }
});

it('wires the 1-click prune action in the pinned task board to prune finished/orphaned tasks and refresh immediately', async () => {
  const f = fixture('canvas');
  const prune = vi.fn(async () => ({
    pruned_count: 1,
    pruned_completed: 1,
    pruned_cancelled: 0,
    pruned_orphans: 0,
    remaining_count: 1,
    revision: 3,
    removed_titles: ['Fix folder creation'],
  }));
  f.ports.progress!.prune = prune;
  try {
    await f.surface.refresh();
    const card = f.canvas.querySelector<HTMLDetailsElement>('.coordinator-progress')!;
    card.open = true; card.dispatchEvent(new Event('toggle'));
    const btn = f.canvas.querySelector<HTMLButtonElement>('[data-action="prune-board"]');
    expect(btn).not.toBeNull();
    const cleanedBoard: CoordinatorProgressBoard = {
      revision: 3,
      updatedAt: Date.UTC(2026, 10, 2, 10, 0),
      summary: 'Board cleaned',
      tasks: [{ title: 'Check upload errors', status: 'in_progress' }],
    };
    vi.mocked(f.ports.progress!.read).mockResolvedValueOnce({
      projectPath: '/project',
      conversationId: 'leader',
      bindingRevision: 4,
      board: cleanedBoard,
    });
    btn!.click();
    await vi.waitFor(() => expect(prune).toHaveBeenCalledWith({
      path: '/project',
      prune_completed: true,
      prune_cancelled: true,
      prune_orphaned_dispatches: true,
    }));
    await vi.waitFor(() => expect(f.canvas.querySelector('[data-action="prune-board"]')).toBeNull());
    expect(f.canvas.querySelector('.coordinator-progress-summary')?.textContent).toBe('Board cleaned');
  } finally { f.surface.destroy(); }
});

it('skips reading .coordinator-progress-body.scrollTop on paint while the board is folded, and preserves scroll when open', async () => {
  const f = fixture('canvas');
  try {
    await f.surface.refresh();
    const card = f.canvas.querySelector<HTMLDetailsElement>('.coordinator-progress')!;
    expect(card.open).toBe(false);
    const body = card.querySelector<HTMLElement>('.coordinator-progress-body')!;
    let storedScroll = 64;
    const scrollGet = vi.fn(() => storedScroll);
    const scrollSet = vi.fn((value: number) => { storedScroll = value; });
    Object.defineProperty(body, 'scrollTop', { configurable: true, get: scrollGet, set: scrollSet });

    vi.mocked(f.ports.progress!.read).mockResolvedValueOnce(progressState({ ...BOARD, revision: 4, summary: 'Folded update' }));
    await f.surface.refresh(true);
    expect(card.querySelector('.coordinator-progress-summary')?.textContent).toBe('Folded update');
    expect(scrollGet).not.toHaveBeenCalled();
    expect(scrollSet).not.toHaveBeenCalled();

    card.open = true;
    card.dispatchEvent(new Event('toggle'));
    vi.mocked(f.ports.progress!.read).mockResolvedValueOnce(progressState({ ...BOARD, revision: 5, summary: 'Open update' }));
    await f.surface.refresh(true);
    expect(card.querySelector('.coordinator-progress-summary')?.textContent).toBe('Open update');
    expect(scrollGet).toHaveBeenCalledTimes(1);
    expect(scrollSet).toHaveBeenCalledWith(64);
  } finally { f.surface.destroy(); }
});

it('fast-rejects unread report acknowledgement without calling checkVisibility() when hidden by #/world dataset or hidden attribute', async () => {
  const f = fixture('canvas');
  const markRead = vi.fn(async () => reportState('report-A', false));
  f.ports.reports = { read: vi.fn(async () => reportState()), markRead };
  const checkVisibility = vi.fn(() => true);
  Object.defineProperty(f.canvas, 'checkVisibility', { configurable: true, value: checkVisibility });
  try {
    document.body.dataset.workspace = 'world';
    delete document.body.dataset.conversationDock;
    await f.surface.refresh();
    expect(markRead).not.toHaveBeenCalled();
    expect(checkVisibility).not.toHaveBeenCalled();

    document.body.dataset.conversationDock = 'brief';
    document.dispatchEvent(new Event('visibilitychange'));
    await Promise.resolve();
    expect(markRead).not.toHaveBeenCalled();
    expect(checkVisibility).not.toHaveBeenCalled();

    document.body.dataset.conversationDock = 'chat';
    f.canvas.hidden = true;
    document.dispatchEvent(new Event('visibilitychange'));
    await Promise.resolve();
    expect(markRead).not.toHaveBeenCalled();
    expect(checkVisibility).not.toHaveBeenCalled();

    f.canvas.hidden = false;
    document.dispatchEvent(new Event('visibilitychange'));
    await Promise.resolve();
    expect(checkVisibility).toHaveBeenCalledTimes(1);
    expect(markRead).toHaveBeenCalledTimes(1);
  } finally {
    delete document.body.dataset.workspace;
    delete document.body.dataset.conversationDock;
    f.canvas.hidden = false;
    f.surface.destroy();
  }
});

it('lazy-loads paper showcase, worker model, and resource charter only for Coordinator chats and fences stale/rejected showcase loads', async () => {
  vi.resetModules();
  let gateActive = false;
  let releaseShowcase!: () => void;
  const showcaseGate = new Promise<void>(resolve => { releaseShowcase = resolve; });
  const loads = { workerModel: 0, resourceCharter: 0, showcase: 0, showcaseCreated: 0 };
  const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
  vi.doMock('./router-worker-model', () => {
    loads.workerModel += 1;
    return {
      createRouterWorkerModel: () => {
        const el = document.createElement('div');
        el.className = 'router-worker-model';
        return { el, destroy() { el.remove(); } };
      },
    };
  });
  vi.doMock('./router-resource-charter', () => {
    loads.resourceCharter += 1;
    return {
      createRouterResourceCharter: () => {
        const el = document.createElement('div');
        el.className = 'router-resource-charter';
        return { el, destroy() { el.remove(); } };
      },
    };
  });
  vi.doMock('./paper/project-paper-showcase', async () => {
    loads.showcase += 1;
    if (gateActive) await showcaseGate;
    return {
      createProjectPaperShowcase: () => {
        loads.showcaseCreated += 1;
        const el = document.createElement('section');
        el.className = 'paper-project-showcase';
        return { el, setProjectPath() {}, setExpanded() {}, refresh() {}, destroy() { el.remove(); } };
      },
    };
  });
  try {
    const { createProjectCoordinationSurface: createFreshSurface } = await import('./project-coordination-surface');
    gateActive = true;
    const sidebar = document.createElement('div'), canvas = document.createElement('div');
    document.body.replaceChildren(sidebar, canvas);
    let current = 'ordinary';
    const surface = createFreshSurface({
      sidebar, canvas, mode: 'canvas',
      scope: () => ({
        path: '/project', currentConversationId: current, currentPath: () => '/project', currentConversation: () => current,
        binding: async () => ({ projectPath: '/project', conversationId: 'leader', revision: 4,
          availability: 'available', capabilities: { assign: false, sendMessage: false, steerSubagent: false } }),
        board: async () => ({ active: [], recentOutcomes: [] }),
        progress: { read: async () => progressState() },
        bind: vi.fn(), navigate: vi.fn(), openEvidence: vi.fn(),
      }),
      sidebarPath: () => '/project', details: vi.fn(), history: vi.fn(), create: vi.fn(),
    });
    await surface.refresh();
    expect(loads).toEqual({ workerModel: 0, resourceCharter: 0, showcase: 0, showcaseCreated: 0 });

    current = 'leader';
    await surface.refresh();
    expect(loads.workerModel).toBe(1);
    expect(loads.resourceCharter).toBe(1);
    await vi.waitFor(() => expect(loads.showcase).toBe(1));
    // Switching away before the showcase import resolves fences the stale mount.
    current = 'ordinary';
    await surface.refresh();
    releaseShowcase();
    await new Promise(resolve => setTimeout(resolve, 0));
    expect(loads.showcaseCreated).toBe(0);
    surface.destroy();

    // A rejected showcase import logs a warning without leaking an unhandled rejection.
    vi.resetModules();
    vi.doMock('./paper/project-paper-showcase', () => Promise.reject(new Error('chunk unavailable')));
    const { createProjectCoordinationSurface: createRejectSurface } = await import('./project-coordination-surface');
    const rejCanvas = document.createElement('div');
    document.body.replaceChildren(rejCanvas);
    const rejSurface = createRejectSurface({
      sidebar: document.createElement('div'), canvas: rejCanvas, mode: 'canvas',
      scope: () => ({
        path: '/project', currentConversationId: 'leader', currentPath: () => '/project', currentConversation: () => 'leader',
        binding: async () => ({ projectPath: '/project', conversationId: 'leader', revision: 4,
          availability: 'available', capabilities: { assign: false, sendMessage: false, steerSubagent: false } }),
        board: async () => ({ active: [], recentOutcomes: [] }),
        progress: { read: async () => progressState() },
        bind: vi.fn(), navigate: vi.fn(), openEvidence: vi.fn(),
      }),
      sidebarPath: () => '/project', details: vi.fn(), history: vi.fn(), create: vi.fn(),
    });
    await rejSurface.refresh();
    await vi.waitFor(() => expect(warn).toHaveBeenCalledWith(
      '[ProjectCoordination] paper showcase unavailable', expect.any(Error),
    ));
    rejSurface.destroy();
  } finally {
    releaseShowcase?.();
    vi.doUnmock('./router-worker-model');
    vi.doUnmock('./router-resource-charter');
    vi.doUnmock('./paper/project-paper-showcase');
    warn.mockRestore();
  }
}, 15_000);

function ownerSummary(options: { routerTitle?: string; projectTitle?: string } = {}): CoordinationSummary {
  const base = { bindingRevision: 1, availability: 'available' as const, busy: false, activeWorkers: 0, deskStatuses: [],
    trophies: [], latestReport: null, progress: null, openQuestionsCount: 0, openQuestions: [] };
  return {
    router: { ...base, kind: 'router' as const, projectPath: '/router', conversationId: 'router',
      ...(options.routerTitle !== undefined ? { coordinatorTitle: options.routerTitle } : {}) },
    watchdog: null,
    projects: [{ ...base, kind: 'project' as const, projectPath: '/project', conversationId: 'leader',
      ...(options.projectTitle !== undefined ? { coordinatorTitle: options.projectTitle } : {}) }],
  };
}

it('names the owning coordinator on the board heading and sidebar row from the summary, router vs project', async () => {
  const router = fixture(undefined, () => ({ kind: 'router' }), async () => ownerSummary({ routerTitle: '总舵手', projectTitle: 'ToFu 负责人' }));
  try {
    await router.surface.refresh();
    await vi.waitFor(() => expect(router.canvas.querySelector('.coordinator-progress-owner')?.textContent).toBe('总舵手'));
    expect(router.canvas.querySelector('.coordinator-progress-title')?.textContent).toBe('coordinatorProgress.title · 总舵手');
    expect(router.canvas.querySelector('.coordinator-progress-overview-entry')?.textContent).toBe('coordinatorProgress.overviewEntry');
  } finally { router.surface.destroy(); }
  const project = fixture('sidebar', () => ({ kind: 'project', folderName: 'ToFu' }), async () => ownerSummary({ routerTitle: '总舵手', projectTitle: 'ToFu 负责人' }));
  try {
    await project.surface.refresh();
    await vi.waitFor(() => expect(project.sidebar.querySelector('.coordination-leader-label')?.textContent).toBe('ToFu · ToFu 负责人'));
  } finally { project.surface.destroy(); }
});

it('falls back to role and folder labels when the coordinator summary is unavailable, then repaints when it arrives', async () => {
  const rejected = fixture(undefined, () => ({ kind: 'router' }), async () => { throw new Error('offline'); });
  try {
    await rejected.surface.refresh();
    await vi.waitFor(() => expect(rejected.canvas.querySelector('.coordinator-progress-owner')?.textContent).toBe('globalRouter.entry'));
    expect(rejected.canvas.querySelector('.coordinator-progress-title')?.textContent).toBe('coordinatorProgress.title · globalRouter.entry');
  } finally { rejected.surface.destroy(); }
  let finish!: (value: CoordinationSummary) => void;
  const slow = fixture(undefined, () => ({ kind: 'project', folderName: 'ToFu' }),
    () => new Promise<CoordinationSummary>(resolve => { finish = resolve; }));
  try {
    await slow.surface.refresh();
    expect(slow.canvas.querySelector('.coordinator-progress-owner')?.textContent).toBe('ToFu');
    finish(ownerSummary({ projectTitle: 'ToFu 队长' }));
    await vi.waitFor(() => expect(slow.canvas.querySelector('.coordinator-progress-owner')?.textContent).toBe('ToFu · ToFu 队长'));
  } finally { slow.surface.destroy(); }
});


it('localizes the built-in Project coordinator title in the sidebar row and board heading', async () => {
  const f = fixture(undefined, () => ({ kind: 'project', folderName: 'tofu' }), async () => ownerSummary({ projectTitle: 'Project coordinator' }));
  locale.language = 'zh';
  try {
    await f.surface.refresh();
    await vi.waitFor(() => expect(f.sidebar.querySelector('.coordination-leader-label')?.textContent).toBe('tofu · zh:projectCoordination.coordinator'));
    expect(f.canvas.querySelector('.coordinator-progress-owner')?.textContent).toBe('tofu · zh:projectCoordination.coordinator');
    expect(f.canvas.querySelector('.coordinator-progress-title')?.textContent).toBe('zh:coordinatorProgress.title · tofu · zh:projectCoordination.coordinator');
  } finally { locale.language = 'en'; f.surface.destroy(); }
});

it('distinguishes two projects sharing one coordinatorTitle in the sidebar row and card heading', async () => {
  const base = { bindingRevision: 1, availability: 'available' as const, busy: false, activeWorkers: 0, deskStatuses: [],
    trophies: [], latestReport: null, progress: null, openQuestionsCount: 0, openQuestions: [] };
  const sharedTitle = 'Project coordinator';
  const twoProjects = async (): Promise<CoordinationSummary> => ({
    router: null, watchdog: null,
    projects: [
      { ...base, kind: 'project' as const, projectPath: '/project', conversationId: 'leader', coordinatorTitle: sharedTitle },
      { ...base, kind: 'project' as const, projectPath: '/other', conversationId: 'leader', coordinatorTitle: sharedTitle },
    ],
  });
  const ownerFor = (path: string) => ({ kind: 'project' as const, folderName: path === '/other' ? 'Other' : 'ToFu' });
  const f = fixture(undefined, ownerFor, twoProjects);
  try {
    await f.surface.refresh();
    await vi.waitFor(() => expect(f.canvas.querySelector('.coordinator-progress-owner')?.textContent).toBe('ToFu · Project coordinator'));
    expect(f.canvas.querySelector('.coordinator-progress-title')?.textContent).toBe('coordinatorProgress.title · ToFu · Project coordinator');
    f.path('/other');
    await f.surface.refresh(true);
    await vi.waitFor(() => expect(f.canvas.querySelector('.coordinator-progress-owner')?.textContent).toBe('Other · Project coordinator'));
    expect(f.canvas.querySelector('.coordinator-progress-title')?.textContent).toBe('coordinatorProgress.title · Other · Project coordinator');
  } finally { f.surface.destroy(); }
});

it('follows prune_limits with a prune_cancelled archive request when limit rows were marked cancelled in place', async () => {
  const f = fixture('canvas');
  const KEY_LIMIT = '5'.repeat(32);
  const limitBoard: CoordinatorProgressBoard = {
    revision: 6, updatedAt: Date.UTC(2026, 10, 2, 12, 0), summary: 'One terminal limit',
    tasks: [
      {
        title: 'Retired rack limit', status: 'pending',
        blocker: { kind: 'needs_external_resource', resource: 'Retired rack', check: 'ssh', unavailable: true, limit: 'Decommissioned' },
      },
    ],
  };
  vi.mocked(f.ports.progress!.read).mockResolvedValue({
    projectPath: '/project', conversationId: 'leader', bindingRevision: 4,
    board: limitBoard, taskKeys: [KEY_LIMIT],
    progressEvidence: [{ taskKey: KEY_LIMIT, status: 'pending', phase: 'limit', waitKind: 'terminal_limit', live: false }],
  });
  const prune = vi.fn(async (payload: { prune_cancelled?: boolean }) => payload.prune_cancelled
    ? { pruned_count: 1, pruned_completed: 0, pruned_cancelled: 1, pruned_limits: 0, pruned_orphans: 0, remaining_count: 0, revision: 8, removed_titles: ['Retired rack limit'] }
    : { pruned_count: 0, pruned_completed: 0, pruned_cancelled: 0, pruned_limits: 0, pruned_orphans: 0, remaining_count: 1, revision: 7, removed_titles: [] });
  f.ports.progress!.prune = prune;
  try {
    await f.surface.refresh();
    const card = f.canvas.querySelector<HTMLDetailsElement>('.coordinator-progress')!;
    card.open = true; card.dispatchEvent(new Event('toggle'));
    f.canvas.querySelector<HTMLButtonElement>('[data-action="archive-limits"]')!.click();
    await vi.waitFor(() => expect(prune).toHaveBeenCalledTimes(2));
    expect(prune).toHaveBeenNthCalledWith(1, {
      path: '/project',
      prune_completed: false,
      prune_cancelled: false,
      prune_limits: true,
      prune_orphaned_dispatches: false,
    });
    expect(prune).toHaveBeenNthCalledWith(2, { path: '/project', prune_cancelled: true });
  } finally { f.surface.destroy(); }
});
