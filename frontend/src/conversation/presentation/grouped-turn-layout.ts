/**
 * Grouped Turn reading layout. An agent Turn reads as separate zones:
 * leading context, ONE reasoning disclosure, ONE tool panel, the prose, then
 * trailing receipts. The panel holds every tool call plus the process events
 * between them (failures, retries, interventions, injections) in authored
 * order, so a failure sits directly below the call it followed. The Turn's
 * own outcome (accepted work, a terminal failure) is never hidden inside the
 * panel. Zone membership is presentation policy only: order inside a zone is
 * the projection's block order, and Turn authority is never rewritten.
 * Role is not the predicate: an Autopilot virtual-user input or a critic input
 * can own a full agent loop, and reads with the same zones as a reply. A plain
 * input Turn with no process keeps its authored order.
 *
 * Entry points: groupedTurnLayout, groupedTurnEntries, turnLayoutZone,
 * interimNarrationIds.
 * Dependencies: view-model types and thinking merge, tool attention, round
 * identity/state. DOM-free; memoized per immutable Turn view model.
 */
import type {
  ActivityEventBlockViewModel,
  ConversationBlockKind,
  ConversationBlockViewModel,
  ConversationTurnViewModel,
  ThinkingBlockViewModel,
} from './view-model/types';
import { mergeThinkingBlocks } from './view-model/block-coalescing';
import { hasAcceptedWorkUnit, toolRoundAttention } from './tool-execution-groups';
import { roundIdentityOf, toolBlockActivityState } from './round-outline';
import { isSilentBackgroundTurn } from './lead-signal-classification';
import { summarizePanelActivity, type ToolPanelActivityBreakdown } from './tool-row-presentation';

export type TurnLayoutZone = 'lead' | 'thinking' | 'process' | 'content' | 'trail';

const ZONE_BY_KIND: Readonly<Record<ConversationBlockKind, TurnLayoutZone>> = {
  origin: 'lead',
  context: 'lead',
  attachments: 'lead',
  provenance: 'lead',
  thinking: 'thinking',
  tool: 'process',
  program: 'process',
  injections: 'process',
  'system-note': 'process',
  'system-note-group': 'process',
  'activity-event': 'process',
  'activity-event-group': 'process',
  'rolled-back': 'process',
  text: 'content',
  compaction: 'content',
  'session-boundary': 'content',
  'proposed-plan': 'content',
  'file-changes': 'trail',
  'plan-execution': 'trail',
  'image-generation': 'trail',
  'autopilot-run-notice': 'trail',
  'queue-status': 'trail',
  'live-status': 'trail',
  // A report is the lead's message to the owner: it reads after the reply's
  // prose, never behind the panel's fold, the call window or the narration well.
  'coordinator-report': 'content',
};

/** Accepted deliverables and the Turn's terminal failure stay outside the panel. */
export function turnLayoutZone(block: ConversationBlockViewModel): TurnLayoutZone {
  if ((block.kind === 'tool' || block.kind === 'program') && hasAcceptedWorkUnit(block.round)) {
    return 'trail';
  }
  // An owner's mid-reply steer is the owner speaking, not process evidence:
  // it reads in the transcript flow immediately, never inside the tool panel.
  if (block.kind === 'injections' && block.channel === 'user-steer') return 'content';
  if (block.kind === 'activity-event' && block.terminalError) return 'trail';
  return ZONE_BY_KIND[block.kind];
}

export type ToolPanelFilter = 'all' | 'read' | 'run' | 'edit' | 'other' | 'error';

export interface ToolPanelSummary {
  readonly toolCount: number;
  /** Distinct model rounds; equals toolCount when any call lacks round identity. */
  readonly roundCount: number;
  readonly errorCount: number;
  /** Semantic category counts over the panel's tool/program calls. */
  readonly activity: ToolPanelActivityBreakdown;
  /** A call is executing now. */
  readonly active: boolean;
  /** State without a reader choice: folded only for a completed reply with
   * its own explicit answer and nothing left to act on. */
  readonly defaultOpen: boolean;
}

export interface GroupedTurnLayout {
  readonly lead: ReadonlyArray<ConversationBlockViewModel>;
  readonly thinking: ThinkingBlockViewModel | null;
  readonly process: ReadonlyArray<ConversationBlockViewModel>;
  readonly content: ReadonlyArray<ConversationBlockViewModel>;
  readonly trail: ReadonlyArray<ConversationBlockViewModel>;
  /** Present only when the process zone holds a tool or program call. */
  readonly panel: ToolPanelSummary | null;
  /** Narration well state without a reader choice: open while the reply
   * works, folded once it settles, like reasoning and the panel. */
  readonly narrationDefaultOpen: boolean;
}

/** Surface-owned panel header entry; never a Turn fact or renderer block. */
export interface ToolPanelEntry {
  readonly kind: 'tool-panel';
  readonly blockId: string;
  readonly toolCount: number;
  readonly roundCount: number;
  readonly errorCount: number;
  readonly activity: ToolPanelActivityBreakdown;
  readonly active: boolean;
  readonly open: boolean;
}

export type GroupedTurnEntry = ConversationBlockViewModel | ToolPanelEntry;

/** A contiguous run of entries the Surface windows on its own. `turn` is an
 * ungrouped Turn's whole list; a grouped reply windows its calls (`process`)
 * and its prose with the trailing receipts (`prose`) independently, so
 * neither crowds the other out of the viewport budget. The head before every
 * region (context, reasoning, panel header) is always mounted, so it never
 * blinks while a region follows its live tail. */
export type EntryRegionKind = 'turn' | 'process' | 'prose';

export interface EntryRegion {
  readonly kind: EntryRegionKind;
  readonly start: number;
  readonly end: number;
}

const regionCache = new WeakMap<ReadonlyArray<GroupedTurnEntry>, ReadonlyArray<EntryRegion>>();

/** Windowable regions of a mounted entry list; unknown lists window whole. */
export function entryRegions(entries: ReadonlyArray<GroupedTurnEntry>): ReadonlyArray<EntryRegion> {
  return regionCache.get(entries) ?? (entries.length ? [{ kind: 'turn', start: 0, end: entries.length }] : []);
}

/** Interim prose of a mounted reply: the contiguous run of round narration
 * that starts at its first interim entry, so the run can share one bounded
 * reading well. Interim entries are text that is neither the settled answer
 * nor the reply's latest text: the latest stays outside while it may still
 * stream (or become the answer) and joins only once a later round's text
 * follows it. The run ends at the first other entry, so chronology is never
 * reordered. Coordinator reports are never interim (owner decision
 * 2026-11-17, superseding 2026-11-13): they are what the owner reads. */
export function interimNarrationIds(entries: ReadonlyArray<GroupedTurnEntry>): ReadonlySet<string> {
  let latestText = -1;
  for (let index = entries.length - 1; index >= 0; index -= 1) {
    if (entries[index].kind === 'text') { latestText = index; break; }
  }
  const interim = (entry: GroupedTurnEntry): boolean => entry.kind === 'text'
    && !entry.deliverable && !entry.terminal;
  const ids = new Set<string>();
  let index = 0;
  while (index < latestText && !interim(entries[index])) index += 1;
  for (; index < latestText && interim(entries[index]); index += 1) ids.add(entries[index].blockId);
  return ids;
}

/* Backend block ids never use the `layout:` namespace. */
export const TOOL_PANEL_BLOCK_ID = 'layout:tool-panel';

type ToolLikeBlock = Extract<ConversationBlockViewModel, { kind: 'tool' | 'program' }>;

function toolValue(block: ToolLikeBlock): unknown {
  if (block.round) return block.round;
  const source = block.source as Record<string, unknown>;
  const result = source.result as Record<string, unknown> | undefined;
  return { ...source, status: source.status ?? result?.status };
}

function activityIsError(block: ActivityEventBlockViewModel): boolean {
  const entry = block.value;
  return Boolean(block.terminalError) || entry.status === 'failed' || entry.severity === 'error';
}

function processErrorCount(block: ConversationBlockViewModel): number {
  if (block.kind === 'activity-event') return activityIsError(block) ? 1 : 0;
  if (block.kind === 'activity-event-group') return block.items.filter(activityIsError).length;
  if (block.kind === 'tool' || block.kind === 'program') {
    return toolRoundAttention(toolValue(block)) === 'error' ? 1 : 0;
  }
  return 0;
}

/* A completed agent Turn with its own explicit answer (or a settled silent
 * background turn) and no pending command or approval: its process folds by
 * default. Without an explicit answer on a non-silent turn, the process is the
 * Turn's content, so it stays in view. */
function agentTurnSettled(turn: ConversationTurnViewModel): boolean {
  const answered = turn.blocks.some((block) => block.kind === 'text'
    && (block.terminal || block.deliverable) && Boolean(block.markdown.trim()));
  return turn.status === 'completed' && (answered || isSilentBackgroundTurn(turn))
    && !turn.commandPending && !turn.metadata.waitingOn;
}

function summarizePanel(
  process: ReadonlyArray<ConversationBlockViewModel>,
  settled: boolean,
  silentBackground: boolean,
): ToolPanelSummary | null {
  const tools = process.filter(
    (block): block is ToolLikeBlock => block.kind === 'tool' || block.kind === 'program',
  );
  if (!tools.length) return null;
  const rounds = new Set<string>();
  let identified = true;
  for (const block of tools) {
    const identity = roundIdentityOf(block.source) ?? roundIdentityOf(block.round);
    if (identity) rounds.add(identity.key);
    else identified = false;
  }
  const states = tools.map(toolBlockActivityState);
  const unresolved = tools.some((block, index) => {
    const attention = toolRoundAttention(toolValue(block));
    return attention === 'active' || attention === 'interactive'
      || states[index] === 'active' || states[index] === 'background';
  });
  const errorCount = process.reduce((total, block) => total + processErrorCount(block), 0);
  const activity = summarizePanelActivity(tools);
  return {
    toolCount: tools.length,
    roundCount: identified ? rounds.size : tools.length,
    errorCount,
    activity,
    active: states.includes('active'),
    // Unresolved work — or an error inside an otherwise silent background turn —
    // keeps the calls in view even after the reply settles.
    defaultOpen: !settled || unresolved || (silentBackground && errorCount > 0),
  };
}

const layouts = new WeakMap<ConversationTurnViewModel, GroupedTurnLayout | null>();

/** An input Turn is agentic when it owns process evidence, not only prose. */
function hasAgentProcess(turn: ConversationTurnViewModel): boolean {
  return turn.blocks.some((block) => ZONE_BY_KIND[block.kind] === 'process');
}

/** Zones of an agent Turn; null only for plain input Turns (authored order). */
export function groupedTurnLayout(turn: ConversationTurnViewModel): GroupedTurnLayout | null {
  if (layouts.has(turn)) return layouts.get(turn)!;
  let layout: GroupedTurnLayout | null = null;
  if (turn.role === 'assistant' || hasAgentProcess(turn)) {
    const zones: Record<TurnLayoutZone, ConversationBlockViewModel[]> = {
      lead: [], thinking: [], process: [], content: [], trail: [],
    };
    for (const block of turn.blocks) zones[turnLayoutZone(block)].push(block);
    // Reports close the prose in their own order, so no narration fold or
    // later round text ever sits between the owner and a report.
    const reports = zones.content.filter((block) => block.kind === 'coordinator-report');
    if (reports.length) {
      zones.content = [...zones.content.filter((block) => block.kind !== 'coordinator-report'), ...reports];
    }
    const thinking = zones.thinking as ThinkingBlockViewModel[];
    const silentBackground = isSilentBackgroundTurn(turn);
    const settled = agentTurnSettled(turn);
    layout = {
      lead: zones.lead,
      thinking: thinking.length ? mergeThinkingBlocks(thinking) : null,
      process: zones.process,
      content: zones.content,
      trail: zones.trail,
      panel: summarizePanel(zones.process, settled, silentBackground),
      narrationDefaultOpen: !settled,
    };
  }
  layouts.set(turn, layout);
  return layout;
}

const entryCache = new WeakMap<GroupedTurnLayout, Partial<Record<'open' | 'closed',
  ReadonlyArray<GroupedTurnEntry>>>>();

/** Mounted order for one panel state. A closed panel mounts none of its calls. */
export function groupedTurnEntries(
  layout: GroupedTurnLayout,
  open: boolean,
): ReadonlyArray<GroupedTurnEntry> {
  const cached = entryCache.get(layout) ?? {};
  const state = open ? 'open' : 'closed';
  const hit = cached[state];
  if (hit) return hit;
  const entries: GroupedTurnEntry[] = [...layout.lead];
  if (layout.thinking) entries.push(layout.thinking);
  const regions: EntryRegion[] = [];
  let proseStart: number;
  if (layout.panel) {
    const { toolCount, roundCount, errorCount, activity, active } = layout.panel;
    entries.push({
      kind: 'tool-panel', blockId: TOOL_PANEL_BLOCK_ID,
      toolCount, roundCount, errorCount, activity, active, open,
    });
    if (open && layout.process.length) {
      regions.push({ kind: 'process', start: entries.length, end: entries.length + layout.process.length });
      entries.push(...layout.process);
    }
    proseStart = entries.length;
  } else {
    // Without calls there is no panel: inline process rows read with the prose.
    proseStart = entries.length;
    entries.push(...layout.process);
  }
  // Receipts close the prose and window with it: a following reader sees
  // them at the tail, and they never add to a Turn scrolled away from.
  entries.push(...layout.content, ...layout.trail);
  if (entries.length > proseStart) regions.push({ kind: 'prose', start: proseStart, end: entries.length });
  cached[state] = entries;
  entryCache.set(layout, cached);
  regionCache.set(entries, regions);
  return entries;
}
