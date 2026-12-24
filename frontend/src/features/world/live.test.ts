// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { CONVERSATION_CATALOG_REFRESH_DELAY_MS } from '../../conversation/application/conversation-catalog-revision-gate';
import stream from '../../../../tests/fixtures/office_facts/stream_v1.json';
import type { RouterOfficeFacts } from '../../api/router.generated';
import { createFactStore, type FactFrame } from './facts';
import { createWorldLive, type PushChannel, type PushFrame, type PushPort } from './live';
import { LEAD, PROJECT, REPORTER, memberRunning, reporterBusy, reporterIdle, teamPage } from './testing/recorded';

const reads: string[] = [];
const teamReads: Array<{ path: string; source: string }> = [];
let teamValue = teamPage(memberRunning, reporterBusy);
/** The office facts snapshot; by default an older server without GET /api/v4/router/office. */
const notFound = async (): Promise<RouterOfficeFacts> => { throw Object.assign(new Error('not found'), { status: 404 }); };
let officeSnapshot: () => Promise<RouterOfficeFacts> = notFound;
let officeReads = 0;
let routerProjectsPage: (() => Promise<{ projects: Array<Record<string, unknown>>; nextCursor: string | null }>) | null = null;
let coordinationSummaryReader: ((signal?: AbortSignal) => Promise<unknown>) | null = null;
let payrollReader: ((date?: string, signal?: AbortSignal) => Promise<unknown>) | null = null;
let payrollCalls = 0;
let activityReader: (() => Promise<unknown>) | null = null;
let activityCalls = 0;
let summaryCalls = 0;
let foldersCalls = 0;
let foldersReader: (() => Promise<Array<Record<string, unknown>>>) | null = null;
let conversationsCalls = 0;
let reportsReader: (() => Promise<unknown>) | null = null;
let coordinationCalls = 0;
let hidden = false;
Object.defineProperty(document, 'hidden', { configurable: true, get: () => hidden });

vi.mock('../../api/transport', () => ({ apiTransport: { request: vi.fn(), ApiError: Error } }));
vi.mock('../../api/endpoint-registry/ports', () => ({ createEndpointPorts: () => ({ get: vi.fn() }) }));
vi.mock('../../api/endpoint-registry/activity', () => ({
  createActivityEndpoints: () => ({
    background: () => {
      activityCalls += 1;
      return activityReader ? activityReader() : Promise.resolve({ swarms: [], backgroundCommands: [] });
    },
  }),
}));
vi.mock('../../api/endpoint-registry/conversations', () => ({
  createConversationsEndpoints: () => ({
    listPage: () => {
      conversationsCalls += 1;
      return Promise.resolve({ items: [] });
    },
  }),
}));
vi.mock('../../api/endpoint-registry/folders', () => ({
  createFoldersEndpoints: () => ({
    list: async () => {
      foldersCalls += 1;
      return foldersReader ? foldersReader() : [{ id: 'f', name: 'tofu', projectPath: PROJECT, projectPaths: [PROJECT] }];
    },
  }),
}));
vi.mock('../../api/endpoint-registry/project', () => ({
  createProjectEndpoints: () => ({
    globalRouter: async () => ({ availability: 'unbound' }),
    routerWatchdog: async () => ({ availability: 'unbound' }),
    routerProjects: () => routerProjectsPage ? routerProjectsPage() : Promise.reject(Object.assign(new Error('404'), { status: 404 })),
    coordinationSummary: (signal?: AbortSignal) => {
      summaryCalls += 1;
      return coordinationSummaryReader
        ? coordinationSummaryReader(signal)
        : Promise.reject(Object.assign(new Error('404'), { status: 404 }));
    },
    routerOfficePayroll: (date?: string, signal?: AbortSignal) => {
      payrollCalls += 1;
      return payrollReader
        ? payrollReader(date, signal)
        : Promise.reject(Object.assign(new Error('404'), { status: 404 }));
    },
    coordination: async () => { coordinationCalls += 1; return { availability: 'available', conversationId: LEAD }; },
    workerConversations: async (path: string) => { reads.push('team'); teamReads.push({ path, source: 'team' }); return teamValue; },
    coordinationAssignments: async (path: string, _command?: string, options?: { assignmentId?: string }) => {
      const source = options?.assignmentId ? `row:${options.assignmentId}` : 'assignments';
      reads.push(source); teamReads.push({ path, source }); return { assignments: [] };
    },
    routerOffice: () => { officeReads += 1; return officeSnapshot(); },
    coordinatorProgress: async (path: string) => { reads.push('progress'); teamReads.push({ path, source: 'progress' }); return null; },
    coordinatorReports: async (path: string) => {
      reads.push('reports'); teamReads.push({ path, source: 'reports' });
      return reportsReader ? reportsReader() : null;
    },
  }),
}));
vi.mock('../../api/conversation-sync.generated', () => ({
  conversationSyncApi: { snapshot: async (leadId: string) => { reads.push('questions'); teamReads.push({ path: leadId, source: 'questions' }); return { turns: [] }; } },
}));

function pushPort(initialConnected = true) {
  const handlers = new Map<PushChannel, Set<(frame: PushFrame) => void>>();
  const reconnects = new Set<() => void>();
  let isConnected = initialConnected;
  let subscribeCalls = 0;
  let reconnectCalls = 0;
  const port: PushPort = {
    subscribe(channel, handler) {
      subscribeCalls += 1;
      let set = handlers.get(channel);
      if (!set) { set = new Set(); handlers.set(channel, set); }
      set.add(handler);
      return () => { set!.delete(handler); };
    },
    connected: () => isConnected,
    onReconnect(listener) {
      reconnectCalls += 1;
      reconnects.add(listener);
      return () => { reconnects.delete(listener); };
    },
  };
  return {
    port,
    emit: (channel: PushChannel, frame: PushFrame) => {
      for (const handler of [...(handlers.get(channel) ?? [])]) handler(frame);
    },
    reconnect: () => { for (const fn of [...reconnects]) fn(); },
    setConnected: (next: boolean) => { isConnected = next; },
    get subscribeCalls() { return subscribeCalls; },
    get reconnectCalls() { return reconnectCalls; },
    activeSubscriptions: () => [...handlers.values()].reduce((sum, set) => sum + set.size, 0),
    activeReconnects: () => reconnects.size,
  };
}

async function started() {
  const push = pushPort();
  const live = createWorldLive(() => {}, push.port);
  await live.start();
  await vi.advanceTimersByTimeAsync(0);
  reads.length = 0;
  return { live, push };
}

describe('live office reads follow push hints, never a timer', () => {
  beforeEach(() => {
    vi.useFakeTimers(); reads.length = 0; teamReads.length = 0; hidden = false; teamValue = teamPage(memberRunning, reporterBusy);
    officeSnapshot = notFound; officeReads = 0; routerProjectsPage = null; coordinationSummaryReader = null;
    payrollReader = null; payrollCalls = 0; activityReader = null; activityCalls = 0;
    summaryCalls = 0; foldersCalls = 0; foldersReader = null; conversationsCalls = 0; reportsReader = null; coordinationCalls = 0;
    delete (globalThis as Record<string, unknown>).__tofuSharedBgActivity;
  });
  afterEach(() => {
    delete (globalThis as Record<string, unknown>).__tofuSharedBgActivity;
    vi.useRealTimers();
  });

  it('reads each source once at start and nothing more while no hint arrives', async () => {
    const live = createWorldLive(() => {}, pushPort().port);
    await live.start();
    await vi.advanceTimersByTimeAsync(60_000);
    expect(reads.sort()).toEqual(['assignments', 'progress', 'questions', 'reports', 'team']);
    // An older server without office facts is a supported fallback, not an
    // office failure: the derived reads above remain the source.
    expect(live.state.factsStatus).toBe('ready');
    expect(live.state.factsError).toBe('');
    live.stop();
  });

  it("coalesces a member's hints into one team read after the catalog delay", async () => {
    const { live, push } = await started();
    for (let index = 0; index < 20; index += 1) push.emit('notify', { type: 'conv_changed', convId: REPORTER });
    await vi.advanceTimersByTimeAsync(CONVERSATION_CATALOG_REFRESH_DELAY_MS - 1);
    expect(reads).toEqual([]);
    await vi.advanceTimersByTimeAsync(1);
    expect(reads).toEqual(['team']);
    live.stop();
  });

  it("re-reads the lead's team, board and report on the lead's hint, and one source on a project hint", async () => {
    const { live, push } = await started();
    push.emit('notify', { type: 'conv_changed', convId: LEAD });
    await vi.advanceTimersByTimeAsync(CONVERSATION_CATALOG_REFRESH_DELAY_MS);
    expect(reads.sort()).toEqual(['progress', 'questions', 'reports', 'team']);
    reads.length = 0;
    push.emit('project', { kind: 'coordinator_report', projectKey: `${PROJECT}/` });
    await vi.advanceTimersByTimeAsync(0);
    expect(reads).toEqual(['reports']);
    push.emit('project', { kind: 'integration', projectKey: PROJECT });
    push.emit('notify', { type: 'conv_changed', convId: 'conversation-of-nobody' });
    await vi.advanceTimersByTimeAsync(1000);
    expect(reads).toEqual(['reports']);
    live.stop();
  });

  it('reads the assignments only when a Worker attempt starts or ends', async () => {
    const { live, push } = await started();
    push.emit('notify', { type: 'conv_changed', convId: REPORTER });
    await vi.advanceTimersByTimeAsync(CONVERSATION_CATALOG_REFRESH_DELAY_MS);
    expect(reads).toEqual(['team']);
    teamValue = teamPage(memberRunning, reporterIdle);
    push.emit('notify', { type: 'conv_changed', convId: REPORTER });
    await vi.advanceTimersByTimeAsync(CONVERSATION_CATALOG_REFRESH_DELAY_MS);
    expect(reads).toEqual(['team', 'team', 'assignments']);
    live.stop();
  });

  it('with complete decision facts, reads no conversation snapshot per lead', async () => {
    officeSnapshot = async () => stream.snapshot as unknown as RouterOfficeFacts;
    const live = createWorldLive(() => {}, pushPort().port);
    await live.start();
    await vi.advanceTimersByTimeAsync(0);
    expect(live.state.facts?.coverage.decisions).toBe('complete');
    expect(reads).not.toContain('questions');
    expect(reads.sort()).toEqual(['assignments', 'progress', 'reports', 'team']);
    live.stop();
  });

  it('with office facts, a plain hint reads nothing and a finished Worker reads only its assignment row', async () => {
    officeSnapshot = async () => stream.snapshot as unknown as RouterOfficeFacts;
    const { live, push } = await started();
    expect(live.state.facts?.coverage.busy).toBe('complete');
    push.emit('notify', { type: 'conv_changed', convId: REPORTER });
    await vi.advanceTimersByTimeAsync(CONVERSATION_CATALOG_REFRESH_DELAY_MS);
    expect(reads).toEqual([]);
    const [busyCleared, resultSet] = stream.frames as unknown as FactFrame[];
    expect([busyCleared.fact, busyCleared.state, resultSet.source, resultSet.state]).toEqual(['busy', 'cleared', 'assignment_result', 'set']);
    push.emit('office', busyCleared as unknown as PushFrame);
    push.emit('office', resultSet as unknown as PushFrame);
    await vi.advanceTimersByTimeAsync(0);
    // One read in flight plus one re-read: the first may predate the result.
    expect(reads).toEqual([`row:${resultSet.assignmentId}`, `row:${resultSet.assignmentId}`]);
    expect(officeReads).toBe(1);
    live.stop();
  });

  it('re-reads the snapshot once after a lost frame and replays what it changed', async () => {
    officeSnapshot = async () => stream.snapshot as unknown as RouterOfficeFacts;
    const { live, push } = await started();
    const frames = stream.frames as unknown as FactFrame[];
    const later = createFactStore();
    later.reset(stream.snapshot as unknown as RouterOfficeFacts);
    for (const frame of frames.slice(0, 3)) later.apply(frame);
    officeSnapshot = async () => ({ ...(stream.snapshot as unknown as RouterOfficeFacts), seq: frames[2].seq,
      facts: [...later.view()!.facts.values()] } as RouterOfficeFacts);
    push.emit('office', frames[2] as unknown as PushFrame);
    await vi.advanceTimersByTimeAsync(0);
    expect(officeReads).toBe(2);
    expect(reads).toContain(`row:${frames[1].assignmentId}`);
    expect(live.state.facts?.facts.has(frames[1].key)).toBe(true);
    live.stop();
  });

  it('reads nothing while the tab is hidden and catches up once when it becomes visible', async () => {
    const { live, push } = await started();
    hidden = true;
    push.emit('notify', { type: 'conv_changed', convId: REPORTER });
    push.emit('project', { kind: 'coordinator_progress', projectKey: PROJECT });
    await vi.advanceTimersByTimeAsync(10_000);
    expect(reads).toEqual([]);
    hidden = false;
    document.dispatchEvent(new Event('visibilitychange'));
    await vi.advanceTimersByTimeAsync(0);
    expect(reads.sort()).toEqual(['assignments', 'progress', 'questions', 'reports', 'team']);
    live.stop();
  });

  it('matches facts by projectPath, refreshes team pages for unlisted busy workers, and clears stale assignments without assignmentId', async () => {
    officeSnapshot = async () => stream.snapshot as unknown as RouterOfficeFacts;
    const { live, push } = await started();
    // Seed a locally running assignment for a worker so busy:cleared without assignmentId settles it.
    live.state.teams[0].assignments.value = [{
      assignmentId: 'asgn-no-id-in-fact',
      request: { projectPath: PROJECT, coordinatorId: LEAD, recipientId: 'worker-brand-new', brief: 'Task', profile: { mode: 'project', tools: [], readPaths: [], writePaths: [] } },
      grantRevision: 1, revoked: false, canonicalDelivery: false,
      execution: { turnId: 't1', attemptId: 'a1', taskId: 'k1', status: 'running', resultRevision: 1, result: {} },
      review: null,
    }];
    const baseSeq = (stream.snapshot as unknown as RouterOfficeFacts).seq;
    // 1. Busy set carrying only projectPath (no coordinatorId) for an unlisted worker -> matches team via projectPath & refreshes team!
    push.emit('office', {
      type: 'office.fact', streamId: (stream.snapshot as unknown as RouterOfficeFacts).streamId, seq: baseSeq + 1,
      state: 'set', fact: 'busy', key: 'busy:worker-brand-new', conversationId: 'worker-brand-new', projectPath: `${PROJECT}/`,
    } as unknown as PushFrame);
    await vi.advanceTimersByTimeAsync(0);
    expect(reads).toContain('team');
    reads.length = 0;

    // 2. Busy set with neither coordinatorId nor projectPath for a completely unlisted worker -> refreshes team pages instead of dropping!
    push.emit('office', {
      type: 'office.fact', streamId: (stream.snapshot as unknown as RouterOfficeFacts).streamId, seq: baseSeq + 2,
      state: 'set', fact: 'busy', key: 'busy:worker-unplaced', conversationId: 'worker-unplaced',
    } as unknown as PushFrame);
    await vi.advanceTimersByTimeAsync(0);
    expect(reads).toContain('team');
    reads.length = 0;

    // 3. Busy cleared without assignmentId -> reads the matching running assignment row to settle it immediately!
    push.emit('office', {
      type: 'office.fact', streamId: (stream.snapshot as unknown as RouterOfficeFacts).streamId, seq: baseSeq + 3,
      state: 'cleared', fact: 'busy', key: 'busy:worker-brand-new', conversationId: 'worker-brand-new', projectPath: PROJECT,
    } as unknown as PushFrame);
    await vi.advanceTimersByTimeAsync(0);
    expect(reads).toContain('row:asgn-no-id-in-fact');
    live.stop();
  });

  it('flushes pending coalesced hint timers on reconnect so stale timers do not double-read', async () => {
    const { live, push } = await started();
    push.emit('notify', { type: 'conv_changed', convId: REPORTER });
    // Before the coalesced hint timer fires, a push reconnect occurs.
    push.reconnect();
    await vi.advanceTimersByTimeAsync(0);
    const readsAfterReconnect = reads.length;
    expect(readsAfterReconnect).toBeGreaterThan(0);
    // Advancing past CONVERSATION_CATALOG_REFRESH_DELAY_MS must NOT fire the cancelled pre-reconnect hint timer.
    await vi.advanceTimersByTimeAsync(CONVERSATION_CATALOG_REFRESH_DELAY_MS + 100);
    expect(reads.length).toBe(readsAfterReconnect);
    live.stop();
  });

  it('uses batched routerProjects to avoid N+1 coordination and idle per-team reads, hydrating on ensureTeamDetails', async () => {
    officeSnapshot = async () => ({
      ...(stream.snapshot as unknown as RouterOfficeFacts),
      facts: [],
    });
    routerProjectsPage = async () => ({
      projects: [{
        projectPath: PROJECT,
        coordinatorConversationId: LEAD,
        bindingRevision: 1,
        availability: 'available',
        activeWorkers: 0,
        activeRequests: 0,
        lastReport: null,
        boardRevision: 0,
        openCommitments: 0,
        openQuestions: 0,
      }],
      nextCursor: null,
    });
    const live = createWorldLive(() => {}, pushPort().port);
    await live.start();
    await vi.advanceTimersByTimeAsync(0);
    // Zero per-folder /coordination calls and zero eager reads for idle project!
    expect(coordinationCalls).toBe(0);
    expect(reads).toEqual([]);
    expect(live.state.teams).toHaveLength(1);
    expect(live.state.teams[0].leadId).toBe(LEAD);

    // Opening the team's brief hydrates its deferred details on demand.
    live.ensureTeamDetails?.(PROJECT);
    await vi.advanceTimersByTimeAsync(0);
    expect(reads.sort()).toEqual(['assignments', 'progress', 'reports', 'team']);
    live.stop();
  });

  it('starts initial readPayroll only after discover settles and skips it when stopped mid-discovery', async () => {
    let resolveSummary!: (value: unknown) => void;
    coordinationSummaryReader = () => new Promise((resolve) => { resolveSummary = resolve; });
    payrollReader = async () => ({ contract: 'tofu.office-payroll/v1', date: '2026-12-17', company: { costCny: 0 }, departments: [] });

    const live = createWorldLive(() => {}, pushPort().port);
    const startPromise = live.start();
    await Promise.resolve();
    expect(payrollCalls).toBe(0);

    resolveSummary({ router: null, watchdog: null, projects: [] });
    await startPromise;
    expect(payrollCalls).toBe(1);
    live.stop();

    // If stopped before discover settles, readPayroll must not fire afterward.
    payrollCalls = 0;
    let resolveSecond!: (value: unknown) => void;
    coordinationSummaryReader = () => new Promise((resolve) => { resolveSecond = resolve; });
    const live2 = createWorldLive(() => {}, pushPort().port);
    const start2 = live2.start();
    await Promise.resolve();
    expect(payrollCalls).toBe(0);
    live2.stop();
    resolveSecond({ router: null, watchdog: null, projects: [] });
    await start2;
    expect(payrollCalls).toBe(0);

    // An explicit readPayroll() (e.g. opening the payroll drawer) mid-discovery is not duplicated when discover settles.
    let resolveThird!: (value: unknown) => void;
    let resolvePayroll!: (value: unknown) => void;
    coordinationSummaryReader = () => new Promise((resolve) => { resolveThird = resolve; });
    payrollReader = () => new Promise((resolve) => { resolvePayroll = resolve; });
    const live3 = createWorldLive(() => {}, pushPort().port);
    const start3 = live3.start();
    await Promise.resolve();
    live3.readPayroll?.();
    expect(payrollCalls).toBe(1);
    resolveThird({ router: null, watchdog: null, projects: [] });
    await start3;
    resolvePayroll({ contract: 'tofu.office-payroll/v1', date: '2026-12-17', company: { costCny: 1 }, departments: [] });
    await Promise.resolve();
    await Promise.resolve();
    expect(payrollCalls).toBe(1);
    live3.stop();
  });

  it('parks and resumes with 0 fetches when push stays connected and no events arrive, without leaking timers or listeners', async () => {
    officeSnapshot = async () => stream.snapshot as unknown as RouterOfficeFacts;
    payrollReader = async () => ({ contract: 'tofu.office-payroll/v1', date: '2026-12-17', company: { costCny: 2 }, departments: [] });
    const push = pushPort(true);
    const firstChange = vi.fn();
    const live = createWorldLive(firstChange, push.port);
    await live.start();
    await vi.advanceTimersByTimeAsync(0);

    const bus = (globalThis as Record<string, unknown>).__tofuSharedBgActivity as { liveOwners: number };
    expect(bus.liveOwners).toBe(1);
    const snapshotCounts = () => ({
      reads: [...reads], officeReads, summaryCalls, foldersCalls, activityCalls, payrollCalls, conversationsCalls,
    });
    const before = snapshotCounts();
    const initialSubs = push.subscribeCalls;
    const initialReconnects = push.reconnectCalls;

    live.park!();
    expect(bus.liveOwners).toBe(0);
    expect(vi.getTimerCount()).toBe(0);
    firstChange.mockClear();

    // Unrelated events or tab wake while parked emit nothing and perform zero fetches.
    push.emit('project', { kind: 'integration', projectKey: PROJECT });
    document.dispatchEvent(new Event('visibilitychange'));
    await vi.advanceTimersByTimeAsync(10_000);
    expect(firstChange).not.toHaveBeenCalled();
    expect(snapshotCounts()).toEqual(before);

    // Resuming delivers retained state immediately to the new listener with zero fetches and zero duplicate subscriptions.
    const secondChange = vi.fn();
    live.resume!(secondChange);
    expect(secondChange).toHaveBeenCalledTimes(1);
    expect(firstChange).not.toHaveBeenCalled();
    expect(live.state.teams).toHaveLength(1);
    expect(live.state.payroll?.company.costCny).toBe(2);
    expect(bus.liveOwners).toBe(1);
    await vi.advanceTimersByTimeAsync(0);
    expect(snapshotCounts()).toEqual(before);
    expect(push.subscribeCalls).toBe(initialSubs);
    expect(push.reconnectCalls).toBe(initialReconnects);

    // Repeated park/resume via start() also stays at 0 fetches and 0 duplicate listeners.
    live.park!();
    await live.start();
    expect(secondChange).toHaveBeenCalledTimes(2);
    expect(snapshotCounts()).toEqual(before);
    expect(push.subscribeCalls).toBe(initialSubs);
    expect(push.reconnectCalls).toBe(initialReconnects);

    live.park!();
    live.stop();
    expect(bus.liveOwners).toBe(0);
    expect(push.activeSubscriptions()).toBe(0);
    expect(push.activeReconnects()).toBe(0);
    live.resume!(vi.fn());
    expect(snapshotCounts()).toEqual(before);
  });

  it('tracks push events as dirty flags while parked (0 fetches) and re-fetches only the dirtied slice on resume', async () => {
    officeSnapshot = async () => stream.snapshot as unknown as RouterOfficeFacts;
    payrollReader = async () => ({ contract: 'tofu.office-payroll/v1', date: '2026-12-17', company: { costCny: 0 }, departments: [] });
    const push = pushPort(true);
    const live = createWorldLive(() => {}, push.port);
    await live.start();
    await vi.advanceTimersByTimeAsync(0);
    reads.length = 0;

    // 1. project coordinator_progress -> only progress re-fetches on resume.
    const office0 = officeReads;
    const summary0 = summaryCalls;
    const activity0 = activityCalls;
    const payroll0 = payrollCalls;
    live.park!();
    push.emit('project', { kind: 'coordinator_progress', projectKey: `${PROJECT}/` });
    await vi.advanceTimersByTimeAsync(CONVERSATION_CATALOG_REFRESH_DELAY_MS + 1000);
    expect(reads).toEqual([]);
    expect([officeReads, summaryCalls, activityCalls, payrollCalls]).toEqual([office0, summary0, activity0, payroll0]);
    live.resume!(() => {});
    await vi.advanceTimersByTimeAsync(0);
    expect(reads).toEqual(['progress']);
    expect([officeReads, summaryCalls, activityCalls, payrollCalls]).toEqual([office0, summary0, activity0, payroll0]);
    reads.length = 0;

    // 2. project lead_deliverable -> only payroll re-fetches on resume.
    live.park!();
    push.emit('project', { kind: 'lead_deliverable', conversationId: LEAD, projectKey: PROJECT });
    await vi.advanceTimersByTimeAsync(CONVERSATION_CATALOG_REFRESH_DELAY_MS + 1000);
    expect(payrollCalls).toBe(payroll0);
    live.resume!(() => {});
    await vi.advanceTimersByTimeAsync(0);
    expect(payrollCalls).toBe(payroll0 + 1);
    expect(activityCalls).toBe(activity0);
    expect(officeReads).toBe(office0);
    expect(summaryCalls).toBe(summary0);
    expect(reads).toEqual([]);

    // 3. notify conv_changed (with complete office facts replacing hints) -> only activity & payroll re-fetch.
    live.park!();
    push.emit('notify', { type: 'conv_changed', convId: REPORTER });
    expect(vi.getTimerCount()).toBe(0);
    await vi.advanceTimersByTimeAsync(CONVERSATION_CATALOG_REFRESH_DELAY_MS + 1000);
    expect(activityCalls).toBe(activity0);
    expect(payrollCalls).toBe(payroll0 + 1);
    live.resume!(() => {});
    await vi.advanceTimersByTimeAsync(0);
    expect(activityCalls).toBe(activity0 + 1);
    expect(payrollCalls).toBe(payroll0 + 2);
    expect(officeReads).toBe(office0);
    expect(reads).toEqual([]);

    // 4. In-order office.fact updates state.facts in memory without re-fetching office snapshot; only its slice fetches.
    const baseSeq = (stream.snapshot as unknown as RouterOfficeFacts).seq;
    const streamId = (stream.snapshot as unknown as RouterOfficeFacts).streamId;
    live.park!();
    push.emit('office', {
      type: 'office.fact', streamId, seq: baseSeq + 1, state: 'set', fact: 'board',
      key: `board:${PROJECT}`, conversationId: LEAD, projectPath: PROJECT, revision: 9,
    } as unknown as PushFrame);
    await vi.advanceTimersByTimeAsync(0);
    expect(reads).toEqual([]);
    expect(officeReads).toBe(office0);
    expect(live.state.facts?.facts.has(`board:${PROJECT}`)).toBe(true);
    live.resume!(() => {});
    await vi.advanceTimersByTimeAsync(0);
    expect(reads).toEqual(['progress']);
    expect(officeReads).toBe(office0);
    reads.length = 0;

    // 5. Skipped office.fact sequence gap while parked triggers only facts resnapshot on resume (not while parked).
    live.park!();
    push.emit('office', {
      type: 'office.fact', streamId, seq: baseSeq + 5, state: 'set', fact: 'board',
      key: `board:${PROJECT}`, conversationId: LEAD, projectPath: PROJECT, revision: 12,
    } as unknown as PushFrame);
    await vi.advanceTimersByTimeAsync(0);
    expect(officeReads).toBe(office0);
    live.resume!(() => {});
    await vi.advanceTimersByTimeAsync(0);
    expect(officeReads).toBe(office0 + 1);

    // 6. Pending coalesced hint timer cancelled on park is preserved as dirty and fetched on resume.
    push.emit('notify', { type: 'conv_changed', convId: REPORTER });
    expect(vi.getTimerCount()).toBeGreaterThan(0);
    const activityBeforePending = activityCalls;
    const payrollBeforePending = payrollCalls;
    live.park!();
    expect(vi.getTimerCount()).toBe(0);
    await vi.advanceTimersByTimeAsync(CONVERSATION_CATALOG_REFRESH_DELAY_MS + 1000);
    expect(activityCalls).toBe(activityBeforePending);
    expect(payrollCalls).toBe(payrollBeforePending);
    live.resume!(() => {});
    await vi.advanceTimersByTimeAsync(0);
    expect(activityCalls).toBe(activityBeforePending + 1);
    expect(payrollCalls).toBe(payrollBeforePending + 1);

    // 7. Failed dirty-slice refresh keeps dirty flag set for the next resume (retryable 500).
    let failReports = true;
    reportsReader = () => failReports ? Promise.reject(Object.assign(new Error('boom'), { status: 500 })) : Promise.resolve(null);
    reads.length = 0;
    live.park!();
    push.emit('project', { kind: 'coordinator_report', projectKey: PROJECT });
    live.resume!(() => {});
    await vi.advanceTimersByTimeAsync(0);
    expect(reads).toEqual(['reports']);
    reads.length = 0;
    failReports = false;
    live.park!();
    live.resume!(() => {});
    await vi.advanceTimersByTimeAsync(0);
    expect(reads).toEqual(['reports']);

    live.stop();
  });

  it('triggers a full refresh on resume after onReconnect while parked or when push is disconnected at park or resume', async () => {
    officeSnapshot = async () => stream.snapshot as unknown as RouterOfficeFacts;
    payrollReader = async () => ({ contract: 'tofu.office-payroll/v1', date: '2026-12-17', company: { costCny: 1 }, departments: [] });
    const push = pushPort(true);
    const live = createWorldLive(() => {}, push.port);
    await live.start();
    await vi.advanceTimersByTimeAsync(0);
    reads.length = 0;

    // 1. onReconnect while parked: 0 fetches while parked, full refresh on resume.
    const office0 = officeReads;
    const activity0 = activityCalls;
    const payroll0 = payrollCalls;
    live.park!();
    push.reconnect();
    await vi.advanceTimersByTimeAsync(0);
    expect(reads).toEqual([]);
    expect([officeReads, activityCalls, payrollCalls]).toEqual([office0, activity0, payroll0]);
    live.resume!(() => {});
    await vi.advanceTimersByTimeAsync(0);
    expect(officeReads).toBe(office0 + 1);
    expect(activityCalls).toBe(activity0 + 1);
    expect(payrollCalls).toBe(payroll0 + 1);
    expect(reads.sort()).toEqual(['assignments', 'progress', 'reports', 'team']);

    // 2. Disconnected at resume time -> full refresh.
    reads.length = 0;
    live.park!();
    push.setConnected(false);
    live.resume!(() => {});
    await vi.advanceTimersByTimeAsync(0);
    expect(officeReads).toBe(office0 + 2);
    expect(activityCalls).toBe(activity0 + 2);
    expect(payrollCalls).toBe(payroll0 + 2);

    // 3. Disconnected at park time (even if connected again without onReconnect, e.g. first connect) -> full refresh.
    reads.length = 0;
    live.park!();
    push.setConnected(true);
    live.resume!(() => {});
    await vi.advanceTimersByTimeAsync(0);
    expect(officeReads).toBe(office0 + 3);
    expect(activityCalls).toBe(activity0 + 3);
    expect(payrollCalls).toBe(payroll0 + 3);

    live.stop();
  });

  it('defers post-discovery initial readPayroll when parked mid-discovery and runs it on resume', async () => {
    let resolveSummary!: (value: unknown) => void;
    coordinationSummaryReader = () => new Promise(resolve => { resolveSummary = resolve; });
    payrollReader = async () => ({ contract: 'tofu.office-payroll/v1', date: '2026-12-17', company: { costCny: 0 }, departments: [] });
    const push = pushPort(true);
    const live = createWorldLive(() => {}, push.port);
    const startPromise = live.start();
    await Promise.resolve();

    live.park!();
    resolveSummary({ router: null, watchdog: null, projects: [] });
    await startPromise;
    expect(payrollCalls).toBe(0);

    live.resume!(() => {});
    await vi.advanceTimersByTimeAsync(0);
    expect(payrollCalls).toBe(1);
    live.stop();
  });

  it('recovers idle summary-seeded teams via one summary request in place while refreshing hydrated slots only', async () => {
    officeSnapshot = async () => ({ ...(stream.snapshot as unknown as RouterOfficeFacts), facts: [] });
    const projects = ['/proj/1', '/proj/2', '/proj/3'];
    foldersReader = async () => projects.map((projectPath, index) => ({
      id: `f-${index + 1}`, name: `proj-${index + 1}`, order: index, projectPath, projectPaths: [projectPath],
    }));
    let version = 1;
    let failSummary = false;
    const makeSummary = (ver: number) => ({
      router: null,
      watchdog: null,
      projects: projects.map((projectPath, index) => ({
        kind: 'project' as const,
        projectPath,
        conversationId: `lead-${index + 1}`,
        bindingRevision: 1,
        availability: 'available' as const,
        busy: false,
        activeWorkers: 0,
        deskStatuses: [],
        trophies: [],
        latestReport: {
          turnId: `sum-${index + 1}-${ver}`,
          ordinal: ver,
          title: `Summary ${index + 1} v${ver}`,
          kind: 'progress' as const,
          createdAt: ver * 100,
          unread: ver > 1,
        },
        progress: {
          board: { revision: ver, updatedAt: ver * 100, summary: `Board ${index + 1} v${ver}`, tasks: [] },
        },
        openQuestionsCount: 0,
        openQuestions: [],
      })),
    });
    coordinationSummaryReader = async () => {
      if (failSummary) throw Object.assign(new Error('unavailable'), { status: 500 });
      return makeSummary(version);
    };

    const push = pushPort(true);
    const live = createWorldLive(() => {}, push.port);
    await live.start();
    await vi.advanceTimersByTimeAsync(0);

    expect(summaryCalls).toBe(1);
    expect(teamReads).toEqual([]);
    expect(live.state.teams).toHaveLength(3);
    const [team1, team2, team3] = live.state.teams;
    expect(team2.reports.summaryOnly).toBe(true);
    expect(team2.reports.value?.latest?.title).toBe('Summary 2 v1');

    // 1. resume() after onReconnect while parked -> 1 summary request, 0 per-team GETs, in-place update.
    version = 2;
    let summaryBefore = summaryCalls;
    live.park!();
    push.reconnect();
    live.resume!(() => {});
    await vi.advanceTimersByTimeAsync(0);
    expect(summaryCalls).toBe(summaryBefore + 1);
    expect(teamReads).toEqual([]);
    expect(live.state.teams).toEqual([team1, team2, team3]);
    expect(team1.reports.value?.latest?.title).toBe('Summary 1 v2');
    expect(team2.progress.value?.board?.summary).toBe('Board 2 v2');
    expect(team3.reports.value?.latest?.title).toBe('Summary 3 v2');

    // 2. resume() with hadMissed -> 1 summary request, 0 per-team GETs, in-place update.
    version = 3;
    summaryBefore = summaryCalls;
    hidden = true;
    push.emit('project', { kind: 'coordinator_progress', projectKey: '/proj/2' });
    live.park!();
    hidden = false;
    live.resume!(() => {});
    await vi.advanceTimersByTimeAsync(0);
    expect(summaryCalls).toBe(summaryBefore + 1);
    expect(teamReads).toEqual([]);
    expect(team2.reports.value?.latest?.title).toBe('Summary 2 v3');
    expect(team3.reports.summaryOnly).toBe(true);

    // 3. onVisibility after missed event -> 1 summary request, 0 per-team GETs, in-place update.
    version = 4;
    summaryBefore = summaryCalls;
    hidden = true;
    push.emit('project', { kind: 'coordinator_report', projectKey: '/proj/3' });
    hidden = false;
    document.dispatchEvent(new Event('visibilitychange'));
    await vi.advanceTimersByTimeAsync(0);
    expect(summaryCalls).toBe(summaryBefore + 1);
    expect(teamReads).toEqual([]);
    expect(team3.reports.value?.latest?.title).toBe('Summary 3 v4');

    // 4. Hydrate team 1 via ensureTeamDetails; active onReconnect refreshes team 1 only, preserves hydrated slot, and updates teams 2 & 3 via summary.
    reportsReader = async () => ({
      projectPath: '/proj/1',
      conversationId: 'lead-1',
      bindingRevision: 1,
      unread: true,
      latest: { turnId: 'full-1', ordinal: 10, title: 'Full report 1', kind: 'progress', createdAt: 999, content: 'full body' },
    });
    live.ensureTeamDetails?.('/proj/1');
    await vi.advanceTimersByTimeAsync(0);
    expect(team1.reports.summaryOnly).toBe(false);
    expect(team1.reports.value?.latest?.content).toBe('full body');

    teamReads.length = 0;
    version = 5;
    summaryBefore = summaryCalls;
    push.reconnect();
    await vi.advanceTimersByTimeAsync(0);
    expect(summaryCalls).toBe(summaryBefore + 1);
    expect(teamReads.filter(r => r.path !== '/proj/1')).toEqual([]);
    expect(teamReads.map(r => r.source).sort()).toEqual(['assignments', 'progress', 'reports', 'team']);
    expect(team1.reports.summaryOnly).toBe(false);
    expect(team1.reports.value?.latest?.content).toBe('full body');
    expect(team2.reports.value?.latest?.title).toBe('Summary 2 v5');
    expect(team3.reports.value?.latest?.title).toBe('Summary 3 v5');

    // 5. Deduplicates discovery with summaryDirty on resume() and keeps partially hydrated slots intact.
    push.emit('project', { kind: 'coordinator_report', projectKey: '/proj/2' });
    await vi.advanceTimersByTimeAsync(0);
    expect(team2.reports.summaryOnly).toBe(false);
    failSummary = true;
    push.reconnect();
    await vi.advanceTimersByTimeAsync(0);
    failSummary = false;

    teamReads.length = 0;
    version = 6;
    summaryBefore = summaryCalls;
    live.park!();
    push.reconnect();
    live.resume!(() => {});
    await vi.advanceTimersByTimeAsync(0);
    expect(summaryCalls).toBe(summaryBefore + 1);
    expect(teamReads.filter(r => r.path === '/proj/1').map(r => r.source).sort()).toEqual(['assignments', 'progress', 'reports', 'team']);
    expect(teamReads.filter(r => r.path === '/proj/2').map(r => r.source)).toEqual(['reports']);
    expect(teamReads.filter(r => r.path === '/proj/3')).toEqual([]);
    expect(team2.reports.summaryOnly).toBe(false);
    expect(team2.reports.value?.latest?.content).toBe('full body');
    expect(team2.progress.summaryOnly).toBe(true);
    expect(team2.progress.value?.board?.summary).toBe('Board 2 v6');
    expect(team3.reports.value?.latest?.title).toBe('Summary 3 v6');

    live.stop();
  });

  it('refreshes legacy routerProjects initial and hydrated slots on recovery without duplicate fetches', async () => {
    officeSnapshot = async () => ({ ...(stream.snapshot as unknown as RouterOfficeFacts), facts: [] });
    routerProjectsPage = async () => ({
      projects: [{
        projectPath: PROJECT,
        coordinatorConversationId: LEAD,
        bindingRevision: 1,
        availability: 'available',
        activeWorkers: 0,
        activeRequests: 0,
        lastReport: { turnId: 'r1', title: 'Initial', kind: 'progress', createdAt: 1, unread: true },
        boardRevision: 0,
        openCommitments: 0,
        openQuestions: 0,
      }],
      nextCursor: null,
    });
    const push = pushPort(true);
    const live = createWorldLive(() => {}, push.port);
    await live.start();
    await vi.advanceTimersByTimeAsync(0);
    expect(reads).toEqual(['reports']);

    push.emit('project', { kind: 'coordinator_progress', projectKey: PROJECT });
    await vi.advanceTimersByTimeAsync(0);
    expect(reads).toEqual(['reports', 'progress']);

    reads.length = 0;
    const summaryBefore = summaryCalls;
    push.reconnect();
    await vi.advanceTimersByTimeAsync(0);
    expect(reads.sort()).toEqual(['progress', 'reports']);
    expect(summaryCalls).toBe(summaryBefore);
    live.stop();
  });
});
