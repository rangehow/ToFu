/** Lane/Turn DOM reconciliation, prose/process block windows, and context-track latch helpers. */
import type { ConversationSurfaceDesign } from './surface-design-contracts';
import type {
  ConversationLaneViewModel,
  ConversationQueueItemViewModel,
  ConversationTurnViewModel,
  ConversationViewModel,
} from '../presentation/conversation-view-model';
import { selectRoundOutline } from '../presentation/round-outline';
import {
  QUEUE_EXPANDED_PAGE_SIZE,
  summarizeQueueBreakdown,
} from '../presentation/queued-turn-presentation';
import {
  entryRegions,
  groupedTurnEntries,
  groupedTurnLayout,
  type EntryRegion,
  type EntryRegionKind,
  type GroupedTurnEntry,
  type ToolPanelFilter,
} from '../presentation/grouped-turn-layout';
import { createSurfaceTurnRenderer } from './surface-turn-renderer';
import type { SurfaceLaneWindow } from './surface-window-preparation';
import { moveRetainedNodeBefore, preserveReaderState } from './rich-card-reconciliation';
import { setStableData, setStableHidden } from './renderers/stable-dom';
import type {
  ConversationQueueItemRenderContext,
  ConversationSurfaceOptions,
  ConversationWindowState,
  ScrollAnchorPort,
} from './surface-contracts';
import type { conversationWindowOptions } from './surface-windowing';
import { sameLaneHeader, sameQueueItem } from './surface-presentation-equality';
import {
  type ManagedLaneHeaderElement,
  type ManagedQueueElement,
  type ManagedTurnElement,
  type SurfaceRegionWindow,
  directPart,
  placeAt,
  regionWindowSignature,
} from './surface-dom';

/* Presentation ids never contain NUL, so a prose window key cannot collide. */
const PROSE_WINDOW_SUFFIX = '\u0000prose';

export interface HistoryFlight {
  state: 'loading' | 'failed';
  cursor: number;
}

/* What the conversation's loaded main-lane transcript proves about context
 * rails. This is deliberately independent of the mounted DOM window: scroll
 * residency trims/restores mounted Turns as the reader moves and content
 * streams, and deriving the rail decision from that window made the shell's
 * track reservation flip between centered and left-aligned mid-conversation. */
export interface ContextTrackEvidence {
  context: boolean;
  humanInput: boolean;
  /** The loaded transcript is the whole lane, with no earlier page still
   * remote (and every Turn that history reports is loaded). */
  wholeHistory: boolean;
}

/* Context-track demand of a conversation that has not shown a rail yet.
 * Every human input records a context snapshot, so a conversation is railed
 * until its transcript proves otherwise: a loaded human input without a
 * snapshot (legacy history), or a whole, complete loaded transcript with none.
 * A Surface still waiting for its first page, or whose byte-budgeted tail holds
 * only a reply, keeps the track reserved instead of painting centered and then
 * shifting when the round's input Turn lands. */
export const contextTrackDemand = (evidence: ContextTrackEvidence): 'pending' | 'absent' => (
  !evidence.context && (evidence.humanInput || evidence.wholeHistory) ? 'absent' : 'pending'
);

/* Per-Turn view models are immutable and memoized; cache their context-block
 * fact so an unchanged streaming history never rescans every Turn's blocks. */
const turnContextEvidence = new WeakMap<ConversationTurnViewModel, boolean>();
const turnHasContextBlock = (turn: ConversationTurnViewModel): boolean => {
  const cached = turnContextEvidence.get(turn);
  if (cached !== undefined) return cached;
  const hasContext = turn.blocks.some(block => block.kind === 'context');
  turnContextEvidence.set(turn, hasContext);
  return hasContext;
};

/** Conversation-level evidence from the loaded main lane, never a mounted
 * window slice. Scanning loaded Turns is O(turn count) on the existing
 * view-model array and stays constant across window churn/streaming frames. */
export const contextTrackEvidence = (lane: ConversationLaneViewModel): ContextTrackEvidence => {
  let context = false;
  let humanInput = false;
  for (const turn of lane.turns) {
    if (turn.actor === 'human') humanInput = true;
    if (!context && turnHasContextBlock(turn)) context = true;
    if (context && humanInput) break;
  }
  const history = lane.history;
  const totalTurns = history ? Number(history.totalTurns) : Number.NaN;
  return {
    context,
    humanInput,
    wholeHistory: history !== undefined
      && history.hasMore === false
      && Number.isFinite(totalTurns)
      && totalTurns <= lane.turns.length,
  };
};

/** Shared mutable window/view-model state owned by the conversation surface engine. */
export interface SurfaceEngineState {
  disposed: boolean;
  currentConversationId: string;
  latestViewModel: ConversationViewModel | null;
  viewportBlockBudget: number;
  laneWindows: Map<string, SurfaceLaneWindow>;
  laneBudgets: Map<string, number>;
  laneCaps: Map<string, number>;
  lanesById: Map<string, ConversationLaneViewModel>;
}

export interface SurfaceReconcilerPorts {
  root: HTMLElement;
  options: ConversationSurfaceOptions;
  design: ConversationSurfaceDesign;
  windowOptions: ReturnType<typeof conversationWindowOptions>;
  scrollAnchor: ScrollAnchorPort | null;
  state: SurfaceEngineState;
  getHistoryFlight(laneId: string): HistoryFlight | undefined;
  currentLaneWindowState(lane: ConversationLaneViewModel): ConversationWindowState;
  currentWindowState(): ConversationWindowState;
  withScrollAnchor(writeDom: () => void): void;
}

/** Owns keyed lane/Turn/queue reconciliation, per-Turn prose/call block windows, and disclosure state. */
export function createSurfaceLaneReconciler(ports: SurfaceReconcilerPorts) {
  const { root, options, design, windowOptions, scrollAnchor, state } = ports;
  /* Conversation whose mounted Turns have shown a context rail. The shell
   * reserves the context track per conversation, never per mounted window:
   * `present` once a rail has shown, `pending` while that is undetermined,
   * and only `absent` collapses the track. */
  let turnContextRailConversationId = '';
  /* Loaded-transcript rail evidence is cached per conversation/loaded-window
   * shape so unchanged streaming frames never rescan every loaded Turn; each
   * commit refreshes the bounded mounted slice for a live context block. */
  let contextRailEvidenceConversationId = '';
  let contextRailLoadedTurns = -1;
  let contextRailHistoryKey = '';
  let contextRailEvidence: ContextTrackEvidence = {
    context: false, humanInput: false, wholeHistory: false,
  };
  let mountedMainHasContext = false;
  let mountedMainHasHuman = false;
  /* Turn containers rendered by the latest commit, measured by scroll demand. */
  let laneTurnContainers = new Map<string, HTMLElement>();
  /* Turn nodes mounted by the current commit. Counted as they are rendered so
   * the diagnostic `data-dom-turn-count` never needs a full-DOM attribute
   * scan on every frame. */
  let mountedTurnIds: string[] = [];
  /* presentationId → first mounted block index. Only Turns whose block count
   * exceeds the window get an entry; a stored start can only widen the tail
   * window (streaming appends stay visible), clicking the earlier-control
   * rewinds it in batches. Cleared when the conversation changes. */
  const blockWindows = new Map<string, number>();
  /* presentationId → exclusive end once scroll residency or paging owns that
   * range; absent while the window is the initial tail-ward budget. A calls
   * range at the tail stores an infinite end so it keeps the newest calls. */
  const blockWindowEnds = new Map<string, number>();
  const clearBlockWindows = (): void => {
    blockWindows.clear();
    blockWindowEnds.clear();
  };

  /* Explicit reader choices by Turn presentation: is its tool panel open?
   * Without one the panel follows its layout default, so like reasoning it is
   * open while the Turn works and folds once it settles; a reader's choice
   * always wins over that default. */
  const toolPanelChoices = new Map<string, boolean>();
  const toolPanelFilters = new Map<string, ToolPanelFilter>();
  const toolPanelOpen = (turn: ConversationTurnViewModel, defaultOpen: boolean): boolean => (
    toolPanelChoices.get(turn.presentationId || turn.turnId) ?? defaultOpen
  );
  const toolPanelFilterOf = (presentationId: string): ToolPanelFilter => (
    toolPanelFilters.get(presentationId) ?? 'all'
  );
  /* The narration well is the same card's last fold, under the same rule. */
  const narrationChoices = new Map<string, boolean>();
  /* Explicit reader toggle for the collapsible pending-queue drawer; null
   * follows the summary's defaultCollapsed rule (collapsed when > 3 items). */
  let queueExpandedChoice: boolean | null = null;
  let queueVisibleLimit = QUEUE_EXPANDED_PAGE_SIZE;
  const narrationOpen = (turn: ConversationTurnViewModel): boolean => (
    narrationChoices.get(turn.presentationId || turn.turnId)
      ?? groupedTurnLayout(turn)?.narrationDefaultOpen ?? false
  );
  /* Mounted order of a Turn: grouped zones for replies, authored order otherwise. */
  const surfaceEntries = (turn: ConversationTurnViewModel): ReadonlyArray<GroupedTurnEntry> => {
    const layout = groupedTurnLayout(turn);
    if (!layout) return turn.blocks;
    return groupedTurnEntries(layout, !layout.panel || toolPanelOpen(turn, layout.panel.defaultOpen));
  };
  const findTurn = (presentationId: string): ConversationTurnViewModel | undefined => {
    for (const lane of state.lanesById.values()) {
      const turn = lane.turns.find(item => (item.presentationId || item.turnId) === presentationId);
      if (turn) return turn;
    }
    return undefined;
  };

  /* Window map key of one region. An ungrouped Turn and a reply's calls keep
   * the presentation id (round reveal and the panel toggle address it); a
   * reply's prose owns a sibling key. Region-relative indices survive the
   * panel opening or closing above them. */
  const regionWindowKey = (presentationId: string, kind: EntryRegionKind): string => (
    kind === 'prose' ? `${presentationId}${PROSE_WINDOW_SUFFIX}` : presentationId
  );
  const resolveRegion = (key: string): { turn: ConversationTurnViewModel; region: EntryRegion } | undefined => {
    const presentationId = key.endsWith(PROSE_WINDOW_SUFFIX) ? key.slice(0, -PROSE_WINDOW_SUFFIX.length) : key;
    const turn = findTurn(presentationId);
    const region = turn && entryRegions(surfaceEntries(turn))
      .find(item => regionWindowKey(presentationId, item.kind) === key);
    return turn && region ? { turn, region } : undefined;
  };

  /* One region's mounted range, relative to the region. A following reader
   * gets the live tail; scroll residency or paging owns a stored range. */
  const regionWindow = (
    key: string, kind: EntryRegionKind, length: number, maxBlocks: number,
  ): { start: number; end: number } => {
    const residentEnd = blockWindowEnds.get(key);
    if (length > maxBlocks && residentEnd !== undefined) {
      // Scroll residency owns this range; entries appended while the reader
      // is away stay behind the later boundary, as with a paged window.
      // An infinite end is a calls range at the tail, opened there or paged
      // to it: calls appended later join it, within the hard per-Turn cap.
      const end = Math.max(1, Math.min(length, residentEnd));
      const start = Math.max(Math.min(blockWindows.get(key) ?? 0, end - 1), end - windowOptions.maxBlocksPerTurn);
      blockWindows.set(key, start);
      blockWindowEnds.set(key, Math.max(end, residentEnd));
      return { start, end };
    }
    let start = 0;
    if (length > maxBlocks) {
      start = Math.min(blockWindows.get(key) ?? Number.POSITIVE_INFINITY, Math.max(0, length - maxBlocks));
      // Small prefixes do not merit a history boundary. Oversized rounds
      // may span windows: rounding backward would hide the tail and make
      // forward navigation non-monotonic.
      if (length <= maxBlocks + 3) start = 0;
      blockWindows.set(key, start);
      // Calls page only through their in-card rows. A tail range chosen here
      // must not freeze when the follow latch drops: a later frame with more
      // calls or a smaller budget would put the newest calls behind a row the
      // reader never clicked.
      if (kind === 'process') blockWindowEnds.set(key, Number.POSITIVE_INFINITY);
    }
    const end = Math.min(length, start + Math.max(
      maxBlocks, start === 0 && length <= maxBlocks + 3 ? length : 0,
    ));
    return { start, end };
  };

  const turnRenderer = createSurfaceTurnRenderer(options, design, {
    conversationId: () => state.currentConversationId,
    revealBlock(laneId, presentationId, blockId) {
      if (state.disposed) return;
      const turn = state.lanesById.get(laneId)?.turns.find(item =>
        (item.presentationId || item.turnId) === presentationId);
      if (!turn) return;
      const entries = surfaceEntries(turn);
      const index = entries.findIndex(entry => entry.blockId === blockId);
      // Entries outside every region are always mounted.
      const region = entryRegions(entries).find(item => index >= item.start && index < item.end);
      if (!region) return;
      const key = regionWindowKey(presentationId, region.kind);
      scrollAnchor?.suspendFollow?.();
      const start = Math.max(0, index - region.start - Math.floor(state.viewportBlockBudget / 2));
      blockWindows.set(key, start);
      blockWindowEnds.set(key, Math.min(region.end - region.start, start + state.viewportBlockBudget));
      commit();
    },
    renderLane: (node, lane, header) => renderLane(node, lane, header),
    renderBlockBoundary: (content, key, direction, count) => renderBlockBoundary(content, key, direction, count),
    renderToolPanelBoundary(node, window, direction, count) {
      const button = design.toolPanelBoundary(node, direction, count);
      button.dataset.conversationBlockWindowAction = direction;
      button.dataset.turnKey = window.key;
      button.dataset.blockCount = String(Math.min(count, windowOptions.blockBatchSize));
    },
  });
  const removeRenderedNode = turnRenderer.removeNode;
  const { ensurePart, directKeyedChildren } = turnRenderer.dom;

  let commitHasVisibleContextRail = false;
  let commitHasVisibleLaterBoundary = false;
  let railHostInner: HTMLElement | null = null;
  let railHostContainer: HTMLElement | null = null;
  const syncTurnContextRailHost = (active: boolean): void => {
    const nextInner = root.closest<HTMLElement>('.chat-inner');
    const nextContainer = root.closest<HTMLElement>('.chat-container');
    if (railHostInner && railHostInner !== nextInner && 'turnContextRailActive' in railHostInner.dataset) {
      delete railHostInner.dataset.turnContextRailActive;
    }
    if (railHostContainer && railHostContainer !== nextContainer && 'turnContextRailActive' in railHostContainer.dataset) {
      delete railHostContainer.dataset.turnContextRailActive;
    }
    railHostInner = nextInner;
    railHostContainer = nextContainer;
    for (const host of [nextInner, nextContainer]) {
      if (!host) continue;
      if (active) setStableData(host, 'turnContextRailActive', 'true');
      else if ('turnContextRailActive' in host.dataset) delete host.dataset.turnContextRailActive;
    }
  };
  let lastRailSignature = '';

  const renderBlockBoundary = (
    content: HTMLElement,
    key: string,
    direction: 'earlier' | 'later',
    count: number,
  ): HTMLElement => {
    const control = ensurePart(content, `turn-blocks-${direction}`, 'nav');
    setStableHidden(control, count === 0);
    if (direction === 'later' && count > 0) commitHasVisibleLaterBoundary = true;
    setStableData(control, 'historyBoundary', direction);
    const button = design.blockBoundary(control, direction, count);
    if (button.disabled !== (count === 0)) button.disabled = count === 0;
    setStableData(button, 'conversationBlockWindowAction', direction);
    setStableData(button, 'turnKey', key);
    setStableData(button, 'blockCount', String(Math.min(count, windowOptions.blockBatchSize)));
    return control;
  };

  const renderWindowControl = (
    laneNode: HTMLElement,
    laneId: string,
    direction: 'earlier' | 'later',
    count: number,
  ): void => {
    const control = ensurePart(laneNode, `turn-window-${direction}`, 'nav');
    const flight = direction === 'earlier' ? ports.getHistoryFlight(laneId) : undefined;
    const hidden = count === 0 && !flight;
    setStableHidden(control, hidden);
    if (direction === 'later' && !hidden) commitHasVisibleLaterBoundary = true;
    setStableData(control, 'windowDirection', direction);
    setStableData(control, 'historyBoundary', direction);
    setStableData(control, 'historyState', flight?.state ?? 'idle');
    const button = design.windowBoundary(control, direction, count, flight?.state);
    const disabled = count === 0 || flight?.state === 'loading';
    if (button.disabled !== disabled) button.disabled = disabled;
    setStableData(button, 'conversationWindowAction', direction);
    setStableData(button, 'laneId', laneId);
    setStableData(button, 'turnCount', String(count));
  };

  const renderLane = (
    laneContainer: HTMLElement,
    lane: ConversationLaneViewModel,
    includeHeader: boolean,
  ): void => {
    setStableData(laneContainer, 'laneId', lane.laneId);
    setStableData(laneContainer, 'laneKind', lane.kind);
    if (includeHeader) {
      design.decorate(laneContainer, 'branch-lane');
      setStableData(laneContainer, 'laneExpanded', String(Boolean(lane.expanded)));
      setStableData(laneContainer, 'laneLive', String(Boolean(lane.live)));
      const header = ensurePart(laneContainer, 'lane-header', 'header') as ManagedLaneHeaderElement;
      const renderer = design.renderers.renderLaneHeader;
      if (!sameLaneHeader(header._tofuLane, lane) || header._tofuLaneHeaderRenderer !== renderer) {
        renderer(header, lane, { conversationId: state.currentConversationId });
        header._tofuLaneHeaderRenderer = renderer;
      }
      header._tofuLane = lane;
    }
    const windowState = ports.currentLaneWindowState(lane);
    const visibleTurns = includeHeader && !lane.expanded ? [] : lane.turns.slice(windowState.start, windowState.end);
    const mainLane = lane === state.latestViewModel?.mainLane;
    const remoteEarlier = windowState.start === 0 && lane.history?.hasMore
      ? Math.min(windowState.batchSize, Math.max(1, lane.history.totalTurns - lane.turns.length))
      : 0;
    renderWindowControl(laneContainer, lane.laneId, 'earlier',
      Math.min(windowState.batchSize, windowState.start) || remoteEarlier);
    const turnsContainer = ensurePart(laneContainer, 'lane-turns');
    laneTurnContainers.set(lane.laneId, turnsContainer);
    setStableHidden(turnsContainer, includeHeader && !lane.expanded);
    if (includeHeader) design.decorate(turnsContainer, 'branch-turns');
    const existingTurns = directKeyedChildren(turnsContainer, 'presentationId');
    // Retire the outgoing window prefix before placement. Leaving it at the
    // front moved every retained long-text subtree when just one new Turn
    // entered the 80-Turn window, invalidating retained long-text subtrees.
    const visibleIds = new Set(visibleTurns.map(turn => turn.presentationId || turn.turnId));
    for (const [identity, node] of existingTurns) {
      if (visibleIds.has(identity)) continue;
      removeRenderedNode(node);
      existingTurns.delete(identity);
    }
    let turnCursor: Element | null = turnsContainer.firstElementChild;
    visibleTurns.forEach((turn) => {
      mountedTurnIds.push(turn.turnId);
      if (mainLane) {
        if (turn.actor === 'human') mountedMainHasHuman = true;
        if (!mountedMainHasContext && turnHasContextBlock(turn)) mountedMainHasContext = true;
      }
      const presentationId = turn.presentationId || turn.turnId;
      let turnNode = existingTurns.get(presentationId) as ManagedTurnElement | undefined;
      /* Block window is part of a Turn's rendered identity: expanding it must
       * defeat the whole-Turn fast path. */
      const visibleBlocks = surfaceEntries(turn);
      // A compact round overview paints only its edge/attention rows. Keep a
      // modest complete round resident so the first four survive first paint;
      // oversized rounds still use the existing hard-bounded paging window.
      let bigRound: boolean | undefined;
      const windows = entryRegions(visibleBlocks).map((region): SurfaceRegionWindow => {
        const length = region.end - region.start;
        const key = regionWindowKey(presentationId, region.kind);
        const compactRound = region.kind !== 'prose' && length <= windowOptions.maxBlocksPerTurn
          && (bigRound ??= selectRoundOutline(turn).some(section => section.toolCount > 8));
        const maxBlocks = compactRound ? windowOptions.maxBlocksPerTurn : state.viewportBlockBudget;
        return {
          key, kind: region.kind, regionStart: region.start, length,
          ...regionWindow(key, region.kind, length, maxBlocks),
        };
      });
      const windowSignature = regionWindowSignature(windows);
      const narrationWellOpen = narrationOpen(turn);
      const activeToolPanelFilter = toolPanelFilterOf(presentationId);
      const activePlanDecision = state.latestViewModel?.planDecision;
      const planDecisionForTurn = activePlanDecision
          && activePlanDecision.sourceTurnId === turn.turnId
        ? activePlanDecision : null;
      /* Branch lanes own independent window state that the parent Turn's
       * identity does not capture, so a Turn with branches always reconciles.
       * The fast path runs before any dataset/class write: a memoized Turn's
       * attributes are already correct, and avoiding those DOM writes for every
       * untouched Turn is exactly the win this path exists for. */
      if (turnNode
          && turn.branches.length === 0
          && turnNode._tofuTurnVm === turn
          && turnNode._tofuTurnEntries === visibleBlocks
          && turnNode._tofuTurnWindowSignature === windowSignature
          && turnNode._tofuTurnPlanDecision === planDecisionForTurn
          && turnNode._tofuTurnNarrationOpen === narrationWellOpen
          && turnNode._tofuTurnToolPanelFilter === activeToolPanelFilter
          && turnNode._tofuTurnSurfaceOptions === options) {
        if (turnNode._tofuContextRail && !turnNode._tofuContextRail.hidden) {
          commitHasVisibleContextRail = true;
        }
        if (turnNode._tofuBlocksLater && !turnNode._tofuBlocksLater.hidden) {
          commitHasVisibleLaterBoundary = true;
        }
        if (turnCursor === turnNode) turnCursor = turnNode.nextElementSibling;
        else moveRetainedNodeBefore(turnsContainer, turnNode, turnCursor);
        existingTurns.delete(presentationId);
        return;
      }
      if (!turnNode) {
        turnNode = turnsContainer.ownerDocument.createElement('article');
        design.decorate(turnNode, 'turn');
      }
      turnRenderer.renderTurn(turnNode, turn, lane, {
        visibleBlocks, windows, windowSignature, planDecisionForTurn,
        narrationOpen: narrationWellOpen, toolPanelFilter: activeToolPanelFilter,
      });
      if (turnNode._tofuContextRail && !turnNode._tofuContextRail.hidden) {
        commitHasVisibleContextRail = true;
      }
      if (turnNode._tofuBlocksLater && !turnNode._tofuBlocksLater.hidden) {
        commitHasVisibleLaterBoundary = true;
      }
      if (turnCursor === turnNode) turnCursor = turnNode.nextElementSibling;
      else moveRetainedNodeBefore(turnsContainer, turnNode, turnCursor);
      existingTurns.delete(presentationId);
    });
    for (const staleTurn of existingTurns.values()) removeRenderedNode(staleTurn);
    renderWindowControl(laneContainer, lane.laneId, 'later',
      Math.min(windowState.batchSize, windowState.total - windowState.end));
    const laneWindow = state.laneWindows.get(lane.laneId);
    if (laneWindow) {
      laneWindow.firstMountedTurnId = visibleTurns[0]?.turnId ?? '';
      laneWindow.lastMountedTurnId = visibleTurns[visibleTurns.length - 1]?.turnId ?? '';
    }
  };

  const renderQueue = (
    queueContainer: HTMLElement,
    queue: ReadonlyArray<ConversationQueueItemViewModel>,
  ): void => {
    const existing = directKeyedChildren(queueContainer, 'queueId');
    if (queue.length === 0) {
      const staleHeader = directPart(queueContainer, 'queue-header');
      if (staleHeader) removeRenderedNode(staleHeader);
      const staleMore = directPart(queueContainer, 'queue-more');
      if (staleMore) removeRenderedNode(staleMore);
      for (const stale of existing.values()) removeRenderedNode(stale);
      if ('queueCount' in queueContainer.dataset) delete queueContainer.dataset.queueCount;
      if ('queueCollapsed' in queueContainer.dataset) delete queueContainer.dataset.queueCollapsed;
      return;
    }

    const summary = summarizeQueueBreakdown(queue);
    const showHeader = queue.length >= 2;
    const expanded = !showHeader || (queueExpandedChoice ?? !summary.defaultCollapsed);
    setStableData(queueContainer, 'queueCount', String(queue.length));
    setStableData(queueContainer, 'queueCollapsed', String(!expanded));

    if (showHeader) {
      const header = ensurePart(queueContainer, 'queue-header', 'header');
      design.queueHeader(header, summary, expanded);
      placeAt(queueContainer, header, 0);
    } else {
      const staleHeader = directPart(queueContainer, 'queue-header');
      if (staleHeader) removeRenderedNode(staleHeader);
    }

    if (!expanded) {
      for (const stale of existing.values()) removeRenderedNode(stale);
      const staleMore = directPart(queueContainer, 'queue-more');
      if (staleMore) removeRenderedNode(staleMore);
      return;
    }

    const visibleQueue = queue.length > queueVisibleLimit ? queue.slice(0, queueVisibleLimit) : queue;
    const offset = showHeader ? 1 : 0;

    // Scan each contiguous completion run once. Keep every row as a direct
    // queueId child; ordinary instructions break the shared visual surface.
    let groupStart = 0;
    let groupEnd = 0;
    visibleQueue.forEach((item, index) => {
      let context: ConversationQueueItemRenderContext | undefined;
      if (item.source.backgroundCommand) {
        if (index >= groupEnd) {
          groupStart = index;
          groupEnd = index + 1;
          while (groupEnd < visibleQueue.length && visibleQueue[groupEnd].source.backgroundCommand) groupEnd++;
        }
        context = { backgroundCommandGroup: { count: groupEnd - groupStart, index: index - groupStart } };
      }
      let node = existing.get(item.queueId) as ManagedQueueElement | undefined;
      if (!node) {
        node = queueContainer.ownerDocument.createElement('article');
        design.decorate(node, 'queue-item');
        setStableData(node, 'queueId', item.queueId);
      }
      const renderer = design.renderers.renderQueueItem;
      if (!sameQueueItem(node._tofuQueueItem, item)
          || node._tofuQueueContext?.backgroundCommandGroup?.count !== context?.backgroundCommandGroup?.count
          || node._tofuQueueContext?.backgroundCommandGroup?.index !== context?.backgroundCommandGroup?.index
          || node._tofuQueueRenderer !== renderer) {
        renderer(node, item, state.currentConversationId, context);
        node._tofuQueueRenderer = renderer;
        node._tofuQueueContext = context;
      }
      node._tofuQueueItem = item;
      setStableData(node, 'queueId', item.queueId);
      placeAt(queueContainer, node, offset + index);
      existing.delete(item.queueId);
    });
    for (const stale of existing.values()) removeRenderedNode(stale);

    const remaining = queue.length - visibleQueue.length;
    if (remaining > 0) {
      const moreNode = ensurePart(queueContainer, 'queue-more', 'div');
      design.queueMoreButton(moreNode, remaining);
      placeAt(queueContainer, moreNode, offset + visibleQueue.length);
    } else {
      const staleMore = directPart(queueContainer, 'queue-more');
      if (staleMore) removeRenderedNode(staleMore);
    }
  };

  const mainLaneRailEvidence = (
    lane: ConversationLaneViewModel,
    conversationId: string,
  ): ContextTrackEvidence => {
    const history = lane.history;
    const loadedTurns = lane.turns.length;
    const historyKey = history
      ? `${history.hasMore}:${history.nextBeforeOrdinal ?? ''}:${history.totalTurns}`
      : '';
    if (conversationId !== contextRailEvidenceConversationId
        || loadedTurns !== contextRailLoadedTurns
        || historyKey !== contextRailHistoryKey) {
      contextRailEvidence = contextTrackEvidence(lane);
      contextRailEvidenceConversationId = conversationId;
      contextRailLoadedTurns = loadedTurns;
      contextRailHistoryKey = historyKey;
    }
    contextRailEvidence.context = contextRailEvidence.context || mountedMainHasContext;
    contextRailEvidence.humanInput = contextRailEvidence.humanInput || mountedMainHasHuman;
    const totalTurns = history ? Number(history.totalTurns) : Number.NaN;
    contextRailEvidence.wholeHistory = history !== undefined
      && history.hasMore === false
      && Number.isFinite(totalTurns)
      && totalTurns <= loadedTurns;
    return contextRailEvidence;
  };

  const commitLatest = (): void => {
    const viewModel = state.latestViewModel;
    if (!viewModel) return;
    mountedTurnIds = [];
    laneTurnContainers = new Map<string, HTMLElement>();
    commitHasVisibleContextRail = false;
    commitHasVisibleLaterBoundary = false;
    mountedMainHasContext = false;
    mountedMainHasHuman = false;
    ports.withScrollAnchor(() => {
      state.currentConversationId = viewModel.conversationId;
      /* Every frame with a streamed change commits here. Write only what
       * changed: an equal rewrite still queues a mutation, restyles the node,
       * and a `hidden` rewrite wakes the context rail's layout pass. */
      setStableData(root, 'conversationId', viewModel.conversationId);
      setStableData(root, 'transport', viewModel.transport);
      setStableData(root, 'conversationRevision', String(viewModel.conversationRevision));
      const windowState = ports.currentWindowState();
      setStableData(root, 'windowStart', String(windowState.start));
      setStableData(root, 'windowEnd', String(windowState.end));
      setStableData(root, 'windowTotal', String(windowState.total));
      setStableData(root, 'windowMaxTurns', String(windowState.maxTurns));
      setStableData(root, 'windowBatchSize', String(windowState.batchSize));
      const transportNotice = ensurePart(root, 'transport-notice', 'aside') as HTMLElement;
      const noticeState = viewModel.transportNotice;
      setStableHidden(transportNotice, !noticeState);
      if (noticeState) {
        setStableData(transportNotice, 'syncState', noticeState);
        design.transportNotice(transportNotice, noticeState);
      }
      placeAt(root, transportNotice, 0);
      const main = ensurePart(root, 'main-lane');
      design.decorate(main, 'main-lane');
      renderLane(main, viewModel.mainLane, false);
      const orphans = ensurePart(root, 'orphan-lanes');
      const existingOrphans = directKeyedChildren(orphans, 'laneId');
      viewModel.orphanLanes.forEach((lane, index) => {
        let laneNode = existingOrphans.get(lane.laneId);
        if (!laneNode) {
          laneNode = orphans.ownerDocument.createElement('section');
          design.decorate(laneNode, 'orphan-lane');
          laneNode.dataset.laneId = lane.laneId;
        }
        renderLane(laneNode, lane, true);
        placeAt(orphans, laneNode, index);
        existingOrphans.delete(lane.laneId);
      });
      for (const stale of existingOrphans.values()) removeRenderedNode(stale);
      renderQueue(ensurePart(root, 'queue'), viewModel.queue);
      setStableData(root, 'domTurnCount', String(mountedTurnIds.length));
      // Retiring a far Turn or a tail window cut inside a round must not collapse
      // the track and reflow every line the reader is looking at. Visibility is
      // tracked incrementally during renderLane/renderTurn instead of running two
      // full-subtree root.querySelector() walks on every streaming frame.
      if (commitHasVisibleContextRail) {
        turnContextRailConversationId = viewModel.conversationId;
      }
      const railState = turnContextRailConversationId === viewModel.conversationId
        ? 'present'
        : contextTrackDemand(mainLaneRailEvidence(viewModel.mainLane, viewModel.conversationId));
      setStableData(root, 'turnContextRail', railState);
      syncTurnContextRailHost(railState !== 'absent');
      setStableData(root, 'hasLaterContent', String(commitHasVisibleLaterBoundary));
      const railSignature = `${viewModel.conversationId}:${railState}:${mountedTurnIds.length}:${commitHasVisibleContextRail ? 1 : 0}`;
      if (railSignature !== lastRailSignature) {
        lastRailSignature = railSignature;
        const scheduleRailTracks = (root.ownerDocument.defaultView as
          (Window & { scheduleRailTracks?: () => void }) | null)?.scheduleRailTracks;
        scheduleRailTracks?.();
      }
    });
    options.onCommit?.(mountedTurnIds);
  };

  // Every render path commits here: one reader-state snapshot per commit
  // rather than a forced style recalculation per moved node.
  const commit = (): void => preserveReaderState(root, commitLatest);

  /* Opening or closing a tool panel is a reader gesture: follow is suspended
   * so the scroll anchor keeps the header where it was. An oversized panel
   * opens at its newest calls; its prose window is unaffected. */
  const toggleToolPanel = (presentationId: string): void => {
    const turn = findTurn(presentationId);
    const panel = turn && groupedTurnLayout(turn)?.panel;
    if (state.disposed || !turn || !panel) return;
    const open = !toolPanelOpen(turn, panel.defaultOpen);
    toolPanelChoices.set(presentationId, open);
    scrollAnchor?.suspendFollow?.();
    blockWindows.delete(presentationId);
    blockWindowEnds.delete(presentationId);
    commit();
  };

  /* Clicking a category/error pill in the tool panel header filters the mounted
   * list in place (and opens the panel if it was folded); clicking the active
   * pill again returns to all calls. */
  const toggleToolPanelFilter = (presentationId: string, filter: ToolPanelFilter): void => {
    const turn = findTurn(presentationId);
    const panel = turn && groupedTurnLayout(turn)?.panel;
    if (state.disposed || !turn || !panel) return;
    const isOpen = toolPanelOpen(turn, panel.defaultOpen);
    const current = toolPanelFilterOf(presentationId);
    if (!isOpen) {
      toolPanelChoices.set(presentationId, true);
      toolPanelFilters.set(presentationId, filter === 'all' ? 'all' : filter);
    } else if (filter === 'all' || current === filter) {
      toolPanelFilters.set(presentationId, 'all');
    } else {
      toolPanelFilters.set(presentationId, filter);
    }
    scrollAnchor?.suspendFollow?.();
    commit();
  };

  /* Folding the narration well is the same reader gesture; its notes stay
   * mounted, so no window changes. */
  const toggleNarration = (presentationId: string): void => {
    const turn = findTurn(presentationId);
    if (state.disposed || !turn || !groupedTurnLayout(turn)) return;
    narrationChoices.set(presentationId, !narrationOpen(turn));
    scrollAnchor?.suspendFollow?.();
    commit();
  };

  const toggleQueueExpanded = (): void => {
    if (state.disposed) return;
    const queue = state.latestViewModel?.queue ?? [];
    if (queue.length < 2) return;
    const summary = summarizeQueueBreakdown(queue);
    const currentlyExpanded = queueExpandedChoice ?? !summary.defaultCollapsed;
    queueExpandedChoice = !currentlyExpanded;
    queueVisibleLimit = QUEUE_EXPANDED_PAGE_SIZE;
    commit();
  };

  const showMoreQueue = (): void => {
    if (state.disposed) return;
    queueVisibleLimit += QUEUE_EXPANDED_PAGE_SIZE;
    commit();
  };

  return {
    blockWindows,
    blockWindowEnds,
    laneTurnContainers: () => laneTurnContainers,
    mountedTurnIds: () => mountedTurnIds,
    clearBlockWindows,
    clearInteractionChoices() {
      toolPanelChoices.clear();
      toolPanelFilters.clear();
      narrationChoices.clear();
      queueExpandedChoice = null;
      queueVisibleLimit = QUEUE_EXPANDED_PAGE_SIZE;
    },
    clearDomState() {
      syncTurnContextRailHost(false);
      railHostInner = null;
      railHostContainer = null;
      lastRailSignature = '';
      laneTurnContainers.clear();
      mountedTurnIds = [];
      clearBlockWindows();
    },
    removeRenderedNode,
    resolveRegion,
    commit,
    toggleToolPanel,
    toggleToolPanelFilter,
    toggleNarration,
    toggleQueueExpanded,
    showMoreQueue,
    noteToolPanelEngaged(presentationId: string) {
      if (presentationId && !toolPanelChoices.has(presentationId)) toolPanelChoices.set(presentationId, true);
    },
    noteNarrationEngaged(presentationId: string) {
      if (presentationId && !narrationChoices.has(presentationId)) narrationChoices.set(presentationId, true);
    },
  };
}

export type SurfaceLaneReconciler = ReturnType<typeof createSurfaceLaneReconciler>;
