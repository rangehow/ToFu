// @vitest-environment jsdom
import { expect, it, vi } from 'vitest';
import { createCoordinatorConversationGroup, createCoordinatorConversationGroups, coordinatorConversationIds, type CoordinatorConversationRow } from './coordinator-conversation-group';
import type { CoordinatorConversationPage } from '../api/project-coordination.generated';

vi.mock('../i18n', () => ({ t: (key: string, values?: Record<string, number>) => `${key}:${values?.n ?? values?.count ?? ''}` }));

function fixture() {
  const host = document.createElement('div');
  document.body.replaceChildren(host);
  const readPage = vi.fn(async (cursor?: string) => ({
    conversations: [{ conversationId: 'worker-old', title: 'Older work', turnCount: 1, coordinatorId: 'coordinator-1', folderId: null, createdAt: 1, updatedAt: 5 }],
    nextCursor: null, coverage: 'complete' as const,
  }));
  const rows: CoordinatorConversationRow[] = [
    { id: 'coordinator-1', title: 'Project coordinator', _coordinatorSource: null },
    { id: 'worker-new', title: 'New work', _coordinatorSource: 'coordinator-1', _serverTurnCount: 1, updatedAt: 20 },
    { id: 'worker-empty', title: 'Empty shell', _coordinatorSource: 'coordinator-1', _serverRev: 1, updatedAt: 10 },
    { id: 'ordinary', title: 'Owner conversation', _serverTurnCount: 1 },
    { id: 'owner-worker-like', title: 'worker-title only', _serverTurnCount: 1 },
  ];
  const renderRow = vi.fn((conversation: { id: string }) => `<div class="conv-item" data-conv-id="${conversation.id}">${conversation.id === 'worker-empty' ? '<span class="conv-review-dot"></span>' : ''}${conversation.id}<div class="conv-actions"><button class="conv-copy-id" data-conv-id="${conversation.id}">copy</button><button class="conv-rename" data-conv-id="${conversation.id}">rename</button></div></div>`);
  const open = vi.fn();
  const refresh = vi.fn();
  const group = createCoordinatorConversationGroup({
    host, rows: () => rows, readPage, adoptPage: page => { for (const row of page.conversations) rows.push({ id: row.conversationId, title: row.title, _coordinatorSource: row.coordinatorId, updatedAt: row.updatedAt }); }, open, renderRow,
    activeConversationId: () => 'worker-new',
    isRunning: conversation => conversation.id === 'worker-new',
    readExpanded: vi.fn(() => null),
    writeExpanded: vi.fn(),
    refresh,
  });
  const adoptPage = (page: Awaited<ReturnType<typeof readPage>>) => { for (const row of page.conversations) rows.push({ id: row.conversationId, title: row.title, _coordinatorSource: row.coordinatorId, updatedAt: row.updatedAt }); };
  return { host, rows, group, readPage, adoptPage, open, renderRow, refresh };
}

it('groups every authoritative child while leaving the owner catalog and counts intact', () => {
  expect(coordinatorConversationIds([
    { id: 'coordinator-1' }, { id: 'worker-1', _coordinatorSource: 'coordinator-1' },
    { id: 'owner', title: 'worker-title only' }, { id: 'swarm-child' },
  ])).toEqual(new Set(['worker-1']));
});

it('is collapsed by default, preserves coordinator provenance, and opens all children including empty shells', async () => {
  const f = fixture();
  f.group.update('coordinator-1');
  const button = f.host.querySelector<HTMLButtonElement>('.coordinator-conversations-toggle')!;
  expect(button.getAttribute('aria-expanded')).toBe('false');
  expect(f.host.textContent).toContain('projectCoordination.conversations:');
  await vi.waitFor(() => expect(f.host.querySelector('.coordinator-conversations-count')?.textContent).toBe('3'));
  // A reply awaiting review is marked on its own row only, never on the folded header.
  expect(button.querySelector('.conv-review-dot')).toBeNull();
  expect(f.host.textContent).toContain('projectCoordination.running:1');
  expect(f.host.querySelectorAll('.coordination-read-error')).toHaveLength(0);
  button.click();
  await vi.waitFor(() => expect(button.getAttribute('aria-expanded')).toBe('true'));
  const children = [...f.host.querySelectorAll('.conv-item')];
  expect(children.map(row => row.getAttribute('data-conv-id'))).toEqual(['worker-new', 'worker-empty', 'worker-old']);
  expect(children.map(row => !!row.querySelector('.conv-review-dot'))).toEqual([false, true, false]);
  (children[1] as HTMLElement).click();
  expect(f.open).toHaveBeenCalledWith('worker-empty');
  const copy = children[1].querySelector<HTMLButtonElement>('.conv-copy-id')!;
  expect(copy.dataset.convId).toBe('worker-empty');
  expect(children[1].querySelector('.conv-rename')).toBeNull();
  copy.click();
  expect(f.open).toHaveBeenCalledTimes(1);
  f.group.destroy();
});

it('shows no group or count until it has a member to list', async () => {
  const host = document.createElement('div');
  document.body.replaceChildren(host);
  const rows: CoordinatorConversationRow[] = [];
  let settle: (page: CoordinatorConversationPage) => void = () => undefined;
  const readPage = vi.fn(() => new Promise<CoordinatorConversationPage>(resolve => { settle = resolve; }));
  const group = createCoordinatorConversationGroup({
    host, rows: () => rows, readPage,
    adoptPage: page => { for (const item of page.conversations) rows.push({ id: item.conversationId, title: item.title, _coordinatorSource: item.coordinatorId }); },
    open: vi.fn(), renderRow: () => '', activeConversationId: () => '',
    readExpanded: () => true, writeExpanded: vi.fn(),
  });
  group.update('coordinator-1');
  const root = host.querySelector<HTMLElement>('.coordinator-conversations')!;
  expect(readPage).toHaveBeenCalledOnce();
  expect(root.hidden).toBe(true);
  settle({ conversations: [{ conversationId: 'worker-1', title: 'Work', turnCount: 1, coordinatorId: 'coordinator-1', folderId: null }],
    nextCursor: null, coverage: 'complete' });
  await vi.waitFor(() => expect(root.hidden).toBe(false));
  expect(root.querySelector('.coordinator-conversations-count')?.textContent).toBe('1');
  group.destroy();
});

it('keeps expanded rows (hover and focus) across unchanged sidebar refreshes', async () => {
  const f = fixture();
  f.group.update('coordinator-1');
  f.host.querySelector<HTMLButtonElement>('.coordinator-conversations-toggle')!.click();
  await vi.waitFor(() => expect(f.host.querySelectorAll('.conv-item')).toHaveLength(3));
  const first = f.host.querySelector<HTMLElement>('.conv-item[data-conv-id="worker-empty"]')!;
  first.focus();
  f.group.refresh(); f.group.revalidate(); f.group.update('coordinator-1');
  expect(f.host.querySelector('.conv-item[data-conv-id="worker-empty"]')).toBe(first);
  f.renderRow.mockImplementation((c: { id: string }) => `<div class="conv-item" data-conv-id="${c.id}">${c.id}!</div>`);
  f.group.refresh();
  const replaced = f.host.querySelector<HTMLElement>('.conv-item[data-conv-id="worker-empty"]')!;
  expect(replaced).not.toBe(first);
  expect(document.activeElement).toBe(replaced);
  f.group.destroy();
});

it('repaints an unchanged group without a DOM write; a new runner rewrites only the live label', async () => {
  const host = document.createElement('div');
  document.body.replaceChildren(host);
  const rows: CoordinatorConversationRow[] = [
    { id: 'worker-a', title: 'A', _coordinatorSource: 'coordinator-1', updatedAt: 2 },
    { id: 'worker-b', title: 'B', _coordinatorSource: 'coordinator-1', updatedAt: 1 },
  ];
  const running = new Set(['worker-a']);
  const group = createCoordinatorConversationGroup({
    host, rows: () => rows,
    readPage: async () => ({ conversations: [], nextCursor: null, coverage: 'complete' as const }),
    open: vi.fn(), renderRow: row => `<div class="conv-item" data-conv-id="${row.id}">${row.id}</div>`,
    activeConversationId: () => '', isRunning: row => running.has(row.id),
    readExpanded: () => null, writeExpanded: vi.fn(),
  });
  group.update('coordinator-1');
  await vi.waitFor(() => expect(host.querySelector('.coordinator-conversations-count')?.textContent).toBe('2'));
  const observer = new MutationObserver(() => undefined);
  observer.observe(host, { subtree: true, childList: true, attributes: true, characterData: true });
  // Every streamed event of any conversation used to repaint the folded group.
  for (let event = 0; event < 5; event += 1) { group.update('coordinator-1'); group.revalidate(); group.refresh(); }
  expect(observer.takeRecords()).toEqual([]);
  running.add('worker-b');
  group.refresh();
  const writes = observer.takeRecords().map(record => (record.type === 'attributes'
    ? `@${record.attributeName}` : (record.target as Element).className));
  expect(writes).toEqual(['coordinator-conversations-live', '@aria-label']);
  expect(host.querySelector('.coordinator-conversations-live')?.textContent).toBe('projectCoordination.running:2');
  observer.disconnect();
  group.destroy();
});

it('paints each group once per sidebar refresh', async () => {
  const host = document.createElement('div');
  document.body.replaceChildren(host);
  const rows: CoordinatorConversationRow[] = [
    { id: 'worker-a', title: 'A', _coordinatorSource: 'coordinator-1', updatedAt: 2 },
    { id: 'worker-b', title: 'B', _coordinatorSource: 'coordinator-1', updatedAt: 1 },
  ];
  const isRunning = vi.fn(() => false);
  const groups = createCoordinatorConversationGroups({
    pinned: () => [{ id: 'coordinator-1', path: '/project', host }], historySettled: () => true, projectPath: () => '',
    listHost: document.createElement('div'), rows: () => rows,
    readPage: vi.fn(async () => ({ conversations: [], nextCursor: null, coverage: 'complete' as const })),
    open: vi.fn(), renderRow: () => '', activeConversationId: () => '', isRunning,
  });
  groups.refresh([]);
  await vi.waitFor(() => expect(document.querySelector('.coordinator-conversations-count')?.textContent).toBe('2'));
  isRunning.mockClear();
  groups.refresh([]);
  expect(isRunning).toHaveBeenCalledTimes(rows.length);
  groups.destroy();
});

it('refreshes catalog rows after adopting server inventory', async () => {
  const f = fixture();
  f.group.update('coordinator-1');
  await vi.waitFor(() => expect(f.readPage).toHaveBeenCalledOnce());
  expect(f.refresh).toHaveBeenCalledOnce();
  f.group.destroy();
});

it('discovers legacy members from the roster when the catalog has no provenance yet', async () => {
  const host = document.createElement('div');
  document.body.replaceChildren(host);
  const rows: CoordinatorConversationRow[] = [];
  const readPage = vi.fn(async () => ({
    conversations: [{ conversationId: 'legacy-worker', title: 'Legacy work', turnCount: 1,
      coordinatorId: 'coordinator-1', folderId: null, createdAt: 1, updatedAt: 2 }],
    nextCursor: null, coverage: 'complete' as const,
  }));
  const groups = createCoordinatorConversationGroups({
    pinned: () => [{ id: 'coordinator-1', path: '/project', host }], historySettled: () => true, projectPath: () => '',
    listHost: document.createElement('div'), rows: () => rows, readPage,
    adoptPage: page => {
      for (const item of page.conversations) rows.push({
        id: item.conversationId, title: item.title,
        _coordinatorSource: item.coordinatorId, updatedAt: item.updatedAt,
      });
    },
    adoptCoordinator: (id, path) => {
      rows.push({ id, projectPath: path });
    },
    open: vi.fn(), renderRow: () => '', activeConversationId: () => '',
  });
  groups.refresh();
  await vi.waitFor(() => expect(rows.map(row => row.id)).toEqual(['coordinator-1', 'legacy-worker']));
  expect(document.querySelector('.coordinator-conversations-count')?.textContent).toBe('1');
  groups.destroy();
});

it('does not storm retries on sidebar refresh after a failed roster discovery; recovers on explicit revalidate after backoff', async () => {
  let now = 500_000;
  const nowSpy = vi.spyOn(Date, 'now').mockImplementation(() => now);
  const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined);
  try {
    const host = document.createElement('div');
    document.body.replaceChildren(host);
    const rows: CoordinatorConversationRow[] = [];
    const readPage = vi.fn()
      .mockRejectedValueOnce(new Error('temporary history contention'))
      .mockResolvedValue({
        conversations: [{ conversationId: 'legacy-worker', title: 'Legacy work', turnCount: 1,
          coordinatorId: 'coordinator-1', folderId: null, createdAt: 1, updatedAt: 2 }],
        nextCursor: null, coverage: 'complete' as const,
      });
    const groups = createCoordinatorConversationGroups({
      pinned: () => [{ id: 'coordinator-1', path: '/project', host }], historySettled: () => true, projectPath: () => '',
      listHost: document.createElement('div'), rows: () => rows, readPage,
      adoptPage: page => {
        for (const item of page.conversations) rows.push({
          id: item.conversationId, title: item.title,
          _coordinatorSource: item.coordinatorId, updatedAt: item.updatedAt,
        });
      },
      open: vi.fn(), renderRow: () => '', activeConversationId: () => '',
    });
    groups.refresh();
    await vi.waitFor(() => expect(readPage).toHaveBeenCalledTimes(1));
    // Sidebar repaints alone must NOT immediately re-fire a failed read.
    groups.refresh();
    await Promise.resolve();
    expect(readPage).toHaveBeenCalledTimes(1);
    // After the 2s backoff elapses, explicit revalidate retries and recovers.
    now += 2_000;
    groups.revalidate();
    await vi.waitFor(() => expect(readPage).toHaveBeenCalledTimes(2));
    expect(rows.map(row => row.id)).toEqual(['legacy-worker']);
    groups.destroy();
  } finally {
    nowSpy.mockRestore();
    warn.mockRestore();
  }
});

it('loads a known Coordinator group before any Worker is in the local catalog', async () => {
  const host = document.createElement('div');
  const coordinator = document.createElement('div');
  coordinator.id = 'projectCoordinatorEntry';
  document.body.replaceChildren(host, coordinator);
  const rows: CoordinatorConversationRow[] = [];
  const groups = createCoordinatorConversationGroups({
    pinned: () => [{ id: 'coordinator-1', path: '/project', host }], historySettled: () => true, projectPath: () => '',
    listHost: document.createElement('div'),
    rows: () => rows,
    readPage: vi.fn(async () => ({ conversations: [{ conversationId: 'worker-cold', title: 'Cold worker', turnCount: 1, coordinatorId: 'coordinator-1', folderId: null }], nextCursor: null, coverage: 'complete' as const })),
    adoptPage: page => { for (const row of page.conversations) rows.push({ id: row.conversationId, title: row.title, _coordinatorSource: row.coordinatorId }); },
    open: vi.fn(), renderRow: row => `<div class="conv-item" data-conv-id="${row.id}">${row.title}</div>`, activeConversationId: () => '',
  });
  groups.refresh([]);
  expect(document.querySelector('.coordinator-conversations')).not.toBeNull();
  await vi.waitFor(() => expect(document.querySelector('.coordinator-conversations-count')?.textContent).toBe('1'));
  expect(document.querySelector('.coordinator-conversations-toggle')?.getAttribute('aria-expanded')).toBe('false');
  groups.destroy();
});

it('does not fabricate a row for a Coordinator that is not in the shown view', () => {
  const listHost = document.createElement('div');
  document.body.replaceChildren(listHost);
  const worker = { id: 'worker', title: 'Historical Worker', _coordinatorSource: 'missing-coordinator', _serverRev: 1 };
  const renderRow = vi.fn((row: CoordinatorConversationRow) => `<div class="conv-item" data-conv-id="${row.id}">${row.title}</div>`);
  const groups = createCoordinatorConversationGroups({
    listHost, pinned: () => [], historySettled: () => true, projectPath: () => '/project',
    rows: () => [worker], readPage: vi.fn(), open: vi.fn(), renderRow, activeConversationId: () => '',
  });
  groups.refresh([worker]);
  expect(document.querySelector('.coordinator-history-entry')).toBeNull();
  expect(document.querySelector('.coordinator-conversations')).toBeNull();
  expect(renderRow).not.toHaveBeenCalled();
  groups.destroy();
});

function sidebar(initial: { pinned?: string; settled?: boolean; view?: string[] } = {}) {
  const column = document.createElement('div');
  const leader = document.createElement('div'); leader.id = 'leader';
  const listHost = document.createElement('div'); listHost.id = 'list';
  column.append(leader, listHost);
  document.body.replaceChildren(column);
  const rows: CoordinatorConversationRow[] = [
    { id: 'current', title: 'Project coordinator', _serverRev: 3, updatedAt: 30 },
    { id: 'replaced', title: 'Project coordinator', _serverRev: 2, updatedAt: 20 },
    { id: 'other-project', title: 'Project coordinator', _serverRev: 1, updatedAt: 10 },
    { id: 'current-worker', title: 'Current work', _coordinatorSource: 'current', _serverRev: 1 },
    { id: 'replaced-worker', title: 'Earlier work', _coordinatorSource: 'replaced', _serverRev: 1 },
    { id: 'other-worker', title: 'Other work', _coordinatorSource: 'other-project', _serverRev: 1 },
    { id: 'router', title: 'Global Router', _serverRev: 1 },
    { id: 'router-worker', title: 'Routed work', _coordinatorSource: 'router', _serverRev: 1 },
  ];
  const state = { pinned: initial.pinned ?? '', settled: initial.settled ?? true, view: initial.view ?? ['current', 'replaced', 'router'] };
  const open = vi.fn();
  let active = '';
  const groups = createCoordinatorConversationGroups({
    listHost,
    pinned: () => [...(state.pinned ? [{ id: state.pinned, path: '/alpha', host: leader }] : []), { id: 'router', path: '', host: leader }],
    historySettled: () => state.settled,
    projectPath: () => '/alpha',
    rows: () => rows,
    readPage: vi.fn(async () => ({ conversations: [], nextCursor: null, coverage: 'complete' as const })),
    open, activeConversationId: () => active,
    renderRow: row => `<div class="conv-item" data-conv-id="${row.id}"><span class="conv-title">${row.title}</span><div class="conv-actions"><button class="conv-copy-id" data-conv-id="${row.id}">copy</button><button class="conv-rename" data-conv-id="${row.id}">rename</button></div></div>`,
  });
  const refresh = () => groups.refresh(rows.filter(row => state.view.includes(row.id)));
  const historyRows = () => [...document.querySelectorAll<HTMLElement>('.coordinator-history-entry .conv-item')].map(row => row.dataset.convId);
  return { leader, listHost, rows, state, open, groups, refresh, historyRows, setActive: (id: string) => { active = id; } };
}

it('waits for the binding before calling any conversation a replaced Coordinator', () => {
  const f = sidebar({ settled: false });
  f.refresh();
  expect(f.historyRows()).toEqual([]);
  expect(document.querySelectorAll('.coordinator-conversations-host')).toHaveLength(0);
  f.state.pinned = 'current';
  f.refresh();
  expect(f.historyRows()).toEqual([]);
  expect(f.leader.nextElementSibling?.className).toBe('coordinator-conversations-host');
  f.groups.destroy();
});

it('moves a Coordinator classified before its binding under the pinned entry without leaving a second row', () => {
  // A failed binding read leaves nothing pinned: the bound Coordinator shows as a row of its own.
  const f = sidebar();
  f.refresh();
  expect(f.historyRows()).toEqual(['current', 'replaced']);
  expect(f.groups.hasHistoryRow('current')).toBe(true);
  f.state.pinned = 'current';
  f.refresh();
  expect(f.historyRows()).toEqual(['replaced']);
  expect(f.groups.hasHistoryRow('current')).toBe(false);
  expect(f.leader.nextElementSibling?.className).toBe('coordinator-conversations-host');
  expect(document.querySelectorAll('.coordinator-conversations')).toHaveLength(2);
  expect(document.querySelectorAll('.coordinator-conversations-host')).toHaveLength(2);
  f.groups.destroy();
  expect(document.body.querySelectorAll('.coordinator-history-entry, .coordinator-conversations-host')).toHaveLength(0);
});

it('removes every node it painted when a Coordinator leaves the view and paints one row on return', () => {
  const f = sidebar({ pinned: 'current' });
  f.refresh();
  expect(f.historyRows()).toEqual(['replaced']);
  f.state.view = ['other-project'];
  f.state.pinned = '';
  f.refresh();
  expect(f.historyRows()).toEqual(['other-project']);
  expect(document.querySelectorAll('.coordinator-conversations-host')).toHaveLength(1);
  f.state.view = ['current', 'replaced'];
  f.state.pinned = 'current';
  f.refresh();
  f.refresh();
  expect(f.historyRows()).toEqual(['replaced']);
  expect(document.querySelectorAll('.coordinator-conversations')).toHaveLength(2);
  // A presence-only refresh (a pinned entry changed) reconciles against the last shown view.
  f.groups.refresh();
  expect(f.historyRows()).toEqual(['replaced']);
  expect(document.querySelectorAll('.coordinator-conversations')).toHaveLength(2);
  f.groups.destroy();
});

it('reserves pinned ids, keeps a replaced Coordinator row current, and opens it', () => {
  const f = sidebar({ pinned: 'current' });
  f.refresh();
  expect(f.historyRows()).toEqual(['replaced']);
  const row = () => document.querySelector<HTMLElement>('.coordinator-history-entry .conv-item')!;
  expect(row().querySelector<HTMLButtonElement>('.conv-copy-id')!.dataset.convId).toBe('replaced');
  expect(row().querySelector('.conv-rename')).toBeNull();
  expect(row().getAttribute('role')).toBe('button');
  f.rows.find(item => item.id === 'replaced')!.title = 'Renamed coordinator';
  f.setActive('replaced');
  f.refresh();
  expect(row().querySelector('.conv-title')!.textContent).toBe('Renamed coordinator');
  expect(row().classList.contains('active')).toBe(true);
  row().querySelector<HTMLElement>('.conv-title')!.click();
  expect(f.open).toHaveBeenCalledWith('replaced');
  const copy = row().querySelector<HTMLButtonElement>('.conv-copy-id')!;
  copy.click();
  copy.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
  expect(f.open).toHaveBeenCalledTimes(1);
  row().dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
  expect(f.open).toHaveBeenCalledTimes(2);
  f.groups.destroy();
});

it('folds with the date groups\' down chevron and leaves review marks to the rows', async () => {
  const f = fixture();
  f.group.update('coordinator-1');
  const button = f.host.querySelector<HTMLButtonElement>('.coordinator-conversations-toggle')!;
  const chevron = button.querySelector('svg.coordinator-conversations-chevron')!;
  expect(chevron.getAttribute('aria-hidden')).toBe('true');
  expect(chevron.querySelector('polyline')?.getAttribute('points')).toBe('6 9 12 15 18 9');
  expect(button.classList.contains('is-expanded')).toBe(false);
  await vi.waitFor(() => expect(button.getAttribute('aria-label')).toBe(
    'projectCoordination.conversations: (3), projectCoordination.running:1'));
  expect(button.querySelector('.conv-review-dot')).toBeNull();
  button.click();
  expect(button.classList.contains('is-expanded')).toBe(true);
  f.group.destroy();
});

it('refreshes a loaded inventory when a later Worker changes the catalog', async () => {
  const f = fixture();
  f.group.update('coordinator-1');
  await vi.waitFor(() => expect(f.refresh).toHaveBeenCalledOnce());
  // Neither adopted members nor edits to known members re-read the inventory.
  f.group.update('coordinator-1');
  const known = f.rows.find(row => row.id === 'worker-new')!;
  Object.assign(known, { _serverRev: 9, _serverTurnCount: 4, updatedAt: 99 });
  f.group.update('coordinator-1');
  await Promise.resolve();
  expect(f.readPage).toHaveBeenCalledOnce();
  f.rows.push({ id: 'worker-later', title: 'Later work', _coordinatorSource: 'coordinator-1', updatedAt: 30 });
  f.group.update('coordinator-1');
  await vi.waitFor(() => expect(f.readPage).toHaveBeenCalledTimes(2));
  f.group.destroy();
});

it('refreshes a loaded inventory on a forced revalidation so a newly dispatched Worker appears at once', async () => {
  const host = document.createElement('div');
  document.body.replaceChildren(host);
  const rows: CoordinatorConversationRow[] = [];
  const readPage = vi.fn()
    .mockResolvedValueOnce({
      conversations: [{ conversationId: 'worker-first', title: 'First', turnCount: 1,
        coordinatorId: 'coordinator-1', folderId: null, createdAt: 1, updatedAt: 2 }],
      nextCursor: null, coverage: 'complete' as const,
    })
    .mockResolvedValue({
      conversations: [
        { conversationId: 'worker-first', title: 'First', turnCount: 1,
          coordinatorId: 'coordinator-1', folderId: null, createdAt: 1, updatedAt: 2 },
        { conversationId: 'worker-just-dispatched', title: 'Just dispatched', turnCount: 1,
          coordinatorId: 'coordinator-1', folderId: null, createdAt: 3, updatedAt: 3 },
      ],
      nextCursor: null, coverage: 'complete' as const,
    });
  const group = createCoordinatorConversationGroup({
    host, rows: () => rows, readPage,
    adoptPage: page => {
      for (const item of page.conversations) {
        if (!rows.some(row => row.id === item.conversationId)) rows.push({
          id: item.conversationId, title: item.title, _coordinatorSource: item.coordinatorId,
          updatedAt: item.updatedAt,
        });
      }
    },
    open: vi.fn(), renderRow: () => '', activeConversationId: () => '',
    readExpanded: () => null, writeExpanded: vi.fn(),
  });
  group.update('coordinator-1');
  await vi.waitFor(() => expect(rows.map(row => row.id)).toEqual(['worker-first']));
  expect(readPage).toHaveBeenCalledTimes(1);
  // A dispatch invalidates the already-loaded inventory; no local catalog row exists yet.
  group.revalidate({ force: true });
  await vi.waitFor(() => expect(rows.map(row => row.id)).toEqual(['worker-first', 'worker-just-dispatched']));
  expect(readPage).toHaveBeenCalledTimes(2);
  // A forced revalidation already in flight coalesces into one trailing read.
  group.revalidate({ force: true });
  group.revalidate({ force: true });
  group.revalidate({ force: true });
  await vi.waitFor(() => expect(readPage).toHaveBeenCalledTimes(4));
  await new Promise(resolve => setTimeout(resolve, 0));
  expect(readPage).toHaveBeenCalledTimes(4);
  group.destroy();
});

it('remembers each coordinator independently and keeps the group beneath its own entry', async () => {
  const f = fixture();
  const readExpanded = vi.fn((id: string) => id === 'coordinator-1');
  const writeExpanded = vi.fn();
  const host = document.createElement('div');
  const second = createCoordinatorConversationGroup({
    host, rows: () => [{ id: 'worker-empty', _coordinatorSource: 'coordinator-1', _serverRev: 1 }],
    readPage: f.readPage, open: f.open, renderRow: f.renderRow,
    activeConversationId: () => '', readExpanded, writeExpanded,
  });
  second.update('coordinator-1');
  expect(host.querySelector('.coordinator-conversations')?.getAttribute('data-coordinator-id')).toBe('coordinator-1');
  expect(host.querySelector('button')!.getAttribute('aria-expanded')).toBe('true');
  host.querySelector<HTMLButtonElement>('button')!.click();
  expect(writeExpanded).toHaveBeenCalledWith('coordinator-1', false);
  expect(second.isCoordinatorConversation('worker-empty')).toBe(true);
  expect(second.isCoordinatorConversation('owner-worker-like')).toBe(false);
  second.destroy();
});

it('shows only the running tally and keeps background tags on the rows', async () => {
  // Owner report 2026-11-13: 29 Workers ran background commands and the sidebar showed none.
  // Owner report 2026-11-18: a second background tally crowded the header into overlap.
  const host = document.createElement('div');
  document.body.replaceChildren(host);
  const rows: CoordinatorConversationRow[] = [
    { id: 'worker-a', title: 'A', _coordinatorSource: 'coordinator-1', updatedAt: 3 },
    { id: 'worker-b', title: 'B', _coordinatorSource: 'coordinator-1', updatedAt: 2 },
    { id: 'worker-c', title: 'C', _coordinatorSource: 'coordinator-1', updatedAt: 1 },
  ];
  const background = new Set(['worker-a', 'worker-b']);
  const group = createCoordinatorConversationGroup({
    host, rows: () => rows,
    readPage: async () => ({ conversations: [], nextCursor: null, coverage: 'complete' as const }),
    open: vi.fn(),
    // The shared row renderer: a background row carries its tag inside the date line.
    renderRow: row => `<div class="conv-item" data-conv-id="${row.id}"><div class="conv-date"><span class="conv-date-text">t</span>${background.has(row.id) ? '<span class="conv-status-tag conv-status-background">bg</span>' : ''}</div></div>`,
    activeConversationId: () => '', isRunning: row => row.id === 'worker-a',
    status: row => (row.id === 'worker-c' ? 'done' : 'running'),
    readExpanded: () => true, writeExpanded: vi.fn(),
  });
  group.update('coordinator-1');
  await vi.waitFor(() => expect(host.querySelector('.coordinator-conversations-count')?.textContent).toBe('3'));
  expect(host.querySelector('.coordinator-conversations-live')?.textContent).toBe('projectCoordination.running:1');
  const tags = () => [...host.querySelectorAll('.conv-item')].map(row => [row.getAttribute('data-conv-id'),
    [...row.querySelectorAll('.conv-date > span')].map(span => span.className)]);
  expect(tags()).toEqual([
    ['worker-a', ['coordinator-conversations-time', 'coordinator-conversations-status is-running', 'conv-status-tag conv-status-background']],
    ['worker-b', ['coordinator-conversations-time', 'coordinator-conversations-status is-running', 'conv-status-tag conv-status-background']],
    ['worker-c', ['coordinator-conversations-time', 'coordinator-conversations-status is-done']],
  ]);
  background.clear();
  group.refresh();
  expect(host.querySelector('.coordinator-conversations-live')?.textContent).toBe('projectCoordination.running:1');
  expect(host.querySelectorAll('.conv-status-background')).toHaveLength(0);
  group.destroy();
});

it('pins running children above newer idle rows and counts every runner', async () => {
  const host = document.createElement('div');
  document.body.replaceChildren(host);
  const rows: CoordinatorConversationRow[] = [
    { id: 'worker-newest-idle', title: 'Newest idle', _coordinatorSource: 'coordinator-1', updatedAt: 300 },
    { id: 'worker-busy-old', title: 'Long running', _coordinatorSource: 'coordinator-1', updatedAt: 100 },
    { id: 'worker-middle', title: 'Middle', _coordinatorSource: 'coordinator-1', updatedAt: 200 },
    { id: 'worker-busy-other', title: 'Other running', _coordinatorSource: 'coordinator-1', updatedAt: 50 },
    { id: 'ordinary', title: 'Not a child', updatedAt: 400 },
  ];
  const running = new Set(['worker-busy-old', 'worker-busy-other']);
  const group = createCoordinatorConversationGroup({
    host, rows: () => rows,
    readPage: async () => ({ conversations: [], nextCursor: null, coverage: 'complete' as const }),
    open: vi.fn(), renderRow: row => `<div class="conv-item" data-conv-id="${row.id}">${row.id}</div>`,
    activeConversationId: () => '', isRunning: row => running.has(row.id),
    readExpanded: () => true, writeExpanded: vi.fn(),
  });
  const rendered = () => [...host.querySelectorAll<HTMLElement>('.conv-item')].map(row => row.dataset.convId);
  group.update('coordinator-1');
  await vi.waitFor(() => expect(rendered()).toHaveLength(4));
  // A long-running Worker's timestamp stops advancing while its Turn streams;
  // it stays above newer idle rows instead of sinking below the page window.
  expect(rendered()).toEqual(['worker-busy-old', 'worker-busy-other', 'worker-newest-idle', 'worker-middle']);
  expect(host.querySelector('.coordinator-conversations-count')?.textContent).toBe('4');
  expect(host.querySelector('.coordinator-conversations-live')?.textContent).toBe('projectCoordination.running:2');
  running.add('worker-newest-idle');
  group.refresh();
  expect(rendered()).toEqual(['worker-newest-idle', 'worker-busy-old', 'worker-busy-other', 'worker-middle']);
  expect(host.querySelector('.coordinator-conversations-live')?.textContent).toBe('projectCoordination.running:3');
  group.destroy();
});

it('renders a bounded page of a large inventory and pages as the body scrolls', async () => {
  const host = document.createElement('div');
  document.body.replaceChildren(host);
  const rows: CoordinatorConversationRow[] = Array.from({ length: 5 }, (_, index) => ({
    id: `worker-${index}`, title: `Work ${index}`, _coordinatorSource: 'coordinator-1', updatedAt: 100 - index,
  }));
  const renderRow = vi.fn((row: CoordinatorConversationRow) =>
    `<div class="conv-item" data-conv-id="${row.id}">${row.id}</div>`);
  class FakeObserver {
    static last: FakeObserver | null = null;
    readonly observed: Element[] = [];
    readonly options: IntersectionObserverInit | undefined;
    readonly callback: (entries: Pick<IntersectionObserverEntry, 'isIntersecting'>[]) => void;
    constructor(callback: FakeObserver['callback'], options?: IntersectionObserverInit) {
      this.callback = callback; this.options = options; FakeObserver.last = this;
    }
    observe(node: Element) { this.observed.push(node); }
    unobserve() {}
    disconnect() { this.observed.length = 0; }
  }
  const view = window as unknown as { IntersectionObserver?: unknown };
  view.IntersectionObserver = FakeObserver;
  try {
    const group = createCoordinatorConversationGroup({
      host, rows: () => rows,
      readPage: async () => ({ conversations: [], nextCursor: null, coverage: 'complete' as const }),
      open: vi.fn(), renderRow, activeConversationId: () => '',
      readExpanded: () => true, writeExpanded: vi.fn(), pageSize: 2,
    });
    group.update('coordinator-1');
    await vi.waitFor(() => expect(host.querySelectorAll('.conv-item')).toHaveLength(2));
    const body = host.querySelector<HTMLElement>('.coordinator-conversations-body')!;
    // Only the rendered page is built; the header still counts the whole inventory.
    expect(host.querySelector('.coordinator-conversations-count')?.textContent).toBe('5');
    expect(FakeObserver.last?.options?.root).toBe(body);
    renderRow.mockClear();
    group.refresh();
    expect(renderRow).toHaveBeenCalledTimes(2);
    FakeObserver.last!.callback([{ isIntersecting: true }]);
    await vi.waitFor(() => expect(host.querySelectorAll('.conv-item')).toHaveLength(4));
    FakeObserver.last!.callback([{ isIntersecting: true }]);
    await vi.waitFor(() => expect(host.querySelectorAll('.conv-item')).toHaveLength(5));
    expect(host.querySelector('.conv-window-sentinel')).toBeNull();
    group.destroy();
  } finally { delete view.IntersectionObserver; }
});

it('ages a row label in place instead of replacing the expanded rows', async () => {
  const host = document.createElement('div');
  document.body.replaceChildren(host);
  const now = Date.now();
  const rows: CoordinatorConversationRow[] = [
    { id: 'worker-a', title: 'A', _coordinatorSource: 'coordinator-1', updatedAt: now - 59_700 },
    { id: 'worker-b', title: 'B', _coordinatorSource: 'coordinator-1', updatedAt: now - 120_000 },
  ];
  const group = createCoordinatorConversationGroup({
    host, rows: () => rows,
    readPage: async () => ({ conversations: [], nextCursor: null, coverage: 'complete' as const }),
    open: vi.fn(), renderRow: row => `<div class="conv-item" data-conv-id="${row.id}"><div class="conv-date"><span class="conv-date-text">t</span></div></div>`,
    activeConversationId: () => '', readExpanded: () => true, writeExpanded: vi.fn(),
  });
  group.update('coordinator-1');
  await vi.waitFor(() => expect(host.querySelectorAll('.conv-item')).toHaveLength(2));
  const first = host.querySelector<HTMLElement>('.conv-item[data-conv-id="worker-a"]')!;
  const before = first.querySelector('.coordinator-conversations-time')?.textContent;
  await new Promise(resolve => setTimeout(resolve, 900));
  group.refresh();
  const after = host.querySelector<HTMLElement>('.conv-item[data-conv-id="worker-a"]')!;
  // Same node: a minute label aging must not flash the list or drop hover/focus.
  expect(after).toBe(first);
  expect(after.querySelector('.coordinator-conversations-time')?.textContent).not.toBe(before);
  group.destroy();
});

it('does not re-fetch permanent HTTP 404 errors across repeated refreshes and updates', async () => {
  const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined);
  try {
    const host = document.createElement('div');
    document.body.replaceChildren(host);
    const notFound = () => Object.assign(new Error('not found'), { status: 404 });
    const readPage = vi.fn(async () => { throw notFound(); });
    const groups = createCoordinatorConversationGroups({
      pinned: () => [{ id: 'coordinator-1', path: '/project', host }], historySettled: () => true, projectPath: () => '',
      listHost: document.createElement('div'), rows: () => [], readPage,
      open: vi.fn(), renderRow: () => '', activeConversationId: () => '',
    });
    groups.refresh();
    await vi.waitFor(() => expect(warn).toHaveBeenCalledTimes(1));
    for (let i = 0; i < 5; i += 1) groups.refresh();
    await Promise.resolve();
    expect(readPage).toHaveBeenCalledTimes(1);
    groups.destroy();

    const singleHost = document.createElement('div');
    document.body.replaceChildren(singleHost);
    const singleReadPage = vi.fn(async () => { throw notFound(); });
    const group = createCoordinatorConversationGroup({
      host: singleHost,
      rows: () => [{ id: 'worker-1', title: 'Work', _coordinatorSource: 'coordinator-1' }],
      readPage: singleReadPage,
      open: vi.fn(), renderRow: row => `<div class="conv-item" data-conv-id="${row.id}">${row.id}</div>`,
      activeConversationId: () => '', readExpanded: () => null, writeExpanded: vi.fn(),
    });
    group.update('coordinator-1');
    await vi.waitFor(() => expect(warn).toHaveBeenCalledTimes(2));
    for (let i = 0; i < 5; i += 1) {
      group.update('coordinator-1');
      group.revalidate();
    }
    singleHost.querySelector<HTMLButtonElement>('.coordinator-conversations-toggle')!.click();
    await Promise.resolve();
    expect(singleReadPage).toHaveBeenCalledTimes(1);
    group.destroy();
  } finally {
    warn.mockRestore();
  }
});

it('backs off immediately on the first transient failure, never storms on refresh, and recovers via revalidate once backoff elapses', async () => {
  let now = 1_000_000;
  const nowSpy = vi.spyOn(Date, 'now').mockImplementation(() => now);
  const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined);
  try {
    const host = document.createElement('div');
    document.body.replaceChildren(host);
    const rows: CoordinatorConversationRow[] = [];
    const readPage = vi.fn()
      .mockRejectedValueOnce(new Error('temporary history contention'))
      .mockRejectedValueOnce(Object.assign(new Error('service unavailable'), { status: 503 }))
      .mockResolvedValue({
        conversations: [{ conversationId: 'legacy-worker', title: 'Legacy work', turnCount: 1,
          coordinatorId: 'coordinator-1', folderId: null, createdAt: 1, updatedAt: 2 }],
        nextCursor: null, coverage: 'complete' as const,
      });
    const groups = createCoordinatorConversationGroups({
      pinned: () => [{ id: 'coordinator-1', path: '/project', host }], historySettled: () => true, projectPath: () => '',
      listHost: document.createElement('div'), rows: () => rows, readPage,
      adoptPage: page => {
        for (const item of page.conversations) rows.push({
          id: item.conversationId, title: item.title,
          _coordinatorSource: item.coordinatorId, updatedAt: item.updatedAt,
        });
      },
      open: vi.fn(), renderRow: () => '', activeConversationId: () => '',
    });
    groups.refresh();
    await vi.waitFor(() => expect(warn).toHaveBeenCalledTimes(1));
    expect(readPage).toHaveBeenCalledTimes(1);

    // First transient failure enters 2s backoff immediately (no 0ms storm) and refresh never retries.
    for (let i = 0; i < 5; i += 1) groups.refresh();
    now += 1_999;
    groups.revalidate();
    await Promise.resolve();
    expect(readPage).toHaveBeenCalledTimes(1);

    // After 2s backoff, explicit revalidate retries (second failure enters 4s backoff).
    now += 1;
    groups.revalidate();
    await vi.waitFor(() => expect(warn).toHaveBeenCalledTimes(2));
    expect(readPage).toHaveBeenCalledTimes(2);

    now += 3_999;
    groups.revalidate();
    await Promise.resolve();
    expect(readPage).toHaveBeenCalledTimes(2);

    // Once 4s backoff elapses, revalidate retries and recovers.
    now += 1;
    groups.revalidate();
    await vi.waitFor(() => expect(rows.map(row => row.id)).toEqual(['legacy-worker']));
    expect(readPage).toHaveBeenCalledTimes(3);
    groups.refresh();
    await Promise.resolve();
    expect(readPage).toHaveBeenCalledTimes(3);
    groups.destroy();
  } finally {
    nowSpy.mockRestore();
    warn.mockRestore();
  }
});

it('keeps backoff bounded at MAX_RETRY_BACKOFF_MS instead of retiring after 7 failed reads', async () => {
  let now = 2_000_000;
  const nowSpy = vi.spyOn(Date, 'now').mockImplementation(() => now);
  const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined);
  try {
    const host = document.createElement('div');
    document.body.replaceChildren(host);
    const readPage = vi.fn(async (): Promise<CoordinatorConversationPage> => {
      throw Object.assign(new Error('too many requests'), { status: 429 });
    });
    const group = createCoordinatorConversationGroup({
      host,
      rows: () => [{ id: 'worker-1', title: 'Work', _coordinatorSource: 'coordinator-1' }],
      readPage,
      open: vi.fn(), renderRow: row => `<div class="conv-item" data-conv-id="${row.id}">${row.id}</div>`,
      activeConversationId: () => '', readExpanded: () => null, writeExpanded: vi.fn(),
    });
    group.update('coordinator-1');
    await vi.waitFor(() => expect(warn).toHaveBeenCalledTimes(1));

    const delays = [2_000, 4_000, 8_000, 16_000, 32_000, 60_000];
    for (let retry = 0; retry < delays.length; retry += 1) {
      const delay = delays[retry];
      now += delay - 1;
      group.revalidate();
      expect(readPage).toHaveBeenCalledTimes(retry + 1);
      now += 1;
      group.revalidate();
      await vi.waitFor(() => expect(warn).toHaveBeenCalledTimes(retry + 2));
      expect(readPage).toHaveBeenCalledTimes(retry + 2);
    }

    expect(readPage).toHaveBeenCalledTimes(7);
    // The seventh failure caps backoff at 60s rather than suppressing retries forever.
    now += 59_999;
    group.revalidate();
    await Promise.resolve();
    expect(readPage).toHaveBeenCalledTimes(7);
    now += 1;
    readPage.mockResolvedValueOnce({ conversations: [], nextCursor: null, coverage: 'complete' });
    group.revalidate();
    await vi.waitFor(() => expect(readPage).toHaveBeenCalledTimes(8));
    await Promise.resolve();
    expect(warn).toHaveBeenCalledTimes(7);
    group.destroy();
  } finally {
    nowSpy.mockRestore();
    warn.mockRestore();
  }
});

it('clears permanent and backoff suppression when revalidate is called with force: true', async () => {
  let now = 3_000_000;
  const nowSpy = vi.spyOn(Date, 'now').mockImplementation(() => now);
  const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined);
  try {
    // Permanent 404 suppression cleared by force: true, re-suppressed if forced retry still 404s.
    const hostA = document.createElement('div');
    document.body.replaceChildren(hostA);
    const rowsA: CoordinatorConversationRow[] = [];
    const readPageA = vi.fn()
      .mockRejectedValueOnce(Object.assign(new Error('not found'), { status: 404 }))
      .mockRejectedValueOnce(Object.assign(new Error('still not found'), { status: 404 }))
      .mockResolvedValueOnce({
        conversations: [{ conversationId: 'worker-recovered', title: 'Recovered', turnCount: 1,
          coordinatorId: 'coordinator-1', folderId: null, createdAt: 1, updatedAt: 2 }],
        nextCursor: null, coverage: 'complete' as const,
      })
      .mockResolvedValue({
        conversations: [
          { conversationId: 'worker-recovered', title: 'Recovered', turnCount: 1,
            coordinatorId: 'coordinator-1', folderId: null, createdAt: 1, updatedAt: 2 },
          { conversationId: 'worker-after-force', title: 'Dispatched later', turnCount: 1,
            coordinatorId: 'coordinator-1', folderId: null, createdAt: 3, updatedAt: 3 },
        ],
        nextCursor: null, coverage: 'complete' as const,
      });
    const groupA = createCoordinatorConversationGroup({
      host: hostA, rows: () => rowsA, readPage: readPageA,
      adoptPage: page => {
        for (const item of page.conversations) {
          if (!rowsA.some(row => row.id === item.conversationId)) rowsA.push({
            id: item.conversationId, title: item.title, _coordinatorSource: item.coordinatorId,
          });
        }
      },
      open: vi.fn(), renderRow: () => '', activeConversationId: () => '',
      readExpanded: () => null, writeExpanded: vi.fn(),
    });
    groupA.update('coordinator-1');
    await vi.waitFor(() => expect(warn).toHaveBeenCalledTimes(1));
    groupA.update('coordinator-1');
    groupA.revalidate();
    expect(readPageA).toHaveBeenCalledTimes(1);

    groupA.revalidate({ force: true });
    await vi.waitFor(() => expect(warn).toHaveBeenCalledTimes(2));
    expect(readPageA).toHaveBeenCalledTimes(2);
    // Still suppressed on ordinary revalidate after forced retry also returned 404.
    groupA.revalidate();
    groupA.update('coordinator-1');
    await Promise.resolve();
    expect(readPageA).toHaveBeenCalledTimes(2);

    groupA.revalidate({ force: true });
    await vi.waitFor(() => expect(rowsA.map(row => row.id)).toEqual(['worker-recovered']));
    expect(readPageA).toHaveBeenCalledTimes(3);
    // A forced revalidation refreshes the loaded inventory, so a Worker
    // dispatched after the last read joins the group immediately.
    groupA.revalidate({ force: true });
    await vi.waitFor(() => expect(rowsA.map(row => row.id))
      .toEqual(['worker-recovered', 'worker-after-force']));
    expect(readPageA).toHaveBeenCalledTimes(4);
    groupA.destroy();

    // Transient backoff suppression cleared immediately by force: true.
    const hostB = document.createElement('div');
    document.body.replaceChildren(hostB);
    const rowsB: CoordinatorConversationRow[] = [];
    const readPageB = vi.fn()
      .mockRejectedValueOnce(new Error('transient 1'))
      .mockRejectedValueOnce(new Error('transient 2'))
      .mockResolvedValueOnce({
        conversations: [{ conversationId: 'worker-after-force', title: 'Recovered', turnCount: 1,
          coordinatorId: 'coordinator-2', folderId: null, createdAt: 1, updatedAt: 2 }],
        nextCursor: null, coverage: 'complete' as const,
      });
    const groupB = createCoordinatorConversationGroup({
      host: hostB, rows: () => rowsB, readPage: readPageB,
      adoptPage: page => {
        for (const item of page.conversations) rowsB.push({
          id: item.conversationId, title: item.title, _coordinatorSource: item.coordinatorId,
        });
      },
      open: vi.fn(), renderRow: () => '', activeConversationId: () => '',
      readExpanded: () => null, writeExpanded: vi.fn(),
    });
    groupB.update('coordinator-2');
    await vi.waitFor(() => expect(warn).toHaveBeenCalledTimes(3));
    // First failure already enters 2s backoff: ordinary revalidate does not retry.
    groupB.revalidate();
    expect(readPageB).toHaveBeenCalledTimes(1);
    now += 2_000;
    groupB.revalidate();
    await vi.waitFor(() => expect(warn).toHaveBeenCalledTimes(4));
    expect(readPageB).toHaveBeenCalledTimes(2);
    // Inside backoff window: ordinary revalidate does not retry.
    groupB.revalidate();
    expect(readPageB).toHaveBeenCalledTimes(2);
    // Forced revalidate bypasses backoff immediately.
    groupB.revalidate({ force: true });
    await vi.waitFor(() => expect(rowsB.map(row => row.id)).toEqual(['worker-after-force']));
    expect(readPageB).toHaveBeenCalledTimes(3);
    groupB.destroy();
  } finally {
    nowSpy.mockRestore();
    warn.mockRestore();
  }
});

it('survives private-mode localStorage throws and non-Element event targets without crashing', async () => {
  const getSpy = vi.spyOn(Storage.prototype, 'getItem').mockImplementation(() => {
    throw new DOMException('Blocked', 'SecurityError');
  });
  const setSpy = vi.spyOn(Storage.prototype, 'setItem').mockImplementation(() => {
    throw new DOMException('Quota exceeded', 'QuotaExceededError');
  });
  try {
    const f = sidebar({ pinned: 'current' });
    expect(() => f.refresh()).not.toThrow();
    const toggle = document.querySelector<HTMLButtonElement>('.coordinator-conversations-toggle')!;
    expect(() => toggle.click()).not.toThrow();
    await vi.waitFor(() => expect(document.querySelectorAll('.conv-item').length).toBeGreaterThan(0));

    // Dispatch click/keydown directly on Text nodes (non-Element targets)
    const workerItem = document.querySelector<HTMLElement>('.coordinator-conversations-body .conv-item')!;
    const workerText = document.createTextNode('label');
    workerItem.append(workerText);
    expect(() => workerText.dispatchEvent(new MouseEvent('click', { bubbles: true }))).not.toThrow();

    const historyRow = document.querySelector<HTMLElement>('.coordinator-history-entry')!;
    const historyText = document.createTextNode('history');
    historyRow.append(historyText);
    expect(() => historyText.dispatchEvent(new MouseEvent('click', { bubbles: true }))).not.toThrow();
    expect(() => historyText.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }))).not.toThrow();
    f.groups.destroy();
  } finally {
    getSpy.mockRestore();
    setSpy.mockRestore();
  }
});

it('re-observes via unobserve+observe on true->true paging and skips if sentinel disconnects before RAF', async () => {
  const host = document.createElement('div');
  document.body.replaceChildren(host);
  const rows: CoordinatorConversationRow[] = Array.from({ length: 6 }, (_, index) => ({
    id: `worker-${index}`, title: `Work ${index}`, _coordinatorSource: 'coordinator-1', updatedAt: 100 - index,
  }));
  const rafQueue: FrameRequestCallback[] = [];
  const rafSpy = vi.spyOn(window, 'requestAnimationFrame').mockImplementation(cb => {
    rafQueue.push(cb);
    return rafQueue.length;
  });
  class TrackingObserver {
    static last: TrackingObserver | null = null;
    readonly observed: Element[] = [];
    readonly unobserved: Element[] = [];
    readonly callback: (entries: Pick<IntersectionObserverEntry, 'isIntersecting'>[]) => void;
    constructor(callback: TrackingObserver['callback']) {
      this.callback = callback;
      TrackingObserver.last = this;
    }
    observe(node: Element) { this.observed.push(node); }
    unobserve(node: Element) { this.unobserved.push(node); }
    disconnect() {}
  }
  const view = window as unknown as { IntersectionObserver?: unknown };
  view.IntersectionObserver = TrackingObserver;
  try {
    const group = createCoordinatorConversationGroup({
      host, rows: () => rows,
      readPage: async () => ({ conversations: [], nextCursor: null, coverage: 'complete' as const }),
      open: vi.fn(),
      renderRow: row => `<div class="conv-item" data-conv-id="${row.id}">${row.id}</div>`,
      activeConversationId: () => '',
      readExpanded: () => true, writeExpanded: vi.fn(), pageSize: 2,
    });
    group.update('coordinator-1');
    await vi.waitFor(() => expect(host.querySelectorAll('.conv-item')).toHaveLength(2));

    // First intersection advances 2 -> 4; sentinel remains connected, RAF should unobserve + observe it.
    TrackingObserver.last!.callback([{ isIntersecting: true }]);
    expect(host.querySelectorAll('.conv-item')).toHaveLength(4);
    expect(rafQueue).toHaveLength(1);
    const sentinelBefore = host.querySelector('.conv-window-sentinel')!;
    rafQueue.shift()!(0);
    expect(TrackingObserver.last!.unobserved).toContain(sentinelBefore);
    expect(TrackingObserver.last!.observed.at(-1)).toBe(sentinelBefore);

    // Queue another RAF, then destroy before it fires -> must not throw or call observe(null).
    const obsCountBefore = TrackingObserver.last!.observed.length;
    rows.push({ id: 'worker-6', title: 'Work 6', _coordinatorSource: 'coordinator-1', updatedAt: 1 });
    TrackingObserver.last!.callback([{ isIntersecting: true }]);
    expect(rafQueue).toHaveLength(1);
    group.destroy();
    expect(() => rafQueue.shift()!(0)).not.toThrow();
    expect(TrackingObserver.last!.observed).toHaveLength(obsCountBefore);
  } finally {
    delete view.IntersectionObserver;
    rafSpy.mockRestore();
  }
});

it('clears transient backoff on online and force revalidates mounted groups after reconnect', async () => {
  let now = 5_000_000;
  const nowSpy = vi.spyOn(Date, 'now').mockImplementation(() => now);
  const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined);
  try {
    const host = document.createElement('div');
    document.body.replaceChildren(host);
    const rows: CoordinatorConversationRow[] = [];
    const readPage = vi.fn()
      .mockRejectedValueOnce(new Error('offline 1'))
      .mockRejectedValueOnce(new Error('offline 2'))
      .mockResolvedValue({
        conversations: [{ conversationId: 'worker-recovered', title: 'Recovered', turnCount: 1,
          coordinatorId: 'coordinator-1', folderId: null, createdAt: 1, updatedAt: 2 }],
        nextCursor: null, coverage: 'complete' as const,
      });
    const group = createCoordinatorConversationGroup({
      host, rows: () => rows, readPage,
      adoptPage: page => {
        for (const item of page.conversations) {
          if (!rows.some(row => row.id === item.conversationId)) rows.push({
            id: item.conversationId, title: item.title, _coordinatorSource: item.coordinatorId,
          });
        }
      },
      open: vi.fn(), renderRow: () => '', activeConversationId: () => '',
      readExpanded: () => null, writeExpanded: vi.fn(),
    });
    group.update('coordinator-1');
    await vi.waitFor(() => expect(warn).toHaveBeenCalledTimes(1));
    // First failure enters 2s backoff; advance past it to hit second failure (4s backoff).
    group.revalidate();
    expect(readPage).toHaveBeenCalledTimes(1);
    now += 2_000;
    group.revalidate();
    await vi.waitFor(() => expect(warn).toHaveBeenCalledTimes(2));
    group.revalidate();
    await Promise.resolve();
    expect(readPage).toHaveBeenCalledTimes(2);
    // Going online clears the backoff and retries immediately.
    window.dispatchEvent(new Event('online'));
    await vi.waitFor(() => expect(rows.map(row => row.id)).toEqual(['worker-recovered']));
    expect(readPage).toHaveBeenCalledTimes(3);
    group.destroy();
    window.dispatchEvent(new Event('online'));
    await Promise.resolve();
    expect(readPage).toHaveBeenCalledTimes(3);

    // Mounted groups forward force revalidation, e.g. from push reconnect.
    const groupedHost = document.createElement('div');
    document.body.replaceChildren(groupedHost);
    const groupsRead = vi.fn()
      .mockRejectedValueOnce(Object.assign(new Error('not found'), { status: 404 }))
      .mockResolvedValue({ conversations: [], nextCursor: null, coverage: 'complete' as const });
    const groups = createCoordinatorConversationGroups({
      pinned: () => [{ id: 'coordinator-2', path: '/project', host: groupedHost }], historySettled: () => true, projectPath: () => '',
      listHost: document.createElement('div'), rows: () => [], readPage: groupsRead,
      open: vi.fn(), renderRow: () => '', activeConversationId: () => '',
    });
    groups.refresh();
    await vi.waitFor(() => expect(warn).toHaveBeenCalledTimes(3));
    groups.revalidate();
    await Promise.resolve();
    expect(groupsRead).toHaveBeenCalledTimes(1);
    groups.revalidate({ force: true });
    await vi.waitFor(() => expect(groupsRead).toHaveBeenCalledTimes(2));
    groups.destroy();
  } finally {
    nowSpy.mockRestore();
    warn.mockRestore();
  }
});

it('stops paging when the server repeats a cursor and reports coverage', async () => {
  const host = document.createElement('div');
  document.body.replaceChildren(host);
  const rows: CoordinatorConversationRow[] = [];
  const readPage = vi.fn(async (): Promise<CoordinatorConversationPage> => ({
    conversations: [{ conversationId: 'worker-stuck', title: 'Stuck', turnCount: 1,
      coordinatorId: 'coordinator-1', folderId: null, createdAt: 1, updatedAt: 2 }],
    nextCursor: 'same-cursor', coverage: 'page' as const,
  }));
  const group = createCoordinatorConversationGroup({
    host, rows: () => rows, readPage,
    adoptPage: page => {
      for (const item of page.conversations) {
        if (!rows.some(row => row.id === item.conversationId)) rows.push({
          id: item.conversationId, title: item.title, _coordinatorSource: item.coordinatorId,
        });
      }
    },
    open: vi.fn(), renderRow: () => '', activeConversationId: () => '',
    readExpanded: () => null, writeExpanded: vi.fn(),
  });
  group.update('coordinator-1');
  await vi.waitFor(() => expect(rows.map(row => row.id)).toEqual(['worker-stuck']));
  await new Promise(resolve => setTimeout(resolve, 10));
  expect(readPage.mock.calls.length).toBeLessThanOrEqual(2);
  expect(host.querySelector<HTMLElement>('.coordinator-conversations')?.dataset.coverage).toBe('page');
  group.destroy();
});

it('defers multi-page draining until expanded, then continues paging past an empty project page while the cursor advances', async () => {
  const host = document.createElement('div');
  document.body.replaceChildren(host);
  const rows: CoordinatorConversationRow[] = [];
  const readPage = vi.fn(async (cursor?: string): Promise<CoordinatorConversationPage> => {
    if (cursor === undefined) {
      return { conversations: [{ conversationId: 'worker-page-1', title: 'Page 1', turnCount: 1,
        coordinatorId: 'coordinator-1', folderId: null }], nextCursor: 'cursor-2', coverage: 'page' };
    }
    if (cursor === 'cursor-2') {
      // The endpoint filters by project inside each owner page, so a page
      // holding only other conversations legitimately has no members.
      return { conversations: [], nextCursor: 'cursor-3', coverage: 'page' };
    }
    return { conversations: [{ conversationId: 'worker-page-3', title: 'Page 3', turnCount: 1,
      coordinatorId: 'coordinator-1', folderId: null }], nextCursor: null, coverage: 'complete' };
  });
  const group = createCoordinatorConversationGroup({
    host, rows: () => rows, readPage,
    adoptPage: page => {
      for (const item of page.conversations) {
        if (!rows.some(row => row.id === item.conversationId)) rows.push({
          id: item.conversationId, title: item.title, _coordinatorSource: item.coordinatorId,
        });
      }
    },
    open: vi.fn(), renderRow: () => '', activeConversationId: () => '',
    readExpanded: () => null, writeExpanded: vi.fn(),
  });
  group.update('coordinator-1');
  await vi.waitFor(() => expect(rows.map(row => row.id)).toEqual(['worker-page-1']));
  // While collapsed, stop after page 1 instead of storming all remaining cursor pages.
  expect(readPage).toHaveBeenCalledTimes(1);
  expect(host.querySelector<HTMLElement>('.coordinator-conversations')?.dataset.coverage).toBe('page');
  // Expanding resumes from cursor-2 and drains through the empty middle page to complete.
  host.querySelector<HTMLButtonElement>('.coordinator-conversations-toggle')!.click();
  await vi.waitFor(() => expect(rows.map(row => row.id)).toEqual(['worker-page-1', 'worker-page-3']));
  expect(readPage).toHaveBeenCalledTimes(3);
  expect(host.querySelector<HTMLElement>('.coordinator-conversations')?.dataset.coverage).toBe('complete');
  group.destroy();
});

it('pins failed workers below running workers and above newer idle rows, with a header tally and 1-line error summary', async () => {
  const host = document.createElement('div');
  document.body.replaceChildren(host);
  const rows: CoordinatorConversationRow[] = [
    { id: 'worker-idle-newest', title: 'Idle newest', _coordinatorSource: 'coordinator-1', updatedAt: 400 },
    {
      id: 'worker-failed-old',
      title: 'Failed worker',
      _coordinatorSource: 'coordinator-1',
      updatedAt: 100,
      errorSummary: 'Quota exceeded on primary model\nsecond detail line',
    },
    { id: 'worker-running-oldest', title: 'Running oldest', _coordinatorSource: 'coordinator-1', updatedAt: 50 },
  ];
  const group = createCoordinatorConversationGroup({
    host,
    rows: () => rows,
    readPage: async () => ({ conversations: [], nextCursor: null, coverage: 'complete' as const }),
    open: vi.fn(),
    renderRow: (row) => `<div class="conv-item" data-conv-id="${row.id}"><div class="conv-date"><span class="conv-date-text">t</span></div></div>`,
    activeConversationId: () => '',
    isRunning: (row) => row.id === 'worker-running-oldest',
    status: (row) => (row.id === 'worker-running-oldest' ? 'running' : row.id === 'worker-failed-old' ? 'failed' : 'done'),
    readExpanded: () => true,
    writeExpanded: vi.fn(),
  });
  group.update('coordinator-1');
  await vi.waitFor(() => expect(host.querySelectorAll('.conv-item')).toHaveLength(3));
  const ids = [...host.querySelectorAll<HTMLElement>('.conv-item')].map((el) => el.dataset.convId);
  expect(ids).toEqual(['worker-running-oldest', 'worker-failed-old', 'worker-idle-newest']);
  expect(host.querySelector('.coordinator-conversations-failed')?.textContent).toBe('projectCoordination.failed:1');
  const errorEl = host.querySelector<HTMLElement>('[data-conv-id="worker-failed-old"] .coordinator-conversations-error')!;
  expect(errorEl).not.toBeNull();
  expect(errorEl.textContent).toBe('Quota exceeded on primary model');
  expect(errorEl.title).toContain('second detail line');
  expect(host.querySelector('[data-conv-id="worker-idle-newest"] .coordinator-conversations-error')).toBeNull();
  group.destroy();
});

it('memoizes Intl.RelativeTimeFormat per locale and evaluates non-running status once per paint', async () => {
  const host = document.createElement('div');
  document.body.replaceChildren(host);
  const now = Date.now();
  const rows: CoordinatorConversationRow[] = [
    { id: 'worker-1', title: 'W1', _coordinatorSource: 'coordinator-1', updatedAt: now - 60_000 },
    { id: 'worker-2', title: 'W2', _coordinatorSource: 'coordinator-1', updatedAt: now - 120_000 },
    { id: 'worker-3', title: 'W3', _coordinatorSource: 'coordinator-1', updatedAt: now - 180_000 },
  ];
  const statusSpy = vi.fn((row: CoordinatorConversationRow) => (row.id === 'worker-2' ? 'failed' as const : 'done' as const));
  let rtfConstructs = 0;
  const OriginalRtf = Intl.RelativeTimeFormat;
  class CountingRtf extends OriginalRtf {
    constructor(locales?: Intl.LocalesArgument, options?: Intl.RelativeTimeFormatOptions) {
      super(locales, options);
      rtfConstructs += 1;
    }
  }
  const origLang = document.documentElement.lang;
  document.documentElement.lang = 'en-US';
  vi.stubGlobal('Intl', { ...Intl, RelativeTimeFormat: CountingRtf });
  try {
    const group = createCoordinatorConversationGroup({
      host,
      rows: () => rows,
      readPage: async () => ({ conversations: [], nextCursor: null, coverage: 'complete' as const }),
      open: vi.fn(),
      renderRow: (row) => `<div class="conv-item" data-conv-id="${row.id}"><div class="conv-date"><span class="conv-date-text">t</span></div></div>`,
      activeConversationId: () => '',
      isRunning: () => false,
      status: statusSpy,
      readExpanded: () => true,
      writeExpanded: vi.fn(),
    });
    group.update('coordinator-1');
    await vi.waitFor(() => expect(host.querySelectorAll('.conv-item')).toHaveLength(3));
    statusSpy.mockClear();
    rtfConstructs = 0;
    // Two repeated refreshes on the same locale must construct 0 new formatters
    // and call `ports.status` exactly once per row per paint (3 * 2 = 6, not 12).
    group.refresh();
    group.refresh();
    expect(rtfConstructs).toBe(0);
    expect(statusSpy).toHaveBeenCalledTimes(6);
    // Changing document language invalidates the cached formatter exactly once.
    document.documentElement.lang = 'zh-CN';
    group.refresh();
    expect(rtfConstructs).toBe(1);
    group.destroy();
  } finally {
    vi.unstubAllGlobals();
    document.documentElement.lang = origLang;
  }
});
