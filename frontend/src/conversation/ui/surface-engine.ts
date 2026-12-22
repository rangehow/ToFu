/** Keyed reconciliation, viewport residency and intent lifecycle. Receives
 * appearance through a typed port; no CSS, visual copy, transport or settlement.
 * Entry: createConversationSurfaceEngine; composition: conversation-surface.ts. */
import type { ConversationSurfaceDesign } from './surface-design-contracts';
import type { ConversationLaneViewModel } from '../presentation/conversation-view-model';
import { prepareSurfaceWindows, type SurfaceLaneWindow } from './surface-window-preparation';
import { finishSurfaceCleanup } from './surface-node-lifecycle';
import type {
  ConversationSurface,
  ConversationSurfaceOptions,
} from './surface-contracts';
import { conversationWindowOptions } from './surface-windowing';
import {
  createConversationViewportPort,
  isHiddenByWorldWorkspace,
} from './conversation-viewport';
import {
  createSurfaceLaneReconciler,
  type SurfaceEngineState,
} from './surface-lane-reconciler';
import {
  createSurfaceResidency,
  maxWindowStart,
  type SurfaceResidency,
} from './surface-residency';

/** Construct one lifecycle-bound owner for a conversation container. */
export function createConversationSurfaceEngine(
  container: HTMLElement,
  options: ConversationSurfaceOptions,
  design: ConversationSurfaceDesign,
): ConversationSurface {
  const root = container.ownerDocument.createElement('section');
  design.decorate(root, 'root');
  root.dataset.conversationSurface = 'turn-store';
  container.appendChild(root);
  const windowOptions = conversationWindowOptions(options.windowing);
  const ownedScrollAnchor = !options.scrollAnchor && options.scrollViewport
    ? createConversationViewportPort(options.scrollViewport, {
      ...options.viewport,
      canFollowLatest: () => root.dataset.hasLaterContent !== 'true'
        && (options.viewport?.canFollowLatest?.() ?? true),
    })
    : null;
  const scrollAnchor = options.scrollAnchor ?? ownedScrollAnchor;

  const state: SurfaceEngineState = {
    disposed: false,
    currentConversationId: '',
    latestViewModel: null,
    viewportBlockBudget: windowOptions.maxBlocksPerTurn,
    /* Mounted Turn range per lane. Identities re-map it across prepended history
     * pages and tail appends; scroll demand grows or retires it by measured
     * geometry, while explicit paging moves the whole range. */
    laneWindows: new Map<string, SurfaceLaneWindow>(),
    /* Initial/tail and explicit-paging Turn count per lane. */
    laneBudgets: new Map<string, number>(),
    /* Upper bound of a lane's mounted range under scroll demand. */
    laneCaps: new Map<string, number>(),
    lanesById: new Map<string, ConversationLaneViewModel>(),
  };
  /* Consumed by the first render only; later renders own their windows. */
  let initialTail = options.retainedTail ?? null;

  let residency!: SurfaceResidency;
  const reconciler = createSurfaceLaneReconciler({
    root,
    options,
    design,
    windowOptions,
    scrollAnchor,
    state,
    getHistoryFlight: laneId => residency.getFlight(laneId),
    currentLaneWindowState: lane => residency.currentLaneWindowState(lane),
    currentWindowState: () => residency.currentWindowState(),
    withScrollAnchor: writeDom => residency.withScrollAnchor(writeDom),
  });
  residency = createSurfaceResidency({
    root,
    options,
    windowOptions,
    scrollAnchor,
    state,
    blockWindows: reconciler.blockWindows,
    blockWindowEnds: reconciler.blockWindowEnds,
    laneTurnContainers: () => reconciler.laneTurnContainers(),
    resolveRegion: key => reconciler.resolveRegion(key),
    commit: () => reconciler.commit(),
  });

  const emitIntent = (event: Event): void => {
    const eventTarget = event.target instanceof Element ? event.target : null;
    if (!eventTarget || !root.contains(eventTarget)) return;
    // A reader engaging with a call keeps its panel open once the Turn settles.
    const engaged = eventTarget.closest<HTMLElement>('[data-turn-zone="process"]')
      ?.closest<HTMLElement>('[data-presentation-id]')?.dataset.presentationId;
    if (engaged) reconciler.noteToolPanelEngaged(engaged);
    // Likewise a reader working inside a note keeps the narration well open.
    const reading = eventTarget.closest<HTMLElement>('[data-narration-well-body]')
      ?.closest<HTMLElement>('[data-presentation-id]')?.dataset.presentationId;
    if (reading) reconciler.noteNarrationEngaged(reading);

    if (design.imagePreview(event, eventTarget, options.onPreviewImage)) return;
    const panelFilter = eventTarget.closest<HTMLElement>('[data-conversation-tool-filter]');
    if (panelFilter) {
      event.preventDefault();
      const filter = panelFilter.dataset.conversationToolFilter;
      if (filter === 'read' || filter === 'run' || filter === 'edit' || filter === 'other' || filter === 'error' || filter === 'all') {
        reconciler.toggleToolPanelFilter(
          panelFilter.closest<HTMLElement>('[data-presentation-id]')?.dataset.presentationId || '',
          filter,
        );
      }
      return;
    }
    const panelToggle = eventTarget.closest<HTMLElement>('[data-conversation-tool-panel]');
    if (panelToggle) {
      event.preventDefault();
      reconciler.toggleToolPanel(
        panelToggle.closest<HTMLElement>('[data-presentation-id]')?.dataset.presentationId || '',
      );
      return;
    }
    const narrationToggle = eventTarget.closest<HTMLElement>('[data-conversation-narration]');
    if (narrationToggle) {
      event.preventDefault();
      reconciler.toggleNarration(
        narrationToggle.closest<HTMLElement>('[data-presentation-id]')?.dataset.presentationId || '',
      );
      return;
    }
    const queueToggle = eventTarget.closest<HTMLElement>('[data-conversation-queue-toggle]');
    if (queueToggle) {
      event.preventDefault();
      reconciler.toggleQueueExpanded();
      return;
    }
    const queueMore = eventTarget.closest<HTMLElement>('[data-conversation-queue-more]');
    if (queueMore) {
      event.preventDefault();
      reconciler.showMoreQueue();
      return;
    }
    const target = eventTarget.closest<HTMLElement>(
      '[data-conversation-action], [data-conversation-window-action],'
      + ' [data-conversation-block-window-action]',
    );
    if (!target || !root.contains(target)) return;
    const windowAction = target.dataset.conversationWindowAction;
    if (windowAction === 'earlier' || windowAction === 'later') {
      event.preventDefault();
      residency.moveWindow(windowAction, target.dataset.laneId || 'main');
      return;
    }
    const blockAction = target.dataset.conversationBlockWindowAction;
    if (blockAction === 'earlier' || blockAction === 'later') {
      event.preventDefault();
      residency.moveBlockWindow(target.dataset.turnKey || '', blockAction);
      return;
    }
    const turnNode = target.closest<HTMLElement>('[data-turn-id]');
    const blockNode = target.closest<HTMLElement>('[data-block-id]');
    const laneNode = target.closest<HTMLElement>('[data-lane-id]');
    const queueNode = target.closest<HTMLElement>('[data-queue-id]');
    const commandId = target.dataset.fileChangesCommandId;
    const expectedProjectionRevision = Number(target.dataset.fileChangesRevision);
    options.onIntent?.({
      type: target.dataset.conversationAction ?? '',
      conversationId: state.currentConversationId,
      ...(turnNode?.dataset.turnId ? { turnId: turnNode.dataset.turnId } : {}),
      ...(blockNode?.dataset.blockId ? { blockId: blockNode.dataset.blockId } : {}),
      ...(laneNode?.dataset.laneId ? { laneId: laneNode.dataset.laneId } : {}),
      ...(queueNode?.dataset.queueId ? { queueId: queueNode.dataset.queueId } : {}),
      ...(target.dataset.operation ? { operation: target.dataset.operation } : {}),
      ...(commandId && Number.isSafeInteger(expectedProjectionRevision) && expectedProjectionRevision >= 0
        ? { fileChangesRequest: { commandId, expectedProjectionRevision } } : {}),
    });
  };
  root.addEventListener('click', emitIntent);

  const onImageKeydown = (event: KeyboardEvent): void => {
    if (event.defaultPrevented || event.repeat || event.altKey || event.ctrlKey || event.metaKey
        || (event.key !== 'Enter' && event.key !== ' ')) return;
    const target = event.target instanceof Element ? event.target : null;
    if (target && design.isImagePreviewTarget(target)) emitIntent(event);
  };
  root.addEventListener('keydown', onImageKeydown);

  return {
    root,
    get windowState() { return residency.currentWindowState(); },
    get mountedTurnIds() { return reconciler.mountedTurnIds(); },
    get retainedTail() {
      const lane = state.latestViewModel?.mainLane;
      const laneWindow = lane ? state.laneWindows.get(lane.laneId) : undefined;
      if (!lane || !laneWindow?.atTail || laneWindow.end !== lane.turns.length) return null;
      const tailStart = maxWindowStart(lane.turns.length, state.laneBudgets.get(lane.laneId) ?? 0);
      const firstTurnId = lane.turns[laneWindow.start]?.turnId;
      const lastTurnId = lane.turns[lane.turns.length - 1]?.turnId;
      return laneWindow.start > tailStart && firstTurnId && lastTurnId
        ? { firstTurnId, lastTurnId } : null;
    },
    render(viewModel) {
      if (state.disposed) throw new Error('ConversationSurface is disposed.');
      const previous = state.latestViewModel;
      const reset = !previous || previous.conversationId !== viewModel.conversationId;
      if (reset) {
        reconciler.clearBlockWindows();
        reconciler.clearInteractionChoices();
        residency.resetForConversation();
      }
      const cachedViewportHeight = scrollAnchor?.cachedClientHeight?.();
      const viewport = options.scrollViewport;
      const viewportHeight = typeof cachedViewportHeight === 'number'
        && Number.isFinite(cachedViewportHeight) && cachedViewportHeight > 0
        ? cachedViewportHeight
        : (viewport && !isHiddenByWorldWorkspace(viewport) ? viewport.clientHeight : 0);
      const prepared = prepareSurfaceWindows(
        viewModel, state.laneWindows, windowOptions, {
          reset, viewportHeight,
          geometric: Boolean(options.scrollViewport), following: scrollAnchor?.following,
        }, initialTail,
      );
      state.lanesById = prepared.lanesById;
      state.laneWindows = prepared.laneWindows;
      state.laneBudgets = prepared.laneBudgets;
      state.laneCaps = prepared.laneCaps;
      state.viewportBlockBudget = prepared.viewportBlockBudget;
      initialTail = null;
      residency.pruneFlights();

      if (scrollAnchor?.following) reconciler.clearBlockWindows();
      state.latestViewModel = viewModel;
      reconciler.commit();
      if (prepared.retainedTails.length > 0) {
        residency.queueRetainedTails(prepared.retainedTails);
      }
      if (reset && previous) scrollAnchor?.followLatest?.(root, { force: true, defer: true });
      if (prepared.retainedTails.length > 0 || !residency.shouldSkipResidency(previous, viewModel, reset, false)) {
        residency.scheduleResidency(null, false);
      }
    },
    showEarlier() { return residency.moveWindow('earlier', 'main'); },
    showLater() { return residency.moveWindow('later', 'main'); },
    revealTurn(turnId, target) {
      if (state.disposed || !state.latestViewModel) return false;
      const lane = state.latestViewModel.mainLane;
      const index = lane.turns.findIndex(turn => turn.turnId === turnId);
      const windowState = residency.currentLaneWindowState(lane);
      if (index < 0 || windowState.maxTurns <= 0) return false;
      residency.cancelHistoryDemand();
      scrollAnchor?.suspendFollow?.();
      if (index < windowState.start || index >= windowState.end) {
        const laneWindow = state.laneWindows.get(lane.laneId)!;
        laneWindow.start = Math.min(index, maxWindowStart(windowState.total, windowState.maxTurns));
        laneWindow.end = Math.min(windowState.total, laneWindow.start + windowState.maxTurns);
        laneWindow.atTail = laneWindow.end === windowState.total;
        laneWindow.firstMountedTurnId = lane.turns[laneWindow.start]?.turnId ?? '';
        laneWindow.lastMountedTurnId = lane.turns[laneWindow.end - 1]?.turnId ?? '';
        reconciler.commit();
        residency.scheduleResidency(null, false);
      }
      const aligned = scrollAnchor?.scrollToTurn?.(root, turnId, () => {
        // Native scroll events arrive later. This exact navigation is not a
        // reader gesture asking the lazy boundary to move another window.
        residency.syncViewportTop();
      }, target);
      return aligned ?? true;
    },
    isNearLatest(threshold) {
      return !state.disposed && root.dataset.hasLaterContent !== 'true'
        && (scrollAnchor?.isNearBottom?.(threshold) ?? true);
    },
    followLatest(intent) {
      if (state.disposed) return;
      const force = intent?.force !== false;
      if (!force && (scrollAnchor?.following === false
        || root.dataset.hasLaterContent === 'true')) return;
      if (force) residency.cancelHistoryDemand();
      // Routine layout nudges never rebuild a correct transcript. Explicit
      // latest intent restores every expanded lane and block window first.
      if (force && state.latestViewModel
        && (reconciler.blockWindows.size || root.dataset.hasLaterContent === 'true')) {
        reconciler.clearBlockWindows();
        for (const [laneId, laneWindow] of state.laneWindows) {
          const lane = state.lanesById.get(laneId);
          if (!lane) continue;
          const windowState = residency.currentLaneWindowState(lane);
          laneWindow.start = maxWindowStart(windowState.total, windowState.maxTurns);
          laneWindow.end = windowState.total;
          laneWindow.atTail = true;
          laneWindow.firstMountedTurnId = lane.turns[laneWindow.start]?.turnId ?? '';
          laneWindow.lastMountedTurnId = lane.turns[windowState.total - 1]?.turnId ?? '';
        }
        reconciler.commit();
      }
      scrollAnchor?.followLatest?.(root, { force });
      if (force) residency.scheduleResidency(null, false);
    },
    dispose() {
      if (state.disposed) return;
      state.disposed = true;
      root.removeEventListener('click', emitIntent);
      root.removeEventListener('keydown', onImageKeydown);
      residency.dispose();
      finishSurfaceCleanup([
        () => ownedScrollAnchor?.dispose?.(),
        () => reconciler.removeRenderedNode(root),
        () => reconciler.clearInteractionChoices(),
        () => {
          state.latestViewModel = null;
          state.lanesById.clear();
          state.laneWindows.clear();
          state.laneBudgets.clear();
          state.laneCaps.clear();
          reconciler.clearDomState();
          root.replaceChildren();
          root.remove();
        },
      ]);
    },
  };
}
