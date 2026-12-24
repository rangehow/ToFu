/**
 * Lazy Conversation Context & Execution Dock (`conversation-dock`) surface.
 *
 * Responsibility: own the right-hand conversation cockpit's lifecycle,
 * drag-to-resize width preference, section disclosures, and read-only wiring
 * into existing authoritative projections (TurnStore, context-bar, background
 * activity, deliverables studio, artifacts, and workspace state).
 *
 * Loaded dynamically from `application.ts` so `main.ts` startup pays zero
 * bytes for lit-html or dock templates/styles.
 */
import './surface.css';
import type { AgentDockItem } from '../../agent-sidebar-dock';
import { t as i18nT } from '../../i18n';
import { defineSurface, type SurfaceHandle } from '../runtime';
import {
  projectConversationDock,
  type DockBackgroundCommandInput,
  type DockCinemaSnapshotInput,
  type DockContextMeterInput,
  type DockProjectionInput,
  type DockProjectStateInput,
  type DockPublishedArtifactInput,
} from './projection';
import type {
  ConversationDockActions,
  ConversationDockModel,
  ConversationDockViewState,
  DockAssetFilter,
  DockDeliverableItem,
  DockSectionId,
  DockWorkingFactsSummary,
} from './types';
import { renderConversationDockView, type ConversationDockViewProps } from './view';

export type {
  ConversationDockActions,
  ConversationDockModel,
  ConversationDockViewState,
  DockAssetFilter,
  DockDeliverableItem,
  DockSectionId,
  DockWorkingFactsSummary,
} from './types';
export {
  hasTurnWorkingFactsEvidence,
  projectConversationDock,
  type DockProjectionInput,
} from './projection';

export const DOCK_WIDTH_MIN = 280;
export const DOCK_WIDTH_MAX = 480;
export const DOCK_WIDTH_DEFAULT = 336;
export const DOCK_STORAGE_WIDTH_KEY = 'tofu_conv_dock_width';
export const DOCK_STORAGE_COLLAPSED_KEY = 'tofu_conv_dock_collapsed';

export interface ConversationDockHostPorts {
  readonly document?: Document;
  readonly window?: Window;
  readonly translate?: (key: string, vars?: Record<string, string | number>) => string;
  readonly readProjectionInput: () => DockProjectionInput;
  readonly readAgents?: () => readonly AgentDockItem[];
  readonly onClose: () => void;
  readonly onWidthChange?: (widthPx: number) => void;
  readonly onOpenInspector?: () => void;
  readonly onCompactContext?: (convId: string) => void;
  readonly onOpenCompactionHistory?: (convId: string) => void;
  readonly onOpenWorkingFacts?: (convId: string) => void;
  readonly loadWorkingFactsSummary?: (
    convId: string,
    signal: AbortSignal,
  ) => Promise<DockWorkingFactsSummary | null>;
  readonly onOpenProjectModal?: () => void;
  readonly onOpenProjectBrain?: () => void;
  readonly onOpenToolsPopover?: (anchor: HTMLElement) => void;
  readonly onOpenMemoryModal?: () => void;
  readonly onOpenResources?: () => void;
  readonly onOpenArtifactsLibrary?: () => void;
  readonly onOpenArtifact?: (artifactId: string) => void;
  readonly onOpenSlideStudio?: (deckPath: string, convId: string) => void;
  readonly onOpenVideoTheater?: (item: DockDeliverableItem, convId: string) => void;
  readonly onPreviewImage?: (item: DockDeliverableItem) => void;
}

export interface ConversationDockController {
  refresh(): ConversationDockModel;
  setOpen(open: boolean): void;
  isOpen(): boolean;
  getWidth(): number;
  getModel(): ConversationDockModel;
  dispose(): void;
}

function clampWidth(raw: number): number {
  if (!Number.isFinite(raw)) return DOCK_WIDTH_DEFAULT;
  return Math.max(DOCK_WIDTH_MIN, Math.min(DOCK_WIDTH_MAX, Math.round(raw)));
}

function readStoredWidth(win: Window): number {
  try {
    const raw = win.localStorage.getItem(DOCK_STORAGE_WIDTH_KEY);
    if (!raw) return DOCK_WIDTH_DEFAULT;
    return clampWidth(Number(raw));
  } catch {
    return DOCK_WIDTH_DEFAULT;
  }
}

function writeStoredWidth(win: Window, width: number): void {
  try {
    win.localStorage.setItem(DOCK_STORAGE_WIDTH_KEY, String(clampWidth(width)));
  } catch { /* storage unavailable */ }
}

function readStoredCollapsed(win: Window): Record<DockSectionId, boolean> {
  const defaults: Record<DockSectionId, boolean> = {
    telemetry: false,
    execution: false,
    deliverables: false,
    context: false,
  };
  try {
    const raw = win.localStorage.getItem(DOCK_STORAGE_COLLAPSED_KEY);
    if (!raw) return defaults;
    const parsed = JSON.parse(raw) as Record<string, unknown>;
    if (parsed && typeof parsed === 'object') {
      for (const key of Object.keys(defaults) as DockSectionId[]) {
        if (typeof parsed[key] === 'boolean') defaults[key] = parsed[key] as boolean;
      }
    }
  } catch { /* ignore malformed storage */ }
  return defaults;
}

function writeStoredCollapsed(win: Window, collapsed: Record<DockSectionId, boolean>): void {
  try {
    win.localStorage.setItem(DOCK_STORAGE_COLLAPSED_KEY, JSON.stringify(collapsed));
  } catch { /* storage unavailable */ }
}

const dockSurface = defineSurface<ConversationDockViewProps, ConversationDockActions>({
  id: 'conversation-dock',
  owner: 'frontend/src/surfaces/conversation-dock/index.ts',
  render: (props, actions) => renderConversationDockView(props, actions),
});

export function mountConversationDock(
  host: HTMLElement,
  ports: ConversationDockHostPorts,
): ConversationDockController {
  const doc = ports.document ?? host.ownerDocument;
  const win = ports.window ?? doc.defaultView ?? window;
  const translate = ports.translate ?? ((key, vars) => i18nT(key as never, vars as never));

  let disposed = false;
  let open = false;
  let widthPx = readStoredWidth(win);
  let dragging = false;
  let assetFilter: DockAssetFilter = 'all';
  let collapsedSections = readStoredCollapsed(win);
  let showAllTodos = false;
  let showAllTools = false;
  let showFinishedAgents = false;
  let expandedAgentKey: string | null = null;
  let expandedAgentHtml = '';
  let expandedAgentLoading = false;
  let expandEpoch = 0;
  let lastConvId = '';
  const stoppingAgentKeys = new Set<string>();
  let latestAgents: readonly AgentDockItem[] = [];
  let cachedFactsConvId = '';
  let cachedFactsTurnSig = '';
  let cachedFactsSummary: DockWorkingFactsSummary | null = null;
  let factsAbort: AbortController | null = null;
  let factsReqEpoch = 0;
  let currentModel: ConversationDockModel = projectConversationDock(ports.readProjectionInput());

  let dragCleanup: (() => void) | null = null;

  const cancelFactsLoad = (): void => {
    factsReqEpoch += 1;
    if (factsAbort) {
      factsAbort.abort();
      factsAbort = null;
    }
  };

  const turnSignature = (turns: readonly Record<string, unknown>[]): string => {
    const last = turns.at(-1);
    return `${turns.length}:${String(last?.turnId ?? '')}:${String(last?.status ?? '')}:${String(last?.updatedAt ?? '')}`;
  };

  const syncWorkingFactsSummary = (
    input: DockProjectionInput,
    force = false,
  ): void => {
    if (
      disposed
      || !open
      || !ports.loadWorkingFactsSummary
      || input.workingFactsCount !== undefined
      || !input.convId
      || input.turns.length === 0
    ) {
      return;
    }
    const sig = turnSignature(input.turns);
    if (!force && cachedFactsConvId === input.convId && cachedFactsTurnSig === sig) return;

    cancelFactsLoad();
    const convId = input.convId;
    const epoch = factsReqEpoch;
    const ctrl = new AbortController();
    factsAbort = ctrl;
    cachedFactsConvId = convId;
    cachedFactsTurnSig = sig;

    void ports.loadWorkingFactsSummary(convId, ctrl.signal).then((summary) => {
      if (disposed || epoch !== factsReqEpoch || convId !== lastConvId) return;
      factsAbort = null;
      cachedFactsSummary = summary
        ? {
          total: Math.max(0, Math.floor(Number(summary.total) || 0)),
          stale: Math.max(0, Math.floor(Number(summary.stale) || 0)),
        }
        : { total: 0, stale: 0 };
      const latestInput = ports.readProjectionInput();
      if (latestInput.convId !== convId) return;
      latestAgents = ports.readAgents ? ports.readAgents() : (latestInput.agents ?? []);
      currentModel = projectConversationDock({
        ...latestInput,
        agents: latestAgents,
        workingFactsCount: latestInput.workingFactsCount ?? cachedFactsSummary.total,
        staleWorkingFactsCount: latestInput.staleWorkingFactsCount ?? cachedFactsSummary.stale,
      });
      paint();
    }).catch(() => {
      if (factsAbort === ctrl) factsAbort = null;
    });
  };

  const applyWidth = (nextWidth: number, persist: boolean): void => {
    const clamped = clampWidth(nextWidth);
    widthPx = clamped;
    doc.documentElement.style.setProperty('--conv-dock-w', `${clamped}px`);
    ports.onWidthChange?.(clamped);
    if (persist) writeStoredWidth(win, clamped);
  };

  applyWidth(widthPx, false);

  const buildViewState = (): ConversationDockViewState => ({
    open,
    widthPx,
    dragging,
    assetFilter,
    collapsedSections,
    showAllTodos,
    showAllTools,
    showFinishedAgents,
    expandedAgentKey,
    expandedAgentHtml,
    expandedAgentLoading,
    stoppingAgentKeys,
  });

  let handle: SurfaceHandle<ConversationDockViewProps> | null = null;

  const paint = (): void => {
    if (disposed || !handle) return;
    host.dataset.dragging = dragging ? 'true' : 'false';
    handle.update({
      model: currentModel,
      state: buildViewState(),
      t: translate,
    });
  };

  const scrollToTurn = (turnId: string): void => {
    if (!turnId) return;
    const node = doc.querySelector<HTMLElement>(`.conversation-turn[data-turn-id="${CSS.escape(turnId)}"]`);
    if (!node) return;
    node.scrollIntoView?.({ behavior: 'smooth', block: 'center' });
    node.classList.add('ri-flash');
    win.setTimeout(() => node.classList.remove('ri-flash'), 1600);
  };

  const actions: ConversationDockActions = {
    close: () => {
      ports.onClose();
    },
    openInspector: () => {
      ports.onOpenInspector?.();
    },
    compactContext: () => {
      if (currentModel.convId) ports.onCompactContext?.(currentModel.convId);
    },
    openCompactionHistory: () => {
      if (currentModel.convId) ports.onOpenCompactionHistory?.(currentModel.convId);
    },
    openWorkingFacts: () => {
      if (!currentModel.convId) return;
      cachedFactsTurnSig = '';
      ports.onOpenWorkingFacts?.(currentModel.convId);
    },
    openProjectModal: () => {
      ports.onOpenProjectModal?.();
    },
    openProjectBrain: () => {
      ports.onOpenProjectBrain?.();
    },
    openToolsPopover: (anchor) => {
      ports.onOpenToolsPopover?.(anchor);
    },
    openMemoryModal: () => {
      ports.onOpenMemoryModal?.();
    },
    openResources: () => {
      ports.onOpenResources?.();
    },
    openArtifactsLibrary: () => {
      ports.onOpenArtifactsLibrary?.();
    },
    openArtifact: (artifactId) => {
      ports.onOpenArtifact?.(artifactId);
    },
    openSlideStudio: (deckPath, convId) => {
      ports.onOpenSlideStudio?.(deckPath, convId);
    },
    openVideoTheater: (item, convId) => {
      ports.onOpenVideoTheater?.(item, convId);
    },
    previewImage: (item) => {
      ports.onPreviewImage?.(item);
    },
    scrollToTurn,
    openAgentConversation: (agentKey) => {
      const agent = latestAgents.find((item) => item.key === agentKey);
      agent?.openConversation?.();
    },
    stopAgent: (agentKey) => {
      const agent = latestAgents.find((item) => item.key === agentKey);
      if (!agent?.stop || stoppingAgentKeys.has(agentKey)) return;
      stoppingAgentKeys.add(agentKey);
      paint();
      void agent.stop().catch(() => false).finally(() => {
        stoppingAgentKeys.delete(agentKey);
        if (!disposed) paint();
      });
    },
    toggleAgentDetail: (agentKey) => {
      if (expandedAgentKey === agentKey) {
        expandedAgentKey = null;
        expandedAgentHtml = '';
        expandedAgentLoading = false;
        expandEpoch += 1;
        paint();
        return;
      }
      const agent = latestAgents.find((item) => item.key === agentKey);
      if (!agent) return;
      const epoch = ++expandEpoch;
      expandedAgentKey = agentKey;
      expandedAgentHtml = '';
      expandedAgentLoading = true;
      paint();
      void agent.render().then((rendered) => {
        if (disposed || expandEpoch !== epoch) return;
        expandedAgentHtml = rendered || '';
        expandedAgentLoading = false;
        paint();
      }).catch(() => {
        if (disposed || expandEpoch !== epoch) return;
        expandedAgentHtml = '';
        expandedAgentLoading = false;
        paint();
      });
    },
    toggleSection: (section) => {
      collapsedSections = { ...collapsedSections, [section]: !collapsedSections[section] };
      writeStoredCollapsed(win, collapsedSections);
      paint();
    },
    setAssetFilter: (filter) => {
      assetFilter = filter;
      paint();
    },
    toggleAllTodos: () => {
      showAllTodos = !showAllTodos;
      paint();
    },
    toggleAllTools: () => {
      showAllTools = !showAllTools;
      paint();
    },
    toggleFinishedAgents: () => {
      showFinishedAgents = !showFinishedAgents;
      paint();
    },
    scrollToSection: (section) => {
      if (collapsedSections[section]) {
        collapsedSections = { ...collapsedSections, [section]: false };
        writeStoredCollapsed(win, collapsedSections);
        paint();
      }
      const secEl = host.querySelector<HTMLElement>(`[data-part="${section}"]`);
      secEl?.scrollIntoView?.({ behavior: 'smooth', block: 'start' });
    },
    startResize: (event) => {
      if (event.button !== 0) return;
      event.preventDefault();
      dragCleanup?.();
      const startX = event.clientX;
      const startW = widthPx;
      dragging = true;
      doc.body.classList.add('conv-dock-resizing');
      paint();
      const onMove = (moveEvent: PointerEvent) => {
        const delta = startX - moveEvent.clientX;
        applyWidth(startW + delta, false);
        paint();
      };
      const finish = () => {
        dragging = false;
        doc.body.classList.remove('conv-dock-resizing');
        writeStoredWidth(win, widthPx);
        dragCleanup?.();
        dragCleanup = null;
        paint();
      };
      win.addEventListener('pointermove', onMove);
      win.addEventListener('pointerup', finish, { once: true });
      win.addEventListener('pointercancel', finish, { once: true });
      dragCleanup = () => {
        win.removeEventListener('pointermove', onMove);
        win.removeEventListener('pointerup', finish);
        win.removeEventListener('pointercancel', finish);
      };
    },
    stepResize: (deltaPx) => {
      applyWidth(widthPx + deltaPx, true);
      paint();
    },
    resetResize: () => {
      applyWidth(DOCK_WIDTH_DEFAULT, true);
      paint();
    },
  };

  handle = dockSurface.mount(
    host,
    { model: currentModel, state: buildViewState(), t: translate },
    actions,
  );

  const refresh = (): ConversationDockModel => {
    if (disposed) return currentModel;
    const input = ports.readProjectionInput();
    latestAgents = ports.readAgents ? ports.readAgents() : (input.agents ?? []);
    if (input.convId !== lastConvId) {
      lastConvId = input.convId;
      assetFilter = 'all';
      showAllTodos = false;
      showAllTools = false;
      showFinishedAgents = false;
      expandedAgentKey = null;
      expandedAgentHtml = '';
      expandedAgentLoading = false;
      expandEpoch += 1;
      stoppingAgentKeys.clear();
      cachedFactsConvId = '';
      cachedFactsTurnSig = '';
      cachedFactsSummary = null;
      cancelFactsLoad();
    }
    const cachedForConv = cachedFactsConvId === input.convId ? cachedFactsSummary : null;
    currentModel = projectConversationDock({
      ...input,
      agents: latestAgents,
      workingFactsCount: input.workingFactsCount ?? cachedForConv?.total,
      staleWorkingFactsCount: input.staleWorkingFactsCount ?? cachedForConv?.stale,
    });
    paint();
    syncWorkingFactsSummary(input);
    return currentModel;
  };

  let pillObserver: MutationObserver | null = null;
  const devicesPillNode = doc.getElementById('sidebarDevicesPill');
  if (devicesPillNode && typeof MutationObserver !== 'undefined') {
    pillObserver = new MutationObserver(() => {
      if (!disposed && open) refresh();
    });
    pillObserver.observe(devicesPillNode, { attributes: true, attributeFilter: ['data-tone'] });
  }

  return {
    refresh,
    setOpen(next: boolean) {
      open = next;
      if (open) refresh();
      else {
        cancelFactsLoad();
        paint();
      }
    },
    isOpen: () => open,
    getWidth: () => widthPx,
    getModel: () => currentModel,
    dispose() {
      if (disposed) return;
      disposed = true;
      cancelFactsLoad();
      pillObserver?.disconnect();
      pillObserver = null;
      dragCleanup?.();
      dragCleanup = null;
      doc.body.classList.remove('conv-dock-resizing');
      handle?.dispose();
      handle = null;
    },
  };
}

/** Runtime service bridge: creates live host ports backed by the retained runtime scope. */
export interface RuntimeServiceReader {
  getService(name: string): unknown;
  invokeAction(name: string, ...args: unknown[]): void;
}

export function createRuntimeDockHostPorts(
  reader: RuntimeServiceReader,
  opts: {
    readonly document?: Document;
    readonly window?: Window;
    readonly onClose: () => void;
    readonly onWidthChange?: (widthPx: number) => void;
  },
): ConversationDockHostPorts {
  const doc = opts.document ?? document;
  const win = opts.window ?? window;

  const getActiveConv = () => {
    const fn = reader.getService('getActiveConv') as (() => Record<string, unknown> | null) | undefined;
    return typeof fn === 'function' ? fn() : null;
  };

  const readAgents = (): readonly AgentDockItem[] => {
    const fn = reader.getService('readDockAgentItems') as (() => readonly AgentDockItem[]) | undefined;
    return typeof fn === 'function' ? fn() : [];
  };

  const readProjectionInput = (): DockProjectionInput => {
    const conv = getActiveConv();
    const convId = typeof conv?.id === 'string' ? conv.id : '';
    const convTitle = typeof conv?.title === 'string' ? conv.title : '';
    const turnRead = reader.getService('ConversationTurnRead') as {
      ordered?: (c: unknown) => Record<string, unknown>[];
    } | undefined;
    const turns = conv && typeof turnRead?.ordered === 'function' ? (turnRead.ordered(conv) || []) : [];

    const isBusy = reader.getService('convIsBusy') as ((c: unknown) => boolean) | undefined;
    const isStreaming = Boolean(conv && typeof isBusy === 'function' && isBusy(conv));

    const buildSnap = reader.getService('buildTurnCtxSnapshot') as (() => Record<string, unknown> | null) | undefined;
    const liveComposerContext = typeof buildSnap === 'function' ? buildSnap() : null;

    const readLiveTodos = reader.getService('readLiveTurnCtxTodos') as (() => Record<string, unknown>[]) | undefined;
    const liveTodos = typeof readLiveTodos === 'function' ? readLiveTodos() : [];

    const readMeter = reader.getService('contextUsageSummary') as (() => DockContextMeterInput) | undefined;
    const contextMeter = typeof readMeter === 'function' ? readMeter() : null;

    const readBgCommands = reader.getService('readDockBackgroundCommands') as
      ((id: string) => readonly DockBackgroundCommandInput[]) | undefined;
    const commands = convId && typeof readBgCommands === 'function' ? readBgCommands(convId) : [];

    const cinemaCtrl = reader.getService('cinemaDirectorController') as {
      getSnapshot?: () => DockCinemaSnapshotInput | null;
    } | undefined;
    const cinemaSnapshot = cinemaCtrl?.getSnapshot?.() ?? null;

    const api = reader.getService('Api') as {
      motion?: { cinemaFileUrl?: (id: string, p: string) => string };
    } | undefined;
    const cinemaFileUrl = api?.motion?.cinemaFileUrl
      ? (id: string, p: string) => api.motion!.cinemaFileUrl!(id, p)
      : undefined;

    const artifactsApi = reader.getService('Artifacts') as {
      getConversationFiles?: () => readonly DockPublishedArtifactInput[];
    } | undefined;
    const publishedArtifacts = typeof artifactsApi?.getConversationFiles === 'function'
      ? artifactsApi.getConversationFiles()
      : [];

    const readProject = reader.getService('readProjectState') as (() => DockProjectStateInput | null) | undefined;
    const projectState = typeof readProject === 'function' ? readProject() : null;

    const readMemoryEnabled = reader.getService('readMemoryEnabled') as (() => boolean) | undefined;
    const memoryEnabled = typeof readMemoryEnabled === 'function' ? readMemoryEnabled() : false;

    const devicesPill = doc.getElementById('sidebarDevicesPill');
    const resourceSummary = devicesPill?.querySelector('[data-devices-pill-status]')?.textContent?.trim() || '';
    const resourceTone = devicesPill?.getAttribute('data-tone') || 'idle';
    const presenceStrip = doc.getElementById('presenceStrip');
    const hasProjectBrain = Boolean(
      projectState?.active
      || (presenceStrip && !presenceStrip.hidden && presenceStrip.childElementCount > 0 && Boolean(presenceStrip.textContent?.trim())),
    );

    const modelShort = reader.getService('_modelShortName') as ((id: string) => string) | undefined;
    const modelBrand = reader.getService('_modelBrand') as ((id: string) => string) | undefined;
    const detectBrand = reader.getService('_detectBrand') as ((id: string) => string) | undefined;
    const brandSvg = reader.getService('_brandSvg') as ((brand: string, size: number) => string) | undefined;
    const providerName = reader.getService('_providerDisplayName') as ((id: string) => string) | undefined;
    const calcCostCny = reader.getService('calcCostCny') as
      ((u: Record<string, unknown>, m: string, p: string) => Record<string, unknown> | null) | undefined;
    const resolveRoute = reader.getService('resolveTurnServingRoute') as
      ((p: Record<string, unknown>) => { model?: string; providerId?: string }) | undefined;
    const reasoningMap = reader.getService('presentTurnReasoningMapping') as
      ((p: Record<string, unknown>) => string) | undefined;
    const execTiming = reader.getService('presentTurnExecutionTiming') as
      ((trace: unknown, updatedAt: number, taskId?: string) => { durationMs: number | null }) | undefined;

    return {
      convId,
      convTitle,
      turns,
      isStreaming,
      liveComposerContext,
      liveTodos,
      contextMeter,
      commands,
      cinemaSnapshot,
      cinemaFileUrl,
      publishedArtifacts,
      projectState,
      memoryEnabled,
      resourceSummary,
      resourceTone,
      hasProjectBrain,
      modelLabel: (id) => (typeof modelShort === 'function' ? modelShort(id) : id),
      brandIconHtml: (id) => {
        if (typeof brandSvg !== 'function') return '';
        const brand = typeof modelBrand === 'function'
          ? modelBrand(id)
          : typeof detectBrand === 'function' ? detectBrand(id) : '';
        return brand ? brandSvg(brand, 16) : '';
      },
      providerLabel: (pid) => (typeof providerName === 'function' ? providerName(pid) : pid),
      fallbackCost: (usage, modelId, providerId) => (
        typeof calcCostCny === 'function' ? calcCostCny(usage, modelId, providerId) : null
      ),
      turnServingRoute: (proj) => (typeof resolveRoute === 'function' ? resolveRoute(proj) : {}),
      turnReasoningDepth: (proj) => (typeof reasoningMap === 'function' ? reasoningMap(proj) : ''),
      turnDurationMs: (turn) => {
        if (typeof execTiming !== 'function') return null;
        const proj = (turn.projection as Record<string, unknown> | undefined) || {};
        return execTiming(
          proj.timingTrace,
          Number(turn.updatedAt) || 0,
          typeof turn.taskId === 'string' ? turn.taskId : undefined,
        ).durationMs;
      },
    };
  };

  return {
    document: doc,
    window: win,
    readProjectionInput,
    readAgents,
    onClose: opts.onClose,
    onWidthChange: opts.onWidthChange,
    onOpenInspector: () => reader.invokeAction('toggleDebug'),
    onCompactContext: (convId) => {
      const fn = reader.getService('runManualCompaction') as ((id: string) => void) | undefined;
      fn?.(convId);
    },
    onOpenCompactionHistory: (convId) => {
      reader.invokeAction('openCompactionViewer', convId);
    },
    onOpenWorkingFacts: (convId) => {
      const api = reader.getService('Api') as {
        conversations?: {
          workingFacts?: (id: string, signal?: AbortSignal) => Promise<unknown>;
          saveWorkingFact?: (id: string, command: unknown, signal?: AbortSignal) => Promise<unknown>;
          workingFactConsumers?: (id: string, cursor?: string | null, signal?: AbortSignal) => Promise<unknown>;
        };
      } | undefined;
      if (!api?.conversations?.workingFacts) return;
      void import('../../features/working-facts/dialog').then((mod) => {
        mod.openWorkingFacts(
          convId,
          {
            load: (id, signal) => api.conversations!.workingFacts!(id, signal) as never,
            save: (id, command, signal) => api.conversations!.saveWorkingFact!(id, command, signal) as never,
            consumers: (id, cursor, signal) => api.conversations!.workingFactConsumers!(id, cursor, signal) as never,
          },
          (key, fallback) => {
            const localized = i18nT(key as never);
            return localized && localized !== key ? localized : fallback;
          },
        );
      }).catch((err: unknown) => console.warn('[conv-dock] working-facts load failed', err));
    },
    loadWorkingFactsSummary: async (convId, signal) => {
      const api = reader.getService('Api') as {
        conversations?: {
          workingFacts?: (id: string, signal?: AbortSignal) => Promise<unknown>;
        };
      } | undefined;
      if (!api?.conversations?.workingFacts) return null;
      try {
        const view = await api.conversations.workingFacts(convId, signal) as {
          facts?: ReadonlyArray<{ active?: boolean; status?: string }>;
        } | null | undefined;
        const facts = Array.isArray(view?.facts) ? view.facts : [];
        let total = 0;
        let stale = 0;
        for (const fact of facts) {
          if (!fact || fact.active === false || fact.status === 'withdrawn') continue;
          total += 1;
          if (fact.status === 'stale' || fact.status === 'needs_review' || fact.status === 'unavailable') {
            stale += 1;
          }
        }
        return { total, stale };
      } catch {
        return null;
      }
    },
    onOpenProjectModal: () => reader.invokeAction('openProjectModal'),
    onOpenProjectBrain: () => reader.invokeAction('openProjectBrain'),
    onOpenToolsPopover: (anchor) => reader.invokeAction('toggleConvToolsPopover', anchor),
    onOpenMemoryModal: () => reader.invokeAction('openMemoryModal'),
    onOpenResources: () => reader.invokeAction('openResources'),
    onOpenArtifactsLibrary: () => {
      const art = reader.getService('Artifacts') as { showLibrary?: () => void } | undefined;
      art?.showLibrary?.();
    },
    onOpenArtifact: (artifactId) => {
      const art = reader.getService('Artifacts') as { open?: (id: string) => void } | undefined;
      art?.open?.(artifactId);
    },
    onOpenSlideStudio: (deckPath, convId) => {
      const cinema = reader.getService('cinemaDirectorController') as {
        openSlideStudio?: (path: string, cid: string) => void;
      } | undefined;
      cinema?.openSlideStudio?.(deckPath, convId);
    },
    onOpenVideoTheater: (item, convId) => {
      const cinema = reader.getService('cinemaDirectorController') as {
        openVideoTheater?: (src: string, caption: string, opts: Record<string, string>) => void;
      } | undefined;
      if (item.fileUrl) {
        cinema?.openVideoTheater?.(item.fileUrl, item.title, {
          vttUrl: item.vttUrl || '',
          videoPath: item.path,
          convId,
        });
      }
    },
    onPreviewImage: (item) => {
      const cinema = reader.getService('cinemaDirectorController') as {
        previewImage?: (src: string, caption: string) => void;
      } | undefined;
      if (item.fileUrl) cinema?.previewImage?.(item.fileUrl, item.title);
    },
  };
}
