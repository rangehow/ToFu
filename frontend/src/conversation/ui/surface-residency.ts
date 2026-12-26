/** Viewport residency, scroll-anchor preservation, and history scroll / pagination triggers for ConversationSurface. */
import { scheduleAnimationFrame } from './animation-frame-scheduler';
import { isHiddenByWorldWorkspace } from './conversation-viewport';
import type {
  ConversationLaneViewModel,
  ConversationTurnViewModel,
  ConversationViewModel,
} from '../presentation/conversation-view-model';
import type { EntryRegion } from '../presentation/grouped-turn-layout';
import type {
  ConversationSurfaceOptions,
  ConversationWindowState,
  ScrollAnchorPort,
} from './surface-contracts';
import {
  CONVERSATION_HISTORY_FILL_FRAMES,
  CONVERSATION_HISTORY_PAGE_TURNS,
  CONVERSATION_HISTORY_PREFETCH_VIEWPORTS,
  olderHistoryDue,
  planResidentRange,
  type ResidentBounds,
  type conversationWindowOptions,
} from './surface-windowing';
import {
  type ManagedBlocksContainerElement,
  type ManagedTurnElement,
  directPart,
  keyedBlockNodes,
} from './surface-dom';
import type {
  HistoryFlight,
  SurfaceEngineState,
} from './surface-lane-reconciler';

export const maxWindowStart = (total: number, maxTurns: number): number => (
  Math.max(0, total - maxTurns)
);

/* A shown context rail covers the Turns after it until the next shown rail
 * (info-rail track, agent dock host). Retiring that host while a covered
 * Turn stays resident drops the rail and its dock beside the reader's round,
 * so a top retirement stops at the nearest mounted host, a few Turns up. */
const RAIL_HOST_RETENTION_TURNS = 4;

const retainCoveringRailHost = (
  nodes: ReadonlyArray<Element>, mountedStart: number, nextStart: number,
): number => {
  const shownRail = (node: Element | undefined): boolean => {
    if (!node) return false;
    const managedRail = (node as ManagedTurnElement)._tofuContextRail;
    if (managedRail) return !managedRail.hidden;
    return Array.from(node.children).some(
      child => (child as HTMLElement).dataset.conversationPart === 'turn-context-rail'
        && !(child as HTMLElement).hidden,
    );
  };
  const lowest = Math.max(mountedStart, nextStart - RAIL_HOST_RETENTION_TURNS);
  for (let index = nextStart; index >= lowest; index -= 1) {
    if (shownRail(nodes[index - mountedStart])) return index;
  }
  return nextStart;
};

export interface SurfaceResidencyPorts {
  root: HTMLElement;
  options: ConversationSurfaceOptions;
  windowOptions: ReturnType<typeof conversationWindowOptions>;
  scrollAnchor: ScrollAnchorPort | null;
  state: SurfaceEngineState;
  blockWindows: Map<string, number>;
  blockWindowEnds: Map<string, number>;
  laneTurnContainers(): Map<string, HTMLElement>;
  resolveRegion(key: string): { turn: ConversationTurnViewModel; region: EntryRegion } | undefined;
  commit(): void;
}

/** Owns viewport residency planning, scroll/focus anchoring across commits, and history pagination flights. */
export function createSurfaceResidency(ports: SurfaceResidencyPorts) {
  const { root, options, windowOptions, scrollAnchor, state, blockWindows, blockWindowEnds } = ports;
  const historyFlights = new Map<string, HistoryFlight>();
  let historyEpoch = 0;
  const viewportHidden = (viewport: HTMLElement | undefined): boolean => (
    Boolean(viewport && isHiddenByWorldWorkspace(viewport))
  );
  let lastViewportTop = (scrollAnchor?.following || viewportHidden(options.scrollViewport))
    ? 0 : (options.scrollViewport?.scrollTop ?? 0);
  let wasFollowing = Boolean(scrollAnchor?.following);
  let cancelHistoryFrame: (() => void) | null = null;
  let historyFrameEpoch = 0;
  /* Latest reader direction awaiting the viewport frame; null is a passive
   * residency check after a render or a partially refilled buffer. */
  let viewportDemand: 'earlier' | 'later' | null = null;
  /* Per-frame scroll travel of the reader's latest gesture. Mounting looks
   * ahead by the distance the next frame may cover, so a fling never reaches
   * the mounted edge before the following residency frame. */
  let readerTravel = 0;
  /* Coalesce residency into one pending frame. A reader gesture renews a
   * bounded refill budget; each committed frame re-measures before mounting
   * more in the same direction. */
  let fillFrames = 0;
  let readerEventPending = false;

  const cancelHistoryDemand = (): void => {
    historyFrameEpoch += 1;
    viewportDemand = null;
    cancelHistoryFrame?.();
    cancelHistoryFrame = null;
  };

  const currentLaneWindowState = (
    lane: ConversationLaneViewModel,
  ): ConversationWindowState => {
    const maxTurns = state.laneBudgets.get(lane.laneId) ?? 0;
    const total = lane.turns.length;
    const laneWindow = state.laneWindows.get(lane.laneId) ?? {
      start: maxWindowStart(total, maxTurns),
      end: total,
      atTail: true,
      firstMountedTurnId: '',
      lastMountedTurnId: '',
      loadedTurns: total,
    };
    state.laneWindows.set(lane.laneId, laneWindow);
    let start = maxTurns > 0 ? Math.min(laneWindow.start, total) : total;
    let end = maxTurns > 0 ? Math.max(start, Math.min(laneWindow.end, total)) : total;
    // Turns removed under a stale range must not leave an empty transcript.
    if (maxTurns > 0 && total > 0 && end <= start) {
      start = maxWindowStart(total, maxTurns);
      end = total;
    }
    const batchSize = maxTurns > 0
      ? Math.min(windowOptions.batchSize, maxTurns) : 0;
    return { start, end, total, maxTurns, batchSize };
  };

  const currentWindowState = (): ConversationWindowState => (
    state.latestViewModel
      ? currentLaneWindowState(state.latestViewModel.mainLane)
      : {
        start: 0, end: 0, total: 0,
        maxTurns: windowOptions.maxTurns,
        batchSize: windowOptions.batchSize,
      }
  );

  const withScrollAnchor = (writeDom: () => void): void => {
    const preWriteViewportTop = (scrollAnchor?.following || viewportHidden(options.scrollViewport))
      ? lastViewportTop : (options.scrollViewport?.scrollTop ?? 0);
    const anchor = scrollAnchor?.capture(root);
    const focused = root.ownerDocument.activeElement as HTMLElement | null;
    const boundaryFocus = focused?.matches(
      '[data-conversation-window-action], [data-conversation-block-window-action]',
    ) ? focused : null;

    writeDom();

    if (anchor !== undefined) scrollAnchor?.restore(root, anchor);
    if (boundaryFocus && (!boundaryFocus.isConnected
      || (boundaryFocus as HTMLButtonElement).disabled || boundaryFocus.closest('[hidden]'))) {
      const viewportTop = options.scrollViewport?.getBoundingClientRect().top ?? 0;
      const target = [...root.querySelectorAll<HTMLElement>('[data-block-id]')]
        .find(node => !node.hidden && node.getBoundingClientRect().bottom > viewportTop);
      if (target) {
        const disclosure = target.querySelector<HTMLElement>('summary, button, a[href]');
        if (disclosure) disclosure.focus({ preventScroll: true });
        else { target.tabIndex = -1; target.focus({ preventScroll: true }); }
      }
    }

    // Avoid a post-write forced layout read on the streaming tail-follow hot path:
    // scrollAnchor.restore() defers tail pinning to after layout, so scrollTop has
    // not changed synchronously during commitLatest.
    const isFollowing = Boolean(scrollAnchor?.following);
    wasFollowing = isFollowing;
    lastViewportTop = (isFollowing || anchor === undefined || viewportHidden(options.scrollViewport))
      ? preWriteViewportTop
      : (options.scrollViewport?.scrollTop ?? 0);
  };

  let pendingRetainedTails: string[] = [];
  const queueRetainedTails = (laneIds: ReadonlyArray<string>): void => {
    for (const laneId of laneIds) {
      if (!pendingRetainedTails.includes(laneId)) pendingRetainedTails.push(laneId);
    }
  };

  /* A retained tail range stays valid while it still mounts the prefetch
   * distance above the viewport. Checked in the rAF read phase (never
   * synchronously after commit) so streaming commits never force a same-frame
   * layout flush or double commit. */
  const refillRetainedTails = (laneIds: ReadonlyArray<string>): boolean => {
    const viewport = options.scrollViewport;
    const viewportHeight = viewport?.clientHeight ?? 0;
    if (!viewport || !(viewportHeight > 0)) return false;
    const viewportTop = viewport.getBoundingClientRect().top + viewport.clientTop;
    let refilled = false;
    for (const laneId of laneIds) {
      const lane = state.lanesById.get(laneId);
      const laneWindow = state.laneWindows.get(laneId);
      const first = ports.laneTurnContainers().get(laneId)?.querySelector<HTMLElement>(':scope > [data-turn-id]');
      if (!lane || !laneWindow || !first) continue;
      const above = viewportTop - first.getBoundingClientRect().top;
      if (above >= viewportHeight * CONVERSATION_HISTORY_PREFETCH_VIEWPORTS) continue;
      const windowState = currentLaneWindowState(lane);
      laneWindow.start = Math.min(laneWindow.start, maxWindowStart(windowState.total, windowState.maxTurns));
      refilled = true;
    }
    return refilled;
  };

  /* Next older page for a lane whose loaded history above the reader is
   * running out, or null. Mounted Turns are measured; loaded Turns not mounted
   * yet count at their mean height. A failed page retries only on a renewed
   * reader gesture near the loaded top, never from a refill frame or from the
   * read-ahead distance; any other flight, including a landed page awaiting
   * its render, holds the lane. */
  const olderHistoryCursor = (
    laneId: string,
    lane: ConversationLaneViewModel,
    unmountedTurns: number,
    nodes: ReadonlyArray<Element>,
    boxOf: (node: Element | undefined) => { top: number; bottom: number } | null,
    measure: { viewportHeight: number; lookahead: number; readerEvent: boolean },
  ): number | null => {
    const history = lane.history;
    if (!history?.hasMore || history.nextBeforeOrdinal === null) return null;
    // Never auto-pull archived turns across an explicit session_boundary divider
    // during passive scrolling; the reader triggers earlier history explicitly
    // via the divider's "View earlier history" button.
    const startsAtSessionBoundary = lane.turns[0]?.kind === 'session_boundary'
      || lane.turns[0]?.blocks.some((b) => b.kind === 'session-boundary');
    if (startsAtSessionBoundary) return null;
    const flight = historyFlights.get(laneId);
    const failed = flight?.state === 'failed';
    if (flight && !(failed && measure.readerEvent)) return null;
    const first = boxOf(nodes[0]);
    const last = boxOf(nodes[nodes.length - 1]);
    if (!first || !last) return null;
    return olderHistoryDue({
      viewportHeight: measure.viewportHeight,
      mountedTop: first.top,
      unmountedTurns,
      averageTurnHeight: (last.bottom - first.top) / nodes.length,
      lookahead: measure.lookahead,
      ...(failed ? { viewports: CONVERSATION_HISTORY_PREFETCH_VIEWPORTS } : {}),
    }) ? history.nextBeforeOrdinal : null;
  };

  const requestHistory = (laneId: string, cursor: number, readerInitiated = true): boolean => {
    if (!options.onIntent || historyFlights.get(laneId)?.state === 'loading') return false;
    const flight: HistoryFlight = { state: 'loading', cursor };
    const epoch = historyEpoch;
    historyFlights.set(laneId, flight);
    // A residency prefetch is not reader intent and leaves the follow latch.
    if (readerInitiated) scrollAnchor?.suspendFollow?.();
    ports.commit();
    let result: void | Promise<unknown>;
    try {
      result = options.onIntent({
        type: 'load-earlier-turns',
        conversationId: state.currentConversationId,
        laneId,
        beforeOrdinal: cursor,
        limit: CONVERSATION_HISTORY_PAGE_TURNS,
      });
    } catch {
      flight.state = 'failed';
      ports.commit();
      return true;
    }
    // Legacy void intent hosts own their settlement; production forwards the
    // coordinator promise. Never invent successful storage reads from DOM.
    if (!result || typeof result.then !== 'function') {
      historyFlights.delete(laneId);
      ports.commit();
      return true;
    }
    void result.then(() => {
      if (state.disposed || historyEpoch !== epoch || historyFlights.get(laneId) !== flight) return;
      // The coordinator published the page and the Store render that carries
      // it is already scheduled; its advanced cursor retires this flight in the
      // same anchored commit that mounts the page. Retiring it here painted an
      // idle boundary over the previous window first (a jump at the loaded top)
      // and let a reader frame queued before that render read the page again.
      // A page no render consumes retires on the frame after.
      const retire = (): void => {
        if (state.disposed || historyEpoch !== epoch || historyFlights.get(laneId) !== flight) return;
        historyFlights.delete(laneId);
        ports.commit();
      };
      const view = root.ownerDocument.defaultView;
      if (view) scheduleAnimationFrame(view, retire); else retire();
    }, () => {
      if (state.disposed || historyEpoch !== epoch || historyFlights.get(laneId) !== flight) return;
      flight.state = 'failed';
      ports.commit();
    });
    return true;
  };

  const moveWindow = (
    direction: 'earlier' | 'later',
    laneId = 'main',
  ): boolean => {
    const lane = state.lanesById.get(laneId);
    if (state.disposed || !state.latestViewModel || !lane) return false;
    const windowState = currentLaneWindowState(lane);
    if (windowState.maxTurns <= 0) return false;
    const laneWindow = state.laneWindows.get(laneId);
    if (!laneWindow) return false;
    // Explicit paging moves the whole range; scroll demand alone resizes it.
    const count = Math.max(1, windowState.end - windowState.start);
    const nextStart = Math.max(0, Math.min(
      windowState.total - count,
      windowState.start + (direction === 'earlier' ? -1 : 1)
        * Math.min(windowState.batchSize, Math.max(1, Math.floor(windowState.maxTurns / 2))),
    ));
    if (nextStart === windowState.start) {
      if (direction === 'earlier' && lane.history?.hasMore
          && lane.history.nextBeforeOrdinal !== null) {
        laneWindow.atTail = false;
        return requestHistory(laneId, lane.history.nextBeforeOrdinal);
      }
      return false;
    }
    laneWindow.start = nextStart;
    laneWindow.end = nextStart + count;
    scrollAnchor?.suspendFollow?.();
    laneWindow.atTail = laneWindow.end === windowState.total;
    ports.commit();
    return true;
  };

  const moveBlockWindow = (turnKey: string, direction: 'earlier' | 'later'): boolean => {
    if (state.disposed) return false;
    const current = blockWindows.get(turnKey);
    if (current == null) return false;
    const target = ports.resolveRegion(turnKey);
    if (!target) return false;
    const step = Math.min(windowOptions.blockBatchSize, Math.max(1, Math.floor(state.viewportBlockBudget / 2)));
    const residentEnd = blockWindowEnds.get(turnKey);
    const length = target.region.end - target.region.start;
    if (target.region.kind === 'process') {
      // An in-card row reveals more calls at its own edge; the calls already
      // on screen stay mounted until the hard per-Turn cap.
      const cap = windowOptions.maxBlocksPerTurn;
      const end = Math.min(length, residentEnd ?? current + state.viewportBlockBudget);
      const start = direction === 'earlier' ? Math.max(0, current - step) : current;
      const nextEnd = direction === 'earlier' ? Math.min(end, start + cap) : Math.min(length, end + step);
      const nextStart = Math.max(start, nextEnd - cap);
      if (nextStart === current && nextEnd === end) return false;
      scrollAnchor?.suspendFollow?.();
      blockWindows.set(turnKey, nextStart);
      blockWindowEnds.set(turnKey, nextEnd === length ? Number.POSITIVE_INFINITY : nextEnd);
      ports.commit();
      return true;
    }
    // A scroll-resident range pages whole, like the Turn window.
    const count = residentEnd === undefined ? state.viewportBlockBudget : Math.max(1, residentEnd - current);
    const next = Math.max(0, Math.min(length - count,
      current + (direction === 'earlier' ? -step : step)));
    if (next === current) return false;
    scrollAnchor?.suspendFollow?.();
    blockWindows.set(turnKey, next);
    if (residentEnd !== undefined) blockWindowEnds.set(turnKey, next + count);
    ports.commit();
    return true;
  };

  /* Measured residency for every rendered lane and oversized block range.
   * One plan per range per pass; returns whether a commit changed residency.
   * Without reader demand a pass only retires far content, in both directions;
   * mounting and history requests follow the reader's direction alone. */
  const updateResidency = (
    demand: 'earlier' | 'later' | null,
    readerEvent: boolean,
    turnBudget: number,
  ): number => {
    const viewport = options.scrollViewport;
    if (!viewport || !state.latestViewModel) return 0;
    const viewportHeight = viewport.clientHeight;
    if (!(viewportHeight > 0)) return 0;
    const viewportTop = viewport.getBoundingClientRect().top + viewport.clientTop;
    const edgeLimit = Math.min(240, viewportHeight / 2);
    const lookahead = demand ? Math.min(viewportHeight * 4, readerTravel * 2) : 0;
    const directions = demand ? [demand] : (['earlier', 'later'] as const);
    const boxCache = new Map<Element, { top: number; bottom: number } | null>();
    const boxOf = (node: Element | undefined): { top: number; bottom: number } | null => {
      if (!node) return null;
      if (boxCache.has(node)) return boxCache.get(node)!;
      const rect = node.getBoundingClientRect();
      const box = rect.width > 0 || rect.height > 0
        ? { top: rect.top - viewportTop, bottom: rect.bottom - viewportTop } : null;
      boxCache.set(node, box);
      return box;
    };
    let changed = false;
    let mounted = 0;
    const prefetch: Array<[string, number]> = [];
    for (const [laneId, container] of ports.laneTurnContainers()) {
      const lane = state.lanesById.get(laneId);
      const laneWindow = state.laneWindows.get(laneId);
      if (!lane || !laneWindow || container.hidden || !container.isConnected) continue;
      const windowState = currentLaneWindowState(lane);
      const nodes = Array.from(container.children)
        .filter(node => (node as HTMLElement).dataset.turnId !== undefined);
      if (windowState.maxTurns <= 0 || nodes.length !== windowState.end - windowState.start) continue;
      // The snapshot's byte budget always admits the newest Turn, so a huge
      // reply can arrive without the input Turn that opened its round. Fetch
      // that page without reader demand: the round's context rail, agent dock,
      // edit and retry controls live on its input Turn.
      // Only while the reader is inside that first Turn: a lane with no input
      // Turn at all must not page its whole history unasked.
      const opening = lane.history;
      const firstBox = windowState.start === 0 ? boxOf(nodes[0]) : null;
      const startsAtSessionBoundary = lane.turns[0]?.kind === 'session_boundary'
        || lane.turns[0]?.blocks.some((b) => b.kind === 'session-boundary');
      if (firstBox && firstBox.bottom > -viewportHeight
          && opening?.hasMore && opening.nextBeforeOrdinal !== null
          && !startsAtSessionBoundary
          && !historyFlights.has(laneId) && !lane.turns.some(turn => turn.role === 'user')) {
        prefetch.push([laneId, opening.nextBeforeOrdinal]);
      }
      const older = demand === 'earlier' && !prefetch.some(([pending]) => pending === laneId)
        ? olderHistoryCursor(laneId, lane, windowState.start, nodes, boxOf,
          { viewportHeight, lookahead, readerEvent })
        : null;
      if (older !== null) prefetch.push([laneId, older]);
      const bounds: ResidentBounds = offset => boxOf(nodes[offset]);
      for (const direction of directions) {
        const cap = state.laneCaps.get(laneId) ?? windowState.maxTurns;
        const batch = Math.max(1, Math.min(windowOptions.batchSize, cap));
        const plan = planResidentRange(windowState, windowState.total, direction, bounds, {
          viewportHeight, cap, edgeLimit, lookahead,
          batch: demand ? Math.min(batch, Math.max(0, turnBudget - mounted)) : 0,
        });
        if (!plan.range) continue;
        const start = plan.range.start > windowState.start
          ? retainCoveringRailHost(nodes, windowState.start, plan.range.start) : plan.range.start;
        if (start === windowState.start && plan.range.end === windowState.end) continue;
        mounted += Math.max(0, windowState.start - start)
          + Math.max(0, plan.range.end - windowState.end);
        laneWindow.start = start;
        laneWindow.end = plan.range.end;
        laneWindow.atTail = plan.range.end === windowState.total;
        changed = true;
        break;
      }
    }
    const blockBatch = demand ? Math.max(1, Math.min(windowOptions.blockBatchSize, state.viewportBlockBudget)) : 0;
    // Following resets block windows to the live tail on every stream frame;
    // growing them meanwhile would mount and retire the same blocks per frame.
    const blockNodes = scrollAnchor?.following ? []
      : root.querySelectorAll<HTMLElement>('[data-presentation-id]');
    for (const node of blockNodes) {
      const blocksContainer = directPart(directPart(node, 'turn-content') ?? node, 'turn-blocks') as
        ManagedBlocksContainerElement | null;
      const windows = blocksContainer?._tofuBlockWindows;
      if (!blocksContainer || blocksContainer.hidden || !windows?.length) continue;
      const keyed = keyedBlockNodes(blocksContainer);
      // Each region measures only its own window's nodes; pinned head/trail
      // entries and in-place boundary rows never enter its geometry.
      for (const window of windows) {
        // Calls page only through their in-card rows, which promise a click:
        // scrolling neither mounts nor retires them.
        if (window.kind === 'process' || !blockWindows.has(window.key)) continue;
        const { start, end } = window;
        const blocks = keyed.filter(child => child.dataset.blockRegion === window.kind);
        if (blocks.length !== end - start) continue;
        for (const direction of directions) {
          const plan = planResidentRange({ start, end }, window.length, direction,
            offset => boxOf(blocks[offset]), {
              viewportHeight, cap: windowOptions.maxBlocksPerTurn, batch: blockBatch, edgeLimit, lookahead,
            });
          if (!plan.range) continue;
          mounted += Math.max(0, start - plan.range.start) + Math.max(0, plan.range.end - end);
          blockWindows.set(window.key, plan.range.start);
          blockWindowEnds.set(window.key, plan.range.end);
          changed = true;
          break;
        }
      }
    }
    if (changed) ports.commit();
    for (const [laneId, cursor] of prefetch) requestHistory(laneId, cursor, false);
    // A retirement-only commit still counts as progress for the caller.
    return changed ? Math.max(1, mounted) : 0;
  };

  /* One frame of residency. Never follow a DOM commit with a synchronous
   * second getBoundingClientRect() pass in the same frame (which forces a
   * full style recalc + layout); any remaining demand continues on the next
   * animation frame via `fillFrames`. */
  const runResidencyFrame = (demand: 'earlier' | 'later' | null, readerEvent: boolean): boolean => {
    if (pendingRetainedTails.length > 0) {
      const lanes = pendingRetainedTails;
      pendingRetainedTails = [];
      if (refillRetainedTails(lanes)) {
        ports.commit();
        return true;
      }
    }
    const budget = Math.max(1, windowOptions.batchSize);
    return updateResidency(demand, readerEvent, budget) > 0;
  };

  const scheduleResidency = (direction: 'earlier' | 'later' | null, readerEvent: boolean): void => {
    const view = options.scrollViewport?.ownerDocument.defaultView;
    if (!view || state.disposed) return;
    if (direction) viewportDemand = direction;
    if (readerEvent) {
      fillFrames = CONVERSATION_HISTORY_FILL_FRAMES;
      readerEventPending = true;
    }
    if (cancelHistoryFrame) return;
    const epoch = ++historyFrameEpoch;
    cancelHistoryFrame = scheduleAnimationFrame(view, () => {
      if (state.disposed || epoch !== historyFrameEpoch) return;
      cancelHistoryFrame = null;
      const frameDemand = viewportDemand;
      const frameReaderEvent = readerEventPending;
      viewportDemand = null;
      readerEventPending = false;
      if (runResidencyFrame(frameDemand, frameReaderEvent) && frameDemand && fillFrames > 0) {
        fillFrames -= 1;
        scheduleResidency(frameDemand, false);
      }
    });
  };

  const shouldSkipResidency = (
    previous: ConversationViewModel | null,
    viewModel: ConversationViewModel,
    reset: boolean,
    refilled: boolean,
  ): boolean => {
    if (reset || !previous || refilled || !scrollAnchor?.following) return false;
    const sameTurnCounts = viewModel.mainLane.turns.length === previous.mainLane.turns.length
      && viewModel.orphanLanes.length === previous.orphanLanes.length
      && viewModel.orphanLanes.every((lane, idx) =>
        lane.laneId === previous.orphanLanes[idx]?.laneId
        && lane.turns.length === previous.orphanLanes[idx]?.turns.length);
    if (!sameTurnCounts) return false;
    for (const [laneId, lane] of state.lanesById) {
      const win = state.laneWindows.get(laneId);
      if (!win) continue;
      const cap = state.laneCaps.get(laneId);
      if (cap !== undefined && (win.end - win.start) > cap) return false;
      const opening = lane.history;
      if (win.start === 0 && opening?.hasMore && opening.nextBeforeOrdinal !== null
          && !historyFlights.has(laneId) && !lane.turns.some(turn => turn.role === 'user')) {
        return false;
      }
    }
    return true;
  };

  const onHistoryScroll = (event: Event): void => {
    const viewport = options.scrollViewport;
    if (!viewport || state.disposed) return;
    if (event.type === 'wheel'
        && (event.target as Element | null)?.closest?.('[data-conversation-part="turn-context-card"]')) {
      return;
    }
    const top = viewport.scrollTop;
    const isFollowing = Boolean(scrollAnchor?.following);
    // While tail-following, `lastViewportTop` is kept unmeasured to avoid forced
    // layout reads on every stream frame. When the reader breaks follow (e.g.
    // scrollbar drag or keyboard navigation), anchor against the tail offset so
    // the first upward scroll is classified as `'earlier'` rather than `'later'`.
    if (wasFollowing && !isFollowing) {
      const tailTop = Math.max(0, viewport.scrollHeight - viewport.clientHeight);
      if (tailTop > lastViewportTop) lastViewportTop = tailTop;
    }
    wasFollowing = isFollowing;
    const wheelDelta = event.type === 'wheel' ? (event as WheelEvent).deltaY : 0;
    if (Math.abs(top - lastViewportTop) < 1 && wheelDelta === 0) return;
    const direction = wheelDelta !== 0 ? (wheelDelta < 0 ? 'earlier' : 'later')
      : top < lastViewportTop ? 'earlier' : 'later';
    if (event.type === 'scroll') readerTravel = Math.abs(top - lastViewportTop);
    lastViewportTop = top;
    scheduleResidency(direction, true);
  };
  options.scrollViewport?.addEventListener('scroll', onHistoryScroll, { passive: true });
  options.scrollViewport?.addEventListener('wheel', onHistoryScroll, { passive: true });

  return {
    getFlight: (laneId: string): HistoryFlight | undefined => historyFlights.get(laneId),
    pruneFlights() {
      for (const [laneId, flight] of historyFlights) {
        const history = state.lanesById.get(laneId)?.history;
        if (!history?.hasMore || history.nextBeforeOrdinal !== flight.cursor) historyFlights.delete(laneId);
      }
    },
    cancelHistoryDemand,
    resetForConversation() {
      historyFlights.clear();
      historyEpoch += 1;
      cancelHistoryDemand();
      pendingRetainedTails = [];
      readerTravel = 0;
    },
    withScrollAnchor,
    syncViewportTop() {
      wasFollowing = Boolean(scrollAnchor?.following);
      lastViewportTop = options.scrollViewport?.scrollTop ?? 0;
    },
    currentLaneWindowState,
    currentWindowState,
    queueRetainedTails,
    refillRetainedTails,
    moveWindow,
    moveBlockWindow,
    shouldSkipResidency,
    scheduleResidency,
    dispose() {
      options.scrollViewport?.removeEventListener('scroll', onHistoryScroll);
      options.scrollViewport?.removeEventListener('wheel', onHistoryScroll);
      cancelHistoryDemand();
      pendingRetainedTails = [];
      historyEpoch += 1;
      historyFlights.clear();
    },
  };
}

export type SurfaceResidency = ReturnType<typeof createSurfaceResidency>;
