// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import type { CoordinatorProgressHistoryPage, CoordinatorProgressHistoryTask } from '../api/project-coordination.generated';
import { createCoordinatorTaskHistory, type CoordinatorTaskHistoryQuery } from './coordinator-task-history';
import { appendPage, historyRows, rowOffsets, visibleRange } from './coordinator-task-history-model';

const i18n = vi.hoisted(() => ({ tag: '' }));
vi.mock('../i18n', () => ({
  t: (key: string, args?: Record<string, unknown>) => {
    const body = args ? `${key}:${JSON.stringify(args)}` : key;
    return i18n.tag ? `${i18n.tag}${body}` : body;
  },
}));

const NOW = Date.UTC(2026, 10, 11, 12, 0);
const PAGE = 64;
const ROW = { group: 36, task: 84 };

function task(index: number, extra: Partial<CoordinatorProgressHistoryTask> = {}): CoordinatorProgressHistoryTask {
  return { key: index.toString(16).padStart(32, '0'), title: `Task ${index}`, status: 'completed', onBoard: false, dropped: false,
    firstSeenAt: NOW - 86_400_000, lastSeenAt: NOW - 3_600_000, changedAt: NOW - index * 1000, progress: `Note ${index}`, ...extra };
}

type Counts = CoordinatorProgressHistoryPage['counts'];
const countsOf = (tasks: CoordinatorProgressHistoryTask[]): Counts => {
  const counts: Counts = { in_progress: 0, pending: 0, dropped: 0, completed: 0, cancelled: 0 };
  for (const item of tasks) counts[item.dropped ? 'dropped' : item.status]++;
  return counts;
};

/** A server over a fixed history: 64-task pages with an offset cursor, filtered like the API. */
function server(all: () => CoordinatorProgressHistoryTask[]) {
  const reads: CoordinatorTaskHistoryQuery[] = [];
  const read = vi.fn(async (query: CoordinatorTaskHistoryQuery, _signal: AbortSignal): Promise<CoordinatorProgressHistoryPage> => {
    reads.push(query);
    const needle = (query.q ?? '').toLowerCase();
    const matching = all().filter(item => !needle || item.title.toLowerCase().includes(needle) || (item.progress ?? '').toLowerCase().includes(needle));
    const shown = matching.filter(item => !query.group || (item.dropped ? 'dropped' : item.status) === query.group);
    const start = query.cursor ? Number(query.cursor) : 0;
    const tasks = shown.slice(start, start + PAGE);
    const more = start + PAGE < shown.length;
    return { projectPath: '/project', conversationId: 'leader', bindingRevision: 1, recorded: true, counts: countsOf(matching),
      tasks, nextCursor: more ? String(start + PAGE) : null, coverage: more ? 'page' : 'complete' };
  });
  return { read, reads };
}

let observers: Array<() => void> = [];
beforeEach(() => {
  observers = [];
  vi.stubGlobal('ResizeObserver', class { constructor(callback: () => void) { observers.push(callback); } observe() {} disconnect() {} });
});
afterEach(() => { vi.unstubAllGlobals(); document.body.replaceChildren(); });

function mount(all: () => CoordinatorProgressHistoryTask[], height = 600) {
  const api = server(all);
  let changed = () => {};
  const unsubscribe = vi.fn();
  const view = createCoordinatorTaskHistory({ read: api.read, now: () => NOW,
    subscribe: listener => { changed = listener; return unsubscribe; } });
  document.body.append(view.el);
  const viewport = view.el.querySelector<HTMLElement>('.coordinator-history-viewport')!;
  Object.defineProperty(viewport, 'clientHeight', { configurable: true, get: () => height });
  const scroll = (top: number) => { viewport.scrollTop = top; viewport.dispatchEvent(new Event('scroll')); };
  const rows = () => [...view.el.querySelectorAll<HTMLElement>('.coordinator-history-task')];
  const titles = () => rows().map(row => row.querySelector('.coordinator-history-task-title')!.textContent);
  return { view, api, viewport, scroll, rows, titles, unsubscribe, changed: () => changed() };
}

it('groups loaded tasks under one heading per group and finds the visible window by binary search', () => {
  const tasks = [task(1, { status: 'in_progress', onBoard: true }), task(2, { status: 'in_progress', dropped: true }), task(3), task(4)];
  const counts = countsOf(tasks);
  const rows = historyRows(tasks, 'all', counts);
  expect(rows.map(row => row.kind === 'group' ? `#${row.group}:${row.count}` : row.task.title)).toEqual([
    '#in_progress:1', 'Task 1', '#dropped:1', 'Task 2', '#completed:2', 'Task 3', 'Task 4']);
  expect(historyRows(tasks, 'completed', counts).every(row => row.kind === 'task')).toBe(true);
  const offsets = rowOffsets(rows, ROW);
  expect([...offsets]).toEqual([0, 36, 120, 156, 240, 276, 360, 444]);
  expect(visibleRange(offsets, 0, 100)).toEqual([0, 2]);
  expect(visibleRange(offsets, 130, 100)).toEqual([2, 4]);
  expect(visibleRange(offsets, 440, 100)).toEqual([6, 7]);
  expect(visibleRange(offsets, 0, 0)).toEqual([0, 0]);
  // A task a board write moved between two page reads is shown once.
  expect(appendPage([task(1), task(2)], [task(2), task(3)]).map(item => item.title)).toEqual(['Task 1', 'Task 2', 'Task 3']);
});

it('renders only the rows in view, with each task\'s status, due outcome, dates and dropped marker', async () => {
  const tasks = [
    task(1, { status: 'in_progress', onBoard: true, due: '2026-11-12T20:00:00+08:00', dueAt: NOW + 86_400_000, dueOutcome: 'open' }),
    task(2, { status: 'in_progress', dropped: true, departedAt: NOW - 600_000, formerTitles: ['Task two (draft)'] }),
    ...Array.from({ length: 40 }, (_, index) => task(index + 3, index === 0
      ? { due: '2026-11-10T20:00:00+08:00', dueAt: NOW - 86_400_000, completedAt: NOW - 90_000_000, dueOutcome: 'met' } : {})),
  ];
  const m = mount(() => tasks, 300);
  await vi.waitFor(() => expect(m.rows().length).toBeGreaterThan(0));
  // 300px shows the in-progress heading, two task rows and the next heading: never all 42 tasks.
  expect(m.titles()).toEqual(['Task 1', 'Task 2', 'Task 3']);
  const [current, dropped, met] = m.rows();
  expect(current.dataset.status).toBe('in_progress');
  expect(current.querySelector('[data-kind="board"]')?.textContent).toBe('coordinatorHistory.onBoard');
  expect(current.querySelector('[data-kind="due-open"]')?.textContent).toMatch(/^coordinatorHistory\.due\.open:/);
  expect(dropped.dataset.dropped).toBe('true');
  expect(dropped.querySelector('[data-kind="dropped"]')?.textContent).toBe('coordinatorHistory.group.dropped');
  expect(dropped.querySelector('.coordinator-history-task-meta')?.textContent).toContain('coordinatorHistory.formerTitles');
  expect(dropped.title).toContain('Task two (draft)');
  expect(dropped.querySelector('.coordinator-history-task-note')?.textContent).toBe('coordinatorHistory.removalUnknown');
  expect(dropped.textContent).not.toContain('Note 2');
  expect(met.querySelector('[data-kind="due-met"]')).not.toBeNull();
  expect(met.querySelector('.coordinator-history-task-note')?.textContent).toBe('Note 3');
  expect(current.getAttribute('aria-posinset')).toBe('1');
  expect(current.getAttribute('aria-setsize')).toBe('42');
  const chips = [...m.view.el.querySelectorAll<HTMLButtonElement>('[data-history-filter]')];
  expect(chips.map(chip => chip.textContent)).toEqual([
    'coordinatorHistory.chip:{"label":"coordinatorHistory.group.all","n":42}',
    'coordinatorHistory.chip:{"label":"coordinatorHistory.group.in_progress","n":1}',
    'coordinatorHistory.chip:{"label":"coordinatorHistory.group.pending","n":0}',
    'coordinatorHistory.chip:{"label":"coordinatorHistory.group.dropped","n":1}',
    'coordinatorHistory.chip:{"label":"coordinatorHistory.group.completed","n":40}',
    'coordinatorHistory.chip:{"label":"coordinatorHistory.group.cancelled","n":0}']);
  expect(chips[0].getAttribute('aria-pressed')).toBe('true');
  m.view.destroy();
  expect(m.unsubscribe).toHaveBeenCalledOnce();
});

it('loads the next page only when the end of the loaded rows comes into view', async () => {
  const tasks = Array.from({ length: 150 }, (_, index) => task(index));
  const m = mount(() => tasks);
  await vi.waitFor(() => expect(m.rows().length).toBeGreaterThan(0));
  expect(m.api.read).toHaveBeenCalledOnce();
  m.scroll(36 + 30 * ROW.task);
  expect(m.api.read).toHaveBeenCalledOnce();
  m.scroll(36 + 64 * ROW.task - 600);
  await vi.waitFor(() => expect(m.api.read).toHaveBeenCalledTimes(2));
  expect(m.api.reads[1]).toEqual({ cursor: '64' });
  await vi.waitFor(() => expect(m.viewport.querySelector<HTMLElement>('.coordinator-history-rows')!.style.height).toBe(`${36 + 128 * ROW.task}px`));
  m.scroll(36 + 150 * ROW.task);
  await vi.waitFor(() => expect(m.api.read).toHaveBeenCalledTimes(3));
  await vi.waitFor(() => expect(m.titles()).toContain('Task 149'));
  m.scroll(36 + 150 * ROW.task);
  expect(m.api.read).toHaveBeenCalledTimes(3);
  m.view.destroy();
});

it('filters and searches through the server, from the first page', async () => {
  const tasks = [task(1, { status: 'in_progress', onBoard: true }), task(2, { title: '修复侧边栏' }), task(3, { status: 'cancelled' })];
  const m = mount(() => tasks);
  await vi.waitFor(() => expect(m.rows()).toHaveLength(3));
  m.view.el.querySelector<HTMLButtonElement>('[data-history-filter="cancelled"]')!.click();
  await vi.waitFor(() => expect(m.titles()).toEqual(['Task 3']));
  expect(m.api.reads.at(-1)).toEqual({ group: 'cancelled' });
  expect(m.view.el.querySelector('.coordinator-history-group')).toBeNull();
  const input = m.view.el.querySelector<HTMLInputElement>('input[type="search"]')!;
  input.value = '侧边栏'; input.dispatchEvent(new Event('input'));
  await vi.waitFor(() => expect(m.view.el.querySelector('.coordinator-history-status')?.textContent).toBe('coordinatorHistory.noMatch'));
  expect(m.api.reads.at(-1)).toEqual({ group: 'cancelled', q: '侧边栏' });
  m.view.el.querySelector<HTMLButtonElement>('[data-history-filter="all"]')!.click();
  await vi.waitFor(() => expect(m.titles()).toEqual(['修复侧边栏']));
  expect(m.api.reads.at(-1)).toEqual({ q: '侧边栏' });
  // An IME composition searches once, when the text is committed.
  input.value = 'Tas'; input.dispatchEvent(new InputEvent('input', { isComposing: true }));
  expect(m.api.reads.at(-1)).toEqual({ q: '侧边栏' });
  input.dispatchEvent(new Event('compositionend'));
  await vi.waitFor(() => expect(m.api.reads.at(-1)).toEqual({ q: 'Tas' }));
  m.view.destroy();
});

it('never pages a failed search with a cursor from the previous query', async () => {
  const tasks = Array.from({ length: PAGE + 1 }, (_, index) => task(index));
  const m = mount(() => tasks);
  await vi.waitFor(() => expect(m.rows().length).toBeGreaterThan(0));
  const input = m.view.el.querySelector<HTMLInputElement>('input[type="search"]')!;
  m.api.read.mockRejectedValueOnce(new Error('Unavailable'));
  input.value = 'Task 64';
  input.dispatchEvent(new Event('input'));
  const retry = await vi.waitUntil(() => m.view.el.querySelector<HTMLButtonElement>('.coordinator-history-status button'));
  m.scroll(ROW.group + PAGE * ROW.task - 600);
  expect(m.api.read.mock.calls.map(([query]) => query)).toEqual([{}, { q: 'Task 64' }]);
  expect(m.rows()).toHaveLength(0);
  expect(m.view.el.querySelector('[data-history-filter="all"]')?.textContent).toBe('coordinatorHistory.group.all');
  retry.click();
  await vi.waitFor(() => expect(m.titles()).toEqual(['Task 64']));
  expect(m.api.reads.at(-1)).toEqual({ q: 'Task 64' });
  m.view.destroy();
});

it('retires a pending page on a group change and keeps focus on the selected filter', async () => {
  const tasks = [...Array.from({ length: PAGE }, (_, index) => task(index)), task(PAGE, { status: 'cancelled' })];
  const m = mount(() => tasks);
  await vi.waitFor(() => expect(m.rows().length).toBeGreaterThan(0));
  m.scroll(ROW.group + PAGE * ROW.task - 600);
  const pending = m.api.read.mock.calls[1][1];
  const filter = m.view.el.querySelector<HTMLButtonElement>('[data-history-filter="cancelled"]')!;
  filter.focus();
  filter.click();
  expect(pending.aborted).toBe(true);
  expect(m.rows()).toHaveLength(0);
  expect(m.viewport.querySelector('[role="feed"]')?.getAttribute('aria-busy')).toBe('true');
  await vi.waitFor(() => expect(m.titles()).toEqual(['Task 64']));
  expect(document.activeElement).toBe(filter);
  expect(filter.getAttribute('aria-pressed')).toBe('true');
  expect(m.api.reads).toEqual([{}, { cursor: '64' }, { group: 'cancelled' }]);
  m.view.destroy();
});

it('keeps the loaded pages and reading position through a failed refresh and retry', async () => {
  const tasks = Array.from({ length: PAGE + 1 }, (_, index) => task(index));
  const m = mount(() => tasks);
  await vi.waitFor(() => expect(m.rows().length).toBeGreaterThan(0));
  m.scroll(ROW.group + PAGE * ROW.task - 600);
  const feed = m.viewport.querySelector('[role="feed"]')!;
  await vi.waitFor(() => expect(feed.getAttribute('aria-busy')).toBe('false'));
  const top = ROW.group + tasks.length * ROW.task - 600;
  m.scroll(top);
  const last = m.rows().at(-1);
  expect(m.titles().at(-1)).toBe('Task 64');
  m.api.read.mockRejectedValueOnce(new Error('Unavailable'));
  m.changed();
  const retry = await vi.waitUntil(() => m.view.el.querySelector<HTMLButtonElement>('.coordinator-history-status button'));
  expect(m.rows().at(-1)).toBe(last);
  retry.click();
  await vi.waitFor(() => expect(feed.getAttribute('aria-busy')).toBe('false'));
  expect(m.api.reads.slice(2)).toEqual([{}, { cursor: '64' }]);
  expect(m.viewport.scrollTop).toBe(top);
  expect(m.rows().at(-1)).toBe(last);
  m.view.destroy();
});

it('keeps the reading position and keyboard focus when a refresh inserts a group above the viewport', async () => {
  let tasks = Array.from({ length: 12 }, (_, index) => task(index, { status: 'cancelled', reason: 'Superseded' }));
  const m = mount(() => tasks, 2 * ROW.task);
  await vi.waitFor(() => expect(m.rows().length).toBeGreaterThan(0));
  tasks = [task(12), task(13), ...tasks];
  m.changed();
  // The user can keep navigating while the server reads the new board.
  const top = ROW.group + 5 * ROW.task + 17;
  m.scroll(top);
  const button = m.rows()[1].querySelector('button')!;
  button.focus();
  await vi.waitFor(() => expect(m.viewport.querySelector('[role="feed"]')?.getAttribute('aria-busy')).toBe('false'));
  expect(m.titles()).toEqual(['Task 5', 'Task 6', 'Task 7']);
  expect(m.viewport.scrollTop).toBe(top + ROW.group + 2 * ROW.task);
  expect(document.activeElement).toBe(button);
  expect(m.rows()[1].getAttribute('aria-posinset')).toBe('9');
  m.view.destroy();
});

it('keeps focus on the same task when its explanation changes and it moves within the group', async () => {
  let tasks = Array.from({ length: 12 }, (_, index) => task(index, { status: 'cancelled', reason: 'Superseded' }));
  const m = mount(() => tasks, 2 * ROW.task);
  await vi.waitFor(() => expect(m.rows().length).toBeGreaterThan(0));
  m.scroll(ROW.group + 5 * ROW.task);
  m.rows()[1].querySelector('button')!.focus();
  const updated = { ...tasks[6], reason: 'Replaced by a new request', changedAt: NOW };
  tasks = [tasks[0], updated, ...tasks.slice(1, 6), ...tasks.slice(7)];
  m.changed();
  await vi.waitFor(() => expect(m.viewport.querySelector('[role="feed"]')?.getAttribute('aria-busy')).toBe('false'));
  expect(m.titles()).toEqual(['Task 0', 'Task 6']);
  expect(m.rows()[1].textContent).toContain(updated.reason);
  expect(document.activeElement).toBe(m.rows()[1].querySelector('button'));
  m.view.destroy();
});

it('anchors to a surviving task in its group and still shows new work at the top', async () => {
  let tasks = Array.from({ length: 12 }, (_, index) => task(index, { status: 'pending', onBoard: true }));
  const m = mount(() => tasks, 2 * ROW.task);
  await vi.waitFor(() => expect(m.rows().length).toBeGreaterThan(0));
  const top = ROW.group + 5 * ROW.task;
  m.scroll(top);
  const retained = m.rows()[1];
  // The first visible task completed. Keep Task 6 in place instead of following Task 5 to another group.
  tasks = [...tasks.filter(item => item !== tasks[5]), task(5)];
  m.changed();
  await vi.waitFor(() => expect(m.viewport.querySelector('[role="feed"]')?.getAttribute('aria-busy')).toBe('false'));
  expect(m.viewport.scrollTop).toBe(top - ROW.task);
  expect(m.rows()[1]).toBe(retained);
  m.scroll(0);
  tasks = [task(12, { status: 'in_progress', onBoard: true }), ...tasks];
  m.changed();
  await vi.waitFor(() => expect(m.titles()[0]).toBe('Task 12'));
  expect(m.viewport.scrollTop).toBe(0);
  m.view.destroy();
});

it('re-reads the loaded pages in place on a newer board, rebuilding only rows whose content changed', async () => {
  let tasks = Array.from({ length: 100 }, (_, index) => task(index, index === 1 ? { onBoard: true } : {}));
  const m = mount(() => tasks);
  await vi.waitFor(() => expect(m.rows().length).toBeGreaterThan(0));
  m.scroll(36 + 64 * ROW.task - 600);
  await vi.waitFor(() => expect(m.api.read).toHaveBeenCalledTimes(2));
  m.scroll(0);
  const before = new Map(m.rows().map(row => [row.querySelector('.coordinator-history-task-title')!.textContent, row]));
  // Every board write sees a task on the board again; only Task 2's shown content changed.
  tasks = tasks.map(item => item.title === 'Task 2' ? { ...item, progress: 'Verified in the browser.' }
    : item.onBoard ? { ...item, lastSeenAt: item.lastSeenAt + 60_000 } : item);
  m.changed();
  await vi.waitFor(() => expect(m.api.read).toHaveBeenCalledTimes(4));
  await vi.waitFor(() => expect(m.rows().find(row => row.textContent?.includes('Verified in the browser.'))).toBeDefined());
  // Both loaded pages were read again, so the list keeps its length and scroll range.
  expect(m.api.reads.slice(2)).toEqual([{}, { cursor: '64' }]);
  for (const row of m.rows()) {
    const title = row.querySelector('.coordinator-history-task-title')!.textContent!;
    if (title === 'Task 2') expect(row).not.toBe(before.get(title));
    else expect(row).toBe(before.get(title));
  }
  m.view.destroy();
});

it('reuses outgoing plain rows within a scroll and rebinds their text and accessible identity', async () => {
  const tasks = [task(1, { formerTitles: ['Old title'] }), task(2, { progress: undefined }),
    task(3, { reason: 'Inspection' }), task(4), task(5, { onBoard: true })];
  const m = mount(() => tasks, ROW.task);
  await vi.waitFor(() => expect(m.rows()).toHaveLength(1));
  m.scroll(36);
  const first = m.rows()[0];
  m.scroll(36 + ROW.task);
  const second = m.rows()[0];
  expect(second).toBe(first);
  expect(second.title).toBe('Task 2');
  expect(second.textContent).not.toMatch(/Note 1|Old title/);
  expect(second.getAttribute('aria-posinset')).toBe('2');
  const id = second.getAttribute('aria-labelledby')!;
  expect(id).toBe(`coordinator-history-${tasks[1].key}`);
  expect(document.getElementById(id)?.textContent).toBe('Task 2');
  m.scroll(36 + 2 * ROW.task);
  const actionable = m.rows()[0];
  expect(actionable).not.toBe(second);
  expect(actionable.querySelector('button')).not.toBeNull();
  m.scroll(36 + 3 * ROW.task);
  const fourth = m.rows()[0];
  expect(fourth).not.toBe(actionable);
  expect(fourth.querySelector('button')).toBeNull();
  m.scroll(36 + 4 * ROW.task);
  expect(m.rows()[0].querySelector('[data-kind="board"]')).not.toBeNull();
  m.view.destroy();
});

it('rebinds a whole window of compatible tasks without replacing rows or text nodes', async () => {
  const tasks = Array.from({ length: PAGE }, (_, index) => task(index));
  const m = mount(() => tasks, 3 * ROW.task);
  await vi.waitFor(() => expect(m.rows()).toHaveLength(3));
  m.scroll(ROW.group);
  const before = m.rows();
  const observer = new MutationObserver(() => undefined);
  observer.observe(m.viewport, { subtree: true, childList: true, characterData: true });
  m.scroll(ROW.group + 40 * ROW.task);
  const writes = observer.takeRecords();
  observer.disconnect();
  expect(m.titles()).toEqual(['Task 40', 'Task 41', 'Task 42']);
  expect(writes.filter(write => write.type === 'childList')).toHaveLength(0);
  // Titles and notes change. All three tasks still show the same dates.
  expect(writes.map(write => write.target.textContent).sort()).toEqual([
    'Note 40', 'Note 41', 'Note 42', 'Task 40', 'Task 41', 'Task 42']);
  m.rows().forEach((row, index) => expect(row).toBe(before[index]));
  m.view.destroy();
});

it('keeps plain articles across group jumps and replaces their status glyphs and badges', async () => {
  const tasks = [task(0, { onBoard: true }), task(1, { status: 'cancelled' })];
  const m = mount(() => tasks, ROW.task);
  await vi.waitFor(() => expect(m.rows()).toHaveLength(1));
  const article = m.rows()[0];
  const glyph = () => article.querySelector('[role="img"]')!;
  const completed = glyph();
  m.scroll(2 * ROW.group + ROW.task);
  expect(m.rows()[0]).toBe(article);
  expect(article.dataset.status).toBe('cancelled');
  expect(glyph().getAttribute('aria-label')).toBe('coordinatorProgress.status.cancelled');
  expect(article.querySelector('[data-kind="cancelled"]')).not.toBeNull();
  expect(article.querySelector('[data-kind="board"], [data-kind="completed"]')).toBeNull();
  expect(article.getAttribute('aria-posinset')).toBe('2');
  m.scroll(ROW.group);
  expect(m.rows()[0]).toBe(article);
  expect(glyph()).toBe(completed);
  expect(article.querySelector('[data-kind="board"]')).not.toBeNull();
  expect(article.querySelector('[data-kind="completed"]')).not.toBeNull();
  expect(article.querySelector('[data-kind="cancelled"]')).toBeNull();
  m.view.destroy();
});

it('skips the retained rows on sub-row scrolls and when one task enters at either edge', async () => {
  const tasks = Array.from({ length: PAGE }, (_, index) => task(index));
  const m = mount(() => tasks, 3 * ROW.task - 2);
  await vi.waitFor(() => expect(m.rows()).toHaveLength(3));
  m.scroll(ROW.group);
  const middle = m.rows()[1];
  const read = vi.spyOn(middle, 'getAttribute');
  m.scroll(ROW.group + 1);
  m.scroll(ROW.group + ROW.task);
  expect(m.titles()).toEqual(['Task 1', 'Task 2', 'Task 3']);
  m.scroll(ROW.group);
  expect(m.titles()).toEqual(['Task 0', 'Task 1', 'Task 2']);
  expect(m.rows()[1]).toBe(middle);
  expect(read).not.toHaveBeenCalled();
  read.mockRestore();
  m.view.destroy();
});

it('preserves focus and selection in the overlap without transferring them to another task', async () => {
  const tasks = Array.from({ length: PAGE }, (_, index) => task(index, index === 2 ? { reason: 'Inspect' } : {}));
  const m = mount(() => tasks, 3 * ROW.task);
  await vi.waitFor(() => expect(m.rows()).toHaveLength(3));
  m.scroll(ROW.group);
  const [, selected, actionable] = m.rows();
  const button = actionable.querySelector('button')!;
  button.focus();
  const selection = document.getSelection()!;
  // The date is identical in all tasks, so rebinding it in place could silently
  // leave the selection on a different task.
  selection.selectAllChildren(selected.querySelector('.coordinator-history-task-facts')!);
  const date = selection.toString();
  expect(date).toBeTruthy();
  m.scroll(ROW.group + ROW.task);
  expect(document.activeElement).toBe(button);
  expect(selection.toString()).toBe(date);
  expect(m.rows()[0]).toBe(selected);
  m.scroll(ROW.group + 30 * ROW.task);
  expect(selection.toString()).toBe('');
  expect(button.isConnected).toBe(false);
  expect(m.rows().every(row => !row.querySelector('button'))).toBe(true);
  // Retiring the selection leaves a collapsed range on the feed itself.
  // Subsequent jumps can once again reuse every article in place.
  const observer = new MutationObserver(() => undefined);
  observer.observe(m.viewport.querySelector('[role="feed"]')!, { childList: true });
  m.scroll(ROW.group + 40 * ROW.task);
  expect(observer.takeRecords()).toHaveLength(0);
  observer.disconnect();
  m.view.destroy();
});

it('reconciles a resized window and ignores late scroll and resize events after teardown', async () => {
  const tasks = Array.from({ length: PAGE }, (_, index) => task(index));
  const m = mount(() => tasks, ROW.task);
  await vi.waitFor(() => expect(m.rows()).toHaveLength(1));
  m.scroll(ROW.group + 4 * ROW.task);
  const resize = (height: number) => {
    Object.defineProperty(m.viewport, 'clientHeight', { configurable: true, value: height });
    observers.forEach(callback => callback());
  };
  resize(0);
  expect(m.rows()).toHaveLength(0);
  resize(2 * ROW.task);
  expect(m.titles()).toEqual(['Task 4', 'Task 5']);
  m.view.destroy();
  m.scroll(0);
  resize(ROW.task);
  m.changed();
  expect(m.titles()).toEqual(['Task 4', 'Task 5']);
  expect(m.api.read).toHaveBeenCalledOnce();
});

it('keeps scrolling through 5,000 tasks cheap: bounded DOM and fast windows', async () => {
  // Server order: the completed group, then the cancelled one.
  const tasks = Array.from({ length: 5000 }, (_, index) => task(index, index >= 4300 ? { status: 'cancelled' } : {}));
  const m = mount(() => tasks);
  await vi.waitFor(() => expect(m.rows().length).toBeGreaterThan(0));
  const loadAll = performance.now();
  // jsdom never clamps scrollTop, so the end stays in view and every page loads in turn.
  m.scroll(Number.MAX_SAFE_INTEGER);
  await vi.waitFor(() => expect(m.api.read).toHaveBeenCalledTimes(Math.ceil(5000 / PAGE)), { timeout: 20_000 });
  await vi.waitFor(() => expect(m.view.el.querySelector('.coordinator-history-rows')!.getAttribute('aria-busy')).toBe('false'));
  const loaded = performance.now() - loadAll;
  const feed = m.view.el.querySelector<HTMLElement>('.coordinator-history-rows')!;
  const total = 2 * ROW.group + tasks.length * ROW.task;
  expect(feed.style.height).toBe(`${total}px`);
  const jump = (step: number) => ((step * 7919) % 500) / 500 * (total - 600);
  const windows: (string | null)[][] = [];
  const observer = new MutationObserver(() => undefined);
  observer.observe(feed, { childList: true });
  let previous = m.rows().length, necessaryEdits = 0;
  const started = performance.now();
  let maxRows = 0;
  for (let step = 0; step < 500; step++) {
    m.scroll(jump(step));
    const visible = m.rows();
    windows.push(visible.map(row => row.getAttribute('aria-labelledby')));
    necessaryEdits += Math.abs(visible.length - previous);
    previous = visible.length;
    maxRows = Math.max(maxRows, visible.length + m.view.el.querySelectorAll('.coordinator-history-group').length);
  }
  const scrolled = performance.now() - started;
  const articleEdits = observer.takeRecords().flatMap(write => [...write.removedNodes, ...write.addedNodes])
    .filter(node => node.nodeName === 'ARTICLE').length;
  observer.disconnect();
  const model = performance.now();
  const rows = historyRows(tasks, 'all', countsOf(tasks));
  const offsets = rowOffsets(rows, ROW);
  visibleRange(offsets, 200_000, 600);
  const projected = performance.now() - model;
  const report = `task history, 5000 tasks: ${maxRows} rows mounted at most; 500 scroll windows ${scrolled.toFixed(0)} ms `
    + `(${(scrolled / 500).toFixed(2)} ms each); rows + offsets ${projected.toFixed(1)} ms; 79 page loads ${loaded.toFixed(0)} ms; `
    + `${articleEdits} article insertions/removals`;
  console.info(report);
  expect(scrolled / 500, report).toBeLessThan(8);
  expect(projected, report).toBeLessThan(50);
  expect(offsets[rows.length]).toBe(total);
  expect(windows).toEqual(windows.map((_, step) => {
    const [first, end] = visibleRange(offsets, jump(step), 600);
    return rows.slice(first, end).flatMap(row => row.kind === 'task' ? [`coordinator-history-${row.task.key}`] : []);
  }));
  // All jumps are disjoint and every task is plain. Only a change in the
  // number of visible tasks requires adding or removing articles.
  expect(articleEdits).toBe(necessaryEdits);
  // A 600px viewport over 84px rows: at most 9 rows plus a heading are ever in the DOM.
  expect(maxRows).toBeLessThanOrEqual(10);
  m.view.destroy();
});

it('shows tasks on the board in the board\'s display translation, with the original in the tooltip', async () => {
  const tasks = [task(1, { status: 'in_progress', onBoard: true, title: 'Book flights', progress: 'Comparing fares' }), task(2)];
  const read = vi.fn(async (): Promise<CoordinatorProgressHistoryPage> => ({
    projectPath: '/project', conversationId: 'leader', bindingRevision: 1, recorded: true, counts: countsOf(tasks), tasks,
    nextCursor: null, coverage: 'complete',
    translation: { target: 'Chinese', texts: [{ source: 'Book flights', text: '订机票' }, { source: 'Comparing fares', text: '比较票价' }] } }));
  const view = createCoordinatorTaskHistory({ read, now: () => NOW, subscribe: () => () => {} });
  document.body.append(view.el);
  const viewport = view.el.querySelector<HTMLElement>('.coordinator-history-viewport')!;
  Object.defineProperty(viewport, 'clientHeight', { configurable: true, get: () => 600 });
  await vi.waitFor(() => expect(view.el.querySelectorAll('.coordinator-history-task')).toHaveLength(2));
  const rows = [...view.el.querySelectorAll<HTMLElement>('.coordinator-history-task')];
  expect(rows.map(row => row.querySelector('.coordinator-history-task-title')!.textContent)).toEqual(['订机票', 'Task 2']);
  expect(rows[0].querySelector('.coordinator-history-task-note')!.textContent).toBe('比较票价');
  expect(rows[0].title).toBe('订机票\nBook flights\n比较票价');
  view.destroy();
});

it('shows a task that left the board in its own display translation', async () => {
  const tasks = [task(1, { status: 'completed', title: 'Fix restart', progress: 'Restart fixed', departedAt: NOW - 1,
    translation: { target: 'Chinese', texts: [{ source: 'Fix restart', text: '修复重启' }, { source: 'Restart fixed', text: '重启已修复' }] } })];
  const read = vi.fn(async (): Promise<CoordinatorProgressHistoryPage> => ({
    projectPath: '/project', conversationId: 'leader', bindingRevision: 1, recorded: true, counts: countsOf(tasks), tasks,
    nextCursor: null, coverage: 'complete' }));
  const view = createCoordinatorTaskHistory({ read, now: () => NOW, subscribe: () => () => {} });
  document.body.append(view.el);
  const viewport = view.el.querySelector<HTMLElement>('.coordinator-history-viewport')!;
  Object.defineProperty(viewport, 'clientHeight', { configurable: true, get: () => 600 });
  await vi.waitFor(() => expect(view.el.querySelectorAll('.coordinator-history-task')).toHaveLength(1));
  const row = view.el.querySelector<HTMLElement>('.coordinator-history-task')!;
  expect(row.querySelector('.coordinator-history-task-title')!.textContent).toBe('修复重启');
  expect(row.querySelector('.coordinator-history-task-note')!.textContent).toBe('重启已修复');
  expect(row.title).toBe('修复重启\nFix restart\n重启已修复');
  view.destroy();
});

it('stops paging when the server repeats a cursor or yields no new keys', async () => {
  const tasks = [task(1), task(2)];
  const read = vi.fn(async (): Promise<CoordinatorProgressHistoryPage> => ({
    projectPath: '/project', conversationId: 'leader', bindingRevision: 1, recorded: true,
    counts: countsOf(tasks), tasks, nextCursor: 'same-cursor', coverage: 'page',
  }));
  const view = createCoordinatorTaskHistory({ read, now: () => NOW, subscribe: () => () => {} });
  document.body.append(view.el);
  const viewport = view.el.querySelector<HTMLElement>('.coordinator-history-viewport')!;
  Object.defineProperty(viewport, 'clientHeight', { configurable: true, get: () => 600 });
  await vi.waitFor(() => expect(view.el.querySelectorAll('.coordinator-history-task')).toHaveLength(2));
  await new Promise(resolve => setTimeout(resolve, 10));
  expect(read.mock.calls.length).toBeLessThanOrEqual(2);
  expect(view.el.querySelector('.coordinator-history-status')?.textContent ?? '').not.toContain('loadingMore');
  expect(view.el.dataset.coverage).toBe('page');
  view.destroy();
});

it('relabels chips and re-renders dates in the new locale after a language change', async () => {
  const tasks = [task(1, { onBoard: true })];
  document.documentElement.lang = 'en-US';
  const m = mount(() => tasks, 600);
  try {
    await vi.waitFor(() => expect(m.rows()).toHaveLength(1));
    const chip = () => m.view.el.querySelector<HTMLButtonElement>('[data-history-filter="all"]')!;
    const facts = () => m.rows()[0].querySelector('.coordinator-history-task-facts')!.textContent!;
    const beforeFacts = facts();
    expect(chip().textContent).toBe('coordinatorHistory.chip:{"label":"coordinatorHistory.group.all","n":1}');
    i18n.tag = '中文:';
    document.documentElement.lang = 'zh-CN';
    window.dispatchEvent(new Event('tofu:language-change'));
    expect(chip().textContent).toBe('中文:coordinatorHistory.chip:{"label":"中文:coordinatorHistory.group.all","n":1}');
    expect(facts()).not.toBe(beforeFacts);
  } finally {
    m.view.destroy();
    document.documentElement.lang = '';
    i18n.tag = '';
  }
});
