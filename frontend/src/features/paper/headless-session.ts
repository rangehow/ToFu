/**
 * Headless Paper Session adapter binding Paper Studio QA & Report views onto
 * ToFu's canonical ConversationTurnStore + multiplexed Conversation Sync v3
 * stream, plus shared tool-round projection and keyed DOM reconciliation.
 */
import { featureRegistry } from '../../feature-registry';
import { reconcileRichCardHtml } from '../../conversation/ui/rich-card-reconciliation';
import {
  entityRecordValues,
  type TurnState,
} from '../../conversation/domain/turn-store';
import type { TaskWireEvent } from '../../core/task-event-transport';
import {
  applyPaperBatchProgress,
  findPaperToolOccurrence,
  isPaperBatchProgress,
  settlePaperToolRound,
  type PaperToolOccurrence,
} from './tool-batch-progress';

export interface PaperToolRoundLike extends Record<string, unknown>, PaperToolOccurrence {
  roundNum?: unknown;
  toolName?: unknown;
  query?: unknown;
  toolCallId?: unknown;
  toolArgs?: unknown;
  attentionKind?: unknown;
  parentToolCallId?: unknown;
  status?: string;
  results?: unknown;
  _elapsed?: string;
  toolContent?: unknown;
  searchDiag?: unknown;
  engineBreakdown?: unknown;
  vertical?: unknown;
  verticals?: unknown;
  cacheSource?: unknown;
}

export interface PaperSessionMessage {
  role: 'user' | 'assistant';
  content: string;
  timestamp?: number;
  toolRounds?: PaperToolRoundLike[];
  status?: 'running' | 'done' | 'error' | 'aborted';
}

type TurnStoreBridge = {
  ConversationTurnStore?: {
    ensureRuntimeStore?: (convId: string) => unknown;
    readRuntimeState?: (convId: string) => TurnState | null | undefined;
    hydrateConversation?: (conv: { id: string }) => Promise<unknown>;
    wakeConversation?: (conv: { id: string }) => unknown;
  };
  _reconcilePaperToolMarkup?: typeof reconcilePaperToolMarkup;
  _paperSessionConversationId?: typeof paperSessionConversationId;
};

function sessionBridge(): TurnStoreBridge {
  return featureRegistry as unknown as TurnStoreBridge;
}

/** Deterministic headless conversation ID for a paper's durable QA/Report session. */
export function paperSessionConversationId(paperHashOrId: string | null | undefined): string {
  const raw = String(paperHashOrId || '').trim();
  if (!raw) return '';
  const safe = raw.replace(/[^a-zA-Z0-9._:-]/g, '_').slice(0, 96);
  return safe ? `paper-session:${safe}` : '';
}

/** Ensure the paper's headless TurnStore is attached to Conversation Sync v3 SSE. */
export function ensurePaperHeadlessSession(paperHashOrId: string | null | undefined): string {
  const convId = paperSessionConversationId(paperHashOrId);
  if (!convId) return '';
  try {
    const store = sessionBridge().ConversationTurnStore;
    store?.ensureRuntimeStore?.(convId);
  } catch {
    // Headless session binding is best-effort in isolated unit tests.
  }
  return convId;
}

/** Trigger an authoritative TurnStore wake/sync over the multiplexed SSE stream. */
export function wakePaperHeadlessSession(paperHashOrId: string | null | undefined): void {
  const convId = paperSessionConversationId(paperHashOrId);
  if (!convId) return;
  try {
    const store = sessionBridge().ConversationTurnStore;
    store?.wakeConversation?.({ id: convId });
  } catch {
    // Best-effort wake.
  }
}

/** Read canonical Turn projections from the paper's headless TurnStore if present. */
export function readPaperSessionMessages(paperHashOrId: string | null | undefined): PaperSessionMessage[] {
  const convId = paperSessionConversationId(paperHashOrId);
  if (!convId) return [];
  try {
    const state = sessionBridge().ConversationTurnStore?.readRuntimeState?.(convId);
    if (!state) return [];
    const turns = entityRecordValues(state.turnsById)
      .slice()
      .sort((a, b) => Number(a?.ordinal || 0) - Number(b?.ordinal || 0));
    if (turns.length === 0) return [];
    const out: PaperSessionMessage[] = [];
    for (const turn of turns) {
      if (!turn) continue;
      const role = turn.actor === 'human' ? 'user' : 'assistant';
      const projection = (turn.projection ?? {}) as Record<string, unknown>;
      const content = typeof projection.content === 'string' ? projection.content : '';
      const toolRounds = Array.isArray(projection.toolRounds)
        ? projection.toolRounds as PaperToolRoundLike[]
        : undefined;
      const lifecycle = String(turn.status || 'done');
      const status: PaperSessionMessage['status'] =
        lifecycle === 'running' || lifecycle === 'queued'
          ? 'running'
          : lifecycle === 'failed' || lifecycle === 'error'
            ? 'error'
            : lifecycle === 'aborted' || lifecycle === 'cancelled'
              ? 'aborted'
              : 'done';
      out.push({
        role,
        content,
        ...(toolRounds?.length ? { toolRounds } : {}),
        status,
      });
    }
    return out;
  } catch {
    return [];
  }
}

/**
 * Single canonical tool-round projection reducer shared by Paper QA and Report.
 * Eliminates duplicate tool_start/tool_done/tool_progress folding across views.
 */
export function applyPaperToolRoundEvent<TRound extends PaperToolRoundLike>(
  rounds: TRound[],
  event: TaskWireEvent,
  options?: {
    formatElapsed?: (elapsed: unknown) => string | undefined;
    extraStartFields?: Record<string, unknown>;
    onNonBatchProgress?: (round: TRound, event: TaskWireEvent) => boolean;
  },
): boolean {
  if (event.type === 'tool_start') {
    rounds.push({
      ...(options?.extraStartFields ?? {}),
      roundNum: event.roundNum,
      toolName: event.toolName,
      query: event.query || event.toolName,
      toolCallId: event.toolCallId || '',
      toolArgs: event.toolArgs ?? '',
      attentionKind: event.attentionKind || '',
      parentToolCallId: event.parentToolCallId || '',
      status: 'searching',
      results: null,
    } as TRound);
    return true;
  }
  if (event.type === 'tool_done') {
    const round = findPaperToolOccurrence(rounds, event);
    if (round && round.status === 'searching') {
      settlePaperToolRound(round, event);
      const formattedElapsed = options?.formatElapsed
        ? options.formatElapsed(event.elapsed)
        : (event.elapsed != null ? `${String(event.elapsed)}s` : undefined);
      if (formattedElapsed !== undefined) round._elapsed = formattedElapsed;
      if (event.toolContent) round.toolContent = event.toolContent;
      if (event.results) round.results = event.results;
      if (event.searchDiag) round.searchDiag = event.searchDiag;
      if (event.engineBreakdown) round.engineBreakdown = event.engineBreakdown;
      if (event.vertical) round.vertical = event.vertical;
      if (event.verticals) round.verticals = event.verticals;
      if (event.cacheSource) round.cacheSource = event.cacheSource;
    }
    return true;
  }
  if (event.type === 'tool_progress') {
    const round = findPaperToolOccurrence(rounds, event);
    if (!round) return false;
    if (isPaperBatchProgress(event)) return applyPaperBatchProgress(round, event);
    return options?.onNonBatchProgress ? options.onNonBatchProgress(round, event) : false;
  }
  return false;
}

type PaperToolSlot = HTMLElement & { _paperRoundOwner?: PaperToolRoundLike };
type PaperToolHost = HTMLElement & {
  _paperBatchAmbiguous?: boolean;
  _paperRoundOwners?: PaperToolRoundLike[];
};

/**
 * Single shared identity-fenced DOM reconciler for Paper tool-round markup.
 * Used by both Paper QA and Paper Report instead of maintaining duplicate copies.
 */
export function reconcilePaperToolMarkup(
  root: PaperToolHost,
  html: string,
  rounds: readonly PaperToolRoundLike[],
): void {
  const template = document.createElement('template');
  template.innerHTML = html;
  const owners = new Map<string, PaperToolRoundLike | undefined>();
  for (const round of rounds) {
    if (typeof round.roundNum !== 'number' || !Number.isSafeInteger(round.roundNum) || round.roundNum < 0) continue;
    const key = String(round.roundNum);
    owners.set(key, owners.has(key) ? undefined : round);
  }
  type Batch = {
    node: HTMLElement;
    key: string;
    slots: PaperToolSlot[];
    ids: (PaperToolRoundLike | undefined)[];
    valid: boolean;
    ambiguous: boolean;
  };
  const collect = (parent: ParentNode, existing: boolean): Batch[] => {
    const entries = Array.from(parent.querySelectorAll<HTMLElement>('.ptool-turn'))
      .map((node) => {
        const slots = Array.from(node.children).filter(child => child.hasAttribute('data-prn')) as PaperToolSlot[];
        return {
          node,
          key: node.dataset.llmRound ?? '',
          slots,
          ids: slots.map(slot => (existing ? slot._paperRoundOwner : owners.get(slot.dataset.prn ?? ''))),
          valid: true,
          ambiguous: false,
        };
      });
    const counts = new Map<PaperToolRoundLike | undefined, number>();
    for (const entry of entries) for (const id of entry.ids) counts.set(id, (counts.get(id) ?? 0) + 1);
    for (const entry of entries) {
      const unique = (id: PaperToolRoundLike | undefined) => Boolean(id) && counts.get(id) === 1;
      const synthetic = /(?:^|\|)S(\d+)$/.exec(entry.key);
      const syntheticSingleton = !synthetic || (entry.slots.length === 1
        && entry.slots[0].dataset.prn === synthetic[1]);
      entry.valid = Boolean(entry.key) && !/#\d+$/.test(entry.key)
        && syntheticSingleton && entry.ids.some(unique);
      entry.ambiguous = !entry.valid || !entry.ids.every(unique);
    }
    return entries;
  };
  const old = collect(root, true);
  const next = collect(template.content, false);
  const protectedKeys = [root, template.content].flatMap(parent =>
    Array.from(parent.querySelectorAll<HTMLElement>('[data-rich-key]')))
    .filter(node => !node.hasAttribute('data-paper-batch-keyed') && !node.hasAttribute('data-paper-member-keyed'))
    .map(node => node.dataset.richKey ?? '');
  let prefix = 'paper-batch:';
  while (protectedKeys.some(key => key.startsWith(prefix))) prefix = '_' + prefix;
  const index = (entries: Batch[]) => {
    const result = new Map<string, Batch[]>();
    for (const entry of entries) {
      const key = entry.key.replace(/#\d+$/, '');
      const values = result.get(key) ?? [];
      values.push(entry);
      result.set(key, values);
    }
    return result;
  };
  const oldIndex = index(old);
  const nextIndex = index(next);
  const originalBatchKey = (node: HTMLElement) => (node.hasAttribute('data-paper-batch-keyed')
    ? node.dataset.paperBatchOriginalKey ?? '' : node.dataset.richKey ?? '');
  root._paperBatchAmbiguous = next.some(entry => entry.ambiguous
    || (nextIndex.get(entry.key.replace(/#\d+$/, ''))?.length ?? 0) !== 1);
  for (const [side, entries, ownIndex, otherIndex] of
    [['old', old, oldIndex, nextIndex], ['new', next, nextIndex, oldIndex]] as const) {
    for (const entry of entries) {
      const base = entry.key.replace(/#\d+$/, '');
      const peers = ownIndex.get(base) ?? [];
      const matches = otherIndex.get(base) ?? [];
      const match = matches[0];
      const shared = new Set(match?.ids ?? []);
      const stable = entry.valid && peers.length === 1 && matches.length === 1 && match.valid
        && entry.key === match.key && originalBatchKey(entry.node) === originalBatchKey(match.node)
        && entry.ids.some(id => Boolean(id) && shared.has(id));
      entry.node.dataset.paperBatchOriginalKey = originalBatchKey(entry.node);
      entry.node.dataset.richKey = prefix + (stable ? 'stable:' + entry.key : side);
      entry.node.dataset.paperBatchKeyed = 'true';
    }
  }
  const members = (entries: Batch[]) => {
    const result = new Map<PaperToolRoundLike, PaperToolSlot | null>();
    for (const entry of entries) {
      entry.ids.forEach((id, idx) => {
        if (id) result.set(id, result.has(id) ? null : entry.slots[idx]);
      });
    }
    return result;
  };
  const oldMembers = members(old);
  const nextMembers = members(next);
  const originalKey = (slot: PaperToolSlot) => (slot.hasAttribute('data-paper-member-keyed')
    ? slot.dataset.paperMemberOriginalKey ?? '' : slot.dataset.richKey ?? '');
  const memberKeys = new Map<PaperToolRoundLike, string>();
  for (const [id, previous] of oldMembers) {
    const upcoming = nextMembers.get(id);
    if (previous && upcoming && previous.dataset.prn === upcoming.dataset.prn
        && originalKey(previous) === originalKey(upcoming)) {
      memberKeys.set(id, prefix + 'member:stable:' + memberKeys.size);
    }
  }
  for (const [side, entries] of [['old', old], ['new', next]] as const) {
    let ordinal = 0;
    for (const entry of entries) {
      entry.slots.forEach((slot, idx) => {
        const id = entry.ids[idx];
        slot.dataset.paperMemberOriginalKey = originalKey(slot);
        slot.dataset.richKey = (id && memberKeys.get(id)) || prefix + 'member:' + side + ':' + ordinal++;
        slot.dataset.paperMemberKeyed = 'true';
      });
    }
  }
  reconcileRichCardHtml(root, template.innerHTML);
  root.querySelectorAll<HTMLElement>('.ptool-turn').forEach((group) => {
    Array.from(group.children).forEach((child) => {
      if (child.hasAttribute('data-prn')) {
        const slot = child as PaperToolSlot;
        slot._paperRoundOwner = owners.get(slot.dataset.prn ?? '');
      }
    });
  });
  root._paperRoundOwners = rounds.slice();
}

const bridge = sessionBridge();
bridge._reconcilePaperToolMarkup = reconcilePaperToolMarkup;
bridge._paperSessionConversationId = paperSessionConversationId;
