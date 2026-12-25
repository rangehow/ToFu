// @vitest-environment jsdom
/** Unit specs for the shared delegated `.conv-actions` bar and deferred
 *  hidden-sidebar rendering in `runtime/sections/ui/conversation_list.js`. */
import { afterEach, describe, expect, it, vi } from 'vitest';
import { installSidebarInteractions, type SidebarInteractionPorts } from '../application-shell/interactions/sidebar';
import { createLifecycleScope } from '../lifecycle';

const { readFileSync } = await vi.importActual<{
  readFileSync(path: string, encoding: string): string;
}>('node:fs');
const { resolve } = await vi.importActual<{
  resolve(...paths: string[]): string;
}>('node:path');
const { cwd } = await vi.importActual<{ cwd(): string }>('node:process');

const source = readFileSync(resolve(cwd(), 'frontend/src/runtime/sections/ui/conversation_list.js'), 'utf8');

interface TestConv {
  id: string;
  title: string;
  createdAt: number;
  updatedAt: number;
  folderId?: string | null;
  _fromCache?: boolean;
  _serverTurnCount?: number;
  _coordinatorSource?: string;
}

function createHarness(
  initialConvs: TestConv[],
  options: {
    debugMode?: boolean;
    folders?: Array<{ id: string; name: string }>;
    serverTotalCount?: number | null;
    listPage?: (before: number, beforeId: string, limit: number, opts?: { excludeWorkers?: boolean }) => Promise<unknown>;
  } = {},
) {
  document.body.innerHTML = [
    '<aside id="sidebar" class="sidebar">',
    '  <div id="sidebarSearchStats"></div>',
    '  <div id="sidebarBody">',
    '    <nav id="folderTabs"></nav>',
    '    <div class="coordinator-conversations-body"></div>',
    '    <div id="convList"></div>',
    '  </div>',
    '</aside>',
  ].join('');
  delete document.body.dataset.workspace;
  document.documentElement.removeAttribute('data-landing');
  document.documentElement.lang = 'en';
  window.location.hash = '#/chat';

  const cleanups: Array<() => void> = [];
  const runtimeScope: Record<string, unknown> = {
    presenceRefresh: vi.fn(),
    routerConversationIds: () => [],
    coordinatorConversationGroups: { refresh: vi.fn(), hasHistoryRow: () => false },
    ConversationTurnRead: { state: () => null, ordered: () => [] },
    sidebarBackgroundActivityFor: () => null,
  };
  const _featureFlags = { debug_mode: Boolean(options.debugMode) };
  const conversations = initialConvs.slice();
  const labels: Record<string, string> = {
    'sidebar.dateToday': 'Today',
    'sidebar.dateYesterday': 'Yesterday',
    'sidebar.datePrev7': 'Previous 7 days',
    'sidebar.datePrev30': 'Previous 30 days',
    'sidebar.dateOlder': 'Older',
    'sidebar.renameConv': 'Rename',
    'sidebar.refConv': 'Reference',
    'sidebar.moveToFolder': 'Move to folder',
    'sidebar.exportTranscript': 'Export',
    'sidebar.duplicate': 'Duplicate',
    'sidebar.deleteConv': 'Delete',
    'sidebar.copyConvId': 'Copy ID',
    'chat.newConversation': 'New Chat',
  };
  const t = (key: string) => labels[key] ?? key;
  const escapeHtml = (s: unknown) => String(s ?? '')
    .replaceAll('&', '&amp;')
    .replaceAll('<', '&lt;')
    .replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;');
  const conversationTimestampLabels = () => ({ date: 'Today', time: '12:00' });
  const _conversationDisplayTitle = (title: string, fallback: string) => title || fallback;
  const createCoalescedRender = (_sched: unknown, fn: () => void) => ({ request: fn, settle: () => {} });
  const createAnimationFrameScheduler = () => ({});
  const createSidebarSearchController = () => ({
    clear: vi.fn(),
    setQuery: vi.fn(),
    snapshot: () => ({ items: [] }),
    destroy: vi.fn(),
  });
  const presentConversationActivity = () => ({
    streaming: false, awaitingHuman: false, waiting: false, errored: false,
    incomplete: false, unconfirmed: false, rateLimited: false, liveActivity: null,
  });
  const entityRecordValues = (r: Record<string, unknown>) => Object.values(r);
  const isPublishedEntityRecord = () => false;
  const retainedCompositionLifecycle = { add: (fn: () => void) => { cleanups.push(fn); } };
  const CSSMock = { escape: (v: string) => v.replace(/["\\]/g, '\\$&') };

  let serverTotalCount = options.serverTotalCount ?? null;
  const folders = options.folders ?? [];
  const listPageMock = options.listPage ?? vi.fn(async () => ({ items: [], page: { hasMore: false } }));
  const mergeConversationCatalogRows = (rows: TestConv[]) => {
    const known = new Set(conversations.map((c) => c.id));
    let added = 0;
    for (const row of rows) {
      if (!row?.id || known.has(row.id)) continue;
      conversations.push({ ...row, _fromCache: false });
      known.add(row.id);
      added += 1;
    }
    return added;
  };
  const factory = new Function(
    'window', 'document', 'location', 'CSS', 'runtimeScope', 'conversations', 'activeConvId',
    'sidebarSearchQuery', '_featureFlags', 't', 'escapeHtml', 'conversationTimestampLabels',
    '_conversationDisplayTitle', 'createCoalescedRender', 'createAnimationFrameScheduler',
    'createSidebarSearchController', 'presentConversationActivity', 'entityRecordValues',
    'isPublishedEntityRecord', 'retainedCompositionLifecycle',
    'getFolders', 'getActiveFolderId', 'areFoldersLoaded', 'folderDefaultProjectPaths',
    'mountFolderConfigControls', 'Api', 'MutationObserver',
    'getServerTotalCount', 'mergeConversationCatalogRows',
    `${source}\nreturn { renderConversationList, loadMoreGlobalConvs, _buildConvItemHTML, _isConvListHidden, getDirty: () => _convListRenderDirty };`,
  );

  const api = factory(
    window, document, window.location, CSSMock, runtimeScope, conversations, null,
    '', _featureFlags, t, escapeHtml, conversationTimestampLabels,
    _conversationDisplayTitle, createCoalescedRender, createAnimationFrameScheduler,
    createSidebarSearchController, presentConversationActivity, entityRecordValues,
    isPublishedEntityRecord, retainedCompositionLifecycle,
    () => folders, () => null, () => true, () => [], () => {}, { conversations: { listPage: listPageMock } },
    MutationObserver,
    () => serverTotalCount, mergeConversationCatalogRows,
  ) as {
    renderConversationList(): void;
    loadMoreGlobalConvs(): Promise<void>;
    _buildConvItemHTML(c: TestConv, titleHtml: string, snippetHtml: string): string;
    _isConvListHidden(): boolean;
    getDirty(): boolean;
  };

  return {
    api,
    conversations,
    runtimeScope,
    _featureFlags,
    listPageMock,
    setServerTotalCount: (n: number | null) => { serverTotalCount = n; },
    destroy: () => { for (const fn of cleanups) fn(); },
  };
}

describe('conversation_list shared delegated .conv-actions bar & deferred render', () => {
  const disposers: Array<() => void> = [];
  afterEach(() => {
    while (disposers.length) disposers.pop()!();
    document.body.innerHTML = '';
    delete document.body.dataset.workspace;
    document.documentElement.removeAttribute('data-landing');
  });

  it('emits zero inline .conv-actions per row and moves one shared bar to the hovered/focused row', async () => {
    const now = Date.now();
    const convs: TestConv[] = Array.from({ length: 12 }, (_, i) => ({
      id: `conv-${i + 1}`,
      title: `Conversation ${i + 1}`,
      createdAt: now - i * 1000,
      updatedAt: now - i * 1000,
      _serverTurnCount: 2,
    }));
    const h = createHarness(convs);
    disposers.push(h.destroy);

    const calls: Array<[string, ...unknown[]]> = [];
    const ports: SidebarInteractionPorts = {
      activate: (id) => calls.push(['activate', id]),
      copy: async (id) => { calls.push(['copy', id]); },
      duplicate: (id) => calls.push(['duplicate', id]),
      exportTranscript: (id) => calls.push(['export', id]),
      delete: (id) => calls.push(['delete', id]),
      rename: (id) => calls.push(['rename', id]),
      reference: (id, title) => calls.push(['reference', id, title]),
      assignFolder: (id) => calls.push(['assignFolder', id]),
      reportFailure: (err) => { throw err; },
    };
    const scope = createLifecycleScope(window);
    disposers.push(() => scope.destroy());
    const sidebarBody = document.getElementById('sidebarBody')!;
    installSidebarInteractions(scope, window, sidebarBody, ports);

    h.api.renderConversationList();
    const list = document.getElementById('convList')!;
    expect(list.querySelectorAll('.conv-item')).toHaveLength(12);
    // No inline .conv-actions bars or inline action SVGs exist before hover/focus.
    expect(document.querySelectorAll('.conv-actions')).toHaveLength(0);
    expect(list.querySelectorAll('.conv-item .conv-action-btn')).toHaveLength(0);

    const row3 = list.querySelector<HTMLElement>('.conv-item[data-conv-id="conv-3"]')!;
    const row9 = list.querySelector<HTMLElement>('.conv-item[data-conv-id="conv-9"]')!;

    // Hover row 3 -> single shared bar attaches inside row 3.
    row3.dispatchEvent(new MouseEvent('mouseover', { bubbles: true }));
    expect(document.querySelectorAll('.conv-actions')).toHaveLength(1);
    const bar = document.querySelector<HTMLElement>('.conv-actions')!;
    expect(bar.parentElement).toBe(row3);
    expect(bar.querySelectorAll('button')).toHaveLength(6); // no copy-id without debug_mode
    expect(bar.querySelector('.conv-copy-id')).toBeNull();

    bar.querySelector<HTMLButtonElement>('.conv-rename')!.click();
    bar.querySelector<HTMLButtonElement>('.conv-ref')!.click();
    expect(calls).toEqual([
      ['rename', 'conv-3'],
      ['reference', 'conv-3', 'Conversation 3'],
    ]);

    // Keyboard focus moves the EXACT SAME bar node to row 9 and updates convId/title.
    row9.dispatchEvent(new FocusEvent('focusin', { bubbles: true }));
    expect(document.querySelectorAll('.conv-actions')).toHaveLength(1);
    expect(document.querySelector('.conv-actions')).toBe(bar);
    expect(bar.parentElement).toBe(row9);
    bar.querySelector<HTMLButtonElement>('.conv-delete')!.click();
    bar.querySelector<HTMLButtonElement>('.conv-folder-assign')!.click();
    bar.querySelector<HTMLButtonElement>('.conv-dup')!.click();
    bar.querySelector<HTMLButtonElement>('.conv-export')!.click();
    expect(calls.slice(2)).toEqual([
      ['delete', 'conv-9'],
      ['assignFolder', 'conv-9'],
      ['duplicate', 'conv-9'],
      ['export', 'conv-9'],
    ]);

    // Enabling debug_mode exposes .conv-copy-id, and coordinator rows only expose .conv-copy-id.
    h._featureFlags.debug_mode = true;
    row3.dispatchEvent(new MouseEvent('mouseover', { bubbles: true }));
    expect(bar.querySelectorAll('button')).toHaveLength(7);
    expect(bar.querySelector('.conv-copy-id')).not.toBeNull();

    const coordHost = document.querySelector('.coordinator-conversations-body')!;
    coordHost.innerHTML = h.api._buildConvItemHTML(
      { id: 'worker-1', title: 'Worker 1', createdAt: now, updatedAt: now, _serverTurnCount: 1, _coordinatorSource: 'lead-1' },
      'Worker 1', '',
    );
    const workerRow = coordHost.querySelector<HTMLElement>('.conv-item[data-conv-id="worker-1"]')!;
    workerRow.dispatchEvent(new MouseEvent('mouseover', { bubbles: true }));
    expect(bar.parentElement).toBe(workerRow);
    expect(bar.querySelectorAll('button')).toHaveLength(1);
    bar.querySelector<HTMLButtonElement>('.conv-copy-id')!.click();
    await Promise.resolve();
    expect(calls[calls.length - 1]).toEqual(['copy', 'worker-1']);

    // Leaving sidebarBody detaches the shared bar.
    sidebarBody.dispatchEvent(new MouseEvent('mouseleave', { bubbles: false }));
    expect(document.querySelectorAll('.conv-actions')).toHaveLength(0);
  });

  it('defers #convList DOM painting while hidden on #/world and flushes when workspace becomes visible', async () => {
    const now = Date.now();
    const h = createHarness([
      { id: 'c1', title: 'First', createdAt: now, updatedAt: now, _serverTurnCount: 1 },
      { id: 'c2', title: 'Second', createdAt: now - 1000, updatedAt: now - 1000, _serverTurnCount: 1 },
    ]);
    disposers.push(h.destroy);

    document.body.dataset.workspace = 'world';
    h.api.renderConversationList();
    const list = document.getElementById('convList')!;
    expect(h.api.getDirty()).toBe(true);
    expect(list.children).toHaveLength(0);

    // Switching back to chat triggers the MutationObserver flush before paint.
    document.body.dataset.workspace = 'chat';
    await Promise.resolve();
    await Promise.resolve();
    expect(h.api.getDirty()).toBe(false);
    expect(list.querySelectorAll('.conv-item')).toHaveLength(2);
    expect(document.querySelectorAll('.conv-actions')).toHaveLength(0);
  });

  it('keeps the load-more affordance when uncategorized view is empty and paginates with excludeWorkers=true', async () => {
    const now = Date.now();
    const listPage = vi.fn(async () => ({
      items: [
        { id: 'c-older', title: 'Older Uncategorized', createdAt: now - 5000, updatedAt: now - 5000, _serverTurnCount: 1 },
      ],
      page: { hasMore: false },
    }));
    const h = createHarness(
      [
        { id: 'c-folder', title: 'In Folder', folderId: 'f1', createdAt: now - 1000, updatedAt: now - 1000, _serverTurnCount: 1 },
        { id: 'worker-noise-1', title: 'Delegated Worker', createdAt: now - 500, updatedAt: now - 500, _serverTurnCount: 1, _coordinatorSource: 'lead-1' },
        { id: 'c-stale-cache', title: 'Old Cached', folderId: 'f1', createdAt: now - 9000, updatedAt: now - 9000, _serverTurnCount: 1, _fromCache: true },
      ],
      {
        folders: [{ id: 'f1', name: 'Project' }],
        serverTotalCount: 2,
        listPage,
      },
    );
    disposers.push(h.destroy);

    const reset = h.runtimeScope.resetGlobalConvPageCursor as (rows: TestConv[], total: number) => void;
    reset([{ id: 'c-folder', title: 'In Folder', folderId: 'f1', createdAt: now - 1000, updatedAt: now - 1000 }], 2);

    h.api.renderConversationList();
    const list = document.getElementById('convList')!;
    // Must not falsely show "all categorized" empty state while server has unloaded non-worker rows.
    expect(list.querySelector('.folder-view-empty')).toBeNull();
    const loadMoreBtn = list.querySelector<HTMLButtonElement>('.conv-load-more');
    expect(loadMoreBtn).not.toBeNull();

    await h.api.loadMoreGlobalConvs();
    // Must use the server page boundary (not the stale cached row or worker row) and pass excludeWorkers.
    expect(listPage).toHaveBeenCalledWith(now - 1000, 'c-folder', 200, { excludeWorkers: true });
    expect(list.querySelector('.conv-item[data-conv-id="c-older"]')).not.toBeNull();
    expect(list.querySelector('.conv-load-more')).toBeNull();
  });
});
