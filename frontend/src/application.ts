/**
 * Responsibility: assemble runtime services, feature routing, and application
 * readiness after the lightweight main entry starts parallel resource loading.
 * Entry point: startApplication. Dependencies: retained runtime and typed UI owners.
 */
import {
  getRuntimeService,
  runtimeReady,
  resolveRuntimeAction,
  setRuntimeService,
} from './runtime/app-runtime.js';
import {
  _i18nLang, _onLanguageChange, ensureI18nDomains, t, UI_LANGUAGES,
  type I18nDomain, type I18nKey, type UiLanguage,
} from './i18n';
import { createLanguageMirror } from './i18n/language-mirror';
import type { createUsersEndpoints } from './api/endpoint-registry/users';
import { installPageVisibilityAnimationGuard, setUiTranslator, toast, type ToastHandle } from './ui';
import { installActionRegistry, registerAction, resolveRegisteredAction } from './action-registry';
import { type FeatureCallable } from './runtime-bridge';
import { connectFeatureRuntime, featureRegistry, getFeatureBinding } from './feature-registry';
import {
  ApiError,
  installLegacyApiBindings,
  observeAuthExpired,
  request,
} from './api/transport';
import { inspectSurfaceTree } from './surfaces/provenance';
import { goToWorkspace, installWorkspaceNavigation, showWorkspace, workspaceFromPath, workspacePath } from './application-shell/page-host';
import { createFeatureLoadRecovery, installFeatureLoadRecovery } from './core/feature-load-recovery';
import { showAuthExpiredBannerFallback } from './connectivity-banner-fallback';
import { createFeatureModuleCache } from './core/feature-module-cache';
import { getSharedPageWakeCoordinator } from './core/page-wake-coordinator';
import { getSharedAttentionStore } from './core/attention-store';
import type { AttentionFocusTarget } from './surfaces/attention-center';
import type { TurnRuntime } from './core/turn-runtime';
import { startBootSplash } from './boot-splash';
import { createCoalescedBootRequest, type BootstrapReadyPayload } from './features/world/boot-coalesce';
import {
  nextWorkspacePermissionTier,
  permissionTierToAutoApply,
  readBusyDeliveryMode,
  readWorkspacePermissionTier,
  resolveBusyDeliveryForSend,
  writeBusyDeliveryMode,
  writeWorkspacePermissionTier,
} from './core/composer-delivery-mode';

type DomainModule = {
  prepare?(name: string): Promise<void>;
  invoke(name: string, args: readonly unknown[], stub: FeatureCallable): Promise<unknown>;
};

const settingsEntries = new Set([
  'openSettings', 'closeSettings', 'saveSettings', 'switchSettingsTab',
  'jumpToSetting',
  '_oauthLogin',
  'populateToolsInventory', 'searchToolsInventory',
]);
const memoryEntries = new Set([
  'toggleMemory', 'openMemoryModal', 'closeMemoryModal', 'toggleMemoryAddForm',
  'toggleMemoryFromModal', 'refreshPreferences', 'savePreferences',
  '_populatePreferencesTab', 'installSkillFromFileInput', '_openSkillsStoreFromMemory',
]);
const skillsEntries = new Set([
  '_populateSkillsTab', '_skillsSetScope', '_skillsFilter', '_skillsInstallFromInput',
]);
const paperEntries = new Set(['togglePaperMode']);
const paperPreviewEntries = new Set(['_paperPreviewReceipts', '_paperPreviewDiscover', '_paperPreviewOpen']);
const imageEntries = new Set([
  'enterImageGenMode', 'exitImageGenMode', 'generateImageDirect',
  '_igCancelGeneration', '_igRetryGenerationTurn',
]);
const projectBrainEntries = new Set([
  'openProjectBrain', 'toggleProjectBrain',
]);
const mydayEntries = new Set(['openDailyReport', 'closeDailyReport']);
const utilityPanelEntries = new Set([
  'openUpdateDialog', 'closeUpdateModal', '_renderSettingsUpdatePill',
  'restartServer', 'shutdownServer',
  'toggleTimerPanel',
]);
const projectEntries = new Set([
  'openProjectModal', 'closeProjectModal',
]);
const browserExtensionEntries = new Set([
  'openBrowserExtensionModal', 'closeBrowserExtensionModal',
]);
const diagnosticsPresenterEntries = new Set([
  'toggleDebug', 'closeDebug', 'copyDebugContent',
  'openRequestInspectorForTask', 'openToolDebugPanel',
]);
const compactionViewerEntries = new Set(['openCompactionViewer']);
const slidesEntries = new Set(['openSlidesEditor']);
const conversationToolsEntries = new Set(['toggleConvToolsPopover']);
const costPopoverEntries = new Set(['_toggleCostPopover']);
const miscEntries = new Set([
  'resolveWriteApproval', 'rejectAndDisableTool', 'submitStdinInput', 'submitStdinEof',
  'submitHumanGuidanceChoice',
  'submitHumanGuidanceFreeText', 'selectBatchChoice', 'submitBatchAnswers',
  'undoConvModifications',
  'redoConvModifications', 'openApplyModal', 'closeApplyModal', 'confirmApplyCode',
]);

const routedFeatureEntries = new Set([
  ...settingsEntries, ...memoryEntries, ...skillsEntries, ...imageEntries,
  ...projectBrainEntries, ...mydayEntries, ...utilityPanelEntries,
  ...projectEntries, ...browserExtensionEntries,
  ...diagnosticsPresenterEntries, ...compactionViewerEntries,
  ...costPopoverEntries, ...miscEntries, ...paperEntries,
  ...paperPreviewEntries, ...slidesEntries, ...conversationToolsEntries,
  'openOrchestration', '_wireConvSyncPush',
]);

const withI18n = <T>(
  load: () => Promise<T>,
  ...domains: readonly I18nDomain[]
): (() => Promise<T>) => () => Promise.all([load(), ensureI18nDomains(...domains)]).then(([mod]) => mod);

const domainLoaders = Object.freeze({
  world: withI18n(() => import('./features/world'), 'world', 'devices'),
  settings: withI18n(() => import('./features/settings'), 'settings', 'knowledge', 'update', 'devices'),
  memory: withI18n(() => import('./features/memory'), 'settings'),
  skills: withI18n(() => import('./features/skills'), 'settings'),
  paper: withI18n(() => import('./features/paper'), 'paper'),
  paperPreview: withI18n(() => import('./features/paper-preview'), 'paper'),
  image: withI18n(() => import('./features/image'), 'media'),
  projectBrain: withI18n(() => import('./features/project-brain'), 'project-brain'),
  myday: withI18n(() => import('./features/myday'), 'extras'),
  utilityPanels: withI18n(() => import('./features/utility-panels'), 'update'),
  project: withI18n(() => import('./features/project'), 'world'),
  browserExtension: withI18n(() => import('./features/browser-extension'), 'settings'),
  diagnosticsPresenters: withI18n(() => import('./features/diagnostics-presenters'), 'extras'),
  compactionViewer: withI18n(() => import('./features/compaction-viewer'), 'compaction-viewer'),
  costPopover: () => import('./features/cost-popover'),
  misc: () => import('./features/misc'),
  slides: withI18n(() => import('./features/slides'), 'media'),
  conversationTools: () => import('./features/conversation-tools'),
  orchestration: withI18n(() => import('./features/orchestration'), 'orch'),
  devices: withI18n(() => import('./features/devices'), 'devices'),
  knowledge: withI18n(() => import('./features/knowledge-workspace'), 'knowledge'),
  infrastructure: () => import('./features/infrastructure'),
});

function domainLoader(name: string): () => Promise<DomainModule> {
  if (name === 'openWorld') return domainLoaders.world;
  if (name === '_mountDevicesPage') return domainLoaders.devices;
  if (name === '_mountKnowledgePage') return domainLoaders.knowledge;
  if (settingsEntries.has(name)) return domainLoaders.settings;
  if (memoryEntries.has(name)) return domainLoaders.memory;
  if (skillsEntries.has(name)) return domainLoaders.skills;
  if (paperEntries.has(name)) return domainLoaders.paper;
  if (paperPreviewEntries.has(name)) return domainLoaders.paperPreview;
  if (imageEntries.has(name)) return domainLoaders.image;
  if (projectBrainEntries.has(name)) return domainLoaders.projectBrain;
  if (mydayEntries.has(name)) return domainLoaders.myday;
  if (utilityPanelEntries.has(name)) return domainLoaders.utilityPanels;
  if (projectEntries.has(name)) return domainLoaders.project;
  if (browserExtensionEntries.has(name)) return domainLoaders.browserExtension;
  if (diagnosticsPresenterEntries.has(name)) {
    return domainLoaders.diagnosticsPresenters;
  }
  if (compactionViewerEntries.has(name)) {
    return domainLoaders.compactionViewer;
  }
  if (costPopoverEntries.has(name)) return domainLoaders.costPopover;
  if (miscEntries.has(name)) return domainLoaders.misc;
  if (slidesEntries.has(name)) return domainLoaders.slides;
  if (conversationToolsEntries.has(name)) return domainLoaders.conversationTools;
  if (name === 'openOrchestration') {
    return domainLoaders.orchestration;
  }
  if (name === '_wireConvSyncPush') return domainLoaders.infrastructure;
  throw new Error(`No frontend owner is registered for ${name}`);
}

// Observe boot without covering the shell. The shared send admission stays
// closed until ready; reading and drafting remain available throughout.
// Coalesce the first cold-boot `/api/v4/boot` probe with the already in-flight
// `/api/v4/bootstrap` read so a healthy server does not pay for both.
startBootSplash({
  request: createCoalescedBootRequest({
    request,
    getBootstrapPromise: () => (
      getRuntimeService('_workspaceBootstrapPromise') as Promise<BootstrapReadyPayload | null> | undefined
    ),
  }),
  errorStatus: error => (error instanceof ApiError ? error.status : undefined),
  translate: t,
});

// A failed asset can stay cached in the document's module map. Offer reload
// without interrupting the shell or leaving the feature's caller pending.
let featureRecoveryNotice: ToastHandle | undefined;
const featureLoadRecovery = createFeatureLoadRecovery({
  now: () => Date.now(),
  readValue: (key: string) => {
    try { return window.sessionStorage.getItem(key); } catch { return null; }
  },
  writeValue: (key: string, value: string) => {
    try { window.sessionStorage.setItem(key, value); } catch { /* private mode / blocked storage */ }
  },
  removeValue: (key: string) => {
    try { window.sessionStorage.removeItem(key); } catch { /* private mode / blocked storage */ }
  },
  offerReload: (onClick) => {
    if (featureRecoveryNotice?.el.isConnected) return;
    featureRecoveryNotice = toast(t('feature.loadFailed'), {
      variant: 'warning', duration: 0,
      action: { label: t('boot.reload'), onClick },
    });
  },
  reload: () => { window.location.reload(); },
  onError: (error: unknown) => {
    console.warn('[modules] feature load recovery error', error);
  },
});

const loadFeatureModule = createFeatureModuleCache();
// Child route graphs share the shell's reload and replay authority.
installFeatureLoadRecovery(featureLoadRecovery);

const loadDomain = async (name: string): Promise<DomainModule> => {
  try {
    return await loadFeatureModule(domainLoader(name));
  } catch (error: unknown) {
    featureLoadRecovery.offerRecovery(name, error);
    throw error;
  }
};

export interface TofuModuleBridge {
  version: 3;
  collectDiagnostics(): Promise<string>;
  preloadBackground(): Promise<void>;
  canInvokeFeature(name: string): boolean;
  prepareFeature(name: string): Promise<void>;
  invokeFeature(name: string, args: readonly unknown[], stub: FeatureCallable): Promise<unknown>;
  resolveAction(name: string): FeatureCallable | undefined;
}

declare global {
  interface Window {
    TofuModules?: TofuModuleBridge;
  }
}

const resolveBinding = (name: string): unknown => (
  resolveRegisteredAction(name) ?? getFeatureBinding(name)
  ?? resolveRuntimeAction(name) ?? getRuntimeService(name)
);

const resolveAction = (name: string): FeatureCallable | undefined => {
  const binding = resolveBinding(name);
  return typeof binding === 'function' ? binding as FeatureCallable : undefined;
};

// The command port is the sole bridge from retained inline/global UI seams to
// their registered domain owners. Missing owners fail closed. Diagnostics is
// a dynamic chunk and does not tax the first screen.
window.TofuModules = Object.freeze({
  version: 3 as const,
  collectDiagnostics: async () => (await import('./features/diagnostics')).collectDiagnostics(),
  preloadBackground: async () => (await import('./features/background')).preload(),
  canInvokeFeature: (name: string) => routedFeatureEntries.has(name),
  prepareFeature: async (name: string) => {
    if (!routedFeatureEntries.has(name)) {
      throw new Error(`No frontend owner is registered for ${name}`);
    }
    const domain = await loadDomain(name);
    await domain.prepare?.(name);
  },
  invokeFeature: async (name: string, args: readonly unknown[], stub: FeatureCallable) => {
    const domain = await loadDomain(name);
    return domain.invoke(name, args, stub);
  },
  resolveAction,
});

connectFeatureRuntime(
  (name: string) => name === 't' ? t : getRuntimeService(name),
  setRuntimeService,
);
// Single accessible toast authority & 7-language UI kit labels.
setUiTranslator((key) => t(key as I18nKey, {} as never));
setRuntimeService('_uiToast', toast);

// The desktop node opens /#tofu-agent-relay to borrow this tab's login for its
// polls (route "browser relay"). Only that entry pays for the relay at boot; it
// lands on the Devices page, which shows the relay's state.
try {
  if (window.location.hash === '#tofu-agent-relay') {
    history.replaceState(null, '', `${window.location.pathname}${window.location.search}#/devices`);
    void Promise.all([import('./features/devices/relay'), ensureI18nDomains('devices')])
      .then(([relay]) => relay.ensureRelay())
      .catch((error: unknown) => {
        console.warn('[modules] device relay deep link failed', error);
      });
  }
} catch (error) {
  console.warn('[modules] device relay deep link location unavailable', error);
}

const lazySingleton = <T>(load: () => Promise<T>): (() => Promise<T>) => {
  let cached: Promise<T> | null = null;
  return () => cached ?? (cached = load().catch((error: unknown) => { cached = null; throw error; }));
};
/* Typed turn-intent dispatch & composer chip: lazy-loaded on first submit or attach.
 * Once loaded, `turn-intent.ts` replaces these 5 bindings directly on `featureRegistry`. */
type TurnIntentModule = typeof import('./conversation/application/turn-intent');
type PendingComposerIntent = import('./conversation/application/turn-intent').PendingComposerIntent;
type TypedTurnIntent = Parameters<TurnIntentModule['attachPendingComposerIntent']>[0];
type AttachTurnIntentOptions = Parameters<TurnIntentModule['attachPendingComposerIntent']>[1];
type TurnIntentPayload = ReturnType<TurnIntentModule['normalizeTurnIntentPayload']>;
const TURN_INTENT_SYNTAX_RE = /^[a-z][a-z0-9._-]{0,127}$/;
const normalizePendingTurnIntent = (input: TypedTurnIntent): {
  payload: TurnIntentPayload;
  pending: PendingComposerIntent;
} => {
  const intent = String(input?.intent || '').trim();
  if (!TURN_INTENT_SYNTAX_RE.test(intent)) {
    throw new Error(`Invalid turn intent identifier: ${intent}`);
  }
  const payload: TurnIntentPayload = { intent };
  if (input.params && typeof input.params === 'object' && !Array.isArray(input.params)) {
    const cleanParams: Record<string, unknown> = {};
    for (const [k, v] of Object.entries(input.params)) {
      if (v !== undefined) cleanParams[k] = v;
    }
    if (Object.keys(cleanParams).length > 0) payload.params = cleanParams;
  }
  const displayLabel = typeof input.displayLabel === 'string' ? input.displayLabel.trim() : '';
  if (displayLabel) payload.displayLabel = displayLabel.slice(0, 500);
  return {
    payload,
    pending: {
      intent: payload.intent as PendingComposerIntent['intent'],
      ...(payload.params ? { params: payload.params } : {}),
      ...(payload.displayLabel ? { displayLabel: payload.displayLabel } : {}),
      badgeLabel: payload.displayLabel || payload.intent,
    },
  };
};
let loadedTurnIntent: TurnIntentModule | null = null;
let turnIntentSeq = 0;
let pendingTurnIntentAttach: {
  seq: number;
  intent: TypedTurnIntent;
  options?: AttachTurnIntentOptions;
  payload: TurnIntentPayload;
  pending: PendingComposerIntent;
} | null = null;
const loadTurnIntent = lazySingleton(async () => {
  const mod = await import('./conversation/application/turn-intent');
  loadedTurnIntent = mod;
  if (pendingTurnIntentAttach) {
    const queued = pendingTurnIntentAttach;
    pendingTurnIntentAttach = null;
    if (queued.seq === turnIntentSeq && !mod.peekPendingComposerIntent?.()) {
      mod.attachPendingComposerIntent(queued.intent, queued.options);
    }
  }
  return mod;
});
Object.assign(featureRegistry, {
  submitTurnIntent: async (
    ...args: Parameters<TurnIntentModule['submitTurnIntent']>
  ) => (await loadTurnIntent()).submitTurnIntent(...args),
  attachPendingComposerIntent: (
    intent: TypedTurnIntent,
    options?: AttachTurnIntentOptions,
  ): PendingComposerIntent => {
    if (loadedTurnIntent) {
      return loadedTurnIntent.attachPendingComposerIntent(intent, options);
    }
    const normalized = normalizePendingTurnIntent(intent);
    const seq = ++turnIntentSeq;
    pendingTurnIntentAttach = { seq, intent, options, ...normalized };
    void loadTurnIntent().catch((error: unknown) => {
      if (pendingTurnIntentAttach?.seq === seq) pendingTurnIntentAttach = null;
      console.warn('[turn-intent] lazy load failed:', error);
    });
    return normalized.pending;
  },
  peekPendingComposerIntent: (): PendingComposerIntent | null => (
    loadedTurnIntent
      ? loadedTurnIntent.peekPendingComposerIntent()
      : (pendingTurnIntentAttach?.pending ?? null)
  ),
  consumePendingComposerIntent: (doc?: Document): TurnIntentPayload | null => {
    if (loadedTurnIntent) return loadedTurnIntent.consumePendingComposerIntent(doc);
    if (!pendingTurnIntentAttach) return null;
    const { payload } = pendingTurnIntentAttach;
    pendingTurnIntentAttach = null;
    turnIntentSeq += 1;
    return payload;
  },
  clearPendingComposerIntent: (doc?: Document): void => {
    turnIntentSeq += 1;
    pendingTurnIntentAttach = null;
    if (loadedTurnIntent) {
      loadedTurnIntent.clearPendingComposerIntent(doc);
      return;
    }
    const targetDoc = doc ?? (typeof document !== 'undefined' ? document : undefined);
    targetDoc?.getElementById('composerTurnIntentChip')?.remove();
  },
});
/* Page-jump links (`[label](page:<key>)` in assistant markdown) lazy-load their registry on click. */
registerAction('jumpToPage', (key) => {
  void import('./features/ui-nav').then(m => m.jumpToPage(key)).catch((error: unknown) => {
    console.warn('[app] lazy feature load failed:', error);
  });
});
/* The welcome shortcuts share one lazy surface for the life of the shell. */
const mountStudioLaunchpad = (host: HTMLElement | null) => {
  if (host && !host.dataset.surface) {
    void import('./surfaces/studio-launchpad').then(m => {
      if (host.isConnected) m.mountStudioLaunchpadSurface(host);
    }).catch((error: unknown) => {
      console.warn('[app] lazy feature load failed:', error);
    });
  }
};
/** Pure DOM/workspace visibility check for `#welcome` so mounting the launchpad
 *  never forces a synchronous layout read (`getClientRects`) after workspace switches. */
const isWelcomeVisible = (): boolean => {
  const welcome = document.getElementById('welcome');
  if (!welcome || !welcome.isConnected) return false;
  const workspace = document.body?.dataset.workspace;
  if (workspace === 'world') {
    if (document.body.dataset.conversationDock !== 'chat') return false;
  } else if (workspace && workspace !== 'chat') {
    return false;
  } else if (!workspace) {
    if (document.documentElement?.dataset.landing === 'world') return false;
    const addressed = workspaceFromPath(workspacePath());
    if (addressed && addressed !== 'chat') return false;
  }
  if (welcome.closest('.paper-preview-open[data-paper-preview-reading="true"]')) return false;
  for (let el: HTMLElement | null = welcome; el && el !== document.body; el = el.parentElement) {
    if (el.hidden || el.style.display === 'none') return false;
  }
  return true;
};
setRuntimeService('mountStudioLaunchpad', mountStudioLaunchpad);
if (isWelcomeVisible()) {
  mountStudioLaunchpad(document.getElementById('welcomeStudioLaunchpadHost'));
}
/* Pre-warm `marked` + `DOMPurify` on workspaces that render markdown (`chat`,
 * `paper`) in parallel with boot/route hydration so `#/world` downloads 0 bytes
 * while `#/chat` and `#/paper` avoid an extra sequential waterfall. */
const prewarmMarkdownVendors = (): Promise<void> => {
  const ensure = getRuntimeService('ensureMarkdownVendors');
  if (typeof ensure !== 'function') return Promise.resolve();
  return Promise.resolve((ensure as () => Promise<void>)()).catch((error: unknown) => {
    console.warn('[modules] markdown vendor preload failed', error);
  });
};
const shouldPrewarmMarkdownForCurrentPath = (): boolean => {
  const path = workspacePath();
  if (!path && document.documentElement?.dataset.landing === 'world') return false;
  const page = workspaceFromPath(path);
  return page === 'chat' || page === 'paper';
};
if (shouldPrewarmMarkdownForCurrentPath()) {
  void prewarmMarkdownVendors();
}
/* Composer @-mention conversation reference chips lazy-load their lit-html surface only when non-empty. */
let convRefsLoaded = false;
const loadConvRefs = lazySingleton(() => { convRefsLoaded = true; return import('./surfaces/conv-refs'); });
setRuntimeService('renderConvRefChipsSurface', (
  host: HTMLElement | null,
  items: ReadonlyArray<{ id: string; title: string; subtitle: string }>,
  removeLabel: string,
  onRemove: (index: number) => void,
) => {
  if (!host) return;
  if (!items.length && !convRefsLoaded) { host.textContent = ''; return; }
  void loadConvRefs().then(m => {
    if (host.isConnected) m.renderConvRefChipsInto(host, items, removeLabel, onRemove);
  }).catch((error: unknown) => console.warn('[app] lazy feature load failed:', error));
});
/* First-run onboarding wizard: synchronous dismissal gate keeps returning users
 * from fetching the lit-html surface chunk. */
const ONBOARD_DISMISS_KEY = 'tofu_onboarding_v1_done';
let onboardingLoaded = false;
const loadOnboarding = lazySingleton(withI18n(() => { onboardingLoaded = true; return import('./surfaces/onboarding'); }, 'extras'));
const closeOnboardingAction = (): void => {
  try { window.localStorage.setItem(ONBOARD_DISMISS_KEY, '1'); } catch { /* private mode */ }
  document.getElementById('onboardingModal')?.remove();
  if (onboardingLoaded) {
    void loadOnboarding().then(m => m.closeOnboardingSurface())
      .catch((error: unknown) => console.warn('[app] lazy feature load failed:', error));
  }
};
setRuntimeService('_obClose', closeOnboardingAction);
registerAction('_obClose', closeOnboardingAction);
setRuntimeService('maybeShowOnboarding', (opts?: { force?: boolean }): boolean => {
  const force = Boolean(opts?.force);
  try {
    if (!force && window.localStorage.getItem(ONBOARD_DISMISS_KEY) === '1') return false;
  } catch { /* private mode */ }
  if (document.getElementById('onboardingModal')) return true;
  void loadOnboarding().then(m => m.openOnboardingSurface(opts)).catch((error: unknown) => {
    console.warn('[onboarding] surface load failed', error);
  });
  return true;
});
/* Log noise detection & cleaning: short pastes (< 5 lines) and normal clears
 * never fetch the lit-html surface chunk. */
let logCleanLoaded = false;
const ensureLogClean = lazySingleton(() => {
  logCleanLoaded = true;
  return import('./surfaces/log-clean').then(m => m.getLogCleanController());
});
setRuntimeService('detectLogNoise', async (text: unknown) => {
  if (!text || typeof text !== 'string' || text.split('\n').length < 5) return null;
  return (await ensureLogClean()).detectLogNoise(text);
});
setRuntimeService('showLogCleanBanner', (result: unknown) => {
  setRuntimeService('_pendingLogClean', result ?? null);
  void ensureLogClean().then(ctrl => {
    if (getRuntimeService('_pendingLogClean') === result) {
      ctrl.showLogCleanBanner(result as Parameters<typeof ctrl.showLogCleanBanner>[0]);
    }
  }).catch((error: unknown) => console.warn('[app] lazy feature load failed:', error));
});
const hideLogCleanBannerAction = () => {
  const banner = document.getElementById('logCleanBanner');
  if (banner) banner.style.display = 'none';
  setRuntimeService('_pendingLogClean', null);
  if (logCleanLoaded) {
    void ensureLogClean().then(ctrl => ctrl.hideLogCleanBanner())
      .catch((error: unknown) => console.warn('[app] lazy feature load failed:', error));
  }
};
setRuntimeService('hideLogCleanBanner', hideLogCleanBannerAction);
registerAction('hideLogCleanBanner', hideLogCleanBannerAction);
for (const method of ['applyLogClean', 'aiCompressLog', 'previewLogClean'] as const) {
  registerAction(method, () => {
    if (logCleanLoaded) {
      void ensureLogClean().then(ctrl => ctrl[method]())
        .catch((error: unknown) => console.warn('[app] lazy feature load failed:', error));
    }
  });
}
/* Artifacts panel lazy runtime: loaded on demand when a conversation has
 * artifacts or the user opens an artifact/library view. */
setRuntimeService('_loadArtifactsRuntime', () => import('./features/artifacts'));
/* Async translation lazy runtime: loaded on demand when a user translates a
 * turn or receives/resumes an active translation task. */
setRuntimeService('_loadTranslationRuntime', () => import('./runtime/translation-runtime.generated.js'));
/* File upload, image shrink, PDF/VLM, archive & video lazy runtime: loaded on
 * demand when a user attaches/drops/pastes media or restores a pending VLM job. */
setRuntimeService('_loadUploadRuntime', () => import('./runtime/upload-runtime.generated.js'));
setRuntimeService('_loadMobilePanelsRuntime', () => import('./runtime/mobile-panels-runtime.generated.js'));
setRuntimeService('_loadSwarmRuntime', () => import('./features/swarm-runtime'));
setRuntimeService('_loadToolRoundsRuntime', withI18n(() => import('./features/tool-rounds-runtime'), 'project-brain'));
setRuntimeService('_loadBackgroundActivityRuntime', () => import('./runtime/background-activity-runtime.generated.js'));
setRuntimeService('_loadPresenceRuntime', withI18n(() => import('./runtime/presence-runtime.generated.js'), 'world'));
setRuntimeService('_loadInfoRailRuntime', () => import('./runtime/info-rail-runtime.generated.js'));
setRuntimeService('_loadContextBarRuntime', () => import('./runtime/context-bar-runtime.generated.js'));
setRuntimeService('_loadFinishInfoRuntime', () => import('./runtime/finish-info-runtime.generated.js'));
setRuntimeService('_loadChatPopupsNavRuntime', () => import('./runtime/chat-popups-nav-runtime.generated.js'));
setRuntimeService('_loadFolderActionsRuntime', () => import('./runtime/folder-actions-runtime.generated.js'));
setRuntimeService('_loadDiagBootRuntime', () => import('./runtime/diag-boot-runtime.generated.js'));
/* Deliverable Studio / Cinema Director controller: lazy-loaded on demand so
 * ordinary chat startup pays zero bytes for multimedia studio interactions. */
setRuntimeService('_loadCinemaDirector', withI18n(() => import('./conversation/ui/cinema-director/controller'), 'media'));
/* Background agent dock & swarm projection bundle: lazy-loaded only when a
 * conversation actually carries swarm turns or active background agents. */
const loadAgentDockBundle = lazySingleton(async () => {
  const [dockMod, projMod, msgMod] = await Promise.all([
    import('./agent-sidebar-dock'),
    import('./agent-sidebar-dock-projection'),
    import('./conversation/presentation/swarm-messages-projection'),
  ]);
  return {
    createAgentSidebarDock: dockMod.createAgentSidebarDock,
    backgroundAgentContextHost: dockMod.backgroundAgentContextHost,
    agentDockProjection: projMod.agentDockProjection,
    swarmMessagesProjection: msgMod.swarmMessagesProjection,
  };
});
setRuntimeService('_loadAgentDockBundle', loadAgentDockBundle);
/* The Resource Hub (aliased as Devices for compatibility) and Knowledge Studio are deep-linkable workspaces. */
registerAction('openResources', () => goToWorkspace('resources'));
registerAction('openDevices', () => goToWorkspace('resources'));
registerAction('openKnowledgeBase', () => goToWorkspace('knowledge'));
/* Direct Public Tunnel & Mobile QR Connect console: lazy-loads the devices
 * feature chunk (plus its stylesheet) without navigating away from chat. */
const loadDevicesFeature = lazySingleton(() => domainLoaders.devices());
const openRemoteAccessAction = (): void => {
  void loadDevicesFeature()
    .then((m) => {
      const opener = (m as { openGlobalRemoteAccess?: () => void }).openGlobalRemoteAccess;
      opener?.();
    })
    .catch((error: unknown) => console.warn('[remote-access] load failed', error));
};
setRuntimeService('openRemoteAccess', openRemoteAccessAction);
registerAction('openRemoteAccess', openRemoteAccessAction);

const loadResourceMountPicker = lazySingleton(withI18n(() => import('./features/resource-mount-picker'), 'devices'));
const toggleResourceMountPickerAction = (...args: unknown[]): void => {
  const event = args[0] instanceof Event ? args[0] : undefined;
  event?.stopPropagation?.();
  const trigger = (event?.currentTarget instanceof HTMLElement ? event.currentTarget : null)
    ?? document.getElementById('resourceMountBtn');
  void loadResourceMountPicker()
    .then((m) => { m.toggleResourceMountPicker(trigger); })
    .catch((error: unknown) => console.warn('[resource-mount] load failed', error));
};
setRuntimeService('toggleResourceMountPicker', toggleResourceMountPickerAction);
registerAction('toggleResourceMountPicker', toggleResourceMountPickerAction);

const loadBrowserSitePacksHub = lazySingleton(withI18n(() => import('./features/browser-site-packs-hub'), 'devices'));
const toggleBrowserSitePacksHubAction = (...args: unknown[]): void => {
  const event = args[0] instanceof Event ? args[0] : undefined;
  event?.stopPropagation?.();
  const trigger = (event?.currentTarget instanceof HTMLElement ? event.currentTarget : null)
    ?? document.getElementById('browserStatusTopbarBtn');
  void loadBrowserSitePacksHub()
    .then((m) => { m.toggleBrowserSitePacksHub(trigger); })
    .catch((error: unknown) => console.warn('[browser-hub] load failed', error));
};
setRuntimeService('toggleBrowserSitePacksHub', toggleBrowserSitePacksHubAction);
registerAction('toggleBrowserSitePacksHub', toggleBrowserSitePacksHubAction);

const loadDeliverablePublicShare = lazySingleton(() => import('./features/deliverable-public-share'));
const publishDeliverablePublicPageAction = (...args: unknown[]): void => {
  const payload = args[0] && typeof args[0] === 'object' ? args[0] as Record<string, unknown> : undefined;
  if (!payload) return;
  void loadDeliverablePublicShare()
    .then((m) => m.publishDeliverablePublicPage(payload as Parameters<typeof m.publishDeliverablePublicPage>[0]))
    .catch((error: unknown) => console.warn('[public-share] load failed', error));
};
setRuntimeService('publishDeliverablePublicPage', publishDeliverablePublicPageAction);
registerAction('publishDeliverablePublicPage', publishDeliverablePublicPageAction);

/* Unified Command Palette (⌘K) & Keyboard Shortcuts Help (⌘/): lazy lit-html surfaces (zero startup bytes). */
const dispatchAppAction = (name: string, ...args: unknown[]): void => {
  const fn = resolveRegisteredAction(name) ?? resolveRuntimeAction(name) ?? getRuntimeService(name);
  if (typeof fn === 'function') (fn as (...a: unknown[]) => unknown)(...args);
};
const loadCommandPalette = lazySingleton(() => import('./surfaces/command-palette'));
const openCommandPaletteAction = (): void => {
  void loadCommandPalette()
    .then((m) => m.openCommandPalette({
      lang: () => _i18nLang,
      invokeAction: dispatchAppAction,
      getActiveModelId: () => {
        const cfg = getRuntimeService('config') as { model?: string } | undefined;
        return typeof cfg?.model === 'string' ? cfg.model : '';
      },
      getModels: () => {
        const list = getRuntimeService('_registeredModels') as Array<{
          model_id?: string; display_name?: string; provider_name?: string; creator_name?: string; availability?: string;
        }> | undefined;
        if (!Array.isArray(list)) return [];
        const hidden = getRuntimeService('_hiddenModels') as ReadonlySet<string> | undefined;
        const isChat = getRuntimeService('isChatModel') as ((row: unknown) => boolean) | undefined;
        const shortName = getRuntimeService('_modelShortName') as ((id: string) => string) | undefined;
        return list
          .filter((row) => row?.model_id && !hidden?.has(row.model_id) && row.availability !== 'no_route' && (typeof isChat !== 'function' || isChat(row)))
          .map((row) => ({
            model_id: row.model_id!,
            display_name: row.display_name || (typeof shortName === 'function' ? shortName(row.model_id!) : row.model_id!),
            provider_name: row.provider_name,
            creator_name: row.creator_name,
            availability: row.availability,
          }));
      },
      getFolders: () => {
        const getFolders = getRuntimeService('getFolders') as (() => Array<{ id: string; name: string }>) | undefined;
        const folders = typeof getFolders === 'function' ? getFolders() : [];
        return Array.isArray(folders) ? folders : [];
      },
      getConversations: () => {
        const convs = getRuntimeService('conversations') as Array<{
          id: string; title?: string; folderId?: string | null; updatedAt?: number | string | null; createdAt?: number | string | null;
        }> | undefined;
        if (!Array.isArray(convs)) return [];
        const displayTitle = getRuntimeService('_conversationDisplayTitle') as ((c: unknown) => string) | undefined;
        return convs.map((conv) => ({
          id: conv.id,
          title: typeof displayTitle === 'function' ? displayTitle(conv) : (conv.title || ''),
          folderId: conv.folderId,
          updatedAt: conv.updatedAt,
          createdAt: conv.createdAt,
        }));
      },
    }))
    .catch((error: unknown) => console.warn('[command-palette] load failed', error));
};
setRuntimeService('openCommandPalette', openCommandPaletteAction);
registerAction('openCommandPalette', openCommandPaletteAction);

const loadShortcutsHelp = lazySingleton(() => import('./surfaces/shortcuts-help'));
const openShortcutsHelpAction = (): void => {
  void loadShortcutsHelp()
    .then((m) => m.openShortcutsHelp({
      lang: () => _i18nLang,
      onOpenCommandPalette: openCommandPaletteAction,
    }))
    .catch((error: unknown) => console.warn('[shortcuts-help] load failed', error));
};
setRuntimeService('openShortcutsHelp', openShortcutsHelpAction);
registerAction('openShortcutsHelp', openShortcutsHelpAction);

setRuntimeService('resolveBusyDeliveryForSend', resolveBusyDeliveryForSend);
setRuntimeService('readBusyDeliveryMode', readBusyDeliveryMode);
setRuntimeService('writeBusyDeliveryMode', writeBusyDeliveryMode);
setRuntimeService('readWorkspacePermissionTier', readWorkspacePermissionTier);
setRuntimeService('nextWorkspacePermissionTier', nextWorkspacePermissionTier);
setRuntimeService('writeWorkspacePermissionTier', writeWorkspacePermissionTier);
setRuntimeService('permissionTierToAutoApply', permissionTierToAutoApply);

const loadDiffReviewDrawer = lazySingleton(() => import('./surfaces/diff-review-drawer'));
const openDiffReviewDrawerAction = (...args: unknown[]): void => {
  const first = args[0];
  const opts = first && typeof first === 'object' ? (first as { turnId?: unknown; initialScope?: unknown }) : {};
  const turnId = typeof opts.turnId === 'string' ? opts.turnId : undefined;
  const initialScope = (opts.initialScope === 'snapshot' || opts.initialScope === 'uncommitted'
    || opts.initialScope === 'branch' || opts.initialScope === 'commit')
    ? opts.initialScope
    : undefined;
  void loadDiffReviewDrawer()
    .then((m) => m.openDiffReviewDrawer({
      lang: () => _i18nLang,
      turnId,
      initialScope,
      onBindWorktreePath: (worktreePath) => {
        const savePath = getRuntimeService('_saveConvProjectPath') as ((p: string) => void) | undefined;
        if (typeof savePath === 'function') savePath(worktreePath);
        syncTurnActionBarAction(true);
      },
    }))
    .catch((error: unknown) => console.warn('[diff-review-drawer] load failed', error));
};
setRuntimeService('openDiffReviewDrawer', openDiffReviewDrawerAction);
registerAction('openDiffReviewDrawer', openDiffReviewDrawerAction);

const loadWorkspaceTerminal = lazySingleton(() => import('./surfaces/workspace-terminal'));
type WorkspaceTerminalHandle = import('./surfaces/workspace-terminal').WorkspaceTerminalController;
let workspaceTerminalCtrl: WorkspaceTerminalHandle | null = null;
const ensureWorkspaceTerminal = async (): Promise<WorkspaceTerminalHandle | null> => {
  if (workspaceTerminalCtrl) return workspaceTerminalCtrl;
  const host = document.getElementById('workspaceTerminalHost');
  if (!host) return null;
  const mod = await loadWorkspaceTerminal();
  workspaceTerminalCtrl = mod.mountWorkspaceTerminal(host, {
    lang: () => _i18nLang,
    getConvId: () => {
      const fn = getRuntimeService('getActiveConv') as (() => { id?: string } | null) | undefined;
      return fn?.()?.id ?? null;
    },
  });
  return workspaceTerminalCtrl;
};
const openWorkspaceTerminalAction = (...args: unknown[]): void => {
  const first = args[0];
  const opts = first && typeof first === 'object'
    ? (first as { runCommand?: string; title?: string })
    : {};
  void ensureWorkspaceTerminal()
    .then((ctrl) => ctrl?.open(opts))
    .catch((error: unknown) => console.warn('[workspace-terminal] load failed', error));
};
const toggleWorkspaceTerminalAction = (): void => {
  if (workspaceTerminalCtrl) {
    workspaceTerminalCtrl.toggle();
    return;
  }
  void ensureWorkspaceTerminal()
    .then((ctrl) => ctrl?.open())
    .catch((error: unknown) => console.warn('[workspace-terminal] load failed', error));
};
setRuntimeService('openWorkspaceTerminal', openWorkspaceTerminalAction);
setRuntimeService('toggleWorkspaceTerminal', toggleWorkspaceTerminalAction);
registerAction('openWorkspaceTerminal', openWorkspaceTerminalAction);
registerAction('toggleWorkspaceTerminal', toggleWorkspaceTerminalAction);

const loadWorkspaceExplorer = lazySingleton(() => import('./surfaces/workspace-explorer'));
const openWorkspaceExplorerAction = (...args: unknown[]): void => {
  const first = args[0];
  const opts = first && typeof first === 'object' ? (first as { initialTab?: unknown }) : {};
  const initialTab = (opts.initialTab === 'files' || opts.initialTab === 'search' || opts.initialTab === 'scripts')
    ? opts.initialTab
    : 'files';
  void loadWorkspaceExplorer()
    .then((m) => m.openWorkspaceExplorer({
      lang: () => _i18nLang,
      initialTab,
      onRunScript: (script) => {
        openWorkspaceTerminalAction({ runCommand: script.command, title: script.name });
      },
    }))
    .catch((error: unknown) => console.warn('[workspace-explorer] load failed', error));
};
setRuntimeService('openWorkspaceExplorer', openWorkspaceExplorerAction);
registerAction('openWorkspaceExplorer', openWorkspaceExplorerAction);

const loadLivePreview = lazySingleton(() => import('./surfaces/live-preview'));
const toggleLivePreviewAction = (...args: unknown[]): void => {
  const first = args[0];
  const initialUrl = first && typeof first === 'object' && typeof (first as { url?: unknown }).url === 'string'
    ? (first as { url: string }).url
    : undefined;
  void loadLivePreview()
    .then((m) => m.openLivePreview({
      lang: () => _i18nLang,
      initialUrl,
    }))
    .catch((error: unknown) => console.warn('[live-preview] load failed', error));
};
setRuntimeService('toggleLivePreview', toggleLivePreviewAction);
registerAction('toggleLivePreview', toggleLivePreviewAction);

const loadTurnActionBar = lazySingleton(() => import('./surfaces/turn-action-bar'));
type TurnActionBarHandle = import('./surfaces/turn-action-bar').TurnActionBarController;
let turnActionBarCtrl: TurnActionBarHandle | null = null;
let turnActionBarLoading = false;
const readTurnActionBarContext = (): { convId: string | null; isStreaming: boolean; hasWorkspace: boolean } => {
  const getActive = getRuntimeService('getActiveConv') as (() => Record<string, unknown> | null) | undefined;
  const isBusy = getRuntimeService('convIsBusy') as ((c: unknown) => boolean) | undefined;
  const readProject = getRuntimeService('readProjectState') as (() => { active?: boolean; path?: string } | null) | undefined;
  const conv = typeof getActive === 'function' ? getActive() : null;
  const convId = typeof conv?.id === 'string' ? conv.id : null;
  const isStreaming = Boolean(conv && typeof isBusy === 'function' && isBusy(conv));
  const proj = typeof readProject === 'function' ? readProject() : null;
  const hasWorkspace = Boolean(proj?.active || proj?.path || (typeof conv?.projectPath === 'string' && conv.projectPath.trim()));
  return { convId, isStreaming, hasWorkspace };
};
const syncClearSessionButton = (): void => {
  const btn = document.getElementById('clearSessionBtn');
  if (!btn) return;
  const getActive = getRuntimeService('getActiveConv') as (() => Record<string, unknown> | null) | undefined;
  const conv = typeof getActive === 'function' ? getActive() : null;
  const convId = typeof conv?.id === 'string' && conv.id.trim() ? conv.id : '';
  const settings = conv?.settings as Record<string, unknown> | undefined;
  const projectPath = String(conv?.projectPath ?? settings?.projectPath ?? '');
  const isWatchdog = projectPath.endsWith('/.tofu-watchdog') || projectPath.endsWith('\\.tofu-watchdog');
  const turnStore = conv?._turnStore as { getState?: () => { turnsById?: Record<string, unknown> } } | undefined;
  const storeTurnCount = turnStore?.getState
    ? Object.keys(turnStore.getState()?.turnsById ?? {}).length : 0;
  const msgCount = typeof conv?.msgCount === 'number' ? conv.msgCount : 0;
  const arrCount = Array.isArray(conv?.messages) ? conv.messages.length : 0;
  const visible = Boolean(convId && !isWatchdog && (storeTurnCount > 0 || msgCount > 0 || arrCount > 0));
  btn.style.display = visible ? '' : 'none';
};

const loadSessionClearModal = lazySingleton(() => import('./features/session-clear-modal'));
const openClearSessionModalAction = (): void => {
  const getActive = getRuntimeService('getActiveConv') as (() => Record<string, unknown> | null) | undefined;
  const conv = typeof getActive === 'function' ? getActive() : null;
  const convId = typeof conv?.id === 'string' && conv.id.trim() ? conv.id : '';
  if (!convId) return;
  const title = typeof conv?.title === 'string' && conv.title.trim() ? conv.title.trim() : undefined;
  void loadSessionClearModal()
    .then((mod) => mod.openClearSessionModal({ conversationId: convId, title }))
    .catch((error: unknown) => {
      console.warn('[session-clear] modal load failed:', error);
    });
};
setRuntimeService('openClearSessionModal', openClearSessionModalAction);
registerAction('openClearSessionModal', openClearSessionModalAction);

const syncTurnActionBarAction = (forceGit = false): void => {
  syncClearSessionButton();
  const ctx = readTurnActionBarContext();
  if (turnActionBarCtrl) {
    turnActionBarCtrl.refresh({ forceGit });
    return;
  }
  if (!ctx.isStreaming && !ctx.hasWorkspace) return;
  if (turnActionBarLoading) return;
  const host = document.getElementById('turnActionBarHost');
  if (!host) return;
  turnActionBarLoading = true;
  void loadTurnActionBar()
    .then((mod) => {
      turnActionBarLoading = false;
      if (!host.isConnected) return;
      turnActionBarCtrl = mod.mountTurnActionBar(host, {
        lang: () => _i18nLang,
        readContext: readTurnActionBarContext,
        onOpenDiff: (scope) => openDiffReviewDrawerAction({ initialScope: scope }),
        onOpenFiles: () => openWorkspaceExplorerAction({ initialTab: 'files' }),
        onOpenSearch: () => openWorkspaceExplorerAction({ initialTab: 'search' }),
        onOpenScripts: () => openWorkspaceExplorerAction({ initialTab: 'scripts' }),
        onToggleTerminal: () => toggleWorkspaceTerminalAction(),
        onTogglePreview: () => toggleLivePreviewAction(),
      });
    })
    .catch((error: unknown) => {
      turnActionBarLoading = false;
      console.warn('[turn-action-bar] load failed', error);
    });
};
setRuntimeService('syncTurnActionBar', syncTurnActionBarAction);

/* Conversation Context & Execution Dock: lazy lit-html right-hand cockpit (zero startup bytes). */
const DOCK_OPEN_KEY = 'tofu_conv_dock_open';
const DOCK_WIDTH_KEY = 'tofu_conv_dock_width';
const loadConversationDock = lazySingleton(() => import('./surfaces/conversation-dock'));
type ConvDockHandle = {
  refresh(): { activityBadge: number; hasLiveWork: boolean };
  setOpen(open: boolean): void;
  isOpen(): boolean;
  getModel(): { activityBadge: number; hasLiveWork: boolean };
};
let convDockController: ConvDockHandle | null = null;
let convDockOpen = false;
let convDockSeq = 0;
let convDockMountPromise: Promise<ConvDockHandle | null> | null = null;
let convDockSyncRaf = 0;

const isConvDockHiddenByWorld = (): boolean => (
  workspaceFromPath(workspacePath()) === 'world'
  && document.body.dataset.conversationDock !== 'chat'
);

const applyConvDockDomState = (open: boolean, syncLayout = true): void => {
  const host = document.getElementById('convDock');
  const backdrop = document.getElementById('convDockBackdrop');
  document.body.classList.toggle('conv-dock-open', open);
  if (host) host.hidden = !open;
  if (backdrop) backdrop.hidden = !open;
  updateConvDockToggleUi(open);
  if (syncLayout) syncConvDockLayout();
};

const updateConvDockToggleUi = (open: boolean, badge?: number, live?: boolean): void => {
  const btn = document.getElementById('convDockToggleBtn');
  if (!btn) return;
  btn.setAttribute('aria-expanded', open ? 'true' : 'false');
  if (live !== undefined) btn.dataset.live = live ? 'true' : 'false';
  const badgeEl = btn.querySelector<HTMLElement>('[data-conv-dock-badge]');
  if (badgeEl && badge !== undefined) {
    badgeEl.hidden = badge <= 0;
    badgeEl.textContent = badge > 99 ? '99+' : String(badge);
  }
};

const syncConvDockLayout = (): void => {
  const mirror = getRuntimeService('_mirrorRailGeometry');
  if (typeof mirror === 'function') (mirror as () => void)();
};

const ensureConvDockMounted = async () => {
  if (convDockController) return convDockController;
  if (!convDockMountPromise) {
    const pending: Promise<ConvDockHandle | null> = loadConversationDock().then((mod) => {
      if (!convDockOpen || isConvDockHiddenByWorld()) {
        if (convDockMountPromise === pending) convDockMountPromise = null;
        return null;
      }
      const host = document.getElementById('convDock');
      if (!host) {
        if (convDockMountPromise === pending) convDockMountPromise = null;
        return null;
      }
      const ports = mod.createRuntimeDockHostPorts(
        {
          getService: (name) => getRuntimeService(name),
          invokeAction: dispatchAppAction,
        },
        {
          onClose: () => { void setConversationDockOpen(false, true); },
          onWidthChange: () => { syncConvDockLayout(); },
        },
      );
      convDockController = mod.mountConversationDock(host, ports);
      return convDockController;
    }).catch((error: unknown) => {
      if (convDockMountPromise === pending) convDockMountPromise = null;
      console.warn('[conv-dock] lazy load failed:', error);
      return null;
    });
    convDockMountPromise = pending;
  }
  return convDockMountPromise;
};

const setConversationDockOpen = async (next: boolean, persist = true): Promise<void> => {
  const seq = ++convDockSeq;
  if (next && isConvDockHiddenByWorld()) {
    convDockOpen = false;
    applyConvDockDomState(false, false);
    if (convDockController?.isOpen()) convDockController.setOpen(false);
    return;
  }
  convDockOpen = next;
  if (persist) {
    try { window.localStorage.setItem(DOCK_OPEN_KEY, next ? '1' : '0'); } catch { /* ignore */ }
  }
  applyConvDockDomState(next, !(isConvDockHiddenByWorld() && !next));
  if (next) {
    const ctrl = await ensureConvDockMounted();
    if (seq !== convDockSeq || !convDockOpen) return;
    const hiddenByWorld = isConvDockHiddenByWorld();
    if (!ctrl || hiddenByWorld) {
      convDockOpen = false;
      applyConvDockDomState(false, !hiddenByWorld);
      if (ctrl?.isOpen()) ctrl.setOpen(false);
      return;
    }
    ctrl.setOpen(true);
    const model = ctrl.getModel();
    updateConvDockToggleUi(true, model.activityBadge, model.hasLiveWork);
  } else {
    convDockController?.setOpen(false);
  }
};

const syncConversationDockAction = (): void => {
  syncTurnActionBarAction(false);
  if (convDockSyncRaf) return;
  convDockSyncRaf = window.requestAnimationFrame(() => {
    convDockSyncRaf = 0;
    if (convDockOpen && convDockController) {
      const model = convDockController.refresh();
      updateConvDockToggleUi(true, model.activityBadge, model.hasLiveWork);
    }
  });
};

const toggleConversationDockAction = (): void => {
  void setConversationDockOpen(!convDockOpen, true);
};
const openConversationDockAction = (): void => {
  void setConversationDockOpen(true, true);
};
const closeConversationDockAction = (): void => {
  void setConversationDockOpen(false, true);
};

setRuntimeService('toggleConversationDock', toggleConversationDockAction);
setRuntimeService('openConversationDock', openConversationDockAction);
setRuntimeService('closeConversationDock', closeConversationDockAction);
setRuntimeService('syncConversationDock', syncConversationDockAction);
registerAction('toggleConversationDock', toggleConversationDockAction);
registerAction('openConversationDock', openConversationDockAction);
registerAction('closeConversationDock', closeConversationDockAction);

/* Unified Owner Attention Center: zero-startup-cost lazy lit-html drawer in Classic Mode,
 * delegating to the Game UI Command Desk Inbox when `#/world` is active. */
const loadAttentionCenter = lazySingleton(() => import('./surfaces/attention-center'));
const sharedAttentionStore = getSharedAttentionStore();
type AttentionCenterHandle = import('./surfaces/attention-center').AttentionCenterController;
let attentionDrawerController: AttentionCenterHandle | null = null;
let attentionDrawerOpen = false;
let attentionDrawerSeq = 0;
let attentionDrawerMountPromise: Promise<AttentionCenterHandle | null> | null = null;
let pendingAttentionFocus: AttentionFocusTarget | null = null;

const updateAttentionButtonUi = (): void => {
  const btn = document.getElementById('attentionCenterBtn');
  if (!btn) return;
  const counts = sharedAttentionStore.getState().counts;
  const tone = counts.blockingGate > 0
    ? 'urgent'
    : counts.actionRequired > 0
      ? 'action'
      : counts.updates > 0
        ? 'updates'
        : 'idle';
  btn.dataset.tone = tone;
  btn.setAttribute('aria-expanded', attentionDrawerOpen ? 'true' : 'false');
  const badge = btn.querySelector<HTMLElement>('[data-attention-badge]');
  if (badge) {
    const shown = counts.actionRequired > 0 ? counts.actionRequired : counts.updates;
    badge.hidden = shown <= 0;
    badge.textContent = shown > 99 ? '99+' : String(shown);
  }
};

const applyAttentionDrawerDom = (open: boolean): void => {
  const host = document.getElementById('attentionDrawer');
  const backdrop = document.getElementById('attentionDrawerBackdrop');
  if (host) host.hidden = !open;
  if (backdrop) backdrop.hidden = !open;
  document.body.classList.toggle('attention-drawer-open', open);
  updateAttentionButtonUi();
};

const navigateToAttentionItem = (item: import('./api/endpoint-registry/attention').AttentionItem): void => {
  const convId = item.source.conversationId;
  if (!convId) return;
  void setAttentionDrawerOpen(false);
  if (workspaceFromPath(workspacePath()) !== 'chat') {
    goToWorkspace('chat');
  }
  const openAtQuestion = getRuntimeService('openConversationAtQuestion') as
    | ((cid: string, q: { turnId: string; ordinal?: number; guidanceId: string }) => void)
    | undefined;
  const openAtTurn = getRuntimeService('openConversationAtTurn') as
    | ((cid: string, turn: { turnId: string; ordinal?: number }) => void)
    | undefined;
  const loadConv = getRuntimeService('loadConversation') as ((cid: string) => void) | undefined;
  if (item.source.guidanceId && item.source.turnId && typeof openAtQuestion === 'function') {
    openAtQuestion(convId, {
      turnId: item.source.turnId,
      ...(item.source.ordinal !== undefined ? { ordinal: item.source.ordinal } : {}),
      guidanceId: item.source.guidanceId,
    });
  } else if (item.source.turnId && typeof openAtTurn === 'function') {
    openAtTurn(convId, {
      turnId: item.source.turnId,
      ...(item.source.ordinal !== undefined ? { ordinal: item.source.ordinal } : {}),
    });
  } else if (typeof loadConv === 'function') {
    loadConv(convId);
  }
};

const ensureAttentionDrawerMounted = async (): Promise<AttentionCenterHandle | null> => {
  if (attentionDrawerController) return attentionDrawerController;
  if (!attentionDrawerMountPromise) {
    const pending: Promise<AttentionCenterHandle | null> = loadAttentionCenter().then((mod) => {
      if (!attentionDrawerOpen) {
        if (attentionDrawerMountPromise === pending) attentionDrawerMountPromise = null;
        return null;
      }
      const host = document.getElementById('attentionDrawer');
      if (!host) {
        if (attentionDrawerMountPromise === pending) attentionDrawerMountPromise = null;
        return null;
      }
      attentionDrawerController = mod.mountAttentionCenter(host, {
        store: sharedAttentionStore,
        variant: 'drawer',
        onClose: () => { void setAttentionDrawerOpen(false); },
        onOpenConversation: navigateToAttentionItem,
      });
      return attentionDrawerController;
    }).catch((error: unknown) => {
      if (attentionDrawerMountPromise === pending) attentionDrawerMountPromise = null;
      console.warn('[attention-center] lazy load failed:', error);
      return null;
    });
    attentionDrawerMountPromise = pending;
  }
  return attentionDrawerMountPromise;
};

const setAttentionDrawerOpen = async (
  next: boolean,
  focusTarget?: AttentionFocusTarget,
): Promise<void> => {
  if (next && workspaceFromPath(workspacePath()) === 'world') {
    const worldOpenInbox = getRuntimeService('openWorldAttentionInbox') as
      | ((target?: AttentionFocusTarget) => void)
      | undefined;
    if (typeof worldOpenInbox === 'function') {
      worldOpenInbox(focusTarget);
      return;
    }
  }
  const seq = ++attentionDrawerSeq;
  attentionDrawerOpen = next;
  if (focusTarget) pendingAttentionFocus = focusTarget;
  applyAttentionDrawerDom(next);
  if (next) {
    sharedAttentionStore.connect();
    const ctrl = await ensureAttentionDrawerMounted();
    if (seq !== attentionDrawerSeq || !attentionDrawerOpen || !ctrl) return;
    if (pendingAttentionFocus) {
      const target = pendingAttentionFocus;
      pendingAttentionFocus = null;
      ctrl.focus(target);
    } else {
      ctrl.refresh();
    }
  }
};

const toggleAttentionCenterAction = (): void => {
  if (workspaceFromPath(workspacePath()) === 'world') {
    const worldToggle = getRuntimeService('toggleWorldAttentionInbox') as (() => void) | undefined;
    if (typeof worldToggle === 'function') {
      worldToggle();
      return;
    }
  }
  void setAttentionDrawerOpen(!attentionDrawerOpen);
};
const openAttentionCenterAction = (...args: unknown[]): void => {
  const first = args[0];
  const target = first && typeof first === 'object' ? (first as AttentionFocusTarget) : undefined;
  void setAttentionDrawerOpen(true, target);
};
const closeAttentionCenterAction = (): void => {
  void setAttentionDrawerOpen(false);
};

sharedAttentionStore.subscribe(updateAttentionButtonUi);
setRuntimeService('toggleAttentionCenter', toggleAttentionCenterAction);
setRuntimeService('openAttentionCenter', openAttentionCenterAction);
setRuntimeService('closeAttentionCenter', closeAttentionCenterAction);
registerAction('toggleAttentionCenter', toggleAttentionCenterAction);
registerAction('openAttentionCenter', openAttentionCenterAction);
registerAction('closeAttentionCenter', closeAttentionCenterAction);

// The picker remains authoritative in i18n. Only explicit choices write the
// owner mirror; startup creates it if absent and never overwrites another device.
const selectableLanguages = new Set<string>(UI_LANGUAGES.map(language => language.code));
const isUiLanguage = (language: unknown): language is UiLanguage => (
  typeof language === 'string' && selectableLanguages.has(language)
);
const languageUsers = () => {
  const api = getRuntimeService('Api') as { users?: ReturnType<typeof createUsersEndpoints> } | undefined;
  if (!api?.users) throw new Error('users API unavailable');
  return api.users;
};
let languageSyncWarning: ToastHandle | null = null;
let languageSelectionFailed = false;
let failedLanguageChoice: UiLanguage | null = null;
let retryMirrorInitialization = false;
const showLanguageSyncFailure = () => {
  if (languageSyncWarning && !languageSyncWarning.el.isConnected) languageSyncWarning = null;
  if (!languageSyncWarning) {
    languageSyncWarning = toast(`${t('settings.language')}: ${t('modelCatalog.aa.statusUnavailable')}`, {
      variant: 'error',
      duration: 0,
      action: {
        label: t('folder.settings.retry'),
        onClick: () => {
          if (failedLanguageChoice) _onLanguageChange(failedLanguageChoice);
          else if (retryMirrorInitialization) languageMirror.initialize(_i18nLang);
          else languageMirror.choose(_i18nLang);
        },
      },
    });
  }
};
let explicitLanguageChoice = false;
const languageMirror = createLanguageMirror({
  owner: async () => {
    await runtimeReady;
    const resolveOwner = getRuntimeService('initCurrentUserId');
    return typeof resolveOwner === 'function' ? await resolveOwner() : null;
  },
  read: signal => languageUsers().readUiLanguage(signal),
  initialize: (owner, language, signal) => languageUsers().initializeUiLanguage(owner, language, signal),
  write: (owner, language, revision, signal) => languageUsers().setUiLanguage(owner, language, revision, signal),
  isConflict: error => error instanceof ApiError && error.status === 409,
  isLanguage: isUiLanguage,
  status: status => {
    if (status === 'synced' && !languageSelectionFailed) {
      languageSyncWarning?.dismiss();
      languageSyncWarning = null;
    } else if (status === 'mismatch') {
      // Retrying a confirmed mismatch is an explicit choice to synchronize the
      // current UI value. A failed initial request remains create-only.
      retryMirrorInitialization = false;
      showLanguageSyncFailure();
    } else if (status === 'unsynced') {
      showLanguageSyncFailure();
    }
  },
});
window.addEventListener('tofu:language-change', event => {
  syncConversationDockAction();
  const detail = (event as CustomEvent<{ language?: unknown; source?: string }>).detail;
  if (detail?.source !== 'user' || !isUiLanguage(detail.language)) return;
  explicitLanguageChoice = true;
  retryMirrorInitialization = false;
  languageSelectionFailed = false;
  failedLanguageChoice = null;
  languageMirror.choose(detail.language);
});
window.addEventListener('tofu:language-change-failed', event => {
  const language = (event as CustomEvent<{ language?: unknown }>).detail?.language;
  languageSelectionFailed = true;
  failedLanguageChoice = isUiLanguage(language) ? language : null;
  showLanguageSyncFailure();
});
window.addEventListener('pagehide', event => {
  if (!(event as PageTransitionEvent).persisted) languageMirror.dispose();
});

/* The settings language picker (static/settings_panels/general.html) names
 * `_onLanguageChange('<code>')` in declarative data-tofu-action attributes.
 * Its owner is the i18n module — an import, not a section-owned top-level
 * function — so the generated runtime action table never carried it and the
 * interpreter refused every click ("Unknown action"), leaving the picker
 * dead since the inline-onclick migration. Register it eagerly here. */
registerAction('_onLanguageChange', (language) => _onLanguageChange(language));

installActionRegistry(resolveBinding);

installLegacyApiBindings();

window.dispatchEvent(new CustomEvent('tofu:modules-ready', {
  detail: { version: window.TofuModules.version },
}));

const preloadBackground = (): void => {
  window.TofuModules?.preloadBackground().catch((error: unknown) => {
    console.warn('[modules] background feature preload failed', error);
  });
};
const idleCallback = (window as Window & {
  requestIdleCallback?: (callback: () => void, options?: { timeout: number }) => number;
}).requestIdleCallback;
/** Idle-preload bounds: the requestIdleCallback timeout guarantees the
 * background owners start even on a continuously busy page; the fallback
 * delay applies where requestIdleCallback does not exist. */
const IDLE_PRELOAD_TIMEOUT_MS = 5000;
const IDLE_PRELOAD_FALLBACK_MS = 2000;
// Idle owners carry subscription/day notices. Routed UI features —
// including the update/timer utility panels — load through their explicit
// action or workspace intent instead of an unconditional idle download.
const loadDevicesPill = lazySingleton(() => import('./features/devices-pill'));
let devicesPillMounted = false;
let devicesPillMountInFlight: Promise<void> | null = null;
let classicIdleFeaturesMounted = false;
const mountDevicesPill = (): void => {
  if (devicesPillMounted || devicesPillMountInFlight) return;
  if (workspaceFromPath(workspacePath()) === 'world') {
    classicIdleFeaturesMounted = false;
    return;
  }
  const pending: Promise<void> = loadDevicesPill().then((module) => {
    if (devicesPillMountInFlight === pending) devicesPillMountInFlight = null;
    if (devicesPillMounted) return;
    if (workspaceFromPath(workspacePath()) === 'world') {
      classicIdleFeaturesMounted = false;
      return;
    }
    module.mountDevicesPill();
    devicesPillMounted = true;
  }).catch((error: unknown) => {
    if (devicesPillMountInFlight === pending) devicesPillMountInFlight = null;
    if (!devicesPillMounted) classicIdleFeaturesMounted = false;
    console.warn('[modules] devices pill load failed', error);
  });
  devicesPillMountInFlight = pending;
};
const mountClassicIdleFeatures = (): void => {
  if (classicIdleFeaturesMounted || devicesPillMountInFlight) return;
  if (workspaceFromPath(workspacePath()) === 'world') return;
  classicIdleFeaturesMounted = true;
  mountDevicesPill();
  const ensureBg = getRuntimeService('ensureBackgroundActivityRuntime');
  if (typeof ensureBg === 'function') void (ensureBg as () => Promise<unknown>)();
};
const preloadIdleFeatures = (): void => {
  preloadBackground();
  // `#/world` hides the classic sidebar (devices pill) and owns its own
  // shared `/api/v4/activity/background` reader. Defer classic-only idle
  // features until the user visits classic chat or another shell workspace.
  if (workspaceFromPath(workspacePath()) !== 'world') {
    mountClassicIdleFeatures();
  }
};
const WORKSPACE_PRELOAD_ENTRIES: Readonly<Record<string, string>> = {
  world: 'openWorld',
  devices: '_mountDevicesPage',
  resources: '_mountDevicesPage',
  knowledge: '_mountKnowledgePage',
  paper: 'togglePaperMode',
};
const installIntentFeaturePreload = (): void => {
  // Warm lazy feature JS+CSS chunks on explicit pointer hover so clicks
  // open panels immediately without blanket idle loading. Keyboard focus
  // is deliberately not an intent signal: Tab traversal would otherwise
  // download heavy chunks (e.g. Settings) for domains never opened; the
  // routed click path loads them on activation instead.
  const preloaded = new WeakSet<() => Promise<DomainModule>>();
  const warmFromTarget = (target: EventTarget | null): void => {
    if (!(target instanceof Element)) return;
    const trigger = target.closest('[data-workspace-link], [data-tofu-action]');
    if (!trigger) return;
    const workspace = trigger.getAttribute('data-workspace-link');
    let entry = workspace ? WORKSPACE_PRELOAD_ENTRIES[workspace] : undefined;
    if (!entry) {
      const action = trigger.getAttribute('data-tofu-action');
      if (action) {
        const match = /(?:^|;\s*)([A-Za-z_$][\w$]*)\s*\(/.exec(action);
        if (match && routedFeatureEntries.has(match[1])) entry = match[1];
      }
    }
    if (!entry) return;
    const loader = domainLoader(entry);
    if (preloaded.has(loader)) return;
    preloaded.add(loader);
    void loadFeatureModule(loader).catch(() => {});
  };
  let lastHoveredElement: Element | null = null;
  let lastTrigger: Element | null = null;
  document.addEventListener('pointerover', event => {
    const pointerEvent = event as PointerEvent;
    if (pointerEvent.pointerType === 'touch') return;
    const target = event.target;
    if (!(target instanceof Element) || target === lastHoveredElement) return;
    lastHoveredElement = target;
    if (lastTrigger && lastTrigger.contains(target)) return;
    const trigger = target.closest('[data-workspace-link], [data-tofu-action]');
    lastTrigger = trigger;
    if (trigger) warmFromTarget(trigger);
  }, { passive: true });
};
export function startApplication(): Promise<void> {
  if (shouldPrewarmMarkdownForCurrentPath()) {
    void prewarmMarkdownVendors();
  }
  let webInstallSeq = 0;
  let webInstallModule: Promise<typeof import('./web-install')> | null = null;
  const loadWebInstall = (): Promise<typeof import('./web-install')> => {
    if (!webInstallModule) {
      webInstallModule = import('./web-install').catch((error: unknown) => {
        webInstallModule = null;
        throw error;
      });
    }
    return webInstallModule;
  };
  window.addEventListener('beforeinstallprompt', (event) => {
    const seq = ++webInstallSeq;
    void loadWebInstall().then(
      (module) => { if (seq === webInstallSeq) module.captureWebInstallPrompt(event); },
      (error: unknown) => { console.warn('[modules] web-install load failed', error); },
    );
  });
  window.addEventListener('appinstalled', () => {
    const seq = ++webInstallSeq;
    void loadWebInstall().then(
      (module) => { if (seq === webInstallSeq) module.clearWebInstallPrompt(); },
      (error: unknown) => { console.warn('[modules] web-install load failed', error); },
    );
  });
  setRuntimeService('PageWakeCoordinator', getSharedPageWakeCoordinator());
  installPageVisibilityAnimationGuard(document);
  // Wire desktop browser session-expiry UX (outer gateway 401/403 + push 1008)
  // and read-only live surface provenance inspector for LLM/CDP debugging.
  const displayAuthExpiredBanner = (reason: string): void => {
    void import('./connectivity-banner-host').then(
      (module) => { module.showAuthExpiredBanner({ reason }); },
      (error: unknown) => {
        console.warn('[modules] connectivity banner host load failed; using inline fallback', error);
        showAuthExpiredBannerFallback();
        featureLoadRecovery.offerRecovery('connectivityBanner', error);
      },
    );
  };
  const resetOwnerIdentityOnAuthBoundary = (): void => {
    const reset = getRuntimeService('resetCurrentUserIdentity');
    if (typeof reset === 'function') {
      try { (reset as () => void)(); } catch { /* best effort */ }
    }
  };
  observeAuthExpired(({ status }) => {
    resetOwnerIdentityOnAuthBoundary();
    displayAuthExpiredBanner(`http-${status}`);
  });
  window.addEventListener('tofu:push-policy-refused', () => {
    resetOwnerIdentityOnAuthBoundary();
    displayAuthExpiredBanner('push-1008');
  });
  const getDiagnosticsSnapshot = () => {
    const cs = getComputedStyle(document.documentElement);
    const tokenNames = [
      '--bg-primary', '--surface-elevated', '--surface-panel',
      '--text-primary', '--text-secondary', '--accent', '--text-on-accent', '--border',
    ] as const;
    const tokens: Record<string, string> = {};
    for (const name of tokenNames) tokens[name] = cs.getPropertyValue(name).trim();
    const host = document.getElementById('tofu-connectivity-host');
    const connectivityBanners = host
      ? Array.from(host.querySelectorAll<HTMLElement>('.tofu-connectivity-banner')).map((el) => el.id || el.className)
      : [];
    const getLatency = getRuntimeService('pushGetLatency') as (() => unknown) | undefined;
    return {
      theme: document.documentElement.getAttribute('data-theme') || 'dark',
      lang: _i18nLang,
      workspace: workspacePath(),
      viewport: { width: window.innerWidth, height: window.innerHeight },
      tokens,
      connectivityBanners,
      push: typeof getLatency === 'function' ? getLatency() : null,
      surfaces: inspectSurfaceTree(),
    };
  };
  (window as Window & {
    __tofuInspect?: {
      inspectSurfaceTree: typeof inspectSurfaceTree;
      getDiagnosticsSnapshot: typeof getDiagnosticsSnapshot;
    };
  }).__tofuInspect = {
    inspectSurfaceTree,
    getDiagnosticsSnapshot,
  };
  return Promise.resolve(runtimeReady).then(() => {
    installIntentFeaturePreload();
    try {
      const savedDockW = Number(window.localStorage.getItem(DOCK_WIDTH_KEY));
      if (Number.isFinite(savedDockW) && savedDockW >= 280 && savedDockW <= 480) {
        document.documentElement.style.setProperty('--conv-dock-w', `${Math.round(savedDockW)}px`);
      }
    } catch { /* ignore */ }
    document.getElementById('convDockBackdrop')?.addEventListener('click', () => {
      if (convDockOpen) void setConversationDockOpen(false, true);
    });
    document.getElementById('attentionDrawerBackdrop')?.addEventListener('click', () => {
      if (attentionDrawerOpen) void setAttentionDrawerOpen(false);
    });
    document.addEventListener('keydown', (ev) => {
      if (ev.key === 'Escape' && attentionDrawerOpen && !document.querySelector('dialog[open]')) {
        ev.preventDefault();
        void setAttentionDrawerOpen(false);
        return;
      }
      if (ev.key === 'Escape' && convDockOpen && window.innerWidth < 1100 && !document.querySelector('dialog[open]')) {
        void setConversationDockOpen(false, true);
      }
    });
    sharedAttentionStore.connect();
    updateAttentionButtonUi();
    let initialDockOpen = false;
    if (workspaceFromPath(workspacePath()) === 'chat') {
      try {
        const pref = window.localStorage.getItem(DOCK_OPEN_KEY);
        if (pref === '1') initialDockOpen = true;
        else if (pref === null && window.innerWidth >= 1280) {
          initialDockOpen = true;
        }
      } catch { /* ignore */ }
    }
    if (initialDockOpen) {
      void setConversationDockOpen(true, false);
    }
    if (!explicitLanguageChoice) {
      retryMirrorInitialization = true;
      languageMirror.initialize(_i18nLang);
    }
    installWorkspaceNavigation(async page => {
      if (page === 'chat') {
        void prewarmMarkdownVendors();
        const exit = getFeatureBinding('exitPaperMode');
        if (typeof exit === 'function') (exit as () => void)();
        showWorkspace('chat');
        mountClassicIdleFeatures();
        const flushPresence = getRuntimeService('flushDeferredPresence');
        if (typeof flushPresence === 'function') (flushPresence as () => void)();
        const flushRestore = getRuntimeService('flushDeferredBootRestore');
        if (typeof flushRestore === 'function') (flushRestore as () => void)();
        const flushVoice = getRuntimeService('flushDeferredVoice');
        if (typeof flushVoice === 'function') (flushVoice as () => void)();
        if (isWelcomeVisible()) {
          mountStudioLaunchpad(document.getElementById('welcomeStudioLaunchpadHost'));
        }
        if (!convDockOpen) {
          try {
            const pref = window.localStorage.getItem(DOCK_OPEN_KEY);
            if (pref === '1' || (pref === null && window.innerWidth >= 1280)) {
              void setConversationDockOpen(true, false);
            }
          } catch { /* ignore */ }
        }
        return;
      }
      if (page !== 'world') {
        mountClassicIdleFeatures();
      }
      const name = page === 'world'
        ? 'openWorld'
        : page === 'devices'
          ? '_mountDevicesPage'
          : page === 'knowledge'
            ? '_mountKnowledgePage'
            : 'togglePaperMode';
      const markdownReady = page === 'paper' ? prewarmMarkdownVendors() : undefined;
      await loadDomain(name);
      if (workspaceFromPath(workspacePath()) !== page) return;
      if (markdownReady) {
        await markdownReady;
        if (workspaceFromPath(workspacePath()) !== page) return;
      }
      const open = getFeatureBinding(name);
      if (typeof open === 'function') await (open as () => unknown)();
      showWorkspace(page);
    }, error => console.warn('[workspace] navigation failed', error), page => {
      // HTTP/1 browser sockets are shared with scene assets and API requests.
      // The office reads its own sources and shows no transcript; chat resumes
      // from durable cursors.
      const turns = getRuntimeService('ConversationTurnStore') as TurnRuntime | undefined;
      turns?.setTransportSuspended(page === 'world');
    });
    window.dispatchEvent(new CustomEvent('tofu:app-ready', {
      detail: { version: window.TofuModules?.version },
    }));
    // Idle network work must not compete with localization or shell readiness.
    if (idleCallback) {
      idleCallback(preloadIdleFeatures, { timeout: IDLE_PRELOAD_TIMEOUT_MS });
    } else {
      globalThis.setTimeout(preloadIdleFeatures, IDLE_PRELOAD_FALLBACK_MS);
    }
    const pendingFeature = featureLoadRecovery.consumePendingFeature();
    if (pendingFeature && routedFeatureEntries.has(pendingFeature)) {
      // Replay the exact click path: the retained bridge stub owns routing and
      // stub identity, so invoke through the runtime service table.
      const entry = getRuntimeService(pendingFeature);
      if (typeof entry === 'function') {
        try {
          (entry as FeatureCallable)();
        } catch (error: unknown) {
          console.warn('[modules] pending feature resume failed', error);
        }
      }
    }
  });
}
