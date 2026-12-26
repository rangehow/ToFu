// @ts-check

// Temporary toolbar seam; delete with retained model action composition.
import { projectExternalRuntimeCatalog, projectModelPickerCatalog } from '../application-shell/model-picker/catalog';
import { createLazyModelPicker } from '../application-shell/model-picker/lazy';

// Temporary boot seam; remove when retained application initialization migrates.
import { installApplicationInteractions, installViewportHeightGuard } from '../application-shell/interactions';

// Lazy-loaded receipt/card presenters (zero first-paint cost until such a tool round renders).
const loadWorkUnitTrackerModule = () => loadLazyFeature(
  'workUnitTracker', () => import('../conversation/ui/work-unit/tracker'));
import { prefillWorkUnitComposer } from '../conversation/ui/work-unit/composer';
import { observeBackendUnavailable, observeStorageUnavailable, resolvePath as resolveWorkUnitResourceUrl } from '../api/transport';

// Temporary lexical port; remove with the retained finish-info renderer.
import { normalizeTokenUsage } from '../token-usage';
import { featureRegistry } from '../feature-registry';
/* Generated once during the classic-to-ESM migration. Vite owns this module. */
import { _applyI18n, _i18nLang, _onLanguageChange, clearFailedI18nDomains, setLanguage, t } from '../i18n';
import { iconHtml, statusDotIconHtml } from '../icons';
import { escapeHtml, raw, safeHtml } from '../html-safety';
import { createDialogServices } from '../lazy-dialog-controller';
import { offerFeatureLoadRecovery } from '../core/feature-load-recovery';
import { createSidebarSearchController } from '../sidebar-search-controller';
import { createBackendAvailabilityMonitor } from '../backend-availability-monitor';
import { createNetworkIndicator } from '../network-indicator';
import { createAvailabilityHealthProbeCoordinator } from '../availability-health-probe';
import { createFeatureFlagsLoader } from '../core/feature-flags-loader';
import { createModelPickerStartup } from '../features/model-catalog/model-picker-startup';
import { createMarkdownRenderer } from '../markdown';
import { createStorageAvailabilityMonitor } from '../storage-availability-monitor';
import { installRestartBundleReload } from '../features/settings/restart-bundle-reload';
import {
  createErrorEnvelopePresentation,
  distillFallbackDetail,
} from '../error-presentation';
import {
  errorEnvelopeFingerprint,
  isErrorEnvelope as isTypedErrorEnvelope,
  normalizeErrorEnvelope as normalizeTypedErrorEnvelope,
} from '../api/errors';
import { apiTransport as requiredApiTransport } from '../api/transport';
import { createEndpointRegistry } from '../api/endpoint-registry/index';
import { startWorkspaceBootstrap } from '../core/bootstrap-hydration';
import {
  CONVERSATION_SYNC_STREAM_POLICY,
  conversationSyncApi,
  decodeConversationInvalidation,
} from '../api/conversation-sync.generated';
import { createLifecycleScope } from '../lifecycle';
import {
  DEFAULT_ASYNC_POOL_CONCURRENCY,
  runWithConcurrency,
} from '../core/async-pool';
import { conversationConnectionHealth } from '../core/connection-health';
import {
  resolveBrowserIndexedDb,
  resolveBrowserLocalStorage,
} from '../core/browser-storage';
import {
  createLazyConversationMetadataCache,
} from '../core/conversation-metadata-cache-lazy';
import { HTTP_RESULT } from '../core/http-result';
import { createCurrentUserIdentityController } from '../core/current-user';
import { createConversationCatalogAvailability } from '../conversation/application/conversation-catalog-availability';
import {
  frameBelongsToOwner,
  narrowConvCatalogFrame,
  narrowFoldersChangedFrame,
} from '../core/frame-identity';
import {
  CHAT_EXCLUDED_CAPS_FALLBACK,
  createModelCapabilityTaxonomy,
} from '../core/model-capability-taxonomy';
import {
  createModelBrandResolver,
  detectModelBrand,
} from '../core/model-brand-detection';
import { lazyBrandIconHtml } from '../core/model-brand-icons-lazy';
import { createModelDisplayNames } from '../core/model-display-names';
import { createModelGroupPolicy } from '../core/model-group';
import { modelDisplayUnits } from '../core/model-display-fold';
import { createRecentModelsController } from '../core/recent-models';
import { createRoleAvatarIcons } from '../core/role-avatar-icons';
import { createBuildWatchController } from '../core/build-watch-controller';
import { toast as showUiToast } from '../ui';
import {
  NATIVE_BRIDGE_POLICY,
  createNativeVisibility,
} from '../core/native-bridge';
import { clientLogFlushBaseDelayMs, createClientLogFlushScheduler } from '../core/client-log-flush-scheduler';
import { TRANSLATION_CLAIMS } from '../core/translation-claim-registry';
import {
  buildTurnSubmissionExtra,
  rebindTurnInputContext,
  resumeCtxInputUpdate,
} from '../core/turn-command';
import { createConversationTurnRuntime } from '../core/turn-runtime';
import { createTurnMountTracker } from '../conversation/application/turn-mount-tracker';
import { createConversationRefresh } from '../conversation/application/conversation-refresh';
import { createConversationWakeRecovery } from '../conversation/application/conversation-wake-recovery';
import { createSendPreparationOverlayController } from '../conversation/application/send-preparation-overlay';
import { configuredFallbackPhaseOffer } from '../conversation/presentation/live-phase';

import { createComposerTranslationStatus } from '../conversation/application/composer-translation-status';

import { createProjectConversationNavigation } from '../features/project-conversation-navigation';


/* Direct section imports share the shell's offer to recover failed assets. */
let _triggerBuildManifestCheck = null;
const loadLazyFeature = (feature, load) => load().catch(error => {
  offerFeatureLoadRecovery(feature, error);
  _triggerBuildManifestCheck?.();
  throw error;
});

// Temporary presence adapter: remove with the retained presence projection.
const openProjectCoordinationWorkspace = (ports) => loadLazyFeature(
  'openProjectCoordination', () => import('../features/project-coordination'))
  .then(module => module.openProjectCoordination(ports));
// The task board's 历史任务 drawer loads with its styles when it first opens.
const openCoordinatorTaskHistory = (ports) => loadLazyFeature(
  'openCoordinatorTaskHistory', () => import('../features/coordinator-task-history'))
  .then(module => module.openCoordinatorTaskHistory(ports));
import {
  conversationFullIdById as queryConversationFullIdById,
  conversationTitleById as queryConversationTitleById,
  resolveConversationAutoTranslate,
} from '../conversation/application/conversation-catalog-queries';
import {
  createConversationCatalogReconciler,
} from '../conversation/application/conversation-catalog-reconciliation';
import {
  createConversationCatalogLoader,
} from '../conversation/application/conversation-catalog-loader';
import {
  buildConversationSettingsSnapshot,
  createConversationSettingsResolution,
} from '../conversation/application/conversation-settings-resolution';
import { createConversationCatalogRevisionGate } from '../conversation/application/conversation-catalog-revision-gate';

import { createFolderPresetMutations, folderPresetWorkspace } from '../conversation/application/folder-presets';

import { createDesktopControl } from '../conversation/ui/desktop-control';
import { holdComposerModelNotice, renderComposerModelNotice } from '../conversation/ui/composer-model-notice';

// Temporary shell badge port; remove with the retained new-chat presentation.
import { paintNewChatFolderBadges } from '../conversation/ui/new-chat-folder-badges';
import { paintOptionalProjectAttachment } from '../conversation/ui/optional-project-attachment';
import { createConversationSurfaceControllerCore } from '../conversation/application/conversation-surface-controller-core';
import { createConversationSurfaceDesignCore } from '../conversation/ui/surface-design-core';
import { createConversationSurfaceEngine } from '../conversation/ui/surface-engine';
import { createAnimationFrameScheduler, createCoalescedRender } from '../conversation/ui/animation-frame-scheduler';
import { entityRecordValues, entityRecordKeys, isPublishedEntityRecord } from '../core/entity-record';
import { createConversationStartup } from '../conversation/application/conversation-startup';
const loadPendingResumeModule = () => import('../conversation/application/pending-resume');
const loadLaterTurnsDiscardModule = () => import('../conversation/application/later-turns-discard');
let _loadedLaterTurnsDiscard = null;
async function ensureLaterTurnsDiscardModule() {
  if (!_loadedLaterTurnsDiscard) _loadedLaterTurnsDiscard = await loadLaterTurnsDiscardModule();
  return _loadedLaterTurnsDiscard;
}
async function reviewLaterTurnsDiscard(...args) {
  const mod = await ensureLaterTurnsDiscardModule();
  return mod.reviewLaterTurnsDiscard(...args);
}
function laterTurnsDiscardCommandId(...args) {
  return _loadedLaterTurnsDiscard?.laterTurnsDiscardCommandId?.(...args) ?? createTurnCommandId();
}
async function laterTurnsRefusal(...args) {
  const mod = await ensureLaterTurnsDiscardModule();
  return mod.laterTurnsRefusal(...args);
}
async function pickPendingResumeTurn(...args) {
  const mod = await loadPendingResumeModule();
  return mod.pickPendingResumeTurn(...args);
}
import { createConversationProjectController, captureConversationProject, captureProjectStatus, projectStatusMatchesWorkspace, noteConversationProjectChoice, protectHydratingProjectSettings, withProjectHydration } from '../conversation/application/conversation-project';
import { effectiveThinkingDepth, projectReasoningControl, THINKING_DEPTH_LABELS } from '../features/thinking-depth-policy';

import { createConversationModelController, captureComposerModel, commitComposerModel } from '../conversation/application/conversation-model';
import { createBranchComposerSession } from '../conversation/application/branch-composer';
import {
  agentModeFlags,
  normalizeAgentMode,
  normalizeConversationInteractionModes,
  resolveAgentMode,
} from '../conversation/application/agent-mode';
import {
  activeConversationAttemptIds,
  activeMainConversationAttemptId,
  conversationCompactionArchiveIds,
  conversationHasActor,
  latestConversationTurn,
  orderedConversationTurns,
} from '../conversation/application/conversation-read-model';
import { createTransientTurnOverlay } from '../conversation/application/transient-turn-overlay';
import { createTransientStatusTurn } from '../conversation/application/transient-status-turn';
import {
  createOptimisticTurnPair,
  withOptimisticAssistantPreparation,
} from '../conversation/application/optimistic-user-turn';
import { createHumanGuidancePresentationStore } from '../conversation/application/human-guidance-presentation';


import { createTurnCommandId } from '../core/turn-command';
import {
  createLazyClassicConversationRenderers,
} from '../conversation/ui/classic-conversation-renderers-lazy';
import { isBootSendBlocked, setBootSendBlocked, subscribeBootReadiness } from '../boot-readiness';
import { updateComposerSendControls } from '../conversation/ui/composer-send-controls';
let _loadedTurnInlineEditor = null;
async function openTurnInlineEditor(options) {
  if (!_loadedTurnInlineEditor) {
    _loadedTurnInlineEditor = await loadLazyFeature('turn-inline-editor', () => import('../conversation/ui/turn-inline-editor'));
  }
  return _loadedTurnInlineEditor.openTurnInlineEditor(options);
}
function reconcileTurnInlineEditors() {
  _loadedTurnInlineEditor?.reconcileTurnInlineEditors?.();
}

import { presentConversationActivity } from '../conversation/presentation/conversation-activity';
import { createConversationReviewTracker, isReviewedReply } from '../conversation-review';
import { isBatchExecutionGateway } from '../conversation/presentation/execution-gateway';
import {
  renderInlineMarkdown,
} from '../conversation/presentation/turn-provenance-inline';
import {
  resolveTurnServingRoute,

  presentTurnReasoningMapping,
} from '../conversation/presentation/turn-serving-route';
import { presentTurnExecutionTiming } from '../conversation/presentation/turn-finish';
import { summarizeTurnVerification } from '../conversation/presentation/turn-verification-receipt';
import {
  conversationDisplayTitle,
  conversationTimestampLabels,
  stripNoTranslateTags,
} from '../conversation/presentation/shell-localization';
import { mountFolderConfigControls, installFolderConfigInteractions } from '../conversation/ui/folder-config-control';
import {
  createSendStartupLease, createComposerSubmissionGate, awaitSendPreparation, retryTransientSendStartup,
} from '../core/send-startup';
import { sendFailureToastDetail } from '../conversation/presentation/send-failure-message';
import {
  canEnsureHljsLanguage, ensureHljsLanguage, ensureMarkdownVendors, getLoadedDOMPurify, getLoadedMarked, highlightCodeInWorker, hljs, loadHtml2Canvas, loadKatex,
} from '../vendor-runtime';
// The retained service registry is infrastructure, not a feature initialized
// in manifest order. Declare it before any eager composition so adding a new
// publisher can never create an import-time temporal-dead-zone failure.
const runtimeScope = Object.create(null);
runtimeScope.t = t;

// Settings publishes the typed owner after its static presenter import has
// evaluated. Resolve it on click rather than capturing an unavailable service.
runtimeScope.getManualMatrixProbe = () => runtimeScope.manualMatrixProbe;
runtimeScope.ensureMarkdownVendors = ensureMarkdownVendors;
// Temporary lexical names consumed by retained sections. The typed icon owner
// remains module-private; only `Icon` is injected into declared lazy features.
const Icon = iconHtml;
const _conversationDisplayTitle = (title, localizedDefaultTitle) =>
  conversationDisplayTitle(title, localizedDefaultTitle, t);
const _tpInlineMd = renderInlineMarkdown;
let _turnProvenancePorts = null;
let _turnProvenancePortsPromise = null;
function _loadTurnProvenancePorts() {
  if (_turnProvenancePorts) return Promise.resolve(_turnProvenancePorts);
  if (!_turnProvenancePortsPromise) {
    _turnProvenancePortsPromise = loadLazyFeature(
      'turn-provenance',
      () => import('../conversation/presentation/turn-provenance'),
    ).then(({ createTurnProvenanceRendererPorts }) => {
      _turnProvenancePorts = createTurnProvenanceRendererPorts({
        translate: t,
        iconHtml,
      });
      return _turnProvenancePorts;
    }).catch((error) => {
      _turnProvenancePortsPromise = null;
      throw error;
    });
  }
  return _turnProvenancePortsPromise;
}
const humanGuidancePresentationState =
  createHumanGuidancePresentationStore();
const humanGuidancePresentation = Object.freeze({
  read: (conversationId, guidanceId) =>
    humanGuidancePresentationState.read(conversationId, guidanceId),
  patch(conversationId, guidanceId, patch) {
    const next = humanGuidancePresentationState.patch(
      conversationId,
      guidanceId,
      patch || {},
    );
    runtimeScope.requestAuthoritativeConversationRender?.(
      conversationId,
      { forceScroll: false },
    );
    return next;
  },
  decorate: (conversationId, round) =>
    humanGuidancePresentationState.decorate(conversationId, round),
  clearConversation: (conversationId) =>
    humanGuidancePresentationState.clearConversation(conversationId),
});
/* A non-blocking question is answered by an ordinary quoted chat message.
 * It leaves at once only from an idle ordinary composer; otherwise the
 * quote and answer join the user's unsent draft and wait for them. */
async function replyToGuidanceInChat({ conversationId, quote, responseText }) {
  const conversation = typeof getActiveConv === 'function'
    ? getActiveConv()
    : null;
  const input = document.getElementById('userInput');
  if (
    !conversation
    || conversation.id !== conversationId
    || !input
    || typeof _addReplyQuote !== 'function'
    || typeof getPendingReplyQuotes !== 'function'
    || typeof sendMessage !== 'function'
  ) {
    throw new Error('Conversation is not active.');
  }
  const pendingQuotes = () => getPendingReplyQuotes() || [];
  const composerEmpty = !input.value.trim()
    && (typeof pendingImages === 'undefined' || pendingImages.length === 0)
    && (typeof pendingPdfTexts === 'undefined' || pendingPdfTexts.length === 0)
    && (typeof pendingVideos === 'undefined' || pendingVideos.length === 0)
    && pendingQuotes().length === 0
    && !(typeof getPendingConvRefs === 'function'
      && (getPendingConvRefs() || []).length > 0)
    // Branch and image-generation composers would reroute the answer.
    && !(typeof isBranchModeActive === 'function' && isBranchModeActive())
    && !(typeof imageGenMode !== 'undefined' && imageGenMode);
  _addReplyQuote(quote);
  const announceInput = () => {
    input.dispatchEvent(new Event('input', { bubbles: true }));
  };
  if (composerEmpty) {
    input.value = responseText;
    announceInput();
    await sendMessage();
    /* An accepted send consumes the composer draft; a cancelled delivery
     * choice or a failed send leaves the quoted answer drafted. */
    const drafted = quote
      ? pendingQuotes().includes(quote)
      : input.value.trim() === responseText.trim();
    if (!drafted) return 'sent';
    input.focus();
    return 'drafted';
  }
  input.value = input.value.trim()
    ? `${input.value}\n\n${responseText}`
    : responseText;
  announceInput();
  input.focus();
  return 'drafted';
}
let _humanGuidanceActions = null;
let _humanGuidanceActionsPromise = null;
function ensureHumanGuidanceActions() {
  if (_humanGuidanceActions) return Promise.resolve(_humanGuidanceActions);
  if (!_humanGuidanceActionsPromise) {
    _humanGuidanceActionsPromise = loadLazyFeature(
      'human-guidance-actions',
      () => import('../conversation/ui/human-guidance-actions'),
    ).then((mod) => {
      _humanGuidanceActions = mod.createHumanGuidanceActions({
        translate: t,
        activeConversation: () => {
          const conversation = typeof getActiveConv === 'function'
            ? getActiveConv()
            : null;
          const conversationId = typeof conversation?.id === 'string'
            ? conversation.id
            : '';
          return conversationId
            ? {
              conversationId,
              autoTranslate: typeof convAutoTranslate === 'function'
                ? Boolean(convAutoTranslate(conversation))
                : false,
            }
            : null;
        },
        translateResponse: (source) =>
          _callTranslateAPI(source, 'English', 'Chinese'),
        submitResponse: ({ conversationId, guidanceId, responseText }) =>
          Api.chat.humanResponse(guidanceId, responseText, conversationId),
        submitLateAnswer: ({ conversationId, turnId, responseText }) => {
          const conversation = typeof getActiveConv === 'function'
            ? getActiveConv()
            : null;
          if (
            !conversation
            || conversation.id !== conversationId
            || typeof runtimeScope.answerHumanGuidanceLate !== 'function'
          ) {
            return Promise.reject(new Error('Conversation is not active.'));
          }
          return runtimeScope.answerHumanGuidanceLate(
            conversation,
            turnId,
            responseText,
          );
        },
        replyInChat: (request) => replyToGuidanceInChat(request),
        markSubmitted: (conversationId, guidanceId, originalResponse) => {
          humanGuidancePresentation.patch(
            conversationId,
            guidanceId,
            { submittedResponse: originalResponse },
          );
        },
        requestExpiredRender: (conversationId) => {
          runtimeScope.requestAuthoritativeConversationRender?.(
            conversationId,
            { force: true, forceScroll: false },
          );
        },
        renderConversationList: () => {
          if (typeof renderConversationList === 'function') {
            renderConversationList();
          }
        },
        showToast: (message, kind) => {
          if (typeof showToast === 'function') showToast(message, kind);
        },
        log: (level, message) => {
          if (typeof debugLog === 'function') debugLog(message, level);
        },
        schedule: (callback, delayMs) => window.setTimeout(callback, delayMs),
      });
      return _humanGuidanceActions;
    }).catch((error) => {
      _humanGuidanceActionsPromise = null;
      throw error;
    });
  }
  return _humanGuidanceActionsPromise;
}
function submitHumanGuidanceChoice(element) {
  return ensureHumanGuidanceActions().then((actions) => actions.submitChoice(element));
}

function submitHumanGuidanceFreeText(element) {
  return ensureHumanGuidanceActions().then((actions) => actions.submitFreeText(element));
}

function selectBatchChoice(element) {
  return ensureHumanGuidanceActions().then((actions) => actions.selectBatchChoice(element));
}

function submitBatchAnswers(element) {
  return ensureHumanGuidanceActions().then((actions) => actions.submitBatch(element));
}

// Retained media-URL normalizer for injection receipts (kept in _prelude.js to preserve API inventory ownership).
const _resolveInjectionMediaUrl = (url) => (url.startsWith('/') ? apiUrl(url) : url);

let _imageViewerActions = null;
let _imageViewerActionsPromise = null;
function _ensureImageViewerActions() {
  if (_imageViewerActions) return Promise.resolve(_imageViewerActions);
  if (!_imageViewerActionsPromise) {
    _imageViewerActionsPromise = loadLazyFeature(
      'imageViewerActions', () => import('../image-viewer-actions'),
    ).then(({ createImageViewerActionsController }) => {
      _imageViewerActions = createImageViewerActionsController({ document });
      return _imageViewerActions;
    }).catch((error) => {
      _imageViewerActionsPromise = null;
      throw error;
    });
  }
  return _imageViewerActionsPromise;
}
const retainedCompositionLifecycle = createLifecycleScope();

const composerTranslationStatus = createComposerTranslationStatus({
  document, activeConversationId: () => activeConvId,
  now: () => performance.now(), label: key => t(key),
});
retainedCompositionLifecycle.add(() => composerTranslationStatus.destroy());
let _composerOptionsSheetImpl = null;
let _composerOptionsSheetPromise = null;
const composerOptionsSheet = Object.freeze({
  toggle() {
    if (_composerOptionsSheetImpl) { _composerOptionsSheetImpl.toggle(); return; }
    if (!_composerOptionsSheetPromise) {
      _composerOptionsSheetPromise = loadLazyFeature(
        'composerOptionsSheet', () => import('../composer-options-sheet'),
      ).then(({ createComposerOptionsSheet }) => {
        _composerOptionsSheetImpl = createComposerOptionsSheet({
          document, refresh: () => refreshMobileSheetOnOpen(), label: () => t('toolbar.moreOptionsTooltip'),
        });
        return _composerOptionsSheetImpl;
      }).catch((error) => {
        _composerOptionsSheetPromise = null;
        throw error;
      });
    }
    void _composerOptionsSheetPromise.then((sheet) => sheet.toggle()).catch(() => {});
  },
  close() {
    _composerOptionsSheetImpl?.close();
  },
  destroy() {
    _composerOptionsSheetImpl?.destroy();
  },
});
retainedCompositionLifecycle.add(() => composerOptionsSheet.destroy());
retainedCompositionLifecycle.add(() => _imageViewerActions?.destroy());
retainedCompositionLifecycle.add(() => _humanGuidanceActions?.destroy());
let buildUpdateNotice = null;
function _resolveViteManifestUrl() {
  const el = document.querySelector(
    'script[src*="/static/vite/assets/main-"], script[src^="static/vite/assets/main-"]',
  );
  const src = el ? (el.getAttribute('src') || '') : '';
  if (src) {
    const clean = src.split(/[?#]/)[0];
    const replaced = clean.replace(/\/assets\/main-[^/]+\.js$/, '/manifest.json');
    if (replaced !== clean) return replaced;
  }
  return '/static/vite/manifest.json';
}
const buildWatchController = createBuildWatchController({
  subscribeBuildId: (listener) => (
    typeof pushOnBuildId === 'function' ? pushOnBuildId(listener) : () => {}
  ),
  loadedBuildId: () => (
    typeof _loadedBuildId === 'function' ? _loadedBuildId() : null
  ),
  subscribeManifestCheck: (listener) => {
    const cleanups = [];
    if (typeof pushOnReconnect === 'function') {
      cleanups.push(pushOnReconnect(listener));
    }
    const onVisible = () => {
      const hidden = (typeof document !== 'undefined' && !!document.hidden)
        || runtimeScope.nativeVisibility?.isHidden?.() === true;
      if (!hidden) listener();
    };
    if (runtimeScope.PageWakeCoordinator?.subscribe) {
      cleanups.push(runtimeScope.PageWakeCoordinator.subscribe(onVisible));
    } else if (typeof document !== 'undefined' && document.addEventListener) {
      document.addEventListener('visibilitychange', onVisible);
      cleanups.push(() => document.removeEventListener('visibilitychange', onVisible));
    }
    return () => {
      for (const cleanup of cleanups) {
        try { cleanup?.(); } catch (_) {}
      }
    };
  },
  fetchManifest: async (signal) => {
    const manifestUrl = _resolveViteManifestUrl();
    try {
      const head = await fetch(manifestUrl, {
        method: 'HEAD',
        cache: 'no-store',
        credentials: 'same-origin',
        signal,
      });
      if (head.ok) {
        const etag = head.headers?.get?.('etag') ?? null;
        if (etag && etag.trim()) return { etag };
      }
    } catch (error) {
      if (signal?.aborted) throw error;
    }
    const response = await fetch(manifestUrl, {
      cache: 'no-store',
      credentials: 'same-origin',
      signal,
    });
    if (!response.ok) return null;
    const etag = response.headers?.get?.('etag') ?? null;
    const body = await response.text();
    return { etag, body };
  },
  showUpdateNotice: (buildId) => {
    buildUpdateNotice?.dismiss();
    buildUpdateNotice = buildId ? showUiToast(t('buildWatch.title'), {
      duration: 0,
      action: { label: t('boot.reload'), onClick: () => window.location.reload() },
    }) : null;
  },
  onError: (error) => console.debug(
    '[BuildWatch] lifecycle error:', error?.message || error,
  ),
});
_triggerBuildManifestCheck = () => { void buildWatchController.checkManifest(); };
retainedCompositionLifecycle.add(() => {
  _triggerBuildManifestCheck = null;
  buildWatchController.destroy();
  buildUpdateNotice?.dismiss();
});
/* Page teardown waits for a non-persisted pagehide. beforeunload also fires
 * for navigations that never unload (a cancelled leave prompt, a link that
 * answers with a download); destroying there left a live page whose dialogs
 * resolved as dismissed and whose sidebar/composer listeners were gone. A
 * persisted pagehide enters the back/forward cache and may be shown again. */
retainedCompositionLifecycle.listen(window, 'pagehide', (event) => {
  if (!event.persisted) retainedCompositionLifecycle.destroy();
});

const appDialogController = createDialogServices({
  document,
  schedule: {
    setTimeout: (callback, delayMs) => window.setTimeout(callback, delayMs),
    clearTimeout: (handle) => window.clearTimeout(handle),
    setInterval: (callback, delayMs) => window.setInterval(callback, delayMs),
    clearInterval: (handle) => window.clearInterval(handle),
    requestAnimationFrame: (callback) => window.requestAnimationFrame(callback),
    cancelAnimationFrame: (handle) => window.cancelAnimationFrame(handle),
  },
  copy: {
    confirm: () => t('dialog.confirm'),
    cancel: () => t('dialog.cancel'),
    ok: () => t('dialog.ok'),
  },
  log: console,
});
retainedCompositionLifecycle.add(() => appDialogController.destroy());
const showConfirm = appDialogController.showConfirm;
const showAlert = appDialogController.showAlert;
const showPrompt = appDialogController.showPrompt;
const showChoice = appDialogController.showChoice;

const backendAvailabilitySchedule = Object.freeze({
  now: () => Date.now(),
  setTimeout: (callback, delayMs) => window.setTimeout(callback, delayMs),
  clearTimeout: (handle) => window.clearTimeout(handle),
  setInterval: (callback, delayMs) => window.setInterval(callback, delayMs),
  clearInterval: (handle) => window.clearInterval(handle),
});
const availabilityHealthProbe = createAvailabilityHealthProbeCoordinator({
  request: (timeoutMs) => Api.health.check({
    signal: AbortSignal.timeout(timeoutMs),
  }),
  schedule: backendAvailabilitySchedule,
});

// Android native shell bridge: a WebView keeps document.visibilityState
// 'visible' while the app is backgrounded, so the shell's
// tofu:native-visibility flips are the only background signal. Fold them
// into one effective-hidden predicate every budget layer below shares.
const nativeVisibility = createNativeVisibility({
  subscribeNativeVisibility: (listener) => {
    document.addEventListener(NATIVE_BRIDGE_POLICY.visibilityEvent, (event) => {
      listener(
        /** @type {CustomEvent|undefined} */ (event)?.detail?.hidden === true,
      );
    });
  },
  documentHidden: () => document.hidden === true,
  native: {
    get requestReauth() {
      return /** @type {any} */ (window).TofuNative?.requestReauth;
    },
  },
  onError: (error) => console.warn('[native-bridge]', error),
});
// Re-run every visibilitychange consumer on a shell flip: layers that read
// the effective predicate suspend/resume correctly; layers still reading
// document.visibilityState directly observe exactly what they see today.
nativeVisibility.subscribe(() => {
  try {
    document.dispatchEvent(new Event('visibilitychange'));
  } catch (error) {
    console.warn('[native-bridge] visibilitychange relay failed:', error);
  }
});
window.__tofuEffectiveHidden = () => nativeVisibility.isEffectivelyHidden();
// A verified restart changes the main bundle, which only a navigation can
// load. This owner refuses while the composer owns a draft/attachment (or the
// tab is hidden), so the explicit reload offer remains the fallback.
const restartBundleReload = installRestartBundleReload({
  hasComposerDraft: () => (
    typeof _hasProjectComposerDraft === 'function'
      ? _hasProjectComposerDraft()
      : true
  ),
  isVisible: () => !nativeVisibility.isEffectivelyHidden(),
  readValue: (key) => window.sessionStorage.getItem(key),
  writeValue: (key, value) => window.sessionStorage.setItem(key, value),
  reload: () => window.location.reload(),
  log: console,
});
window.__tofuRestartBundleReload = (bootId) => restartBundleReload.maybeReload(bootId);
const backendAvailabilityMonitor = createBackendAvailabilityMonitor({
  document,
  browserEvents: window,
  schedule: backendAvailabilitySchedule,
  log: console,
  offlineIconHtml: () => iconHtml('bot', 18),
  isVisible: () => !nativeVisibility.isEffectivelyHidden(),
  isNetworkOnline: () => navigator.onLine !== false,
  probeHealth: availabilityHealthProbe.probe,
  subscribePushReading: (listener) => (
    typeof pushOnLatency === 'function' ? pushOnLatency(listener) : undefined
  ),
  subscribePushReconnect: (listener) => (
    typeof pushOnReconnect === 'function' ? pushOnReconnect(listener) : undefined
  ),
  nudgePushConnection: () => (
    typeof pushConnect === 'function' ? pushConnect() : undefined
  ),
  probeStuckStreams: (reason) => (
    typeof _probeAllStuckStreamsOnWake === 'function'
      ? _probeAllStuckStreamsOnWake(reason)
      : undefined
  ),
  recoverOfflineConversations: (reason) => (
    typeof _recoverOfflineConversations === 'function'
      ? _recoverOfflineConversations(reason)
      : undefined
  ),
  revalidateOnResume: (reason) => (
    typeof _revalidateOnResume === 'function'
      ? _revalidateOnResume(reason)
      : undefined
  ),
  notifyRecovery: ({ title, description, durationMs }) => (
    typeof showToast === 'function'
      ? showToast('✅', title, description, durationMs)
      : undefined
  ),
  copy: {
    backendOfflineTitle: () => t('conn.backendOfflineTitle'),
    backendOfflineDescription: (retrySeconds) => t(
      'conn.backendOfflineDesc', { n: retrySeconds },
    ),
    networkOfflineTitle: () => t('conn.networkOfflineTitle'),
    networkOfflineDescription: () => t('conn.networkOfflineDesc'),
    offlineElapsed: (duration) => t(
      'conn.backendOfflineElapsed', { t: duration },
    ),
    retryNow: () => t('conn.backendRetryNow'),
    reloadPage: () => t('conn.reloadPage'),
    snooze: () => t('conn.backendSnooze'),
    restoredTitle: () => t('conn.backendRestored'),
    restoredDescription: () => t('conn.backendRestoredDesc'),
    backendTitlePrefix: () => t('conn.backendOfflineTitlePrefix'),
    networkTitlePrefix: () => t('conn.networkOfflineTitlePrefix'),
  },
});
// The update dialog is demand-loaded in the utility-panels chunk. Publish one
// narrow lifecycle bridge instead of letting that chunk reach across module
// scope to the typed monitor or duplicate its liveness state.
const backendAvailabilityRestartScope = Object.freeze({
  begin: () => {
    backendAvailabilityMonitor.beginPlannedInterruption();
  },
  // The old process keeps serving (and accepting sends) for the whole
  // preparation window. Close the send gate only when the cutover actually
  // removes it.
  cutover: () => setBootSendBlocked('restart', true),
  end: (backendReachable) => {
    setBootSendBlocked('restart', false);
    backendAvailabilityMonitor.endPlannedInterruption(backendReachable);
  },
});
retainedCompositionLifecycle.add(subscribeBootReadiness(() => updateSendButton()));
let _lastBackendAvailabilityPhase = backendAvailabilityMonitor.snapshot().phase;
retainedCompositionLifecycle.add(backendAvailabilityMonitor.subscribe((phase) => {
  const recovered = _lastBackendAvailabilityPhase !== 'online' && phase === 'online';
  _lastBackendAvailabilityPhase = phase;
  if (recovered && clearFailedI18nDomains()) {
    _applyI18n();
  }
}));
const storageAvailabilityMonitor = createStorageAvailabilityMonitor({
  document,
  schedule: backendAvailabilitySchedule,
  log: console,
  warningIconHtml: () => iconHtml('alertTriangle', 18),
  isVisible: () => !nativeVisibility.isEffectivelyHidden(),
  probeHealth: availabilityHealthProbe.probe,
  // The cold-start boot splash owns the not-ready window with per-phase
  // progress; the banner defers to it and re-arms for post-ready blips.
  isSuppressed: () => (
    /** @type {any} */ (window).__tofuBootSplash?.isActive?.() === true
  ),
  copy: {
    unavailableTitle: () => t('conn.storageUnavailableTitle'),
    unavailableDescription: () => t('conn.storageUnavailableDesc'),
    unavailableSince: (epochMs) => t(
      'conn.storageUnavailableSince', { t: new Date(epochMs).toLocaleTimeString() },
    ),
    restartRequired: () => t('conn.storageRestartRequired'),
    dismiss: () => t('conn.dismiss'),
  },
});
// A fence that begins after startup is first seen as a failed 503 request.
// Surface the warning immediately (do not wait on liveness-only /api/health
// which always returns ready:true while avoiding blocking on a fenced RPC).
observeStorageUnavailable(() => { storageAvailabilityMonitor.reportUnavailable(); });
retainedCompositionLifecycle.add(() => observeStorageUnavailable(null));
// Confirmed-offline verdict gates the shared transport: while the monitor
// owns its single health-probe loop, other callers fail fast locally instead
// of each minting a browser connection-refused line. The monitor's recovery
// callbacks refire the revalidation reads on reconnect.
observeBackendUnavailable(
  () => backendAvailabilityMonitor.snapshot().phase === 'offline',
);
retainedCompositionLifecycle.add(() => observeBackendUnavailable(null));
retainedCompositionLifecycle.add(() => backendAvailabilityMonitor.destroy());
retainedCompositionLifecycle.add(() => storageAvailabilityMonitor.destroy());

/** @param {unknown} source */
function _openImageFullscreen(source) {
  const src = String(source ?? '');
  if (_imageViewerActions) { _imageViewerActions.openImageFullscreen(src); return; }
  void _ensureImageViewerActions().then((ctrl) => ctrl.openImageFullscreen(src)).catch(() => {});
}

/** @param {Element|null} button */
function _downloadGenImage(button) {
  if (_imageViewerActions) { _imageViewerActions.downloadGeneratedImage(button); return; }
  void _ensureImageViewerActions().then((ctrl) => ctrl.downloadGeneratedImage(button)).catch(() => {});
}

const sendPreparationOverlay = createSendPreparationOverlayController({
  getActiveConversation: () => (
    typeof getActiveConv === 'function' ? getActiveConv() : null
  ),
  findConversation: (conversationId) => (
    typeof conversations === 'undefined'
      ? null
      : conversations.find((item) => item?.id === conversationId)
  ),
  resolveTransientTurns: () => runtimeScope.ConversationTransientTurns,
  translateTranslatingLabel: () => t('sidebar.translating'),
  scrollToLatest: () => {
    const container = document.getElementById('chatContainer');
    if (container) container.scrollTop = container.scrollHeight;
  },
});

/** @param {string} [label] */
function _renderTranslatingBubble(label) {
  sendPreparationOverlay.show(label);
}

/** @param {string} [conversationId] */
function _removeTranslatingBubble(conversationId) {
  sendPreparationOverlay.remove(conversationId);
}

let _preferenceActionsPromise = null;
function _getPreferenceActionsController() {
  if (!_preferenceActionsPromise) {
    _preferenceActionsPromise = loadLazyFeature(
      'preferenceActions', () => import('../features/memory/preference-actions'),
    ).then(({ createPreferenceActionsController }) => createPreferenceActionsController({
      resolvePendingPreference: async (pendingId, accept) => {
        await Api.profile.resolvePending(pendingId, accept);
      },
      undoContextChange: async (changeId) => {
        await Api.userContext.undo(changeId);
      },
      translate: (key) => t(key),
      iconHtml: (name, size) => Icon(name, size),
      reportResolveFailure: (error) => {
        console.warn('[resolvePreference] failed', error);
        if (typeof showToast === 'function') {
          showToast('⚠️', 'Error', String(error), 4000);
        }
      },
      reportUndoFailure: (error) => {
        const detail = error && typeof error === 'object' && 'message' in error
          ? error.message : error;
        if (typeof showToast === 'function') {
          showToast('⚠️', t('context.undoFailed'), String(detail), 4000);
        }
      },
    })).catch((error) => {
      _preferenceActionsPromise = null;
      throw error;
    });
  }
  return _preferenceActionsPromise;
}

/** @param {Element|null} button @param {string} pendingId @param {boolean} accept */
async function resolvePreference(button, pendingId, accept) {
  const controller = await _getPreferenceActionsController();
  await controller.resolvePreference(button, pendingId, Boolean(accept));
}

/** @param {HTMLButtonElement|null} button @param {string} changeId */
async function undoContextChange(button, changeId) {
  const controller = await _getPreferenceActionsController();
  await controller.undoContextChange(button, changeId);
}

/** @param {any} conversation */
function convAutoTranslate(conversation) {
  return resolveConversationAutoTranslate(
    conversation,
    typeof autoTranslate === 'undefined' ? undefined : autoTranslate,
  );
}

/** @param {unknown} conversationId */
function convTitleById(conversationId) {
  return queryConversationTitleById(
    conversations,
    conversationId,
    t('toast.untitledConv'),
  );
}

/** @param {unknown} conversationId */
function convFullIdById(conversationId) {
  return queryConversationFullIdById(conversations, conversationId);
}
// Catalog mutation remains page-local metadata. This typed owner orders the
// live array, publishes only a wake hint, and bounds sidebar frame requests.
const reconcileConversationCatalogMetadata = createConversationCatalogReconciler({
  readConversations: () => conversations,
  isConversationBusy: convIsBusy,
  compareConversations: _convSorter,
  publishCatalogInvalidation: (conversationId) => {
    _broadcastToTabs('conv_saved', { convId: conversationId });
  },
  requestSidebarRender: (render) => { requestAnimationFrame(render); },
  renderSidebar: renderConversationList,
  now: Date.now,
});
const IconDot = statusDotIconHtml;
// Temporary short alias consumed by retained presentation helpers. The
// escaping policy itself remains module-private and typed.
const _esc = escapeHtml;
const moduleTranslate = t;
const errorEnvelopePresentation = createErrorEnvelopePresentation({
  translate: t,
  iconHtml,
});
const {
  errorEnvelopeKind,
  errorEnvelopeKindLabel,
  errorEnvelopeMessage,
  fallbackCauseParts,
  fallbackKindLabel,
  renderErrorEnvelope,
} = errorEnvelopePresentation;
const isErrorEnvelope = isTypedErrorEnvelope;
const normalizeErrorEnvelope = normalizeTypedErrorEnvelope;
// Temporary lexical command consumed by retained toolbar/swarm adapters. The
// application owner receives live catalog/runtime/presentation ports without
// publishing another browser-global refresh authority.
const refreshConversationRuntime = createConversationRefresh({
  findConversation: (conversationId) =>
    conversations.find((item) => item.id === conversationId),
  resolveHydrator: () => runtimeScope.ConversationTurnStore,
  reportFailure: (error) => {
    const detail = error && typeof error === 'object' && 'message' in error
      ? error.message : error;
    console.warn('[ConversationSync] refresh failed:', detail);
    const plannedInterruption = (() => {
      try {
        return backendAvailabilityMonitor.snapshot().plannedInterruption === true;
      } catch (_) {
        return false;
      }
    })();
    if (!plannedInterruption && typeof showToast === 'function') {
      showToast(t('conn.reconnecting'), 'error');
    }
  },
});
// Push state is initialized by a later retained section. Defer subscription
// until this ESM module has finished evaluating, then tie it to page lifetime.
const cookieCaptureConsentLifecycle = createLifecycleScope();
cookieCaptureConsentLifecycle.listen(window, 'pagehide', (event) => {
  if (!event.persisted) cookieCaptureConsentLifecycle.destroy();
});
// Post-paint lazy subscription for cookie-capture consent push prompts so boot pays zero bytes.
const _startCookieCaptureConsent = () => {
  if (cookieCaptureConsentLifecycle.signal.aborted) return;
  void import('../core/cookie-capture-consent').then(({ createCookieCaptureConsentController }) => {
    if (cookieCaptureConsentLifecycle.signal.aborted) return;
    const controller = createCookieCaptureConsentController({
      subscribe: (channel, taskId, handler) =>
        pushSubscribe(channel, taskId, handler),
      unsubscribe: (channel, taskId, handler) =>
        pushUnsubscribe(channel, taskId, handler),
      showToast: (message, kind) => showToast(message, kind),
      translate: (key) => t(key),
    });
    cookieCaptureConsentLifecycle.add(() => controller.destroy());
  }).catch(() => {});
};
if (typeof requestAnimationFrame === 'function') {
  requestAnimationFrame(_startCookieCaptureConsent);
} else {
  queueMicrotask(_startCookieCaptureConsent);
}
// Demand-loaded saved-Flow picker & catalogue: zero first-paint bytes until
// the user opens the Flow menu or resumes a conversation with a custom Flow.
let _loadedOrchestrationFlowPicker = null;
let _orchestrationFlowPickerPromise = null;
function _ensureOrchestrationFlowPicker() {
  if (_loadedOrchestrationFlowPicker) return Promise.resolve(_loadedOrchestrationFlowPicker);
  if (!_orchestrationFlowPickerPromise) {
    _orchestrationFlowPickerPromise = loadLazyFeature(
      'orchestrationFlowPicker',
      () => import('../features/orchestration/flow-picker-bundle'),
    ).then((bundle) => {
      _loadedOrchestrationFlowPicker = bundle;
      if (typeof Api !== 'undefined') bundle.installOrchestrationApiClient(Api);
      runtimeScope.resolveOrchestrationApiClient = bundle.resolveOrchestrationApiClient;
      return bundle;
    }).catch((error) => {
      _orchestrationFlowPickerPromise = null;
      throw error;
    });
  }
  return _orchestrationFlowPickerPromise;
}

// Retained sections still use these lexical names while their DOM owners are
// migrated. The policy and asset registries are typed, module-private, and
// composed once; no compatibility name is published to `window`.
const _detectBrand = detectModelBrand;
const _brandSvg = lazyBrandIconHtml;
// The one brand-resolution interface for every model surface: explicit
// Creator identity wins, the registered-models catalog covers id-only
// callers, and name-pattern detection remains as the fallback for ids the
// catalog has never seen.
const modelBrandResolver = createModelBrandResolver({
  lookupCreatorId(modelId) {
    const match = Array.isArray(_registeredModels)
      ? _registeredModels.find((model) => model
        && model.model_id === modelId && model.creator_id)
      : null;
    return match ? match.creator_id : '';
  },
});
const _modelBrand = modelBrandResolver.modelBrand;
const modelDisplayNames = createModelDisplayNames({
  lookupModelDisplayName(modelId) {
    const pricing = _modelPricingCache && _modelPricingCache[modelId];
    return pricing && pricing.name;
  },
  lookupProviderDisplayName(providerId) {
    const match = Array.isArray(_registeredModels)
      ? _registeredModels.find((model) => model
        && model.provider_id === providerId
        && model.provider_name)
      : null;
    return match && match.provider_name;
  },
});
const {
  compareModelIds: _compareModelIds,
  compareModelsByDisplayName: _compareModelsByDisplayName,
  modelShortName: _modelShortName,
  providerDisplayName: _providerDisplayName,
  sortModelEntriesByDisplayName: _sortModelEntriesByDisplayName,
  sortModelsByDisplayName: _sortModelsByDisplayName,
  sortedBrandKeys: _sortedBrandKeys,
} = modelDisplayNames;

// Former file-scope exports live here instead of leaking onto `window`.
// The ESM entry exposes only selected functions through TofuModules v3.
runtimeScope.nativeVisibility = nativeVisibility;
runtimeScope.BackendAvailabilityRestartScope = backendAvailabilityRestartScope;
// Narrow offline predicate for the retained push section: while the monitor
// holds a confirmed-offline verdict, push reconnect attempts only mint
// browser-refused WebSocket lines. Recovery nudges pushConnect() after the
// phase is already back online, so the gate cannot strand the socket.
runtimeScope.BackendAvailabilityGate = Object.freeze({
  isOffline: () => backendAvailabilityMonitor.snapshot().phase === 'offline',
});
retainedCompositionLifecycle.add(() => {
  delete runtimeScope.BackendAvailabilityGate;
});
retainedCompositionLifecycle.add(() => {
  if (runtimeScope.BackendAvailabilityRestartScope ===
      backendAvailabilityRestartScope) {
    delete runtimeScope.BackendAvailabilityRestartScope;
  }
});
// Connection-health state stays typed; the network badge receives it as one
// subscription port and no browser-global health API is published.
const networkIndicator = createNetworkIndicator({
  document,
  browserEvents: window,
  translate: (key, params) => t(key, params),
  isBrowserOnline: () => navigator.onLine !== false,
  subscribePush: (listener) => pushOnLatency(listener),
  subscribeChatStreams: (listener) => (
    conversationConnectionHealth.subscribeAggregate(listener)
  ),
  subscribeBackend: (listener) => backendAvailabilityMonitor.subscribe(listener),
  connectPush: () => pushConnect(),
  log: console,
});
retainedCompositionLifecycle.add(() => networkIndicator.destroy());
const conversationWakeRecovery = createConversationWakeRecovery({
  readConversations: () => conversations,
  activeAttemptIds: (conversation) => (
    runtimeScope.ConversationTurnRead?.activeAttemptIds?.(conversation) || []
  ),
  wakeConversation: (conversation) => (
    runtimeScope.ConversationTurnStore.wakeConversation(conversation)
  ),
  warn: (error) => {
    console.warn('[ConversationSync] wake recovery failed:', error);
  },
});
const _probeAllStuckStreamsOnWake = () => conversationWakeRecovery.probe();
conversationWakeRecovery.start(window);
// Demand-loaded Swarm push & presentation overlay: ordinary non-swarm sessions
// pay zero bytes for swarm-presentation-overlay.ts / swarm-agent-presentation.ts;
// the first swarm push frame or swarm-bearing conversation loads and replays cleanly.
let _swarmOverlayImpl = null;
let _swarmOverlayPromise = null;
let _swarmOverlayDestroyed = false;
const _swarmOverlayPendingFrames = [];
let _swarmOverlayProxyHandler = null;

function _convHasSwarmCandidate(conv) {
  if (!conv) return false;
  const state = runtimeScope.ConversationTurnStore?.readRuntimeState?.(conv.id);
  if (!state?.turnsById) return false;
  for (const turn of Object.values(state.turnsById)) {
    const rounds = turn?.projection?.toolRounds;
    if (!Array.isArray(rounds)) continue;
    for (const r of rounds) {
      if (r && (r.isSwarm || r._swarm || r._swarmKey || r._swarmRunId || r._swarmSnapshot
          || r.toolName === 'spawn_agents' || r.toolName === 'spawn_swarm')) {
        return true;
      }
    }
  }
  return false;
}

function _ensureSwarmOverlayRuntime() {
  if (_swarmOverlayDestroyed) return Promise.resolve(null);
  if (_swarmOverlayImpl) return Promise.resolve(_swarmOverlayImpl);
  if (!_swarmOverlayPromise) {
    _swarmOverlayPromise = loadLazyFeature(
      'swarmPresentationOverlay',
      () => import('../conversation/application/swarm-presentation-overlay'),
    ).then(({ createSwarmPushRuntime }) => {
      if (_swarmOverlayDestroyed) return null;
      if (_swarmOverlayProxyHandler && typeof pushUnsubscribe === 'function') {
        pushUnsubscribe('swarm', '*', _swarmOverlayProxyHandler);
        _swarmOverlayProxyHandler = null;
      }
      const instance = createSwarmPushRuntime({
        translate: (key, vars) => t(key, vars),
        notifyFailure: ({ conversationId, title, detail, hint }) => {
          showToast('❌', escapeHtml(title), escapeHtml(detail), 10000, { convId: conversationId, hint });
        },
        findConversation: (conversationId) => (
          conversations.find((item) => item?.id === conversationId) || null
        ),
        readTurnState: (conversationId) => (
          runtimeScope.ConversationTurnStore?.readRuntimeState?.(conversationId) || null
        ),
        readOverlay: (conversationId, turnId) => (
          runtimeScope.ConversationTransientTurns?.get?.(
            conversationId, turnId,
          ) || null
        ),
        upsertOverlay: (conversation, turn) => {
          runtimeScope.ConversationTransientTurns?.upsert?.(conversation, turn);
        },
        removeOverlay: (conversation, turnId) => {
          runtimeScope.ConversationTransientTurns?.remove?.(conversation, turnId);
        },
        hydrateConversation: (conversation) => {
          const service = runtimeScope.ConversationTurnStore;
          return service?.hydrateConversation
            ? service.hydrateConversation(conversation) : null;
        },
        attachAutoContinue: (conversationId) => {
          if (conversations.some((item) => item?.id === conversationId)) {
            void refreshConversationRuntime(conversationId).catch(() => {});
          }
        },
        reducePhase: _handleSwarmPhase,
        reduceAgent: _handleSwarmAgent,
        debug: (message, detail) => { console.debug(message, detail); },
        warn: (message, detail) => { console.warn(message, detail); },
        subscribe: (handler) => { pushSubscribe('swarm', '*', handler); },
        unsubscribe: (handler) => { pushUnsubscribe('swarm', '*', handler); },
      });
      _swarmOverlayImpl = instance;
      runtimeScope.ConversationSwarmPresentation = instance.presentation;
      instance.start();
      const queued = _swarmOverlayPendingFrames.splice(0, _swarmOverlayPendingFrames.length);
      for (const frame of queued) {
        try { instance.handleFrame?.(frame); } catch (err) { console.warn('[SwarmOverlay] replay failed:', err); }
      }
      runtimeScope._refreshSwarmDock?.();
      if (typeof activeConvId === 'string' && activeConvId) {
        runtimeScope.requestAuthoritativeConversationRender?.(activeConvId, { forceScroll: false });
      }
      return instance;
    }).catch((error) => {
      _swarmOverlayPromise = null;
      console.warn('[SwarmOverlay] lazy load failed:', error);
      return null;
    });
  }
  return _swarmOverlayPromise;
}

runtimeScope.ConversationSwarmPresentation = Object.freeze({
  candidates(conv) {
    if (_swarmOverlayImpl) return _swarmOverlayImpl.presentation.candidates(conv);
    if (_convHasSwarmCandidate(conv)) void _ensureSwarmOverlayRuntime();
    return [];
  },
  overlaidTurnIds(state) {
    return _swarmOverlayImpl ? _swarmOverlayImpl.presentation.overlaidTurnIds(state) : [];
  },
  compose(conv, state, transientState) {
    if (_swarmOverlayImpl) return _swarmOverlayImpl.presentation.compose(conv, state, transientState);
    if (_convHasSwarmCandidate(conv)) void _ensureSwarmOverlayRuntime();
    return transientState;
  },
  applySnapshot(conv, turnId, roundIdentity, snapshot) {
    if (_swarmOverlayImpl) return _swarmOverlayImpl.presentation.applySnapshot(conv, turnId, roundIdentity, snapshot);
    void _ensureSwarmOverlayRuntime().then((inst) => inst?.presentation?.applySnapshot?.(conv, turnId, roundIdentity, snapshot));
    return false;
  },
  clearConversation(convId) {
    _swarmOverlayImpl?.presentation?.clearConversation?.(convId);
  },
});
window.addEventListener('pagehide', (event) => {
  if (!event.persisted) {
    _swarmOverlayDestroyed = true;
    if (_swarmOverlayProxyHandler && typeof pushUnsubscribe === 'function') {
      pushUnsubscribe('swarm', '*', _swarmOverlayProxyHandler);
      _swarmOverlayProxyHandler = null;
    }
    _swarmOverlayImpl?.destroy();
  }
});
queueMicrotask(() => {
  if (_swarmOverlayDestroyed || _swarmOverlayImpl || typeof pushSubscribe !== 'function') return;
  _swarmOverlayProxyHandler = (frame) => {
    if (_swarmOverlayImpl) {
      _swarmOverlayImpl.handleFrame?.(frame);
      return;
    }
    if (_swarmOverlayPendingFrames.length < 256) _swarmOverlayPendingFrames.push(frame);
    void _ensureSwarmOverlayRuntime();
  };
  pushSubscribe('swarm', '*', _swarmOverlayProxyHandler);
});
const conversationStartup = createConversationStartup({
  loadConversationCatalog,
  loadFolders,
  migratePinnedToFolder: _migratePinnedToFolder,
  scheduleFolderLoadRetry: _scheduleFolderLoadRetry,
  hasTurnHydrator: () => (
    typeof runtimeScope.ConversationTurnStore?.hydrateConversation === 'function'
  ),
  activeConversationId: () => activeConvId,
  activeConversation: getActiveConv,
  isConversationBusy: convIsBusy,
  showStreamingPresentation: showStreamingUIForConv,
  requestAuthoritativeRender: (conversationId) => {
    runtimeScope.requestAuthoritativeConversationRender(conversationId);
  },
  renderPendingQueue: renderPendingQueueUI,
  warnFolderLoad: (error) => {
    console.warn('[initActiveTasks] folder load failed:', error);
  },
  warnCatalogLoad: (error) => {
    console.warn(
      '[initActiveTasks] startup catalog initialization failed:',
      error,
    );
  },
});
const initActiveTasks = () => conversationStartup.initialize();
/* Restart batch-resume prompt (pending-resume.ts owns the policy; loaded lazily
 * only when maybeShow() runs after boot, paying zero initial bundle bytes). */
let _pendingResumePrompterPromise = null;
function _ensurePendingResumePrompter() {
  if (!_pendingResumePrompterPromise) {
    _pendingResumePrompterPromise = loadPendingResumeModule().then(({ createPendingResumePrompter }) => (
      createPendingResumePrompter({
        loadPending: async () => {
          const data = await Api.conversations.pendingResume();
          return data && typeof data === 'object' ? data : null;
        },
        dismiss: (conversationIds) => (
          Api.conversations.dismissPendingResume(conversationIds)
        ),
        showChoice: (config) => showChoice(config),
        resumeConversation: (conversationId) => (
          _resumeInterruptedConversationById(conversationId)
        ),
        openConversation: (conversationId) => {
          if (typeof loadConversation === 'function') loadConversation(conversationId);
        },
        notify: (message) => {
          if (typeof showToast === 'function') showToast(message, 'success');
        },
        copy: {
          title: () => t('pendingResume.title'),
          message: (count) => t('pendingResume.message', { count }),
          resumeAll: (count) => t('pendingResume.resumeAll', { count }),
          later: () => t('pendingResume.later'),
          resumedToast: (count) => t('pendingResume.resumedToast', { count }),
          conversationLabel: (conversation) => (
            String(conversation?.title || '').trim() || t('toast.untitledConv')
          ),
        },
        warn: (message, error) => { console.warn(message, error); },
      })
    )).catch((error) => {
      _pendingResumePrompterPromise = null;
      throw error;
    });
  }
  return _pendingResumePrompterPromise;
}
runtimeScope.PendingResume = Object.freeze({
  maybeShow: () => _ensurePendingResumePrompter().then((prompter) => prompter.maybeShow()),
});
const modelCapabilityTaxonomy = createModelCapabilityTaxonomy();
const {
  applyCapabilityTaxonomy,
  getChatExcludedCaps,
  getKnownCapabilities,
  getModelKinds,
  isChatModel,
  isMediaKind,
  modelKind,
} = modelCapabilityTaxonomy;
// Temporary retained/lazy compatibility ports. The controller and its state
// stay module-private; the fallback snapshot cannot mutate controller state.
runtimeScope.applyCapabilityTaxonomy = applyCapabilityTaxonomy;
runtimeScope.getChatExcludedCaps = getChatExcludedCaps;
runtimeScope.getKnownCapabilities = getKnownCapabilities;
runtimeScope.isChatModel = isChatModel;
// Kind ports read the same server-projected controller: the lazy Settings
// model catalog groups by kind, the retained supply matrix picks media facts.
runtimeScope.getModelKinds = getModelKinds;
runtimeScope.isMediaKind = isMediaKind;
runtimeScope.modelKind = modelKind;
runtimeScope.CHAT_EXCLUDED_CAPS_FALLBACK = [
  ...CHAT_EXCLUDED_CAPS_FALLBACK,
];
const modelGroupPolicy = createModelGroupPolicy({ detectBrand: detectModelBrand });
runtimeScope.modelGroupKey = modelGroupPolicy.modelGroupKey;
runtimeScope.modelGroupLabel = modelGroupPolicy.modelGroupLabel;
runtimeScope.modelCreatorLabel = modelGroupPolicy.modelCreatorLabel;
runtimeScope.modelGroupBrandNames = modelGroupPolicy.modelGroupBrandNames;
runtimeScope.modelDisplayUnits = modelDisplayUnits;
const recentModelsController = createRecentModelsController({
  resolveStorage: () => resolveBrowserLocalStorage() ?? null,
});
runtimeScope.recentModels = recentModelsController.recentModels;
runtimeScope.pushRecentModel = recentModelsController.pushRecentModel;
runtimeScope._currentUserId = null;
const currentUserIdentity = createCurrentUserIdentityController({
  loadCurrentUser: () => Api.users.me(),
  onOwnerChanged: (ownerId) => {
    runtimeScope._currentUserId = ownerId;
    if (document.querySelector('.ptool-work-card')) _wuScanSoon();
  },
  log: (message, level) => {
    if (typeof debugLog === 'function') debugLog(message, level);
  },
});
const initCurrentUserId = () => currentUserIdentity.resolve();
// Review receipts are UI preferences, never execution or settlement authority.
// Remove this bridge when the sidebar and Surface composition move to TypeScript.
const conversationReview = createConversationReviewTracker({
  ownerId: () => runtimeScope._currentUserId,
  storage: () => resolveBrowserLocalStorage(),
  canView: () => !_effectiveHidden() && document.hasFocus(),
});
retainedCompositionLifecycle.add(() => conversationReview.destroy());
retainedCompositionLifecycle.listen(window, 'storage', (event) => {
  if (conversationReview.storageChanged(event.key)) renderConversationList();
});
const refreshConversationReview = () => {
  if (!_effectiveHidden() && document.hasFocus() && typeof activeConvId !== 'undefined' && activeConvId) {
    runtimeScope.requestAuthoritativeConversationRender?.(activeConvId);
  }
};
retainedCompositionLifecycle.listen(document, 'visibilitychange', refreshConversationReview);
retainedCompositionLifecycle.listen(window, 'focus', refreshConversationReview);
const resetCurrentUserIdentity = () => currentUserIdentity.reset();
const resetCurrentUserIdForTests = resetCurrentUserIdentity;
runtimeScope.initCurrentUserId = initCurrentUserId;
runtimeScope.resetCurrentUserIdentity = resetCurrentUserIdentity;
runtimeScope.resetCurrentUserIdForTests = resetCurrentUserIdForTests;
const ConvCache = createLazyConversationMetadataCache({
  isCapabilityAvailable: () => resolveBrowserIndexedDb() !== undefined,
  load: async () => {
    const cacheModule = await import('../core/conversation-metadata-cache');
    return cacheModule.createConversationMetadataCache({
      storage: cacheModule.createIndexedDbConversationMetadataCacheStorage(
        resolveBrowserIndexedDb(),
      ),
      resolveOwnerId: initCurrentUserId,
    });
  },
});
retainedCompositionLifecycle.add(() => ConvCache.close());
const _frameIsOurs = (frameOwnerId) => frameBelongsToOwner(
  runtimeScope._currentUserId,
  frameOwnerId,
);
runtimeScope._frameIsOurs = _frameIsOurs;

/** True while the full-viewport `#/world` office hides classic chat chrome
 *  (no docked chat open). Used to defer hidden classic sidebar/presence/voice
 *  and conversation-restore network work until the user actually enters chat. */
function _worldHidesClassicChrome() {
  if (typeof document === 'undefined') return false;
  if (document.body?.dataset?.conversationDock === 'chat') return false;
  const ws = document.body?.dataset?.workspace;
  if (ws) return ws === 'world';
  if (document.documentElement?.dataset?.landing === 'world') return true;
  const hash = typeof location === 'object' && typeof location.hash === 'string'
    ? location.hash
    : '';
  return hash === '#/world' || hash.startsWith('#/world/');
}
runtimeScope._worldHidesClassicChrome = _worldHidesClassicChrome;

let katex;
let html2canvas;
let _featureFlags = {};

let markRuntimeReady;
export const runtimeReady = new Promise((resolve) => { markRuntimeReady = resolve; });
function _markScriptsLoaded() { markRuntimeReady(); }
