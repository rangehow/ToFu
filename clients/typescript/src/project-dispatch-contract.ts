// Project dispatch DAG DTOs and runtime validators for `contracts/api_v4.yaml`.
// Separated from machine-generated `api-v4.generated.ts` so `make contracts`
// owns `api-v4.generated.ts` cleanly without overwriting hand-written validators.

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

// ── Project dispatch DAG (canonical paths from `contracts/api_v4.yaml`) ─────
//
// The retired Python contract generator used to rewrite this file from the
// YAML. It is now maintained by hand against the same canonical contract and
// guarded by `contracts/api_v4.yaml` review; do not add endpoint paths that
// are absent there.

export const PROJECT_TOPOLOGY_BOARD_PATH = '/api/v4/projects/topology-board';

/** Dispatch document identity charset of the storage contract. Ids are used
 * verbatim in the path: the server matches exact ids and does not decode. */
const DISPATCH_ID = /^[A-Za-z0-9._:-]{1,256}$/;

function requireDispatchId(id: string, kind: string): string {
  if (!DISPATCH_ID.test(id)) {
    throw new Error(`Invalid ${kind} id: expected [A-Za-z0-9._:-]{1,256}`);
  }
  return id;
}

export function projectDecisionResolvePath(decisionId: string): string {
  return `/api/v4/projects/decisions/${requireDispatchId(decisionId, 'decision')}/resolve`;
}

export function projectMemoReworkPath(memoId: string): string {
  return `/api/v4/projects/memos/${requireDispatchId(memoId, 'memo')}/rework`;
}

export function projectDirectiveRevokePath(directiveId: string): string {
  return `/api/v4/projects/directives/${requireDispatchId(directiveId, 'directive')}/revoke`;
}

export type RedlineCategory =
  | 'destructive_data_delete'
  | 'external_billing_spend'
  | 'public_release_or_push'
  | 'security_credential_change';

export interface DirectiveOriginKind {
  kind: 'global_router_triage' | 'direct_project_chat' | 'optimistic_memo_rework';
  memo_id?: string;
}

export interface ScopedDirective {
  directiveId: string;
  ownerId: number;
  sourceRouterConvId: string;
  sourceTurnId: string;
  targetProjectPath: string;
  cleanObjective: string;
  constraints: string[];
  originKind: DirectiveOriginKind;
  createdAtMs: number;
  revokedAtMs: number | null;
  revokeReason: string | null;
}

export interface DecisionOption {
  optionId: string;
  label: string;
  impactSummary: string;
}

export type TimeoutFallbackAction =
  | { mode: 'skip_as_safe_noop'; fallback_note: string }
  | { mode: 'apply_conservative_option'; option_id: string }
  | { mode: 'cancel_high_risk_branch'; reason: string };

export type DecisionLifecycleState =
  | { state: 'pending_owner'; expires_at_ms: number; presenter_surface: 'studio_unified_inbox' }
  | { state: 'resolved_by_owner'; chosen_option_id: string; resolved_at_ms: number }
  | { state: 'auto_resolved_on_timeout'; applied_fallback: TimeoutFallbackAction; expired_at_ms: number }
  | { state: 'auto_invalidated_stale'; stale_reason: Record<string, unknown>; invalidated_at_ms: number };

export interface StoredRedlineDecision {
  decisionId: string;
  ownerId: number;
  projectPath: string;
  coordinatorConvId: string;
  taskNodeId: string;
  category: RedlineCategory;
  redlineEvidence: string;
  questionTitle: string;
  options: DecisionOption[];
  timeoutFallback: TimeoutFallbackAction;
  expectedDagRevision: number;
  contextSha256: string;
  createdAtMs: number;
  state: DecisionLifecycleState;
}

export type MemoStatus =
  | { status: 'active_default_applied' }
  | {
      status: 'superseded_by_owner_rework';
      chosen_option_id: string;
      spawned_directive_id: string;
      reworked_at_ms: number;
    };

export interface OptimisticDecisionMemo {
  memoId: string;
  ownerId: number;
  projectPath: string;
  dagRevision: number;
  taskNodeId: string;
  title: string;
  appliedDefaultOption: string;
  alternativeOptions: DecisionOption[];
  reworkObjectiveTemplate: string;
  createdAtMs: number;
  status: MemoStatus;
}

export interface TopologySaturation {
  runningOrVerifyingCount: number;
  maxParallelSlots: number;
  saturationPct: number;
  readyWaitingQuotaCount: number;
  waitingDepsCount: number;
  waitingRedlineCount: number;
  isolatedWorktreesActive: number;
  succeededCount: number;
  failedCount: number;
}

export interface TopologyWaveColumn {
  waveIndex: number;
  nodes: Array<Record<string, unknown>>;
}

export interface TopologyBoardSnapshot {
  dagRevision: number;
  saturation: TopologySaturation;
  waves: TopologyWaveColumn[];
}

export interface ProjectTopologyBoard {
  topology: TopologyBoardSnapshot;
  activeRedlineInbox: StoredRedlineDecision[];
  optimisticMemos: OptimisticDecisionMemo[];
  recentDirectives: ScopedDirective[];
  projectPath?: string;
  dagRevision?: number;
  contextSha256?: string;
}

export interface ResolveDecisionResult {
  decision: StoredRedlineDecision;
  topology: TopologyBoardSnapshot;
  effects?: Record<string, unknown>;
  projectPath?: string;
}

export interface ReworkMemoResult {
  directive: ScopedDirective;
  memo?: OptimisticDecisionMemo;
  projectPath?: string;
}

export interface RevokeDirectiveResult {
  receipt: Record<string, unknown>;
  directive?: ScopedDirective;
  effects?: Record<string, unknown>;
  topology?: TopologyBoardSnapshot;
  projectPath?: string;
}

function requireString(record: Record<string, unknown>, key: string): string {
  const value = record[key];
  if (typeof value !== 'string' || value.length === 0) {
    throw new Error(`Project dispatch DTO requires a non-empty string '${key}'`);
  }
  return value;
}

function requireArray(record: Record<string, unknown>, key: string): unknown[] {
  const value = record[key];
  if (!Array.isArray(value)) {
    throw new Error(`Project dispatch DTO requires an array '${key}'`);
  }
  return value;
}

function requireRecord(record: Record<string, unknown>, key: string): Record<string, unknown> {
  const value = record[key];
  if (!isRecord(value)) {
    throw new Error(`Project dispatch DTO requires an object '${key}'`);
  }
  return value;
}

export function parseScopedDirective(value: unknown): ScopedDirective {
  if (!isRecord(value)) throw new Error('Scoped directive must be an object');
  requireString(value, 'directiveId');
  requireString(value, 'targetProjectPath');
  requireString(value, 'cleanObjective');
  requireRecord(value, 'originKind');
  return value as unknown as ScopedDirective;
}

export function parseStoredRedlineDecision(value: unknown): StoredRedlineDecision {
  if (!isRecord(value)) throw new Error('Redline decision must be an object');
  requireString(value, 'decisionId');
  requireString(value, 'projectPath');
  requireString(value, 'taskNodeId');
  const options = requireArray(value, 'options');
  if (options.length < 2) throw new Error('A redline decision requires at least two options');
  requireRecord(value, 'state');
  return value as unknown as StoredRedlineDecision;
}

export function parseOptimisticDecisionMemo(value: unknown): OptimisticDecisionMemo {
  if (!isRecord(value)) throw new Error('Optimistic memo must be an object');
  requireString(value, 'memoId');
  requireString(value, 'projectPath');
  requireString(value, 'appliedDefaultOption');
  requireRecord(value, 'status');
  return value as unknown as OptimisticDecisionMemo;
}

export function parseTopologyBoardSnapshot(value: unknown): TopologyBoardSnapshot {
  if (!isRecord(value)) throw new Error('Topology board must be an object');
  const saturation = requireRecord(value, 'saturation');
  if (typeof saturation.saturationPct !== 'number') {
    throw new Error('Topology board requires saturation.saturationPct');
  }
  return value as unknown as TopologyBoardSnapshot;
}

export function parseProjectTopologyBoard(value: unknown): ProjectTopologyBoard {
  if (!isRecord(value)) throw new Error('Topology board response must be an object');
  const board = {
    topology: parseTopologyBoardSnapshot(value.topology),
    activeRedlineInbox: requireArray(value, 'activeRedlineInbox')
      .map(parseStoredRedlineDecision),
    optimisticMemos: requireArray(value, 'optimisticMemos')
      .map(parseOptimisticDecisionMemo),
    recentDirectives: requireArray(value, 'recentDirectives')
      .map(parseScopedDirective),
  } as ProjectTopologyBoard;
  if (typeof value.projectPath === 'string') board.projectPath = value.projectPath;
  if (typeof value.dagRevision === 'number') board.dagRevision = value.dagRevision;
  if (typeof value.contextSha256 === 'string') board.contextSha256 = value.contextSha256;
  return board;
}

export function parseResolveDecisionResult(value: unknown): ResolveDecisionResult {
  if (!isRecord(value)) throw new Error('Decision resolution must be an object');
  const result = {
    decision: parseStoredRedlineDecision(value.decision),
    topology: parseTopologyBoardSnapshot(value.topology),
  } as ResolveDecisionResult;
  if (isRecord(value.effects)) result.effects = value.effects;
  if (typeof value.projectPath === 'string') result.projectPath = value.projectPath;
  return result;
}

export function parseReworkMemoResult(value: unknown): ReworkMemoResult {
  if (!isRecord(value)) throw new Error('Memo rework must be an object');
  const result = { directive: parseScopedDirective(value.directive) } as ReworkMemoResult;
  if (isRecord(value.memo)) {
    result.memo = parseOptimisticDecisionMemo(value.memo);
  }
  if (typeof value.projectPath === 'string') result.projectPath = value.projectPath;
  return result;
}

export function parseRevokeDirectiveResult(value: unknown): RevokeDirectiveResult {
  if (!isRecord(value)) throw new Error('Directive revocation must be an object');
  const result = { receipt: requireRecord(value, 'receipt') } as RevokeDirectiveResult;
  if (isRecord(value.directive)) result.directive = parseScopedDirective(value.directive);
  if (isRecord(value.effects)) result.effects = value.effects;
  if (isRecord(value.topology)) result.topology = parseTopologyBoardSnapshot(value.topology);
  if (typeof value.projectPath === 'string') result.projectPath = value.projectPath;
  return result;
}
