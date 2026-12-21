/** project endpoint facade. Owns wire paths and projections; transport/retry policy arrives through explicit ports. */
import type { EndpointPorts, EndpointOptions, JsonObject } from './contracts';
import { createProjectPathWrite } from './project-path-singleflight';

import { buildProjectContinuityEndpoints } from './project-continuity';
import type { CoordinatorProgressHistoryGroup, CoordinatorProgressHistoryPage, LeadDeliverablePage } from '../project-coordination.generated';

import type {
  CoordinatorConversationPage,
  CoordinatorReportState,
  CoordinatorReportReadRequest,
  CoordinationBinding,
  CoordinatorProgressState,
  CoordinatorProgressWaitDiagnostics,
  CoordinatorProgressReviveRequest,
  CoordinatorProgressReviveResponse,
  ProjectMessagePage,
} from '../project-coordination.generated';
export interface CoordinationDeskStatus {
  conversationId: string;
  title: string;
  status: 'running' | 'queued' | 'waiting' | 'blocked' | 'failed';
  busy: boolean;
  grantRevision: number;
  assignmentId?: string;
  resultRevision?: number;
  turnId?: string;
  briefPreview?: string;
  errorSummary?: string;
}
export interface CoordinationSummaryTrophy {
  assignmentId: string;
  recipientId: string;
  title: string;
  resultRevision: number;
  turnId: string;
}
export interface CoordinationSummaryQuestion {
  conversationId: string;
  turnId: string;
  ordinal: number;
  guidanceId: string;
  blocking: boolean;
  question: string;
  defaultText: string;
  createdAt: number;
}
export interface CoordinationSummaryReport {
  turnId: string;
  ordinal: number;
  title: string;
  kind: 'progress' | 'decision' | 'blocked' | 'delivery';
  createdAt: number;
  unread: boolean;
}
export interface CoordinationSummaryProgress {
  board: NonNullable<CoordinatorProgressState['board']>;
  commitments?: CoordinatorProgressState['commitments'];
  translation?: CoordinatorProgressState['translation'];
  taskKeys?: readonly string[];
  progressEvidence?: CoordinatorProgressState['progressEvidence'];
  waitDiagnostics?: CoordinatorProgressWaitDiagnostics;
}
export interface CoordinationProjectSummary {
  kind: 'router' | 'watchdog' | 'project';
  projectPath: string;
  /** Owner-facing name of this coordinator (nullable, and omitted by older servers). */
  coordinatorTitle?: string | null;
  conversationId: string;
  bindingRevision: number;
  availability: 'unbound' | 'available' | 'unavailable';
  busy: boolean;
  activeWorkers: number;
  queueDepth?: number;
  failedWorkers?: number;
  dirtyCheckout?: boolean;
  phase?: string;
  deskStatuses: CoordinationDeskStatus[];
  trophies: CoordinationSummaryTrophy[];
  latestReport: CoordinationSummaryReport | null;
  progress: CoordinationSummaryProgress | null;
  waitDiagnostics?: CoordinatorProgressWaitDiagnostics | null;
  openQuestionsCount: number;
  openQuestions: CoordinationSummaryQuestion[];
}
export interface CoordinationSummary {
  router: CoordinationProjectSummary | null;
  watchdog: CoordinationProjectSummary | null;
  projects: CoordinationProjectSummary[];
}
import type { RouterInstruction, RouterInstructionPage, RouterProjectsPage,
  RouterState, RouterWatchdogState } from '../router.generated';

import type { ProjectDispatchRequest, ProjectDispatchRetry, ProjectDispatchRevoke,
  ProjectDispatchReviewRequest, ProjectDispatchPublishRequest, ProjectDispatchView,
  ProjectDispatchPage, ProjectDispatchListQuery,
  CoordinatorUsageState } from '../project-dispatch.generated';
import type { RouterOfficeFacts, RouterOfficePayroll, RouterOwnerQuestionConfirmation, RouterOwnerQuestionConfirmRequest } from '../router.generated';
import type { ResourceCharter, ResourceCharterPatchPayload } from '../../features/devices/hub-model';
// Bound read-only navigation demand; writes keep their own acknowledgement policy.
const COORDINATION_READ_TIMEOUT_MS = 12_000;

export type FollowUpAction = 'pause' | 'archive' | 'resume';
export type RouterWorkerThinkingDepth = 'off' | 'low' | 'medium' | 'high' | 'xhigh' | 'max';
export interface RouterWorkerPolicyOptions {
  workerModel?: string | null;
  fastWorkerModel?: string | null;
  reviewerModel?: string | null;
  workerThinkingDepth?: RouterWorkerThinkingDepth | null;
}
export interface ProjectFollowUp {
  state: 'active' | 'paused' | 'archiving' | 'archived';
  revision: number;
  reason: string;
  openNodes: { nodeId: string; title: string }[];
  openDecisionIds: string[];
  openAssignmentIds: string[];
}

export type ProjectMemoryKind = 'decision' | 'lesson' | 'context' | 'digest';
export type ProjectMemoryStatus = 'active' | 'superseded' | 'disproved' | 'deleted';
export type ProjectMemoryTrust = 'owner-stated' | 'verified' | 'inferred' | 'disproved';
export type ProjectMemoryReviewState = 'confirmed' | 'pending' | 'rejected';
export type ProjectMemoryGitMode = 'tracked' | 'local_untracked' | 'shadow_repo';

export interface ProjectMemoryCard {
  id: string;
  kind: ProjectMemoryKind;
  title: string;
  summary: string;
  status: ProjectMemoryStatus;
  status_reason?: string | null;
  trust: ProjectMemoryTrust;
  review_state: ProjectMemoryReviewState;
  revision: number;
  owner_locked: boolean;
  created_at: string;
  updated_at: string;
  superseded_by?: string | null;
  tags: string[];
  related_paths: string[];
  recurrence_count: number;
  author_agent: string;
  body: string;
}

export interface ProjectMemoryRule {
  key: string;
  value: string;
  trust: ProjectMemoryTrust;
  owner_locked: boolean;
  revision: number;
  updated_by: string;
  updated_at: string;
}

export interface ProjectMemoryStateDoc {
  revision: number;
  updated_at: string;
  updated_by: string;
  objective: string;
  active_focus: string[];
  open_threads: string[];
  blockers: string[];
  recent_milestones: string[];
  compaction_snapshot: string;
}

export interface ProjectMemoryStaleAnchor {
  path: string;
  reason: string;
}

export interface ProjectMemorySnapshotResponse {
  projectPath: string;
  initialized: boolean;
  boundCoordinatorConversationId: string | null;
  counts: {
    active: number;
    pendingReview: number;
    inactive: number;
    rules: number;
    trash: number;
    stale: number;
  };
  manifest: {
    project_uid: string;
    project_name: string;
    git_mode: ProjectMemoryGitMode;
    revision: number;
    content_digest: string;
    updated_at: string;
  };
  state: ProjectMemoryStateDoc;
  rules: ProjectMemoryRule[];
  items: ProjectMemoryCard[];
  trashItems: ProjectMemoryCard[];
  staleAnchorsById: Record<string, ProjectMemoryStaleAnchor[]>;
}

export interface ProjectMemoryMutationResponse {
  action: string;
  result: unknown;
  snapshot: ProjectMemorySnapshotResponse;
}

export interface ProjectMemorySyncResponse {
  conversationId: string | null;
  report: {
    created_ids: string[];
    skipped_tombstoned: number;
    skipped_duplicate: number;
    skipped_secret: number;
    rules_synced: number;
    rules_skipped_locked: number;
    state_updated: boolean;
  };
  snapshot: ProjectMemorySnapshotResponse;
}

export interface ProjectMemoryImportResponse {
  report: {
    project_uid: string;
    items_imported: number;
    items_updated: number;
    items_skipped_unchanged: number;
    items_skipped_tombstoned: number;
    rules_imported: number;
    state_imported: boolean;
  };
  snapshot: ProjectMemorySnapshotResponse;
}

export interface CoordinatorProgressPruneRequest {
  path: string;
  prune_completed?: boolean;
  prune_cancelled?: boolean;
  prune_limits?: boolean;
  prune_orphaned_dispatches?: boolean;
  cancel_stale_in_progress?: boolean;
  remove_titles?: string[];
  summary?: string;
}

export interface CoordinatorProgressPruneResponse {
  pruned_count: number;
  pruned_completed: number;
  pruned_cancelled: number;
  pruned_limits?: number;
  pruned_orphans: number;
  remaining_count: number;
  revision: number;
  removed_titles: string[];
}

export type { CoordinatorProgressReviveRequest, CoordinatorProgressReviveResponse };

export function createProjectEndpoints(ports: EndpointPorts) {
  const { request, get, post, patch, _idempotentResponseWrite } = ports;
  const setPaths = createProjectPathWrite(request);
  const project = {

    ...buildProjectContinuityEndpoints(ports),
    status:        (convId: string)   => get('/api/v4/project/status'
                                     + (convId ? ('?conv_id=' + encodeURIComponent(convId)) : ''),
                                     { onError: 'null', coalesce: true }),
    setPaths:      (folders: readonly unknown[], readOnlyPaths?: readonly unknown[], recentPaths?: readonly unknown[]) =>
      setPaths(folders, readOnlyPaths, recentPaths),
    setPath:       (path: string)     =>
      request<Response | null>('/api/v4/project/set',
              { method: 'POST', json: { path }, parse: 'response' }),
    clear:         ()         =>
      request<Response | null>('/api/v4/project',
              { method: 'DELETE', parse: 'response', onError: 'null' }),
    recentList:    ()         => get('/api/v4/project/recent', {
      onError: 'null', coalesce: true
    }),
    recentAdd: (path: string) => post('/api/v4/project/recent', { path }),
    recentClear:   ()         =>
      _idempotentResponseWrite('/api/v4/project/recent',
                               { method: 'DELETE' }),
    // Advisory probe: nearest enclosing .git root for a staged folder.
    gitRootHint:   (path: string)   =>
      post('/api/v4/project/git-root-hint', { path }, { onError: 'null' }),
    // Re-key a renamed/moved project (recent + charter + board) to its new path.
    relinkRecent:  (oldPath: string, newPath: string) =>
      post('/api/v4/project/recent/relink', { oldPath, newPath }, { onError: 'null' }),
    rescan:        ()         =>
      request<Response | null>('/api/v4/project/rescan',
              { method: 'POST', parse: 'response' }),
    undo:          (body: JsonObject)     =>
      request<Response | null>('/api/v4/project/undo',
              { method: 'POST', json: body, parse: 'response' }),
    // Re-apply a previously-undone round. Backend requires taskId; the caller
    // MUST also pin the conversation's own projectPath (undo deleted the
    // round's record, so redo resolves the project from the pin, never the
    // globally-active UI project). Mirrors undo's concurrency contract.
    redo:          (body: JsonObject)     =>
      request<Response | null>('/api/v4/project/redo',
              { method: 'POST', json: body, parse: 'response' }),
    browse:        (path: string, showHidden: boolean, opts?: EndpointOptions) =>
      post('/api/v4/project/browse', { path, showHidden: !!showHidden },
           Object.assign({
             timeout: 12000,
             rpcMethod: 'project.browse',
             rpcParams: { path, showHidden: !!showHidden },
           }, opts || {})),
    mkdir:         (parent: string, name: string)     =>
      request<Response | null>('/api/v4/project/mkdir',
              { method: 'POST', json: { parent, name }, parse: 'response' }),
    rmdir:         (path: string)             =>
      request<Response | null>('/api/v4/project/rmdir',
              { method: 'POST', json: { path }, parse: 'response' }),
    write:         (path: string, content: string)    => post('/api/v4/project/write', { path, content }),
    // Binary-safe drop-into-folder. `formData` carries file + dir (+ optional name).
    upload:        (formData: FormData)         =>
      request('/api/v4/project/upload', { method: 'POST', body: formData, timeout: 0 }),
    // Bounded .zip/.tar(.gz) drop → atomic extract into <dir>/<stem>/ + TeX candidates.
    uploadArchive: (formData: FormData)         =>
      request('/api/v4/project/upload-archive', { method: 'POST', body: formData, timeout: 0 }),
    writeApproval: (approvalId: string, approved: boolean) =>
      post('/api/v4/project/write-approval', { approvalId, approved }),
    // Project-brain Activity Feed (read-only). Keyed on the explicit `path`
    // the caller holds — never the server's global active project.
    feed:          (path: string, sinceSeq: string) =>
      get('/api/v4/project/feed',
          { query: { path, since: sinceSeq || 0 }, onError: 'null' }),
    // Charter and Board are read-only projections. Charter mutations only
    // happen through checker-backed human decision promotion below.
    charter:       (path: string) =>
      get('/api/v4/project/charter', { query: { path }, onError: 'null' }),
    board:         (path: string, signal?: AbortSignal) =>
      get('/api/v4/project/board', { query: { path }, signal, timeout: COORDINATION_READ_TIMEOUT_MS, onError: 'null', coalesce: true }),
    coordination: (path: string, signal?: AbortSignal) =>
      get<CoordinationBinding>('/api/v4/project/coordination', { query: { path }, signal, timeout: COORDINATION_READ_TIMEOUT_MS, onError: 'throw', coalesce: true }),
    coordinationSummary: (signal?: AbortSignal) =>
      get<CoordinationSummary>('/api/v4/project/coordination/summary', { signal, timeout: COORDINATION_READ_TIMEOUT_MS, onError: 'throw', coalesce: true }),
    projectFollowUp: (path: string) =>
      get<ProjectFollowUp>('/api/v4/project/coordination/lifecycle',
        { query: { project_path: path }, onError: 'throw', coalesce: true }),
    changeProjectFollowUp: (path: string, action: FollowUpAction, expectedRevision: number, reason: string) =>
      post<ProjectFollowUp>('/api/v4/project/coordination/lifecycle', { action, expectedRevision, reason },
        { query: { project_path: path }, headers: { 'Idempotency-Key': ports.newIdempotencyKey() }, onError: 'throw' }),
    workerConversations: (path: string, cursor?: string, signal?: AbortSignal) =>
      get<CoordinatorConversationPage>('/api/v4/project/coordination/conversations',
        { query: { path, ...(cursor ? { cursor } : {}) }, signal, timeout: COORDINATION_READ_TIMEOUT_MS, onError: 'throw', coalesce: true }),
    coordinatorReports: (path: string, signal?: AbortSignal) =>
      get<CoordinatorReportState>('/api/v4/project/coordination/reports', { query: { path }, signal, timeout: COORDINATION_READ_TIMEOUT_MS, onError: 'throw', coalesce: true }),
    coordinatorBudget: (path: string, signal?: AbortSignal) =>
      get<CoordinatorUsageState>('/api/v4/project/coordination/budget', { query: { path }, signal, timeout: COORDINATION_READ_TIMEOUT_MS, onError: 'throw', coalesce: true }),
    coordinatorProgress: (path: string, signal?: AbortSignal) =>
      get<CoordinatorProgressState>('/api/v4/project/coordination/progress', { query: { path }, signal, timeout: COORDINATION_READ_TIMEOUT_MS, onError: 'throw', coalesce: true }),
    // One page of every task the board ever showed (docs/PROJECT_COORDINATION.md, Task history).
    coordinatorProgressHistory: (path: string, query: { group?: CoordinatorProgressHistoryGroup; q?: string; cursor?: string },
      signal?: AbortSignal) =>
      get<CoordinatorProgressHistoryPage>('/api/v4/project/coordination/progress/history',
        { query: { path, ...query }, signal, timeout: COORDINATION_READ_TIMEOUT_MS, onError: 'throw' }),
    pruneCoordinatorProgress: (body: CoordinatorProgressPruneRequest) =>
      post<CoordinatorProgressPruneResponse>('/api/v4/project/coordination/progress/prune', body,
        { onError: 'throw' }),
    reviveCoordinatorProgress: (body: CoordinatorProgressReviveRequest) =>
      post<CoordinatorProgressReviveResponse>('/api/v4/project/coordination/progress/revive', body,
        { onError: 'throw' }),
    // One page of a lead's deliverables, newest first, optionally one task's (a task key, or 'other');
    // every page summarises the items per task (docs/PROJECT_COORDINATION.md, Lead deliverables).
    // No client deadline: the first projection of a lead's deliverables walks its lane (8-18 s on a loaded
    // host, docs/PROJECT_COORDINATION.md "Lead deliverables"); aborting it at the coordination read deadline
    // showed "unreadable" for a read that was still making progress and discarded the server's warm-up. The
    // caller's own lifetime signal still cancels a read whose panel was left.
    leadDeliverables: (conversationId: string, path: string, query: { cursor?: string; task?: string } = {},
      signal?: AbortSignal) =>
      get<LeadDeliverablePage>('/api/v4/project/coordination/deliverables',
        { query: { conversationId, ...(path ? { path } : {}), ...(query.cursor ? { cursor: query.cursor } : {}),
          ...(query.task ? { task: query.task } : {}) }, signal, onError: 'throw' }),
    markCoordinatorReportRead: (body: CoordinatorReportReadRequest) =>
      post<CoordinatorReportState>('/api/v4/project/coordination/reports/read', body, { onError: 'throw' }),
    coordinationMessages: (path: string, conversationId: string, beforeId = '') =>
      get<ProjectMessagePage>('/api/v4/project/coordination/messages',
        { query: { path, conversation_id: conversationId, before_id: beforeId }, onError: 'throw' }),
    bindCoordinator: (path: string, conversationId: string, expectedRevision: number) =>
      post<CoordinationBinding>('/api/v4/project/coordination/bind', { path, conversationId, expectedRevision },
           { headers: { 'Idempotency-Key': ports.newIdempotencyKey() } }),
    createCoordinator: (path: string, folderId: string, expectedRevision: number) =>
      post<CoordinationBinding>('/api/v4/project/coordination/create', { path, folderId, expectedRevision },
        { headers: { 'Idempotency-Key': ports.newIdempotencyKey() }, onError: 'throw' }),
    // The Global Router is the bound Coordinator of the owner's router home (docs/ROUTER.md).
    globalRouter: (signal?: AbortSignal) =>
      get<RouterState>('/api/v4/router', { signal, timeout: COORDINATION_READ_TIMEOUT_MS, onError: 'throw', coalesce: true }),
    ensureGlobalRouter: async () => {
      const commandId = ports.newIdempotencyKey();
      const response = await _idempotentResponseWrite('/api/v4/router',
        { method: 'POST', json: {}, headers: { 'Idempotency-Key': commandId } });
      if (response?.ok) return await response.json() as RouterState;
      return ports._failRetriedWrite(response, '/api/v4/router', commandId);
    },
    // Worker model of any bound Router (Global or Project); null returns to the owner default.
    routerWorkerModel: (path: string, signal?: AbortSignal) =>
      get<RouterState>('/api/v4/router/worker-model', { query: { path }, signal, timeout: COORDINATION_READ_TIMEOUT_MS, onError: 'throw' }),
    resourceCharter: (path?: string, signal?: AbortSignal) =>
      get<{ charter: ResourceCharter; inherited_from_global: boolean }>('/api/v4/resources/charter', {
        query: path ? { path } : {},
        signal,
        timeout: COORDINATION_READ_TIMEOUT_MS,
        onError: 'throw',
      }),
    saveResourceCharter: (payload: ResourceCharterPatchPayload) =>
      ports.request<{ charter: ResourceCharter; inherited_from_global: boolean }>('/api/v4/resources/charter', {
        method: 'PUT',
        json: payload,
        onError: 'throw',
      }),
    setRouterWorkerModel: (
      path: string,
      workerModel: string | null | RouterWorkerPolicyOptions,
      options?: Omit<RouterWorkerPolicyOptions, 'workerModel'>,
    ) => {
      const policy: RouterWorkerPolicyOptions =
        workerModel !== null && typeof workerModel === 'object'
          ? { ...workerModel, ...options }
          : { workerModel, ...options };
      const body: JsonObject = { path };
      if (policy.workerModel !== undefined) body.workerModel = policy.workerModel;
      if (policy.fastWorkerModel !== undefined) body.fastWorkerModel = policy.fastWorkerModel;
      if (policy.reviewerModel !== undefined) body.reviewerModel = policy.reviewerModel;
      if (policy.workerThinkingDepth !== undefined) body.workerThinkingDepth = policy.workerThinkingDepth;
      return post<RouterState>('/api/v4/router/worker-model', body,
        { headers: { 'Idempotency-Key': ports.newIdempotencyKey() }, onError: 'throw' });
    },
    routerInstructions: (cursor?: string, signal?: AbortSignal) =>
      get<RouterInstructionPage>('/api/v4/router/instructions',
        { query: cursor ? { cursor } : {}, signal, timeout: COORDINATION_READ_TIMEOUT_MS, onError: 'throw' }),
    pauseRouterInstruction: (instructionId: string) =>
      post<RouterInstruction>('/api/v4/router/instructions/pause', { instructionId },
        { headers: { 'Idempotency-Key': ports.newIdempotencyKey() }, onError: 'throw' }),
    resumeRouterInstruction: (instructionId: string) =>
      post<RouterInstruction>('/api/v4/router/instructions/resume', { instructionId },
        { headers: { 'Idempotency-Key': ports.newIdempotencyKey() }, onError: 'throw' }),
    cancelRouterInstruction: (instructionId: string) =>
      post<RouterInstruction>('/api/v4/router/instructions/cancel', { instructionId },
        { headers: { 'Idempotency-Key': ports.newIdempotencyKey() }, onError: 'throw' }),
    // The Router Watchdog is the bound Coordinator of the owner's watchdog path (docs/ROUTER.md R7);
    // its ensure turns health checks on, so the browser has nothing to configure.
    routerWatchdog: (signal?: AbortSignal) =>
      get<RouterWatchdogState>('/api/v4/router/watchdog', { signal, timeout: COORDINATION_READ_TIMEOUT_MS, onError: 'throw', coalesce: true }),
    ensureRouterWatchdog: async () => {
      const commandId = ports.newIdempotencyKey();
      const response = await _idempotentResponseWrite('/api/v4/router/watchdog',
        { method: 'POST', json: {}, headers: { 'Idempotency-Key': commandId } });
      if (response?.ok) return await response.json() as RouterWatchdogState;
      return ports._failRetriedWrite(response, '/api/v4/router/watchdog', commandId);
    },
    // Every bound project's lead with its live activity (get_router_projects); follow nextCursor.
    routerProjects: (cursor?: string, signal?: AbortSignal) =>
      get<RouterProjectsPage>('/api/v4/router/projects',
        { query: cursor ? { cursor } : {}, signal, timeout: COORDINATION_READ_TIMEOUT_MS, onError: 'throw', coalesce: true }),
    // The office facts snapshot (docs/PROJECT_COORDINATION.md "Office team facts"): its
    // streamId and seq order the office.fact push frames that follow it. No client deadline: a
    // cold baseline answers when the server's single-flight first pass ends (13-20 s on
    // 2026-11-13), and abandoning it discards that work; the caller's signal cancels it.
    routerOffice: (signal?: AbortSignal) =>
      get<RouterOfficeFacts>('/api/v4/router/office', { signal, onError: 'throw', coalesce: true }),
    // Owner-scoped daily project & staff spend priced through the shared cost engine.
    routerOfficePayroll: (date?: string, signal?: AbortSignal) =>
      get<RouterOfficePayroll>('/api/v4/router/office/payroll', {
        query: date ? { date } : {},
        signal,
        onError: 'throw',
        coalesce: true,
      }),
    // The owner settles a non-blocking owner question on its stated default (docs/ROUTER.md R10);
    // nothing reaches the lead.
    confirmOwnerQuestionDefault: (body: RouterOwnerQuestionConfirmRequest) =>
      post<RouterOwnerQuestionConfirmation>('/api/v4/router/questions/confirm-default', body,
        { headers: { 'Idempotency-Key': ports.newIdempotencyKey() }, onError: 'throw' }),
    newAssignmentCommandId: () => ports.newIdempotencyKey(),
    coordinationAssignments: (path: string, commandId?: string, options?: Pick<ProjectDispatchListQuery, 'cursor' | 'assignmentId'>, signal?: AbortSignal) =>
      get<ProjectDispatchPage>('/api/v4/project/coordination/assignments',
        { query: { path, ...(commandId ? { commandId } : {}), ...options }, signal, timeout: COORDINATION_READ_TIMEOUT_MS, onError: 'throw', coalesce: true }),
    grantAssignment: (body: ProjectDispatchRequest, commandId: string) =>
      post<ProjectDispatchView>('/api/v4/project/coordination/assignments', body,
        { headers: { 'Idempotency-Key': commandId }, onError: 'throw' }),
    dispatchAssignment: (body: ProjectDispatchRetry) =>
      post<ProjectDispatchView>('/api/v4/project/coordination/assignments/dispatch', body, { onError: 'throw' }),
    revokeAssignment: (body: ProjectDispatchRevoke) =>
      post<ProjectDispatchView>('/api/v4/project/coordination/assignments/revoke', body, { onError: 'throw' }),
    reviewAssignment: (body: ProjectDispatchReviewRequest) =>
      post<ProjectDispatchView>('/api/v4/project/coordination/assignments/review', body, { onError: 'throw' }),

    publishAssignment: (body: ProjectDispatchPublishRequest) =>
      post<ProjectDispatchView>('/api/v4/project/coordination/assignments/publish', body, { onError: 'throw' }),
    brainSummary:  (path: string) =>
      get('/api/v4/project/brain/summary',
          { query: { path }, onError: 'null' }),
    // Portable repo-native project memory (.tofu/memory/) + online compaction sync.
    projectMemory: (path: string, signal?: AbortSignal) =>
      get<ProjectMemorySnapshotResponse>('/api/v4/project/memory',
        { query: { path, staleness: '1' }, signal, timeout: COORDINATION_READ_TIMEOUT_MS, onError: 'throw' }),
    mutateProjectMemory: (body: Record<string, unknown>) =>
      post<ProjectMemoryMutationResponse>('/api/v4/project/memory', body,
        { headers: { 'Idempotency-Key': ports.newIdempotencyKey() }, onError: 'throw' }),
    syncProjectMemory: (path: string, conversationId?: string) =>
      post<ProjectMemorySyncResponse>('/api/v4/project/memory/sync',
        { path, ...(conversationId ? { conversationId } : {}) },
        { headers: { 'Idempotency-Key': ports.newIdempotencyKey() }, onError: 'throw' }),
    exportProjectMemory: (path: string, sourceLabel?: string) =>
      get<{ bundle: Record<string, unknown> }>('/api/v4/project/memory/export',
        { query: { path, ...(sourceLabel ? { sourceLabel } : {}) }, onError: 'throw' }),
    importProjectMemory: (path: string, bundle: Record<string, unknown>) =>
      post<ProjectMemoryImportResponse>('/api/v4/project/memory/import', { path, bundle },
        { headers: { 'Idempotency-Key': ports.newIdempotencyKey() }, onError: 'throw' }),
    // Token-free Git integration control plane. These endpoints never ask an
    // agent to inspect or repair changes: immutable checkpoints are merged by
    // Git, and conflicts/gate failures are surfaced as quarantine records.
    integrationStatus: (path: string) =>
      get('/api/v4/project/integration/status',
          { query: { path }, onError: 'null' }),
    integrationCreate: (path: string, workId: string, title: string) =>
      post('/api/v4/project/integration/create', { path, workId, title: title || '' }),
    integrationRegister: (path: string, workId: string, workspacePath: string, title: string) =>
      post('/api/v4/project/integration/register',
           { path, workId, workspacePath, title: title || '' }),
    integrationCheckpoint: (path: string, workId: string) =>
      post('/api/v4/project/integration/checkpoint', { path, workId }),
    integrationSubmit: (path: string, workId: string) =>
      post('/api/v4/project/integration/submit', { path, workId },
           { headers: { 'Idempotency-Key': ports.newIdempotencyKey() } }),
    integrationRetry: (path: string, workId: string) =>
      post('/api/v4/project/integration/retry', { path, workId },
           { headers: { 'Idempotency-Key': ports.newIdempotencyKey() } }),
    integrationDiscard: (path: string, workId: string) =>
      post('/api/v4/project/integration/discard', { path, workId }),
    integrationPromote: (path: string, acknowledgeHeadDivergence: boolean) =>
      post('/api/v4/project/integration/promote', {
        path, acknowledgeHeadDivergence: !!acknowledgeHeadDivergence,
      }),
    integrationReconcileHead: (path: string) =>
      post('/api/v4/project/integration/reconcile-head', { path }),
    integrationPrune: (path: string) =>
      post('/api/v4/project/integration/prune', { path }),
    brainStatus:   (path: string) =>
      get('/api/v4/project/brain/status', { query: { path }, onError: 'null' }),
    brainWatchList: (path: string) =>
      get('/api/v4/project/brain/watch', { query: { path }, onError: 'null' }),
    brainWatchAdd: (path: string, kind: string, text: string, conversationId: string) =>
      post('/api/v4/project/brain/watch/add', {
        path, kind, text, conversationId: conversationId || '',
      }),
    brainWatchUpdate: (path: string, itemId: string, patch: JsonObject) =>
      post('/api/v4/project/brain/watch/update',
           Object.assign({ path, itemId }, patch || {})),
    brainWatchDelete: (path: string, itemId: string) =>
      post('/api/v4/project/brain/watch/delete', { path, itemId }),
    brainCheckers: (path: string) =>
      get('/api/v4/project/brain/checkers', { query: { path }, onError: 'null' }),
    brainCheckerRegister: (path: string, definition: JsonObject) =>
      post('/api/v4/project/brain/checkers/register', { path, definition }),
    brainCheckerRun: (path: string, checkerId: string, version: number, workId: string) =>
      post('/api/v4/project/brain/checkers/run', {
        path, checkerId, version, workId: workId || '',
      }),
    promoteDecision: (path: string, decision: JsonObject) =>
      post('/api/v4/project/charter/decision/promote',
           Object.assign({ path }, decision || {})),
  };
  return project;
}
