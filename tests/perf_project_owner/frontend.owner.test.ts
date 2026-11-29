// @vitest-environment jsdom
/** Synthetic, network-denied fixtures for the *mounted* classic project lead UI.
 * The retained presence bridge, its read join and its actual typed UI are real;
 * only unrelated router/group owners and the request boundary are substituted.
 * Counts below describe fixture requests, not production timings or latency.
 */
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import source from '../../frontend/src/runtime/sections/presence.js?raw';
import { createProjectCoordinationSurface } from '../../frontend/src/features/project-coordination-surface';
import { createSameTaskReadJoin } from '../../frontend/src/features/project-coordination-read-join';
import { createProjectConversationNavigation } from '../../frontend/src/features/project-conversation-navigation';
import { openProjectCoordination, type ProjectCoordinationPorts } from '../../frontend/src/features/project-coordination';

vi.mock('../../frontend/src/i18n', () => ({
  t: (key: string, params?: { n?: number }) => params?.n === undefined ? key : `${key}:${params.n}`,
}));

type Kind = 'coordination' | 'coordinatorProgress' | 'coordinatorReports';
function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: Error) => void;
  const promise = new Promise<T>((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}
// Only microtasks, not a host-speed assertion or a sleep. Every promised value is
// explicitly released by the test, including obsolete requests after abort.
async function drainMicrotasks() { for (let n = 0; n < 40; n++) await Promise.resolve(); }
const binding = (path: string, id: string, availability: 'available' | 'unbound' = 'available') => ({
  projectPath: path, conversationId: id, revision: availability === 'unbound' ? 0 : 1, availability,
  capabilities: { assign: false, sendMessage: false, steerSubagent: false },
});
const networkAttempts: string[] = [];
const cleanup: Array<() => void> = [];
const originalShowModal = Object.getOwnPropertyDescriptor(HTMLDialogElement.prototype, 'showModal');
const originalClose = Object.getOwnPropertyDescriptor(HTMLDialogElement.prototype, 'close');

beforeEach(() => {
  networkAttempts.length = 0;
  const deny = (kind: string) => (..._args: unknown[]) => {
    networkAttempts.push(kind); throw new Error(`External ${kind} is forbidden in this fixture`);
  };
  vi.stubGlobal('fetch', deny('fetch'));
  // Regular functions also throw when invoked with `new`.
  vi.stubGlobal('XMLHttpRequest', function () { networkAttempts.push('XMLHttpRequest'); throw new Error('XHR forbidden'); });
  vi.stubGlobal('WebSocket', function () { networkAttempts.push('WebSocket'); throw new Error('WebSocket forbidden'); });
  vi.stubGlobal('EventSource', function () { networkAttempts.push('EventSource'); throw new Error('EventSource forbidden'); });
  HTMLDialogElement.prototype.showModal = function () { this.open = true; };
  HTMLDialogElement.prototype.close = function () { this.open = false; this.dispatchEvent(new Event('close')); };
});
afterEach(() => {
  for (const dispose of cleanup.splice(0).reverse()) dispose();
  if (originalShowModal) Object.defineProperty(HTMLDialogElement.prototype, 'showModal', originalShowModal);
  else Reflect.deleteProperty(HTMLDialogElement.prototype, 'showModal');
  if (originalClose) Object.defineProperty(HTMLDialogElement.prototype, 'close', originalClose);
  else Reflect.deleteProperty(HTMLDialogElement.prototype, 'close');
  document.body.replaceChildren();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  expect(networkAttempts).toEqual([]);
});

/** Mount the actual retained adapter and two actual surfaces, as in the app.
 * The group and router owners are inert to keep their independent traffic out
 * of the count. Requests deliberately ignore abort so late delivery is tested.
 */
function mountPresence(initialPath = '/fixture/a') {
  document.body.innerHTML = '<div id="convList"></div><div id="presenceStrip"></div>';
  let path = initialPath;
  let activePath = initialPath;
  const runtime: Record<string, any> = {};
  const navigate = vi.fn();
  const create = vi.fn(() => Promise.resolve(binding(path, 'new-lead')));
  const subscriptions = new Set<() => void>();
  const requests: Array<{ kind: Kind; path: string; signal: AbortSignal; resolve(value: any): void; reject(error: Error): void }> = [];
  const request = (kind: Kind) => (requestPath: string, signal: AbortSignal) => {
    const pending = deferred<any>();
    requests.push({ kind, path: requestPath, signal, resolve: pending.resolve, reject: pending.reject });
    return pending.promise;
  };
  const api = new Proxy({ coordination: request('coordination'), coordinatorProgress: request('coordinatorProgress'),
    coordinatorReports: request('coordinatorReports'), createCoordinator: create }, {
    get(target, key) {
      if (key in target) return target[key as keyof typeof target];
      return () => { throw new Error(`Unexpected synthetic API call: ${String(key)}`); };
    },
  });
  const routerStub = `
    const conversations = [];
    const renderConversationList = () => {};
    const createGlobalRouterEntry = () => ({ refresh() {}, destroy() {}, home() { return ''; }, conversationId() { return ''; } });
    const createRouterWatchdogEntry = () => ({ refresh() {}, destroy() {}, location() { return ''; }, conversationId() { return ''; } });
  `;
  const added = vi.spyOn(window, 'addEventListener');
  new Function('runtimeScope', 'pushSubscribe', 'pushUnsubscribe', 'createProjectCoordinationSurface', 'createSameTaskReadJoin',
    'openProjectCoordinationWorkspace', 'getActiveConv', 'Api', 'getFolders', 'getActiveFolderId', 'loadConversation',
    '_projectConversationNavigation', 'createCoordinatorConversationGroups', routerStub + source)(
    runtime,
    (_channel: string, _id: string, cb: () => void) => subscriptions.add(cb),
    (_channel: string, _id: string, cb: () => void) => subscriptions.delete(cb),
    createProjectCoordinationSurface, createSameTaskReadJoin, vi.fn(async () => {}),
    () => activePath ? { id: 'fixture-human', projectPath: activePath } : null, { project: api },
    () => [{ id: 'fixture-folder', projectPaths: path ? [path] : [] }], () => 'fixture-folder', navigate,
    createProjectConversationNavigation(), () => ({ refresh() {}, destroy() {} }),
  );
  const pagehide = added.mock.calls.filter(call => call[0] === 'pagehide').map(call => call[1]);
  added.mockRestore();
  cleanup.push(() => {
    window.dispatchEvent(new Event('pagehide'));
    for (const listener of pagehide) window.removeEventListener('pagehide', listener);
    expect(subscriptions.size).toBe(0);
  });
  const calls = (kind: Kind, requestPath: string) => requests.filter(item => item.kind === kind && item.path === requestPath);
  const answer = (requestPath: string, id: string, index = 0, availability: 'available' | 'unbound' = 'available') => {
    calls('coordination', requestPath)[index].resolve(binding(requestPath, id, availability));
    calls('coordinatorProgress', requestPath)[index].resolve({ projectPath: requestPath, conversationId: id, bindingRevision: 1, board: null });
    calls('coordinatorReports', requestPath)[index].resolve(undefined);
  };
  return {
    requests, calls, answer, navigate, create, runtime,
    switchTo(next: string) { path = next; activePath = next; runtime.presenceRefresh(); },
    push() { for (const callback of [...subscriptions]) callback(); },
    row: () => document.querySelector<HTMLElement>('#projectCoordinatorEntry .coordination-leader'),
  };
}

it('empty directory makes no project request; binding paints a usable row before optional reads', async () => {
  const f = mountPresence('');
  expect(f.requests).toHaveLength(0);
  expect(f.row()?.textContent).toContain('projectCoordination.noDirectory');
  f.switchTo('/fixture/a');
  expect(f.row()?.getAttribute('aria-busy')).toBe('true');
  expect(f.requests.map(item => item.kind)).toEqual(['coordination', 'coordinatorProgress', 'coordinatorReports']);
  f.calls('coordination', '/fixture/a')[0].resolve(binding('/fixture/a', 'lead-a'));
  await drainMicrotasks();
  expect(f.row()?.dataset.coordinatorId).toBe('lead-a');
  expect(f.row()?.getAttribute('role')).toBe('button');
  expect(f.row()?.textContent).toContain('common.loading');
  f.row()!.click();
  expect(f.navigate).toHaveBeenCalledExactlyOnceWith('lead-a');
  expect(f.create).not.toHaveBeenCalled();
  f.calls('coordinatorProgress', '/fixture/a')[0].resolve({ projectPath: '/fixture/a', conversationId: 'lead-a', bindingRevision: 1, board: null });
  f.calls('coordinatorReports', '/fixture/a')[0].resolve(undefined);
  await drainMicrotasks();
  expect(f.row()?.textContent).toContain('projectCoordination.sidebarIdle');
  console.info('SYNTHETIC presence initial: 1 binding + 1 progress + 1 report for two surfaces; empty directory 0 reads');
});

it('fences out-of-order A after switching to B, even when the synthetic transport ignores abort', async () => {
  const f = mountPresence();
  expect(f.requests).toHaveLength(3);
  f.switchTo('/fixture/b');
  expect(f.requests).toHaveLength(6);
  expect(f.requests.filter(r => r.path === '/fixture/a').every(r => r.signal.aborted)).toBe(true);
  expect(f.row()?.getAttribute('aria-busy')).toBe('true');
  expect(f.row()?.dataset.coordinatorId).toBe('');
  f.answer('/fixture/b', 'lead-b');
  await drainMicrotasks();
  expect(f.row()?.dataset.coordinatorId).toBe('lead-b');
  f.answer('/fixture/a', 'stale-lead-a');
  await drainMicrotasks();
  expect(f.row()?.dataset.coordinatorId).toBe('lead-b');
  expect(f.row()?.textContent).not.toContain('stale-lead-a');
  f.row()!.click();
  expect(f.navigate).toHaveBeenCalledExactlyOnceWith('lead-b');
  console.info('SYNTHETIC switch A→B: 3 requests per distinct project; A aborted and released last');
});

it('starts fresh shared reads on each push frame and ignores every older result', async () => {
  const f = mountPresence();
  // A frame is newer evidence than an in-flight snapshot. Three frames start
  // three new generations; the two surfaces still share each generation.
  f.push(); f.push(); f.push();
  const kinds: Kind[] = ['coordination', 'coordinatorProgress', 'coordinatorReports'];
  for (const kind of kinds) {
    const calls = f.calls(kind, '/fixture/a');
    expect(calls).toHaveLength(4);
    expect(calls.slice(0, 3).every(call => call.signal.aborted)).toBe(true);
    expect(calls[3].signal.aborted).toBe(false);
  }
  f.answer('/fixture/a', 'newest-lead', 3);
  await drainMicrotasks();
  expect(f.row()?.dataset.coordinatorId).toBe('newest-lead');
  for (const index of [2, 1, 0]) f.answer('/fixture/a', `obsolete-${index}`, index);
  await drainMicrotasks();
  expect(f.row()?.dataset.coordinatorId).toBe('newest-lead');
  f.row()!.click();
  expect(f.navigate).toHaveBeenCalledExactlyOnceWith('newest-lead');
  const issued = f.requests.length;
  await drainMicrotasks();
  expect(f.requests).toHaveLength(issued);
  console.info('SYNTHETIC 3 frames: 4 generations × 3 shared reads; older ignored');
});

it('exposes failed binding promptly, does not spin on list refresh, and retries on explicit click', async () => {
  const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
  const f = mountPresence();
  f.calls('coordination', '/fixture/a')[0].reject(new Error('synthetic binding offline'));
  await drainMicrotasks();
  expect(document.querySelector('#projectCoordinatorEntry .coordination-read-error')).not.toBeNull();
  expect(f.row()?.getAttribute('aria-busy')).toBeNull();
  expect(f.row()?.dataset.coordinatorId).toBe('');
  f.runtime.presenceRefresh(); f.runtime.presenceRefresh();
  expect(f.calls('coordination', '/fixture/a')).toHaveLength(1);
  document.querySelector<HTMLButtonElement>('#projectCoordinatorEntry .coordination-read-error button')!.click();
  await drainMicrotasks();
  expect(f.calls('coordination', '/fixture/a')).toHaveLength(2);
  // Canvas and sidebar may retry at different times: the observable retry must
  // succeed, while old optional reads can remain unresolved/aborted.
  f.calls('coordination', '/fixture/a')[1].resolve(binding('/fixture/a', 'lead-recovered'));
  await drainMicrotasks();
  expect(f.row()?.dataset.coordinatorId).toBe('lead-recovered');
  expect(document.querySelector('#projectCoordinatorEntry .coordination-read-error')).toBeNull();
  expect(warn).toHaveBeenCalled();
  console.info('SYNTHETIC failed binding: 1 initial read, 0 list-refresh retries, 1 explicit retry');
});

it('does not treat a failed progress read as an empty board', async () => {
  const f = mountPresence();
  f.calls('coordination', '/fixture/a')[0].resolve(binding('/fixture/a', 'lead-a'));
  f.calls('coordinatorProgress', '/fixture/a')[0].reject(new Error('synthetic board offline'));
  f.calls('coordinatorReports', '/fixture/a')[0].resolve(undefined);
  await drainMicrotasks();
  expect(f.row()?.textContent).toContain('projectCoordination.boardUnavailable');
  expect(f.row()?.textContent).not.toContain('projectCoordination.sidebarIdle');
  f.row()!.click();
  expect(f.navigate).toHaveBeenCalledExactlyOnceWith('lead-a');
});

it('coalesces repeated Create clicks, surfaces failure, and retries only on a new click', async () => {
  const f = mountPresence();
  const first = deferred<ReturnType<typeof binding>>();
  f.create.mockImplementationOnce(() => first.promise);
  f.answer('/fixture/a', '', 0, 'unbound');
  await drainMicrotasks();
  const button = [...document.querySelectorAll<HTMLButtonElement>('#projectCoordinatorEntry button')]
    .find(item => item.textContent === 'projectCoordination.create')!;
  expect(button).toBeDefined();
  expect(f.create).not.toHaveBeenCalled();
  button.click(); button.click(); button.click();
  expect(f.create).toHaveBeenCalledTimes(1);
  expect(f.create).toHaveBeenCalledWith('/fixture/a', 'fixture-folder', 0);
  expect(button.disabled).toBe(true);
  first.reject(new Error('synthetic creation failure'));
  await drainMicrotasks();
  expect(document.querySelector('#projectCoordinatorEntry [role=alert]')?.textContent).toBe('synthetic creation failure');
  expect(button.disabled).toBe(false);
  expect(f.navigate).not.toHaveBeenCalled();
  button.click();
  await drainMicrotasks();
  expect(f.create).toHaveBeenCalledTimes(2);
  expect(f.navigate).toHaveBeenCalledExactlyOnceWith('new-lead');
  console.info('SYNTHETIC create: 3 pending clicks → 1 mutation; failure + explicit retry → 2 total');
});

it('dialog starts binding, board and assignment reads concurrently; failure stays distinct from empty', async () => {
  const b = deferred<any>(), board = deferred<any>(), list = deferred<any>();
  const path = '/fixture/dialog';
  const p: ProjectCoordinationPorts = {
    path, currentConversationId: 'human', currentPath: () => path,
    binding: vi.fn(() => b.promise), board: vi.fn(() => board.promise),
    dispatch: { list: vi.fn(() => list.promise) } as unknown as NonNullable<ProjectCoordinationPorts['dispatch']>,
    bind: vi.fn(), navigate: vi.fn(), openEvidence: vi.fn(),
  };
  const opening = openProjectCoordination(p);
  cleanup.push(() => document.querySelector<HTMLDialogElement>('dialog')?.close());
  expect(p.binding).toHaveBeenCalledTimes(1);
  expect(p.board).toHaveBeenCalledTimes(1);
  expect(p.dispatch!.list).toHaveBeenCalledTimes(1);
  expect(document.querySelector('dialog')?.getAttribute('aria-busy')).toBe('true');
  expect(document.body.textContent).toContain('projectCoordination.loading');
  b.resolve(binding(path, 'dialog-lead'));
  await drainMicrotasks();
  expect(document.body.textContent).toContain('projectCoordination.openCoordinator');
  expect(document.body.textContent).toContain('projectCoordination.loadingTasks');
  board.reject(new Error('synthetic board failure'));
  list.resolve({ assignments: [], olderCursor: null, newerCursor: null });
  await drainMicrotasks();
  expect(document.body.textContent).toContain('projectCoordination.boardUnavailable');
  expect(document.body.textContent).toContain('projectCoordination.openCoordinator');
  document.querySelector<HTMLDialogElement>('dialog')!.close();
  await opening;
  console.info('SYNTHETIC dialog initial: 1 binding + 1 board + 1 assignment read concurrently');
});

it('dialog does not render a late response after the project changes', async () => {
  const b = deferred<any>(), board = deferred<any>();
  let current = '/fixture/a';
  const p: ProjectCoordinationPorts = {
    path: '/fixture/a', currentConversationId: 'human', currentPath: () => current,
    binding: vi.fn(() => b.promise), board: vi.fn(() => board.promise),
    bind: vi.fn(), navigate: vi.fn(), openEvidence: vi.fn(),
  };
  const opening = openProjectCoordination(p);
  cleanup.push(() => document.querySelector<HTMLDialogElement>('dialog')?.close());
  current = '/fixture/b';
  b.resolve(binding('/fixture/a', 'stale-dialog-lead'));
  board.resolve({ active: [{ id: 'stale', title: 'Stale A task', status: 'active' }], recentOutcomes: [] });
  await opening;
  expect(document.querySelector('dialog')).toBeNull();
  expect(document.body.textContent).not.toContain('Stale A task');
  expect(p.navigate).not.toHaveBeenCalled();
});
