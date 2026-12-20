// @vitest-environment jsdom
import { expect, it, vi } from 'vitest';
import source from '../runtime/sections/presence.js?raw';
import pushSource from '../runtime/sections/push.js?raw';
import sendSource from '../runtime/sections/main/main_send_pipeline.js?raw';
import { createProjectCoordinationSurface } from './project-coordination-surface';
import { createSameTaskReadJoin } from './project-coordination-read-join';
import { createCoordinatorConversationGroups } from './coordinator-conversation-group';
import { backgroundAgentContextHost } from '../agent-sidebar-dock';
import type { ProjectCoordinationPorts } from './project-coordination';

import { createProjectConversationNavigation } from './project-conversation-navigation';
import { LANDING_STORAGE_KEY, rememberLanding } from '../application-shell/landing';
vi.mock('../i18n', () => ({ t: (key: string) => key }));
// The composed runtime's prelude import every presence.js harness below resolves as a free identifier.
Object.assign(globalThis, { backgroundAgentContextHost });
const passiveReads = { coordinatorReports: async () => undefined, coordinatorBudget: async () => null, coordinatorProgress: async () => null,
  leadDeliverables: async (conversationId: string) => ({ conversationId, items: [], tasks: [], otherCount: 0, nextCursor: null }),
  workerConversations: async () => ({ conversations: [], nextCursor: null, coverage: 'complete' }) };
// presence.js also bridges the Global Router, its owner delegation and the Watchdog entries; these coordination specs stub them.
const routerStub = 'const createGlobalRouterEntry = () => ({ refresh() {}, destroy() {}, home() { return \'\'; }, conversationId() { return \'\'; } });\n'
  + 'const createRouterWatchdogEntry = () => ({ refresh() {}, destroy() {}, location() { return \'\'; }, conversationId() { return \'\'; } });\n';

it('mounts the leader above date groups using explicit binding without promoting a chat', async () => {
  document.body.innerHTML = '<div id="convList"><div class="conv-date-group">Today</div></div><div id="presenceStrip"></div>';
  const scope: Record<string, any> = {};
  const navigate = vi.fn(), bind = vi.fn(), details = vi.fn(async () => {});
  const binding = vi.fn(async () => ({ conversationId: 'leader', availability: 'available', revision: 2 }));
  const interval = vi.spyOn(globalThis, 'setInterval').mockImplementation(() => { throw new Error('no polling'); });
  try {
    new Function('runtimeScope', 'pushSubscribe', 'pushUnsubscribe', 'createProjectCoordinationSurface', 'createSameTaskReadJoin',
      'openProjectCoordinationWorkspace', 'getActiveConv', 'Api', 'getFolders', 'getActiveFolderId', 'loadConversation', '_projectConversationNavigation', 'createCoordinatorConversationGroups', 'const conversations = [];\n' + routerStub + 'const mergeConversationCatalogRows = () => 0; const renderConversationList = () => {};\n' + source)(
      scope, vi.fn(), vi.fn(), createProjectCoordinationSurface, createSameTaskReadJoin, details,
      () => ({ id: 'ordinary', projectPath: '/elsewhere' }),
      { project: { ...passiveReads, coordination: binding, board: async () => ({ active: [], recentOutcomes: [] }),
        coordinationAssignments: async () => ({ assignments: [] }), bindCoordinator: bind } },
      () => [{ id: 'folder', projectPaths: ['/project'] }], () => 'folder', navigate, createProjectConversationNavigation(), createCoordinatorConversationGroups,
    );
    await vi.waitFor(() => expect(document.querySelector('[data-coordinator-id="leader"]')).not.toBeNull());
    const entry = document.getElementById('projectCoordinatorEntry')!;
    // The list follows the entry: a lead's reports and files live on its task board, not here.
    expect(entry.nextElementSibling?.id).toBe('convList');
    const row = entry.querySelector<HTMLElement>('.coordination-leader')!;
    expect([...row.querySelectorAll('button')].map(button => button.getAttribute('aria-label'))).toEqual(['sidebar.copyConvId']);
    row.click();
    expect(details).not.toHaveBeenCalled();
    expect(navigate).toHaveBeenCalledWith('leader');
    expect(bind).not.toHaveBeenCalled();

    expect(binding).toHaveBeenCalledWith('/project', expect.any(AbortSignal));
    expect(details).not.toHaveBeenCalled();
    expect(binding).toHaveBeenCalledWith('/elsewhere', expect.any(AbortSignal));
    const reads = binding.mock.calls.length;
    scope.presenceRefresh();
    expect(binding).toHaveBeenCalledTimes(reads);
    window.dispatchEvent(new Event('pagehide'));
  } finally { interval.mockRestore(); }
});

it('wires explicit atomic creation to the selected folder, never newChat or bindCurrent', async () => {
  document.body.innerHTML = '<div id="convList"></div><div id="presenceStrip"></div>';
  const runtime: Record<string, any> = {}, navigate = vi.fn(), bind = vi.fn();
  const create = vi.fn(async () => ({ conversationId: 'new-coordinator', availability: 'available' }));
  new Function('runtimeScope', 'pushSubscribe', 'pushUnsubscribe', 'createProjectCoordinationSurface', 'createSameTaskReadJoin',
    'openProjectCoordinationWorkspace', 'getActiveConv', 'Api', 'getFolders', 'getActiveFolderId', 'loadConversation', '_projectConversationNavigation', 'createCoordinatorConversationGroups', 'const conversations = [];\n' + routerStub + 'const mergeConversationCatalogRows = () => 0; const renderConversationList = () => {};\n' + source)(
    runtime, vi.fn(), vi.fn(), createProjectCoordinationSurface, createSameTaskReadJoin, vi.fn(),
    () => ({ id: 'ordinary', projectPath: '/project' }),
    { project: { ...passiveReads, coordination: async () => ({ conversationId: '', availability: 'unbound', revision: 0 }),
      board: async () => ({ active: [], recentOutcomes: [] }), coordinationAssignments: async () => ({ assignments: [] }),
      bindCoordinator: bind, createCoordinator: create } },
    () => [{ id: 'folder', projectPaths: ['/project'] }], () => 'folder', navigate, createProjectConversationNavigation(), createCoordinatorConversationGroups,
  );
  await vi.waitFor(() => expect(document.querySelector('#projectCoordinatorEntry button')?.textContent).toBe('projectCoordination.create'));
  expect(create).not.toHaveBeenCalled();
  (document.querySelector('#projectCoordinatorEntry button') as HTMLButtonElement).click();
  await vi.waitFor(() => expect(navigate).toHaveBeenCalledWith('new-coordinator'));
  expect(create).toHaveBeenCalledWith('/project', 'folder', 0);
  expect(bind).not.toHaveBeenCalled();
  expect(document.getElementById('presenceStrip')?.textContent).toBe('');
  window.dispatchEvent(new Event('pagehide'));
});

it('opens the project workspace from Coordinator settings without an open project conversation', async () => {
  document.body.innerHTML = '<div id="convList"></div><div id="presenceStrip"></div>';
  const details = vi.fn(async (_scope: ProjectCoordinationPorts) => {});
  // The real turn store refuses a conversation without an id (core/conversation-sync.ts).
  const runtime = { ConversationTurnStore: { ensureRuntimeStore: (id?: string) => {
    if (!id) throw new Error('Conversation sync requires an id');
    return { getState: () => ({ turnsById: {} }) };
  } } };
  new Function('runtimeScope', 'pushSubscribe', 'pushUnsubscribe', 'createProjectCoordinationSurface', 'createSameTaskReadJoin',
    'openProjectCoordinationWorkspace', 'getActiveConv', 'Api', 'getFolders', 'getActiveFolderId', 'loadConversation', '_projectConversationNavigation', 'createCoordinatorConversationGroups', 'const conversations = [];\n' + routerStub + 'const mergeConversationCatalogRows = () => 0; const renderConversationList = () => {};\n' + source)(
    runtime, vi.fn(), vi.fn(), createProjectCoordinationSurface, createSameTaskReadJoin, details,
    () => null,
    { project: { ...passiveReads, coordination: async () => ({ conversationId: 'archived', availability: 'unavailable', revision: 3 }),
      board: async () => ({ active: [], recentOutcomes: [] }), coordinationAssignments: async () => ({ assignments: [] }) } },
    () => [{ id: 'folder', projectPaths: ['/project'] }], () => 'folder', vi.fn(), createProjectConversationNavigation(), createCoordinatorConversationGroups,
  );
  const settings = () => [...document.querySelectorAll<HTMLButtonElement>('#projectCoordinatorEntry button')]
    .find(button => button.textContent === 'projectCoordination.setup');
  await vi.waitFor(() => expect(settings()).toBeDefined());
  settings()!.click();
  expect(details).toHaveBeenCalledOnce();
  const [scope] = details.mock.calls[0];
  expect(scope.path).toBe('/project');
  expect(scope.currentConversationId).toBe('');
  // No conversation of this project is open, so there is no human Turn to cite as an authorization source.
  expect(scope.dispatch!.humanTurns()).toEqual([]);
  window.dispatchEvent(new Event('pagehide'));
});

it.each(['conversation', 'draft', 'away-and-back'])('does not steal navigation after pending creation: %s', async (destination) => {
  document.body.innerHTML = '<div id="convList"></div><div id="presenceStrip"></div>';
  const navigation = createProjectConversationNavigation();
  const navigate = vi.fn();
  let active = 'ordinary';
  let finish!: (value: unknown) => void;
  const create = vi.fn(() => new Promise(resolve => { finish = resolve; }));
  new Function('runtimeScope', 'pushSubscribe', 'pushUnsubscribe', 'createProjectCoordinationSurface', 'createSameTaskReadJoin',
    'openProjectCoordinationWorkspace', 'getActiveConv', 'Api', 'getFolders', 'getActiveFolderId',
    'loadConversation', '_projectConversationNavigation', 'createCoordinatorConversationGroups', 'const conversations = [];\n' + routerStub + 'const mergeConversationCatalogRows = () => 0; const renderConversationList = () => {};\n' + source)(
    {}, vi.fn(), vi.fn(), createProjectCoordinationSurface, createSameTaskReadJoin, vi.fn(),
    () => ({ id: active, projectPath: '/project' }),
    { project: { ...passiveReads, coordination: async () => ({ conversationId: '', availability: 'unbound', revision: 0 }),
      board: async () => ({ active: [], recentOutcomes: [] }), coordinationAssignments: async () => ({ assignments: [] }),
      createCoordinator: create } },
    () => [{ id: 'folder', projectPaths: ['/project'] }], () => 'folder', navigate, navigation, createCoordinatorConversationGroups,
  );
  await vi.waitFor(() => expect(document.querySelector('#projectCoordinatorEntry button')).not.toBeNull());
  (document.querySelector('#projectCoordinatorEntry button') as HTMLButtonElement).click();
  expect(create).toHaveBeenCalledOnce();
  navigation.invalidate();
  active = destination === 'draft' ? '' : 'other';
  if (destination === 'away-and-back') { navigation.invalidate(); active = 'ordinary'; }
  finish({ conversationId: 'new-coordinator', availability: 'available' });
  await vi.waitFor(() => expect((document.querySelector('#projectCoordinatorEntry button') as HTMLButtonElement).disabled).toBe(false));
  expect(navigate).not.toHaveBeenCalled();
  window.dispatchEvent(new Event('pagehide'));
});

it('revalidates the sidebar binding after push reconnect and removes recovery subscriptions on teardown', async () => {
  document.body.innerHTML = '<div id="convList"></div><div id="presenceStrip"></div>';
  const runtime: Record<string, any> = {}, reconnects = new Set<() => void>();
  const unsubscribe = vi.fn();
  const onReconnect = (callback: () => void) => {
    reconnects.add(callback);
    return () => { reconnects.delete(callback); unsubscribe(); };
  };
  const binding = vi.fn().mockRejectedValueOnce(new Error('temporarily offline'))
    .mockResolvedValue({ conversationId: 'leader', availability: 'available', revision: 2 });
  new Function('runtimeScope', 'pushSubscribe', 'pushUnsubscribe', 'pushOnReconnect', 'createProjectCoordinationSurface', 'createSameTaskReadJoin',
    'openProjectCoordinationWorkspace', 'getActiveConv', 'Api', 'getFolders', 'getActiveFolderId',
    'loadConversation', '_projectConversationNavigation', 'createCoordinatorConversationGroups', 'const conversations = [];\n' + routerStub + 'const mergeConversationCatalogRows = () => 0; const renderConversationList = () => {};\n' + source)(
    runtime, vi.fn(), vi.fn(), onReconnect, createProjectCoordinationSurface, createSameTaskReadJoin, vi.fn(), () => null,
    { project: { ...passiveReads, coordination: binding, board: async () => null,
      coordinationAssignments: async () => ({ assignments: [] }) } },
    () => [{ id: 'folder', projectPaths: ['/project'] }], () => 'folder', vi.fn(), createProjectConversationNavigation(), createCoordinatorConversationGroups,
  );
  try {
    await vi.waitFor(() => expect(document.querySelector('.coordination-read-error')).not.toBeNull());
    runtime.presenceRefresh();
    expect(binding).toHaveBeenCalledTimes(1);
    reconnects.forEach(callback => callback());
    await vi.waitFor(() => expect(document.querySelector('#projectCoordinatorEntry [role="button"]')).not.toBeNull());
    expect(binding).toHaveBeenCalledTimes(2);
    expect(document.querySelector('.coordination-read-error')).toBeNull();
  } finally { window.dispatchEvent(new Event('pagehide')); }
  expect(reconnects.size).toBe(0);
  expect(unsubscribe).toHaveBeenCalledTimes(1);
});

it('bridges the main coordinator card and health checks to their typed owners and router endpoints', async () => {
  const { createGlobalRouterEntry } = await import('./global-router');
  const { createRouterWatchdogEntry } = await import('./router-watchdog');
  document.body.innerHTML = '<aside id="sidebar"><div class="sidebar-header"></div><div class="sidebar-action-row"></div></aside>'
    + '<div id="convList"></div><div id="presenceStrip"></div><div class="conv-status-strip"><div id="projectBar"></div></div>';
  const runtime: Record<string, any> = {}, open = vi.fn();
  let active: { id: string; projectPath: string; folderId?: string } | null = null;
  let folder = '';
  const folders = [{ id: 'project-folder', projectPaths: ['/project'] }];
  const router = { projectPath: '/data/router/1', conversationId: 'coordinator-router', revision: 1,
    availability: 'available', capabilities: { assign: false, sendMessage: false, steerSubagent: true }, workerModel: '' };
  const globalRouter = vi.fn(async () => ({ ...router, conversationId: '', revision: 0, availability: 'unbound' }));
  const ensureGlobalRouter = vi.fn(async () => router);
  const watchdog = { projectPath: '/data/router/1/.tofu-watchdog', conversationId: 'coordinator-watchdog', revision: 1,
    availability: 'available', capabilities: router.capabilities,
    review: { enabled: false, schedule: '7,37 * * * *', taskId: null } };
  // Ensuring the main coordinator turns its health checks on, so the read after it finds the Watchdog.
  const routerWatchdog = vi.fn()
    .mockResolvedValueOnce({ ...watchdog, conversationId: '', revision: 0, availability: 'unbound' })
    .mockResolvedValue(watchdog);
  const ensureRouterWatchdog = vi.fn(async () => watchdog);
  new Function('runtimeScope', 'pushSubscribe', 'pushUnsubscribe', 'createProjectCoordinationSurface', 'createSameTaskReadJoin',
    'openProjectCoordinationWorkspace', 'getActiveConv', 'Api', 'getFolders', 'getActiveFolderId', 'loadConversation',
    '_projectConversationNavigation', 'createGlobalRouterEntry', 'createRouterWatchdogEntry', 'createCoordinatorConversationGroups', 'const conversations = [];\n' + 'const mergeConversationCatalogRows = () => 0; const renderConversationList = () => {};\n' + source)(
    runtime, vi.fn(), vi.fn(), createProjectCoordinationSurface, createSameTaskReadJoin, vi.fn(), () => active,
    { project: { ...passiveReads, coordination: async () => ({ conversationId: '', availability: 'unbound', revision: 0 }),
      board: async () => null, coordinationAssignments: async () => ({ assignments: [] }),
      globalRouter, ensureGlobalRouter, routerWatchdog, ensureRouterWatchdog } },
    () => folders, () => folder, open, createProjectConversationNavigation(), createGlobalRouterEntry, createRouterWatchdogEntry,
    createCoordinatorConversationGroups,
  );
  try {
    // No pinned rows above New Chat: the main coordinator takes the leader slot of the list.
    expect(document.querySelector('#sidebar .sidebar-header')!.nextElementSibling!.className).toBe('sidebar-action-row');
    const slot = document.getElementById('globalRouterEntry')!;
    // The main coordinator's card is followed by the project entry.
    expect(slot.nextElementSibling!.id).toBe('projectCoordinatorEntry');
    expect(slot.parentElement!.className).toBe('coordination-conversation-column');
    const card = slot.querySelector<HTMLElement>('.coordination-leader.global-router-card')!;
    expect(card.querySelector('.coordination-leader-label')!.textContent).toBe('globalRouter.entry');
    expect(slot.hidden).toBe(false);
    const strip = document.getElementById('presenceStrip')!;
    // The conversation column holds only the router headers above the strip: no office there.
    expect(strip.previousElementSibling!.querySelector('.router-watchdog-header')).not.toBeNull();
    const routerHeader = strip.previousElementSibling!.previousElementSibling!.querySelector('.global-router-header')!;
    expect(strip.parentElement!.querySelector(':scope > .lead-office-slot, :scope > .lead-office, :scope > .lead-deliverables-slot')).toBeNull();
    // Health checks are a fold in the main coordinator's header with nothing to switch, not a sidebar entry.
    const healthChecks = routerHeader.querySelector<HTMLDetailsElement>('details.router-watchdog')!;
    expect(healthChecks).not.toBeNull();
    expect(healthChecks.querySelectorAll('input')).toHaveLength(0);
    expect(routerHeader.querySelector('.router-portfolio')).toBeNull();
    expect(globalRouter).toHaveBeenCalledTimes(1);
    expect(routerWatchdog).toHaveBeenCalledTimes(1);
    // Unbound reads name no Coordinator chat for the composer to steer.
    expect(runtime.isCoordinatorConversation('coordinator-router')).toBe(false);
    expect(runtime.isCoordinatorConversation('coordinator-watchdog')).toBe(false);
    expect(runtime.routerConversationIds()).toEqual([]);
    card.click();
    await vi.waitFor(() => expect(open).toHaveBeenCalledWith('coordinator-router'));
    expect(ensureGlobalRouter).toHaveBeenCalledTimes(1);
    expect(runtime.isCoordinatorConversation('coordinator-router')).toBe(true);
    // Ensuring the main coordinator re-reads its health checks: on, with nothing for the owner to do.
    await vi.waitFor(() => expect(runtime.isCoordinatorConversation('coordinator-watchdog')).toBe(true));
    expect(routerWatchdog).toHaveBeenCalledTimes(2);
    expect(ensureRouterWatchdog).not.toHaveBeenCalled();
    expect(open).not.toHaveBeenCalledWith('coordinator-watchdog');
    healthChecks.querySelector<HTMLButtonElement>('button')!.click();
    expect(open).toHaveBeenCalledWith('coordinator-watchdog');
    expect(runtime.isCoordinatorConversation('')).toBe(false);
    // Both chats are reached from the card and its settings, never as list rows.
    expect(runtime.routerConversationIds()).toEqual(['coordinator-router', 'coordinator-watchdog']);
    // The studio's compute-stall dialog ensures the Watchdog through the same owner.
    await expect(runtime.ensureRouterWatchdogConversation()).resolves.toBe('coordinator-watchdog');

    // The router home is no project: its chat shows no project location ('1') to edit.
    const projectBar = document.getElementById('projectBar')!;
    active = { id: 'coordinator-router', projectPath: '/data/router/1' }; runtime.presenceRefresh();
    expect(projectBar.hidden).toBe(true);
    expect(card.getAttribute('aria-current')).toBe('page');
    active = { id: 'coordinator-watchdog', projectPath: '/data/router/1/.tofu-watchdog' }; runtime.presenceRefresh();
    expect(projectBar.hidden).toBe(true);
    // Uncategorized view (no folder selected) ALWAYS keeps the Global Router
    // card visible even when the open chat carries a working directory or
    // references a deleted folder, while the chat canvas still shows #projectBar.
    active = { id: 'ordinary', projectPath: '/project' }; runtime.presenceRefresh();
    expect(projectBar.hidden).toBe(false);
    expect(slot.hidden).toBe(false);
    expect(document.querySelector('#projectCoordinatorEntry .coordination-leader')).toBeNull();
    // A project folder shows its own coordinator in that slot instead.
    active = null; folder = 'project-folder'; runtime.presenceRefresh();
    expect(slot.hidden).toBe(true);
    folder = ''; runtime.presenceRefresh();
    expect(slot.hidden).toBe(false);
    // The uncategorized view keeps the card while the open chat is filed in a project folder.
    active = { id: 'filed', projectPath: '/project', folderId: 'project-folder' }; runtime.presenceRefresh();
    expect(slot.hidden).toBe(false);
    expect(document.querySelector('#projectCoordinatorEntry .coordination-leader')).toBeNull();
    // A folder id naming no known folder still leaves the uncategorized sidebar on Global Router.
    active = { id: 'orphan', projectPath: '/project', folderId: 'deleted-folder' }; runtime.presenceRefresh();
    expect(slot.hidden).toBe(false);
    expect(document.querySelector('#projectCoordinatorEntry .coordination-leader')).toBeNull();
  } finally { window.dispatchEvent(new Event('pagehide')); }
  expect(document.querySelector('.global-router-card')).toBeNull();
  expect(document.querySelector('.router-watchdog')).toBeNull();
});

function frozen<T>(value: T): T {
  if (value && typeof value === 'object') {
    Object.values(value).forEach(child => frozen(child));
    Object.freeze(value);
  }
  return value;
}
// Joined callers share one result object, so every read below answers with frozen facts.
const facts = frozen({
  coordination: { projectPath: '/project', conversationId: 'leader', revision: 4, availability: 'available',
    capabilities: { assign: false, sendMessage: false, steerSubagent: false } },
  board: { active: [{ id: 'research', conversationId: 'worker', title: 'Research', status: 'active' }],
    recentOutcomes: [{ id: 'result', conversationId: 'worker', status: 'completed', resultSummary: 'Result evidence' }] },
  coordinationAssignments: { olderCursor: null, newerCursor: null, assignments: [{ assignmentId: 'assignment-a', grantRevision: 1,
    revoked: false, canonicalDelivery: false,
    request: { projectPath: '/project', coordinatorId: 'leader', recipientId: 'worker', brief: 'Build the worker task',
      authorizationSource: { conversationId: 'leader', turnId: 'human-1', projectionRevision: 1 } },
    execution: { taskId: 'task-a', turnId: 'result-a', attemptId: 'attempt-a', status: 'running', resultRevision: 1, result: {} },
    review: null, publication: null, delivery: null }] },
  coordinatorReports: { projectPath: '/project', conversationId: 'leader', bindingRevision: 4, unread: false,
    latest: { turnId: 'report-A', ordinal: 1, createdAt: 1, title: 'Delivered report-A', kind: 'delivery', content: 'Merged.' } },
  coordinatorBudget: { projectPath: '/project', request: { id: 'request', sourceConversationId: 'leader', sourceTurnId: 'human-1',
    createdAt: 1000, usage: { tokens: 1200, modelRequests: 3, toolCalls: 9, usageComplete: true, activeWorkers: 1 } } },
  workerConversations: { conversations: [{ conversationId: 'worker', title: 'Worker', turnCount: 1, coordinatorId: 'leader' }],
    nextCursor: null, coverage: 'complete' },
  coordinatorProgress: { projectPath: '/project', conversationId: 'leader', bindingRevision: 4, board: { revision: 1, updatedAt: 1,
    summary: 'Ship the release by Friday.', tasks: [{ title: 'Ship the release', status: 'in_progress' }] } },
});
const coordinatorReads = () => {
  return { ...Object.fromEntries(Object.entries(facts)
    .map(([name, value]) => [name, vi.fn(async () => value)])),
    workerConversations: vi.fn(async () => ({ conversations: [], nextCursor: null, coverage: 'complete' })),
    leadDeliverables: vi.fn(async (conversationId: string) =>
      ({ conversationId, items: [], tasks: [], otherCount: 0, nextCursor: null })) } as unknown as Record<keyof typeof facts, ReturnType<typeof vi.fn>>;
};
// The optional board helper's summary is not a project-fact push read.
const issued = (reads: Record<string, ReturnType<typeof vi.fn>>) =>
  Object.fromEntries(Object.entries(reads).filter(([name]) => name !== 'leadDeliverables')
    .map(([name, read]) => [name, read.mock.calls.length]));
const nextTask = () => new Promise(resolve => setTimeout(resolve, 0));
const projectFrame = { channel: 'project', taskId: '0123456789abcdef', type: 'project.changed' };

/** The shipped push.js over a scripted socket: each delivered frame is one message task. */
function pushTransport() {
  const sockets: Socket[] = [];
  const timeouts = new Set<ReturnType<typeof setTimeout>>();
  const intervals = new Set<ReturnType<typeof setInterval>>();
  const docListeners: Array<[string, EventListenerOrEventListenerObject]> = [];
  const winListeners: Array<[string, EventListenerOrEventListenerObject]> = [];
  const trackedSetTimeout = ((fn: TimerHandler, ms?: number, ...args: unknown[]) => {
    const id = setTimeout(() => {
      timeouts.delete(id);
      if (typeof fn === 'function') fn(...args);
    }, ms);
    timeouts.add(id);
    return id;
  }) as typeof setTimeout;
  const trackedClearTimeout = ((id?: ReturnType<typeof setTimeout>) => {
    if (id !== undefined) timeouts.delete(id);
    clearTimeout(id);
  }) as typeof clearTimeout;
  const trackedSetInterval = ((fn: TimerHandler, ms?: number, ...args: unknown[]) => {
    const id = setInterval(fn, ms, ...args);
    intervals.add(id);
    return id;
  }) as typeof setInterval;
  const trackedClearInterval = ((id?: ReturnType<typeof setInterval>) => {
    if (id !== undefined) intervals.delete(id);
    clearInterval(id);
  }) as typeof clearInterval;
  const trackedDoc = new Proxy(document, {
    get(target, prop, receiver) {
      if (prop === 'addEventListener') {
        return (type: string, fn: EventListenerOrEventListenerObject, opts?: boolean | AddEventListenerOptions) => {
          docListeners.push([type, fn]);
          target.addEventListener(type, fn, opts);
        };
      }
      const value = Reflect.get(target, prop, target);
      return typeof value === 'function' ? value.bind(target) : value;
    },
  });
  const trackedWin = new Proxy(window, {
    get(target, prop, receiver) {
      if (prop === 'addEventListener') {
        return (type: string, fn: EventListenerOrEventListenerObject, opts?: boolean | AddEventListenerOptions) => {
          winListeners.push([type, fn]);
          target.addEventListener(type, fn, opts);
        };
      }
      const value = Reflect.get(target, prop, target);
      return typeof value === 'function' ? value.bind(target) : value;
    },
  });
  class Socket {
    static CONNECTING = 0; static OPEN = 1; static CLOSING = 2; static CLOSED = 3;
    readyState = Socket.CONNECTING;
    onopen: (() => void) | null = null;
    onmessage: ((event: { data: string }) => void) | null = null;
    onclose: ((event: { code: number }) => void) | null = null;
    constructor() { sockets.push(this); }
    send() {}
    close() { this.readyState = Socket.CLOSED; }
  }
  const push = new Function(
    'runtimeScope', 'WebSocket', 'apiUrl', 'setTimeout', 'clearTimeout', 'setInterval', 'clearInterval', 'document', 'window',
    `${pushSource}\nreturn { pushSubscribe, pushUnsubscribe, pushOnReconnect };`,
  )({}, Socket, (path: string) => path, trackedSetTimeout, trackedClearTimeout, trackedSetInterval, trackedClearInterval, trackedDoc, trackedWin);
  const socket = () => sockets[sockets.length - 1];
  return { ...push,
    open() { socket().readyState = Socket.OPEN; socket().onopen!(); },
    reconnect() { socket().readyState = Socket.OPEN; socket().onopen!(); },
    deliver() { socket().onmessage!({ data: JSON.stringify(projectFrame) }); },
    close() {
      const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
      try { socket()?.onclose?.({ code: 1008 }); } finally { warn.mockRestore(); }
      for (const id of timeouts) clearTimeout(id);
      timeouts.clear();
      for (const id of intervals) clearInterval(id);
      intervals.clear();
      for (const [type, fn] of docListeners) document.removeEventListener(type, fn);
      docListeners.length = 0;
      for (const [type, fn] of winListeners) window.removeEventListener(type, fn);
      winListeners.length = 0;
    } };
}

/** Canvas and sidebar both open on the bound Coordinator, wired to the real push transport. */
async function mountCoordinatorProject(reads: Record<string, unknown>) {
  document.body.innerHTML = '<div id="convList"></div><div id="presenceStrip"></div>';
  const push = pushTransport();
  new Function('runtimeScope', 'pushSubscribe', 'pushUnsubscribe', 'pushOnReconnect', 'createProjectCoordinationSurface', 'createSameTaskReadJoin',
    'openProjectCoordinationWorkspace', 'getActiveConv', 'Api', 'getFolders', 'getActiveFolderId',
    'loadConversation', '_projectConversationNavigation', 'createCoordinatorConversationGroups', 'const conversations = [];\n' + routerStub + 'const mergeConversationCatalogRows = () => 0; const renderConversationList = () => {};\n' + source)(
    {}, push.pushSubscribe, push.pushUnsubscribe, push.pushOnReconnect, createProjectCoordinationSurface, createSameTaskReadJoin, vi.fn(),
    () => ({ id: 'leader', projectPath: '/project' }), { project: reads },
    () => [{ id: 'folder', projectPaths: ['/project'] }], () => 'folder', vi.fn(), createProjectConversationNavigation(), createCoordinatorConversationGroups,
  );
  push.open();
  await vi.waitFor(() => expect(document.querySelector('#presenceStrip .coordinator-progress')).not.toBeNull());
  await nextTask();
  return push;
}

/** The scope ports presence.js hands to the canvas and the sidebar surface, in that order. */
function presencePorts(project: Record<string, unknown>): ProjectCoordinationPorts[] {
  document.body.innerHTML = '<div id="convList"></div><div id="presenceStrip"></div>';
  const mounted: { scope(): ProjectCoordinationPorts | null }[] = [];
  new Function('runtimeScope', 'pushSubscribe', 'pushUnsubscribe', 'createProjectCoordinationSurface', 'createSameTaskReadJoin',
    'openProjectCoordinationWorkspace', 'getActiveConv', 'Api', 'getFolders', 'getActiveFolderId',
    'loadConversation', '_projectConversationNavigation', 'createCoordinatorConversationGroups', 'const conversations = [];\n' + routerStub + 'const mergeConversationCatalogRows = () => 0; const renderConversationList = () => {};\n' + source)(
    {}, vi.fn(), vi.fn(), (ports: { scope(): ProjectCoordinationPorts | null }) => {
      mounted.push(ports); return { refresh() {}, destroy() {}, coordinatorId() { return ''; } };
    }, createSameTaskReadJoin, vi.fn(), () => ({ id: 'leader', projectPath: '/project' }), { project },
    () => [{ id: 'folder', projectPaths: ['/project'] }], () => 'folder', vi.fn(), createProjectConversationNavigation(), createCoordinatorConversationGroups,
  );
  return mounted.map(ports => ports.scope()!);
}

/** Reads that stay in flight until resolved and reject like fetch when their own signal aborts. */
function pendingReads() {
  const requests: { signal: AbortSignal; resolve(value: unknown): void }[] = [];
  const read = vi.fn((...args: unknown[]) => new Promise((resolve, reject) => {
    const signal = args[args.length - 1] as AbortSignal;
    requests.push({ signal, resolve });
    signal.addEventListener('abort', () => reject(signal.reason), { once: true });
  }));
  return { read, requests };
}

it.each([
  ['a Project Router', '', '', true, true],
  ['the router home', '/project', '', false, true],
  ['the Watchdog', '', '/project', false, false],
])('places the Worker model control on the Coordinator conversation of %s', async (_name, home, watchdog, shown, board) => {
  document.body.innerHTML = '<div id="convList"></div><div id="presenceStrip"></div>';
  const reads = coordinatorReads();
  const routerWorkerModel = vi.fn(async () => ({ ...facts.coordination, workerModel: 'strong-model' }));
  const subscribe = vi.fn();
  const stub = `const createGlobalRouterEntry = () => ({ refresh() {}, destroy() {}, home() { return ${JSON.stringify(home)}; }, conversationId() { return ${JSON.stringify(home ? 'leader' : '')}; } });\n`
    + `const createRouterWatchdogEntry = () => ({ refresh() {}, destroy() {}, location() { return ${JSON.stringify(watchdog)}; }, conversationId() { return ${JSON.stringify(watchdog ? 'leader' : '')}; } });\n`;
  new Function('runtimeScope', 'pushSubscribe', 'pushUnsubscribe', 'createProjectCoordinationSurface', 'createSameTaskReadJoin',
    'openProjectCoordinationWorkspace', 'getActiveConv', 'Api', 'getFolders', 'getActiveFolderId',
    'loadConversation', '_projectConversationNavigation', 'createCoordinatorConversationGroups', 'const conversations = [];\n' + stub + 'const mergeConversationCatalogRows = () => 0; const renderConversationList = () => {};\n' + source)(
    {}, subscribe, vi.fn(), createProjectCoordinationSurface, createSameTaskReadJoin, vi.fn(),
    () => ({ id: 'leader', projectPath: '/project' }), { project: { ...reads, routerWorkerModel } },
    () => [{ id: 'folder', projectPaths: ['/project'] }], () => 'folder', vi.fn(), createProjectConversationNavigation(), createCoordinatorConversationGroups,
  );
  const info = vi.spyOn(console, 'info').mockImplementation(() => {});
  try {
    await vi.waitFor(() => expect(reads.coordination).toHaveBeenCalledWith('/project', expect.any(AbortSignal)));
    // The main coordinator's card stands in for the router home and the Watchdog, never a project row.
    if (shown) {
      await vi.waitFor(() => expect(document.querySelector('#projectCoordinatorEntry .coordination-leader:not([aria-busy])'))
        .not.toBeNull());
    } else expect(document.querySelector('#projectCoordinatorEntry .coordination-leader')).toBeNull();
    await vi.waitFor(() => expect(!!document.querySelector('#presenceStrip .coordinator-progress')).toBe(board));
    await nextTask();
    // The Watchdog authors no task board, so its conversation shows none and never reads one.
    expect(!!document.querySelector('#presenceStrip .coordinator-progress')).toBe(board);
    expect(reads.coordinatorProgress.mock.calls.length > 0).toBe(board);
    const control = document.querySelector<HTMLElement>('#presenceStrip .coordinator-progress-actions > .router-worker-model');
    if (!shown) {
      expect(control).toBeNull();
      expect(routerWorkerModel).not.toHaveBeenCalled();
      return;
    }
    expect(routerWorkerModel).toHaveBeenCalledWith('/project', expect.any(AbortSignal));
    expect(control!.querySelector('select')!.value).toBe('strong-model');
    // The control leads the task board's commands instead of taking a line of its own above the board.
    expect(control!.parentElement?.firstElementChild).toBe(control);
    expect(document.querySelector('#presenceStrip > .router-worker-model')).toBeNull();
    // A repaint for new project facts keeps the same attached control and its one read.
    reads.coordinatorProgress.mockResolvedValue({ ...facts.coordinatorProgress, board: {
      ...facts.coordinatorProgress.board, revision: 2, summary: 'Released; writing the notes.' } });
    subscribe.mock.calls.forEach(([, , refresh]) => refresh());
    await vi.waitFor(() => expect(document.querySelector('#presenceStrip .coordinator-progress-summary')?.textContent)
      .toBe('Released; writing the notes.'));
    await nextTask();
    expect(document.querySelector('#presenceStrip .coordinator-progress-actions > .router-worker-model')).toBe(control);
    expect(control!.isConnected).toBe(true);
    expect(routerWorkerModel).toHaveBeenCalledTimes(1);
  } finally { window.dispatchEvent(new Event('pagehide')); info.mockRestore(); }
  expect(document.querySelector('.router-worker-model')).toBeNull();
});

it.each([
  ['the Global Router', '/data/router/1', 'coordinator-router', true],
  ['the Watchdog', '/data/router/1/.tofu-watchdog', 'coordinator-watchdog', false],
  ['a Project Router', '/project', 'leader', true],
])('with no folder selected (uncategorized), %s keeps the Global Router card in the sidebar while rendering canvas board=%s', async (
  _name, path, id, board) => {
  document.body.innerHTML = '<div id="convList"></div><div id="presenceStrip"></div>';
  const reads = coordinatorReads();
  reads.coordination.mockResolvedValue({ ...facts.coordination, projectPath: path, conversationId: id });
  reads.coordinatorProgress.mockResolvedValue({ ...facts.coordinatorProgress, projectPath: path, conversationId: id });
  const stub = 'const createGlobalRouterEntry = () => ({ refresh() {}, recover() {}, destroy() {}, home() { return "/data/router/1"; }, conversationId() { return "coordinator-router"; } });\n'
    + 'const createRouterWatchdogEntry = () => ({ refresh() {}, destroy() {}, location() { return "/data/router/1/.tofu-watchdog"; }, conversationId() { return "coordinator-watchdog"; } });\n';
  new Function('runtimeScope', 'pushSubscribe', 'pushUnsubscribe', 'createProjectCoordinationSurface', 'createSameTaskReadJoin',
    'openProjectCoordinationWorkspace', 'getActiveConv', 'Api', 'getFolders', 'getActiveFolderId',
    'loadConversation', '_projectConversationNavigation', 'createCoordinatorConversationGroups', 'const conversations = [];\n' + stub + 'const mergeConversationCatalogRows = () => 0; const renderConversationList = () => {};\n' + source)(
    {}, vi.fn(), vi.fn(), createProjectCoordinationSurface, createSameTaskReadJoin, vi.fn(),
    () => ({ id, projectPath: path }), { project: reads }, () => [], () => '', vi.fn(), createProjectConversationNavigation(), createCoordinatorConversationGroups,
  );
  try {
    await vi.waitFor(() => expect(reads.coordination).toHaveBeenCalledWith(path, expect.any(AbortSignal)));
    await vi.waitFor(() => expect(!!document.querySelector('#presenceStrip .coordinator-progress')).toBe(board));
    await nextTask();
    // Uncategorized sidebar always keeps the Global Router card and never replaces it
    // with a project Coordinator card (which cannot even create one without a folder).
    expect(document.getElementById('projectCoordinatorEntry')!.childElementCount).toBe(0);
    expect(document.getElementById('globalRouterEntry')!.hidden).toBe(false);
  } finally { window.dispatchEvent(new Event('pagehide')); }
});

/** presence.js over a mutable folder list, with the main coordinator card and the folder settings opener. */
function mountFolderView(folders: { id: string; name: string; projectPaths: string[] }[], selected: () => string,
  reads: Record<string, unknown>, conversations: unknown[] = [], active: () => unknown = () => null, chatHtml = '',
  onReconnect?: (callback: () => void) => () => void) {
  document.body.innerHTML = '<div id="convList"></div><div id="presenceStrip"></div>' + chatHtml;
  const runtime: Record<string, any> = {}, settings = vi.fn();
  const stub = 'const createGlobalRouterEntry = () => ({ refresh() {}, destroy() {}, home() { return "/data/router/1"; }, conversationId() { return "coordinator-router"; } });\n'
    + 'const createRouterWatchdogEntry = () => ({ refresh() {}, destroy() {}, location() { return ""; }, conversationId() { return ""; } });\n'
    + 'const _convStatusFlags = () => ({});\n';
  new Function('runtimeScope', 'pushSubscribe', 'pushUnsubscribe', 'pushOnReconnect',
    'createProjectCoordinationSurface', 'createSameTaskReadJoin',
    'openProjectCoordinationWorkspace', 'getActiveConv', 'Api', 'getFolders', 'getActiveFolderId',
    'loadConversation', '_projectConversationNavigation', 'createCoordinatorConversationGroups', '_promptRenameFolder', 'conversations',
    stub + 'const mergeConversationCatalogRows = () => 0; const renderConversationList = () => {};\n' + source)(
    runtime, vi.fn(), vi.fn(), onReconnect ?? vi.fn(), createProjectCoordinationSurface, createSameTaskReadJoin, vi.fn(), active, { project: reads },
    () => folders, selected, vi.fn(), createProjectConversationNavigation(), createCoordinatorConversationGroups, settings, conversations,
  );
  return { runtime, settings };
}

// A folder's name never decides the leader slot. One that names no directory has no project to bind
// yet, but it is still the folder's slot, not the main coordinator's.
it.each(['面试', 'Interview', '日本語の会議', '🚀 launch notes'])(
  'a selected folder without a project directory (%s) keeps the project Coordinator slot', async (name) => {
    const reads = coordinatorReads();
    reads.coordination.mockResolvedValue({ ...facts.coordination, conversationId: '', availability: 'unbound', revision: 0 });
    const folders = [{ id: 'folder', name, projectPaths: [] as string[] }];
    let selected = 'folder';
    const { runtime, settings } = mountFolderView(folders, () => selected, reads);
    const slot = document.getElementById('globalRouterEntry')!;
    try {
      const row = document.querySelector<HTMLElement>('#projectCoordinatorEntry .coordination-leader');
      expect(row).not.toBeNull();
      expect(slot.hidden).toBe(true);
      expect(row!.dataset.coordinatorId).toBe('');
      expect(row!.querySelector('.coordination-leader-label')!.textContent).toBe('projectCoordination.coordinator');
      expect(row!.querySelector('.coordination-leader-meta')!.textContent).toBe('projectCoordination.noDirectory');
      // Without a directory there is no binding to read; the row opens the folder's settings to add one.
      expect(reads.coordination).not.toHaveBeenCalled();
      const actions = [...row!.querySelectorAll('button')];
      expect(actions.map(button => button.textContent)).toEqual(['folder.settings.title']);
      actions[0].click();
      expect(settings).toHaveBeenCalledWith('folder');
      // The uncategorized view keeps the main coordinator's card in that slot.
      selected = ''; runtime.presenceRefresh();
      expect(slot.hidden).toBe(false);
      expect(document.querySelector('#projectCoordinatorEntry .coordination-leader')).toBeNull();
      // Once the folder names a directory, its row reads that exact project's binding.
      const root = `/srv/${name}`;
      folders[0].projectPaths = [root]; selected = 'folder'; runtime.presenceRefresh();
      await vi.waitFor(() => expect(document.querySelector('#projectCoordinatorEntry button')?.textContent)
        .toBe('projectCoordination.create'));
      expect(reads.coordination).toHaveBeenCalledWith(root, expect.any(AbortSignal));
      expect(slot.hidden).toBe(true);
    } finally { window.dispatchEvent(new Event('pagehide')); }
  });

it.each(['/srv/测试项目', '/srv/プロジェクト'.normalize('NFD'), '/srv/emoji 🚀 proj'])(
  'groups the Workers of a Coordinator whose project directory is %s beneath its row', async (root) => {
    const reads = coordinatorReads();
    reads.coordination.mockResolvedValue({ ...facts.coordination, projectPath: root });
    const worker = { id: 'worker', title: 'Worker', projectPath: root, folderId: 'folder', _coordinatorSource: 'leader', updatedAt: 2 };
    const { runtime } = mountFolderView([{ id: 'folder', name: '项目', projectPaths: [root] }], () => 'folder', reads, [worker]);
    try {
      await vi.waitFor(() => expect(document.querySelector('#projectCoordinatorEntry [data-coordinator-id="leader"]')).not.toBeNull());
      runtime.presenceRefresh();
      await vi.waitFor(() => expect(reads.workerConversations).toHaveBeenCalledWith(root, undefined, expect.any(AbortSignal)));
      // The archive group follows the entry.
      const group = document.querySelector<HTMLElement>('#projectCoordinatorEntry + .coordinator-conversations-host .coordinator-conversations');
      await vi.waitFor(() => expect(group?.hidden).toBe(false));
      expect(group!.dataset.coordinatorId).toBe('leader');
      expect(group!.querySelector('.coordinator-conversations-count')!.textContent).toBe('1');
      expect(reads.coordination).toHaveBeenCalledWith(root, expect.any(AbortSignal));
    } finally { window.dispatchEvent(new Event('pagehide')); }
  });

// Owner report 2026-11-17: the classic sidebar embedded the animated lead office whenever the stored
// landing was the studio (the default). The studio hides this sidebar, so it holds plain rows in every mode.
it.each(['chat', 'world'] as const)('shows a lead\'s work as plain rows in the sidebar whatever the stored landing (%s)', async (landing) => {
  localStorage.setItem(LANDING_STORAGE_KEY, landing);
  const reads = coordinatorReads();
  const worker = { id: 'worker', title: 'Worker', projectPath: '/project', folderId: 'folder', _coordinatorSource: 'leader', updatedAt: 2 };
  const { runtime } = mountFolderView([{ id: 'folder', name: 'Project', projectPaths: ['/project'] }], () => 'folder', reads, [worker]);
  try {
    await vi.waitFor(() => expect(document.querySelector('#projectCoordinatorEntry [data-coordinator-id="leader"]')).not.toBeNull());
    await vi.waitFor(() => expect(reads.coordinatorProgress).toHaveBeenCalled());
    runtime.presenceRefresh();
    await nextTask();
    // The Coordinator row and its Worker list with their running tally; no office slot, scene, deliverables list or reads
    // (owner request 2026-11-17: a lead's reports and files live on its task board, not in the sidebar).
    const group = document.querySelector<HTMLElement>('#projectCoordinatorEntry + .coordinator-conversations-host .coordinator-conversations');
    await vi.waitFor(() => expect(group?.hidden).toBe(false));
    expect(group!.querySelector('.coordinator-conversations-count')!.textContent).toBe('1');
    expect(document.querySelector('.lead-office-slot, .lead-office')).toBeNull();
    expect(reads.coordinationAssignments).not.toHaveBeenCalled();
    expect(document.querySelector('.lead-deliverables, .lead-deliverables-slot, .lead-deliverable')).toBeNull();
    // Switching the stored mode either way changes nothing in the sidebar.
    rememberLanding(landing === 'chat' ? 'world' : 'chat');
    runtime.presenceRefresh();
    await nextTask();
    expect(document.querySelector('.lead-office-slot, .lead-office')).toBeNull();
    expect(group!.hidden).toBe(false);
  } finally { window.dispatchEvent(new Event('pagehide')); localStorage.removeItem(LANDING_STORAGE_KEY); }
});

// Owner request 2026-11-17: a lead's reports and files read on its task board, each task expanding to its
// own; neither the sidebar nor the conversation's right-hand context panel holds a list of them.
it('mounts no reports and files list in the open lead conversation\'s context panel or the sidebar', async () => {
  const reads = coordinatorReads();
  let active = { id: 'leader' };
  const chat = '<div id="chatInner"><div class="conversation-surface" data-conversation-id="leader">'
    + '<div class="conversation-turn" data-lane-id="main" data-turn-role="user" data-turn-id="t1">'
    + '<div class="conversation-block--context"></div>'
    + '<div data-conversation-part="turn-context-rail"><div data-conversation-part="turn-context-card"><div class="tctx-head"></div>'
    + '<section class="agent-dock"></section></div></div></div></div></div>';
  const { runtime } = mountFolderView([{ id: 'folder', name: 'Project', projectPaths: ['/project'] }], () => 'folder', reads, [],
    () => active, chat);
  const card = document.querySelector<HTMLElement>('[data-conversation-part="turn-context-card"]')!;
  try {
    await vi.waitFor(() => expect(document.querySelector('#projectCoordinatorEntry [data-coordinator-id="leader"]')).not.toBeNull());
    runtime.presenceRefresh();
    await nextTask();
    expect(card.querySelector('.lead-deliverables')).toBeNull();
    expect(document.querySelector('.coordination-conversation-column .lead-deliverables')).toBeNull();
    expect(runtime.mountLeadDeliverables).toBeUndefined();
    active = { id: 'ordinary' };
    runtime.presenceRefresh();
  } finally { window.dispatchEvent(new Event('pagehide')); }
});

it('issues each coordination read once per push frame for the canvas and sidebar together', async () => {
  const info = vi.spyOn(console, 'info').mockImplementation(() => {});
  const reads = coordinatorReads();
  const push = await mountCoordinatorProject(reads);
  try {
    Object.values(reads).forEach(read => read.mockClear());
    push.deliver();
    // push.js runs both surface handlers inside this message task. The session-free
    // canvas reads only the binding, the task board and message attention.
    const expected = { coordination: 1, board: 0, coordinationAssignments: 0, coordinatorReports: 1,
      coordinatorBudget: 0, workerConversations: 0, coordinatorProgress: 1 };
    expect(issued(reads)).toEqual(expected);
    await nextTask();
    expect(issued(reads)).toEqual(expected);
    // Both surfaces painted from the one shared, frozen result of each read.
    expect(document.querySelector('#projectCoordinatorEntry .coordination-leader-meta')?.textContent).toBe('coordinatorProgress.sidebar.active');
    expect(document.querySelector('#presenceStrip .coordinator-progress-summary')?.textContent).toBe('Ship the release by Friday.');
  } finally { window.dispatchEvent(new Event('pagehide')); push.close(); info.mockRestore(); }
});

it('issues new reads for a push frame in a later task', async () => {
  const info = vi.spyOn(console, 'info').mockImplementation(() => {});
  const reads = coordinatorReads();
  const push = await mountCoordinatorProject(reads);
  try {
    Object.values(reads).forEach(read => read.mockClear());
    push.deliver();
    await vi.waitFor(() => expect(reads.coordinatorProgress).toHaveBeenCalledOnce());
    await nextTask();
    push.deliver();
    expect(issued(reads)).toEqual({ coordination: 2, board: 0, coordinationAssignments: 0, coordinatorReports: 2,
      coordinatorBudget: 0, workerConversations: 0, coordinatorProgress: 2 });
  } finally { window.dispatchEvent(new Event('pagehide')); push.close(); info.mockRestore(); }
});

it('never joins a read still in flight from an earlier task', async () => {
  const binding = pendingReads();
  const [canvas, sidebar] = presencePorts({ coordination: binding.read });
  const earlier = canvas.binding('/project', new AbortController().signal);
  await nextTask();
  const later = sidebar.binding('/project', new AbortController().signal);
  expect(binding.read).toHaveBeenCalledTimes(2);
  binding.requests[1].resolve(facts.coordination);
  await expect(later).resolves.toBe(facts.coordination);
  binding.requests[0].resolve(null);
  await expect(earlier).resolves.toBeNull();
});

it('rejects only an aborting caller and aborts the shared read when its last caller leaves', async () => {
  const binding = pendingReads(), board = pendingReads();
  const [canvas, sidebar] = presencePorts({ coordination: binding.read, board: board.read });
  const canvasRead = new AbortController(), sidebarRead = new AbortController();
  const kept = canvas.binding('/project', canvasRead.signal);
  const left = sidebar.binding('/project', sidebarRead.signal);
  expect(binding.read).toHaveBeenCalledOnce();
  sidebarRead.abort();
  await expect(left).rejects.toBe(sidebarRead.signal.reason);
  expect(binding.requests[0].signal.aborted).toBe(false);
  binding.requests[0].resolve(facts.coordination);
  await expect(kept).resolves.toBe(facts.coordination);

  const first = new AbortController(), second = new AbortController();
  const firstBoard = canvas.board('/project', first.signal);
  const secondBoard = sidebar.board('/project', second.signal);
  first.abort();
  await expect(firstBoard).rejects.toBe(first.signal.reason);
  expect(board.requests[0].signal.aborted).toBe(false);
  second.abort();
  await expect(secondBoard).rejects.toBe(second.signal.reason);
  expect(board.requests[0].signal.aborted).toBe(true);
  expect(board.read).toHaveBeenCalledOnce();

  // A read retired by its only caller is not joined again, even in the same task.
  const retired = new AbortController();
  const gone = canvas.board('/project', retired.signal);
  retired.abort();
  const fresh = sidebar.board('/project', new AbortController().signal);
  expect(board.read).toHaveBeenCalledTimes(3);
  expect(board.requests[1].signal.aborted).toBe(true);
  await expect(gone).rejects.toBe(retired.signal.reason);
  board.requests[2].resolve(facts.board);
  await expect(fresh).resolves.toBe(facts.board);
});

it('never joins reads whose path, cursor or command differ', () => {
  const reads = coordinatorReads();
  const [canvas, sidebar] = presencePorts(reads);
  const signal = new AbortController().signal;
  void canvas.binding('/project', signal); void sidebar.binding('/other', signal);
  void canvas.dispatch!.list('/project', undefined, undefined, signal);
  void sidebar.dispatch!.list('/project', undefined, { cursor: 'older' }, signal);
  void sidebar.dispatch!.list('/project', 'command-1', undefined, signal);
  void sidebar.dispatch!.list('/project', undefined, { assignmentId: 'assignment-a' }, signal);
  void canvas.workerConversations!('/project', undefined, signal);
  void sidebar.workerConversations!('/project', 'page-2', signal);
  expect(reads.coordination).toHaveBeenCalledTimes(2);
  expect(reads.coordinationAssignments).toHaveBeenCalledTimes(4);
  expect(reads.workerConversations).toHaveBeenCalledTimes(2);
  expect(reads.coordinationAssignments).toHaveBeenCalledWith('/project', 'command-1', undefined, expect.any(AbortSignal));
  expect(reads.workerConversations).toHaveBeenCalledWith('/project', 'page-2', expect.any(AbortSignal));
  // Identical arguments within the task share the request already issued.
  void canvas.dispatch!.list('/project', undefined, { cursor: 'older' }, signal);
  void canvas.workerConversations!('/project', 'page-2', signal);
  void sidebar.binding('/project', signal);
  expect(reads.coordinationAssignments).toHaveBeenCalledTimes(4);
  expect(reads.workerConversations).toHaveBeenCalledTimes(2);
  expect(reads.coordination).toHaveBeenCalledTimes(2);
});


it('does not start an underlying coordination read for an already-aborted caller', async () => {
  const join = createSameTaskReadJoin(), controller = new AbortController();
  controller.abort();
  const read = vi.fn(async () => 'unexpected');
  await expect(join(['binding', '/synthetic'], controller.signal, read)).rejects.toBe(controller.signal.reason);
  expect(read).not.toHaveBeenCalled();
  let finish!: (value: string) => void;
  const activeRead = vi.fn((_signal: AbortSignal) => new Promise<string>(resolve => { finish = resolve; }));
  const active = join(['binding', '/synthetic'], undefined, activeRead);
  await expect(join(['binding', '/synthetic'], controller.signal, activeRead)).rejects.toBe(controller.signal.reason);
  expect(activeRead).toHaveBeenCalledTimes(1);
  expect(activeRead.mock.calls[0][0].aborted).toBe(false);
  finish('ok'); await expect(active).resolves.toBe('ok');
});

it('shares and releases the abort listener across every read in a surface scope', async () => {
  const join = createSameTaskReadJoin();
  const scope = new AbortController();
  const add = vi.spyOn(scope.signal, 'addEventListener');
  const remove = vi.spyOn(scope.signal, 'removeEventListener');
  const results = await Promise.all(Array.from({ length: 12 }, (_, index) =>
    join(['binding', index], scope.signal, async () => index),
  ));
  expect(results).toHaveLength(12);
  expect(add).toHaveBeenCalledOnce();
  expect(remove).toHaveBeenCalledWith('abort', add.mock.calls[0][1]);

  const activeSignals: AbortSignal[] = [];
  const read = (signal: AbortSignal) => {
    activeSignals.push(signal);
    return new Promise<string>(resolve => {
      signal.addEventListener('abort', () => resolve('released'), { once: true });
    });
  };
  const active = Promise.allSettled([
    join(['board', 'first'], scope.signal, read),
    join(['board', 'second'], scope.signal, read),
  ]);
  scope.abort();
  expect(await active).toEqual(Array(2).fill({ status: 'rejected', reason: scope.signal.reason }));
  expect(activeSignals.every(signal => signal.aborted)).toBe(true);
});


it('does not let a synchronous second reconnect reuse the first reconnect read generation', async () => {
  const reads = coordinatorReads();
  const push = await mountCoordinatorProject(reads);
  const counts = { coordination: 0, coordinatorProgress: 0, coordinatorReports: 0 };
  const pending: Array<{ name: keyof typeof counts; value: unknown; count: number; resolve(value: unknown): void }> = [];
  const deferred = (name: keyof typeof counts, value: unknown) => vi.fn((...args: unknown[]) => {
    counts[name]++;
    return new Promise((resolve) => pending.push({ name, value, count: counts[name], resolve }));
  });
  try {
    reads.coordination = deferred('coordination', facts.coordination);
    reads.coordinatorProgress = deferred('coordinatorProgress', facts.coordinatorProgress);
    reads.coordinatorReports = deferred('coordinatorReports', facts.coordinatorReports);
    push.reconnect(); push.reconnect();
    await nextTask();
    // Both surfaces joined one generation; the second reconnect retired it
    // before its synchronous listeners could join a stale request.
    expect(counts).toEqual({ coordination: 1, coordinatorProgress: 1, coordinatorReports: 1 });
    console.info('synchronized-first', JSON.stringify({ counts, pending: pending.map(request => [request.name, request.count]) }));
    const first = pending.splice(0);
    first.forEach(request => request.resolve(request.value));
    for (let index = 0; index < 10; index += 1) await nextTask();
    console.info('synchronized-reconnect-counts', JSON.stringify({ counts, pending: pending.map(request => [request.name, request.count]) }));
    // The recovery read began before the second reconnect, so one real
    // trailing generation is required; both surfaces still join it.
    expect(counts).toEqual({ coordination: 2, coordinatorProgress: 2, coordinatorReports: 2 });
    pending.splice(0).forEach(request => request.resolve(request.value));
    await nextTask();
  } finally { window.dispatchEvent(new Event('pagehide')); push.close(); }
});


it('re-reads a project demand retired by a new epoch instead of painting the abort as a failure', async () => {
  const reads = coordinatorReads();
  const reconnectCallbacks: Array<() => void> = [];
  const reconnect = () => { for (const callback of reconnectCallbacks) callback(); };
  const { runtime } = mountFolderView([{ id: 'folder', name: 'Project', projectPaths: ['/project'] }],
    () => 'folder', reads, [], () => ({ id: 'leader', projectPath: '/project' }), '',
    (callback) => { reconnectCallbacks.push(callback); return () => {}; });
  const warning = vi.spyOn(console, 'warn').mockImplementation(() => {});
  type Pending = { signal: AbortSignal; resolve(value: unknown): void };
  const pending = new Map<string, Pending[]>();
  const queue = (name: string) => vi.fn((...args: unknown[]) => new Promise((resolve, reject) => {
    const signal = args[args.length - 1] as AbortSignal;
    const list = pending.get(name) ?? [];
    list.push({ signal, resolve });
    pending.set(name, list);
    signal.addEventListener('abort', () => reject(signal.reason), { once: true });
  }));
  try {
    await vi.waitFor(() => expect(document.querySelector('#projectCoordinatorEntry [data-coordinator-id="leader"]')).not.toBeNull());
    await vi.waitFor(() => expect(document.querySelector('#presenceStrip .coordinator-progress')).not.toBeNull());
    await nextTask();
    const freshProgress = { ...facts.coordinatorProgress, revision: 2,
      board: { ...facts.coordinatorProgress.board!, revision: 2, summary: 'Fresh board after epoch.' } };
    reads.coordination = queue('binding');
    reads.coordinatorProgress = queue('progress');
    reads.coordinatorReports = queue('reports');
    // A reconnect recovery holds its joined reads until they settle.
    expect(reconnectCallbacks.length).toBeGreaterThan(0);
    reconnect();
    await nextTask();
    await vi.waitFor(() => expect(pending.get('binding')).toHaveLength(1));
    expect(pending.get('progress')).toHaveLength(1);
    expect(pending.get('reports')).toHaveLength(1);
    await nextTask();
    const retired = pending.get('binding')![0];
    // A page-wake revalidation advances the epoch while those reads are in
    // flight. Aborting them is not an answer about the project workspace.
    runtime.recoverProjectCoordination();
    await vi.waitFor(() => expect(pending.get('binding')).toHaveLength(2));
    expect(retired.signal.aborted).toBe(true);
    expect(pending.get('progress')).toHaveLength(2);
    expect(pending.get('reports')).toHaveLength(2);
    await nextTask();
    expect(document.querySelector('.coordination-read-error')).toBeNull();
    expect(document.body.textContent).not.toContain('connection generation changed');
    for (const [name, list] of pending) {
      list[list.length - 1].resolve(name === 'binding' ? facts.coordination
        : name === 'progress' ? freshProgress : facts.coordinatorReports);
    }
    await vi.waitFor(() => expect(document.querySelector('#presenceStrip .coordinator-progress-summary')?.textContent)
      .toContain('Fresh board after epoch.'));
    expect(document.querySelector('.coordination-read-error')).toBeNull();
  } finally { warning.mockRestore(); window.dispatchEvent(new Event('pagehide')); }
});

it('discards a late answer from an older project epoch and paints the re-read current answer', async () => {
  const reads = coordinatorReads();
  const { runtime } = mountFolderView([{ id: 'folder', name: 'Project', projectPaths: ['/project'] }],
    () => 'folder', reads, [], () => ({ id: 'leader', projectPath: '/project' }));
  type Pending = { resolve(value: unknown): void };
  const pending = new Map<string, Pending[]>();
  const queue = (name: string) => vi.fn((..._args: unknown[]) => new Promise(resolve => {
    const list = pending.get(name) ?? [];
    list.push({ resolve });
    pending.set(name, list);
  }));
  try {
    await vi.waitFor(() => expect(document.querySelector('#projectCoordinatorEntry [data-coordinator-id="leader"]')).not.toBeNull());
    await vi.waitFor(() => expect(document.querySelector('#presenceStrip .coordinator-progress')).not.toBeNull());
    await nextTask();
    const staleProgress = { ...facts.coordinatorProgress, revision: 2,
      board: { ...facts.coordinatorProgress.board!, revision: 2, summary: 'STALE epoch answer.' } };
    const freshProgress = { ...facts.coordinatorProgress, revision: 3,
      board: { ...facts.coordinatorProgress.board!, revision: 3, summary: 'CURRENT epoch answer.' } };
    reads.coordination = queue('binding');
    reads.coordinatorProgress = queue('progress');
    reads.coordinatorReports = queue('reports');
    window.dispatchEvent(new Event('tofu:language-change'));
    await vi.waitFor(() => expect(pending.get('binding')).toHaveLength(1));
    expect(pending.get('progress')).toHaveLength(1);
    expect(pending.get('reports')).toHaveLength(1);
    runtime.recoverProjectCoordination();
    // A transport that ignores abort still answers the retired request. The
    // answer belongs to the old epoch and the live demand reads again.
    for (const [name, list] of pending) {
      list[0].resolve(name === 'binding' ? facts.coordination
        : name === 'progress' ? staleProgress : facts.coordinatorReports);
    }
    await vi.waitFor(() => expect(pending.get('binding')).toHaveLength(2));
    expect(pending.get('progress')).toHaveLength(2);
    expect(pending.get('reports')).toHaveLength(2);
    await nextTask();
    expect(document.querySelector('#presenceStrip .coordinator-progress-summary')?.textContent)
      .not.toContain('STALE epoch answer.');
    expect(document.querySelector('.coordination-read-error')).toBeNull();
    for (const [name, list] of pending) {
      list[list.length - 1].resolve(name === 'binding' ? facts.coordination
        : name === 'progress' ? freshProgress : facts.coordinatorReports);
    }
    await vi.waitFor(() => expect(document.querySelector('#presenceStrip .coordinator-progress-summary')?.textContent)
      .toContain('CURRENT epoch answer.'));
    expect(document.querySelector('.coordination-read-error')).toBeNull();
  } finally { window.dispatchEvent(new Event('pagehide')); }
});

it('identifies the authorized Coordinator before report metadata settles and fences another project', async () => {
  const reads = coordinatorReads();
  let finishReport!: (value: unknown) => void;
  reads.coordinatorReports = vi.fn(() => new Promise(resolve => { finishReport = resolve; }));
  const { runtime } = mountFolderView([{ id: 'folder', name: 'Project', projectPaths: ['/project'] }], () => 'folder', reads);
  try {
    await vi.waitFor(() => expect(document.querySelector('#projectCoordinatorEntry [data-coordinator-id="leader"]')).not.toBeNull());
    expect(runtime.isCoordinatorConversation('leader')).toBe(true);
    expect(runtime.isCoordinatorConversation('worker')).toBe(false);
    finishReport(facts.coordinatorReports);
    await nextTask();
    expect(runtime.isCoordinatorConversation('leader')).toBe(true);
  } finally { window.dispatchEvent(new Event('pagehide')); }
});


it('routes a running-send to the bound Coordinator through the real send pipeline without a dialog', async () => {
  const reads = coordinatorReads();
  let finishReport!: (value: unknown) => void;
  reads.coordinatorReports = vi.fn(() => new Promise(resolve => { finishReport = resolve; }));
  const { runtime } = mountFolderView([{ id: 'folder', name: 'Project', projectPaths: ['/project'] }], () => 'folder', reads);
  const source = sendSource.match(/async function _promptInjectMode\([\s\S]*?\n}\n/)?.[0];
  expect(source).toBeTruthy();
  const prompt = new Function('runtimeScope', 'conversations', 'showChoice', 't',
    `${source}\nreturn _promptInjectMode;`)(runtime, [], () => 'cancel', (key: string) => key) as (id: string) => Promise<string>;
  try {
    await vi.waitFor(() => expect(document.querySelector('#projectCoordinatorEntry [data-coordinator-id="leader"]')).not.toBeNull());
    await expect(prompt('leader')).resolves.toBe('steer');
    await expect(prompt('worker')).resolves.toBe('cancel');
    finishReport(facts.coordinatorReports); await nextTask();
  } finally { window.dispatchEvent(new Event('pagehide')); }
});


it('does not paint a pre-frame snapshot after a later frame, and replaces it with the new generation', async () => {
  const reads = coordinatorReads();
  const push = await mountCoordinatorProject(reads);
  const pending: Array<{ name: string; value: unknown; resolve(value: unknown): void }> = [];
  const deferred = (name: string, value: unknown) => vi.fn(() => new Promise(resolve => pending.push({ name, value, resolve })));
  const old = { ...facts.coordinatorProgress, board: { ...facts.coordinatorProgress.board!, summary: 'OLD frame evidence' } };
  const next = { ...facts.coordinatorProgress, board: { ...facts.coordinatorProgress.board!, summary: 'NEW frame evidence' } };
  try {
    reads.coordination = deferred('binding', facts.coordination);
    reads.coordinatorProgress = deferred('progress', old);
    reads.coordinatorReports = deferred('reports', facts.coordinatorReports);
    push.deliver();
    await nextTask();
    expect(pending).toHaveLength(3);
    reads.coordinatorProgress = deferred('progress', next);
    push.deliver();
    await nextTask();
    expect(pending.length).toBeGreaterThanOrEqual(6);
    const first = pending.splice(0, 3);
    first.forEach(request => request.resolve(request.value));
    await nextTask(); await nextTask();
    expect(document.querySelector('#presenceStrip .coordinator-progress-summary')?.textContent).not.toContain('OLD frame evidence');
    const later = pending.splice(0);
    later.forEach(request => request.resolve(request.value));
    await nextTask(); await nextTask();
    expect(document.querySelector('#presenceStrip .coordinator-progress-summary')?.textContent).toContain('NEW frame evidence');
  } finally { window.dispatchEvent(new Event('pagehide')); push.close(); }
});

it('names the owning coordinator from one shared summary read per push frame', async () => {
  const info = vi.spyOn(console, 'info').mockImplementation(() => {});
  const base = { bindingRevision: 1, availability: 'available', busy: false, activeWorkers: 0, deskStatuses: [],
    trophies: [], latestReport: null, progress: null, openQuestionsCount: 0, openQuestions: [] };
  const summary = {
    router: { ...base, kind: 'router', projectPath: '/router', conversationId: 'router', coordinatorTitle: '总舵手' },
    watchdog: null,
    projects: [{ ...base, kind: 'project', projectPath: '/project', conversationId: 'leader', bindingRevision: 4, coordinatorTitle: 'ToFu 负责人' }],
  };
  const reads = { ...coordinatorReads(), coordinationSummary: vi.fn(async () => summary) };
  const push = await mountCoordinatorProject(reads);
  try {
    // Project owners are named by their project path plus coordinator title.
    await vi.waitFor(() => expect(document.querySelector('#presenceStrip .coordinator-progress-owner')?.textContent).toBe('project · ToFu 负责人'));
    expect(document.querySelector('#projectCoordinatorEntry .coordination-leader-label')?.textContent).toBe('project · ToFu 负责人');
    // Canvas and sidebar surfaces joined one owner-wide summary read.
    expect(reads.coordinationSummary).toHaveBeenCalledTimes(1);
    push.deliver();
    await nextTask();
    await vi.waitFor(() => expect(reads.coordinationSummary).toHaveBeenCalledTimes(2));
    await nextTask();
    expect(reads.coordinationSummary).toHaveBeenCalledTimes(2);
  } finally { window.dispatchEvent(new Event('pagehide')); push.close(); info.mockRestore(); }
});

it('adds a dispatched Worker to the originator group on the dispatch frame and counts its server-busy live job', async () => {
  document.body.innerHTML = '<div id="convList"></div><div id="presenceStrip"></div>';
  const reads = coordinatorReads();
  const conversations: Array<Record<string, unknown>> = [];
  const pages = [
    { conversations: [], nextCursor: null, coverage: 'complete' as const },
    {
      conversations: [
        { conversationId: 'worker-dispatched', title: 'Just dispatched', turnCount: 1,
          coordinatorId: 'leader', folderId: null, createdAt: 10, updatedAt: 20, busy: true },
        { conversationId: 'worker-idle', title: 'Idle', turnCount: 2,
          coordinatorId: 'leader', folderId: null, createdAt: 5, updatedAt: 30, busy: false },
      ],
      nextCursor: null, coverage: 'complete' as const,
    },
  ];
  reads.workerConversations = vi.fn(async () => pages.shift() ?? pages[0]);
  const projectPushHandlers: Array<(frame: Record<string, unknown>) => void> = [];
  const pushSubscribe = vi.fn((channel: string, _task: string, handler: (frame: Record<string, unknown>) => void) => {
    if (channel === 'project') projectPushHandlers.push(handler);
    return () => {};
  });
  const pushUnsubscribe = vi.fn();
  const mergeConversationCatalogRows = (batch: Array<Record<string, any>>) => {
    let added = 0;
    for (const row of batch) {
      if (!row?.id || conversations.some(item => item.id === row.id)) continue;
      conversations.push({
        ...row,
        _coordinatorSource: row.settings?._coordinatorSource,
        _serverBusy: row.busy === true,
      });
      added += 1;
    }
    return added;
  };
  const runtime: Record<string, any> = {};
  const stub = 'const createGlobalRouterEntry = () => ({ refresh() {}, destroy() {}, home() { return "/data/router/1"; }, conversationId() { return ""; } });\n'
    + 'const createRouterWatchdogEntry = () => ({ refresh() {}, destroy() {}, location() { return ""; }, conversationId() { return ""; } });\n'
    + 'const _convStatusFlags = () => ({});\n';
  new Function('runtimeScope', 'pushSubscribe', 'pushUnsubscribe', 'createProjectCoordinationSurface', 'createSameTaskReadJoin',
    'openProjectCoordinationWorkspace', 'getActiveConv', 'Api', 'getFolders', 'getActiveFolderId',
    'loadConversation', '_projectConversationNavigation', 'createCoordinatorConversationGroups', '_promptRenameFolder',
    'conversations', 'mergeConversationCatalogRows', 'renderConversationList',
    stub + source)(
    runtime, pushSubscribe, pushUnsubscribe, createProjectCoordinationSurface, createSameTaskReadJoin, vi.fn(),
    () => ({ id: 'ordinary', projectPath: '/project' }), { project: reads },
    () => [{ id: 'folder', projectPaths: ['/project'] }], () => 'folder', vi.fn(),
    createProjectConversationNavigation(), createCoordinatorConversationGroups, vi.fn(),
    conversations, mergeConversationCatalogRows, () => {},
  );
  try {
    await vi.waitFor(() => expect(document.querySelector('#projectCoordinatorEntry [data-coordinator-id="leader"]')).not.toBeNull());
    // The sidebar render mounts the bound Coordinator's group.
    runtime.presenceRefresh();
    await vi.waitFor(() => expect(reads.workerConversations).toHaveBeenCalledTimes(1));
    await nextTask();
    expect(document.querySelector('.coordinator-conversations-count')?.textContent).toBe('');

    // Delegating through the Coordinator emits this project frame when the
    // tool completes; the already-loaded inventory is refreshed immediately.
    const dispatchFrame = { channel: 'project', type: 'project_brain_changed', kind: 'coordinator_progress',
      conversationId: 'leader', tool: 'delegate_project_work' };
    projectPushHandlers.forEach(handler => handler(dispatchFrame));
    await vi.waitFor(() => expect(document.querySelector('.coordinator-conversations-count')?.textContent).toBe('2'));
    expect(reads.workerConversations).toHaveBeenCalledTimes(2);
    expect(conversations.some(row => row.id === 'worker-dispatched')).toBe(true);
    // The live job's server busy flag counts even before its Turn hydrates.
    expect(document.querySelector('.coordinator-conversations-live')?.textContent)
      .toBe('projectCoordination.running');

    // An ordinary project frame does not storm the full Worker inventory.
    projectPushHandlers.forEach(handler => handler({ channel: 'project', type: 'project.changed' }));
    await nextTask();
    expect(reads.workerConversations).toHaveBeenCalledTimes(2);
  } finally {
    window.dispatchEvent(new Event('pagehide'));
  }
});
