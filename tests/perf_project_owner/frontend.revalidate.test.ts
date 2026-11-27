// Independent current-main checks, using the real surface, endpoint facade,
// transport and join with synthetic data. jsdom is not a browser, and fetch
// is an in-process controlled seam, not HTTP. Run only through the seccomp guard.
import { afterEach, expect, it, vi } from 'vitest';
import { createProjectCoordinationSurface } from '../../frontend/src/features/project-coordination-surface';
import { createSameTaskReadJoin } from '../../frontend/src/features/project-coordination-read-join';
import { createProjectEndpoints } from '../../frontend/src/api/endpoint-registry/project';
import { createEndpointPorts } from '../../frontend/src/api/endpoint-registry/ports';
import { apiTransport } from '../../frontend/src/api/transport';

vi.mock('../../frontend/src/i18n', () => ({ t: (key: string) => key }));

type Endpoint = 'coordination' | 'coordination/progress' | 'coordination/reports';
type Request = {
  path: string; endpoint: Endpoint; signal: AbortSignal;
  resolve(response: Response): void;
};
const endpointNames: Endpoint[] = ['coordination', 'coordination/progress', 'coordination/reports'];
const cleanup: Array<() => void> = [];
afterEach(() => {
  for (const dispose of cleanup.splice(0).reverse()) dispose();
  document.body.replaceChildren();
  vi.unstubAllGlobals(); vi.restoreAllMocks();
});

/** Requests ignore abort deliberately; late replies exercise the view fence. */
function mount() {
  document.body.innerHTML = '<aside id="sidebar"></aside><main id="canvas"></main>';
  let path = '/alpha';
  let wake: ((reason?: 'reconnect' | 'frame') => void) | undefined;
  const unsubscribe = vi.fn(() => { wake = undefined; });
  const opened: string[] = [], requests: Request[] = [];
  vi.stubGlobal('fetch', (input: RequestInfo | URL, init?: RequestInit) => {
    const url = new URL(String(input), 'http://synthetic.invalid');
    const endpoint = url.pathname.replace('/api/v4/project/', '') as Endpoint;
    if (!endpointNames.includes(endpoint) || init?.method !== 'GET' || !init.signal) {
      throw new Error(`unexpected synthetic request: ${url.pathname}`);
    }
    return new Promise<Response>(resolve => requests.push({
      path: url.searchParams.get('path') || '', endpoint, signal: init.signal!, resolve,
    }));
  });
  const api = createProjectEndpoints(createEndpointPorts(apiTransport, () => 'en'));
  const surface = createProjectCoordinationSurface({
    sidebar: document.querySelector('#sidebar')!, canvas: document.querySelector('#canvas')!, mode: 'sidebar',
    sidebarPath: () => path,
    scope: () => ({ path, currentPath: () => path, currentConversationId: '',
      binding: api.coordination, board: api.board, bind: api.bindCoordinator,
      progress: { read: api.coordinatorProgress },
      reports: { read: api.coordinatorReports, markRead: api.markCoordinatorReportRead },
      subscribe: callback => { wake = callback; return unsubscribe; },
      navigate: id => opened.push(id), openEvidence: () => {} }),
    details: () => {}, history: () => {}, create: () => {},
  });
  cleanup.push(() => surface.destroy());
  const call = (project: string, endpoint: Endpoint, index: number) => {
    const found = requests.filter(item => item.path === project && item.endpoint === endpoint)[index];
    if (!found) throw new Error(`missing synthetic request: ${project} ${endpoint} ${index}`);
    return found;
  };
  const reply = (project: string, endpoint: Endpoint, index: number, id: string, status = 200) => {
    let data: unknown;
    if (endpoint === 'coordination') data = { projectPath: project, conversationId: id, revision: 1,
      availability: 'available', capabilities: { assign: false, sendMessage: false, steerSubagent: false } };
    else if (endpoint === 'coordination/progress') data = { projectPath: project, conversationId: id, bindingRevision: 1, board: null };
    else data = { projectPath: project, conversationId: id, bindingRevision: 1, unread: false, latest: null };
    call(project, endpoint, index).resolve(new Response(JSON.stringify(status === 200
      ? { meta: {}, data } : { error: 'synthetic denied' }), { status, headers: { 'Content-Type': 'application/json' } }));
  };
  return {
    surface, requests, call, reply, opened, unsubscribe,
    row: () => document.querySelector<HTMLElement>('#sidebar .coordination-leader')!,
    select(next: string) { path = next; return surface.refresh(); },
    wake(reason: 'reconnect' | 'frame') { if (!wake) throw new Error('missing synthetic subscription'); wake(reason); },
    replyAll(project: string, index: number, id: string) {
      for (const endpoint of endpointNames) reply(project, endpoint, index, id);
    },
  };
}

it('pre-aborted demand neither starts a read nor cancels an already-shared live request', async () => {
  const join = createSameTaskReadJoin();
  const dead = new AbortController(), live = new AbortController();
  const reason = new DOMException('synthetic departed caller', 'AbortError');
  dead.abort(reason);
  let finish!: (value: string) => void;
  const read = vi.fn((_signal: AbortSignal) => new Promise<string>(resolve => { finish = resolve; }));
  await expect(join(['binding', '/alpha'], dead.signal, read, true)).rejects.toBe(reason);
  expect(read).not.toHaveBeenCalled();
  const active = join(['binding', '/alpha'], live.signal, read, true);
  await expect(join(['binding', '/alpha'], dead.signal, read, true)).rejects.toBe(reason);
  expect(read).toHaveBeenCalledTimes(1);
  expect(read.mock.calls[0][0].aborted).toBe(false);
  finish('synthetic binding');
  await expect(active).resolves.toBe('synthetic binding');
});

it('last departing caller aborts its shared request; a replacement cannot rejoin it', async () => {
  const join = createSameTaskReadJoin();
  const first = new AbortController(), second = new AbortController();
  const pending: Array<{ signal: AbortSignal; resolve(value: string): void }> = [];
  const read = vi.fn((signal: AbortSignal) => new Promise<string>(resolve => pending.push({ signal, resolve })));
  const one = join(['binding', '/alpha'], first.signal, read, true);
  const two = join(['binding', '/alpha'], second.signal, read, true);
  expect(read).toHaveBeenCalledTimes(1);
  first.abort(); await expect(one).rejects.toBe(first.signal.reason);
  expect(pending[0].signal.aborted).toBe(false);
  second.abort(); await expect(two).rejects.toBe(second.signal.reason);
  expect(pending[0].signal.aborted).toBe(true);
  const replacement = join(['binding', '/alpha'], undefined, read, true);
  expect(read).toHaveBeenCalledTimes(2);
  pending[0].resolve('obsolete'); pending[1].resolve('current');
  await expect(replacement).resolves.toBe('current');
});

it('fences both old A and B responses after switching A → B → A', async () => {
  const f = mount();
  const first = f.surface.refresh();
  const middle = f.select('/beta');
  const latest = f.select('/alpha');
  for (const endpoint of endpointNames) {
    expect(f.call('/alpha', endpoint, 0).signal.aborted).toBe(true);
    expect(f.call('/beta', endpoint, 0).signal.aborted).toBe(true);
    expect(f.call('/alpha', endpoint, 1).signal.aborted).toBe(false);
  }
  f.replyAll('/alpha', 1, 'current-alpha');
  await latest;
  expect(f.row().dataset.coordinatorId).toBe('current-alpha');
  f.replyAll('/beta', 0, 'obsolete-beta');
  f.replyAll('/alpha', 0, 'obsolete-alpha');
  await Promise.all([first, middle]);
  expect(f.row().dataset.coordinatorId).toBe('current-alpha');
  expect(document.querySelector('.coordination-read-error')).toBeNull();
  f.row().click(); expect(f.opened).toEqual(['current-alpha']);
});

it('fences the old read on reconnect and a later push frame, including a stale failure', async () => {
  vi.spyOn(console, 'warn').mockImplementation(() => {});
  const f = mount();
  const initial = f.surface.refresh();
  f.wake('reconnect');
  f.wake('frame');
  for (const endpoint of endpointNames) {
    expect(f.call('/alpha', endpoint, 0).signal.aborted).toBe(true);
    expect(f.call('/alpha', endpoint, 1).signal.aborted).toBe(true);
    expect(f.call('/alpha', endpoint, 2).signal.aborted).toBe(false);
  }
  f.replyAll('/alpha', 2, 'new-frame-lead');
  await vi.waitFor(() => expect(f.row().dataset.coordinatorId).toBe('new-frame-lead'));
  f.replyAll('/alpha', 0, 'old-lead');
  f.reply('/alpha', 'coordination', 1, 'ignored', 500);
  f.reply('/alpha', 'coordination/progress', 1, 'ignored');
  f.reply('/alpha', 'coordination/reports', 1, 'ignored');
  await initial;
  // Ensure the retired response handlers had a chance to run as well.
  for (let n = 0; n < 40; n++) await Promise.resolve();
  expect(f.row().dataset.coordinatorId).toBe('new-frame-lead');
  expect(f.surface.coordinatorId()).toBe('new-frame-lead');
  expect(document.querySelector('.coordination-read-error')).toBeNull();
  f.row().click(); expect(f.opened).toEqual(['new-frame-lead']);
  f.surface.destroy();
  expect(f.unsubscribe).toHaveBeenCalledOnce();
});

it('removes cached navigation on a 403 and permits an explicit successful retry', async () => {
  vi.spyOn(console, 'warn').mockImplementation(() => {});
  const f = mount();
  const initial = f.surface.refresh();
  f.replyAll('/alpha', 0, 'previous-lead'); await initial;
  expect(f.row().getAttribute('role')).toBe('button');
  const denied = f.surface.refresh(true);
  f.reply('/alpha', 'coordination', 1, 'ignored', 403);
  await denied;
  expect(f.row().dataset.coordinatorId).toBe('');
  expect(f.row().getAttribute('role')).toBeNull();
  expect(f.surface.coordinatorId()).toBe('');
  expect(document.querySelector('.coordination-read-error')).not.toBeNull();
  f.row().click(); expect(f.opened).toEqual([]);
  // Work responses from the denied generation arrive after the denial.
  f.reply('/alpha', 'coordination/progress', 1, 'previous-lead');
  f.reply('/alpha', 'coordination/reports', 1, 'previous-lead');
  document.querySelector<HTMLButtonElement>('.coordination-read-error button')!.click();
  f.replyAll('/alpha', 2, 'recovered-lead');
  await vi.waitFor(() => expect(f.row().dataset.coordinatorId).toBe('recovered-lead'));
  expect(document.querySelector('.coordination-read-error')).toBeNull();
  f.row().click(); expect(f.opened).toEqual(['recovered-lead']);
});
