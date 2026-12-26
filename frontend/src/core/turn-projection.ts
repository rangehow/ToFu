/**
 * Conversation-shell reconciliation from authoritative TurnState.
 *
 * This module deliberately projects only catalog/lifecycle metadata. Turn
 * content remains normalized in TurnStore and is selected directly by
 * ConversationSurface; no parallel positional transcript document exists.
 */
import type {
  ConversationQueueItem,
  TurnRecord,
} from '../api/conversation-sync.generated';

import type { TurnStateUpdate } from './turn-state';
import { entityRecordKeys } from './entity-record';

type JsonRecord = Record<string, unknown>;

/** The generated wire DTO is also the normalized store's durable turn shape. */
export type ProjectionTurn = TurnRecord;

export interface LiveRoundUsage {
  attemptId: string;
  value: JsonRecord;
}

export interface TurnProjectionState {
  conversationRevision?: number;
  transport?: string;
  turnsById: Record<string, ProjectionTurn | undefined>;
  laneOrder: Record<string, string[] | undefined>;
  historyByLane?: Record<string, { totalTurns: number } | undefined>;
  commandPending: Record<string, string | null | undefined>;
  liveRoundUsageByTurn: Record<string, LiveRoundUsage | undefined>;
  queueItems?: ReadonlyArray<ConversationQueueItem>;
  livePhase?: unknown;
}

export interface ProjectedConversation extends JsonRecord {
  id?: string;
  _turnProjectionFingerprint?: string;
  _turnLifecycleFingerprint?: string;
  _turnPhaseFingerprint?: string;
  _turnTransport?: string;
  _serverRev?: number;
  _serverTurnCount?: number;
  _turnSnapshotRequired?: boolean;
}

export interface ApplyTurnProjectionInput {
  conversation: ProjectedConversation;
  state: TurnProjectionState;
  active?: boolean;
  domStale?: boolean;
  persist?(conversation: ProjectedConversation): void;
  replaceAll?(conversation: ProjectedConversation): void;
  buildNavigation?(conversation: ProjectedConversation): void;
  renderConversationList?(): void;
  updateSendButton?(): void;
}

function livePhaseFingerprint(phase: unknown): string {
  if (!phase || typeof phase !== 'object') return '';
  const value = phase as JsonRecord;
  const detailArgs = value.detailArgs && typeof value.detailArgs === 'object'
    ? value.detailArgs as JsonRecord : {};
  return [
    value.phase,
    value.detailKey,
    detailArgs.reasonKey,
    value.seq,
  ].map((item) => String(item ?? '')).join(':');
}

function turnFingerprint(state: TurnProjectionState, turnId: string): string {
  const turn = state.turnsById[turnId];
  const liveUsage = state.liveRoundUsageByTurn?.[turnId];
  const live = liveUsage && liveUsage.attemptId === turn?.currentAttemptId
    ? liveUsage.value : undefined;
  return `${turn?.turnId}:${turn?.projectionRevision}:${turn?.status}:`
    + `${turn?.currentAttemptId || ''}:${state.commandPending[turnId] || ''}:`
    + `${liveUsage?.attemptId || ''}:${live?.round || ''}:`
    + `${live?.tokensIn || ''}:${live?.tokensOut || ''}:`
    + `${live?.model || ''}:${live?.tag || ''}`;
}

/* The composer's store inputs: whether any Turn is live and the queue. Content
 * deltas (the bulk of a stream) cannot change Send/Stop, so they skip it. */
function turnLifecycle(state: TurnProjectionState, turnId: string): string {
  const turn = state.turnsById[turnId];
  return `${turn?.turnId}:${turn?.status}:${turn?.currentAttemptId || ''}:${state.commandPending[turnId] || ''}`;
}

function queueLifecycle(state: TurnProjectionState): string {
  return JSON.stringify(state.queueItems ?? []);
}

function lifecycleFingerprint(state: TurnProjectionState): string {
  return `${entityRecordKeys(state.turnsById).map(id => turnLifecycle(state, id)).join('|')}`
    + `|queue:${queueLifecycle(state)}|transport:${state.transport ?? ''}`;
}

export function projectionFingerprint(state: TurnProjectionState): string {
  const turns = Object.keys(state.laneOrder).sort().flatMap((laneId) =>
    (state.laneOrder[laneId] ?? []).map((turnId) => `${laneId}:${turnFingerprint(state, turnId)}`),
  ).join('|');
  // Phase itself remains owned by TurnState.  Only its sidebar-visible shape
  // participates in the invalidation key so phase transitions repaint catalog
  // status without materializing another mutable phase document.
  return `${turns}|phase:${livePhaseFingerprint(state.livePhase)}`;
}

/** Reconcile lifecycle metadata without materializing a second transcript. */
export function applyTurnStateProjection(input: ApplyTurnProjectionInput): boolean {
  const fingerprint = projectionFingerprint(input.state);
  const changed = input.conversation._turnProjectionFingerprint !== fingerprint;
  const lifecycle = lifecycleFingerprint(input.state);
  const lifecycleChanged = input.conversation._turnLifecycleFingerprint !== lifecycle;
  const phase = livePhaseFingerprint(input.state.livePhase);
  const phaseChanged = input.conversation._turnPhaseFingerprint !== phase;
  input.conversation._turnLifecycleFingerprint = lifecycle;
  input.conversation._turnPhaseFingerprint = phase;
  return reconcileProjection(input, fingerprint, changed, lifecycleChanged, phaseChanged);
}

/** Runtime-lifetime memo. Retains one immutable state and lane membership per
 * bound conversation, never a second transcript or probabilistic hash. */
export function createTurnProjectionReconciler() {
  const known = new WeakMap<ProjectedConversation, {
    state: TurnProjectionState; key: string; lifecycleKey: string; phaseKey: string; members: ReadonlySet<string>;
  }>();
  let generation = 0;
  return {
    apply(input: ApplyTurnProjectionInput, update?: TurnStateUpdate): boolean {
      const {conversation, state} = input;
      const cached = known.get(conversation);
      const owned = cached && cached.key === conversation._turnProjectionFingerprint;
      const local = owned && update?.changes && !update.changes.reset
        && update.previousState === cached.state && state.laneOrder === cached.state.laneOrder;
      let changed: boolean;
      let key: string;
      let lifecycleChanged: boolean;
      let lifecycleKey: string;
      const phaseKey = livePhaseFingerprint(state.livePhase);
      let phaseChanged: boolean;
      if (local) {
        phaseChanged = phaseKey !== cached.phaseKey;
        changed = phaseChanged
          || update.changes!.turnIds.some(id => cached.members.has(id)
            && turnFingerprint(state, id) !== turnFingerprint(cached.state, id));
        // Every Turn counts here, lane member or not, as the composer's busy test does.
        lifecycleChanged = state.transport !== cached.state.transport
          || (state.queueItems !== cached.state.queueItems && queueLifecycle(state) !== queueLifecycle(cached.state))
          || update.changes!.turnIds.some(id => turnLifecycle(state, id) !== turnLifecycle(cached.state, id));
        // The fields are opaque invalidation keys. Only the direct stateless
        // adapter promises the complete diagnostic fingerprint representation.
        key = changed ? `@turn-projection/${++generation}` : cached.key;
        lifecycleKey = lifecycleChanged ? `@turn-lifecycle/${generation}:${key}` : cached.lifecycleKey;
      } else {
        key = projectionFingerprint(state);
        changed = owned ? key !== projectionFingerprint(cached.state)
          : key !== conversation._turnProjectionFingerprint;
        lifecycleKey = lifecycleFingerprint(state);
        lifecycleChanged = owned ? lifecycleKey !== lifecycleFingerprint(cached.state)
          : lifecycleKey !== conversation._turnLifecycleFingerprint;
        phaseChanged = owned ? phaseKey !== cached.phaseKey
          : phaseKey !== conversation._turnPhaseFingerprint;
      }
      conversation._turnLifecycleFingerprint = lifecycleKey;
      conversation._turnPhaseFingerprint = phaseKey;
      const members = owned && state.laneOrder === cached.state.laneOrder
        ? cached.members : new Set(Object.values(state.laneOrder).flatMap(ids => ids ?? []));
      // Publish cache before callbacks: a render/persist port may re-enter.
      known.set(conversation, {state, key, lifecycleKey, phaseKey, members});
      return reconcileProjection(input, key, changed, lifecycleChanged, phaseChanged);
    },
    forget(conversation: ProjectedConversation): void { known.delete(conversation); },
  };
}

function reconcileProjection(
  input: ApplyTurnProjectionInput,
  fingerprint: string,
  changed: boolean,
  lifecycleChanged: boolean,
  phaseChanged: boolean,
): boolean {
  const {conversation, state} = input;
  const wasCold = conversation._turnProjectionFingerprint === undefined
    || conversation._turnSnapshotRequired === true;
  const previousTurnCount = conversation._serverTurnCount;
  const transportChanged = conversation._turnTransport !== state.transport;
  conversation._turnProjectionFingerprint = fingerprint;
  const incomingRevision = Number(state.conversationRevision || 0);
  if (incomingRevision > Number(conversation._serverRev || 0)) {
    conversation._serverRev = incomingRevision;
  }
  const nextTurnCount = state.historyByLane?.main?.totalTurns
    ?? state.laneOrder.main?.length ?? 0;
  conversation._serverTurnCount = nextTurnCount;
  const turnCountChanged = previousTurnCount !== nextTurnCount;

  if (!changed) {
    conversation._turnTransport = state.transport;
    if (transportChanged) {
      input.renderConversationList?.();
      if (input.active) input.updateSendButton?.();
    }
    if (input.domStale && input.active) input.replaceAll?.(conversation);
    return false;
  }

  conversation._turnTransport = state.transport;
  conversation._turnSnapshotRequired = false;

  input.persist?.(conversation);
  if (input.active) {
    input.replaceAll?.(conversation);
    input.buildNavigation?.(conversation);
  }
  // Only repaint the 450+ row sidebar catalog when sidebar-visible metadata
  // actually changed (lifecycle, live phase, turn count, transport, or cold
  // hydration), never on streamed token/tool content deltas.
  if (wasCold || lifecycleChanged || phaseChanged || turnCountChanged || transportChanged) {
    input.renderConversationList?.();
  }
  // The composer projects only the active conversation's lifecycle; another
  // conversation's stream, or this one's content deltas, cannot change it.
  if (input.active && lifecycleChanged) input.updateSendButton?.();
  return true;
}
