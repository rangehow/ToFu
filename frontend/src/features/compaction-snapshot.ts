/**
 * Single canonical compaction presentation, localization, token-composition,
 * and snapshot-structuring authority (Principle 4).
 *
 * Shared by:
 * - Compaction History & Context Snapshot drawer (`compaction-viewer.js` via `compaction-viewer.ts`)
 * - Inline Compaction Block (`conversation/ui/renderers/compaction-block.ts`)
 * - Context Meter (`features/conversation-bar/context-meter.ts`)
 * - Turn Context Rail (`conversation/ui/turn-context-rail/`)
 *
 * Pure module: no DOM mutation except `jumpToCompactionSummary`, no globals,
 * no persistent caches, and zero raw English snake_case leaks into primary UI.
 */

type Message = Record<string, any>;

export type CompactionTranslate = (
  key: string,
  params?: Readonly<Record<string, string | number>>,
) => string;

export type CompactionFallbackTranslate = (
  key: string,
  fallback: string,
  params?: Readonly<Record<string, string | number>>,
) => string;

export type CompactionReasonCategory =
  | 'auto'
  | 'manual'
  | 'skip'
  | 'fallback'
  | 'recovery'
  | 'failure';

export type CompactionStatusTone =
  | 'compacted'
  | 'skipped'
  | 'fallback'
  | 'failed'
  | 'pending';

export type CompactionStrategyKind =
  | 'lossless'
  | 'summary'
  | 'fallback'
  | 'recovery'
  | 'none';

export type SnapshotSegmentKey =
  | 'system'
  | 'tools'
  | 'memoryContext'
  | 'history'
  | 'toolOutputs'
  | 'currentTurn';

export type SnapshotFilterGroup =
  | 'summary'
  | 'conversation'
  | 'tools'
  | 'system';

export interface CompactionReasonInfo {
  readonly code: CanonicalCompactionReasonCode;
  readonly category: CompactionReasonCategory;
  readonly title: string;
  readonly description: string;
  readonly isKnown: boolean;
  readonly rawCode: string;
  readonly rawDetail: string;
}

export interface CompactionStatusInfo {
  readonly tone: CompactionStatusTone;
  readonly label: string;
  readonly rawStatus: string;
}

export interface CompactionStrategyInfo {
  readonly kind: CompactionStrategyKind;
  readonly label: string;
  readonly layerCode: string;
  readonly layerLabel: string;
  readonly rawStrategy: string;
  readonly rawImplementation: string;
}

export interface CompactionPhaseInfo {
  readonly code: string;
  readonly label: string;
}

export interface CompactionPlainExplanation {
  readonly why: string;
  readonly what: string;
  readonly combined: string;
}

export interface SnapshotCompositionSegment {
  readonly key: SnapshotSegmentKey;
  readonly label: string;
  readonly tokens: number;
  readonly pctOfSnapshot: number;
  readonly pctOfWindow: number | null;
  readonly messageCount: number;
}

export interface SnapshotTokenComposition {
  readonly totalTokens: number;
  readonly windowTokens: number | null;
  readonly windowUsagePct: number | null;
  readonly headroomTokens: number | null;
  readonly headroomPctOfWindow: number | null;
  readonly estimated: boolean;
  readonly segments: readonly SnapshotCompositionSegment[];
}

export interface SnapshotPreservedFacts {
  readonly objectiveAnchored: boolean;
  readonly decisions: readonly string[];
  readonly rejectedAlternatives: readonly string[];
  readonly touchedFiles: readonly string[];
  readonly unresolvedThreads: readonly string[];
  readonly hasAny: boolean;
}

export interface SnapshotClassifiedItem {
  readonly index: number;
  readonly role: string;
  readonly producerKind: string;
  readonly filterGroup: SnapshotFilterGroup;
  readonly estimatedTokens: number;
  readonly searchableText: string;
  readonly copyText: string;
  readonly message: Message;
}

export interface SnapshotSections {
  readonly continuitySummary: string;
  readonly preservedFacts: SnapshotPreservedFacts;
  readonly items: readonly SnapshotClassifiedItem[];
}

export interface CompactionTimestampInfo {
  readonly relative: string;
  readonly exact: string;
  readonly combined: string;
}

interface CopyEntry {
  readonly key: string;
  readonly fallback: string;
}

interface ReasonDefinition {
  readonly category: CompactionReasonCategory;
  readonly title: CopyEntry;
  readonly desc: CopyEntry;
}

/**
 * Closed taxonomy mirroring `packages/tofu-compaction/src/receipt.rs`
 * (`CANONICAL_REASON_CODES`) plus `pre_turn` / `mid_turn` aliases.
 */
const REASON_CATALOG = {
  manual: {
    category: 'manual',
    title: { key: 'compaction.reason.manual.title', fallback: 'Manual compaction' },
    desc: { key: 'compaction.reason.manual.desc', fallback: 'Triggered by you to free context space and distill key conversation state.' },
  },
  scheduled_manual: {
    category: 'manual',
    title: { key: 'compaction.reason.scheduled_manual.title', fallback: 'Scheduled manual compaction' },
    desc: { key: 'compaction.reason.scheduled_manual.desc', fallback: 'Ran your scheduled compaction before the next model call without interrupting the active reply.' },
  },
  window_threshold: {
    category: 'auto',
    title: { key: 'compaction.reason.window_threshold.title', fallback: 'Pre-turn auto-compaction' },
    desc: { key: 'compaction.reason.window_threshold.desc', fallback: 'Context approached the model window limit, so earlier history was condensed to leave room to think.' },
  },
  working_set_budget: {
    category: 'auto',
    title: { key: 'compaction.reason.working_set_budget.title', fallback: 'Working-set compaction' },
    desc: { key: 'compaction.reason.working_set_budget.desc', fallback: 'The active working set grew long, so earlier turns were summarized to keep responses sharp and fast.' },
  },
  budget_pressure: {
    category: 'auto',
    title: { key: 'compaction.reason.budget_pressure.title', fallback: 'Context budget compaction' },
    desc: { key: 'compaction.reason.budget_pressure.desc', fallback: 'Context usage grew high, so older turns were compacted to control overhead and keep the session smooth.' },
  },
  dispatch_guard: {
    category: 'auto',
    title: { key: 'compaction.reason.dispatch_guard.title', fallback: 'Pre-send size protection' },
    desc: { key: 'compaction.reason.dispatch_guard.desc', fallback: 'The outgoing request exceeded the safe send ceiling, so older context was trimmed before dispatch.' },
  },
  pricing_tier: {
    category: 'auto',
    title: { key: 'compaction.reason.pricing_tier.title', fallback: 'Pricing-tier optimization' },
    desc: { key: 'compaction.reason.pricing_tier.desc', fallback: 'Prompt size was about to cross a higher pricing tier, so older history was condensed to save cost.' },
  },
  context_overflow: {
    category: 'recovery',
    title: { key: 'compaction.reason.context_overflow.title', fallback: 'Context-overflow compaction' },
    desc: { key: 'compaction.reason.context_overflow.desc', fallback: 'The model reported a context-length overflow, so history was compacted to continue the task.' },
  },
  reactive_overflow: {
    category: 'recovery',
    title: { key: 'compaction.reason.reactive_overflow.title', fallback: 'Overflow auto-recovery' },
    desc: { key: 'compaction.reason.reactive_overflow.desc', fallback: 'The provider rejected an oversized request, so older context was reduced automatically to recover.' },
  },
  force: {
    category: 'auto',
    title: { key: 'compaction.reason.force.title', fallback: 'Policy-triggered compaction' },
    desc: { key: 'compaction.reason.force.desc', fallback: 'Compacted under the active context policy so subsequent turns stay within safe limits.' },
  },
  checkpoint: {
    category: 'auto',
    title: { key: 'compaction.reason.checkpoint.title', fallback: 'Interrupted checkpoint saved' },
    desc: { key: 'compaction.reason.checkpoint.desc', fallback: 'Captured a compact working context during pause or interruption for seamless resumption.' },
  },
  episode_seal: {
    category: 'auto',
    title: { key: 'compaction.reason.episode_seal.title', fallback: 'Episode memory archived' },
    desc: { key: 'compaction.reason.episode_seal.desc', fallback: 'Archived an earlier completed episode into structured memory while keeping original details recallable.' },
  },
  era_rollup: {
    category: 'auto',
    title: { key: 'compaction.reason.era_rollup.title', fallback: 'Multi-episode rollup' },
    desc: { key: 'compaction.reason.era_rollup.desc', fallback: 'Rolled up multiple older episodes into a higher-level timeline summary to keep long-term memory crisp.' },
  },
  fallback_seal: {
    category: 'fallback',
    title: { key: 'compaction.reason.fallback_seal.title', fallback: 'Deterministic fallback archive' },
    desc: { key: 'compaction.reason.fallback_seal.desc', fallback: 'Summary model was unavailable, so a deterministic fallback preserved key goals, touched files, and open threads.' },
  },
  l1_skeleton: {
    category: 'auto',
    title: { key: 'compaction.reason.l1_skeleton.title', fallback: 'Lossless structural folding' },
    desc: { key: 'compaction.reason.l1_skeleton.desc', fallback: 'Folded verbose older tool outputs into compact structural stubs while keeping originals recallable.' },
  },
  l2_summary: {
    category: 'auto',
    title: { key: 'compaction.reason.l2_summary.title', fallback: 'AI summary handoff' },
    desc: { key: 'compaction.reason.l2_summary.desc', fallback: 'Distilled earlier turns into a coherent handoff summary while preserving recent turns verbatim.' },
  },
  pre_turn: {
    category: 'auto',
    title: { key: 'compaction.reason.pre_turn.title', fallback: 'Pre-turn auto-compaction' },
    desc: { key: 'compaction.reason.pre_turn.desc', fallback: 'Before sending the next turn, context was getting full, so earlier history was condensed first.' },
  },
  mid_turn: {
    category: 'auto',
    title: { key: 'compaction.reason.mid_turn.title', fallback: 'Mid-turn tool compaction' },
    desc: { key: 'compaction.reason.mid_turn.desc', fallback: 'Multiple tool calls in this turn generated large outputs, so intermediate records were condensed before continuing.' },
  },
  below_threshold: {
    category: 'skip',
    title: { key: 'compaction.reason.below_threshold.title', fallback: 'No compaction needed' },
    desc: { key: 'compaction.reason.below_threshold.desc', fallback: 'Context is still comfortably below the compaction threshold, so all original messages were kept intact.' },
  },
  no_savings: {
    category: 'skip',
    title: { key: 'compaction.reason.no_savings.title', fallback: 'Skipped — minimal savings' },
    desc: { key: 'compaction.reason.no_savings.desc', fallback: 'Compacting would free very few tokens, so keeping the original messages intact is cleaner.' },
  },
  low_yield: {
    category: 'skip',
    title: { key: 'compaction.reason.low_yield.title', fallback: 'Skipped — low reduction yield' },
    desc: { key: 'compaction.reason.low_yield.desc', fallback: 'Expected token reduction was too small to justify rewriting history, so original details were kept.' },
  },
  cache_negative: {
    category: 'skip',
    title: { key: 'compaction.reason.cache_negative.title', fallback: 'Skipped — prompt cache is cheaper' },
    desc: { key: 'compaction.reason.cache_negative.desc', fallback: 'Prompt cache is warm; compacting now would cost more to rebuild cache than keeping the current prefix.' },
  },
  pricing_unverified: {
    category: 'skip',
    title: { key: 'compaction.reason.pricing_unverified.title', fallback: 'Skipped — pricing unverified' },
    desc: { key: 'compaction.reason.pricing_unverified.desc', fallback: 'Exact model pricing could not be verified, so optional cost-driven compaction was skipped safely.' },
  },
  nothing_foldable: {
    category: 'skip',
    title: { key: 'compaction.reason.nothing_foldable.title', fallback: 'Nothing foldable yet' },
    desc: { key: 'compaction.reason.nothing_foldable.desc', fallback: 'All current messages are recent essentials or anchors, leaving no older span to fold.' },
  },
  nothing_to_compact: {
    category: 'skip',
    title: { key: 'compaction.reason.nothing_to_compact.title', fallback: 'Context is already compact' },
    desc: { key: 'compaction.reason.nothing_to_compact.desc', fallback: 'The conversation context is already lean and does not need further compaction.' },
  },
  open_tool_batch: {
    category: 'skip',
    title: { key: 'compaction.reason.open_tool_batch.title', fallback: 'Deferred — tool calls in flight' },
    desc: { key: 'compaction.reason.open_tool_batch.desc', fallback: 'An active tool-call batch is still open, so compaction waited to keep call/result pairing intact.' },
  },
  economic_declined_over_window: {
    category: 'fallback',
    title: { key: 'compaction.reason.economic_declined_over_window.title', fallback: 'Fallback recovery after window overflow' },
    desc: { key: 'compaction.reason.economic_declined_over_window.desc', fallback: 'Optional summary was declined while over the window limit, so safe deterministic recovery ran instead.' },
  },
  nothing_foldable_over_window: {
    category: 'fallback',
    title: { key: 'compaction.reason.nothing_foldable_over_window.title', fallback: 'Safe trim — no foldable span' },
    desc: { key: 'compaction.reason.nothing_foldable_over_window.desc', fallback: 'No older span could be summarized while over the window limit, so pairing-safe trimming recovered space.' },
  },
  summary_failed_over_window: {
    category: 'fallback',
    title: { key: 'compaction.reason.summary_failed_over_window.title', fallback: 'Fallback recovery after summary failure' },
    desc: { key: 'compaction.reason.summary_failed_over_window.desc', fallback: 'Summarization failed while over the context window, so deterministic recovery stepped in automatically.' },
  },
  deterministic_recovery: {
    category: 'recovery',
    title: { key: 'compaction.reason.deterministic_recovery.title', fallback: 'Deterministic recovery' },
    desc: { key: 'compaction.reason.deterministic_recovery.desc', fallback: 'Safely trimmed older redundant messages or oversized payloads so the conversation could continue.' },
  },
  no_safe_messages_to_drop: {
    category: 'failure',
    title: { key: 'compaction.reason.no_safe_messages_to_drop.title', fallback: 'No safe messages left to drop' },
    desc: { key: 'compaction.reason.no_safe_messages_to_drop.desc', fallback: 'Remaining messages are all essential active context, so trimming stopped to avoid losing key state.' },
  },
  insufficient_reduction: {
    category: 'failure',
    title: { key: 'compaction.reason.insufficient_reduction.title', fallback: 'Still over window after trim' },
    desc: { key: 'compaction.reason.insufficient_reduction.desc', fallback: 'Even after safe trimming, the remaining prompt still exceeds the model window; try splitting the input or starting a new chat.' },
  },
  summary_failed: {
    category: 'failure',
    title: { key: 'compaction.reason.summary_failed.title', fallback: 'Summary generation failed' },
    desc: { key: 'compaction.reason.summary_failed.desc', fallback: 'The summary model did not return a usable result; your original context remains intact.' },
  },
  summary_rate_limited: {
    category: 'failure',
    title: { key: 'compaction.reason.summary_rate_limited.title', fallback: 'Summary service rate-limited' },
    desc: { key: 'compaction.reason.summary_rate_limited.desc', fallback: 'The summary provider rate-limited this request; original context was preserved so you can retry shortly.' },
  },
  summary_provider_unavailable: {
    category: 'failure',
    title: { key: 'compaction.reason.summary_provider_unavailable.title', fallback: 'Summary provider unavailable' },
    desc: { key: 'compaction.reason.summary_provider_unavailable.desc', fallback: 'The summary provider was temporarily unreachable; original context remains intact.' },
  },
  summary_permission_denied: {
    category: 'failure',
    title: { key: 'compaction.reason.summary_permission_denied.title', fallback: 'Summary model permission denied' },
    desc: { key: 'compaction.reason.summary_permission_denied.desc', fallback: 'Current credentials are not authorized for the configured summary model; check your connection permissions.' },
  },
  summary_route_unavailable: {
    category: 'failure',
    title: { key: 'compaction.reason.summary_route_unavailable.title', fallback: 'No summary model available' },
    desc: { key: 'compaction.reason.summary_route_unavailable.desc', fallback: 'No authorized summary model route is currently available; check your summary model and connection settings.' },
  },
  summary_route_revalidation_failed: {
    category: 'failure',
    title: { key: 'compaction.reason.summary_route_revalidation_failed.title', fallback: 'Summary route changed' },
    desc: { key: 'compaction.reason.summary_route_revalidation_failed.desc', fallback: 'The previously chosen summary model or connection changed before execution; review your settings and retry.' },
  },
  summary_incomplete: {
    category: 'failure',
    title: { key: 'compaction.reason.summary_incomplete.title', fallback: 'Incomplete summary discarded' },
    desc: { key: 'compaction.reason.summary_incomplete.desc', fallback: 'The summary stopped mid-stream, so it was discarded to protect accuracy and keep original history intact.' },
  },
  summary_empty: {
    category: 'failure',
    title: { key: 'compaction.reason.summary_empty.title', fallback: 'Empty summary discarded' },
    desc: { key: 'compaction.reason.summary_empty.desc', fallback: 'The summary model returned an empty response, so your original context was left unchanged.' },
  },
  summary_cancelled: {
    category: 'failure',
    title: { key: 'compaction.reason.summary_cancelled.title', fallback: 'Summary cancelled' },
    desc: { key: 'compaction.reason.summary_cancelled.desc', fallback: 'Compaction summarization was cancelled before completion; original context was not modified.' },
  },
  summary_dispatch_failed: {
    category: 'failure',
    title: { key: 'compaction.reason.summary_dispatch_failed.title', fallback: 'Summary request failed' },
    desc: { key: 'compaction.reason.summary_dispatch_failed.desc', fallback: 'An error occurred while calling the summary model; original context was preserved safely.' },
  },
  summary_credentials_unavailable: {
    category: 'failure',
    title: { key: 'compaction.reason.summary_credentials_unavailable.title', fallback: 'Summary credentials unavailable' },
    desc: { key: 'compaction.reason.summary_credentials_unavailable.desc', fallback: 'Valid login or API credentials for the summary model are missing; check your connection settings.' },
  },
  summary_rejected: {
    category: 'failure',
    title: { key: 'compaction.reason.summary_rejected.title', fallback: 'Summary did not pass checks' },
    desc: { key: 'compaction.reason.summary_rejected.desc', fallback: 'The generated summary did not meet size or fidelity checks, so it was rejected and original history was kept.' },
  },
  reconcile_budget_exhausted: {
    category: 'failure',
    title: { key: 'compaction.reason.reconcile_budget_exhausted.title', fallback: 'Compaction step limit reached' },
    desc: { key: 'compaction.reason.reconcile_budget_exhausted.desc', fallback: 'Automatic reconciliation stopped at its per-turn safety bound to avoid stalling the task.' },
  },
  folded_region_changed: {
    category: 'skip',
    title: { key: 'compaction.reason.folded_region_changed.title', fallback: 'Skipped — history changed concurrently' },
    desc: { key: 'compaction.reason.folded_region_changed.desc', fallback: 'The conversation changed while the summary was running, so the stale result was skipped safely.' },
  },
  conversation_not_found: {
    category: 'failure',
    title: { key: 'compaction.reason.conversation_not_found.title', fallback: 'Conversation not found' },
    desc: { key: 'compaction.reason.conversation_not_found.desc', fallback: 'The target conversation is no longer present, so compaction could not proceed.' },
  },
  aborted: {
    category: 'failure',
    title: { key: 'compaction.reason.aborted.title', fallback: 'Compaction aborted' },
    desc: { key: 'compaction.reason.aborted.desc', fallback: 'Compaction stopped before completion; the original conversation context was left untouched.' },
  },
  unknown: {
    category: 'auto',
    title: { key: 'compaction.reason.unknown.title', fallback: 'Context compaction' },
    desc: { key: 'compaction.reason.unknown.desc', fallback: 'The system ran a context compaction pass. Expand the technical receipt below for raw diagnostic codes.' },
  },
} as const satisfies Record<string, ReasonDefinition>;

export type CanonicalCompactionReasonCode = keyof typeof REASON_CATALOG;

export const CANONICAL_COMPACTION_REASON_CODES: readonly CanonicalCompactionReasonCode[] =
  Object.freeze(Object.keys(REASON_CATALOG) as CanonicalCompactionReasonCode[]);

const STATUS_COPY: Readonly<Record<CompactionStatusTone, CopyEntry>> = {
  compacted: { key: 'compaction.status.compacted', fallback: 'Compacted' },
  skipped: { key: 'compaction.status.skipped', fallback: 'Skipped' },
  fallback: { key: 'compaction.status.fallback', fallback: 'Fallback' },
  failed: { key: 'compaction.status.failed', fallback: 'Failed' },
  pending: { key: 'compaction.status.pending', fallback: 'In progress' },
};

const STRATEGY_COPY: Readonly<Record<CompactionStrategyKind, CopyEntry>> = {
  lossless: { key: 'compaction.strategy.lossless', fallback: 'Lossless folding' },
  summary: { key: 'compaction.strategy.summary', fallback: 'AI summary handoff' },
  fallback: { key: 'compaction.strategy.fallback', fallback: 'Fallback archive' },
  recovery: { key: 'compaction.strategy.recovery', fallback: 'Recovery trim' },
  none: { key: 'compaction.strategy.none', fallback: 'Unchanged' },
};

const LAYER_COPY: Readonly<Record<string, CopyEntry>> = {
  L0: { key: 'compaction.layer.L0', fallback: 'L0 · Active context' },
  L1: { key: 'compaction.layer.L1', fallback: 'L1 · Lossless structure' },
  L2: { key: 'compaction.layer.L2', fallback: 'L2 · Episode summary' },
  L3: { key: 'compaction.layer.L3', fallback: 'L3 · Era rollup' },
  recovery: { key: 'compaction.layer.recovery', fallback: 'Recovery layer' },
};

const PHASE_COPY: Readonly<Record<string, CopyEntry>> = {
  pre_turn: { key: 'compaction.phase.pre_turn', fallback: 'Pre-turn' },
  mid_turn: { key: 'compaction.phase.mid_turn', fallback: 'Mid-turn' },
  manual: { key: 'compaction.phase.manual', fallback: 'Manual' },
  background: { key: 'compaction.phase.background', fallback: 'Background' },
  reactive: { key: 'compaction.phase.reactive', fallback: 'Overflow recovery' },
};

const ROUTE_REASON_COPY: Readonly<Record<string, CopyEntry>> = {
  explicit: { key: 'compaction.routeReason.explicit', fallback: 'Selected configured summary model' },
  cheapest_qualified: { key: 'compaction.routeReason.cheapest_qualified', fallback: 'Auto-selected lowest-cost qualified model' },
  main_model: { key: 'compaction.routeReason.main_model', fallback: 'Reused active conversation model' },
  fallback_main: { key: 'compaction.routeReason.fallback_main', fallback: 'Summary model unavailable; fell back to main model' },
  unknown: { key: 'compaction.routeReason.unknown', fallback: 'Selected by default routing policy' },
};

const ROLE_COPY: Readonly<Record<string, CopyEntry>> = {
  system: { key: 'compaction.role.system', fallback: 'System' },
  user: { key: 'compaction.role.user', fallback: 'User' },
  assistant: { key: 'compaction.role.assistant', fallback: 'Assistant' },
  tool: { key: 'compaction.role.tool', fallback: 'Tool output' },
  function: { key: 'compaction.role.function', fallback: 'Function' },
  unknown: { key: 'compaction.role.unknown', fallback: 'Message' },
};

const SEGMENT_COPY: Readonly<Record<SnapshotSegmentKey | 'headroom', CopyEntry>> = {
  system: { key: 'compaction.segment.system', fallback: 'System prompt' },
  tools: { key: 'compaction.segment.tools', fallback: 'Tool definitions' },
  memoryContext: { key: 'compaction.segment.memoryContext', fallback: 'Memory & project context' },
  history: { key: 'compaction.segment.history', fallback: 'Conversation history' },
  toolOutputs: { key: 'compaction.segment.toolOutputs', fallback: 'Tool outputs' },
  currentTurn: { key: 'compaction.segment.currentTurn', fallback: 'Current turn' },
  headroom: { key: 'compaction.segment.headroom', fallback: 'Remaining window' },
};

const EXPLAIN_COPY = {
  heading: { key: 'compaction.explain.heading', fallback: 'Why it ran & what changed' },
  keptPrefix: { key: 'compaction.explain.keptPrefix', fallback: 'Kept {items}' },
  archivedPrefix: { key: 'compaction.explain.archivedPrefix', fallback: 'Condensed {items}' },
  keptObjective: { key: 'compaction.explain.keptObjective', fallback: 'core goal' },
  keptRecentTurns: { key: 'compaction.explain.keptRecentTurns', fallback: '{n} recent turns' },
  keptUserMessages: { key: 'compaction.explain.keptUserMessages', fallback: '{n} key user messages' },
  keptDecisions: { key: 'compaction.explain.keptDecisions', fallback: '{n} pinned decisions' },
  keptFiles: { key: 'compaction.explain.keptFiles', fallback: '{n} touched file paths' },
  keptUnresolved: { key: 'compaction.explain.keptUnresolved', fallback: '{n} open threads' },
  keptDefault: { key: 'compaction.explain.keptDefault', fallback: 'active goals and recent turns' },
  archivedMessages: { key: 'compaction.explain.archivedMessages', fallback: '{n} earlier messages' },
  archivedSpans: { key: 'compaction.explain.archivedSpans', fallback: '{n} historical spans' },
  foldedTools: { key: 'compaction.explain.foldedTools', fallback: '{n} verbose tool rounds' },
  droppedMessages: { key: 'compaction.explain.droppedMessages', fallback: 'trimmed {n} redundant messages' },
  strippedImages: { key: 'compaction.explain.strippedImages', fallback: 'stripped {n} large images' },
  preservedAll: { key: 'compaction.explain.preservedAll', fallback: 'Kept the entire context intact with no history rewritten.' },
  separator: { key: 'compaction.explain.separator', fallback: ', ' },
  clauseJoin: { key: 'compaction.explain.clauseJoin', fallback: '; ' },
} as const;

const TIME_COPY = {
  justNow: { key: 'compaction.time.justNow', fallback: 'Just now' },
  minutesAgo: { key: 'compaction.time.minutesAgo', fallback: '{n}m ago' },
  hoursAgo: { key: 'compaction.time.hoursAgo', fallback: '{n}h ago' },
  daysAgo: { key: 'compaction.time.daysAgo', fallback: '{n}d ago' },
} as const;

function interpolate(
  template: string,
  params?: Readonly<Record<string, string | number>>,
): string {
  if (!params) return template;
  return template.replace(/\{(\w+)\}/g, (match, name: string) => (
    Object.prototype.hasOwnProperty.call(params, name) ? String(params[name]) : match
  ));
}

function resolveCopy(
  entry: CopyEntry,
  translate?: CompactionTranslate | null,
  params?: Readonly<Record<string, string | number>>,
): string {
  if (typeof translate === 'function') {
    const out = translate(entry.key, params);
    if (typeof out === 'string' && out.length > 0 && out !== entry.key) {
      return out;
    }
  }
  return interpolate(entry.fallback, params);
}

/** Adapter for components whose translator signature is `(key, fallback, vars?)`. */
export function adaptFallbackTranslator(
  translate: CompactionFallbackTranslate,
): CompactionTranslate {
  return (key, params) => {
    const out = translate(key, '', params);
    return out && out !== key ? out : key;
  };
}

function cleanString(value: unknown): string {
  return typeof value === 'string' ? value.trim() : '';
}

function positiveInt(value: unknown): number {
  const n = Number(value);
  return Number.isFinite(n) && n > 0 ? Math.round(n) : 0;
}

function nonNegativeInt(value: unknown): number | null {
  const n = Number(value);
  return Number.isFinite(n) && n >= 0 ? Math.round(n) : null;
}

export function formatTokenCompact(value: unknown): string {
  const n = Number(value) || 0;
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(2)}M`;
  if (n >= 100_000) return `${Math.round(n / 1_000)}K`;
  if (n >= 1_000) return `${(n / 1_000).toFixed(1)}K`;
  return String(Math.round(n));
}

/**
 * Normalize any raw backend reason code, trigger, failure code, or legacy
 * English diagnostic string into a closed-taxonomy canonical code.
 * Returns `null` when unrecognized (caller falls back to localized `unknown`).
 */
export function normalizeCompactionReasonCode(
  raw: unknown,
): CanonicalCompactionReasonCode | null {
  const trimmed = cleanString(raw);
  if (!trimmed) return null;
  let normalized = trimmed.toLowerCase();
  if (normalized.startsWith('activity.compaction.failure.')) {
    normalized = normalized.slice('activity.compaction.failure.'.length);
  } else if (normalized.startsWith('activity.compaction.trigger.')) {
    normalized = normalized.slice('activity.compaction.trigger.'.length);
  } else if (normalized.startsWith('compaction.reason.')) {
    normalized = normalized.slice('compaction.reason.'.length);
  }

  if (Object.prototype.hasOwnProperty.call(REASON_CATALOG, normalized)) {
    return normalized as CanonicalCompactionReasonCode;
  }

  switch (normalized) {
    case 'window':
    case 'context_limit':
    case 'context_window':
    case 'auto_window':
    case 'pre_turn_window':
      return 'window_threshold';
    case 'working_set':
    case 'workingset':
    case 'long_conversation':
      return 'working_set_budget';
    case 'dispatchguard':
    case 'dispatch_guard_head_truncate':
    case 'prompt_too_large':
      return 'dispatch_guard';
    case 'reactive':
    case 'overflow_recovery':
    case 'context_overflow_recovery':
      return 'reactive_overflow';
    case 'contextoverflow':
    case 'prompt_too_long':
      return 'context_overflow';
    case 'unified_ledger':
    case 'ledger_episode':
    case 'async_model_summary':
    case 'selective_summary':
    case 'auto_compaction':
      return 'episode_seal';
    case 'deterministic_fallback':
    case 'fallback_deterministic':
    case 'deterministic_recovery_receipt':
      return 'fallback_seal';
    case 'pairing_safe_head_truncate':
    case 'compaction_unavailable_over_window':
      return 'deterministic_recovery';
    case 'summary_pipeline_exception':
      return 'summary_dispatch_failed';
    case 'over_ceiling':
    case 'over ceiling':
    case 'rejected':
      return 'summary_rejected';
    case 'cancelled':
    case 'canceled':
      return 'summary_cancelled';
    case 'suspended_working_context':
      return 'checkpoint';
    case 'scheduled':
    case 'scheduled_working_view':
      return 'scheduled_manual';
    case 'l1':
    case 'l1_fold':
    case 'structural_fold':
    case 'tool_fold':
      return 'l1_skeleton';
    case 'l2':
    case 'handoff_summary':
      return 'l2_summary';
    case 'l3':
    case 'era_seal':
      return 'era_rollup';
    default:
      break;
  }

  if (normalized.includes('pricing tier')) return 'pricing_tier';
  if (normalized.includes('working_set') || normalized.includes('working set')) return 'working_set_budget';
  if (normalized.includes('window threshold') || normalized.includes('context window') || normalized.includes('admission target')) {
    return 'window_threshold';
  }
  if (normalized.includes('prompt too long') || normalized.includes('request body too large') || normalized.includes('too long')) {
    return 'reactive_overflow';
  }
  if (normalized.includes('pricing') && normalized.includes('unverified')) return 'pricing_unverified';
  if (normalized.includes('warm-cache') || normalized.includes('cache_negative') || normalized.includes('cache rewrite')) {
    return 'cache_negative';
  }
  if (normalized.includes('minimum reduction') || normalized.includes('low_yield')) return 'low_yield';
  if (normalized.includes('no foldable') || normalized.includes('nothing_foldable')) return 'nothing_foldable';
  if (normalized.includes('execution batch is still open') || normalized.includes('open_tool_batch')) {
    return 'open_tool_batch';
  }
  if (normalized.includes('budget pressure')) return 'budget_pressure';
  if (normalized.includes('below threshold')) return 'below_threshold';
  if (normalized.includes('no savings') || normalized.includes('minimal savings')) return 'no_savings';
  if (normalized.includes('fallback')) return 'fallback_seal';
  return null;
}

/**
 * Resolve the canonical reason code from an archive row, receipt, or trigger record
 * in strict precedence order. Never leaks raw English strings into primary UI.
 */
export function describeCompactionReason(
  source: Message | string | null | undefined,
  translate?: CompactionTranslate | null,
): CompactionReasonInfo {
  if (typeof source === 'string') {
    const normalized = normalizeCompactionReasonCode(source);
    const code: CanonicalCompactionReasonCode = normalized ?? 'unknown';
    const def = REASON_CATALOG[code];
    return {
      code,
      category: def.category,
      title: resolveCopy(def.title, translate),
      description: resolveCopy(def.desc, translate),
      isKnown: normalized !== null && code !== 'unknown',
      rawCode: cleanString(source),
      rawDetail: '',
    };
  }

  const record = (source && typeof source === 'object') ? source : {};
  const receipt = (record.receipt && typeof record.receipt === 'object') ? record.receipt : record;

  const candidates = [
    cleanString(receipt.reasonCode),
    cleanString(record.reasonCode),
    cleanString(receipt.failure?.code),
    cleanString(receipt.outcomeReason),
    cleanString(receipt.summary?.rejectionReason),
    cleanString(record.reason),
  ].filter(Boolean);

  const strategy = cleanString(receipt.strategy || record.resultStrategy || record.strategy).toLowerCase();
  const implementation = cleanString(receipt.implementation || record.resultImplementation || record.implementation).toLowerCase();
  const trigger = cleanString(receipt.trigger || record.trigger);
  const phase = cleanString(receipt.phase || record.resultPhase || record.phase);
  const status = cleanString(receipt.status || record.resultStatus || record.status).toLowerCase();

  let matched: CanonicalCompactionReasonCode | null = null;
  for (const candidate of candidates) {
    matched = normalizeCompactionReasonCode(candidate);
    if (matched) break;
  }

  if (!matched) {
    if (
      implementation === 'deterministic_fallback'
      || implementation === 'deterministic_recovery_receipt'
      || strategy === 'fallback_seal'
    ) {
      matched = 'fallback_seal';
    } else if (strategy === 'head_truncate' || strategy === 'deterministic_recovery') {
      matched = 'deterministic_recovery';
    } else if (strategy === 'l1_skeleton') {
      matched = 'l1_skeleton';
    }
  }
  if (!matched && trigger) matched = normalizeCompactionReasonCode(trigger);
  if (!matched && phase) matched = normalizeCompactionReasonCode(phase);
  if (!matched && status === 'aborted') matched = 'aborted';
  if (!matched && status === 'failed') matched = 'summary_failed';
  if (!matched && (status === 'skipped' || status === 'declined' || status === 'noop')) {
    matched = 'no_savings';
  }

  const code: CanonicalCompactionReasonCode = matched ?? 'unknown';
  const def = REASON_CATALOG[code];
  const rawCode = cleanString(receipt.reasonCode || record.reasonCode || trigger || status);
  const rawDetail = cleanString(
    receipt.outcomeReason || receipt.summary?.rejectionReason || record.reason,
  );

  return {
    code,
    category: def.category,
    title: resolveCopy(def.title, translate),
    description: resolveCopy(def.desc, translate),
    isKnown: matched !== null && code !== 'unknown',
    rawCode,
    rawDetail,
  };
}

export function describeCompactionStatus(
  source: Message | null | undefined,
  translate?: CompactionTranslate | null,
): CompactionStatusInfo {
  const record = (source && typeof source === 'object') ? source : {};
  const receipt = (record.receipt && typeof record.receipt === 'object') ? record.receipt : record;
  const rawStatus = cleanString(receipt.status || record.resultStatus || record.status).toLowerCase();
  const strategy = cleanString(receipt.strategy || record.resultStrategy || record.strategy).toLowerCase();
  const implementation = cleanString(receipt.implementation || record.resultImplementation || record.implementation).toLowerCase();
  const reason = describeCompactionReason(record, translate);

  let tone: CompactionStatusTone;
  if (rawStatus === 'pending' || rawStatus === 'running' || rawStatus === 'in_progress') {
    tone = 'pending';
  } else if (rawStatus === 'failed' || rawStatus === 'aborted' || rawStatus === 'error') {
    tone = 'failed';
  } else if (rawStatus === 'skipped' || rawStatus === 'declined' || rawStatus === 'noop' || reason.category === 'skip') {
    tone = 'skipped';
  } else if (
    rawStatus === 'fallback'
    || rawStatus === 'degraded'
    || strategy === 'fallback_seal'
    || strategy === 'head_truncate'
    || strategy === 'deterministic_recovery'
    || implementation === 'deterministic_fallback'
    || implementation === 'deterministic_recovery_receipt'
    || reason.category === 'fallback'
  ) {
    tone = 'fallback';
  } else {
    tone = 'compacted';
  }

  return {
    tone,
    label: resolveCopy(STATUS_COPY[tone], translate),
    rawStatus: rawStatus || 'completed',
  };
}

export function describeCompactionStrategy(
  source: Message | null | undefined,
  translate?: CompactionTranslate | null,
): CompactionStrategyInfo {
  const record = (source && typeof source === 'object') ? source : {};
  const receipt = (record.receipt && typeof record.receipt === 'object') ? record.receipt : record;
  const rawStrategy = cleanString(receipt.strategy || record.resultStrategy || record.strategy);
  const rawImplementation = cleanString(receipt.implementation || record.resultImplementation || record.implementation);
  const rawLayer = cleanString(receipt.layer || record.resultLayer || record.layer);
  const status = describeCompactionStatus(record, translate);

  const stratLower = rawStrategy.toLowerCase();
  const implLower = rawImplementation.toLowerCase();

  let kind: CompactionStrategyKind;
  if (status.tone === 'skipped' || status.tone === 'failed' || stratLower === 'none' || stratLower === 'noop') {
    kind = 'none';
  } else if (
    stratLower === 'fallback_seal'
    || implLower === 'deterministic_fallback'
    || implLower === 'deterministic_recovery_receipt'
  ) {
    kind = 'fallback';
  } else if (
    stratLower === 'head_truncate'
    || stratLower === 'deterministic_recovery'
    || stratLower.includes('truncate')
    || implLower.includes('head_truncate')
    || rawLayer === 'recovery'
  ) {
    kind = 'recovery';
  } else if (
    stratLower === 'l1_skeleton'
    || stratLower.includes('skeleton')
    || stratLower.includes('fold')
    || rawLayer === 'L1'
  ) {
    kind = 'lossless';
  } else {
    kind = 'summary';
  }

  const layerCode = rawLayer || (
    kind === 'recovery' ? 'recovery'
      : kind === 'lossless' ? 'L1'
        : kind === 'none' ? 'L0'
          : 'L2'
  );
  const layerEntry = LAYER_COPY[layerCode] ?? LAYER_COPY.L2;

  return {
    kind,
    label: resolveCopy(STRATEGY_COPY[kind], translate),
    layerCode,
    layerLabel: resolveCopy(layerEntry, translate),
    rawStrategy,
    rawImplementation,
  };
}

export function describeCompactionPhase(
  source: Message | string | null | undefined,
  translate?: CompactionTranslate | null,
): CompactionPhaseInfo {
  const raw = typeof source === 'string'
    ? cleanString(source)
    : cleanString(source?.receipt?.phase || source?.resultPhase || source?.phase || source?.trigger);
  const lower = raw.toLowerCase();
  let code = 'pre_turn';
  if (lower === 'mid_turn' || lower === 'mid-turn') code = 'mid_turn';
  else if (lower === 'manual' || lower === 'scheduled_manual') code = 'manual';
  else if (lower === 'background' || lower === 'episode_seal' || lower === 'era_rollup' || lower === 'fallback_seal') {
    code = 'background';
  } else if (lower === 'reactive' || lower === 'reactive_overflow' || lower === 'context_overflow') {
    code = 'reactive';
  } else if (lower === 'pre_turn' || lower === 'pre-turn' || lower === 'window' || lower === 'working_set') {
    code = 'pre_turn';
  }
  const entry = PHASE_COPY[code] ?? PHASE_COPY.pre_turn;
  return { code, label: resolveCopy(entry, translate) };
}

export function describeCompactionRouteReason(
  rawReason: unknown,
  translate?: CompactionTranslate | null,
): string {
  const lower = cleanString(rawReason).toLowerCase();
  if (!lower) return resolveCopy(ROUTE_REASON_COPY.unknown, translate);
  if (lower.includes('explicit') || lower.includes('override') || lower.includes('configured')) {
    return resolveCopy(ROUTE_REASON_COPY.explicit, translate);
  }
  if (lower.includes('cheapest') || lower.includes('qualified')) {
    return resolveCopy(ROUTE_REASON_COPY.cheapest_qualified, translate);
  }
  if (lower.includes('fallback')) {
    return resolveCopy(ROUTE_REASON_COPY.fallback_main, translate);
  }
  if (lower.includes('main')) {
    return resolveCopy(ROUTE_REASON_COPY.main_model, translate);
  }
  return resolveCopy(ROUTE_REASON_COPY.unknown, translate);
}

export function describeCompactionMessageRole(
  role: unknown,
  translate?: CompactionTranslate | null,
): string {
  const lower = cleanString(role).toLowerCase();
  const entry = ROLE_COPY[lower] ?? ROLE_COPY.unknown;
  return resolveCopy(entry, translate);
}

export function describeCompactionLayer(
  layer: unknown,
  translate?: CompactionTranslate | null,
): string {
  const key = cleanString(layer);
  const entry = LAYER_COPY[key] ?? LAYER_COPY.L2;
  return resolveCopy(entry, translate);
}

export function buildCompactionPlainExplanation(
  source: Message | null | undefined,
  translate?: CompactionTranslate | null,
): CompactionPlainExplanation {
  const record = (source && typeof source === 'object') ? source : {};
  const receipt = (record.receipt && typeof record.receipt === 'object') ? record.receipt : record;
  const reason = describeCompactionReason(record, translate);
  const status = describeCompactionStatus(record, translate);

  const why = reason.description;
  if (status.tone === 'skipped' || status.tone === 'failed') {
    const what = resolveCopy(EXPLAIN_COPY.preservedAll, translate);
    return { why, what, combined: `${why} ${what}`.trim() };
  }

  const retention = (receipt.retention && typeof receipt.retention === 'object') ? receipt.retention : {};
  const itemCounts = (receipt.itemCounts && typeof receipt.itemCounts === 'object') ? receipt.itemCounts : {};
  const recovery = (receipt.recovery && typeof receipt.recovery === 'object') ? receipt.recovery : {};
  const ledgerEpisode = (receipt.ledgerEpisode && typeof receipt.ledgerEpisode === 'object') ? receipt.ledgerEpisode : {};

  const sep = resolveCopy(EXPLAIN_COPY.separator, translate);
  const joiner = resolveCopy(EXPLAIN_COPY.clauseJoin, translate);

  const keptParts: string[] = [];
  if (retention.objectiveAnchored === true) {
    keptParts.push(resolveCopy(EXPLAIN_COPY.keptObjective, translate));
  }
  const preservedTurns = positiveInt(itemCounts.preservedTurns ?? retention.preservedTurns);
  if (preservedTurns > 0) {
    keptParts.push(resolveCopy(EXPLAIN_COPY.keptRecentTurns, translate, { n: preservedTurns }));
  }
  const retainedUsers = positiveInt(itemCounts.retainedUserMessages ?? retention.retainedUserMessages);
  if (retainedUsers > 0) {
    keptParts.push(resolveCopy(EXPLAIN_COPY.keptUserMessages, translate, { n: retainedUsers }));
  }
  const decisionsCount = Array.isArray(ledgerEpisode.pinnedDecisions) ? ledgerEpisode.pinnedDecisions.length : 0;
  if (decisionsCount > 0) {
    keptParts.push(resolveCopy(EXPLAIN_COPY.keptDecisions, translate, { n: decisionsCount }));
  }
  const filesList = Array.isArray(retention.recentFiles) && retention.recentFiles.length
    ? retention.recentFiles
    : (Array.isArray(ledgerEpisode.touchedFiles) ? ledgerEpisode.touchedFiles : []);
  if (filesList.length > 0) {
    keptParts.push(resolveCopy(EXPLAIN_COPY.keptFiles, translate, { n: filesList.length }));
  }
  const unresolvedCount = Array.isArray(ledgerEpisode.unresolvedThreads) ? ledgerEpisode.unresolvedThreads.length : 0;
  if (unresolvedCount > 0) {
    keptParts.push(resolveCopy(EXPLAIN_COPY.keptUnresolved, translate, { n: unresolvedCount }));
  }

  const archivedParts: string[] = [];
  const summarizedMsgs = positiveInt(itemCounts.archivedMessages ?? retention.summarizedMessages);
  const msgsBefore = positiveInt(record.msgsBefore ?? record.messagesBefore);
  const msgsAfter = positiveInt(record.msgsAfter ?? record.messagesAfter);
  const inferredArchived = summarizedMsgs || (msgsBefore > msgsAfter ? msgsBefore - msgsAfter : 0);
  if (inferredArchived > 0) {
    archivedParts.push(resolveCopy(EXPLAIN_COPY.archivedMessages, translate, { n: inferredArchived }));
  }
  const archivedSpans = positiveInt(itemCounts.archivedSpans ?? ledgerEpisode.spanCount);
  if (archivedSpans > 0 && inferredArchived === 0) {
    archivedParts.push(resolveCopy(EXPLAIN_COPY.archivedSpans, translate, { n: archivedSpans }));
  }
  const foldedTools = positiveInt(
    itemCounts.foldedToolRounds ?? retention.foldedToolRounds ?? record.foldedToolRounds,
  );
  if (foldedTools > 0) {
    archivedParts.push(resolveCopy(EXPLAIN_COPY.foldedTools, translate, { n: foldedTools }));
  }
  const droppedMsgs = positiveInt(itemCounts.droppedMessages ?? recovery.droppedMessages);
  if (droppedMsgs > 0) {
    archivedParts.push(resolveCopy(EXPLAIN_COPY.droppedMessages, translate, { n: droppedMsgs }));
  }
  const strippedImages = positiveInt(itemCounts.strippedImages ?? recovery.strippedImages);
  if (strippedImages > 0) {
    archivedParts.push(resolveCopy(EXPLAIN_COPY.strippedImages, translate, { n: strippedImages }));
  }

  const clauses: string[] = [];
  if (archivedParts.length > 0) {
    clauses.push(resolveCopy(EXPLAIN_COPY.archivedPrefix, translate, { items: archivedParts.join(sep) }));
  }
  if (keptParts.length > 0) {
    clauses.push(resolveCopy(EXPLAIN_COPY.keptPrefix, translate, { items: keptParts.join(sep) }));
  } else if (archivedParts.length > 0) {
    clauses.push(resolveCopy(EXPLAIN_COPY.keptPrefix, translate, {
      items: resolveCopy(EXPLAIN_COPY.keptDefault, translate),
    }));
  }

  const what = clauses.join(joiner);
  return {
    why,
    what,
    combined: what ? `${why} ${what}` : why,
  };
}

export function formatCompactionTimestamp(
  value: unknown,
  translate?: CompactionTranslate | null,
  nowMs: number = Date.now(),
): CompactionTimestampInfo {
  const numeric = Number(value);
  if (!Number.isFinite(numeric) || numeric <= 0) {
    return { relative: '', exact: '', combined: '' };
  }
  const millis = numeric < 1_000_000_000_000 ? numeric * 1000 : numeric;
  const date = new Date(millis);
  let exact = '';
  try {
    exact = date.toLocaleString(undefined, {
      month: '2-digit',
      day: '2-digit',
      hour: '2-digit',
      minute: '2-digit',
    });
  } catch {
    exact = date.toISOString().slice(5, 16).replace('T', ' ');
  }

  const diffSec = Math.max(0, Math.floor((nowMs - millis) / 1000));
  let relative: string;
  if (diffSec < 60) {
    relative = resolveCopy(TIME_COPY.justNow, translate);
  } else if (diffSec < 3600) {
    relative = resolveCopy(TIME_COPY.minutesAgo, translate, { n: Math.floor(diffSec / 60) });
  } else if (diffSec < 86_400) {
    relative = resolveCopy(TIME_COPY.hoursAgo, translate, { n: Math.floor(diffSec / 3600) });
  } else {
    relative = resolveCopy(TIME_COPY.daysAgo, translate, { n: Math.floor(diffSec / 86_400) });
  }

  return {
    relative,
    exact,
    combined: relative && exact ? `${relative} · ${exact}` : (exact || relative),
  };
}

/** Calibrated character-to-token estimate mirroring `packages/tofu-compaction/src/tokens.rs`. */
function estimateStringTokens(text: string): number {
  if (!text) return 0;
  let ascii = 0;
  let nonAscii = 0;
  for (let i = 0; i < text.length; i += 1) {
    if (text.charCodeAt(i) <= 0x7f) ascii += 1;
    else nonAscii += 1;
  }
  return Math.max(1, Math.ceil(ascii / 4 + nonAscii / 1.5));
}

function extractMessageText(message: Message): string {
  if (!message || typeof message !== 'object') return '';
  if (typeof message.content === 'string') return message.content;
  if (Array.isArray(message.content)) {
    const parts: string[] = [];
    for (const block of message.content) {
      if (block && typeof block === 'object') {
        if (block.type === 'text' && typeof block.text === 'string') {
          parts.push(block.text);
        } else if (block.type === 'image_url') {
          parts.push('[image]');
        }
      }
    }
    return parts.join('\n');
  }
  return '';
}

function estimateToolCallsTokens(message: Message): number {
  if (!Array.isArray(message?.tool_calls) || !message.tool_calls.length) return 0;
  let total = 0;
  for (const call of message.tool_calls) {
    const fn = call?.function || {};
    const name = typeof fn.name === 'string' ? fn.name : '';
    const args = typeof fn.arguments === 'string' ? fn.arguments : JSON.stringify(fn.arguments || {});
    total += estimateStringTokens(name) + estimateStringTokens(args) + 6;
  }
  return total;
}

function estimateContentTokens(message: Message): number {
  if (!message || typeof message !== 'object') return 0;
  let tokens = 4; // role/message framing
  if (typeof message.content === 'string') {
    tokens += estimateStringTokens(message.content);
  } else if (Array.isArray(message.content)) {
    for (const block of message.content) {
      if (block?.type === 'text' && typeof block.text === 'string') {
        tokens += estimateStringTokens(block.text);
      } else if (block?.type === 'image_url') {
        tokens += 256;
      } else if (block != null) {
        tokens += estimateStringTokens(JSON.stringify(block));
      }
    }
  } else if (message.content != null) {
    tokens += estimateStringTokens(JSON.stringify(message.content));
  }
  if (typeof message.thinking === 'string' && message.thinking) {
    tokens += estimateStringTokens(message.thinking);
  }
  return tokens;
}

function isMemoryOrProjectSystemMessage(message: Message): boolean {
  if (message?._isMeta === true) return true;
  const text = extractMessageText(message).toLowerCase();
  return text.includes('<project_context')
    || text.includes('<memory')
    || text.includes('<working_facts')
    || text.includes('<rule_board')
    || text.includes('<compaction_handoff');
}

function isToolDefinitionSystemMessage(message: Message): boolean {
  const text = extractMessageText(message).toLowerCase();
  return text.includes('<tool_definitions')
    || text.includes('available tools:')
    || text.includes('"function_declarations"');
}

/** Strip outer `<compaction_handoff>` XML wrapper & boilerplate guidance for clean human display. */
export function stripHandoffEnvelope(raw: string): string {
  let text = cleanString(raw);
  if (!text) return '';
  text = text.replace(/^<compaction_handoff[^>]*>\s*/i, '');
  text = text.replace(/\s*<\/compaction_handoff>\s*$/i, '');
  text = text.replace(
    /^This is a system-generated summary of earlier conversation history\.[^\n]*\n+/i,
    '',
  );
  return text.trim();
}

/**
 * Compute proportional stacked token composition across 6 semantic categories
 * (System Prompt / Tool Definitions / Memory & Project Context / Conversation History /
 * Tool Outputs / Current Turn) with exact counts and `%` of window & snapshot.
 */
export function computeSnapshotTokenComposition(
  messages: readonly Message[],
  archive: Message = {},
  translate?: CompactionTranslate | null,
): SnapshotTokenComposition {
  const safeMessages = Array.isArray(messages) ? messages : [];
  const kinds = compactionMessageKinds(safeMessages as Message[], archive);
  const rawTokens: Record<SnapshotSegmentKey, number> = {
    system: 0,
    tools: 0,
    memoryContext: 0,
    history: 0,
    toolOutputs: 0,
    currentTurn: 0,
  };
  const counts: Record<SnapshotSegmentKey, number> = {
    system: 0,
    tools: 0,
    memoryContext: 0,
    history: 0,
    toolOutputs: 0,
    currentTurn: 0,
  };

  // Locate start of the trailing active user turn (non-meta user message).
  let currentTurnStart = -1;
  for (let i = safeMessages.length - 1; i >= 0; i -= 1) {
    const m = safeMessages[i];
    if (m?.role === 'user' && m?._isMeta !== true && kinds[i] === 'unknown') {
      currentTurnStart = i;
      break;
    }
  }

  for (let i = 0; i < safeMessages.length; i += 1) {
    const m = safeMessages[i] || {};
    const kind = kinds[i] || 'unknown';
    const role = cleanString(m.role).toLowerCase();
    const contentTok = estimateContentTokens(m);
    const toolCallTok = estimateToolCallsTokens(m);

    if (toolCallTok > 0) {
      rawTokens.toolOutputs += toolCallTok;
      counts.toolOutputs += 1;
    }

    if (kind === 'summary' || kind === 'recovery' || kind === 'history' || kind === 'runtime') {
      rawTokens.memoryContext += contentTok;
      counts.memoryContext += 1;
    } else if (role === 'system') {
      if (isToolDefinitionSystemMessage(m)) {
        rawTokens.tools += contentTok;
        counts.tools += 1;
      } else if (isMemoryOrProjectSystemMessage(m)) {
        rawTokens.memoryContext += contentTok;
        counts.memoryContext += 1;
      } else {
        rawTokens.system += contentTok;
        counts.system += 1;
      }
    } else if (role === 'tool' || role === 'function') {
      rawTokens.toolOutputs += contentTok;
      counts.toolOutputs += 1;
    } else if (currentTurnStart >= 0 && i >= currentTurnStart) {
      rawTokens.currentTurn += contentTok;
      counts.currentTurn += 1;
    } else {
      rawTokens.history += contentTok;
      counts.history += 1;
    }
  }

  const receipt = (archive?.receipt && typeof archive.receipt === 'object') ? archive.receipt : {};
  const budget = (receipt.contextBudget && typeof receipt.contextBudget === 'object') ? receipt.contextBudget : {};
  const tokenBreakdown = (receipt.tokenBreakdown && typeof receipt.tokenBreakdown === 'object')
    ? receipt.tokenBreakdown : {};

  // If the server recorded renderedPromptTokens > tokensAfter, the delta reflects
  // provider-injected system/tool-schema overhead not serialized in postMessages.
  const rawSum = Object.values(rawTokens).reduce((acc, v) => acc + v, 0);
  const authoritativeTotal = positiveInt(tokenBreakdown.after ?? archive?.tokensAfter);
  const scale = rawSum > 0 && authoritativeTotal > 0 ? authoritativeTotal / rawSum : 1;

  const scaled: Record<SnapshotSegmentKey, number> = {
    system: Math.round(rawTokens.system * scale),
    tools: Math.round(rawTokens.tools * scale),
    memoryContext: Math.round(rawTokens.memoryContext * scale),
    history: Math.round(rawTokens.history * scale),
    toolOutputs: Math.round(rawTokens.toolOutputs * scale),
    currentTurn: Math.round(rawTokens.currentTurn * scale),
  };

  // Account for explicit tool-definition overhead when present in context budget.
  const renderedPrompt = positiveInt(budget.renderedPromptTokens);
  if (renderedPrompt > authoritativeTotal && authoritativeTotal > 0 && scaled.tools === 0) {
    const schemaOverhead = renderedPrompt - authoritativeTotal;
    if (schemaOverhead > 0 && schemaOverhead < renderedPrompt * 0.6) {
      scaled.tools = schemaOverhead;
    }
  }

  const totalTokens = Object.values(scaled).reduce((acc, v) => acc + v, 0) || authoritativeTotal;
  const windowTokens = positiveInt(budget.routeWindowTokens ?? budget.hardCeilingTokens) || null;
  const windowUsagePct = windowTokens && totalTokens > 0
    ? Math.min(100, Math.round((totalTokens / windowTokens) * 1000) / 10)
    : null;
  const headroomTokens = windowTokens ? Math.max(0, windowTokens - totalTokens) : null;
  const headroomPctOfWindow = windowTokens && headroomTokens != null
    ? Math.max(0, Math.round((headroomTokens / windowTokens) * 1000) / 10)
    : null;

  const order: readonly SnapshotSegmentKey[] = [
    'system',
    'tools',
    'memoryContext',
    'history',
    'toolOutputs',
    'currentTurn',
  ];

  const segments: SnapshotCompositionSegment[] = order
    .filter((key) => scaled[key] > 0)
    .map((key) => ({
      key,
      label: resolveCopy(SEGMENT_COPY[key], translate),
      tokens: scaled[key],
      pctOfSnapshot: totalTokens > 0
        ? Math.round((scaled[key] / totalTokens) * 1000) / 10
        : 0,
      pctOfWindow: windowTokens
        ? Math.min(100, Math.round((scaled[key] / windowTokens) * 1000) / 10)
        : null,
      messageCount: counts[key],
    }));

  return {
    totalTokens,
    windowTokens,
    windowUsagePct,
    headroomTokens,
    headroomPctOfWindow,
    estimated: cleanString(tokenBreakdown.countKind || archive?.tokenCountKind) !== 'exact',
    segments,
  };
}

function uniqueStrings(values: readonly unknown[], limit = 16): string[] {
  const out: string[] = [];
  const seen = new Set<string>();
  for (const val of values) {
    const str = cleanString(val);
    if (!str || seen.has(str)) continue;
    seen.add(str);
    out.push(str);
    if (out.length >= limit) break;
  }
  return out;
}

function classifyFilterGroup(role: string, kind: string): SnapshotFilterGroup {
  if (kind === 'summary' || kind === 'recovery' || kind === 'history' || kind === 'runtime') {
    return 'summary';
  }
  if (role === 'system') return 'system';
  if (role === 'tool' || role === 'function') return 'tools';
  return 'conversation';
}

function buildMessageCopyText(message: Message): string {
  const parts: string[] = [];
  if (Array.isArray(message.tool_calls) && message.tool_calls.length) {
    for (const tc of message.tool_calls) {
      const name = cleanString(tc?.function?.name) || '?';
      const args = typeof tc?.function?.arguments === 'string'
        ? tc.function.arguments
        : JSON.stringify(tc?.function?.arguments || {});
      parts.push(`${name}(${args})`);
    }
  }
  const text = extractMessageText(message);
  if (text) parts.push(text);
  return parts.join('\n\n').trim();
}

/**
 * Project snapshot messages + archive receipt into scannable, structured UI
 * sections: Active Continuity Summary, Preserved Facts, and filterable items.
 */
export function extractSnapshotSections(
  messages: readonly Message[],
  archive: Message = {},
): SnapshotSections {
  const safeMessages = Array.isArray(messages) ? messages : [];
  const kinds = compactionMessageKinds(safeMessages as Message[], archive);

  let continuitySummary = stripHandoffEnvelope(cleanString(archive?.summary));
  if (!continuitySummary) {
    for (let i = 0; i < safeMessages.length; i += 1) {
      if (kinds[i] === 'summary' || kinds[i] === 'recovery') {
        const candidate = stripHandoffEnvelope(extractMessageText(safeMessages[i]));
        if (candidate) {
          continuitySummary = candidate;
          break;
        }
      }
    }
  }

  const receipt = (archive?.receipt && typeof archive.receipt === 'object') ? archive.receipt : {};
  const retention = (receipt.retention && typeof receipt.retention === 'object') ? receipt.retention : {};
  const ledgerEpisode = (receipt.ledgerEpisode && typeof receipt.ledgerEpisode === 'object')
    ? receipt.ledgerEpisode : {};

  const objectiveAnchored = retention.objectiveAnchored === true;
  const decisions = uniqueStrings(
    Array.isArray(ledgerEpisode.pinnedDecisions) ? ledgerEpisode.pinnedDecisions : [],
  );
  const rejectedAlternatives = uniqueStrings(
    Array.isArray(ledgerEpisode.rejectedAlternatives) ? ledgerEpisode.rejectedAlternatives : [],
  );
  const touchedFiles = uniqueStrings([
    ...(Array.isArray(retention.recentFiles) ? retention.recentFiles : []),
    ...(Array.isArray(ledgerEpisode.touchedFiles) ? ledgerEpisode.touchedFiles : []),
  ]);
  const unresolvedThreads = uniqueStrings(
    Array.isArray(ledgerEpisode.unresolvedThreads) ? ledgerEpisode.unresolvedThreads : [],
  );

  const preservedFacts: SnapshotPreservedFacts = {
    objectiveAnchored,
    decisions,
    rejectedAlternatives,
    touchedFiles,
    unresolvedThreads,
    hasAny: objectiveAnchored
      || decisions.length > 0
      || rejectedAlternatives.length > 0
      || touchedFiles.length > 0
      || unresolvedThreads.length > 0,
  };

  const items: SnapshotClassifiedItem[] = safeMessages.map((m, index) => {
    const msg = m || {};
    const role = cleanString(msg.role).toLowerCase() || 'unknown';
    const producerKind = kinds[index] || 'unknown';
    const filterGroup = classifyFilterGroup(role, producerKind);
    const copyText = buildMessageCopyText(msg);
    const toolNames = Array.isArray(msg.tool_calls)
      ? msg.tool_calls.map((tc: Message) => cleanString(tc?.function?.name)).filter(Boolean).join(' ')
      : '';
    const searchableText = [
      role,
      producerKind,
      cleanString(msg.name),
      toolNames,
      copyText.slice(0, 4000),
    ].filter(Boolean).join(' ').toLowerCase();

    return {
      index,
      role,
      producerKind,
      filterGroup,
      estimatedTokens: estimateContentTokens(msg) + estimateToolCallsTokens(msg),
      searchableText,
      copyText,
      message: msg,
    };
  });

  return {
    continuitySummary,
    preservedFacts,
    items,
  };
}

/** Extract clean scannable key-value preview pairs for tool call arguments without raw JSON wall. */
export function summarizeToolArguments(rawArgs: unknown): {
  readonly summaryPairs: readonly { readonly key: string; readonly value: string }[];
  readonly rawText: string;
} {
  let parsed: Record<string, unknown> | null = null;
  let rawText = '';
  if (typeof rawArgs === 'string') {
    rawText = rawArgs;
    try {
      const val = JSON.parse(rawArgs);
      if (val && typeof val === 'object' && !Array.isArray(val)) {
        parsed = val as Record<string, unknown>;
      }
    } catch {
      parsed = null;
    }
  } else if (rawArgs && typeof rawArgs === 'object' && !Array.isArray(rawArgs)) {
    parsed = rawArgs as Record<string, unknown>;
    try {
      rawText = JSON.stringify(rawArgs, null, 2);
    } catch {
      rawText = '';
    }
  } else if (rawArgs != null) {
    rawText = String(rawArgs);
  }

  const summaryPairs: Array<{ readonly key: string; readonly value: string }> = [];
  if (parsed) {
    const entries = Object.entries(parsed).slice(0, 6);
    for (const [k, v] of entries) {
      let formatted: string;
      if (typeof v === 'string') {
        formatted = v.length > 120 ? `${v.slice(0, 120)}…` : v;
      } else if (typeof v === 'number' || typeof v === 'boolean') {
        formatted = String(v);
      } else if (Array.isArray(v)) {
        formatted = `[${v.length}]`;
      } else if (v && typeof v === 'object') {
        formatted = `{${Object.keys(v).length}}`;
      } else {
        formatted = 'null';
      }
      summaryPairs.push({ key: k, value: formatted });
    }
  }
  return { summaryPairs, rawText };
}

/** Compute exact token savings and reduction percentage from any archive/receipt record. */
export function computeCompactionTokenImpact(source: Message | null | undefined): {
  readonly before: number;
  readonly after: number;
  readonly saved: number;
  readonly reductionPct: number | null;
  readonly afterBarPct: number;
  readonly estimated: boolean;
} {
  const record = (source && typeof source === 'object') ? source : {};
  const receipt = (record.receipt && typeof record.receipt === 'object') ? record.receipt : {};
  const breakdown = (receipt.tokenBreakdown && typeof receipt.tokenBreakdown === 'object')
    ? receipt.tokenBreakdown : {};

  const before = nonNegativeInt(breakdown.before ?? record.tokensBefore) ?? 0;
  const after = nonNegativeInt(breakdown.after ?? record.tokensAfter) ?? 0;
  const saved = before > 0 && after > 0 ? Math.max(0, before - after) : positiveInt(breakdown.saved);
  const explicitPct = nonNegativeInt(breakdown.reductionPct ?? record.reductionPercent ?? record.reductionPct);
  const reductionPct = explicitPct !== null
    ? Math.min(100, explicitPct)
    : (before > 0 && after > 0
      ? Math.max(0, Math.min(100, Math.round(((before - after) / before) * 100)))
      : null);
  const afterBarPct = before > 0 && after > 0
    ? Math.max(4, Math.min(100, Math.round((after / before) * 100)))
    : (after > 0 ? 100 : 0);
  const estimated = cleanString(breakdown.countKind || record.tokenCountKind) !== 'exact';

  return { before, after, saved, reductionPct, afterBarPct, estimated };
}

// ── Retained snapshot helpers (existing public contract) ─────────────────

function producerKind(message: Message, summaryKind: string): string {
  const handoff = message.role === 'user' && message._isMeta === true
    && message._compactionHandoff?.version === 'tofu.compaction-handoff/v1'
    && ['pre_turn', 'mid_turn'].includes(message._compactionHandoff?.phase)
    && typeof message.content === 'string';
  if (handoff) return summaryKind;
  if (message.role === 'assistant' && message._isCompactionSummary === true) return 'summary';
  if (message._isMeta === true && message._retainedUserHistoryVersion === 2
      && Array.isArray(message._retainedUserHistory)) return 'history';
  if (message._isMeta === true) return 'runtime';
  return 'unknown';
}

/** One render-local pass; no persistent cache or repeated per-row batch scans. */
export function compactionMessageKinds(messages: Message[], archive: Message = {}): string[] {
  const summaryKind = archive.receipt?.implementation === 'deterministic_recovery_receipt'
    ? 'recovery' : 'summary';
  const kinds = messages.map(message => producerKind(message || {}, summaryKind));
  for (let start = 0; start < messages.length; start++) {
    const message = messages[start];
    const calls = message?.tool_calls;
    if (message?.role !== 'assistant' || !Array.isArray(calls) || !calls.length) continue;
    let end = start + 1;
    while (end < messages.length && messages[end]?.role === 'tool') end++;
    // Display agrees with the backend legacy boundary: a whole synthetic
    // batch, not one matching call inside an open or mixed execution run.
    let complete = calls.length === end - start - 1;
    const counts = new Map<string, number>();
    if (complete) {
      for (const call of calls) {
        const id = typeof call?.id === 'string' ? call.id.trim() : '';
        if (!id || call?.function?.name !== 'context_compact') {
          complete = false;
          break;
        }
        counts.set(id, (counts.get(id) || 0) + 1);
      }
    }
    for (let index = start + 1; complete && index < end; index++) {
      const rawId = messages[index].tool_call_id;
      const id = typeof rawId === 'string' ? rawId.trim() : '';
      const remaining = counts.get(id) || 0;
      if (!remaining) complete = false;
      else counts.set(id, remaining - 1);
    }
    if (complete) {
      for (let index = start + 1; index < end; index++) kinds[index] = summaryKind;
    }
    start = end - 1;
  }
  return kinds;
}

export function compactionPostExport(archive: unknown, messages: unknown, postSnapshot: unknown) {
  return {
    archive, view: 'post',
    postSnapshot: postSnapshot ?? {
      stage: 'compaction_result', status: Array.isArray(messages) ? 'captured' : 'unavailable',
      includesRuntimeRecomposition: false, includesProviderAdaptation: false,
    },
    postMessages: Array.isArray(messages) ? messages : null,
  };
}

/** Scroll within the existing chronological list, without reordering its rows. */
export function jumpToCompactionSummary(container: HTMLElement): void {
  const target = container.querySelector<HTMLElement>(
    '[data-compaction-summary-card], [data-compaction-kind="summary"], [data-compaction-kind="recovery"]',
  );
  if (!target) return;
  target.tabIndex = -1;
  target.focus({ preventScroll: true });
  target.scrollIntoView?.({ block: 'nearest', behavior: 'auto' });
}

/** Single-authority bundle exposed to lazy runtime presenters via `featureRegistry`. */
export const compactionPresentation = Object.freeze({
  normalizeCompactionReasonCode,
  describeCompactionReason,
  describeCompactionStatus,
  describeCompactionStrategy,
  describeCompactionPhase,
  describeCompactionLayer,
  describeCompactionRouteReason,
  describeCompactionMessageRole,
  buildCompactionPlainExplanation,
  formatCompactionTimestamp,
  formatTokenCompact,
  computeCompactionTokenImpact,
  computeSnapshotTokenComposition,
  extractSnapshotSections,
  stripHandoffEnvelope,
  summarizeToolArguments,
  segmentHeadroomLabel: (translate?: CompactionTranslate | null) => resolveCopy(SEGMENT_COPY.headroom, translate),
  explainHeadingLabel: (translate?: CompactionTranslate | null) => resolveCopy(EXPLAIN_COPY.heading, translate),
});
