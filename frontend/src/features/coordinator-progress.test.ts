// @vitest-environment jsdom
import { expect, it, vi } from 'vitest';
import {
  analyzePrunableTasks, coordinatorTaskLimit, coordinatorTaskStatus, createCoordinatorProgress,
  type CoordinatorProgressActions, type CoordinatorProgressPorts,
} from './coordinator-progress';
import { coordinatorOwnerLabel } from './coordinator-progress-overview-model';
import {
  classifyPendingTask, coordinatorProgressHeadline, coordinatorProgressTally, coordinatorProgressText,
} from './coordinator-progress-summary';
import type {
  CoordinatorProgressBoard, CoordinatorProgressState, CoordinatorProgressTranslation,
} from '../api/project-coordination.generated';
vi.mock('../i18n', () => ({ t: (key: string, args?: Record<string, unknown>) => (args ? `${key}:${JSON.stringify(args)}` : key) }));
const toastSpy = vi.fn();
vi.mock('../ui', async () => {
  const actual = await vi.importActual<typeof import('../ui')>('../ui');
  return { ...actual, toast: (...args: unknown[]) => toastSpy(...args) };
});
const transportSpy = vi.fn();
vi.mock('../api/transport', () => ({
  request: (...args: unknown[]) => transportSpy(...args),
}));
const { readFileSync } = await vi.importActual<{ readFileSync(path: string, encoding: 'utf8'): string }>('node:fs');

const board: CoordinatorProgressBoard = {
  revision: 2, updatedAt: Date.UTC(2026, 10, 2, 9, 5), summary: 'Two tasks moving; one finished.',
  tasks: [
    { title: 'Summarize the article', status: 'pending', reason: 'Link to the article.' },
    { title: 'Fix the folder dialog', status: 'completed', progress: 'Merged and verified in the browser.' },
    { title: 'Research homestays', status: 'in_progress', progress: 'Four platforms compared.' },
    { title: 'Old spike', status: 'cancelled', reason: 'Superseded by the new installer.' },
    { title: 'Stop the page flicker', status: 'in_progress' },
  ],
};

const translation: CoordinatorProgressTranslation = { target: 'Chinese', texts: [
  { source: 'Two tasks moving; one finished.', text: '两项进行中，一项已完成。' },
  { source: 'Research homestays', text: '调研民宿' },
  { source: 'Four platforms compared.', text: '已比较四个平台。' },
  { source: 'Link to the article.', text: '文章链接' },
] };

function ports(overrides: Partial<CoordinatorProgressPorts> = {}): CoordinatorProgressPorts {
  return { open: true, finishedOpen: false, toggle: vi.fn(), toggleFinished: vi.fn(),
    now: () => Date.UTC(2026, 10, 2, 12, 0), ...overrides };
}
function actions(): CoordinatorProgressActions { return { history: vi.fn(), retry: vi.fn() }; }
const titles = (root: ParentNode) => [...root.querySelectorAll('.coordinator-progress-task-title')].map(node => node.textContent);
const visibleButtons = (root: ParentNode) => [...root.querySelectorAll('button')].filter(button => !button.hidden);

it('keeps one locale of cached date formats, rebuilding them when the document language changes', () => {
  const spy = vi.spyOn(Intl, 'DateTimeFormat');
  const { render } = createCoordinatorProgress(ports());
  const paint = () => render({ kind: 'board', board }, actions());
  try {
    document.documentElement.lang = 'en-US';
    paint();
    const afterFirst = spy.mock.calls.length;
    paint();
    expect(spy.mock.calls.length - afterFirst).toBe(0);
    document.documentElement.lang = 'zh-CN';
    paint();
    expect(spy.mock.calls.length - afterFirst).toBe(1);
    document.documentElement.lang = 'en-US';
    paint();
    expect(spy.mock.calls.length - afterFirst).toBe(2);
  } finally {
    document.documentElement.lang = '';
    spy.mockRestore();
  }
});

it('lists one line per task behind a status glyph: in-progress work first, finished work folded', () => {
  const { el: card, render } = createCoordinatorProgress(ports());
  render({ kind: 'board', board }, actions());
  expect(card.dataset.state).toBe('board');
  expect(card.querySelector('.coordinator-progress-summary')?.textContent).toBe(board.summary);
  expect(card.querySelector('.coordinator-progress-tally')?.textContent).toBe('coordinatorProgress.sidebar.active:{"count":2} · coordinatorProgress.sidebar.waiting:{"count":1}');
  const open = [...card.querySelectorAll(':scope > .coordinator-progress-body > .coordinator-progress-content > .coordinator-progress-tasks > li')];
  expect(open.map(row => [row.getAttribute('data-status'), row.querySelector('.coordinator-progress-task-title')?.textContent])).toEqual([
    ['in_progress', 'Research homestays'], ['in_progress', 'Stop the page flicker'], ['waiting', 'Summarize the article']]);
  const status = (row: Element) => row.querySelector('.coordinator-progress-task-status')?.textContent;
  expect(open.map(status)).toEqual(['coordinatorProgress.status.in_progress', 'coordinatorProgress.status.in_progress',
    'coordinatorProgress.status.waiting']);
  const fold = card.querySelector<HTMLDetailsElement>('.coordinator-progress-finished')!;
  expect(fold.open).toBe(false);
  expect(fold.querySelector('summary')?.textContent).toBe('coordinatorProgress.finished:{"count":2}');
  // Folded archive mounts zero rows before demand; opening it mounts the finished list on demand.
  expect(titles(fold)).toEqual([]);
  fold.open = true; fold.dispatchEvent(new Event('toggle'));
  expect(titles(fold)).toEqual(['Fix the folder dialog', 'Old spike']);
  expect([...fold.querySelectorAll('li')].map(status))
    .toEqual(['coordinatorProgress.status.completed', 'coordinatorProgress.status.cancelled']);
  expect(card.querySelector('time')?.getAttribute('datetime')).toBe(new Date(board.updatedAt).toISOString());
  // The head is the line a folded card shows: title, state, summary, then the update time.
  expect([...card.querySelector('summary')!.children].map(node => node.className)).toEqual(['coordinator-progress-title',
    'coordinator-progress-tally', 'coordinator-progress-summary', 'coordinator-progress-updated']);
  // Without linked evidence, no session, worker, reference, usage or question vocabulary reaches the board.
  expect(card.textContent).not.toMatch(/projectCoordination\.(workList|dependencyGraph|report)|coordinatorBudget|coordinatorPlan/);
});

it('makes a recorded wait, an unexplained pending row and a cancellation readable without hover', () => {
  const { el: card, render } = createCoordinatorProgress(ports({ finishedOpen: true }));
  render({ kind: 'board', board: { ...board, tasks: [...board.tasks, { title: 'Not dispatched yet', status: 'pending' }] } }, actions());
  const note = (status: string) => card.querySelector(`[data-status="${status}"] .coordinator-progress-task-note`)?.textContent;
  expect(note('waiting')).toBe('coordinatorProgress.waitReason:{"reason":"Link to the article."}');
  expect(note('pending')).toBe('coordinatorProgress.startUnknown');
  expect(note('cancelled')).toBe('coordinatorProgress.cancelReason:{"reason":"Superseded by the new installer."}');
  expect(note('in_progress')).toBe('Four platforms compared.');
});

it('reads a typed blocker as the wait, keeping a bare assignment wait to its status badge', () => {
  const { el: card, render } = createCoordinatorProgress(ports());
  render({ kind: 'board', board: { ...board, tasks: [
    { title: 'Recover the backup', status: 'pending',
      blocker: { kind: 'needs_external_resource', resource: 'the read-only snapshot',
        check: 'a restore rehearsal passes', ownerAction: 'confirm receipt on the phone' } },
    { title: 'Ship the folder fix', status: 'pending',
      blocker: { kind: 'active_dispatch', assignmentId: 'assignment-1' } },
  ] } }, actions());
  const rows = [...card.querySelectorAll('.coordinator-progress-tasks > li')];
  expect(rows.map(row => row.getAttribute('data-status'))).toEqual(['waiting', 'waiting']);
  expect(card.querySelector('.coordinator-progress-tally')?.textContent)
    .toBe('coordinatorProgress.sidebar.waiting:{"count":2}');
  const note = (index: number) => rows[index].querySelector('.coordinator-progress-task-note')?.textContent;
  // Human-first wait note leads with the owner action + resource; the proving check folds into collapsible details.
  expect(note(0)).toBe('coordinatorProgress.waitReason:{"reason":"confirm receipt on the phone · the read-only snapshot"}');
  expect(rows[0].querySelector('.coordinator-progress-check-details code')?.textContent).toBe('a restore rehearsal passes');
  expect(note(1)).toBeUndefined();
});

it('renders an unavailable resource as a limit, never a waiting badge, in both languages', () => {
  type Blocker = NonNullable<CoordinatorProgressBoard['tasks'][number]['blocker']>;
  const limit: Blocker = { kind: 'needs_external_resource', resource: 'the deleted archive',
    check: 'the archive lists the missing month', unavailable: true,
    limit: 'replay before March stays unverified' };
  const actionable: Blocker = { kind: 'needs_external_resource', resource: 'the read-only snapshot',
    check: 'a restore rehearsal passes', ownerAction: 'confirm receipt on the phone' };
  expect(coordinatorTaskLimit(limit)).toBe(true);
  expect(coordinatorTaskLimit(actionable)).toBe(false);
  expect(coordinatorTaskStatus('pending', 'note', limit)).toBe('limited');
  expect(coordinatorTaskStatus('pending', undefined, actionable)).toBe('waiting');
  const { el: card, render } = createCoordinatorProgress(ports());
  render({ kind: 'board', board: { ...board, tasks: [
    { title: 'Replay the lost month', status: 'pending', blocker: limit },
  ] } }, actions());
  const row = card.querySelector('.coordinator-progress-tasks > li')!;
  expect(row.getAttribute('data-status')).toBe('limited');
  expect(card.querySelector('.coordinator-progress-tally')?.textContent)
    .toBe('coordinatorProgress.limitsHeading:{"count":1}');
  expect(row.querySelector('.coordinator-progress-task-status')?.textContent).toBe('coordinatorProgress.status.limited');
  expect(row.querySelector('.coordinator-progress-task-note')?.textContent)
    .toBe('coordinatorProgress.limitReason:{"reason":"the deleted archive — replay before March stays unverified"}');
  // Both authored languages say limit, not waiting.
  for (const code of ['en', 'zh']) {
    const catalog = JSON.parse(readFileSync(`frontend/src/i18n/locales/${code}.json`, 'utf8'));
    expect(catalog['coordinatorProgress.status.limited']).toBeTruthy();
    expect(catalog['coordinatorProgress.limitReason']).toContain('{reason}');
    expect(catalog['coordinatorProgress.limitReason']).not.toMatch(/wait|等待/i);
  }
});

it('counts waits, unstarted tasks and limits separately while folded and keeps the sidebar concise', () => {
  const tasks: CoordinatorProgressBoard['tasks'] = [
    { title: 'Review', status: 'pending',
      blocker: { kind: 'needs_owner_decision', questionId: 'q1', question: 'Publish?' } },
    { title: 'Review', status: 'pending' },
    { title: 'Replay', status: 'pending', reason: 'Archive lost',
      blocker: { kind: 'needs_external_resource', resource: 'Snapshot', check: 'Restore',
        unavailable: true, limit: 'Cannot replay' } },
    { title: 'Draft', status: 'completed' },
  ];
  const current = { ...board, tasks };
  const { el, render } = createCoordinatorProgress(ports({ open: false }));
  render({ kind: 'board', board: current }, actions());
  expect(el.querySelector('.coordinator-progress-task')).toBeNull();
  expect(el.querySelector('.coordinator-progress-tally')?.textContent).toBe([
    'coordinatorProgress.sidebar.waiting:{"count":1}',
    'coordinatorProgress.sidebar.pending:{"count":1}',
    'coordinatorProgress.limitsHeading:{"count":1}',
  ].join(' · '));
  expect(coordinatorProgressHeadline(current)).toBe('coordinatorProgress.sidebar.waiting:{"count":1}');
  expect(coordinatorProgressHeadline({ ...current, tasks: tasks.slice(2) }))
    .toBe('coordinatorProgress.limitsHeading:{"count":1}');
});

it('shows the board\'s display translation and toggles to the original as written', () => {
  const { el: card, render } = createCoordinatorProgress(ports({ finishedOpen: true }));
  document.body.replaceChildren(card);
  render({ kind: 'board', board, translation }, actions());
  expect(card.querySelector('.coordinator-progress-summary')?.textContent).toBe('两项进行中，一项已完成。');
  expect(titles(card)).toEqual(['调研民宿', 'Stop the page flicker', 'Summarize the article', 'Fix the folder dialog', 'Old spike']);
  expect(card.querySelector('.coordinator-progress-task-note')?.textContent).toBe('已比较四个平台。');
  const pending = [...card.querySelectorAll<HTMLElement>('.coordinator-progress-task')].find(item => item.dataset.status === 'waiting')!;
  expect(pending.querySelector('.coordinator-progress-task-note')?.textContent).toContain('文章链接');
  const toggle = visibleButtons(card).find(button => button.textContent === 'chat.bilingualOriginal')!;
  expect(toggle.getAttribute('aria-pressed')).toBe('false');
  toggle.focus();
  toggle.click();
  expect(card.querySelector('.coordinator-progress-summary')?.textContent).toBe(board.summary);
  expect(titles(card)[0]).toBe('Research homestays');
  expect(toggle.getAttribute('aria-pressed')).toBe('true');
  // The toggle is one stable control: its focus survives its own repaint.
  expect(document.activeElement).toBe(toggle);
  toggle.click();
  expect(titles(card)[0]).toBe('调研民宿');
  // Nothing to switch when the translation changes no text, or there is none.
  render({ kind: 'board', board, translation: { target: 'Chinese', texts: [{ source: 'Old spike', text: 'Old spike' }] } }, actions());
  expect(toggle.hidden).toBe(true);
  render({ kind: 'board', board }, actions());
  expect(toggle.hidden).toBe(true);
  card.remove();
  expect(coordinatorProgressText(translation, 'Research homestays')).toBe('调研民宿');
  expect(coordinatorProgressText(translation, 'Old spike')).toBe('Old spike');
  expect(coordinatorProgressText(undefined, 'Old spike')).toBe('Old spike');
});

it('keeps one card and its footer control attached across renders, binding the latest actions', () => {
  const footer = document.createElement('div');
  footer.className = 'router-worker-model';
  const p = ports({ footer });
  const { el: card, render } = createCoordinatorProgress(p);
  document.body.replaceChildren(card);
  const first = actions();
  render({ kind: 'board', board }, first);
  const commands = card.querySelector('.coordinator-progress-actions')!;
  expect(commands.firstElementChild).toBe(footer);
  const observer = new MutationObserver(() => undefined);
  observer.observe(card, { childList: true, subtree: true });
  const latest = actions();
  render({ kind: 'board', board: { ...board, revision: 3, summary: 'Research done.' } }, latest);
  render({ kind: 'unavailable' }, latest);
  const moved = observer.takeRecords().flatMap(record => [...record.removedNodes, ...record.addedNodes]);
  observer.disconnect();
  expect(moved.some(node => node === footer || node.contains(footer))).toBe(false);
  expect(commands.firstElementChild).toBe(footer);
  visibleButtons(card).find(button => button.textContent === 'coordinatorProgress.history')!.click();
  expect(first.history).not.toHaveBeenCalled();
  expect(latest.history).toHaveBeenCalledOnce();
  card.remove();
});

it('reports fold changes and offers only the explicit task history', () => {
  const p = ports();
  const a = actions();
  const { el: card, render } = createCoordinatorProgress(p);
  render({ kind: 'board', board }, a);
  card.open = false; card.dispatchEvent(new Event('toggle'));
  expect(p.toggle).toHaveBeenCalledWith(false);
  card.open = true; card.dispatchEvent(new Event('toggle'));
  const fold = card.querySelector<HTMLDetailsElement>('.coordinator-progress-finished')!;
  fold.open = true; fold.dispatchEvent(new Event('toggle'));
  expect(p.toggleFinished).toHaveBeenCalledWith(true);
  // The finished fold stays as the reader left it across live updates (including while folded).
  card.open = false; card.dispatchEvent(new Event('toggle'));
  render({ kind: 'board', board: { ...board, revision: 3 } }, a);
  card.open = true; card.dispatchEvent(new Event('toggle'));
  expect(card.querySelector<HTMLDetailsElement>('.coordinator-progress-finished')?.open).toBe(true);
  const buttons = visibleButtons(card);
  expect(buttons.map(button => button.textContent)).toEqual(['coordinatorProgress.history']);
  buttons[0].click();
  expect(a.history).toHaveBeenCalledOnce();
});

it('folds to a head that still states the board, an empty board or an unavailable one', () => {
  const { el: folded, render } = createCoordinatorProgress(ports({ open: false }));
  render({ kind: 'board', board }, actions());
  expect(folded.open).toBe(false);
  const head = folded.querySelector('summary')!;
  expect(head.querySelector('.coordinator-progress-tally')?.textContent).toBe('coordinatorProgress.sidebar.active:{"count":2} · coordinatorProgress.sidebar.waiting:{"count":1}');
  expect(head.querySelector('.coordinator-progress-summary')?.textContent).toBe(board.summary);
  for (const kind of ['empty', 'unavailable'] as const) {
    render({ kind }, actions());
    expect(folded.open).toBe(false);
    expect([...head.children].map(node => node.textContent)).toEqual(['coordinatorProgress.title', `coordinatorProgress.${kind}`]);
  }
});

it('distinguishes an empty board from an unavailable one and retries only on request', () => {
  const empty = createCoordinatorProgress(ports());
  empty.render({ kind: 'empty' }, actions());
  expect(empty.el.dataset.state).toBe('empty');
  expect(empty.el.textContent).toContain('coordinatorProgress.empty');
  const a = actions();
  const unavailable = createCoordinatorProgress(ports());
  unavailable.render({ kind: 'unavailable' }, a);
  expect(unavailable.el.querySelector('[role="status"]')?.textContent).toBe('coordinatorProgress.unavailable');
  expect(a.retry).not.toHaveBeenCalled();
  visibleButtons(unavailable.el).find(button => button.textContent === 'projectCoordination.retry')!.click();
  expect(a.retry).toHaveBeenCalledOnce();
});

it('summarizes the board for the sidebar without claiming progress the board does not state', () => {
  expect(coordinatorProgressTally(board)).toEqual({ active: 2, pending: 0, waiting: 1, finished: 2, total: 5 });
  expect(coordinatorProgressHeadline(board)).toBe('coordinatorProgress.sidebar.active:{"count":2}');
  const done = { ...board, tasks: board.tasks.filter(task => task.status === 'completed' || task.status === 'cancelled') };
  expect(coordinatorProgressHeadline(done)).toBe('coordinatorProgress.sidebar.allDone');
  expect(coordinatorProgressHeadline({ ...board, tasks: [{ title: 'Next', status: 'pending' }] })).toBe('coordinatorProgress.sidebar.pending:{"count":1}');
  expect(coordinatorProgressHeadline({ ...board, tasks: [] })).toBeNull();
  expect(coordinatorProgressHeadline(null)).toBeNull();
});

it('labels only the board report age and never derives waiting or execution from age or a note', () => {
  document.documentElement.lang = 'en';
  const card = createCoordinatorProgress(ports({ now: () => board.updatedAt + 3 * 3_600_000 }));
  const snapshot: CoordinatorProgressBoard = { ...board, tasks: [
    { title: 'Await source', status: 'pending', reason: 'Upload the source article.' },
    { title: 'Prepare release', status: 'pending', progress: 'Release checklist drafted.' },
    { title: 'Compare platforms', status: 'in_progress', progress: 'Four platforms compared.' },
  ] };
  card.render({ kind: 'board', board: snapshot }, actions());
  expect(card.el.querySelector('.coordinator-progress-updated')?.textContent).toContain('3 hours ago');
  expect(card.el.querySelector('[data-status="pending"] .coordinator-progress-task-note')?.textContent)
    .toBe('coordinatorProgress.startUnknown Release checklist drafted.');
  expect(card.el.querySelector('[data-status="waiting"]')?.textContent).toContain('Upload the source article.');
  expect(card.el.querySelectorAll('.coordinator-progress-task time')).toHaveLength(0);
  card.render({ kind: 'board', board: { ...snapshot, updatedAt: board.updatedAt - 365 * 86_400_000 } }, actions());
  expect([...card.el.querySelectorAll('.coordinator-progress-task')].map(row => row.getAttribute('data-status')))
    .toEqual(['in_progress', 'waiting', 'pending']);
  expect(card.el.querySelector('.coordinator-progress-updated')?.textContent).toContain('2025');
  card.render({ kind: 'unavailable' }, actions());
  expect(card.el.querySelector('time')).toBeNull();
  expect(card.el.querySelectorAll('.coordinator-progress-task')).toHaveLength(0);
});

const KEY_A = 'a'.repeat(32), KEY_B = 'b'.repeat(32);
it('distinguishes exact positive receipts from authored progress without claiming overlap coverage or completion', () => {
  const card = createCoordinatorProgress(ports());
  const openWorker = vi.fn();
  const current = { ...board, tasks: [{ title: 'Linked', status: 'in_progress' as const },
    { title: 'Manual or older request', status: 'in_progress' as const }] };
  const phaseLabel = {
    queued: 'projectCoordination.graph.status.queued', active: 'projectCoordination.graph.status.running',
    awaiting_review: 'projectCoordination.graph.dependency.waiting_review',
    awaiting_delivery: 'projectCoordination.graph.dependency.waiting_delivery',
    delivered: 'projectCoordination.graph.deliveryConfirmed', held: 'projectCoordination.graph.status.blocked',
    ended: 'projectCoordination.graph.status.ended', unknown: 'projectCoordination.graph.status.unknown',
  } as const;
  for (const phase of ['queued', 'active', 'awaiting_review', 'awaiting_delivery', 'delivered', 'held', 'ended', 'unknown'] as const) {
    card.render({ kind: 'board', board: current, taskKeys: [KEY_A, KEY_B], workEvidence: {
      scope: 'latest_request', coverage: 'unknown', requestId: 'request-b', sourceTurnId: 'owner-turn-b',
      rows: [{ assignmentId: 'assignment-b', conversationId: 'worker-b', taskKeys: [KEY_A], phase }],
    } }, { ...actions(), openWorker });
    const rows = card.el.querySelectorAll('.coordinator-progress-task');
    expect(rows[0].querySelector('.coordinator-progress-workers > summary')?.textContent).toBe(phaseLabel[phase]);
    expect(rows[0].textContent).toContain(JSON.stringify({ requestId: 'request-b', sourceTurnId: 'owner-turn-b',
      assignmentId: 'assignment-b', phase }));
    expect(card.el.querySelector('.coordinator-progress-evidence-scope')?.textContent).toContain('"coverage":"unknown"');
    expect(card.el.querySelector('.coordinator-progress-evidence-scope')?.textContent).toContain('"requestId":"request-b"');
    const details = card.el.querySelectorAll<HTMLDetailsElement>('.coordinator-progress-evidence-details');
    expect(details).toHaveLength(2);
    expect([...details].every(detail => !detail.open)).toBe(true);
    expect(card.el.querySelector('.coordinator-progress-evidence-scope > details > code')?.textContent)
      .toContain('"requestId":"request-b"');
    expect(rows[0].getAttribute('data-status')).toBe('in_progress');
    expect(rows[1].textContent).not.toContain('projectCoordination.graph.missingConversation');
    expect(rows[1].querySelector('[data-assignment-id]')).toBeNull();
    expect(card.el.textContent).not.toMatch(/no owner|unowned/i);
  }
  card.el.querySelector<HTMLButtonElement>('.coordinator-progress-workers button')!.click();
  expect(openWorker).toHaveBeenCalledWith('worker-b');
  card.invalidateEvidence();
  expect(card.el.querySelector('[data-assignment-id]')).toBeNull();
  expect(card.el.querySelector('.coordinator-progress-workers')).toBeNull();
  expect(card.el.querySelector('.coordinator-progress-evidence-scope')?.textContent)
    .toBe('projectCoordination.graph.assignmentsUnavailable');
  card.render({ kind: 'board', board: current, taskKeys: [KEY_A, KEY_B] }, actions());
  expect(card.el.querySelector('[data-assignment-id]')).toBeNull();
});

it('shows two exact request receipts for one task without counting them or replacing authored status', () => {
  const card = createCoordinatorProgress(ports());
  const openWorker = vi.fn();
  const current = { ...board, tasks: [{ title: 'Same title', status: 'pending' as const },
    { title: 'Same title', status: 'pending' as const }] };
  card.render({ kind: 'board', board: current, taskKeys: [KEY_A, KEY_B], workEvidence: {
    scope: 'latest_request', coverage: 'unknown', requestId: 'request-b', sourceTurnId: 'turn-b',
    rows: [{ assignmentId: 'assignment-b', conversationId: 'worker-b', taskKeys: [KEY_A], phase: 'active' }],
    additionalRequests: [{ requestId: 'request-a', sourceTurnId: 'turn-a', rows: [
      { assignmentId: 'assignment-a', conversationId: 'worker-a', taskKeys: [KEY_A], phase: 'unknown' },
      { assignmentId: 'assignment-b', conversationId: 'duplicate-worker', taskKeys: [KEY_A], phase: 'delivered' },
      { assignmentId: 'assignment-a', conversationId: 'duplicate-worker-a', taskKeys: [KEY_A], phase: 'active' },
    ] }],
  } }, { ...actions(), openWorker });
  const rows = card.el.querySelectorAll('.coordinator-progress-task');
  const receipts = [...rows[0].querySelectorAll<HTMLElement>('[data-assignment-id]')];
  expect(receipts.map(receipt => [receipt.dataset.assignmentId, receipt.dataset.requestId])).toEqual([
    ['assignment-b', 'request-b'], ['assignment-a', 'request-a'],
  ]);
  expect(receipts.map(receipt => JSON.parse(receipt.querySelector('code')!.textContent!))).toEqual([
    { requestId: 'request-b', sourceTurnId: 'turn-b', assignmentId: 'assignment-b', phase: 'active' },
    { requestId: 'request-a', sourceTurnId: 'turn-a', assignmentId: 'assignment-a', phase: 'unknown' },
  ]);
  expect(receipts.map(receipt => receipt.querySelector('code')!.dataset.requestId)).toEqual(['request-b', 'request-a']);
  expect(receipts[1].textContent).toContain('projectCoordination.graph.status.unknown');
  expect(rows[0].getAttribute('data-status')).toBe('pending');
  expect(card.el.querySelector('.coordinator-progress-tally')?.textContent).toBe('coordinatorProgress.sidebar.pending:{"count":2}');
  expect(rows[0].querySelector('.coordinator-progress-task-count')).toBeNull();
  expect(rows[0].querySelector('.coordinator-progress-workers > summary')?.textContent)
    .toBe('projectCoordination.graph.status.running +1');
  expect(rows[1].querySelector('[data-assignment-id]')).toBeNull();
  expect(rows[1].textContent).not.toContain('projectCoordination.graph.missingConversation');
  expect(card.el.textContent).not.toMatch(/no owner|unowned/i);
  const workerButtons = rows[0].querySelectorAll<HTMLButtonElement>('.coordinator-progress-workers button');
  workerButtons[0].click(); workerButtons[1].click();
  expect(openWorker.mock.calls).toEqual([['worker-b'], ['worker-a']]);
  expect(card.invalidateEvidence()).toBe(true);
  expect(card.el.querySelector('[data-assignment-id], [data-request-id]')).toBeNull();
  expect(card.el.querySelectorAll('.coordinator-progress-workers button, .coordinator-progress-workers code')).toHaveLength(0);
  expect(card.el.querySelector('.coordinator-progress-evidence-scope')?.textContent)
    .toBe('projectCoordination.graph.assignmentsUnavailable');
  expect(card.el.querySelectorAll('.coordinator-progress-workers')).toHaveLength(0);
  card.repaint();
  expect(card.el.querySelector('[data-assignment-id], [data-request-id]')).toBeNull();
  expect(card.invalidateEvidence()).toBe(false);
});

it('states unavailable assignment data once when the board observed no receipts at all', () => {
  const card = createCoordinatorProgress(ports());
  const current = { ...board, tasks: [
    { title: 'Await the source', status: 'pending' as const, reason: 'Upload the article.' },
    { title: 'Compare platforms', status: 'in_progress' as const },
  ] };
  card.render({ kind: 'board', board: current, taskKeys: [KEY_A, KEY_B], workEvidence: {
    scope: 'latest_request', coverage: 'unknown', requestId: null, sourceTurnId: null, rows: [],
  } }, actions());
  expect(card.el.querySelectorAll('.coordinator-progress-task')).toHaveLength(2);
  expect(card.el.querySelectorAll('.coordinator-progress-workers')).toHaveLength(0);
  expect(card.el.textContent).not.toContain('projectCoordination.graph.progressUnknown');
  const coverage = card.el.querySelector('.coordinator-progress-evidence-scope');
  expect(coverage?.textContent).toBe('projectCoordination.graph.assignmentsUnavailable');
  expect(coverage?.querySelector('details, code')).toBeNull();
  expect([...card.el.querySelectorAll('.coordinator-progress-task')].map(row => row.getAttribute('data-status')))
    .toEqual(['in_progress', 'waiting']);
  card.render({ kind: 'board', board: current, taskKeys: [KEY_A, KEY_B] }, actions());
  expect(card.el.querySelectorAll('.coordinator-progress-workers')).toHaveLength(0);
  expect(card.el.textContent).toContain('projectCoordination.graph.assignmentsUnavailable');
});

it('does not claim assignment data is unavailable when the request itself was read', () => {
  const card = createCoordinatorProgress(ports());
  const current = { ...board, tasks: [{ title: 'Unlinked worker', status: 'in_progress' as const }] };
  card.render({ kind: 'board', board: current, taskKeys: [KEY_A], workEvidence: {
    scope: 'latest_request', coverage: 'unknown', requestId: 'request-b', sourceTurnId: 'turn-b', rows: [],
  } }, actions());
  const coverage = card.el.querySelector('.coordinator-progress-evidence-scope');
  expect(coverage?.textContent).toContain('projectCoordination.graph.workCoverage');
  expect(card.el.textContent).not.toContain('projectCoordination.graph.progressUnknown');
  expect(coverage?.textContent).not.toContain('projectCoordination.graph.assignmentsUnavailable');
  const details = coverage?.querySelector<HTMLDetailsElement>('details.coordinator-progress-evidence-details');
  expect(details?.open).toBe(false);
  expect(details?.querySelector('summary')?.textContent).toBe('projectCoordination.graph.details');
  expect(details?.querySelector('code')?.textContent).toContain('"requestId":"request-b"');
  expect([...coverage!.childNodes].filter(node => node.nodeType === 3).map(node => node.textContent).join(''))
    .not.toContain('"requestId"');
});

it('draws no per-task absence label on a large board and keeps only positive Worker disclosures', () => {
  const card = createCoordinatorProgress(ports());
  const taskKey = (index: number) => index.toString(16).padStart(32, '0');
  const tasks = Array.from({ length: 60 }, (_, index) => ({ title: `Task ${index}`, status: 'in_progress' as const }));
  const taskKeys = tasks.map((_, index) => taskKey(index));
  card.render({ kind: 'board', board: { ...board, tasks }, taskKeys, workEvidence: {
    scope: 'latest_request', coverage: 'unknown', requestId: 'request', sourceTurnId: 'turn',
    rows: [{ assignmentId: 'assignment', conversationId: 'worker', taskKeys: [taskKey(0)], phase: 'active' }],
  } }, actions());
  expect(card.el.querySelectorAll('.coordinator-progress-task')).toHaveLength(60);
  expect(card.el.querySelectorAll('.coordinator-progress-workers')).toHaveLength(1);
  expect(card.el.querySelector('.coordinator-progress-workers')?.closest('.coordinator-progress-task'))
    .toBe(card.el.querySelectorAll('.coordinator-progress-task')[0]);
  expect(card.el.textContent).not.toContain('projectCoordination.graph.missingConversation');
});

it('links a Worker from per-task progress evidence when the latest work receipt page omits it', () => {
  const card = createCoordinatorProgress(ports());
  const openWorker = vi.fn();
  const current = { ...board, tasks: [{ title: 'Linked by dispatch', status: 'in_progress' as const }] };
  const lastEvidenceAt = Date.UTC(2026, 10, 2, 11, 58);
  card.render({ kind: 'board', board: current, taskKeys: [KEY_A], workEvidence: {
    scope: 'latest_request', coverage: 'unknown', requestId: 'request', sourceTurnId: 'turn', rows: [],
  }, progressEvidence: [{ taskKey: KEY_A, status: 'in_progress', phase: 'active', assignmentId: 'assignment-c',
    conversationId: 'worker-c', source: 'active_dispatch', lastEvidenceAt }] }, { ...actions(), openWorker });
  const row = card.el.querySelector('.coordinator-progress-task')!;
  expect(row.textContent).not.toContain('projectCoordination.graph.missingConversation');
  expect(row.querySelector('.coordinator-progress-workers > summary')?.textContent)
    .toBe('projectCoordination.graph.status.running');
  row.querySelector<HTMLButtonElement>('.coordinator-progress-workers button')!.click();
  expect(openWorker).toHaveBeenCalledWith('worker-c');
  expect(JSON.parse(row.querySelector('.coordinator-progress-workers code')!.textContent!)).toEqual({
    requestId: null, sourceTurnId: null, assignmentId: 'assignment-c', phase: 'active',
    source: 'active_dispatch', lastEvidenceAt,
  });
});

it('does not present an unverified progress row as a Worker conversation', () => {
  const card = createCoordinatorProgress(ports());
  const current = { ...board, tasks: [{ title: 'No linked Worker', status: 'in_progress' as const }] };
  card.render({ kind: 'board', board: current, taskKeys: [KEY_A], progressEvidence: [{
    taskKey: KEY_A, status: 'in_progress', phase: 'unverified',
  }] }, actions());
  expect(card.el.querySelectorAll('.coordinator-progress-workers')).toHaveLength(0);
  expect(card.el.textContent).not.toContain('projectCoordination.graph.missingConversation');
});

it('never links either request by task title or by a missing task key', () => {
  const card = createCoordinatorProgress(ports());
  const current = { ...board, tasks: [{ title: KEY_A, status: 'in_progress' as const }] };
  const workEvidence = {
    scope: 'latest_request' as const, coverage: 'unknown' as const, requestId: 'request-b', sourceTurnId: 'turn-b',
    rows: [{ assignmentId: 'assignment-b', conversationId: 'worker-b', taskKeys: [KEY_A], phase: 'active' as const }],
    additionalRequests: [{ requestId: 'request-a', sourceTurnId: 'turn-a', rows: [
      { assignmentId: 'assignment-a', conversationId: 'worker-a', taskKeys: [KEY_A], phase: 'active' as const },
    ] }],
  };
  for (const taskKeys of [undefined, [KEY_B], []]) {
    card.render({ kind: 'board', board: current, taskKeys, workEvidence }, actions());
    expect(card.el.querySelector('[data-assignment-id]')).toBeNull();
    expect(card.el.querySelector('.coordinator-progress-task-title')?.textContent).toBe(KEY_A);
    expect(card.el.querySelectorAll('.coordinator-progress-workers')).toHaveLength(0);
    expect(card.el.textContent).not.toContain('projectCoordination.graph.missingConversation');
  }
});

it('separates positively stalled in_progress rows in summary and floats live Workers above stalled rows', () => {
  const card = createCoordinatorProgress(ports());
  const KEY_C = 'c'.repeat(32), KEY_D = 'd'.repeat(32);
  const current: CoordinatorProgressBoard = {
    ...board,
    tasks: [
      { title: 'Stalled ended task', status: 'in_progress' },
      { title: 'Unverified task', status: 'in_progress' },
      { title: 'Live running task', status: 'in_progress' },
      { title: 'Stalled ready task', status: 'in_progress',
        blocker: { kind: 'next_action', action: 'Dispatch worker' } },
    ],
  };
  const progressEvidence: NonNullable<CoordinatorProgressState['progressEvidence']> = [
    { taskKey: KEY_A, status: 'in_progress', phase: 'ended', assignmentId: 'a-dead', conversationId: 'w-dead' },
    { taskKey: KEY_B, status: 'in_progress', phase: 'unverified' },
    { taskKey: KEY_C, status: 'in_progress', phase: 'active', assignmentId: 'a-live', conversationId: 'w-live' },
    { taskKey: KEY_D, status: 'in_progress', phase: 'ready_to_dispatch' },
  ];

  // Unverified stays in active (never mislabeled stalled); only positively stalled phases split out.
  expect(coordinatorProgressTally(current, progressEvidence)).toEqual({
    active: 2, stalled: 2, pending: 0, waiting: 0, finished: 0, total: 4,
  });
  expect(coordinatorProgressHeadline(current, progressEvidence)).toBe(
    'coordinatorProgress.sidebar.active:{"count":2} · coordinatorProgress.sidebar.stalled:{"count":2}',
  );

  card.render({ kind: 'board', board: current, taskKeys: [KEY_A, KEY_B, KEY_C, KEY_D], progressEvidence }, actions());
  expect(card.el.querySelector('.coordinator-progress-tally')?.textContent).toBe(
    'coordinatorProgress.sidebar.active:{"count":2} · coordinatorProgress.sidebar.stalled:{"count":2}',
  );
  const rows = [...card.el.querySelectorAll<HTMLLIElement>('.coordinator-progress-task')];
  // Live running task floats first, unverified stays neutral next, positively stalled tasks sink below.
  expect(rows.map(row => row.querySelector('.coordinator-progress-task-title')?.textContent)).toEqual([
    'Live running task', 'Unverified task', 'Stalled ended task', 'Stalled ready task',
  ]);
  expect(rows.map(row => row.dataset.status)).toEqual(['in_progress', 'in_progress', 'in_progress', 'in_progress']);
  expect(rows.map(row => row.dataset.stalled ?? null)).toEqual([null, null, 'true', 'true']);
  expect(rows[0].querySelector('.coordinator-progress-task-stalled')).toBeNull();
  expect(rows[1].querySelector('.coordinator-progress-task-stalled')).toBeNull();
  expect(rows[2].querySelector('.coordinator-progress-task-stalled')?.textContent).toBe('coordinatorProgress.status.stalled');
  expect(rows[3].querySelector('.coordinator-progress-task-stalled')?.textContent).toBe('coordinatorProgress.status.stalled');
  expect(rows[2].querySelector('.coordinator-progress-workers > summary')?.textContent)
    .toBe('projectCoordination.graph.status.ended');
  expect(card.el.textContent).not.toMatch(/no owner|unowned/i);

  // Invalidating evidence removes stalled cues as well as Worker disclosures.
  expect(card.invalidateEvidence()).toBe(true);
  expect(card.el.querySelectorAll('.coordinator-progress-task-stalled')).toHaveLength(0);
  expect(card.el.querySelectorAll('[data-stalled]')).toHaveLength(0);
});

it('separates orphaned in_progress tasks with failure reasons from live workers and never reports 0 live workers as active', () => {
  const card = createCoordinatorProgress(ports());
  const current: CoordinatorProgressBoard = {
    ...board,
    tasks: [
      { title: 'Quota-killed worker', status: 'in_progress' },
      { title: 'Restart-interrupted worker', status: 'in_progress' },
      { title: 'Active live worker', status: 'in_progress' },
    ],
  };
  const KEY_C = 'c'.repeat(32);
  const allOrphaned: NonNullable<CoordinatorProgressState['progressEvidence']> = [
    { taskKey: KEY_A, status: 'in_progress', phase: 'orphaned', live: false, failureReason: 'quota_exhausted', assignmentId: 'a-q', conversationId: 'w-q' },
    { taskKey: KEY_B, status: 'in_progress', phase: 'orphaned', live: false, failureReason: 'restarted', assignmentId: 'a-r', conversationId: 'w-r' },
    { taskKey: KEY_C, status: 'in_progress', phase: 'orphaned', live: false, failureReason: 'no_live_worker' },
  ];
  expect(coordinatorProgressTally(current, allOrphaned, [KEY_A, KEY_B, KEY_C])).toEqual({
    active: 0, stalled: 3, orphaned: 3, pending: 0, waiting: 0, finished: 0, total: 3,
  });
  expect(coordinatorProgressHeadline(current, allOrphaned, [KEY_A, KEY_B, KEY_C])).toBe(
    'coordinatorProgress.sidebar.orphaned:{"count":3}',
  );

  const mixed: NonNullable<CoordinatorProgressState['progressEvidence']> = [
    allOrphaned[0],
    allOrphaned[1],
    { taskKey: KEY_C, status: 'in_progress', phase: 'active', live: true, assignmentId: 'a-live', conversationId: 'w-live' },
  ];
  card.render({ kind: 'board', board: current, taskKeys: [KEY_A, KEY_B, KEY_C], progressEvidence: mixed }, actions());
  expect(card.el.querySelector('.coordinator-progress-tally')?.textContent).toBe(
    'coordinatorProgress.sidebar.active:{"count":1} · coordinatorProgress.sidebar.orphaned:{"count":2}',
  );
  const rows = [...card.el.querySelectorAll<HTMLLIElement>('.coordinator-progress-task')];
  expect(rows[0].dataset.live).toBe('true');
  expect(rows[0].dataset.orphaned).toBeUndefined();
  expect(rows[1].dataset.orphaned).toBe('true');
  expect(rows[1].querySelector('.coordinator-progress-task-orphaned')?.textContent).toBe(
    'coordinatorProgress.status.orphaned · coordinatorProgress.orphanReason.quota_exhausted',
  );
  expect(rows[2].dataset.orphaned).toBe('true');
  expect(rows[2].querySelector('.coordinator-progress-task-orphaned')?.textContent).toBe(
    'coordinatorProgress.status.orphaned · coordinatorProgress.orphanReason.restarted',
  );
});

it('never reports an unlinked unverified in_progress row as orphaned; only positive orphan evidence counts as lost', () => {
  const KEY_UNLINKED = '1'.repeat(32);
  const KEY_ORPHANED = '2'.repeat(32);
  const current: CoordinatorProgressBoard = {
    ...board,
    revision: 31,
    summary: 'One unlinked task, one lost worker.',
    tasks: [
      { title: 'Unlinked in-progress work', status: 'in_progress' },
      { title: 'Lost active-dispatch worker', status: 'in_progress',
        blocker: { kind: 'active_dispatch', assignmentId: 'asgn-dead-9' } },
    ],
  };
  const evidence: NonNullable<CoordinatorProgressState['progressEvidence']> = [
    // What the backend projects for an in_progress row with no linked
    // assignment and no typed wait: phase unverified (unverifiedTaskKeys),
    // live false, never phase orphaned / orphanedTaskKeys.
    { taskKey: KEY_UNLINKED, status: 'in_progress', phase: 'unverified', live: false },
    // Genuine orphan: linked assignment with no live Worker job.
    { taskKey: KEY_ORPHANED, status: 'in_progress', phase: 'orphaned', live: false,
      waitKind: 'orphaned_dispatch', assignmentId: 'asgn-dead-9', conversationId: 'w-dead',
      failureReason: 'no_live_worker' },
  ];
  const keys = [KEY_UNLINKED, KEY_ORPHANED];

  expect(classifyPendingTask(current.tasks[0], evidence[0])).toBeUndefined();
  expect(classifyPendingTask(current.tasks[1], evidence[1])).toBe('orphaned_dispatch');

  expect(coordinatorProgressTally(current, evidence, keys)).toEqual({
    active: 1, stalled: 1, orphaned: 1, pending: 0, waiting: 0, finished: 0, total: 2,
  });
  expect(coordinatorProgressHeadline(current, evidence, keys)).toBe(
    'coordinatorProgress.sidebar.active:{"count":1} · coordinatorProgress.sidebar.orphaned:{"count":1}',
  );

  const breakdown = analyzePrunableTasks(current.tasks, keys, new Map(evidence.map(e => [e.taskKey, e])));
  expect(breakdown).toMatchObject({ total: 1, completed: 0, cancelled: 0, limits: 0, orphaned: 1, stale: 0 });
  expect(breakdown.items.map(i => [i.category, i.title])).toEqual([
    ['orphaned', 'Lost active-dispatch worker'],
  ]);

  const card = createCoordinatorProgress(ports());
  card.render(
    { kind: 'board', board: current, taskKeys: keys, progressEvidence: evidence, projectPath: '/repo/liveness' },
    { ...actions(), prune: vi.fn() },
  );
  expect(card.el.querySelector('.coordinator-progress-tally')?.textContent).toBe(
    'coordinatorProgress.sidebar.active:{"count":1} · coordinatorProgress.sidebar.orphaned:{"count":1}',
  );
  const rows = [...card.el.querySelectorAll<HTMLLIElement>('.coordinator-progress-task')];
  const byTitle = new Map(rows.map(row => [row.querySelector('.coordinator-progress-task-title')?.textContent, row]));
  const unlinked = byTitle.get('Unlinked in-progress work')!;
  expect(unlinked.dataset.status).toBe('in_progress');
  expect(unlinked.dataset.orphaned).toBeUndefined();
  expect(unlinked.dataset.stalled).toBeUndefined();
  expect(unlinked.querySelector('.coordinator-progress-task-orphaned')).toBeNull();
  expect(unlinked.textContent).not.toContain('coordinatorProgress.status.orphaned');
  const orphaned = byTitle.get('Lost active-dispatch worker')!;
  expect(orphaned.dataset.orphaned).toBe('true');
  expect(orphaned.querySelector('.coordinator-progress-task-orphaned')?.textContent).toBe(
    'coordinatorProgress.status.orphaned · coordinatorProgress.orphanReason.no_live_worker',
  );
  const chips = [...card.el.querySelectorAll<HTMLElement>('.coordinator-progress-hygiene-chip')];
  expect(chips.map(c => [c.dataset.hygieneKind, c.textContent])).toEqual([
    ['orphaned', 'coordinatorProgress.pruneCount.orphaned:{"count":1}'],
  ]);
  const preview = card.el.querySelector<HTMLDetailsElement>('.coordinator-progress-prune-preview')!;
  preview.open = true; preview.dispatchEvent(new Event('toggle'));
  expect([...preview.querySelectorAll('.coordinator-progress-prune-preview-title')].map(n => n.textContent))
    .toEqual(['Lost active-dispatch worker']);

  // Owner-facing Chinese copy: orphan keys must not reach the unlinked row.
  const zh = JSON.parse(readFileSync('frontend/src/i18n/locales/zh.json', 'utf8'));
  const zhText = (key: string, params: Record<string, unknown> = {}) =>
    (zh[key] as string).replace(/\{(\w+)\}/g, (_, name: string) => String(params[name] ?? ''));
  expect(zhText('coordinatorProgress.sidebar.orphaned', { count: 1 })).toBe('1 项待重派');
  expect(zhText('coordinatorProgress.pruneCount.orphaned', { count: 1 })).toBe('失联待清理 1');
  expect(zhText('coordinatorProgress.status.orphaned')).toBe('已挂起/待重派');
  expect(unlinked.textContent).not.toContain(zhText('coordinatorProgress.status.orphaned'));
  expect(unlinked.textContent).not.toContain('失联');
});

it('derives the tally from server stalled/orphaned/unverified task keys, not local evidence rows', () => {
  const K_STALLED_BY_SERVER = 'a'.repeat(32), K_STALLED_BY_SERVER_2 = 'b'.repeat(32),
    K_LOCAL_ORPHAN = 'c'.repeat(32), K_SERVER_ORPHAN = 'd'.repeat(32), K_SERVER_ORPHAN_2 = 'e'.repeat(32);
  const current: CoordinatorProgressBoard = {
    ...board,
    tasks: [
      { title: 'Evidence says live, server says stalled', status: 'in_progress' },
      { title: 'Evidence says active, server says stalled', status: 'in_progress' },
      { title: 'Evidence says orphaned, server says unverified', status: 'in_progress' },
      { title: 'Evidence says active, server says orphaned', status: 'in_progress' },
      { title: 'Evidence says live, server says orphaned', status: 'in_progress' },
    ],
  };
  const keys = [
    K_STALLED_BY_SERVER, K_STALLED_BY_SERVER_2, K_LOCAL_ORPHAN, K_SERVER_ORPHAN, K_SERVER_ORPHAN_2,
  ];
  const evidence: NonNullable<CoordinatorProgressState['progressEvidence']> = [
    { taskKey: K_STALLED_BY_SERVER, status: 'in_progress', phase: 'active', live: true },
    { taskKey: K_STALLED_BY_SERVER_2, status: 'in_progress', phase: 'active' },
    { taskKey: K_LOCAL_ORPHAN, status: 'in_progress', phase: 'orphaned', live: false, waitKind: 'orphaned_dispatch' },
    { taskKey: K_SERVER_ORPHAN, status: 'in_progress', phase: 'active' },
    { taskKey: K_SERVER_ORPHAN_2, status: 'in_progress', phase: 'active', live: true },
  ];
  const buckets = {
    stalledTaskKeys: [K_STALLED_BY_SERVER, K_STALLED_BY_SERVER_2, K_SERVER_ORPHAN, K_SERVER_ORPHAN_2],
    orphanedTaskKeys: [K_SERVER_ORPHAN, K_SERVER_ORPHAN_2],
    unverifiedTaskKeys: [K_LOCAL_ORPHAN],
  };

  // Backend buckets are the single authority: 4 stalled (2 orphaned), 1 unverified stays active.
  expect(coordinatorProgressTally(current, evidence, keys, buckets)).toEqual({
    active: 1, stalled: 4, orphaned: 2, pending: 0, waiting: 0, finished: 0, total: 5,
  });
  expect(coordinatorProgressHeadline(current, evidence, keys, 'board', buckets)).toBe(
    'coordinatorProgress.sidebar.active:{"count":1} · coordinatorProgress.sidebar.orphaned:{"count":2}'
    + ' · coordinatorProgress.sidebar.stalled:{"count":2}',
  );

  const card = createCoordinatorProgress(ports());
  card.render({
    kind: 'board', board: current, taskKeys: keys, progressEvidence: evidence,
    ...buckets,
  }, actions());
  expect(card.el.querySelector('.coordinator-progress-tally')?.textContent).toBe(
    'coordinatorProgress.sidebar.active:{"count":1} · coordinatorProgress.sidebar.orphaned:{"count":2}'
    + ' · coordinatorProgress.sidebar.stalled:{"count":2}',
  );
});

it('derives the prune preview orphan list from server orphanedTaskKeys, not local evidence flags', () => {
  const K_LOCAL_ONLY = '1'.repeat(32), K_SERVER_ORPHAN = '2'.repeat(32), K_PENDING_ORPHAN = '3'.repeat(32);
  const current: CoordinatorProgressBoard = {
    ...board,
    revision: 41,
    summary: 'Prune authority check',
    tasks: [
      { title: 'Local orphan flag, server says no', status: 'in_progress' },
      { title: 'Server orphan, evidence says active', status: 'in_progress' },
      { title: 'Server orphan pending dispatch', status: 'pending',
        blocker: { kind: 'active_dispatch', assignmentId: 'asgn-dead-3' } },
    ],
  };
  const keys = [K_LOCAL_ONLY, K_SERVER_ORPHAN, K_PENDING_ORPHAN];
  const evidence: NonNullable<CoordinatorProgressState['progressEvidence']> = [
    { taskKey: K_LOCAL_ONLY, status: 'in_progress', phase: 'orphaned', live: false,
      waitKind: 'orphaned_dispatch' },
    { taskKey: K_SERVER_ORPHAN, status: 'in_progress', phase: 'active', live: true },
    { taskKey: K_PENDING_ORPHAN, status: 'pending', phase: 'orphaned', live: false,
      waitKind: 'orphaned_dispatch', assignmentId: 'asgn-dead-3' },
  ];
  const orphanedTaskKeys = [K_SERVER_ORPHAN, K_PENDING_ORPHAN];

  const breakdown = analyzePrunableTasks(
    current.tasks, keys, new Map(evidence.map(e => [e.taskKey, e])), undefined, orphanedTaskKeys,
  );
  expect(breakdown).toMatchObject({ total: 2, completed: 0, cancelled: 0, limits: 0, orphaned: 2, stale: 1 });
  expect(breakdown.items.map(i => [i.category, i.title])).toEqual([
    ['orphaned', 'Server orphan, evidence says active'],
    ['orphaned', 'Server orphan pending dispatch'],
  ]);

  const card = createCoordinatorProgress(ports());
  card.render({
    kind: 'board', board: current, taskKeys: keys, progressEvidence: evidence,
    orphanedTaskKeys, projectPath: '/repo/prune-authority',
  }, { ...actions(), prune: vi.fn() });
  const chips = [...card.el.querySelectorAll<HTMLElement>('.coordinator-progress-hygiene-chip')];
  expect(chips.map(c => [c.dataset.hygieneKind, c.textContent])).toEqual([
    ['orphaned', 'coordinatorProgress.pruneCount.orphaned:{"count":2}'],
    ['stale', 'coordinatorProgress.pruneCount.stale:{"count":1}'],
  ]);
  const preview = card.el.querySelector<HTMLDetailsElement>('.coordinator-progress-prune-preview')!;
  preview.open = true; preview.dispatchEvent(new Event('toggle'));
  expect([...preview.querySelectorAll('.coordinator-progress-prune-preview-title')].map(n => n.textContent))
    .toEqual(['Server orphan, evidence says active', 'Server orphan pending dispatch']);
});

it('classifies next_action rows like classify_pending_wait_kind: generic or idle are unclassified', () => {
  const nextAction = (action: string): CoordinatorProgressBoard['tasks'][number] => ({
    title: `Next: ${action}`, status: 'pending', blocker: { kind: 'next_action', action },
  });
  // NON_ACTION_WORDS in packages/tofu-turn-lifecycle/src/progress.rs.
  for (const action of ['continue later', 'Monitor', 'follow up', 'Review the work', 'wait', 'stay on it']) {
    expect(classifyPendingTask(nextAction(action))).toBe('unclassified');
  }
  for (const action of ['Run eval suite', 'Dispatch worker', '续跑任务', '']) {
    expect(classifyPendingTask(nextAction(action))).toBe('ready_to_dispatch');
  }
  // Evidence phase idle is unclassified even for a concrete action.
  const idle: NonNullable<CoordinatorProgressState['progressEvidence']>[number] = {
    taskKey: KEY_A, status: 'pending', phase: 'idle', live: false,
  };
  expect(classifyPendingTask(nextAction('Run eval suite'), idle)).toBe('unclassified');
  const ready: typeof idle = { taskKey: KEY_A, status: 'pending', phase: 'ready_to_dispatch', live: false };
  expect(classifyPendingTask(nextAction('Run eval suite'), ready)).toBe('ready_to_dispatch');
});

it('defers mounting 350 collapsed finished rows until the finished disclosure is opened', () => {
  const card = createCoordinatorProgress(ports({ finishedOpen: false }));
  const tasks: CoordinatorProgressBoard['tasks'] = [
    { title: 'Open work', status: 'in_progress' },
    ...Array.from({ length: 350 }, (_, i) => ({ title: `Done #${i}`, status: 'completed' as const })),
  ];
  card.render({ kind: 'board', board: { ...board, tasks } }, actions());
  expect(card.el.querySelectorAll('.coordinator-progress-task')).toHaveLength(1);
  const fold = card.el.querySelector<HTMLDetailsElement>('.coordinator-progress-finished')!;
  expect(fold.querySelector('summary')?.textContent).toBe('coordinatorProgress.finished:{"count":350}');
  fold.open = true; fold.dispatchEvent(new Event('toggle'));
  expect(card.el.querySelectorAll('.coordinator-progress-task')).toHaveLength(351);
});

it('shows the 1-click prune action only when finished or orphaned tasks exist, calls prune, toasts exact counts, and handles errors', async () => {
  toastSpy.mockReset();
  transportSpy.mockReset();
  const card = createCoordinatorProgress(ports());

  // 1. Clean board with ONLY live in_progress + pending rows -> NO prune button rendered.
  const cleanBoard: CoordinatorProgressBoard = {
    revision: 5,
    updatedAt: Date.UTC(2026, 10, 2, 10, 0),
    summary: 'All active',
    tasks: [
      { title: 'Active task', status: 'in_progress' },
      { title: 'Next step', status: 'pending', blocker: { kind: 'next_action', action: 'run tests' } },
    ],
  };
  const liveEvidence: NonNullable<CoordinatorProgressState['progressEvidence']> = [
    { taskKey: KEY_A, status: 'in_progress', phase: 'active', live: true, assignmentId: 'a-live', conversationId: 'w-live' },
    { taskKey: KEY_B, status: 'pending', phase: 'ready_to_dispatch', live: false },
  ];
  const prunePort = vi.fn(async (options?: { onlyCancelled?: boolean }) => options?.onlyCancelled
    ? {
        pruned_count: 1,
        pruned_completed: 0,
        pruned_cancelled: 1,
        pruned_limits: 0,
        pruned_orphans: 0,
        remaining_count: 1,
        revision: 7,
        removed_titles: ['Active task'],
      }
    : {
        pruned_count: 0,
        pruned_completed: 0,
        pruned_cancelled: 0,
        pruned_limits: 0,
        pruned_orphans: 0,
        remaining_count: 2,
        revision: 6,
        removed_titles: [],
      });
  card.render(
    { kind: 'board', board: cleanBoard, taskKeys: [KEY_A, KEY_B], progressEvidence: liveEvidence, projectPath: '/repo/clean' },
    { ...actions(), prune: prunePort },
  );
  expect(card.el.querySelector('[data-action="prune-board"]')).toBeNull();

  // 2. Board with orphaned in_progress row (even with 0 finished tasks) -> prune button appears!
  const orphanEvidence: NonNullable<CoordinatorProgressState['progressEvidence']> = [
    { taskKey: KEY_A, status: 'in_progress', phase: 'orphaned', live: false, failureReason: 'assignment_not_found' },
    { taskKey: KEY_B, status: 'pending', phase: 'ready_to_dispatch', live: false },
  ];
  card.render(
    { kind: 'board', board: cleanBoard, taskKeys: [KEY_A, KEY_B], progressEvidence: orphanEvidence, projectPath: '/repo/clean' },
    { ...actions(), prune: prunePort },
  );
  const orphanBtn = card.el.querySelector<HTMLButtonElement>('[data-action="prune-board"]');
  expect(orphanBtn).not.toBeNull();
  expect(orphanBtn?.getAttribute('aria-label')).toBe('coordinatorProgress.pruneActionAria:{"count":1}');

  // 3. Clicking prune disables button while in-flight, calls actionPorts.prune, and toasts exact counts!
  let resolvePrune!: (v: Awaited<ReturnType<typeof prunePort>>) => void;
  prunePort.mockImplementationOnce(() => new Promise(resolve => { resolvePrune = resolve; }));
  orphanBtn!.click();
  expect(orphanBtn!.disabled).toBe(true);
  expect(orphanBtn!.getAttribute('aria-busy')).toBe('true');
  // Second click while in-flight is ignored.
  orphanBtn!.click();
  expect(prunePort).toHaveBeenCalledTimes(1);
  resolvePrune({
    pruned_count: 0,
    pruned_completed: 0,
    pruned_cancelled: 0,
    pruned_limits: 0,
    pruned_orphans: 0,
    remaining_count: 2,
    revision: 6,
    removed_titles: [],
  });
  await vi.waitFor(() => expect(orphanBtn!.disabled).toBe(false));
  expect(orphanBtn!.getAttribute('aria-busy')).toBeNull();
  // Open orphan rows are rewritten in place to cancelled+reason, never deleted:
  // the UI marks them cancelled pending archive and immediately archives them.
  expect(prunePort.mock.calls[0]).toEqual([]);
  expect(prunePort).toHaveBeenNthCalledWith(2, { onlyCancelled: true });
  expect(toastSpy).toHaveBeenCalledWith(
    'coordinatorProgress.pruneMarkedCancelled:{"count":1}',
    { variant: 'info' },
  );
  expect(toastSpy).toHaveBeenCalledWith(
    'coordinatorProgress.prunedToast:{"count":1,"remaining":1}',
    { variant: 'success' },
  );

  // 4. Direct projectPath fallback posts to /api/v4/project/coordination/progress/prune and calls retry() to refresh!
  toastSpy.mockReset();
  transportSpy.mockResolvedValueOnce({
    pruned_count: 2,
    pruned_completed: 1,
    pruned_cancelled: 1,
    pruned_orphans: 0,
    remaining_count: 3,
    revision: 7,
    removed_titles: ['Fix the folder dialog', 'Old spike'],
  });
  const directActions = actions();
  card.render({ kind: 'board', board, projectPath: '/repo/direct' }, directActions);
  const directBtn = card.el.querySelector<HTMLButtonElement>('[data-action="prune-board"]')!;
  expect(directBtn.textContent).toBe('coordinatorProgress.pruneAction');
  directBtn.click();
  await vi.waitFor(() => expect(directActions.retry).toHaveBeenCalledOnce());
  expect(transportSpy).toHaveBeenCalledWith('/api/v4/project/coordination/progress/prune', {
    method: 'POST',
    json: {
      path: '/repo/direct',
      prune_completed: true,
      prune_cancelled: true,
      prune_orphaned_dispatches: true,
    },
    onError: 'throw',
  });
  expect(toastSpy).toHaveBeenCalledWith(
    'coordinatorProgress.prunedToast:{"count":2,"remaining":3}',
    { variant: 'success' },
  );

  // 5. Failure surfaces warning toast without crashing.
  toastSpy.mockReset();
  const failPrune = vi.fn(async () => { throw new Error('Storage busy'); });
  card.render({ kind: 'board', board, projectPath: '/repo/direct' }, { ...actions(), prune: failPrune });
  card.el.querySelector<HTMLButtonElement>('[data-action="prune-board"]')!.click();
  await vi.waitFor(() => expect(toastSpy).toHaveBeenCalledWith('Storage busy', { variant: 'warning' }));
});

it('displays exact prune breakdown counts, archive preview list, and instant inline feedback badge after 1-click prune', async () => {
  toastSpy.mockReset();
  const KEY_C = 'c'.repeat(32);
  const KEY_D = 'd'.repeat(32);
  const KEY_E = 'e'.repeat(32);
  const mixedBoard: CoordinatorProgressBoard = {
    revision: 12,
    updatedAt: Date.UTC(2026, 10, 2, 11, 0),
    summary: 'Mixed board ready for cleanup',
    tasks: [
      { title: 'Active live build', status: 'in_progress' },
      { title: 'Orphaned worker row', status: 'in_progress' },
      { title: 'Stalled ended row', status: 'in_progress' },
      { title: 'Shipped feature', status: 'completed' },
      { title: 'Dropped prototype', status: 'cancelled', reason: 'Replaced' },
    ],
  };
  const keys = [KEY_A, KEY_B, KEY_C, KEY_D, KEY_E];
  const evidence: NonNullable<CoordinatorProgressState['progressEvidence']> = [
    { taskKey: KEY_A, status: 'in_progress', phase: 'active', live: true },
    { taskKey: KEY_B, status: 'in_progress', phase: 'orphaned', live: false, failureReason: 'restarted' },
    { taskKey: KEY_C, status: 'in_progress', phase: 'ended' },
    { taskKey: KEY_D, status: 'completed', phase: 'delivered' },
    { taskKey: KEY_E, status: 'cancelled', phase: 'ended' },
  ];

  const breakdown = analyzePrunableTasks(mixedBoard.tasks, keys, new Map(evidence.map(e => [e.taskKey, e])));
  expect(breakdown).toMatchObject({
    total: 3,
    completed: 1,
    cancelled: 1,
    orphaned: 1,
    stale: 1,
  });
  expect(breakdown.items.map(i => [i.category, i.title])).toEqual([
    ['orphaned', 'Orphaned worker row'],
    ['completed', 'Shipped feature'],
    ['cancelled', 'Dropped prototype'],
  ]);

  const card = createCoordinatorProgress(ports());
  const prunePort = vi.fn(async (options?: { onlyCancelled?: boolean }) => options?.onlyCancelled
    ? {
        pruned_count: 1,
        pruned_completed: 0,
        pruned_cancelled: 1,
        pruned_limits: 0,
        pruned_orphans: 0,
        remaining_count: 2,
        revision: 14,
        removed_titles: ['Orphaned worker row'],
      }
    : {
        pruned_count: 2,
        pruned_completed: 1,
        pruned_cancelled: 1,
        pruned_limits: 0,
        pruned_orphans: 0,
        remaining_count: 3,
        revision: 13,
        removed_titles: ['Shipped feature', 'Dropped prototype'],
      });
  card.render(
    { kind: 'board', board: mixedBoard, taskKeys: keys, progressEvidence: evidence, projectPath: '/repo/hygiene' },
    { ...actions(), prune: prunePort },
  );

  // Breakdown chips show exact counts for completed, cancelled, orphaned, and stale in-progress.
  const chips = [...card.el.querySelectorAll<HTMLElement>('.coordinator-progress-hygiene-chip')];
  expect(chips.map(c => [c.dataset.hygieneKind, c.textContent])).toEqual([
    ['completed', 'coordinatorProgress.pruneCount.completed:{"count":1}'],
    ['cancelled', 'coordinatorProgress.pruneCount.cancelled:{"count":1}'],
    ['orphaned', 'coordinatorProgress.pruneCount.orphaned:{"count":1}'],
    ['stale', 'coordinatorProgress.pruneCount.stale:{"count":1}'],
  ]);

  // Archive preview disclosure is collapsed by default and lists every task that will move to Task history once opened.
  const preview = card.el.querySelector<HTMLDetailsElement>('.coordinator-progress-prune-preview')!;
  expect(preview).not.toBeNull();
  expect(preview.open).toBe(false);
  expect(preview.querySelector('summary')?.textContent).toBe('coordinatorProgress.prunePreviewToggle:{"count":3}');
  expect(preview.querySelector('.coordinator-progress-prune-preview-body')).toBeNull();
  preview.open = true; preview.dispatchEvent(new Event('toggle'));
  const previewTitles = [...preview.querySelectorAll('.coordinator-progress-prune-preview-title')].map(n => n.textContent);
  expect(previewTitles).toEqual(['Orphaned worker row', 'Shipped feature', 'Dropped prototype']);

  // Clicking 1-click prune removes finished rows, marks the converted orphan cancelled,
  // follows up with prune_cancelled to archive it, and paints the combined feedback badge.
  toastSpy.mockReset();
  card.el.querySelector<HTMLButtonElement>('[data-action="prune-board"]')!.click();
  await vi.waitFor(() => {
    const feedback = card.el.querySelector<HTMLElement>('.coordinator-progress-prune-feedback');
    expect(feedback).not.toBeNull();
    expect(feedback?.dataset.tone).toBe('success');
    expect(feedback?.textContent).toBe('coordinatorProgress.prunedToast:{"count":3,"remaining":2}');
  });
  expect(prunePort).toHaveBeenNthCalledWith(2, { onlyCancelled: true });
  expect(toastSpy).toHaveBeenCalledWith(
    'coordinatorProgress.pruneMarkedCancelled:{"count":1}',
    { variant: 'info' },
  );
});

it('classifies all pending wait categories transparently, flags dangling decisions, separates terminal limits, and wires 1-click revive & archive-limits actions', async () => {
  toastSpy.mockReset();
  transportSpy.mockReset();
  const K_READY = '1'.repeat(32);
  const K_DECISION = '2'.repeat(32);
  const K_DANGLING = '3'.repeat(32);
  const K_EXT = '4'.repeat(32);
  const K_LIMIT = '5'.repeat(32);
  const K_ZOMBIE = '6'.repeat(32);

  const richBoard: CoordinatorProgressBoard = {
    revision: 21,
    updatedAt: Date.UTC(2026, 10, 2, 11, 30),
    summary: 'Pending transparency board',
    tasks: [
      { title: 'Dispatch benchmark', status: 'pending', blocker: { kind: 'next_action', action: 'Run eval suite' } },
      { title: 'Approve GPU split', status: 'pending', blocker: { kind: 'needs_owner_decision', questionId: 'guid-live-1', question: 'Keep 4 GPUs?' } },
      { title: 'Ghost owner decision', status: 'pending', blocker: { kind: 'needs_owner_decision', questionId: 'fabricated-qid', question: 'Pick wording' } },
      { title: 'Wait for free GPU', status: 'pending', blocker: { kind: 'needs_external_resource', resource: 'GPU 0', check: 'nvidia-smi free > 40GB', ownerAction: 'Wait for GPU slot' } },
      { title: 'Unsupported H200 tier', status: 'pending', blocker: { kind: 'needs_external_resource', resource: 'H200 node', check: 'ssh', unavailable: true, limit: 'Not provisioned' } },
      { title: 'Zombie pending dispatch', status: 'pending', blocker: { kind: 'active_dispatch', assignmentId: 'asgn-dead-7' } },
    ],
  };
  const keys = [K_READY, K_DECISION, K_DANGLING, K_EXT, K_LIMIT, K_ZOMBIE];
  const evidence: NonNullable<CoordinatorProgressState['progressEvidence']> = [
    { taskKey: K_READY, status: 'pending', phase: 'ready_to_dispatch', waitKind: 'ready_to_dispatch', live: false },
    { taskKey: K_DECISION, status: 'pending', phase: 'waiting', waitKind: 'owner_decision', questionId: 'guid-live-1', live: false },
    { taskKey: K_DANGLING, status: 'pending', phase: 'dangling_decision', waitKind: 'dangling_decision', questionId: 'fabricated-qid', live: false },
    { taskKey: K_EXT, status: 'pending', phase: 'waiting', waitKind: 'external_resource', live: false },
    { taskKey: K_LIMIT, status: 'pending', phase: 'limit', waitKind: 'terminal_limit', live: false },
    { taskKey: K_ZOMBIE, status: 'pending', phase: 'orphaned', waitKind: 'orphaned_dispatch', assignmentId: 'asgn-dead-7', live: false, failureReason: 'no_live_worker' },
  ];
  const openQuestions: NonNullable<CoordinatorProgressState['openQuestions']> = [
    {
      conversationId: 'coord-1',
      turnId: 'turn-q-1',
      ordinal: 9,
      guidanceId: 'guid-live-1',
      blocking: true,
      question: 'Keep 4 GPUs?',
      defaultText: '',
      createdAt: Date.UTC(2026, 10, 2, 11, 0),
    },
  ];

  // analyzePrunableTasks must count BOTH terminal limits AND pending orphaned dispatches!
  const breakdown = analyzePrunableTasks(richBoard.tasks, keys, new Map(evidence.map(e => [e.taskKey, e])));
  expect(breakdown).toMatchObject({ total: 2, completed: 0, cancelled: 0, limits: 1, orphaned: 1, stale: 0 });
  expect(breakdown.items.map(i => [i.category, i.title])).toEqual([
    ['limit', 'Unsupported H200 tier'],
    ['orphaned', 'Zombie pending dispatch'],
  ]);

  const revivePort = vi.fn(async () => ({
    woke: true,
    disposition: 'woken' as const,
    projectPath: '/repo/transparent',
    conversationId: 'coord-1',
    wakeKey: 'owner-revive:1',
    targetedCount: 1,
    counts: { readyToDispatch: 0, danglingDecision: 1, orphanedDispatch: 0, externalResource: 0 },
    targetedTitles: ['Ghost owner decision'],
  }));
  let pruneArchived = 0;
  const prunePort = vi.fn(async (options?: { onlyCancelled?: boolean; onlyLimits?: boolean; includeLimits?: boolean }) => {
    if (options?.onlyCancelled) {
      pruneArchived += 1;
      return {
        pruned_count: 1,
        pruned_completed: 0,
        pruned_cancelled: 1,
        pruned_limits: 0,
        pruned_orphans: 0,
        remaining_count: pruneArchived <= 1 ? 5 : 4,
        revision: 21 + pruneArchived,
        removed_titles: [pruneArchived <= 1 ? 'Unsupported H200 tier' : 'Zombie pending dispatch'],
      };
    }
    return options?.onlyLimits
      ? {
          pruned_count: 0,
          pruned_completed: 0,
          pruned_cancelled: 0,
          pruned_limits: 0,
          pruned_orphans: 0,
          remaining_count: 6,
          revision: 22,
          removed_titles: [],
        }
      : {
          pruned_count: 0,
          pruned_completed: 0,
          pruned_cancelled: 0,
          pruned_limits: 0,
          pruned_orphans: 0,
          remaining_count: 5,
          revision: 23,
          removed_titles: [],
        };
  });
  const openQuestionPort = vi.fn();

  const card = createCoordinatorProgress(ports());
  card.render(
    {
      kind: 'board',
      board: richBoard,
      taskKeys: keys,
      progressEvidence: evidence,
      openQuestions,
      projectPath: '/repo/transparent',
    },
    { ...actions(), revive: revivePort, prune: prunePort, openQuestion: openQuestionPort },
  );

  // Active waits list has 5 rows; terminal limit is visually separated into `.coordinator-progress-limits`.
  const activeRows = [...card.el.querySelectorAll<HTMLLIElement>(':scope > .coordinator-progress-body > .coordinator-progress-content > .coordinator-progress-tasks > li')];
  expect(activeRows.map(r => r.dataset.waitKind)).toEqual([
    'ready_to_dispatch', 'owner_decision', 'dangling_decision', 'external_resource', 'orphaned_dispatch',
  ]);
  const limitSection = card.el.querySelector<HTMLElement>('.coordinator-progress-limits')!;
  expect(limitSection).not.toBeNull();
  const limitRows = [...limitSection.querySelectorAll<HTMLLIElement>('.coordinator-progress-tasks > li')];
  expect(limitRows).toHaveLength(1);
  expect(limitRows[0].dataset.waitKind).toBe('terminal_limit');
  expect(limitRows[0].dataset.status).toBe('limited');

  // Dangling decision renders clear notice + dedicated revive button.
  const danglingRow = activeRows[2];
  expect(danglingRow.querySelector('.coordinator-progress-dangling-note')?.textContent).toBe('coordinatorProgress.danglingNotice');
  const danglingBtn = danglingRow.querySelector<HTMLButtonElement>('[data-action="revive-task"]')!;
  expect(danglingBtn.textContent).toBe('coordinatorProgress.reviveRow.dangling');
  danglingBtn.click();
  await vi.waitFor(() => expect(revivePort).toHaveBeenCalledWith({
    task_keys: [K_DANGLING],
    mode: 'dangling_decision',
  }));

  // Live owner decision links directly to openQuestionPort via 1-click answer button.
  const decisionBtn = activeRows[1].querySelector<HTMLButtonElement>('[data-action="answer-question"]')!;
  expect(decisionBtn.textContent).toBe('coordinatorProgress.answerQuestion');
  decisionBtn.click();
  expect(openQuestionPort).toHaveBeenCalledWith(openQuestions[0]);

  // Actionable external wait shows recheck & wake button.
  const extBtn = activeRows[3].querySelector<HTMLButtonElement>('[data-action="revive-task"]')!;
  expect(extBtn.textContent).toBe('coordinatorProgress.reviveRow.external');
  extBtn.click();
  await vi.waitFor(() => expect(revivePort).toHaveBeenCalledWith({
    task_keys: [K_EXT],
    mode: 'external_resource',
  }));

  // Separated limits section offers 1-click archive-limits: prune_limits only marks the
  // row cancelled, then the follow-up prune_cancelled archives it.
  const archiveLimitsBtn = limitSection.querySelector<HTMLButtonElement>('[data-action="archive-limits"]')!;
  expect(archiveLimitsBtn.textContent).toBe('coordinatorProgress.archiveLimitsAction');
  archiveLimitsBtn.click();
  await vi.waitFor(() => expect(prunePort).toHaveBeenCalledWith({ onlyCancelled: true }));
  expect(prunePort).toHaveBeenNthCalledWith(1, { onlyLimits: true });
  expect(prunePort).toHaveBeenNthCalledWith(2, { onlyCancelled: true });

  // Board-level 1-click revive button wakes all 4 revivable tasks.
  const reviveAllBtn = card.el.querySelector<HTMLButtonElement>('[data-action="revive-board"]')!;
  expect(reviveAllBtn.dataset.reviveCount).toBe('4');
  reviveAllBtn.click();
  await vi.waitFor(() => expect(revivePort).toHaveBeenCalledWith({ mode: 'all' }));

  // Hygiene chips include limits count and main prune passes includeLimits: true when limits > 0.
  const limitChip = card.el.querySelector<HTMLElement>('.coordinator-progress-hygiene-chip[data-hygiene-kind="limit"]');
  expect(limitChip?.textContent).toBe('coordinatorProgress.pruneCount.limits:{"count":1}');
  card.el.querySelector<HTMLButtonElement>('[data-action="prune-board"]')!.click();
  await vi.waitFor(() => expect(prunePort).toHaveBeenCalledWith({ includeLimits: true }));
  await vi.waitFor(() => expect(pruneArchived).toBe(2));
});

it('leaves .coordinator-progress-content empty while folded, keeps footer mounted, and populates tasks on toggle open', () => {
  const footer = document.createElement('div');
  footer.className = 'router-worker-model';
  const p = ports({ open: false, footer });
  const a = actions();
  const card = createCoordinatorProgress(p);
  card.render({ kind: 'board', board, translation }, a);

  expect(card.el.open).toBe(false);
  expect(card.el.querySelector('.coordinator-progress-summary')?.textContent).toBe('两项进行中，一项已完成。');
  expect(card.el.querySelector('.coordinator-progress-tally')?.textContent)
    .toBe('coordinatorProgress.sidebar.active:{"count":2} · coordinatorProgress.sidebar.waiting:{"count":1}');
  expect(card.el.querySelector('.coordinator-progress-updated')).not.toBeNull();
  const content = card.el.querySelector<HTMLElement>('.coordinator-progress-content')!;
  expect(content.childNodes).toHaveLength(0);
  expect(card.el.querySelector('.coordinator-progress-actions > .router-worker-model')).toBe(footer);
  const originalToggle = [...card.el.querySelectorAll<HTMLButtonElement>('.coordinator-progress-commands > button')]
    .find(button => button.textContent === 'chat.bilingualOriginal')!;
  expect(originalToggle.hidden).toBe(false);

  // Opening the card synchronously mounts the full task list without waiting for another render call.
  card.el.open = true;
  card.el.dispatchEvent(new Event('toggle'));
  expect(p.toggle).toHaveBeenCalledWith(true);
  expect(titles(content)).toEqual(['调研民宿', 'Stop the page flicker', 'Summarize the article']);
  expect(card.el.querySelector('.coordinator-progress-actions > .router-worker-model')).toBe(footer);

  // Folding and receiving a newer snapshot clears task DOM while keeping head and footer intact.
  card.el.open = false;
  card.el.dispatchEvent(new Event('toggle'));
  card.render({ kind: 'board', board: { ...board, revision: 3, summary: 'Updated while folded.' } }, a);
  expect(content.childNodes).toHaveLength(0);
  expect(card.el.querySelector('.coordinator-progress-summary')?.textContent).toBe('Updated while folded.');
  expect(originalToggle.hidden).toBe(true);
  expect(card.el.querySelector('.coordinator-progress-actions > .router-worker-model')).toBe(footer);
  // Re-opening renders the updated snapshot immediately.
  card.el.open = true;
  card.el.dispatchEvent(new Event('toggle'));
  expect(titles(content)).toEqual(['Research homestays', 'Stop the page flicker', 'Summarize the article']);
});

it('defers prune preview body DOM until the preview disclosure is opened', () => {
  const card = createCoordinatorProgress(ports({ open: true }));
  card.render({ kind: 'board', board, projectPath: '/repo/lazy-preview' }, { ...actions(), prune: vi.fn() });
  const preview = card.el.querySelector<HTMLDetailsElement>('.coordinator-progress-prune-preview')!;
  expect(preview.open).toBe(false);
  expect(preview.querySelector('.coordinator-progress-prune-preview-body')).toBeNull();
  expect(preview.querySelectorAll('.coordinator-progress-prune-preview-item')).toHaveLength(0);

  preview.open = true;
  preview.dispatchEvent(new Event('toggle'));
  expect(preview.querySelector('.coordinator-progress-prune-preview-body')).not.toBeNull();
  expect([...preview.querySelectorAll('.coordinator-progress-prune-preview-title')].map(n => n.textContent))
    .toEqual(['Fix the folder dialog', 'Old spike']);
});


it('shows distinct project owner labels when projects share one coordinatorTitle', () => {
  const shared = 'Project coordinator';
  const summary = {
    router: null,
    watchdog: null,
    projects: [
      { kind: 'project' as const, projectPath: '/srv/alpha', conversationId: 'a', coordinatorTitle: shared },
      { kind: 'project' as const, projectPath: '/srv/beta', conversationId: 'b', coordinatorTitle: shared },
    ],
  } as unknown as Parameters<typeof coordinatorOwnerLabel>[1];
  const actionPorts: CoordinatorProgressActions = { history: vi.fn(), retry: vi.fn(), openOverview: vi.fn() };
  const renderCard = (folderName: string, projectPath: string) => {
    const card = createCoordinatorProgress({ open: false, finishedOpen: false, toggle: vi.fn(), toggleFinished: vi.fn() });
    card.render({ kind: 'board', board, ownerLabel: coordinatorOwnerLabel({ kind: 'project', projectPath, folderName }, summary) }, actionPorts);
    return card;
  };
  const alpha = renderCard('Alpha', '/srv/alpha');
  const beta = renderCard('Beta', '/srv/beta');
  expect(alpha.el.querySelector('.coordinator-progress-owner')?.textContent).toBe('Alpha · Project coordinator');
  expect(beta.el.querySelector('.coordinator-progress-owner')?.textContent).toBe('Beta · Project coordinator');
  expect(alpha.el.querySelector('.coordinator-progress-title')?.textContent)
    .toBe('coordinatorProgress.title · Alpha · Project coordinator');
  expect(beta.el.querySelector('.coordinator-progress-title')?.textContent)
    .toBe('coordinatorProgress.title · Beta · Project coordinator');
  // The same label resolver feeds the overview entry button on the header.
  expect(alpha.el.querySelector('.coordinator-progress-overview-entry')?.textContent).toBe('coordinatorProgress.overviewEntry');
});

it('marks limit rows cancelled when prune_limits deletes nothing and posts a follow-up prune_cancelled archive', async () => {
  toastSpy.mockReset();
  transportSpy.mockReset();
  const K_LIMIT = '5'.repeat(32);
  const limitBoard: CoordinatorProgressBoard = {
    revision: 30,
    updatedAt: Date.UTC(2026, 10, 2, 12, 0),
    summary: 'One terminal limit',
    tasks: [
      {
        title: 'Unsupported H200 tier', status: 'pending',
        blocker: { kind: 'needs_external_resource', resource: 'H200 node', check: 'ssh', unavailable: true, limit: 'Not provisioned' },
      },
    ],
  };
  const evidence: NonNullable<CoordinatorProgressState['progressEvidence']> = [
    { taskKey: K_LIMIT, status: 'pending', phase: 'limit', waitKind: 'terminal_limit', live: false },
  ];
  transportSpy
    .mockResolvedValueOnce({
      pruned_count: 0,
      pruned_completed: 0,
      pruned_cancelled: 0,
      pruned_limits: 0,
      pruned_orphans: 0,
      remaining_count: 1,
      revision: 31,
      removed_titles: [],
    })
    .mockResolvedValueOnce({
      pruned_count: 1,
      pruned_completed: 0,
      pruned_cancelled: 1,
      pruned_limits: 0,
      pruned_orphans: 0,
      remaining_count: 0,
      revision: 32,
      removed_titles: ['Unsupported H200 tier'],
    });
  const card = createCoordinatorProgress(ports());
  const retry = vi.fn();
  card.render(
    { kind: 'board', board: limitBoard, taskKeys: [K_LIMIT], progressEvidence: evidence, projectPath: '/repo/limits' },
    { history: vi.fn(), retry },
  );
  card.el.querySelector<HTMLButtonElement>('[data-action="archive-limits"]')!.click();
  await vi.waitFor(() => expect(retry).toHaveBeenCalledOnce());
  expect(transportSpy).toHaveBeenNthCalledWith(1, '/api/v4/project/coordination/progress/prune', {
    method: 'POST',
    json: {
      path: '/repo/limits',
      prune_completed: false,
      prune_cancelled: false,
      prune_limits: true,
      prune_orphaned_dispatches: false,
    },
    onError: 'throw',
  });
  expect(transportSpy).toHaveBeenNthCalledWith(2, '/api/v4/project/coordination/progress/prune', {
    method: 'POST',
    json: { path: '/repo/limits', prune_cancelled: true },
    onError: 'throw',
  });
  expect(toastSpy).toHaveBeenCalledWith(
    'coordinatorProgress.pruneMarkedCancelled:{"count":1}',
    { variant: 'info' },
  );
  await vi.waitFor(() => {
    const feedback = card.el.querySelector<HTMLElement>('.coordinator-progress-prune-feedback');
    expect(feedback?.dataset.tone).toBe('success');
    expect(feedback?.textContent).toBe('coordinatorProgress.prunedToast:{"count":1,"remaining":0}');
  });
});

it('classifies owner-required needs_external_resource as owner_action with human-first copy, collapsed check details, and direct handle/recheck buttons', async () => {
  const K_OA = '9'.repeat(32);
  const oaBoard: CoordinatorProgressBoard = {
    revision: 45,
    updatedAt: Date.UTC(2026, 11, 21, 5, 0),
    summary: 'Waiting on canonical checkout cleanup',
    tasks: [
      {
        title: '修复 P0 成本分支落地',
        status: 'pending',
        blocker: {
          kind: 'needs_external_resource',
          resource: 'canonical checkout 重叠 26 个路径',
          check: 'git status --porcelain overlap == 0',
          ownerAction: '让持有重叠改动的 owner 会话提交或移走它们',
        },
      },
    ],
  };
  const openAttentionItem = vi.fn();
  const revive = vi.fn(async () => ({
    woke: true,
    disposition: 'woken' as const,
    conversationId: 'coord-1',
    projectPath: '/repo/tofu',
    targetedCount: 1,
    counts: { readyToDispatch: 0, danglingDecision: 0, orphanedDispatch: 0, externalResource: 0, ownerAction: 1 },
    targetedTitles: ['修复 P0 成本分支落地'],
  }));
  const card = createCoordinatorProgress(ports());
  card.render(
    { kind: 'board', board: oaBoard, taskKeys: [K_OA], projectPath: '/repo/tofu' },
    { history: vi.fn(), retry: vi.fn(), openAttentionItem, revive },
  );

  const row = card.el.querySelector<HTMLLIElement>('.coordinator-progress-task')!;
  expect(row.dataset.waitKind).toBe('owner_action');
  expect(row.querySelector('.coordinator-progress-wait-kind')?.textContent).toBe('coordinatorProgress.waitKind.owner_action');
  // Human-first note leads with ownerAction, while git check is collapsed inside <details>
  expect(row.querySelector('.coordinator-progress-task-note')?.textContent).toContain('让持有重叠改动的 owner 会话提交或移走它们');
  const details = row.querySelector<HTMLDetailsElement>('.coordinator-progress-check-details')!;
  expect(details.open).toBe(false);
  expect(details.querySelector('code')?.textContent).toContain('git status --porcelain');

  // Actionability invariant: both "去处理" (Attention Center) and "我已处理，复检" (owner_action revive) exist
  const handleBtn = row.querySelector<HTMLButtonElement>('[data-action="open-attention"]')!;
  handleBtn.click();
  expect(openAttentionItem).toHaveBeenCalledWith({ taskKey: K_OA });

  const recheckBtn = row.querySelector<HTMLButtonElement>('[data-action="revive-task"][data-wait-kind="owner_action"]')!;
  recheckBtn.click();
  await vi.waitFor(() => expect(revive).toHaveBeenCalledWith({
    task_keys: [K_OA],
    mode: 'owner_action',
  }));
  // Global "revive all" button must NOT appear because owner_action is not autonomously revivable
  expect(card.el.querySelector('[data-action="revive-board"]')).toBeNull();
});

it('pins orphaned failed tasks below live running tasks and renders 1-line worker error summaries outside raw JSON details', () => {
  const K_LIVE = '1'.repeat(32);
  const K_ORPH = '2'.repeat(32);
  const K_NEUTRAL = '3'.repeat(32);
  const K_PEND = '4'.repeat(32);
  const card = createCoordinatorProgress(ports());
  const current: CoordinatorProgressBoard = {
    ...board,
    tasks: [
      { title: 'Pending later task', status: 'pending' },
      { title: 'Unverified neutral task', status: 'in_progress' },
      { title: 'Failed orphaned task', status: 'in_progress' },
      { title: 'Live active task', status: 'in_progress' },
    ],
  };
  const progressEvidence: NonNullable<CoordinatorProgressState['progressEvidence']> = [
    { taskKey: K_NEUTRAL, status: 'in_progress', phase: 'unverified' },
    {
      taskKey: K_ORPH,
      status: 'in_progress',
      phase: 'orphaned',
      live: false,
      failureReason: 'quota_exhausted',
      assignmentId: 'asgn-orph-1',
      conversationId: 'worker-orph-1',
    },
    {
      taskKey: K_LIVE,
      status: 'in_progress',
      phase: 'active',
      live: true,
      assignmentId: 'asgn-live-1',
      conversationId: 'worker-live-1',
    },
  ];
  card.render(
    { kind: 'board', board: current, taskKeys: [K_PEND, K_NEUTRAL, K_ORPH, K_LIVE], progressEvidence },
    actions(),
  );
  const orderedTitles = [...card.el.querySelectorAll('.coordinator-progress-task-title')].map((el) => el.textContent);
  expect(orderedTitles).toEqual([
    'Live active task',
    'Failed orphaned task',
    'Unverified neutral task',
    'Pending later task',
  ]);
  const orphFact = card.el.querySelector<HTMLElement>('[data-assignment-id="asgn-orph-1"]')!;
  const workerErr = orphFact.querySelector<HTMLElement>('.coordinator-progress-worker-error')!;
  expect(workerErr).not.toBeNull();
  expect(workerErr.textContent).toBe('coordinatorProgress.orphanReason.quota_exhausted');
  // Error summary lives outside the collapsed JSON protocol details element.
  expect(workerErr.closest('.coordinator-progress-evidence-details')).toBeNull();
});
