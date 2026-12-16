// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { CoordinationSummary } from '../../api/endpoint-registry/project';
import type { RouterOfficeFacts } from '../../api/router.generated';
import { writeLiveRuntimeBinding } from '../../feature-registry';
import { createWorldLive, type PushChannel, type PushFrame, type PushPort } from './live';
import { projectOffice, type TeamInput } from './model';

interface CallLog {
  coordinationSummary: number;
  globalRouter: number;
  routerWatchdog: number;
  routerProjects: number;
  coordination: string[];
  workerConversations: string[];
  coordinationAssignments: string[];
  coordinatorProgress: string[];
  coordinatorReports: string[];
  conversationSnapshot: string[];
  foldersList: number;
  activityBackground: number;
}

const calls: CallLog = {
  coordinationSummary: 0,
  globalRouter: 0,
  routerWatchdog: 0,
  routerProjects: 0,
  coordination: [],
  workerConversations: [],
  coordinationAssignments: [],
  coordinatorProgress: [],
  coordinatorReports: [],
  conversationSnapshot: [],
  foldersList: 0,
  activityBackground: 0,
};

function resetCalls() {
  calls.coordinationSummary = 0;
  calls.globalRouter = 0;
  calls.routerWatchdog = 0;
  calls.routerProjects = 0;
  calls.coordination = [];
  calls.workerConversations = [];
  calls.coordinationAssignments = [];
  calls.coordinatorProgress = [];
  calls.coordinatorReports = [];
  calls.conversationSnapshot = [];
  calls.foldersList = 0;
  calls.activityBackground = 0;
}

const PROJECT_COUNT = 10;
const MOCK_FOLDERS = Array.from({ length: PROJECT_COUNT }, (_, i) => ({
  id: `folder-${i}`,
  name: `Project ${i}`,
  color: '#58b7a8',
  order: i,
  projectPath: `/workspace/proj-${i}`,
  projectPaths: [`/workspace/proj-${i}`],
}));

function buildTenProjectSummary(): CoordinationSummary {
  return {
    router: {
      kind: 'router',
      projectPath: '/home/.tofu/router',
      conversationId: 'conv-router-main',
      bindingRevision: 2,
      availability: 'available',
      busy: false,
      activeWorkers: 1,
      deskStatuses: [
        {
          conversationId: 'conv-router-worker-1',
          title: 'Cross-repo triage',
          status: 'running',
          busy: true,
          assignmentId: 'asgn-router-1',
          grantRevision: 1,
          turnId: 'turn-r1',
          resultRevision: 1,
          briefPreview: 'Triage cross-repo issues',
        },
      ],
      trophies: [],
      latestReport: {
        turnId: 'turn-router-rep',
        ordinal: 3,
        title: 'Daily router pulse',
        kind: 'progress',
        createdAt: 1_760_000_000,
        unread: false,
      },
      progress: {
        board: {
          revision: 4,
          summary: 'Coordinating 10 active repos',
          updatedAt: 1_760_000_000,
          tasks: [{ title: 'Coordinate Wave 5', status: 'in_progress' }],
        },
      },
      openQuestionsCount: 0,
      openQuestions: [],
    },
    watchdog: {
      kind: 'watchdog',
      projectPath: '/home/.tofu/watchdog',
      conversationId: 'conv-watchdog-main',
      bindingRevision: 1,
      availability: 'available',
      busy: false,
      activeWorkers: 0,
      deskStatuses: [],
      trophies: [],
      latestReport: null,
      progress: null,
      openQuestionsCount: 0,
      openQuestions: [],
    },
    projects: Array.from({ length: PROJECT_COUNT }, (_, i) => ({
      kind: 'project' as const,
      projectPath: `/workspace/proj-${i}`,
      conversationId: `conv-lead-${i}`,
      bindingRevision: 1,
      availability: 'available' as const,
      busy: i === 0,
      activeWorkers: i % 2 === 0 ? 1 : 0,
      deskStatuses: i % 2 === 0
        ? [
            {
              conversationId: `conv-worker-${i}`,
              title: `Worker ${i}`,
              status: 'running' as const,
              busy: true,
              assignmentId: `asgn-${i}`,
              grantRevision: 1,
              turnId: `turn-w-${i}`,
              resultRevision: 1,
              briefPreview: `Implement feature ${i}`,
            },
          ]
        : [],
      trophies: i === 1
        ? [
            {
              assignmentId: 'asgn-trophy-1',
              recipientId: 'conv-worker-done-1',
              title: 'Shipped milestone 1',
              turnId: 'turn-trophy-1',
              resultRevision: 2,
            },
          ]
        : [],
      latestReport: {
        turnId: `turn-rep-${i}`,
        ordinal: 2,
        title: `Report for proj-${i}`,
        kind: i === 2 ? ('delivery' as const) : ('progress' as const),
        createdAt: 1_760_000_000 - i * 10,
        unread: i === 2,
      },
      progress: {
        board: {
          revision: 3 + i,
          summary: `Board summary ${i}`,
          updatedAt: 1_760_000_000,
          tasks: [{ title: `Ship proj-${i}`, status: i === 0 ? ('in_progress' as const) : ('completed' as const) }],
        },
      },
      openQuestionsCount: i === 3 ? 1 : 0,
      openQuestions: i === 3
        ? [
            {
              conversationId: 'conv-lead-3',
              turnId: 'turn-q-3',
              ordinal: 4,
              guidanceId: 'guid-3',
              blocking: true,
              question: 'Approve production cutover?',
              defaultText: '',
              createdAt: 1_760_000_000,
            },
          ]
        : [],
    })),
  };
}

let summaryHandler: () => Promise<CoordinationSummary> = async () => buildTenProjectSummary();
const notFound = async <T,>(): Promise<T> => {
  throw Object.assign(new Error('not found'), { status: 404 });
};
let officeSnapshot: () => Promise<RouterOfficeFacts> = () => notFound<RouterOfficeFacts>();
let activityHandler: () => Promise<unknown> = async () => ({ swarms: [], backgroundCommands: [] });

vi.mock('../../api/transport', () => ({ apiTransport: { request: vi.fn(), ApiError: Error } }));
vi.mock('../../api/endpoint-registry/ports', () => ({
  createEndpointPorts: () => ({ get: vi.fn() }),
}));
vi.mock('../../api/endpoint-registry/folders', () => ({
  createFoldersEndpoints: () => ({
    list: async () => {
      calls.foldersList += 1;
      return MOCK_FOLDERS;
    },
  }),
}));
vi.mock('../../api/endpoint-registry/activity', () => ({
  createActivityEndpoints: () => ({
    background: async () => {
      calls.activityBackground += 1;
      return activityHandler();
    },
  }),
}));
vi.mock('../../api/endpoint-registry/conversations', () => ({
  createConversationsEndpoints: () => ({
    listPage: async () => ({ items: [] }),
  }),
}));
vi.mock('../../api/endpoint-registry/project', () => ({
  createProjectEndpoints: () => ({
    coordinationSummary: async () => {
      calls.coordinationSummary += 1;
      return summaryHandler();
    },
    globalRouter: async () => {
      calls.globalRouter += 1;
      return { availability: 'available', projectPath: '/home/.tofu/router', conversationId: 'conv-router-main' };
    },
    routerWatchdog: async () => {
      calls.routerWatchdog += 1;
      return { availability: 'available', projectPath: '/home/.tofu/watchdog', conversationId: 'conv-watchdog-main' };
    },
    routerProjects: async () => {
      calls.routerProjects += 1;
      return {
        projects: MOCK_FOLDERS.map((f, i) => ({
          projectPath: f.projectPath,
          availability: 'available',
          coordinatorConversationId: `conv-lead-${i}`,
          activeWorkers: 0,
          activeRequests: 0,
          boardRevision: 0,
          openCommitments: 0,
          openQuestions: 0,
        })),
        nextCursor: null,
      };
    },
    coordination: async (path: string) => {
      calls.coordination.push(path);
      return { availability: 'available', conversationId: `conv-lead-for-${path}` };
    },
    workerConversations: async (path: string) => {
      calls.workerConversations.push(path);
      return { conversations: [], nextCursor: null, coverage: 'complete' };
    },
    coordinationAssignments: async (path: string) => {
      calls.coordinationAssignments.push(path);
      return { assignments: [] };
    },
    coordinatorProgress: async (path: string) => {
      calls.coordinatorProgress.push(path);
      return { projectPath: path, conversationId: 'conv-lead', bindingRevision: 1, board: null, tasks: [], commitments: [] };
    },
    coordinatorReports: async (path: string) => {
      calls.coordinatorReports.push(path);
      return { projectPath: path, conversationId: 'conv-lead', bindingRevision: 1, unread: false, latest: null };
    },
    routerOffice: () => officeSnapshot(),
    routerOfficePayroll: () => notFound(),
  }),
}));
vi.mock('../../api/conversation-sync.generated', () => ({
  conversationSyncApi: {
    snapshot: async (convId: string) => {
      calls.conversationSnapshot.push(convId);
      return { turns: [] };
    },
  },
}));

function makePushPort() {
  const handlers = new Map<PushChannel, (frame: PushFrame) => void>();
  const port: PushPort = {
    subscribe(channel, handler) {
      handlers.set(channel, handler);
      return () => handlers.delete(channel);
    },
    connected: () => true,
    onReconnect: () => () => {},
  };
  return {
    port,
    emit: (channel: PushChannel, frame: PushFrame) => handlers.get(channel)?.(frame),
  };
}

describe('#/world batched coordination summary (10+ projects)', () => {
  beforeEach(() => {
    resetCalls();
    summaryHandler = async () => buildTenProjectSummary();
    officeSnapshot = () => notFound<RouterOfficeFacts>();
    activityHandler = async () => ({ swarms: [], backgroundCommands: [] });
    delete (globalThis as Record<string, unknown>).__tofuSharedBgActivity;
    writeLiveRuntimeBinding('areFoldersLoaded', undefined);
    writeLiveRuntimeBinding('getFolders', undefined);
  });

  afterEach(() => {
    delete (globalThis as Record<string, unknown>).__tofuSharedBgActivity;
    writeLiveRuntimeBinding('areFoldersLoaded', undefined);
    writeLiveRuntimeBinding('getFolders', undefined);
  });

  it('seeds Router + Watchdog + 10 active projects from 1 batch summary with ZERO eager N+1 per-project calls', async () => {
    writeLiveRuntimeBinding('areFoldersLoaded', () => true);
    writeLiveRuntimeBinding('getFolders', () => MOCK_FOLDERS);

    const push = makePushPort();
    const live = createWorldLive(() => {}, push.port);
    await live.start();

    // Exactly 1 batch summary call; ZERO per-project N+1 calls and ZERO duplicate folders call.
    expect(calls.coordinationSummary).toBe(1);
    expect(calls.foldersList).toBe(0);
    expect(calls.globalRouter).toBe(0);
    expect(calls.routerWatchdog).toBe(0);
    expect(calls.routerProjects).toBe(0);
    expect(calls.coordination).toEqual([]);
    expect(calls.workerConversations).toEqual([]);
    expect(calls.coordinationAssignments).toEqual([]);
    expect(calls.coordinatorProgress).toEqual([]);
    expect(calls.coordinatorReports).toEqual([]);
    expect(calls.conversationSnapshot).toEqual([]);

    // Router + 10 projects + Watchdog = 12 teams populated on initial paint.
    expect(live.state.teams).toHaveLength(12);
    expect(live.state.teams[0].kind).toBe('router');
    expect(live.state.teams[11].kind).toBe('watchdog');

    // Verify full office projection works directly from batch summary data.
    const inputs: TeamInput[] = live.state.teams.map((team) => ({
      key: team.key,
      kind: team.kind,
      name: team.name,
      color: team.color,
      leadId: team.leadId,
      team: team.team.value,
      assignments: team.assignments.value,
      progress: team.progress.value,
      reports: team.reports.value,
      questions: team.questions.value,
      failed: false,
      held: new Set(),
    }));
    const office = projectOffice(1_760_000_000, inputs, {
      router: 'Router',
      watchdog: 'Watchdog',
      lead: (name) => `${name} Lead`,
    });

    // Router + 5 even-indexed projects have active seated workers; proj-1 has a trophy; proj-2 has an unread delivery report; proj-3 has an open question.
    const proj0 = office.teams.find((t) => t.key === '/workspace/proj-0');
    expect(proj0?.workers).toHaveLength(1);
    expect(proj0?.workers[0].state).toBe('working');
    expect(proj0?.board?.summary).toBe('Board summary 0');
    expect(office.trophies.some((t) => t.id === 'trophy:asgn-trophy-1')).toBe(true);
    expect(office.documents.some((d) => d.team === '/workspace/proj-2' && d.kind === 'deliverable')).toBe(true);
    const proj3 = office.teams.find((t) => t.key === '/workspace/proj-3');
    expect(proj3?.lead.emphasis).toBe('decision');

    live.stop();
  });

  it('lazy-loads full details ONLY for the opened project desk and does not re-fetch once hydrated', async () => {
    const push = makePushPort();
    const live = createWorldLive(() => {}, push.port);
    await live.start();

    expect(calls.workerConversations).toEqual([]);
    expect(calls.coordinatorReports).toEqual([]);
    expect(calls.coordinatorProgress).toEqual([]);
    expect(calls.coordinationAssignments).toEqual([]);

    // Opening Project 4's desk/brief hydrates ONLY /workspace/proj-4.
    live.ensureTeamDetails?.('/workspace/proj-4');
    await Promise.resolve();
    await new Promise((r) => setTimeout(r, 0));

    expect(calls.workerConversations).toEqual(['/workspace/proj-4']);
    expect(calls.coordinationAssignments).toEqual(['/workspace/proj-4']);
    expect(calls.coordinatorProgress).toEqual(['/workspace/proj-4']);
    expect(calls.coordinatorReports).toEqual(['/workspace/proj-4']);
    expect(calls.conversationSnapshot).toEqual(['conv-lead-4']);

    // Re-opening Project 4 after hydration issues zero extra reads.
    live.ensureTeamDetails?.('/workspace/proj-4');
    await new Promise((r) => setTimeout(r, 0));
    expect(calls.workerConversations).toEqual(['/workspace/proj-4']);
    expect(calls.coordinatorReports).toEqual(['/workspace/proj-4']);

    live.stop();
  });

  it('re-reads ONLY the affected project and source on targeted push invalidation', async () => {
    const push = makePushPort();
    const live = createWorldLive(() => {}, push.port);
    await live.start();

    push.emit('project', { kind: 'coordinator_report', projectKey: '/workspace/proj-7/' });
    await new Promise((r) => setTimeout(r, 0));

    expect(calls.coordinatorReports).toEqual(['/workspace/proj-7']);
    expect(calls.coordinatorProgress).toEqual([]);
    expect(calls.workerConversations).toEqual([]);
    expect(calls.coordinationAssignments).toEqual([]);

    live.stop();
  });

  it('falls back cleanly to legacy discovery when coordination/summary returns 404', async () => {
    summaryHandler = () => notFound<CoordinationSummary>();
    const push = makePushPort();
    const live = createWorldLive(() => {}, push.port);
    await live.start();

    expect(calls.coordinationSummary).toBe(1);
    expect(calls.globalRouter).toBe(1);
    expect(calls.routerWatchdog).toBe(1);
    expect(calls.routerProjects).toBe(1);
    expect(live.state.teams).toHaveLength(12);

    live.stop();
  });

  it('shares in-flight and live-owner background activity via __tofuSharedBgActivity', async () => {
    let resolveBg!: (value: unknown) => void;
    activityHandler = () => new Promise((resolve) => {
      resolveBg = resolve;
    });

    const live = createWorldLive(() => {}, makePushPort().port);
    const startPromise = live.start();
    await Promise.resolve();

    const bus = (globalThis as Record<string, unknown>).__tofuSharedBgActivity as {
      inFlight: Promise<unknown> | null;
      last: unknown;
      liveOwners: number;
    };
    expect(bus).toBeTruthy();
    expect(bus.liveOwners).toBe(1);
    expect(bus.inFlight).not.toBeNull();
    expect(calls.activityBackground).toBe(1);

    // A concurrent reader (e.g. classic background-activity.js) joining bus.inFlight does not trigger a 2nd fetch.
    const joined = bus.inFlight;
    resolveBg({ swarms: [], backgroundCommands: [{ command_id: 'cmd-1', command: 'cargo test', elapsed_s: 2 }] });
    await expect(joined).resolves.toEqual({
      swarms: [],
      backgroundCommands: [{ command_id: 'cmd-1', command: 'cargo test', elapsed_s: 2 }],
    });
    await startPromise;
    expect(calls.activityBackground).toBe(1);
    expect(bus.inFlight).toBeNull();
    expect(bus.last).toEqual({
      swarms: [],
      backgroundCommands: [{ command_id: 'cmd-1', command: 'cargo test', elapsed_s: 2 }],
    });

    live.stop();
    expect(bus.liveOwners).toBe(0);
  });
});
