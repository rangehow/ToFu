// Synthetic transport faults against the real project surfaces and API transport.
// jsdom and the fetch boundary are mocks: these are NOT browser/HTTP/auth tests.
// No request leaves the process. Run with fault_vitest.config.mjs.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { createProjectCoordinationSurface } from '../../frontend/src/features/project-coordination-surface';
import { openProjectCoordination, type ProjectCoordinationPorts } from '../../frontend/src/features/project-coordination';
import { createProjectEndpoints } from '../../frontend/src/api/endpoint-registry/project';
import { createEndpointPorts } from '../../frontend/src/api/endpoint-registry/ports';
import { apiTransport } from '../../frontend/src/api/transport';

vi.mock('../../frontend/src/i18n', () => ({ t: (key: string) => key }));

type Call = {
  project: string; endpoint: string; signal?: AbortSignal;
  state: 'pending' | 'fulfilled' | 'failed' | 'aborted';
  resolve: (response: Response) => void; reject: (error: Error) => void;
};

class MockWire {
  calls: Call[] = [];
  ignoreAbortFor = '';
  fetch = (input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
    const url = new URL(String(input), 'http://synthetic.invalid');
    const endpoint = url.pathname.replace('/api/v4/project/', '');
    const project = url.searchParams.get('path') || '';
    return new Promise((resolve, reject) => {
      const call: Call = { project, endpoint, signal: init?.signal || undefined,
        state: 'pending', resolve, reject };
      this.calls.push(call);
      if (call.signal?.aborted && project !== this.ignoreAbortFor) {
        call.state = 'aborted'; reject(new DOMException('synthetic abort', 'AbortError')); return;
      }
      call.signal?.addEventListener('abort', () => {
        if (call.state !== 'pending' || project === this.ignoreAbortFor) return;
        call.state = 'aborted'; reject(new DOMException('synthetic abort', 'AbortError'));
      }, { once: true });
    });
  };
  find(project: string, endpoint: string) {
    const found = this.calls.find(call => call.project === project && call.endpoint === endpoint && call.state === 'pending');
    if (!found) throw new Error(`no pending ${project} ${endpoint}: ${JSON.stringify(this.summary())}`);
    return found;
  }
  pending(project: string) { return this.calls.filter(c => c.project === project && c.state === 'pending').map(c => c.endpoint).sort(); }
  summary() { return this.calls.map(({ project, endpoint, state }) => ({ project, endpoint, state })); }
  reply(project: string, endpoint: string, status = 200) {
    const call = this.find(project, endpoint);
    const leader = `leader-${project.slice(1)}`;
    let data: unknown;
    if (endpoint === 'coordination') data = { projectPath: project, conversationId: leader, revision: 1,
      availability: 'available', capabilities: { assign: false, sendMessage: false, steerSubagent: false } };
    else if (endpoint === 'coordination/progress') data = { projectPath: project, conversationId: leader, bindingRevision: 1, board: null };
    else if (endpoint === 'coordination/reports') data = { projectPath: project, conversationId: leader, bindingRevision: 1, unread: false, latest: null };
    else if (endpoint === 'coordination/assignments') data = { assignments: [], olderCursor: null, newerCursor: null };
    else if (endpoint === 'board') data = { active: [], recentOutcomes: [] };
    else throw new Error(`unexpected endpoint ${endpoint}`);
    call.state = 'fulfilled';
    call.resolve(new Response(JSON.stringify(status === 200 ? { meta: {}, data } : { error: 'synthetic failure' }),
      { status, headers: { 'Content-Type': 'application/json' } }));
  }
  drop(project: string, endpoint: string) {
    const call = this.find(project, endpoint); call.state = 'failed'; call.reject(new TypeError('synthetic disconnect'));
  }
  replyAll(project: string) {
    for (const endpoint of [...this.pending(project)]) this.reply(project, endpoint);
  }
}

let wire: MockWire;
let surface: ReturnType<typeof createProjectCoordinationSurface> | undefined;
let initial: Promise<void>;
let path = '/alpha';
let opened: string[];
let api: ReturnType<typeof createProjectEndpoints>;

beforeEach(() => {
  document.body.innerHTML = '<aside id="sidebar"></aside><main id="canvas"></main>';
  wire = new MockWire(); vi.stubGlobal('fetch', wire.fetch);
  api = createProjectEndpoints(createEndpointPorts(apiTransport, () => 'en'));
  opened = []; path = '/alpha'; surface = undefined;
  HTMLDialogElement.prototype.showModal = function () { this.open = true; };
  HTMLDialogElement.prototype.close = function () { this.open = false; this.dispatchEvent(new Event('close')); };
});
afterEach(() => { surface?.destroy(); vi.useRealTimers(); vi.unstubAllGlobals(); document.body.replaceChildren(); });

function mount() {
  surface = createProjectCoordinationSurface({
    sidebar: document.querySelector('#sidebar')!, canvas: document.querySelector('#canvas')!, mode: 'sidebar',
    sidebarPath: () => path,
    scope: () => ({ path, currentPath: () => path, currentConversationId: '', binding: api.coordination,
      board: api.board, bind: api.bindCoordinator, openEvidence: () => {}, navigate: id => opened.push(id),
      reports: { read: api.coordinatorReports, markRead: api.markCoordinatorReportRead },
      progress: { read: api.coordinatorProgress } }),
    details: () => {}, history: () => {}, create: () => {},
  });
  initial = surface.refresh();
  return surface;
}
function row() { return document.querySelector<HTMLElement>('#sidebar .coordination-leader')!; }
const pendingThree = ['coordination', 'coordination/progress', 'coordination/reports'];
async function painted(id: string) {
  await vi.waitFor(() => expect(row()?.dataset.coordinatorId).toBe(id));
}

describe('real surface and transport with a synthetic, in-process fetch boundary', () => {
  it('correlates visible loading and clickability with every outstanding read', async () => {
    mount();
    expect(wire.pending('/alpha')).toEqual(pendingThree);
    expect(row().getAttribute('aria-busy')).toBe('true');
    wire.reply('/alpha', 'coordination');
    await painted('leader-alpha');
    expect(row().getAttribute('aria-busy')).toBeNull();
    expect(row().getAttribute('role')).toBe('button');
    expect(row().querySelector('.coordination-leader-meta')?.textContent).toBe('common.loading');
    expect(wire.pending('/alpha')).toEqual(['coordination/progress', 'coordination/reports']);
    row().click(); expect(opened).toEqual(['leader-alpha']);
    wire.reply('/alpha', 'coordination/progress');
    await vi.waitFor(() => expect(wire.pending('/alpha')).toEqual(['coordination/reports']));
    expect(row().querySelector('.coordination-leader-meta')?.textContent).toBe('common.loading');
    wire.reply('/alpha', 'coordination/reports');
    await vi.waitFor(() => expect(row().querySelector('.coordination-leader-meta')?.textContent).not.toBe('common.loading'));
    expect(wire.pending('/alpha')).toEqual([]);
    console.log('mocked fetch: loading/pending 3 -> 2 -> 1 -> 0; binding enables navigation before optional reads');
  });

  it.each(['http500', 'disconnect'] as const)('shows %s, then recovers once on online', async fault => {
    mount();
    if (fault === 'http500') wire.reply('/alpha', 'coordination', 500);
    else wire.drop('/alpha', 'coordination');
    await vi.waitFor(() => expect(document.querySelector('.coordination-read-error')).not.toBeNull());
    // Initial failure cancels even still-pending optional reads.
    await vi.waitFor(() => expect(wire.pending('/alpha')).toEqual([]));
    expect(row().getAttribute('aria-busy')).toBeNull();
    const afterFailure = wire.calls.length;
    vi.useFakeTimers();
    await vi.advanceTimersByTimeAsync(60_000);
    expect(wire.calls).toHaveLength(afterFailure);
    vi.useRealTimers();
    window.dispatchEvent(new Event('online'));
    expect(wire.pending('/alpha')).toEqual(pendingThree);
    wire.replyAll('/alpha'); await painted('leader-alpha');
    await vi.waitFor(() => expect(document.querySelector('.coordination-read-error')).toBeNull());
    const count = wire.calls.length;
    window.dispatchEvent(new Event('online')); await surface!.refresh();
    expect(wire.calls).toHaveLength(count);
    expect(count).toBe(6);
    console.log(`mocked ${fault}: pending 0 after error; online caused exactly one three-read recovery`);
  });

  it('expires the real coordination deadline and cancels the in-process pending fetch', async () => {
    vi.useFakeTimers(); mount();
    wire.reply('/alpha', 'coordination/progress'); wire.reply('/alpha', 'coordination/reports');
    await vi.advanceTimersByTimeAsync(12_001);
    expect(wire.pending('/alpha')).toEqual([]);
    expect(wire.calls.find(c => c.endpoint === 'coordination')?.state).toBe('aborted');
    expect(row().getAttribute('aria-busy')).toBeNull();
    expect(document.querySelector('.coordination-read-error')?.textContent).toContain('err.k.timeout.chip');
    window.dispatchEvent(new Event('online'));
    expect(wire.pending('/alpha')).toEqual(pendingThree);
    wire.replyAll('/alpha'); await vi.waitFor(() => expect(row().dataset.coordinatorId).toBe('leader-alpha'));
    console.log('mocked pending fetch: production 12s deadline fired, abort observed, online retry succeeded');
  });

  it('joins repeated invalidations to one follow-up and cancels demand on destroy', async () => {
    const view = mount();
    void view.refresh(true); void view.refresh(true); void view.refresh(true);
    expect(wire.calls).toHaveLength(3);
    wire.replyAll('/alpha');
    await vi.waitFor(() => expect(wire.calls).toHaveLength(6));
    expect(wire.pending('/alpha')).toEqual(pendingThree);
    view.destroy(); surface = undefined;
    expect(wire.pending('/alpha')).toEqual([]);
    expect(wire.calls.slice(3).every(call => call.state === 'aborted')).toBe(true);
    window.dispatchEvent(new Event('online'));
    expect(wire.calls).toHaveLength(6);
    expect(document.querySelector('#sidebar')?.childElementCount).toBe(0);
    console.log('mocked fetch: three duplicate refreshes joined into one later triplet; teardown aborted it');
  });

  it.each(['success', 'failure'] as const)('fences a stale %s after project switching, even if fetch ignores abort', async outcome => {
    wire.ignoreAbortFor = '/alpha';
    const view = mount();
    path = '/beta'; const next = view.refresh();
    expect(wire.calls.filter(c => c.project === '/alpha').every(c => c.signal?.aborted)).toBe(true);
    expect(wire.pending('/beta')).toEqual(pendingThree);
    wire.replyAll('/beta'); await next; await painted('leader-beta');
    if (outcome === 'success') wire.replyAll('/alpha');
    else {
      wire.drop('/alpha', 'coordination');
      wire.reply('/alpha', 'coordination/progress'); wire.reply('/alpha', 'coordination/reports');
    }
    await initial; // The old generation has actually resumed, not merely received a mock reply.
    expect(wire.pending('/alpha')).toEqual([]);
    expect(row().dataset.coordinatorId).toBe('leader-beta');
    expect(document.querySelector('.coordination-read-error')).toBeNull();
    row().click(); expect(opened).toEqual(['leader-beta']);
    console.log(`mocked abort-ignoring stale ${outcome}: beta remained owner of the visible row`);
  });
});

function workspace() {
  let bindingFinished = false;
  const scope = { path: '/alpha', currentPath: () => '/alpha', currentConversationId: '',
    binding: async (project: string, signal?: AbortSignal) => {
      try { return await api.coordination(project, signal); }
      finally { bindingFinished = true; }
    }, board: api.board, bind: api.bindCoordinator,
    dispatch: { list: api.coordinationAssignments }, navigate: () => {}, openEvidence: () => {} } as ProjectCoordinationPorts;
  const run = openProjectCoordination(scope);
  return { run, bindingFinished: () => bindingFinished,
    dialog: document.querySelector<HTMLDialogElement>('.coordination-workspace')! };
}

describe('real project management workspace with synthetic fetch', () => {
  it('keeps its task loading state only while board/assignment reads remain pending', async () => {
    const { run, dialog } = workspace();
    expect(wire.pending('/alpha')).toEqual(['board', 'coordination', 'coordination/assignments']);
    expect(dialog.getAttribute('aria-busy')).toBe('true');
    wire.reply('/alpha', 'coordination');
    await vi.waitFor(() => expect(dialog.textContent).toContain('projectCoordination.loadingTasks'));
    expect(wire.pending('/alpha')).toEqual(['board', 'coordination/assignments']);
    expect(dialog.getAttribute('aria-busy')).toBe('true');
    wire.reply('/alpha', 'board', 500); wire.reply('/alpha', 'coordination/assignments');
    await vi.waitFor(() => expect(dialog.getAttribute('aria-busy')).toBeNull());
    expect(wire.pending('/alpha')).toEqual([]);
    expect(dialog.textContent).toContain('projectCoordination.boardUnavailable');
    dialog.close(); await run;
    console.log('mocked workspace: task loading while 2 reads pending; 500 board settled to explicit unavailable');
  });

  it('shows a failed binding before either already-started work read settles', async () => {
    const { run, dialog, bindingFinished } = workspace();
    wire.reply('/alpha', 'coordination', 500);
    // The historical fixture expected loading until both work reads settled.
    // Synchronize on the actual API promise and verify current early failure.
    await vi.waitFor(() => expect(bindingFinished()).toBe(true));
    await vi.waitFor(() => expect(dialog.textContent).toContain('projectCoordination.error'));
    expect(wire.pending('/alpha')).toEqual(['board', 'coordination/assignments']);
    expect(dialog.getAttribute('aria-busy')).toBeNull();
    wire.reply('/alpha', 'board'); wire.reply('/alpha', 'coordination/assignments');
    await vi.waitFor(() => expect(wire.pending('/alpha')).toEqual([]));
    expect(dialog.textContent).toContain('projectCoordination.error');
    expect(dialog.textContent).not.toContain('projectCoordination.openCoordinator');
    dialog.close(); await run;
    console.log('mocked workspace: binding 500 surfaced while 2 work requests were still pending');
  });
});
