import '../styles/application/27-world-office.css';
/** Lazy office-world composition: only this adapter knows the application shell. The world reads live
 * data itself (read-only) and reaches the shell through explicit ports: the application's push owner for
 * wake hints, the right dock (`brief` / `chat` / `payroll` / `desk` + wide toggle), unsuspending the
 * shared ConversationTurnStore transport ONLY while docked `chat` is open, launching in-office chats,
 * questions, Settings, Command Palette, My Day, Project Brain, Debug Inspector and New Project dialogs
 * without forcing the user back to the classic Session UI. */
import { invokeFeatureEntry, type FeatureCallable } from '../runtime-bridge';
import { featureRegistry, readLiveRuntimeBinding } from '../feature-registry';
import { setRuntimeService } from '../runtime/app-runtime.js';
import { getSharedAttentionStore } from '../core/attention-store';
import type { AttentionFocusTarget } from '../surfaces/attention-center';
import { goToWorkspace, hasMountedWorkspace, mountWorkspacePage, showWorkspace } from '../application-shell/page-host';
import { rememberLanding } from '../application-shell/landing';
import { mountWorld, type WorldShell } from './world/app';
import { createWorldArt, type WorldArt } from './world/art';
import { createWorldLive, type PushFrame, type PushPort, type WorldLive } from './world/live';
import { withOfficeMountLease } from './world/office';
import { createSceneLayerStore, type SceneLayerStore } from './world/scene-layers';
import { watchTheme, worldTheme, type WorldTheme } from './world/skin';
import type { ChoicePorts } from '../rich-response/choices';
import { cancelPendingReveal, openConversationTurn } from './lead-deliverables/open';
import { apiTransport } from '../api/transport';
import { createEndpointPorts } from '../api/endpoint-registry/ports';
import { createArtifactsEndpoints } from '../api/endpoint-registry/artifacts';

const artifactUrls = createArtifactsEndpoints(createEndpointPorts(apiTransport, () => document.documentElement.lang || 'zh'));

async function loadProjectEndpoints() {
  const { createProjectEndpoints } = await import('../api/endpoint-registry/project');
  return createProjectEndpoints(createEndpointPorts(apiTransport, () => document.documentElement.lang || 'zh'));
}

type PushHandler = (frame: PushFrame) => void;

interface PushBindings {
  subscribe: (channel: string, taskId: string, handler: PushHandler) => void;
  unsubscribe: (channel: string, taskId: string, handler: PushHandler) => void;
  connected: (() => boolean) | undefined;
  reconnect: ((listener: () => void) => () => void) | undefined;
}

interface ResolvedPush {
  port: PushPort | null;
  bindings: PushBindings | null;
}

function resolvePushPort(): ResolvedPush {
  const subscribe = readLiveRuntimeBinding('pushSubscribe') as PushBindings['subscribe'] | undefined;
  const unsubscribe = readLiveRuntimeBinding('pushUnsubscribe') as PushBindings['unsubscribe'] | undefined;
  const connected = readLiveRuntimeBinding('pushIsConnected') as PushBindings['connected'];
  const reconnect = readLiveRuntimeBinding('pushOnReconnect') as PushBindings['reconnect'];
  if (typeof subscribe !== 'function' || typeof unsubscribe !== 'function') {
    return { port: null, bindings: null };
  }
  return {
    bindings: { subscribe, unsubscribe, connected, reconnect },
    port: {
      subscribe(channel, handler) {
        subscribe(channel, '*', handler);
        return () => unsubscribe(channel, '*', handler);
      },
      connected: () => typeof connected === 'function' && connected(),
      onReconnect: listener => (typeof reconnect === 'function' ? reconnect(listener) : () => {}),
    },
  };
}

function samePushBindings(a: PushBindings | null, b: PushBindings | null): boolean {
  if (a === b) return true;
  if (!a || !b) return false;
  return a.subscribe === b.subscribe
    && a.unsubscribe === b.unsubscribe
    && a.connected === b.connected
    && a.reconnect === b.reconnect;
}

function invokeAppAction(name: string, args: unknown[] = []): void {
  const modules = window.TofuModules as {
    resolveAction?(key: string): ((...a: unknown[]) => unknown) | undefined;
    invokeFeature?(key: string, a: readonly unknown[], fn: (...x: unknown[]) => unknown): unknown;
  } | undefined;
  const action = modules?.resolveAction?.(name);
  if (typeof action === 'function') {
    if (typeof modules?.invokeFeature === 'function') {
      void modules.invokeFeature(name, args, action);
    } else {
      action(...args);
    }
    return;
  }
  const bound = readLiveRuntimeBinding(name) as ((...a: unknown[]) => unknown) | undefined;
  if (typeof bound === 'function') { bound(...args); return; }
  const fallback = (featureRegistry as unknown as Record<string, unknown>)[name];
  if (typeof fallback === 'function') (fallback as (...a: unknown[]) => unknown)(...args);
}

type OpenAtQuestion = (conversationId: string, question: { turnId: string; ordinal?: number; guidanceId: string } | null) => Promise<boolean>;
type AnswerPorts = (conversationId: string, turnId: string,
  options?: { deferDisplayTranslation?: boolean }) => ChoicePorts;

/** Warm-asset cache retained across `#/world -> #/chat -> #/world` round trips.
 *  `WorldArt` depends solely on `WorldTheme` (2x shipped WebP + ART_SCALE SVGs);
 *  `SceneLayerStore` caches offscreen canvases keyed internally by layout/shapeKey,
 *  theme, hour, teamColorsKey, and mip `layerLevel`, and is also cleared when DPR
 *  changes. Neither stores text/fonts. Direct `createWorldArt`/`createSceneLayerStore`
 *  callers retain immediate disposal contracts. */
interface WarmWorldAssets {
  theme: WorldTheme;
  dpr: number;
  art: WorldArt;
  layers: SceneLayerStore;
  setArtOnLoad(listener: (() => void) | null): void;
}

interface WarmWorldLive {
  bindings: PushBindings | null;
  live: WorldLive;
  started: boolean;
  parked: boolean;
  stopped: boolean;
  notify: () => void;
  setOnChange(listener: (() => void) | null): void;
}

type EditionTier = NonNullable<Awaited<ReturnType<NonNullable<WorldShell['readEditionTier']>>>>;

let activeWorldPage: ReturnType<typeof mountWorld> | null = null;
let warmAssets: WarmWorldAssets | null = null;
let warmAssetsMounted = false;
let warmLive: WarmWorldLive | null = null;
let cachedEditionTier: EditionTier | null = null;
let editionTierInFlight: Promise<EditionTier | null> | null = null;
let editionTierEpoch = 0;
let stopEditionReconnect: (() => void) | null = null;
let stopWarmThemeWatch: (() => void) | null = null;
let warmPageHideBound = false;

function hasWarmWorldState(): boolean {
  return warmAssets !== null || warmLive !== null || cachedEditionTier !== null || editionTierInFlight !== null;
}

function currentDpr(): number {
  return window.devicePixelRatio || 1;
}

function detachWarmThemeWatch(): void {
  stopWarmThemeWatch?.();
  stopWarmThemeWatch = null;
}

function detachEditionReconnect(): void {
  stopEditionReconnect?.();
  stopEditionReconnect = null;
}

function clearCachedEditionTier(): void {
  editionTierEpoch += 1;
  cachedEditionTier = null;
  editionTierInFlight = null;
  detachEditionReconnect();
}

function ensureEditionReconnectWatch(push: PushPort | null): void {
  if (stopEditionReconnect) return;
  const onReconnect = () => {
    clearCachedEditionTier();
    syncWarmPageHide(hasWarmWorldState());
  };
  if (push) {
    stopEditionReconnect = push.onReconnect(onReconnect);
    return;
  }
  const reconnect = readLiveRuntimeBinding('pushOnReconnect') as ((listener: () => void) => () => void) | undefined;
  if (typeof reconnect === 'function') {
    const release = reconnect(onReconnect);
    if (typeof release === 'function') stopEditionReconnect = release;
  }
}

async function readCachedEditionTier(push: PushPort | null): Promise<EditionTier | null> {
  if (cachedEditionTier !== null) {
    ensureEditionReconnectWatch(push);
    return cachedEditionTier;
  }
  if (editionTierInFlight) {
    ensureEditionReconnectWatch(push);
    return editionTierInFlight;
  }
  const epoch = editionTierEpoch;
  ensureEditionReconnectWatch(push);
  syncWarmPageHide(true);
  const request = (async (): Promise<EditionTier | null> => {
    const { createLicensingEndpoints } = await import('../api/endpoint-registry/licensing');
    const endpoints = createLicensingEndpoints(
      createEndpointPorts(apiTransport, () => document.documentElement.lang || 'zh'),
    );
    const status = await endpoints.status();
    const tier = status?.tier ?? null;
    if (epoch === editionTierEpoch && tier !== null) {
      cachedEditionTier = tier;
      ensureEditionReconnectWatch(push);
      syncWarmPageHide(true);
    } else if (epoch === editionTierEpoch) {
      detachEditionReconnect();
    }
    return tier;
  })();
  editionTierInFlight = request;
  try {
    return await request;
  } catch (error) {
    if (epoch === editionTierEpoch && cachedEditionTier === null) {
      detachEditionReconnect();
    }
    throw error;
  } finally {
    if (editionTierInFlight === request) {
      editionTierInFlight = null;
      syncWarmPageHide(hasWarmWorldState());
    }
  }
}

function handleWarmPageHide(event: PageTransitionEvent): void {
  if (!event.persisted) evictWarmWorldAssets();
}

function syncWarmPageHide(active: boolean): void {
  if (active && !warmPageHideBound) {
    window.addEventListener('pagehide', handleWarmPageHide);
    warmPageHideBound = true;
  } else if (!active && warmPageHideBound) {
    window.removeEventListener('pagehide', handleWarmPageHide);
    warmPageHideBound = false;
  }
}

function evictWarmArtAndLayers(): void {
  detachWarmThemeWatch();
  const entry = warmAssets;
  warmAssets = null;
  warmAssetsMounted = false;
  if (entry) {
    entry.setArtOnLoad(null);
    entry.art.dispose();
    entry.layers.clear();
  }
  syncWarmPageHide(hasWarmWorldState());
}

function stopWarmWorldLive(entry: WarmWorldLive): void {
  if (entry.stopped) return;
  entry.stopped = true;
  entry.parked = false;
  entry.setOnChange(null);
  entry.live.stop();
}

function evictWarmWorldLive(): void {
  const entry = warmLive;
  warmLive = null;
  if (entry) stopWarmWorldLive(entry);
  syncWarmPageHide(hasWarmWorldState());
}

function acquireWarmWorldLive(resolved: ResolvedPush, onChange: () => void): WarmWorldLive {
  if (warmLive) {
    if (!samePushBindings(warmLive.bindings, resolved.bindings)) {
      evictWarmWorldLive();
    } else {
      warmLive.setOnChange(onChange);
      syncWarmPageHide(true);
      return warmLive;
    }
  }
  let listener: (() => void) | null = onChange;
  const notify = () => { listener?.(); };
  const entry: WarmWorldLive = {
    bindings: resolved.bindings,
    live: createWorldLive(notify, resolved.port),
    started: false,
    parked: false,
    stopped: false,
    notify,
    setOnChange(next) { listener = next; },
  };
  warmLive = entry;
  syncWarmPageHide(true);
  return entry;
}

function parkWarmWorldLive(entry: WarmWorldLive): void {
  entry.setOnChange(null);
  if (warmLive !== entry) {
    stopWarmWorldLive(entry);
    return;
  }
  if (typeof entry.live.park === 'function' && typeof entry.live.resume === 'function') {
    entry.parked = true;
    entry.live.park();
    syncWarmPageHide(true);
    return;
  }
  evictWarmWorldLive();
}

/** Facade handed to `mountWorld` so `page.dispose()`'s unconditional `live.stop()` parks the retained
 *  `WorldLive` across workspace round trips instead of tearing down its state and push listeners. */
function createWarmWorldLiveLease(resolved: ResolvedPush, onChange: () => void): WorldLive {
  const entry = acquireWarmWorldLive(resolved, onChange);
  let released = false;
  const active = () => !released && !entry.stopped && warmLive === entry;
  return {
    get state() { return entry.live.state; },
    get deliverables() { return entry.live.deliverables; },
    start() {
      if (!active()) return Promise.resolve();
      if (!entry.started) {
        entry.started = true;
        entry.parked = false;
        return entry.live.start();
      }
      if (entry.parked) {
        entry.parked = false;
        entry.setOnChange(onChange);
        entry.live.resume?.(entry.notify);
      }
      return Promise.resolve();
    },
    refreshAll() { if (active()) entry.live.refreshAll(); },
    retryDiscovery() { if (active()) entry.live.retryDiscovery(); },
    cancelFacts() { if (active()) entry.live.cancelFacts(); },
    retryFacts() { if (active()) entry.live.retryFacts(); },
    ensureTeamDetails(teamKey) { if (active()) entry.live.ensureTeamDetails?.(teamKey); },
    refreshTeamProgress(teamKey) { if (active()) entry.live.refreshTeamProgress?.(teamKey); },
    readPayroll(date) { if (active()) entry.live.readPayroll?.(date); },
    readActivity() { if (active()) entry.live.readActivity?.(); },
    readConversations() { if (active()) entry.live.readConversations?.(); },
    stop() {
      if (released) return;
      released = true;
      parkWarmWorldLive(entry);
    },
  };
}

/** Evicts and truly disposes any retained world art bitmaps, baked scene-layer canvases,
 *  parked `WorldLive` subscriptions, and cached edition tier. */
export function evictWarmWorldAssets(): void {
  try {
    evictWarmArtAndLayers();
  } finally {
    try {
      evictWarmWorldLive();
    } finally {
      clearCachedEditionTier();
      syncWarmPageHide(false);
    }
  }
}

function acquireWarmWorldAssets(theme: WorldTheme, dpr: number): WarmWorldAssets {
  detachWarmThemeWatch();
  if (warmAssets) {
    if (warmAssets.theme !== theme) {
      evictWarmArtAndLayers();
    } else {
      if (warmAssets.dpr !== dpr) {
        warmAssets.layers.clear();
        warmAssets.dpr = dpr;
      }
      warmAssetsMounted = true;
      syncWarmPageHide(true);
      return warmAssets;
    }
  }
  let onLoad: (() => void) | null = null;
  const entry: WarmWorldAssets = {
    theme,
    dpr,
    art: createWorldArt(() => { onLoad?.(); }),
    layers: createSceneLayerStore(),
    setArtOnLoad(listener) { onLoad = listener; },
  };
  warmAssets = entry;
  warmAssetsMounted = true;
  syncWarmPageHide(true);
  return entry;
}

function parkWarmWorldAssets(entry: WarmWorldAssets): void {
  if (warmAssets !== entry) return;
  entry.setArtOnLoad(null);
  warmAssetsMounted = false;
  const theme = worldTheme();
  const dpr = currentDpr();
  if (entry.theme !== theme) {
    if (entry.art.theme() !== theme) {
      evictWarmArtAndLayers();
      return;
    }
    entry.theme = theme;
  } else if (entry.dpr !== dpr) {
    entry.dpr = dpr;
    entry.layers.clear();
  }
  detachWarmThemeWatch();
  stopWarmThemeWatch = watchTheme(() => {
    if (!warmAssetsMounted) evictWarmArtAndLayers();
  });
  syncWarmPageHide(true);
}

export function openWorld(): void {
  // Arriving in the office (the classic top bar's link, an address or the landing) makes it the landing view.
  rememberLanding('world');
  if (hasMountedWorkspace('world')) { showWorkspace('world'); return; }
  // Read --font-ui before workspace/mode DOM mutations so createOffice does not force
  // a synchronous style recalculation immediately after showWorkspace('world').
  const fontFamily = getComputedStyle(document.documentElement).getPropertyValue('--font-ui').trim() || 'sans-serif';
  const theme = worldTheme();
  const dpr = currentDpr();
  if (activeWorldPage) {
    activeWorldPage.dispose();
    activeWorldPage = null;
  }
  const legacy = featureRegistry as unknown as Record<string, any>;
  if (legacy.paperMode) legacy.exitPaperMode?.();
  if (legacy.imageGenMode) legacy.exitImageGenMode?.();
  showWorkspace('world');
  const root = document.getElementById('worldPageContainer');
  if (!root) throw new Error('World page container is missing');
  let leaving = false;
  let handoff: (() => void) | null = null;
  const leaveFor = (open: () => void) => {
    handoff = open;
    goToWorkspace('chat');
  };
  const resolvedPush = resolvePushPort();
  let page: ReturnType<typeof mountWorld> | null = null;
  const shell: WorldShell = {
    openConversation(conversationId, turn) {
      leaveFor(() => openConversationTurn(conversationId, turn));
    },
    openQuestion(conversationId, question) {
      leaveFor(() => {
        cancelPendingReveal();
        const openAt = readLiveRuntimeBinding('openConversationAtQuestion') as OpenAtQuestion | undefined;
        if (typeof openAt === 'function') void openAt(conversationId, question);
        else legacy.loadConversation?.(conversationId);
      });
    },
    setChatSuspended(suspended) {
      if (leaving) return;
      const turns = readLiveRuntimeBinding('ConversationTurnStore') as { setTransportSuspended?(s: boolean): void } | undefined;
      turns?.setTransportSuspended?.(suspended);
    },
    openDockedConversation(conversationId, turn) {
      cancelPendingReveal();
      openConversationTurn(conversationId, turn);
    },
    openDockedQuestion(conversationId, question) {
      cancelPendingReveal();
      const openAt = readLiveRuntimeBinding('openConversationAtQuestion') as OpenAtQuestion | undefined;
      if (typeof openAt === 'function') void openAt(conversationId, question);
      else legacy.loadConversation?.(conversationId);
    },
    startNewChat() {
      cancelPendingReveal();
      invokeAppAction('newChat');
    },
    answerPorts(conversationId, turnId) {
      const ports = readLiveRuntimeBinding('guidanceAnswerPorts') as AnswerPorts | undefined;
      // The office panel shows the question as written first; its reading-language copy follows.
      return typeof ports === 'function' ? ports(conversationId, turnId, { deferDisplayTranslation: true }) : undefined;
    },
    downloadUrl: artifactId => artifactUrls.downloadUrl(artifactId),
    async confirmDefault(coordinatorId, guidanceId) {
      const project = await loadProjectEndpoints();
      await project.confirmOwnerQuestionDefault({ coordinatorId, guidanceId });
    },
    async reviveBoard(request) {
      const project = await loadProjectEndpoints();
      return project.reviveCoordinatorProgress(request);
    },
    async archiveLimits(projectPath) {
      const project = await loadProjectEndpoints();
      const first = await project.pruneCoordinatorProgress({
        path: projectPath,
        prune_completed: false,
        prune_cancelled: false,
        prune_limits: true,
        prune_orphaned_dispatches: false,
      });
      // Open limit rows are rewritten in place to cancelled+reason (never dropped), so a
      // follow-up prune_cancelled call archives every cancelled row. Its receipt pruned_count
      // is the real archived total (pre-existing cancelled rows included), never a count of
      // rows converted by this click.
      const archived = await project.pruneCoordinatorProgress({
        path: projectPath,
        prune_cancelled: true,
      });
      return { ...first, ...archived };
    },
    // The dock is the body's data-conversation-dock (01-workspace-dock.css places the column from it).
    dock: mode => {
      if (!leaving) {
        document.body.dataset.conversationDock = mode;
        if (mode === 'chat') {
          (readLiveRuntimeBinding('flushDeferredPresence') as (() => void) | undefined)?.();
          const ensureMarkdownVendors = readLiveRuntimeBinding('ensureMarkdownVendors') as (() => unknown) | undefined;
          if (typeof ensureMarkdownVendors === 'function') {
            try {
              void Promise.resolve(ensureMarkdownVendors()).catch(() => {});
            } catch { /* ignore synchronous preload failure */ }
          }
        }
      }
    },
    setDockWide: wide => {
      if (leaving) return;
      if (wide) document.body.dataset.dockWide = 'true';
      else delete document.body.dataset.dockWide;
    },
    classic: () => { rememberLanding('chat'); goToWorkspace('chat'); },
    async activateOffice() {
      const project = await loadProjectEndpoints();
      const router = await project.ensureGlobalRouter();
      if (router?.conversationId && page) {
        page.openDockedChat(router.conversationId, null);
      } else {
        goToWorkspace('chat');
      }
    },
    openPaper: () => { goToWorkspace('paper'); },
    openResources: () => { goToWorkspace('resources'); },
    openSettings: () => { invokeAppAction('openSettings'); },
    openCommandPalette: () => { invokeAppAction('openCommandPalette'); },
    openMyDay: () => { invokeAppAction('openDailyReport'); },
    openProjectBrain: projectPath => {
      invokeAppAction('openProjectBrain', projectPath ? [{ path: projectPath }] : []);
    },
    toggleDebug: () => { invokeAppAction('toggleDebug'); },
    createProject: () => { invokeAppAction('_promptCreateFolder'); },
    openSubscriptions: () => { invokeAppAction('jumpToSetting', ['oauth']); },
    openEdition: () => { invokeAppAction('jumpToSetting', ['edition']); },
    readEditionTier: () => readCachedEditionTier(resolvedPush.port),
    attentionStore: getSharedAttentionStore(),
    push: resolvedPush.port,
  };
  const assets = acquireWarmWorldAssets(theme, dpr);
  try {
    page = withOfficeMountLease(
      {
        fontFamily,
        art: assets.art,
        layers: assets.layers,
        setArtOnLoad: assets.setArtOnLoad,
        onDestroy: () => parkWarmWorldAssets(assets),
      },
      () => mountWorld(root, shell, { live: onChange => createWarmWorldLiveLease(resolvedPush, onChange) }),
    );
  } catch (error) {
    evictWarmWorldAssets();
    throw error;
  }
  activeWorldPage = page;
  setRuntimeService('openWorldAttentionInbox', (target?: AttentionFocusTarget) => {
    page?.openAttentionInbox(target);
  });
  setRuntimeService('toggleWorldAttentionInbox', () => {
    page?.toggleAttentionInbox();
  });
  // The dock belongs to the office: leaving it leaves no dock behind in the next workspace.
  mountWorkspacePage(() => {
    leaving = true;
    cancelPendingReveal();
    setRuntimeService('openWorldAttentionInbox', undefined);
    setRuntimeService('toggleWorldAttentionInbox', undefined);
    if (activeWorldPage === page) activeWorldPage = null;
    page?.dispose();
    delete document.body.dataset.conversationDock;
    delete document.body.dataset.dockWide;
    const open = handoff;
    handoff = null;
    open?.();
    queueMicrotask(() => {
      (readLiveRuntimeBinding('flushDeferredPresence') as (() => void) | undefined)?.();
    });
  }, page.route);
}
(featureRegistry as unknown as Record<string, unknown>).openWorld = openWorld;
export async function invoke(name: string, args: readonly unknown[], stub: FeatureCallable): Promise<unknown> {
  return invokeFeatureEntry('world', name, args, stub);
}
