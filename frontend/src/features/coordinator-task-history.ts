/** Coordinator task history: every task the bound Coordinator's board ever showed.
 *
 * Opened from the task board's 历史任务 ("Task history") button, never implicitly.
 * The server pages the history (`progressHistoryPage`, docs/PROJECT_COORDINATION.md
 * "Task history"); this drawer shows it as a virtualized list: only the rows in view
 * exist in the DOM, each keyed by task and rebuilt only when its content changes. The
 * next page loads when the end of the loaded rows comes into view. While open, a newer
 * board revision re-reads the pages already loaded in place. Group filters and search
 * are server queries, so counts and pages always cover the whole history.
 *
 * Entry points: openCoordinatorTaskHistory (the drawer), createCoordinatorTaskHistory
 * (its content, for tests). Dependencies: the typed history read and board-change
 * subscription supplied by the caller; ui factories; the board's status glyph.
 */
import { createButton, createDialog, createDrawer, createField } from '../ui';
import { t } from '../i18n';
import type {
  CoordinatorProgressHistoryGroup, CoordinatorProgressHistoryPage, CoordinatorProgressHistoryTask,
  CoordinatorProgressTranslation,
} from '../api/project-coordination.generated';
import { coordinatorProgressGlyph, coordinatorTaskExplanation, coordinatorTaskStatus } from './coordinator-progress';
import { coordinatorProgressText } from './coordinator-progress-summary';
import {
  HISTORY_GROUPS, appendPage, historyRows, historyTotal, rowOffsets, rowSignature, visibleRange,
  type HistoryCounts, type HistoryFilter, type HistoryRow,
} from './coordinator-task-history-model';
import '../styles/application/34-coordinator-task-history.css';

export interface CoordinatorTaskHistoryQuery { group?: CoordinatorProgressHistoryGroup; q?: string; cursor?: string }

export interface CoordinatorTaskHistoryPorts {
  read(query: CoordinatorTaskHistoryQuery, signal: AbortSignal): Promise<CoordinatorProgressHistoryPage>;
  /** Calls `changed` for each newer board revision of this binding; returns the unsubscribe. */
  subscribe(changed: () => void): () => void;
  now?(): number;
}

export interface CoordinatorTaskHistoryView {
  el: HTMLElement;
  /** Re-lays out the visible window, e.g. once the drawer has a size. */
  paint(): void;
  destroy(): void;
}

/* Fixed row heights make the visible window a binary search; the stylesheet reads
 * them from these custom properties, so they are defined once, here. */
const ROW_HEIGHTS = { group: 36, task: 84 } as const;
const EMPTY_COUNTS: HistoryCounts = { in_progress: 0, pending: 0, dropped: 0, completed: 0, cancelled: 0 };

function node<K extends keyof HTMLElementTagNameMap>(tag: K, className: string, text?: string): HTMLElementTagNameMap[K] {
  const element = document.createElement(tag);
  element.className = className;
  if (text !== undefined) element.textContent = text;
  return element;
}

/** The row's text-only fields keep their text nodes across task changes. An
 * absent note must still be empty for the stylesheet's :empty selector. */
function setRowText(element: HTMLElement, value: string) {
  const text = element.firstChild;
  if (text instanceof Text && value) {
    if (text.data !== value) text.data = value;
  } else if (text || value) element.textContent = value;
}

function timeFormatter() {
  const locale = document.documentElement.lang || undefined;
  const formats = {
    day: new Intl.DateTimeFormat(locale, { hour: '2-digit', minute: '2-digit' }),
    year: new Intl.DateTimeFormat(locale, { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' }),
    older: new Intl.DateTimeFormat(locale, { year: 'numeric', month: 'short', day: 'numeric' }),
  };
  return (at: number, now: number) => {
    const when = new Date(at), today = new Date(now);
    if (when.toDateString() === today.toDateString()) return formats.day.format(when);
    return (when.getFullYear() === today.getFullYear() ? formats.year : formats.older).format(when);
  };
}

const groupLabel = (filter: HistoryFilter) => t(`coordinatorHistory.group.${filter}`);

function historyState(filter: HistoryFilter, query: string) {
  return {
    filter, query, loaded: false, tasks: [] as CoordinatorProgressHistoryTask[],
    counts: EMPTY_COUNTS, nextCursor: null as string | null, coverage: 'complete' as 'page' | 'complete', recorded: true,
    translation: undefined as CoordinatorProgressTranslation | undefined,
  };
}

export function createCoordinatorTaskHistory(ports: CoordinatorTaskHistoryPorts): CoordinatorTaskHistoryView {
  const now = () => ports.now?.() ?? Date.now();
  let when = timeFormatter();
  let state = historyState('all', '');
  // A task on the board shows its board text, so the board's display translation covers it;
  // a task off the board carries its own.
  const displayed = (text: string, own?: CoordinatorProgressTranslation) =>
    own?.texts.find(entry => entry.source === text)?.text ?? coordinatorProgressText(state.translation, text);
  let generation = 0, loading = false, loadingMore = false, failed = false, moreFailed = false, refreshQueued = false;
  let seenCursors = new Set<string>();
  let alive = true;
  let details: ReturnType<typeof createDialog> | null = null;
  let reading: AbortController | null = null, readingMore: AbortController | null = null;
  let rows: HistoryRow[] = [], offsets = rowOffsets([], ROW_HEIGHTS), taskPositions: number[] = [];
  type TaskStatus = Parameters<typeof coordinatorProgressGlyph>[0];
  type TaskShell = ReturnType<typeof taskShell>;
  type RowView = { el: HTMLElement; reusable?: TaskShell };
  const mounted = new Map<string, RowView & { signature: string }>();
  let mountedFirst = 0, mountedEnd = 0;
  let setSize = '0';

  const root = node('div', 'coordinator-history');
  root.style.setProperty('--coordinator-history-group-height', `${ROW_HEIGHTS.group}px`);
  root.style.setProperty('--coordinator-history-task-height', `${ROW_HEIGHTS.task}px`);
  const search = createField({ label: t('coordinatorHistory.search'), size: 'sm' });
  const searchLabel = search.el.querySelector('.ui-field__label')!;
  search.el.classList.add('coordinator-history-search');
  const input = search.control as HTMLInputElement;
  input.type = 'search';
  input.placeholder = t('coordinatorHistory.searchPlaceholder');
  input.autocomplete = 'off';
  const filters = node('div', 'coordinator-history-filters');
  filters.setAttribute('role', 'group');
  filters.setAttribute('aria-label', t('coordinatorHistory.filterLabel'));
  const chips = new Map<HistoryFilter, HTMLButtonElement>();
  for (const filter of ['all', ...HISTORY_GROUPS] as HistoryFilter[]) {
    const chip = createButton({ label: groupLabel(filter), size: 'sm', variant: 'ghost', onClick: () => choose(filter) });
    chip.dataset.historyFilter = filter;
    chips.set(filter, chip);
    filters.append(chip);
  }
  const status = node('div', 'coordinator-history-status');
  status.setAttribute('role', 'status');
  const viewport = node('div', 'coordinator-history-viewport');
  viewport.tabIndex = 0;
  viewport.setAttribute('aria-label', t('coordinatorHistory.title'));
  const content = node('div', 'coordinator-history-rows');
  content.setAttribute('role', 'feed');
  viewport.append(content);
  root.append(search.el, filters, status, viewport);

  function badge(kind: string, text: string) {
    const element = node('span', 'coordinator-history-badge', text);
    element.dataset.kind = kind;
    return element;
  }

  function taskShell() {
    const row = node('article', 'coordinator-history-task');
    const line = node('div', 'coordinator-history-task-line');
    const title = node('span', 'coordinator-history-task-title');
    const note = node('div', 'coordinator-history-task-note');
    const meta = node('div', 'coordinator-history-task-meta');
    const factsLabel = node('span', 'coordinator-history-task-facts');
    meta.append(factsLabel);
    row.append(line, note, meta);
    // Only static icons, one per encountered status for this visible row and locale.
    const glyphs = new Map<TaskStatus, HTMLSpanElement>();
    return { locale: document.documentElement.lang, markers: '', glyphs, row, line, title, note, meta, factsLabel };
  }

  function setTaskMarkers(shell: TaskShell, task: CoordinatorProgressHistoryTask, status: TaskStatus) {
    const key = `${task.status}:${status}:${task.onBoard}`;
    if (shell.markers === key) return;
    shell.markers = key;
    shell.row.dataset.status = task.status;
    if (task.dropped) shell.row.dataset.dropped = 'true';
    const { line, title, glyphs } = shell;
    let glyph = glyphs.get(status);
    if (!glyph) {
      glyph = coordinatorProgressGlyph(status);
      glyphs.set(status, glyph);
    }
    if (!line.firstChild) line.append(glyph, title);
    else if (line.firstChild !== glyph) line.firstChild.replaceWith(glyph);
    while (title.nextSibling) title.nextSibling.remove();
    if (task.onBoard) line.append(badge('board', t('coordinatorHistory.onBoard')));
    if (task.dropped) line.append(badge('dropped', groupLabel('dropped')));
    if (status === 'waiting') line.append(badge('waiting', t('coordinatorProgress.status.waiting')));
    if (status === 'limited') line.append(badge('limit', t('coordinatorProgress.status.limited')));
    if (status === 'cancelled') line.append(badge('cancelled', t('coordinatorProgress.status.cancelled')));
    if (task.status === 'completed') line.append(badge('completed', t('coordinatorProgress.status.completed')));
  }

  function taskRow(task: CoordinatorProgressHistoryTask, outgoing: TaskShell[]): RowView {
    const at = now();
    const say = (text: string) => displayed(text, task.translation);
    const status = task.dropped ? 'dropped' : coordinatorTaskStatus(task.status, task.reason, task.blocker);
    const reason = task.reason ? say(task.reason) : undefined;
    const progress = task.progress ? say(task.progress) : undefined;
    const explanation = coordinatorTaskExplanation(status, reason, progress, task.blocker);
    // A disclosure captures the task in a closure. A deadline adds its own
    // dated badge. Neither can move to a different task.
    const plain = !task.dropped && !reason && !task.dueOutcome;
    const shell = (plain && outgoing.pop()) || taskShell();
    setTaskMarkers(shell, task, status);
    const { row, title, note, meta, factsLabel } = shell;
    const label = say(task.title);
    setRowText(title, label);
    title.id = `coordinator-history-${task.key}`;
    row.setAttribute('aria-labelledby', title.id);
    setRowText(note, explanation ?? '');
    const facts = [t('coordinatorHistory.firstSeen', { time: when(task.firstSeenAt, at) }),
      t(task.onBoard ? 'coordinatorHistory.updated' : 'coordinatorHistory.lastSeen', { time: when(task.onBoard ? task.changedAt : task.lastSeenAt, at) })];
    if (task.formerTitles?.length) facts.push(t('coordinatorHistory.formerTitles', { titles: task.formerTitles.map(say).join(' / ') }));
    // The promise leads the time facts, so it stays visible however narrow the row.
    if (task.dueOutcome && task.dueAt !== undefined) {
      meta.prepend(badge(`due-${task.dueOutcome}`, t(`coordinatorHistory.due.${task.dueOutcome}`, { time: when(task.dueAt, at) })));
    }
    setRowText(factsLabel, facts.join(' · '));
    // Each line is cut to fit its fixed row; the tooltip keeps every text.
    row.title = [...new Set([label, task.title]),
      ...(task.formerTitles ?? []).map(former => t('coordinatorHistory.formerTitles', { titles: say(former) })),
      explanation].filter(Boolean).join('\n');
    if (task.dropped || reason) {
      const button = createButton({ label: t('coordinatorHistory.explanation'), variant: 'ghost', size: 'sm', onClick: () => {
        const body = node('div', 'coordinator-history-explanation');
        body.append(node('p', 'coordinator-history-explanation-main', explanation));
        if (progress && progress !== reason) body.append(node('p', 'coordinator-history-explanation-before',
          t('coordinatorHistory.lastProgress', { text: progress })));
        const dialog = createDialog({ title: say(task.title), body,
          actions: [{ id: 'close', label: t('coordinatorHistory.close') }] });
        details = dialog;
        void dialog.open().finally(() => { if (details === dialog) details = null; });
      } });
      meta.append(button);
    }
    return { el: row, reusable: plain ? shell : undefined };
  }

  function groupRow(row: Extract<HistoryRow, { kind: 'group' }>): HTMLElement {
    const heading = node('div', 'coordinator-history-group');
    heading.dataset.group = row.group;
    // Each task names its own status; the heading is the visual grouping only.
    heading.setAttribute('aria-hidden', 'true');
    heading.append(node('span', 'coordinator-history-group-label', groupLabel(row.group)),
      node('span', 'coordinator-history-group-count', String(row.count)));
    return heading;
  }

  // Capture at settlement: the reader may have scrolled while pages were in flight.
  // Prefer the focused task, then the first visible task still in its original group.
  function readingPosition() {
    const top = viewport.scrollTop, active = document.activeElement;
    if (top <= 0 && !content.contains(active)) return;
    const height = viewport.clientHeight;
    const [first, end] = visibleRange(offsets, top, height);
    const visible = new Map<string, { group: CoordinatorProgressHistoryGroup; y: number; focused: boolean }>();
    for (let index = first; index < end; index++) {
      const row = rows[index];
      if (row.kind !== 'task') continue;
      const focused = mounted.get(row.id)?.el.contains(active) ?? false;
      if (top > 0 || focused) visible.set(row.id, { group: row.group, y: offsets[index] - top, focused });
    }
    return { top, height, visible };
  }

  function layout(refresh = false) {
    const reading = refresh ? readingPosition() : undefined;
    rows = historyRows(state.tasks, state.filter, state.counts);
    setSize = String(historyTotal(state.counts, state.filter));
    offsets = rowOffsets(rows, ROW_HEIGHTS);
    taskPositions = [];
    let position = 0;
    let anchor: { id: string; y: number; top: number; focused: boolean } | undefined;
    for (let index = 0; index < rows.length; index++) {
      const row = rows[index];
      taskPositions.push(row.kind === 'task' ? ++position : 0);
      if (!reading || anchor?.focused) continue;
      const previous = reading.visible.get(row.id);
      if (!previous || previous.group !== row.group) continue;
      if (!anchor || previous.focused || previous.y < anchor.y) {
        anchor = { id: row.id, y: previous.y, top: offsets[index] - previous.y, focused: previous.focused };
      }
    }
    content.style.height = `${offsets[rows.length]}px`;
    if (reading && anchor && anchor.top !== reading.top) {
      viewport.scrollTop = Math.max(0, Math.min(anchor.top, offsets[rows.length] - reading.height));
    }
    paintWindow(true);
    if (anchor?.focused && !content.contains(document.activeElement)) {
      mounted.get(anchor.id)?.el.querySelector('button')?.focus({ preventScroll: true });
    }
  }

  function paint() {
    paintWindow(false);
  }

  function paintWindow(layoutChanged: boolean) {
    if (!alive) return;
    const [first, end] = visibleRange(offsets, viewport.scrollTop, viewport.clientHeight);
    if (layoutChanged || first !== mountedFirst || end !== mountedEnd) {
      reconcile(first, end, layoutChanged);
      mountedFirst = first;
      mountedEnd = end;
    }
    if (end === rows.length && state.nextCursor && !loading && !loadingMore && !failed && !moreFailed) void loadMore();
  }

  function hasRowSelection() {
    const selection = document.getSelection();
    // Removing the last selected row can leave the caret between articles.
    if (!selection || (selection.isCollapsed && selection.anchorNode === content)) return false;
    for (let index = 0; index < selection.rangeCount; index++) {
      if (selection.getRangeAt(index).intersectsNode(content)) return true;
    }
    return false;
  }

  function reconcile(first: number, end: number, layoutChanged: boolean) {
    // A jump can rebind plain rows in DOM order. Detach instead if a selection
    // would follow the old text into a different task.
    const inPlace = !layoutChanged && (first >= mountedEnd || end <= mountedFirst) && !hasRowSelection();
    const outgoing: TaskShell[] = [];
    const locale = document.documentElement.lang;
    function retire(id: string) {
      const entry = mounted.get(id);
      if (!entry) return;
      mounted.delete(id);
      const shell = entry.reusable;
      if (!inPlace || shell?.locale !== locale) entry.el.remove();
      if (shell?.locale === locale) outgoing.push(shell);
    }
    if (layoutChanged) {
      // A read can reorder tasks, change translations or update counts.
      const shown = new Set<string>();
      for (let index = first; index < end; index++) shown.add(rows[index].id);
      for (const id of mounted.keys()) if (!shown.has(id)) retire(id);
    } else {
      // Retire only the departing edges, backwards so pop() gives the first row.
      for (let i = mountedEnd - 1; i >= Math.max(end, mountedFirst); i--) retire(rows[i].id);
      for (let i = Math.min(first, mountedEnd) - 1; i >= mountedFirst; i--) retire(rows[i].id);
    }
    let previous: Element | null = null;
    for (let index = first; index < end; index++) {
      const row = rows[index];
      let entry = mounted.get(row.id);
      if (entry && !layoutChanged) {
        previous = entry.el;
        continue;
      }
      const signature = row.kind === 'task'
        ? rowSignature(row) + JSON.stringify([row.task.title, row.task.progress ?? '', row.task.reason ?? '', ...(row.task.formerTitles ?? [])]
          .map(text => displayed(text, row.task.translation)))
        : rowSignature(row);
      if (!entry || entry.signature !== signature) {
        const view = row.kind === 'group' ? { el: groupRow(row) } : taskRow(row.task, outgoing);
        entry?.el.replaceWith(view.el);
        entry = { ...view, signature };
        mounted.set(row.id, entry);
      }
      const element = entry.el;
      const offset = `translateY(${offsets[index]}px)`;
      if (!layoutChanged || element.style.transform !== offset) element.style.transform = offset;
      if (row.kind === 'task') {
        const position = String(taskPositions[index]);
        if (!layoutChanged || element.getAttribute('aria-posinset') !== position) element.setAttribute('aria-posinset', position);
        if (element.getAttribute('aria-setsize') !== setSize) element.setAttribute('aria-setsize', setSize);
      }
      const anchor: Element | null = previous ? previous.nextElementSibling : content.firstElementChild;
      if (anchor !== element) content.insertBefore(element, anchor);
      previous = element;
    }
    if (inPlace) for (const shell of outgoing) shell.row.remove();
  }

  function showStatus() {
    root.dataset.coverage = state.coverage;
    content.setAttribute('aria-busy', String(loading || loadingMore));
    for (const [filter, chip] of chips) {
      const label = groupLabel(filter);
      chip.textContent = state.loaded ? t('coordinatorHistory.chip', { label, n: historyTotal(state.counts, filter) }) : label;
      chip.setAttribute('aria-pressed', String(filter === state.filter));
    }
    const parts: Node[] = [];
    const retry = (action: () => void) => createButton({ label: t('projectCoordination.retry'), size: 'sm', variant: 'ghost', onClick: action });
    if (failed) parts.push(node('span', 'coordinator-history-status-text', t('coordinatorHistory.error')), retry(() => { void load(); }));
    else if (loading && !state.loaded) parts.push(node('span', 'coordinator-history-status-text', t('coordinatorHistory.loading')));
    else if (moreFailed) parts.push(node('span', 'coordinator-history-status-text', t('coordinatorHistory.error')),
      retry(() => { moreFailed = false; void loadMore(); }));
    else if (loadingMore) parts.push(node('span', 'coordinator-history-status-text', t('coordinatorHistory.loadingMore')));
    else if (state.loaded && !state.tasks.length) {
      parts.push(node('span', 'coordinator-history-status-text',
        t(state.query || state.filter !== 'all' ? 'coordinatorHistory.noMatch' : 'coordinatorHistory.empty')));
    }
    if (state.loaded && !state.recorded && !failed) parts.push(node('span', 'coordinator-history-status-note', t('coordinatorHistory.unrecorded')));
    status.replaceChildren(...parts);
    status.hidden = parts.length === 0;
  }

  const query = (cursor?: string): CoordinatorTaskHistoryQuery => ({
    ...(state.filter === 'all' ? {} : { group: state.filter }),
    ...(state.query ? { q: state.query } : {}),
    ...(cursor ? { cursor } : {}),
  });

  function settle(page: CoordinatorProgressHistoryPage, tasks: CoordinatorProgressHistoryTask[],
    nextCursor: string | null = page.nextCursor) {
    state.loaded = true;
    state.tasks = tasks;
    state.counts = page.counts;
    state.nextCursor = nextCursor;
    state.coverage = page.coverage;
    state.recorded = page.recorded;
    state.translation = page.translation;
  }

  /** Read the first page and refresh any further pages already shown for this query. */
  async function load() {
    if (!alive) return;
    reading?.abort(); readingMore?.abort();
    const own = ++generation, controller = new AbortController(), wanted = state.tasks.length;
    reading = controller;
    loading = true; loadingMore = false; failed = false; moreFailed = false;
    showStatus();
    if (!state.loaded) {
      viewport.scrollTop = 0;
      layout();
    }
    try {
      let tasks: CoordinatorProgressHistoryTask[] = [], cursor: string | undefined, page: CoordinatorProgressHistoryPage;
      seenCursors = new Set<string>();
      for (;;) {
        page = await ports.read(query(cursor), controller.signal);
        if (own !== generation) return;
        const before = tasks.length;
        tasks = appendPage(tasks, page.tasks);
        const next = page.nextCursor ?? undefined;
        // A repeated cursor or a page adding no unseen task would page forever;
        // stop on what is loaded and leave no cursor so the view settles.
        const stalled = !!next && (seenCursors.has(next) || tasks.length === before);
        if (!next || stalled) { settle(page, tasks, stalled ? null : next); break; }
        if (tasks.length >= wanted) { settle(page, tasks, next); break; }
        seenCursors.add(next);
        cursor = next;
      }
    } catch {
      if (own !== generation) return;
      failed = true;
    } finally {
      if (own === generation) {
        reading = null; loading = false;
        showStatus(); layout(!failed && wanted > 0);
        if (refreshQueued && alive) { refreshQueued = false; void load(); }
      }
    }
  }

  async function loadMore() {
    const cursor = state.nextCursor;
    if (!alive || !cursor || loading || loadingMore || failed) return;
    const own = generation, controller = new AbortController();
    readingMore = controller; loadingMore = true;
    showStatus();
    try {
      const page = await ports.read(query(cursor), controller.signal);
      if (own !== generation) return;
      const tasks = appendPage(state.tasks, page.tasks);
      const next = page.nextCursor ?? undefined;
      const stalled = tasks.length === state.tasks.length || (!!next && (next === cursor || seenCursors.has(next)));
      if (next && !stalled) seenCursors.add(next);
      settle(page, tasks, stalled ? null : next);
    } catch {
      if (own !== generation) return;
      moreFailed = true;
    } finally {
      if (readingMore === controller) { readingMore = null; loadingMore = false; }
      if (own === generation) { showStatus(); layout(); }
    }
  }

  function choose(filter: HistoryFilter, query = state.query) {
    if (!alive || (filter === state.filter && query === state.query)) return;
    // The server binds each cursor to both the search text and the group.
    // Retire the whole result before a new first page can fail or be superseded.
    state = historyState(filter, query);
    seenCursors = new Set<string>();
    refreshQueued = false;
    void load();
  }

  input.addEventListener('input', event => {
    if ((event as InputEvent).isComposing) return;
    choose(state.filter, input.value.trim());
  });
  input.addEventListener('compositionend', () => input.dispatchEvent(new Event('input')));
  viewport.addEventListener('scroll', paint, { passive: true });
  const resize = new ResizeObserver(paint);
  resize.observe(viewport);
  const unsubscribe = ports.subscribe(() => {
    if (!alive) return;
    if (loading) refreshQueued = true; else void load();
  });
  // Labels, chips and dates are baked into the DOM; a language switch rebuilds them in place.
  function relabel() {
    if (!alive) return;
    when = timeFormatter();
    searchLabel.textContent = t('coordinatorHistory.search');
    input.placeholder = t('coordinatorHistory.searchPlaceholder');
    filters.setAttribute('aria-label', t('coordinatorHistory.filterLabel'));
    viewport.setAttribute('aria-label', t('coordinatorHistory.title'));
    mounted.clear();
    content.replaceChildren();
    mountedFirst = 0; mountedEnd = 0;
    showStatus();
    layout();
  }
  window.addEventListener('tofu:language-change', relabel);
  void load();

  return {
    el: root,
    paint,
    destroy() {
      alive = false; generation++;
      window.removeEventListener('tofu:language-change', relabel);
      reading?.abort(); readingMore?.abort();
      details?.close();
      resize.disconnect(); unsubscribe();
      mounted.clear();
    },
  };
}

let openDrawer: ReturnType<typeof createDrawer> | null = null;

export async function openCoordinatorTaskHistory(ports: CoordinatorTaskHistoryPorts): Promise<void> {
  openDrawer?.close();
  const view = createCoordinatorTaskHistory(ports);
  const drawer = createDrawer({ title: t('coordinatorHistory.title'), body: view.el });
  drawer.el.classList.add('coordinator-history-drawer');
  openDrawer = drawer;
  document.body.append(drawer.el);
  const closed = drawer.open();
  view.paint();
  await closed;
  view.destroy();
  drawer.el.remove();
  if (openDrawer === drawer) openDrawer = null;
}
