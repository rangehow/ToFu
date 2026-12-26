/** Live, read-only sources for the Tofu office. Folders and coordination bindings name the teams (the Global
 * Router first, the Watchdog last); per team: its members (the first catalog page, where running work is),
 * assignments, board, latest owner report and the lead's open questions. Every read is a GET through the
 * shared transport behind a read-only guard, so a write cannot leave this world even by mistake. Each
 * (team, source) has at most one read in flight plus one pending re-read: hints coalesce, never queue.
 *
 * Push: the application's existing /api/push owner, reached through the injected `push` port; no second
 * socket. The project channel's `coordinator_report` / `coordinator_progress` hints re-read exactly that
 * team's report or board. Notify `conv_changed` hints (docs/contracts/EVENTS.md) coalesce per team like the
 * classic catalog's (conversation-catalog-revision-gate.ts): the first schedules one re-read after
 * CONVERSATION_CATALOG_REFRESH_DELAY_MS and later ones join it. A lead's hint re-reads its members, board
 * and report; a member's hint re-reads the members; a member whose attempt started or ended re-reads the
 * assignments; a lead going idle re-reads its open questions. A hidden tab reads nothing: hints only mark the
 * world missed and becoming visible re-reads it once; a push reconnect re-reads everything it may have missed.
 *
 * Office facts (facts.ts): when the server has GET /api/v4/router/office, its snapshot and ordered `office`
 * frames are the wake-up instead of hints. Each fact reads exactly what it names: a Worker's result or
 * accepted document reads that one assignment row, a lead's report its report state, a board its progress,
 * an owner question its lead's tail (for the text), a busy edge the row of that Worker's assignment, and a
 * busy person the team page has never listed the team page. While facts cover every hinted change
 * (factsReplaceHints), plain hints read nothing. A fresh snapshot after a lost frame or a server restart
 * replays what changed against the facts held before it. An older server answers 404 and the derived reads
 * above stay the source.
 * Entry point: createWorldLive. Dependencies: api transport, endpoint facades, sync client, facts store. */
import { apiTransport, type ApiTransport } from '../../api/transport';
import { readLiveRuntimeBinding } from '../../feature-registry';
import { createEndpointPorts } from '../../api/endpoint-registry/ports';
import {
  createProjectEndpoints,
  type CoordinationProjectSummary,
  type CoordinationSummary,
} from '../../api/endpoint-registry/project';
import { createFoldersEndpoints } from '../../api/endpoint-registry/folders';
import { createActivityEndpoints } from '../../api/endpoint-registry/activity';
import { createConversationsEndpoints } from '../../api/endpoint-registry/conversations';
import { conversationSyncApi } from '../../api/conversation-sync.generated';
import type { ProjectDispatchHistoryRow } from '../../api/project-dispatch.generated';
import type {
  CoordinatorConversationPage, CoordinatorProgressState, CoordinatorReportState, LeadDeliverablePage,
} from '../../api/project-coordination.generated';
import type { RouterProjectSummary } from '../../api/router.generated';
import type { BackgroundActivitySnapshot } from '../../background-activity-presentation';
import { CONVERSATION_DOM_WINDOW_BATCH_TURNS } from '../../conversation/ui/surface-windowing';
import { CONVERSATION_CATALOG_REFRESH_DELAY_MS } from '../../conversation/application/conversation-catalog-revision-gate';
import { isDocumentEffectivelyHidden } from '../../core/native-bridge';
import { getSharedPageWakeCoordinator } from '../../core/page-wake-coordinator';
import { openQuestions, type OpenQuestion } from './attention';
import { changedFacts, createFactStore, factsReplaceHints, type Fact, type FactFrame, type FactsView } from './facts';
import type { TeamKind } from './model';
import { localIsoDate, type OfficePayroll } from './payroll';

const ROUTER_COLOR = '#d9b25f';
const WATCHDOG_COLOR = '#5b7fa6';
const TEAM_COLORS = ['#e8a33d', '#58b7a8', '#8f7ae6', '#e46f7a', '#6aa6e8', '#9bc455'];

export type SourceName = 'team' | 'assignments' | 'progress' | 'reports' | 'questions';
export interface SourceState<T> { value: T | null; status: 'idle' | 'loading' | 'ok' | 'error'; at: number; inFlight: boolean; again: boolean;
  /** The server denied this source; its previous value is no longer display authority. */
  denied?: boolean;
  /** Seeded from batched GET /api/v4/project/coordination/summary; full per-project source loads on demand. */
  summaryOnly?: boolean }
export interface LiveTeam {
  key: string; name: string; color: string; kind: TeamKind; leadId: string; order: number;
  summary?: RouterProjectSummary | null;
  queueDepth?: number;
  failedWorkers?: number;
  dirtyCheckout?: boolean;
  leadPhase?: string;
  team: SourceState<CoordinatorConversationPage>;
  assignments: SourceState<ReadonlyArray<ProjectDispatchHistoryRow>>;
  progress: SourceState<CoordinatorProgressState>;
  reports: SourceState<CoordinatorReportState>;
  questions: SourceState<ReadonlyArray<OpenQuestion>>;
}
export interface PushFrame {
  channel?: unknown; type?: unknown; convId?: unknown; kind?: unknown; projectKey?: unknown; conversationId?: unknown;
}
export type PushChannel = 'notify' | 'project' | 'office';
/** The application's push owner: channel subscriptions, connection state and reconnect signal. */
export interface PushPort {
  subscribe(channel: PushChannel, handler: (frame: PushFrame) => void): () => void;
  connected(): boolean;
  onReconnect(listener: () => void): () => void;
}
export interface CatalogConversation {
  id: string;
  title: string;
  updatedAt: number;
  folderId: string | null;
  projectPath: string;
  coordinatorId: string;
  busy: boolean;
  messageCount: number;
  model: string;
}
/** `loading`: the teams are still being discovered, or the first office facts read has not answered. */
export interface LiveState {
  teams: LiveTeam[]; started: boolean; error: string; facts: FactsView | null; loading: boolean;
  factsStatus: 'loading' | 'ready' | 'cancelled' | 'error'; factsError: string;
  /** Daily payroll projection (GET /api/v4/router/office/payroll). */
  payroll?: OfficePayroll | null;
  payrollStatus?: 'idle' | 'loading' | 'ready' | 'error' | 'unsupported';
  payrollDate?: string;
  /** Live background harness activity (GET /api/v4/activity/background). */
  activity?: BackgroundActivitySnapshot | null;
  /** Owner's recent conversations for the in-office Command Desk / Session Switcher. */
  conversations?: ReadonlyArray<CatalogConversation>;
  conversationsStatus?: 'idle' | 'loading' | 'ready' | 'error';
  folders?: ReadonlyArray<{ id: string; name: string; color?: string; projectPath?: string; projectPaths?: string[] }>;
}
/** One conversation's deliverables projection (GET /api/v4/project/coordination/deliverables), and the project
 * channel's `lead_deliverable` hint naming the conversation that has a new one ('' after a push reconnect: any). */
export interface DeliverablesSource {
  read(conversationId: string, projectPath: string, cursor: string | null, signal: AbortSignal): Promise<LeadDeliverablePage>;
  subscribe(changed: (conversationId: string, reason?: 'reconnect') => void): () => void;
}
export interface WorldLive {
  state: LiveState; start(): Promise<void>; refreshAll(): void; retryDiscovery(): void; stop(): void;
  /** Detach callbacks and pending hint timers while keeping push listeners in pure dirty-flag mode. */
  park?(): void;
  /** Re-attach the change callback, emit retained state, and fetch only dirtied slices (or full reset after reconnect/disconnect). */
  resume?(onChange?: () => void): void;
  cancelFacts(): void; retryFacts(): void;
  /** Hydrate any deferred per-team sources on demand (e.g. when opening a person's brief). */
  ensureTeamDetails?(teamKey: string): void;
  /** Re-read one team's progress board and open questions after an explicit owner action (revive / archive limits). */
  refreshTeamProgress?(teamKey: string): void;
  /** Refresh daily payroll for `date` (YYYY-MM-DD) or local today when omitted. */
  readPayroll?(date?: string): void;
  /** Refresh live background swarms & shell commands. */
  readActivity?(): void;
  /** Refresh the owner's recent conversation catalog for the in-office Command Desk. */
  readConversations?(): void;
  /** Absent where the office has no deliverables projection (a recorded fixture without one). */
  deliverables?: DeliverablesSource;
}

interface FolderItem { id: string; name: string; color?: string; order?: number; projectPath?: string; projectPaths?: string[] }

/** The world never writes: any non-GET request is refused before it reaches the network. */
export function readOnlyTransport(transport: ApiTransport): ApiTransport {
  return Object.freeze({
    ...transport,
    request: ((path, options) => {
      const method = String(options?.method || 'GET').toUpperCase();
      if (method !== 'GET') return Promise.reject(new transport.ApiError('read-only world', { code: 'read_only' }));
      return transport.request(path, options);
    }) as ApiTransport['request'],
  });
}

const blank = <T,>(): SourceState<T> => ({ value: null, status: 'idle', at: 0, inFlight: false, again: false });
const isHydratedSlot = (slot: SourceState<unknown>): boolean => slot.status !== 'idle' && !slot.summaryOnly;
function seedSlot<K extends SourceName>(
  team: LiveTeam,
  name: K,
  value: NonNullable<LiveTeam[K]['value']>,
  at: number,
): void {
  const slot = team[name] as SourceState<NonNullable<LiveTeam[K]['value']>>;
  if (slot.inFlight || isHydratedSlot(slot)) return;
  slot.value = value;
  slot.status = 'ok';
  slot.at = at;
  slot.denied = false;
  slot.summaryOnly = true;
}

function summaryAssignmentsOf(item: CoordinationProjectSummary): ReadonlyArray<ProjectDispatchHistoryRow> {
  const rows: ProjectDispatchHistoryRow[] = [];
  for (const desk of item.deskStatuses || []) {
    if (!desk.assignmentId) continue;
    const brief = desk.briefPreview || desk.title || desk.conversationId;
    const isWaiting = desk.status === 'waiting';
    rows.push({
      assignmentId: desk.assignmentId,
      grantRevision: desk.grantRevision || 1,
      revoked: false,
      canonicalDelivery: false,
      dispatch: isWaiting ? 'deferred' : 'started',
      request: {
        projectPath: item.projectPath,
        coordinatorId: item.conversationId,
        recipientId: desk.conversationId,
        brief,
        profile: { mode: 'project', tools: [], readPaths: [], writePaths: [] },
      },
      execution: isWaiting
        ? null
        : {
            turnId: desk.turnId ?? null,
            attemptId: null,
            taskId: null,
            status: desk.status,
            resultRevision: desk.resultRevision ?? null,
            result: desk.errorSummary ? { errorSummary: desk.errorSummary } : {},
          },
      review: null,
    } as unknown as ProjectDispatchHistoryRow);
  }
  for (const trophy of item.trophies || []) {
    rows.push({
      assignmentId: trophy.assignmentId,
      grantRevision: 1,
      revoked: false,
      canonicalDelivery: true,
      request: {
        projectPath: item.projectPath,
        coordinatorId: item.conversationId,
        recipientId: trophy.recipientId,
        brief: trophy.title || trophy.recipientId,
        profile: { mode: 'project', tools: [], readPaths: [], writePaths: [] },
      },
      execution: {
        turnId: trophy.turnId,
        attemptId: null,
        taskId: null,
        status: 'completed',
        resultRevision: trophy.resultRevision,
        result: {},
      },
      review: { decision: 'accept', note: '' },
      delivery: { status: 'delivered' },
    } as unknown as ProjectDispatchHistoryRow);
  }
  return rows;
}

function seedTeamFromSummary(team: LiveTeam, item: CoordinationProjectSummary): void {
  const at = Date.now();
  if (typeof item.queueDepth === 'number') team.queueDepth = Math.max(0, item.queueDepth);
  if (typeof item.failedWorkers === 'number') team.failedWorkers = Math.max(0, item.failedWorkers);
  if (typeof item.dirtyCheckout === 'boolean') team.dirtyCheckout = item.dirtyCheckout;
  if (typeof item.phase === 'string' && item.phase) team.leadPhase = item.phase;
  const conversations: CoordinatorConversationPage['conversations'] = [];
  if (item.busy) {
    conversations.push({
      conversationId: item.conversationId,
      title: team.name || item.conversationId,
      turnCount: 0,
      coordinatorId: null,
      folderId: null,
      busy: true,
    });
  }
  for (const desk of item.deskStatuses || []) {
    conversations.push({
      conversationId: desk.conversationId,
      title: desk.title || desk.briefPreview || desk.conversationId,
      turnCount: 0,
      coordinatorId: item.conversationId,
      folderId: null,
      ...(desk.busy ? { busy: true as const } : {}),
    });
  }
  seedSlot(team, 'team', { conversations, nextCursor: null, coverage: 'page' }, at);
  seedSlot(
    team,
    'reports',
    {
      projectPath: item.projectPath,
      conversationId: item.conversationId,
      bindingRevision: item.bindingRevision,
      unread: Boolean(item.latestReport?.unread),
      latest: item.latestReport
        ? {
            turnId: item.latestReport.turnId,
            ordinal: item.latestReport.ordinal,
            title: item.latestReport.title,
            kind: item.latestReport.kind,
            createdAt: item.latestReport.createdAt,
            content: '',
          }
        : null,
    },
    at,
  );
  seedSlot(
    team,
    'questions',
    (item.openQuestions || []).map(q => ({
      conversationId: q.conversationId,
      turnId: q.turnId,
      ordinal: q.ordinal,
      guidanceId: q.guidanceId,
      blocking: q.blocking,
      question: q.question,
      defaultText: q.defaultText,
      createdAt: q.createdAt,
    })),
    at,
  );
  if (SOURCES[team.kind]?.includes('assignments')) {
    seedSlot(team, 'assignments', summaryAssignmentsOf(item), at);
  }
  if (SOURCES[team.kind]?.includes('progress')) {
    const diag = item.progress?.waitDiagnostics ?? item.waitDiagnostics ?? undefined;
    seedSlot(
      team,
      'progress',
      {
        projectPath: item.projectPath,
        conversationId: item.conversationId,
        bindingRevision: item.bindingRevision,
        board: item.progress?.board ?? null,
        ...(item.progress?.commitments ? { commitments: item.progress.commitments } : {}),
        ...(item.progress?.translation ? { translation: item.progress.translation } : {}),
        ...(item.progress?.taskKeys ? { taskKeys: [...item.progress.taskKeys] } : {}),
        ...(item.progress?.progressEvidence ? { progressEvidence: item.progress.progressEvidence } : {}),
        ...(diag ? { waitDiagnostics: diag } : {}),
        ...(item.openQuestions?.length ? { openQuestions: item.openQuestions } : {}),
      },
      at,
    );
  }
}

interface SharedBgActivityBus {
  inFlight: Promise<unknown> | null;
  last: BackgroundActivitySnapshot | null;
  at: number;
  liveOwners: number;
}

function sharedBgActivityBus(): SharedBgActivityBus {
  const host = globalThis as Record<string, unknown>;
  let bus = host.__tofuSharedBgActivity as SharedBgActivityBus | undefined;
  if (!bus) {
    bus = { inFlight: null, last: null, at: 0, liveOwners: 0 };
    host.__tofuSharedBgActivity = bus;
  } else if (typeof bus.liveOwners !== 'number') {
    bus.liveOwners = 0;
  }
  return bus;
}
/** Project hints name the project by its normalized path (packages/tofu-front-rs/host/src/routes/conversations.rs). */
const trimPath = (path: string) => path.replace(/[\\/]+$/, '');
type Row = ProjectDispatchHistoryRow;
/** A page read can be older than a row read that landed while it was in flight: keep the newer result. */
function keepNewerRows(previous: ReadonlyArray<Row> | null, next: ReadonlyArray<Row>): ReadonlyArray<Row> {
  if (!previous) return next;
  const before = new Map(previous.map(row => [row.assignmentId, row]));
  return next.map(row => {
    const old = before.get(row.assignmentId);
    return old && (old.execution?.resultRevision ?? -1) > (row.execution?.resultRevision ?? -1) ? old : row;
  });
}
const SOURCES: Record<TeamKind, ReadonlyArray<SourceName>> = {
  router: ['team', 'progress', 'reports', 'questions', 'assignments'],
  project: ['team', 'progress', 'reports', 'questions', 'assignments'],
  watchdog: ['team', 'reports', 'questions'],
};

/** HTTP/1.1 browser pool is 6 sockets per origin; reserve 2 for PushHub WS + Sync SSE. */
const WORLD_READ_CONCURRENCY = 4;

async function runWithConcurrency<T>(
  items: ReadonlyArray<T>,
  limit: number,
  signal: AbortSignal,
  worker: (item: T, index: number) => Promise<void>,
): Promise<void> {
  if (!items.length || signal.aborted) return;
  let next = 0;
  const slots = Math.min(Math.max(1, limit), items.length);
  await Promise.all(Array.from({ length: slots }, async () => {
    while (!signal.aborted) {
      const index = next++;
      if (index >= items.length) return;
      await worker(items[index], index);
    }
  }));
}

export function createWorldLive(initialOnChange: () => void, push: PushPort | null): WorldLive {
  const transport = readOnlyTransport(apiTransport);
  const ports = createEndpointPorts(transport, () => document.documentElement.lang || 'zh');
  const project = createProjectEndpoints(ports);
  const folders = createFoldersEndpoints(ports);
  const hasPorts = typeof ports?.get === 'function';
  const activityApi = hasPorts ? createActivityEndpoints(ports) : null;
  const conversationsApi = hasPorts ? createConversationsEndpoints(ports) : null;
  const lifetime = new AbortController();
  let activeOnChange: (() => void) | null = initialOnChange;
  let lastOnChange: (() => void) | null = initialOnChange;
  let hasStarted = false;
  let parked = false;
  let fullReset = false;
  let factsDirty = false;
  let activityDirty = false;
  let payrollDirty = false;
  let summaryDirty = false;
  let conversationsDirty = false;
  const dirtySources = new Map<LiveTeam, Set<SourceName>>();
  const dirtyRows = new Map<LiveTeam, Set<string>>();
  const dirtyDeliverables = new Set<string>();
  const onChange = () => {
    if (!parked && !lifetime.signal.aborted) activeOnChange?.();
  };
  const isRetryableError = (error: { status?: number } | null | undefined) =>
    error?.status !== 401 && error?.status !== 403 && error?.status !== 404;
  function markSourceDirty(team: LiveTeam, name: SourceName) {
    if (!SOURCES[team.kind].includes(name)) return;
    let set = dirtySources.get(team);
    if (!set) { set = new Set(); dirtySources.set(team, set); }
    set.add(name);
  }
  function clearSourceDirty(team: LiveTeam, name: SourceName) {
    const set = dirtySources.get(team);
    if (!set) return;
    set.delete(name);
    if (set.size === 0) dirtySources.delete(team);
  }
  function markRowDirty(team: LiveTeam, assignmentId: string) {
    let set = dirtyRows.get(team);
    if (!set) { set = new Set(); dirtyRows.set(team, set); }
    set.add(assignmentId);
  }
  function clearRowDirty(team: LiveTeam, assignmentId: string) {
    const set = dirtyRows.get(team);
    if (!set) return;
    set.delete(assignmentId);
    if (set.size === 0) dirtyRows.delete(team);
  }
  const state: LiveState = {
    teams: [], started: false, error: '', facts: null, loading: true,
    factsStatus: 'loading', factsError: '',
    payroll: null, payrollStatus: 'idle', payrollDate: '',
    activity: null,
    conversations: [], conversationsStatus: 'idle',
    folders: [],
  };
  let discovering = true;
  let discoveryRunning = false;
  let factsUnanswered = true;
  let missed = false;
  let payrollSupported = true;
  let payrollInFlight = false;
  let payrollAgain = false;
  let payrollFlight: AbortController | null = null;
  let payrollHintTimer = 0;
  let activityInFlight = false;
  let activityAgain = false;
  let activityHintTimer = 0;
  let bgOwnerRegistered = false;
  let conversationsLoaded = false;
  let conversationsInFlight = false;
  let conversationsAgain = false;
  let conversationsHintQueued = false;
  function scheduleConversationsHint() {
    if (lifetime.signal.aborted) return;
    if (parked) {
      if (conversationsLoaded) conversationsDirty = true;
      return;
    }
    if (conversationsHintQueued) return;
    conversationsHintQueued = true;
    queueMicrotask(() => {
      conversationsHintQueued = false;
      if (!lifetime.signal.aborted && !parked && conversationsLoaded && !document.hidden) readConversations();
    });
  }
  // Owner questions come from the office facts' complete decision index, so the first screen does not read
  // one full conversation snapshot per lead just to find them. Only a server without that coverage falls
  // back to the tail reads; each question's own card reads its Turn when the owner opens it.
  const questionsWaiting = new Set<LiveTeam>();
  const store = createFactStore();
  let factsSupported = true;
  let factsInFlight = false;
  let factsFlight: AbortController | null = null;
  let factsRecovering = false;
  let factsPaused = false;
  let factsFailureStatus = 0;
  let factsAgain = false;
  let factsStale = false;
  const heldFrames: FactFrame[] = [];
  const rowReads = new Map<string, { again: boolean }>();
  const hinted = new Map<LiveTeam, { timer: number; lead: boolean }>();
  const releases: Array<() => void> = [];
  const deliverableListeners = new Set<(conversationId: string, reason?: 'reconnect') => void>();

  const readers: { [K in SourceName]: (team: LiveTeam, signal: AbortSignal) => Promise<NonNullable<LiveTeam[K]['value']>> } = {
    team: (team, signal) => project.workerConversations(team.key, undefined, signal),
    assignments: (team, signal) =>
      project.coordinationAssignments(team.key, undefined, undefined, signal).then(page => page.assignments),
    progress: (team, signal) => project.coordinatorProgress(team.key, signal),
    reports: (team, signal) => project.coordinatorReports(team.key, signal),
    questions: (team, signal) => conversationSyncApi.snapshot(team.leadId, {
      signal, query: { windowLimit: CONVERSATION_DOM_WINDOW_BATCH_TURNS },
    }).then(snapshot => openQuestions(team.leadId, snapshot.turns)),
  };

  const queuedRefreshes: Array<{ team: LiveTeam; name: SourceName }> = [];
  let activeRefreshSlots = 0;

  function pumpRefreshQueue(): void {
    while (activeRefreshSlots < WORLD_READ_CONCURRENCY && queuedRefreshes.length > 0 && !lifetime.signal.aborted && !parked) {
      const next = queuedRefreshes.shift()!;
      startRefresh(next.team, next.name);
    }
  }

  function startRefresh(team: LiveTeam, name: SourceName): void {
    const slot = team[name] as SourceState<unknown>;
    const previous = slot.value;
    const wasSummaryOnly = slot.summaryOnly === true;
    activeRefreshSlots += 1;
    void readers[name](team, lifetime.signal).then(value => {
      slot.value = name === 'assignments'
        ? keepNewerRows(wasSummaryOnly ? null : previous as ReadonlyArray<Row> | null, value as ReadonlyArray<Row>)
        : value;
      slot.status = 'ok'; slot.denied = false; slot.summaryOnly = false; slot.at = Date.now();
      if (name === 'team' && !wasSummaryOnly) teamChanged(team, previous as CoordinatorConversationPage | null, value as CoordinatorConversationPage);
    }, (error: { status?: number }) => {
      if (!lifetime.signal.aborted) {
        slot.status = 'error';
        if (error?.status === 401 || error?.status === 403) {
          slot.denied = true; slot.value = null;
        } else if (isRetryableError(error)) {
          markSourceDirty(team, name);
        }
      }
    }).finally(() => {
      activeRefreshSlots = Math.max(0, activeRefreshSlots - 1);
      slot.inFlight = false;
      if (lifetime.signal.aborted) return;
      onChange();
      if (slot.again) {
        slot.again = false;
        if (parked) markSourceDirty(team, name);
        else refresh(team, name);
      }
      if (!parked) pumpRefreshQueue();
    });
  }

  const factsCoverDecisions = () => state.facts?.coverage.decisions === 'complete';
  function refresh(team: LiveTeam, name: SourceName): void {
    if (!SOURCES[team.kind].includes(name)) return;
    if (name === 'questions') {
      // A denied facts read is not authority to fetch around that denial.
      if (factsFailureStatus === 401 || factsFailureStatus === 403) return;
      if (factsCoverDecisions()) return;
      // Wait for the facts answer: starting per-lead snapshots now would defeat the one indexed read.
      if (factsUnanswered) { questionsWaiting.add(team); return; }
    }
    if (parked) { markSourceDirty(team, name); return; }
    clearSourceDirty(team, name);
    const slot = team[name] as SourceState<unknown>;
    if (slot.inFlight) { slot.again = true; return; }
    slot.inFlight = true;
    if (slot.status === 'idle') slot.status = 'loading';
    onChange();
    if (activeRefreshSlots < WORLD_READ_CONCURRENCY) {
      startRefresh(team, name);
    } else {
      queuedRefreshes.push({ team, name });
    }
  }

  function teamChanged(team: LiveTeam, previous: CoordinatorConversationPage | null, next: CoordinatorConversationPage) {
    if (!previous) return;
    const before = new Map(previous.conversations.map(member => [member.conversationId, Boolean(member.busy)]));
    const after = new Map(next.conversations.map(member => [member.conversationId, Boolean(member.busy)]));
    const workerFlipped = [...after].some(([id, busy]) => id !== team.leadId && (before.get(id) ?? false) !== busy)
      || [...before].some(([id, busy]) => busy && !after.has(id));
    if (workerFlipped) refresh(team, 'assignments');
    if (before.get(team.leadId) && !after.get(team.leadId)) { refresh(team, 'questions'); refresh(team, 'reports'); }
  }

  function refreshTeam(team: LiveTeam) {
    for (const name of SOURCES[team.kind]) refresh(team, name);
  }

  /** Decide which per-team sources actually need an eager boot read when the
   * server returned a complete RouterProjectSummary from GET /api/v4/router/projects.
   * Idle projects with zero active workers/requests, no board, and no report skip
   * 4 redundant GETs at startup and hydrate on demand (or on the first live fact). */
  function initialSourcesFor(team: LiveTeam): SourceName[] {
    const summary = team.summary;
    if (!summary || team.kind !== 'project') {
      return [...SOURCES[team.kind]];
    }
    const sources: SourceName[] = [];
    const hasActivity = (summary.activeWorkers ?? 0) > 0 || (summary.activeRequests ?? 0) > 0
      || summary.executionHealth?.state === 'observed' && (
        summary.executionHealth.status === 'running' || summary.executionHealth.status === 'pending'
      );
    const hasBoard = (summary.boardRevision ?? 0) > 0
      || Boolean(summary.boardSummary)
      || (summary.openCommitments ?? 0) > 0;
    const hasReport = Boolean(summary.lastReport);
    const hasQuestions = (summary.openQuestions ?? 0) > 0;
    if (hasActivity) sources.push('team', 'assignments');
    if (hasBoard) sources.push('progress');
    if (hasReport) sources.push('reports');
    if (hasQuestions) sources.push('questions');
    return sources;
  }

  function refreshTeamInitial(team: LiveTeam) {
    for (const name of initialSourcesFor(team)) refresh(team, name);
  }

  /** Recover teams after visibility wake, missed events, or reconnect without issuing 5*N
   * per-team GETs for purely summary-seeded teams (refreshed together via one discovery read). */
  function refreshTeamsForRecovery(): void {
    let needsSummaryDiscovery = false;
    for (const team of state.teams) {
      const sources = SOURCES[team.kind];
      const hydrated = sources.filter(name => isHydratedSlot(team[name] as SourceState<unknown>));
      if (team.summary != null) {
        const targets = new Set<SourceName>([...initialSourcesFor(team), ...hydrated]);
        for (const name of targets) refresh(team, name);
      } else if (hydrated.length > 0) {
        for (const name of hydrated) refresh(team, name);
      } else if (sources.some(name => (team[name] as SourceState<unknown>).summaryOnly === true)) {
        needsSummaryDiscovery = true;
      } else {
        refreshTeam(team);
      }
    }
    if (needsSummaryDiscovery && !discoveryRunning) void discover();
  }

  function ensureTeamDetails(teamKey: string) {
    const normalized = trimPath(teamKey);
    const team = state.teams.find(each => trimPath(each.key) === normalized);
    if (!team) return;
    for (const name of SOURCES[team.kind]) {
      const slot = team[name] as SourceState<unknown>;
      if ((slot.status === 'idle' || slot.summaryOnly) && !slot.inFlight) refresh(team, name);
    }
  }

  function refreshTeamProgress(teamKey: string) {
    const normalized = trimPath(teamKey);
    const team = state.teams.find(each => trimPath(each.key) === normalized);
    if (!team) return;
    if (SOURCES[team.kind].includes('progress')) refresh(team, 'progress');
    if (SOURCES[team.kind].includes('questions')) refresh(team, 'questions');
  }

  function hint(team: LiveTeam, lead: boolean) {
    if (parked) {
      markSourceDirty(team, 'team');
      if (lead) {
        markSourceDirty(team, 'progress');
        markSourceDirty(team, 'reports');
        markSourceDirty(team, 'questions');
      }
      return;
    }
    const pending = hinted.get(team);
    if (pending) { pending.lead ||= lead; return; }
    const entry = { lead, timer: window.setTimeout(() => {
      hinted.delete(team);
      refresh(team, 'team');
      // A lead asking the owner stays busy, so its own hint is the only cue for a new question.
      if (entry.lead) { refresh(team, 'progress'); refresh(team, 'reports'); refresh(team, 'questions'); }
    }, CONVERSATION_CATALOG_REFRESH_DELAY_MS) };
    hinted.set(team, entry);
  }

  function route(conversationId: string) {
    if (factsReplaceHints(store.view())) return;
    if (!parked && document.hidden) { missed = true; return; }
    const lead = state.teams.find(team => team.leadId === conversationId);
    if (lead) { hint(lead, true); return; }
    const home = state.teams.find(team => team.team.value?.conversations.some(member => member.conversationId === conversationId));
    if (home) hint(home, false);
  }

  function markPayrollDirty() {
    if (!payrollSupported || lifetime.signal.aborted) return;
    const viewing = state.payrollDate || '';
    if (viewing && viewing !== localIsoDate(Date.now())) return;
    payrollDirty = true;
  }

  function readPayroll(date?: string, replace = false) {
    const requested = date !== undefined ? date.trim() : (state.payrollDate || '');
    const dateChanged = requested !== (state.payrollDate || '');
    if (dateChanged) {
      state.payrollDate = requested;
      payrollSupported = true;
      payrollFlight?.abort();
      payrollFlight = null;
      payrollInFlight = false;
      payrollAgain = false;
    }
    if (!payrollSupported || lifetime.signal.aborted || typeof project.routerOfficePayroll !== 'function') return;
    if (parked) {
      if (dateChanged) payrollDirty = true;
      else markPayrollDirty();
      return;
    }
    if (payrollInFlight) {
      if (!replace) { payrollAgain = true; return; }
      payrollFlight?.abort();
      payrollFlight = null;
      payrollInFlight = false;
      payrollAgain = false;
    }
    payrollDirty = false;
    const controller = new AbortController();
    payrollFlight = controller;
    payrollInFlight = true;
    if (dateChanged || state.payrollStatus === 'idle' || state.payrollStatus === 'error') {
      state.payrollStatus = 'loading';
      onChange();
    }
    const valid = () => !lifetime.signal.aborted && payrollFlight === controller && !controller.signal.aborted;
    void project.routerOfficePayroll(requested || undefined, controller.signal).then(data => {
      if (!valid()) return;
      state.payroll = data;
      state.payrollStatus = 'ready';
    }, (error: { status?: number }) => {
      if (!valid()) return;
      if (error?.status === 404) {
        payrollSupported = false;
        state.payrollStatus = 'unsupported';
      } else {
        state.payrollStatus = 'error';
        if (isRetryableError(error)) payrollDirty = true;
      }
    }).finally(() => {
      if (!valid()) return;
      payrollFlight = null;
      payrollInFlight = false;
      onChange();
      if (payrollAgain) {
        payrollAgain = false;
        if (parked) payrollDirty = true;
        else readPayroll();
      }
    });
  }

  function schedulePayrollHint() {
    if (!payrollSupported || lifetime.signal.aborted) return;
    if (parked) { markPayrollDirty(); return; }
    if (document.hidden) return;
    const viewing = state.payrollDate || '';
    if (viewing && viewing !== localIsoDate(Date.now())) return;
    if (payrollHintTimer) return;
    payrollHintTimer = window.setTimeout(() => {
      payrollHintTimer = 0;
      readPayroll();
    }, CONVERSATION_CATALOG_REFRESH_DELAY_MS);
  }

  function readActivity() {
    if (lifetime.signal.aborted || typeof activityApi?.background !== 'function') return;
    if (parked) { activityDirty = true; return; }
    if (activityInFlight) { activityAgain = true; return; }
    activityDirty = false;
    activityInFlight = true;
    const bus = sharedBgActivityBus();
    let flight = bus.inFlight;
    if (!flight) {
      const created = Promise.resolve().then(() => activityApi.background());
      flight = created;
      bus.inFlight = created;
      void created.then(raw => {
        if (raw && typeof raw === 'object' && !Array.isArray(raw)) {
          bus.last = raw as BackgroundActivitySnapshot;
          bus.at = Date.now();
        }
      }, () => {}).finally(() => {
        if (bus.inFlight === created) bus.inFlight = null;
      });
    }
    void flight.then(raw => {
      if (lifetime.signal.aborted) return;
      if (raw && typeof raw === 'object' && !Array.isArray(raw)) {
        state.activity = raw as BackgroundActivitySnapshot;
      }
    }, (error: { status?: number }) => {
      if (!lifetime.signal.aborted && isRetryableError(error)) activityDirty = true;
    }).finally(() => {
      activityInFlight = false;
      if (lifetime.signal.aborted) return;
      onChange();
      if (activityAgain) {
        activityAgain = false;
        if (parked) activityDirty = true;
        else readActivity();
      }
    });
  }

  function scheduleActivityHint() {
    if (lifetime.signal.aborted) return;
    if (parked) { activityDirty = true; return; }
    if (document.hidden || activityHintTimer) return;
    activityHintTimer = window.setTimeout(() => {
      activityHintTimer = 0;
      readActivity();
    }, CONVERSATION_CATALOG_REFRESH_DELAY_MS);
  }

  function parseCatalogRow(raw: unknown): CatalogConversation | null {
    if (!raw || typeof raw !== 'object') return null;
    const row = raw as Record<string, unknown>;
    const id = typeof row.id === 'string' ? row.id.trim() : '';
    if (!id) return null;
    const settings = (row.settings && typeof row.settings === 'object' ? row.settings : {}) as Record<string, unknown>;
    const projectPath = typeof settings.projectPath === 'string' && settings.projectPath.trim()
      ? settings.projectPath.trim()
      : Array.isArray(settings.projectPaths) && typeof settings.projectPaths[0] === 'string'
        ? settings.projectPaths[0].trim()
        : '';
    return {
      id,
      title: typeof row.title === 'string' ? row.title.trim() : '',
      updatedAt: typeof row.updatedAt === 'number' ? row.updatedAt : typeof row.updated_at === 'number' ? row.updated_at : 0,
      folderId: typeof row.folderId === 'string' && row.folderId ? row.folderId : typeof settings.folderId === 'string' && settings.folderId ? settings.folderId : null,
      projectPath,
      coordinatorId: typeof settings.coordinatorId === 'string' ? settings.coordinatorId.trim() : '',
      busy: row.busy === true,
      messageCount: typeof row.msgCount === 'number' ? row.msgCount : typeof row.message_count === 'number' ? row.message_count : 0,
      model: typeof settings.model === 'string' ? settings.model : typeof settings.preset === 'string' ? settings.preset : '',
    };
  }

  function readConversations() {
    if (lifetime.signal.aborted || typeof conversationsApi?.listPage !== 'function') return;
    conversationsLoaded = true;
    if (parked) { conversationsDirty = true; return; }
    if (conversationsInFlight) { conversationsAgain = true; return; }
    conversationsDirty = false;
    conversationsInFlight = true;
    if (state.conversationsStatus === 'idle' || state.conversationsStatus === 'error') {
      state.conversationsStatus = 'loading';
      onChange();
    }
    void conversationsApi.listPage(0, '', 80).then(raw => {
      if (lifetime.signal.aborted) return;
      const items = Array.isArray((raw as { items?: unknown[] } | null)?.items)
        ? (raw as { items: unknown[] }).items
        : Array.isArray(raw) ? raw : null;
      if (!items) {
        state.conversationsStatus = 'error';
        conversationsDirty = true;
        return;
      }
      const parsed: CatalogConversation[] = [];
      for (const item of items) {
        const row = parseCatalogRow(item);
        if (row) parsed.push(row);
      }
      state.conversations = parsed;
      state.conversationsStatus = 'ready';
    }, (error: { status?: number }) => {
      if (!lifetime.signal.aborted) {
        state.conversationsStatus = 'error';
        if (isRetryableError(error)) conversationsDirty = true;
      }
    }).finally(() => {
      conversationsInFlight = false;
      if (lifetime.signal.aborted) return;
      onChange();
      if (conversationsAgain) {
        conversationsAgain = false;
        if (parked) conversationsDirty = true;
        else readConversations();
      }
    });
  }

  function onVisibility() {
    if (document.hidden || parked) return;
    if (factsStale && !factsPaused) { factsStale = false; readFacts(); }
    if (!missed) return;
    missed = false;
    refreshTeamsForRecovery();
    readActivity();
    if (!state.payrollDate || state.payrollDate === localIsoDate(Date.now())) readPayroll();
    if (conversationsLoaded) readConversations();
  }

  function readFacts(replace = false) {
    if (lifetime.signal.aborted) return;
    if (parked) {
      if (factsSupported) factsDirty = true;
      return;
    }
    if (factsInFlight) {
      if (!replace || factsRecovering) { factsAgain = true; return; }
      factsFlight?.abort(); factsFlight = null; factsInFlight = false; factsAgain = false;
    }
    factsDirty = false;
    factsStale = false;
    const controller = new AbortController();
    factsFlight = controller; factsInFlight = true; factsRecovering = replace;
    factsUnanswered = !store.view();
    state.loading = discovering || factsUnanswered;
    state.factsStatus = 'loading'; state.factsError = '';
    onChange();
    const valid = () => !lifetime.signal.aborted && factsFlight === controller && !controller.signal.aborted;
    void project.routerOffice(controller.signal).then(snapshot => {
      if (!valid()) return;
      const before = store.view()?.facts ?? null;
      store.reset(snapshot);
      factsSupported = true; factsFailureStatus = 0;
      factsInFlight = false;
      state.factsStatus = 'ready';
      if (before) {
        const changes = changedFacts(before, store.view()!.facts);
        if (!parked && document.hidden) missed ||= changes.length > 0;
        else for (const change of changes) factEffect(change.fact, change.state);
      } else {
        // Hydrate any deferred team sources that have live facts not yet covered
        // by the batched coordination summary (or when the server lacked it).
        for (const fact of store.view()?.facts.values() ?? []) {
          const team = teamFor(fact);
          if (!team) continue;
          if (fact.fact === 'busy') {
            const listed = fact.conversationId === team.leadId
              || Boolean(team.team.value?.conversations.some(member => member.conversationId === fact.conversationId));
            if (team.team.status === 'idle' || !listed) refresh(team, 'team');
            if (team.assignments.status === 'idle') refresh(team, 'assignments');
          } else if (fact.fact === 'board') {
            const boardRev = team.progress.value?.board?.revision ?? 0;
            const factRev = typeof fact.revision === 'number' ? fact.revision : 0;
            if (team.progress.status === 'idle' || (factRev > 0 && boardRev < factRev)) {
              refresh(team, 'progress');
            }
          } else if (fact.fact === 'report' && fact.source === 'coordinator_report') {
            const knownTurnId = team.reports.value?.latest?.turnId || '';
            if (team.reports.status === 'idle' || (fact.turnId && knownTurnId !== fact.turnId)) {
              refresh(team, 'reports');
            }
          } else if (fact.fact === 'document' && team.assignments.status === 'idle') {
            refresh(team, 'assignments');
          }
        }
      }
      for (const frame of heldFrames.splice(0)) applyFrame(frame);
    }, (error: { status?: number }) => {
      if (!valid()) return;
      factsInFlight = false;
      // An older server has no office facts: the derived reads stay the source.
      factsFailureStatus = typeof error?.status === 'number' ? error.status : 0;
      if (factsFailureStatus === 404) {
        // An older native server has no office facts endpoint. Its absence is
        // a supported fallback, not an office failure: hints and each team's
        // derived reads stay the source, so do not block the office on retry.
        factsSupported = false;
        state.factsStatus = 'ready';
        state.factsError = '';
        store.clear();
        heldFrames.length = 0;
      } else {
        state.factsStatus = 'error';
        state.factsError = factsFailureStatus ? `HTTP ${factsFailureStatus}` : '';
        // A denial withdraws the snapshot. A retryable 500/network failure
        // keeps the last authorized facts for reading while its error and
        // retry remain visible.
        if (factsFailureStatus === 401 || factsFailureStatus === 403) {
          store.clear();
          heldFrames.length = 0;
        } else {
          factsDirty = true;
        }
      }
    }).finally(() => {
      if (!valid()) return;
      factsFlight = null; factsRecovering = false;
      state.facts = store.view();
      factsUnanswered = false;
      state.loading = discovering;
      onChange();
      // The first facts answer decides the question source: covered means no per-lead snapshots at all;
      // absent (an older server) or failed reads the teams already waiting, and every later one as it arrives.
      if (!factsCoverDecisions()) {
        const waiting = new Set([...questionsWaiting, ...state.teams]);
        questionsWaiting.clear();
        for (const team of waiting) if (team.questions.status === 'idle') refresh(team, 'questions');
      } else {
        questionsWaiting.clear();
      }
      if (factsAgain) {
        factsAgain = false;
        if (parked) factsDirty = true;
        else readFacts();
      }
    });
  }

  function applyFrame(frame: FactFrame) {
    if (factsPaused) { factsStale = true; return; }
    if (factsInFlight) { heldFrames.push(frame); return; }
    const outcome = store.apply(frame);
    if (outcome.kind === 'resnapshot') {
      if (!factsSupported) return;
      if (parked) factsDirty = true;
      else if (document.hidden) factsStale = true;
      else readFacts();
      return;
    }
    if (outcome.kind !== 'applied') return;
    state.facts = store.view();
    if (parked) {
      factEffect(outcome.fact, outcome.state);
      return;
    }
    if (document.hidden) missed = true; else factEffect(outcome.fact, outcome.state);
    onChange();
  }

  /** The team a fact belongs to: a Worker's lead, the lead itself, its project path, or the team page that lists it. */
  function teamFor(fact: Fact): LiveTeam | undefined {
    const projectKey = fact.projectPath ? trimPath(fact.projectPath) : '';
    return (fact.coordinatorId ? state.teams.find(team => team.leadId === fact.coordinatorId) : undefined)
      || state.teams.find(team => team.leadId === fact.conversationId)
      || (projectKey ? state.teams.find(team => trimPath(team.key) === projectKey) : undefined)
      || state.teams.find(team => team.team.value?.conversations.some(member => member.conversationId === fact.conversationId));
  }

  function factEffect(fact: Fact, change: 'set' | 'cleared') {
    const team = teamFor(fact);
    if (!team) {
      // A freshly delegated Worker may become busy before the team page or placement
      // lists it: refresh project/router member pages so it never stays invisible.
      if (fact.fact === 'busy') {
        if (change === 'set') {
          for (const candidate of state.teams) {
            if (candidate.kind !== 'watchdog') refresh(candidate, 'team');
          }
        }
        scheduleActivityHint();
        if (change === 'cleared') schedulePayrollHint();
      }
      return;
    }
    const listed = fact.conversationId === team.leadId
      || Boolean(team.team.value?.conversations.some(member => member.conversationId === fact.conversationId));
    const knownRow = (id: string) => Boolean(team.assignments.value?.some(row => row.assignmentId === id));
    if (fact.fact === 'busy') {
      if (change === 'set' && !listed) refresh(team, 'team');
      if (fact.assignmentId && (change === 'cleared' || !knownRow(fact.assignmentId))) {
        readRow(team, fact.assignmentId);
      } else if (change === 'cleared' && fact.conversationId !== team.leadId) {
        // When a busy clear carries no assignmentId (e.g. background job or pre-attempt run),
        // converge any local active assignment row for this Worker immediately.
        const staleRow = team.assignments.value?.find(row =>
          row.request.recipientId === fact.conversationId
          && (row.execution?.status === 'running' || row.execution?.status === 'queued' || row.execution?.status === 'waiting'));
        if (staleRow) readRow(team, staleRow.assignmentId);
        else if (team.assignments.value === null) refresh(team, 'assignments');
      }
      if (change === 'cleared' && fact.conversationId === team.leadId) {
        if (!factsCoverDecisions()) refresh(team, 'questions');
      }
      scheduleActivityHint();
      if (change === 'cleared') schedulePayrollHint();
    } else if ((fact.fact === 'report' && fact.source === 'assignment_result') || fact.fact === 'document') {
      if (fact.assignmentId) readRow(team, fact.assignmentId);
      schedulePayrollHint();
    } else if (fact.fact === 'report' && fact.source === 'coordinator_report') {
      refresh(team, 'reports');
      schedulePayrollHint();
    }
    else if (fact.fact === 'decision') {
      if (!factsCoverDecisions()) refresh(team, 'questions');
    }
    else if (fact.fact === 'board') refresh(team, 'progress');
  }

  /** One assignment row (cheap), merged into the team's rows; the walk-in follows from the merged diff. */
  function readRow(team: LiveTeam, assignmentId: string) {
    if (lifetime.signal.aborted) return;
    if (parked) { markRowDirty(team, assignmentId); return; }
    clearRowDirty(team, assignmentId);
    const id = `${team.key}\u0000${assignmentId}`;
    const pending = rowReads.get(id);
    if (pending) { pending.again = true; return; }
    const entry = { again: false };
    rowReads.set(id, entry);
    void project.coordinationAssignments(team.key, undefined, { assignmentId }, lifetime.signal).then(page => {
      const rows = [...(team.assignments.value || [])];
      for (const row of page.assignments) {
        const index = rows.findIndex(each => each.assignmentId === row.assignmentId);
        if (index >= 0) rows[index] = row; else rows.unshift(row);
      }
      team.assignments.value = rows;
      team.assignments.at = Date.now();
    }, (error: { status?: number }) => {
      if (!lifetime.signal.aborted && isRetryableError(error)) markRowDirty(team, assignmentId);
    }).finally(() => {
      rowReads.delete(id);
      if (lifetime.signal.aborted) return;
      onChange();
      if (entry.again) {
        if (parked) markRowDirty(team, assignmentId);
        else readRow(team, assignmentId);
      }
    });
  }

  function addTeamFromSummary(
    kind: TeamKind,
    key: string,
    name: string,
    color: string,
    order: number,
    item: CoordinationProjectSummary,
  ) {
    const existing = state.teams.find(team => team.kind === kind && trimPath(team.key) === trimPath(key));
    if (existing) {
      existing.name = name;
      existing.color = color;
      existing.leadId = item.conversationId;
      existing.order = order;
      existing.summary = null;
      seedTeamFromSummary(existing, item);
      state.teams.sort((a, b) => a.order - b.order);
      onChange();
      return;
    }
    const team: LiveTeam = { key, name, color, kind, leadId: item.conversationId, order, summary: null,
      team: blank(), assignments: blank(), progress: blank(), reports: blank(), questions: blank() };
    seedTeamFromSummary(team, item);
    state.teams.push(team);
    state.teams.sort((a, b) => a.order - b.order);
    onChange();
  }

  function addTeam(
    kind: TeamKind,
    key: string,
    name: string,
    color: string,
    leadId: string,
    order: number,
    summary: RouterProjectSummary | null = null,
  ) {
    if (state.teams.some(team => team.kind === kind && trimPath(team.key) === trimPath(key))) return;
    const team: LiveTeam = { key, name, color, kind, leadId, order, summary,
      team: blank(), assignments: blank(), progress: blank(), reports: blank(), questions: blank() };
    state.teams.push(team);
    state.teams.sort((a, b) => a.order - b.order);
    refreshTeamInitial(team);
  }

  function drainPendingHintsToDirty(): void {
    for (const [team, entry] of hinted.entries()) {
      window.clearTimeout(entry.timer);
      markSourceDirty(team, 'team');
      if (entry.lead) {
        markSourceDirty(team, 'progress');
        markSourceDirty(team, 'reports');
        markSourceDirty(team, 'questions');
      }
    }
    hinted.clear();
    if (payrollHintTimer) {
      window.clearTimeout(payrollHintTimer);
      payrollHintTimer = 0;
      markPayrollDirty();
    }
    if (activityHintTimer) {
      window.clearTimeout(activityHintTimer);
      activityHintTimer = 0;
      activityDirty = true;
    }
    if (conversationsHintQueued && conversationsLoaded) {
      conversationsDirty = true;
    }
  }

  function drainQueuedRefreshesToDirty(): void {
    for (const { team, name } of queuedRefreshes.splice(0)) {
      const slot = team[name] as SourceState<unknown>;
      slot.inFlight = false;
      slot.again = false;
      if (slot.status === 'loading') slot.status = 'idle';
      markSourceDirty(team, name);
    }
  }

  function park(): void {
    if (lifetime.signal.aborted) return;
    activeOnChange = null;
    if (parked) return;
    parked = true;
    if (bgOwnerRegistered) {
      bgOwnerRegistered = false;
      const bus = sharedBgActivityBus();
      bus.liveOwners = Math.max(0, bus.liveOwners - 1);
    }
    if (!hasStarted || !push?.connected()) fullReset = true;
    drainPendingHintsToDirty();
    drainQueuedRefreshesToDirty();
  }

  function resume(nextOnChange?: () => void): void {
    if (lifetime.signal.aborted) return;
    if (nextOnChange) lastOnChange = nextOnChange;
    activeOnChange = lastOnChange;
    if (!parked) return;
    parked = false;
    if (!hasStarted) {
      void start();
      return;
    }
    if (!bgOwnerRegistered) {
      bgOwnerRegistered = true;
      sharedBgActivityBus().liveOwners += 1;
    }
    onChange();
    if (parked || lifetime.signal.aborted) return;
    const needsFullReset = fullReset || !push?.connected();
    const needsDiscovery = summaryDirty || (!state.started && !discoveryRunning);
    const hadMissed = missed;
    const needsFacts = (factsDirty || factsStale) && !factsPaused && factsSupported;
    const needsActivity = activityDirty;
    const needsPayroll = payrollDirty;
    const needsConversations = conversationsDirty && conversationsLoaded;
    const pendingSources = [...dirtySources.entries()].map(([team, names]) => [team, [...names]] as const);
    const pendingRows = [...dirtyRows.entries()].map(([team, ids]) => [team, [...ids]] as const);
    const pendingDeliverables = [...dirtyDeliverables];
    fullReset = false;
    missed = false;
    if (needsFullReset || needsFacts) {
      factsDirty = false;
      factsStale = false;
    }
    summaryDirty = false;
    activityDirty = false;
    payrollDirty = false;
    conversationsDirty = false;
    dirtySources.clear();
    dirtyRows.clear();
    dirtyDeliverables.clear();
    if (needsFullReset) {
      factsSupported = true;
      factsPaused = false;
      payrollSupported = true;
      readFacts(true);
      readPayroll(undefined, true);
      readActivity();
      if (conversationsLoaded) readConversations();
      if (needsDiscovery && !discoveryRunning) void discover();
      refreshTeamsForRecovery();
      for (const listener of [...deliverableListeners]) listener('', 'reconnect');
      return;
    }
    if (needsDiscovery && !discoveryRunning) void discover();
    if (needsFacts) readFacts();
    if (hadMissed) {
      refreshTeamsForRecovery();
      readActivity();
      if (!state.payrollDate || state.payrollDate === localIsoDate(Date.now())) readPayroll();
      if (conversationsLoaded) readConversations();
    } else {
      if (needsActivity) readActivity();
      if (needsPayroll) readPayroll();
      if (needsConversations) readConversations();
      for (const [team, names] of pendingSources) {
        for (const name of names) refresh(team, name);
      }
      for (const [team, ids] of pendingRows) {
        for (const id of ids) readRow(team, id);
      }
    }
    for (const id of pendingDeliverables) {
      for (const listener of [...deliverableListeners]) listener(id);
    }
  }

  async function start() {
    if (lifetime.signal.aborted) return;
    if (hasStarted) {
      if (parked) resume();
      return;
    }
    hasStarted = true;
    parked = false;
    fullReset = false;
    activeOnChange = lastOnChange;
    releases.push(getSharedPageWakeCoordinator().onWake(() => onVisibility()));
    if (push) {
      releases.push(push.subscribe('notify', frame => {
        if (frame?.type === 'conv_changed' && typeof frame.convId === 'string') {
          route(frame.convId);
          schedulePayrollHint();
          scheduleActivityHint();
          if (conversationsLoaded && (parked || !isDocumentEffectivelyHidden(document))) scheduleConversationsHint();
        }
      }));
      releases.push(push.subscribe('project', frame => {
        if ((frame?.kind === 'lead_deliverable' || frame?.kind === 'coordinator_report')
            && typeof frame.conversationId === 'string') {
          if (parked) dirtyDeliverables.add(frame.conversationId);
          else for (const listener of [...deliverableListeners]) listener(frame.conversationId);
          schedulePayrollHint();
          if (frame.kind === 'lead_deliverable') return;
        }
        const source: SourceName | null = frame?.kind === 'coordinator_report' ? 'reports'
          : frame?.kind === 'coordinator_progress' ? 'progress' : null;
        const team = !source ? null
          : typeof frame.projectKey === 'string'
            ? state.teams.find(each => trimPath(each.key) === trimPath(frame.projectKey as string))
            : typeof frame.conversationId === 'string'
              ? state.teams.find(each => each.leadId === frame.conversationId)
              : null;
        if (!team || !source) return;
        if (parked) { markSourceDirty(team, source); return; }
        if (isDocumentEffectivelyHidden(document)) { missed = true; return; }
        refresh(team, source);
      }));
      releases.push(push.subscribe('office', frame => {
        if (frame?.type === 'office.fact') applyFrame(frame as unknown as FactFrame);
      }));
      releases.push(push.onReconnect(() => {
        // Cancel stale coalesced hint timers so fresh reconnect reads converge immediately.
        for (const entry of hinted.values()) window.clearTimeout(entry.timer);
        hinted.clear();
        if (payrollHintTimer) { window.clearTimeout(payrollHintTimer); payrollHintTimer = 0; }
        if (activityHintTimer) { window.clearTimeout(activityHintTimer); activityHintTimer = 0; }
        if (parked) {
          fullReset = true;
          factsPaused = false;
          factsStale = false;
          // Drop stranded pre-reconnect flights so resume starts clean recovery reads.
          factsFlight?.abort(); factsFlight = null; factsInFlight = false; factsRecovering = false; factsAgain = false;
          heldFrames.length = 0;
          payrollFlight?.abort(); payrollFlight = null; payrollInFlight = false; payrollAgain = false;
          return;
        }
        // Frames may have been lost, and a restarted server may now have office facts.
        factsSupported = true;
        factsPaused = false; factsStale = false;
        payrollSupported = true;
        readFacts(true);
        readPayroll();
        readActivity();
        if (conversationsLoaded) readConversations();
        refreshTeamsForRecovery();
        for (const listener of [...deliverableListeners]) listener('', 'reconnect');
      }));
    }
    if (!bgOwnerRegistered) {
      bgOwnerRegistered = true;
      sharedBgActivityBus().liveOwners += 1;
    }
    readFacts();
    readActivity();
    try {
      await discover();
    } finally {
      if (!lifetime.signal.aborted && !payrollInFlight && state.payrollStatus === 'idle') {
        if (parked) markPayrollDirty();
        else readPayroll();
      }
    }
  }

  async function discover(isRetry = false) {
    if (discoveryRunning) return;
    discoveryRunning = true; discovering = true; summaryDirty = false; state.error = ''; state.loading = true; onChange();
    let failed = false;
    try {
      const seen = new Set<string>();
      const readFolders = async (): Promise<FolderItem[]> => {
        if (!isRetry) {
          const areLoaded = readLiveRuntimeBinding('areFoldersLoaded');
          const readCached = readLiveRuntimeBinding('getFolders');
          if (typeof areLoaded === 'function' && (areLoaded as () => boolean)() && typeof readCached === 'function') {
            const cached = (readCached as () => unknown)();
            if (Array.isArray(cached)) return cached as FolderItem[];
          }
        }
        return folders.list().then(items => items as FolderItem[]).catch((error: { status?: number }) => {
          if (error?.status !== 404) failed = true; return [] as FolderItem[];
        });
      };

      type SummaryOutcome =
        | { kind: 'ok'; data: CoordinationSummary }
        | { kind: 'unsupported' }
        | { kind: 'failed' };

      const loadCoordinationSummary = async (): Promise<SummaryOutcome> => {
        if (typeof project.coordinationSummary !== 'function') return { kind: 'unsupported' };
        try {
          const data = await project.coordinationSummary(lifetime.signal);
          if (lifetime.signal.aborted) return { kind: 'failed' };
          if (!data || typeof data !== 'object' || !Array.isArray(data.projects)) {
            return { kind: 'unsupported' };
          }
          if (data.router?.availability === 'available' && data.router.conversationId && data.router.projectPath) {
            seen.add(trimPath(data.router.projectPath));
            addTeamFromSummary('router', data.router.projectPath, '', ROUTER_COLOR, -1, data.router);
          }
          if (data.watchdog?.availability === 'available' && data.watchdog.conversationId && data.watchdog.projectPath) {
            seen.add(trimPath(data.watchdog.projectPath));
            addTeamFromSummary('watchdog', data.watchdog.projectPath, '', WATCHDOG_COLOR, Number.MAX_SAFE_INTEGER, data.watchdog);
          }
          return { kind: 'ok', data };
        } catch (error: unknown) {
          const status = (error as { status?: number } | null)?.status;
          if (status === 404) return { kind: 'unsupported' };
          if (!lifetime.signal.aborted) failed = true;
          return { kind: 'failed' };
        }
      };

      const foldersPromise = readFolders();
      const summaryOutcome = await loadCoordinationSummary();
      if (lifetime.signal.aborted) return;

      if (summaryOutcome.kind === 'ok') {
        const folderItems = await foldersPromise;
        if (lifetime.signal.aborted) return;
        const ordered = [...folderItems].sort((a, b) => (a.order ?? 0) - (b.order ?? 0));
        state.folders = ordered;
        const candidates: Array<{ path: string; folder: FolderItem }> = [];
        for (const preferPrimary of [true, false]) for (const folder of ordered) {
          for (const path of folder.projectPaths || []) {
            const norm = trimPath(path);
            if (!norm || seen.has(norm) || (preferPrimary && trimPath(folder.projectPath || '') !== norm)) continue;
            seen.add(norm); candidates.push({ path, folder });
          }
        }
        state.started = true; onChange();
        const summaryByPath = new Map<string, CoordinationProjectSummary>();
        for (const item of summaryOutcome.data.projects) {
          if (item?.projectPath) summaryByPath.set(trimPath(item.projectPath), item);
        }
        candidates.forEach(({ path, folder }, index) => {
          const item = summaryByPath.get(trimPath(path));
          if (!item || item.availability !== 'available' || !item.conversationId) return;
          addTeamFromSummary('project', path, folder.name, folder.color || TEAM_COLORS[index % TEAM_COLORS.length], index, item);
        });
        if (!state.teams.length) state.error = failed ? 'load-failed' : 'no-teams';
        return;
      }

      if (summaryOutcome.kind === 'failed') {
        const folderItems = await foldersPromise;
        if (lifetime.signal.aborted) return;
        state.folders = [...folderItems].sort((a, b) => (a.order ?? 0) - (b.order ?? 0));
        state.started = true; onChange();
        if (!state.teams.length) state.error = failed ? 'load-failed' : 'no-teams';
        return;
      }

      if (parked) { summaryDirty = true; return; }
      // Older server without GET /api/v4/project/coordination/summary: fall back to
      // routerProjects + globalRouter + routerWatchdog without waiting on folders.
      let routerProjectMap: Map<string, RouterProjectSummary> | null = null;
      const loadRouterProjects = async (): Promise<Map<string, RouterProjectSummary> | null> => {
        if (typeof project.routerProjects !== 'function') return null;
        try {
          const map = new Map<string, RouterProjectSummary>();
          let cursor: string | undefined;
          const seenCursors = new Set<string>();
          do {
            if (parked) { summaryDirty = true; return null; }
            const page = await project.routerProjects(cursor, lifetime.signal);
            if (lifetime.signal.aborted) return null;
            for (const item of page?.projects || []) {
              if (item?.projectPath) map.set(trimPath(item.projectPath), item);
            }
            const next = typeof page?.nextCursor === 'string' && page.nextCursor ? page.nextCursor : undefined;
            if (!next || seenCursors.has(next)) break;
            seenCursors.add(next);
            cursor = next;
          } while (!lifetime.signal.aborted);
          return map;
        } catch {
          return null;
        }
      };
      const [folderItems, batchedProjects] = await Promise.all([
        foldersPromise,
        loadRouterProjects(),
        project.globalRouter(lifetime.signal).catch((error: { status?: number }) => {
          if (error?.status !== 404) failed = true; return null;
        }).then(router => {
          if (lifetime.signal.aborted || router?.availability !== 'available' || !router.conversationId || !router.projectPath) return;
          seen.add(router.projectPath);
          addTeam('router', router.projectPath, '', ROUTER_COLOR, router.conversationId, -1);
        }),
        project.routerWatchdog(lifetime.signal).catch((error: { status?: number }) => {
          if (error?.status !== 404) failed = true; return null;
        }).then(watchdog => {
          if (lifetime.signal.aborted || watchdog?.availability !== 'available' || !watchdog.conversationId || !watchdog.projectPath) return;
          seen.add(watchdog.projectPath);
          addTeam('watchdog', watchdog.projectPath, '', WATCHDOG_COLOR, watchdog.conversationId, Number.MAX_SAFE_INTEGER);
        }),
      ]);
      routerProjectMap = batchedProjects;
      if (lifetime.signal.aborted) return;
      const candidates: Array<{ path: string; folder: FolderItem }> = [];
      const ordered = [...folderItems].sort((a, b) => (a.order ?? 0) - (b.order ?? 0));
      state.folders = ordered;
      for (const preferPrimary of [true, false]) for (const folder of ordered) {
        for (const path of folder.projectPaths || []) {
          if (seen.has(path) || (preferPrimary && folder.projectPath !== path)) continue;
          seen.add(path); candidates.push({ path, folder });
        }
      }
      state.started = true; onChange();
      if (routerProjectMap) {
        candidates.forEach(({ path, folder }, index) => {
          const summary = routerProjectMap!.get(trimPath(path));
          if (!summary || summary.availability !== 'available' || !summary.coordinatorConversationId) return;
          addTeam('project', path, folder.name, folder.color || TEAM_COLORS[index % TEAM_COLORS.length],
            summary.coordinatorConversationId, index, summary);
        });
      } else {
        await runWithConcurrency(candidates, WORLD_READ_CONCURRENCY, lifetime.signal, async ({ path, folder }, index) => {
          if (parked) { summaryDirty = true; return; }
          const binding = await project.coordination(path, lifetime.signal).catch((error: { status?: number }) => {
            if (error?.status !== 404) failed = true; return null;
          });
          if (lifetime.signal.aborted || binding?.availability !== 'available' || !binding.conversationId) return;
          addTeam('project', path, folder.name, folder.color || TEAM_COLORS[index % TEAM_COLORS.length], binding.conversationId, index);
        });
      }
      if (!state.teams.length) state.error = failed ? 'load-failed' : 'no-teams';
    } finally {
      discoveryRunning = false;
      if (!lifetime.signal.aborted) {
        if (failed) summaryDirty = true;
        discovering = false;
        state.loading = factsUnanswered;
        onChange();
      }
    }
  }

  return {
    state, start, park, resume,
    refreshAll: () => { for (const team of state.teams) refreshTeam(team); readPayroll(); readActivity(); if (conversationsLoaded) readConversations(); },
    retryDiscovery: () => { if (!discoveryRunning) { if (parked) summaryDirty = true; else void discover(true); } },
    ensureTeamDetails,
    refreshTeamProgress,
    readPayroll: (date?: string) => readPayroll(date),
    readActivity,
    readConversations,
    cancelFacts: () => {
      if (!factsFlight) return;
      factsFlight.abort(); factsFlight = null; factsInFlight = false; factsRecovering = false;
      factsAgain = false; factsDirty = false; factsPaused = true; heldFrames.length = 0;
      factsUnanswered = false; state.loading = discovering;
      state.facts = store.view(); state.factsStatus = 'cancelled'; state.factsError = '';
      onChange();
    },
    retryFacts: () => {
      if (factsFlight) return;
      factsPaused = false; factsStale = false; factsDirty = false; factsSupported = true;
      readFacts(true);
    },
    deliverables: {
      read: (conversationId, projectPath, cursor, signal) =>
        project.leadDeliverables(conversationId, projectPath, cursor ? { cursor } : {}, signal),
      subscribe(changed) {
        deliverableListeners.add(changed);
        return () => { deliverableListeners.delete(changed); };
      },
    },
    stop: () => {
      activeOnChange = null;
      lastOnChange = null;
      parked = false;
      fullReset = false;
      factsDirty = false;
      activityDirty = false;
      payrollDirty = false;
      summaryDirty = false;
      conversationsDirty = false;
      dirtySources.clear();
      dirtyRows.clear();
      dirtyDeliverables.clear();
      heldFrames.length = 0;
      questionsWaiting.clear();
      if (bgOwnerRegistered) {
        bgOwnerRegistered = false;
        const bus = sharedBgActivityBus();
        bus.liveOwners = Math.max(0, bus.liveOwners - 1);
      }
      lifetime.abort(); factsFlight?.abort(); factsFlight = null;
      payrollFlight?.abort(); payrollFlight = null;
      queuedRefreshes.length = 0;
      if (payrollHintTimer) { window.clearTimeout(payrollHintTimer); payrollHintTimer = 0; }
      if (activityHintTimer) { window.clearTimeout(activityHintTimer); activityHintTimer = 0; }
      deliverableListeners.clear();
      for (const release of releases.splice(0)) release();
      for (const entry of hinted.values()) window.clearTimeout(entry.timer);
      hinted.clear();
    },
  };
}
