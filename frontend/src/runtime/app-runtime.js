// @ts-check

// Temporary toolbar seam; delete with retained model action composition.
import { createModelPicker, projectExternalRuntimeCatalog, projectModelPickerCatalog } from '../application-shell/model-picker';

// Temporary boot seam; remove when retained application initialization migrates.
import { installApplicationInteractions, installViewportHeightGuard } from '../application-shell/interactions';

// Lazy-loaded receipt/card presenters (zero first-paint cost until such a tool round renders).
const loadWorkUnitTrackerModule = () => loadLazyFeature(
  'workUnitTracker', () => import('../conversation/ui/work-unit/tracker'));
// Context rail bridge (info-rail.js); remove when the Surface port takes the rail host directly.
import {
  renderTurnContextRailHtml,
  renderTurnContextRootBranchHtml,
  renderTurnContextChecklistRowHtml,
} from '../conversation/ui/turn-context-rail';
import { prefillWorkUnitComposer } from '../conversation/ui/work-unit/composer';
import { observeBackendUnavailable, observeStorageUnavailable, resolvePath as resolveWorkUnitResourceUrl } from '../api/transport';

// Temporary lexical port; remove with the retained finish-info renderer.
import { normalizeTokenUsage } from '../token-usage';
import { featureRegistry } from '../feature-registry';
/* Generated once during the classic-to-ESM migration. Vite owns this module. */
import { _applyI18n, _i18nLang, _onLanguageChange, setLanguage, t } from '../i18n';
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
import { installMarkdownPolicy } from '../markdown-policy';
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
const loadLazyFeature = (feature, load) => load().catch(error => {
  offerFeatureLoadRecovery(feature, error);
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

// Project settings load with their folder browser and workspace rail when they first open.
const loadFolderSettingsDialog = () => loadLazyFeature(
  'folderSettings', () => import('../conversation/ui/folder-settings'));
import { holdComposerModelNotice, renderComposerModelNotice } from '../conversation/ui/composer-model-notice';

// Temporary shell badge port; remove with the retained new-chat presentation.
import { paintNewChatFolderBadges } from '../conversation/ui/new-chat-folder-badges';
import { paintOptionalProjectAttachment } from '../conversation/ui/optional-project-attachment';
import { createConversationSurfaceController } from '../conversation/application/conversation-surface-controller';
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

import { createProjectContext } from '../features/conversation-bar/project-context';
import { createContextMeter } from '../features/conversation-bar/context-meter';
import {
  cancelledCompactionNotice, createScheduledCompactions, readCancelledCompaction, scheduledCompactionNotice,
} from '../features/conversation-bar/scheduled-compaction';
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

import { createAuthenticatedChoiceInteractionPorts } from '../conversation/application/choice-interaction';
import { findQuestionFocus } from '../conversation/application/question-focus';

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
  createTurnProvenancePresentation,
} from '../conversation/presentation/turn-provenance';
import {
  agentApiRoundCount,
  latestAgentApiRoundUsage,
  resolveTurnServingRoute,

  presentTurnReasoningMapping,
} from '../conversation/presentation/turn-serving-route';
import { presentTurnExecutionTiming } from '../conversation/presentation/turn-finish';
import {
  conversationDisplayTitle,
  conversationTimestampLabels,
  stripNoTranslateTags,
} from '../conversation/presentation/shell-localization';
import { mountFolderConfigControls, installFolderConfigInteractions, makeFolderContextMenuAccessible } from '../conversation/ui/folder-config-control';
import {
  createSendStartupLease, createComposerSubmissionGate, awaitSendPreparation, retryTransientSendStartup,
} from '../core/send-startup';
import { sendFailureToastDetail } from '../conversation/presentation/send-failure-message';
import {
  DOMPurify, canEnsureHljsLanguage, ensureHljsLanguage, highlightCodeInWorker, hljs, loadHtml2Canvas, loadKatex, marked,
} from '../vendor-runtime';
// The retained service registry is infrastructure, not a feature initialized
// in manifest order. Declare it before any eager composition so adding a new
// publisher can never create an import-time temporal-dead-zone failure.
const runtimeScope = Object.create(null);
runtimeScope.t = t;

// Settings publishes the typed owner after its static presenter import has
// evaluated. Resolve it on click rather than capturing an unavailable service.
runtimeScope.getManualMatrixProbe = () => runtimeScope.manualMatrixProbe;
installMarkdownPolicy(marked);
// Temporary lexical names consumed by retained sections. The typed icon owner
// remains module-private; only `Icon` is injected into declared lazy features.
const Icon = iconHtml;
const _conversationDisplayTitle = (title, localizedDefaultTitle) =>
  conversationDisplayTitle(title, localizedDefaultTitle, t);
const turnProvenancePresentation = createTurnProvenancePresentation({
  translate: t,
  iconHtml,
});
const {
  inlineMarkdown: _tpInlineMd,
  renderMcpLoginHintHtml,
  renderTurnProvenanceHtml,
  contextProvenanceFacts,
  renderContextProvenanceHtml,
  renderPreferenceLearnedHtml,
} = turnProvenancePresentation;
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
          document, refresh: () => updateMobileSheet(), label: () => t('toolbar.moreOptionsTooltip'),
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
const buildWatchController = createBuildWatchController({
  subscribeBuildId: (listener) => (
    typeof pushOnBuildId === 'function' ? pushOnBuildId(listener) : () => {}
  ),
  loadedBuildId: () => (
    typeof _loadedBuildId === 'function' ? _loadedBuildId() : null
  ),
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
retainedCompositionLifecycle.add(() => {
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
  native: /** @type {any} */ (window).TofuNative,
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
const resetCurrentUserIdForTests = () => currentUserIdentity.reset();
runtimeScope.initCurrentUserId = initCurrentUserId;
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
/* ===== migrated source: core.js ===== */
/* ═══════════════════════════════════════════
   core.js — State, Config, Utils, Markdown
   ═══════════════════════════════════════════ */

const BASE_PATH = (() => {
  const p = window.location.pathname;
  return p.replace(/\/(index\.html)?$/, "");
})();
// Ambient lazy chunks (runtime/scene/*) resolve the prefix from here.
runtimeScope.BASE_PATH = BASE_PATH;
/* Idempotent by contract: resolver chains (safeAttachmentUrl → openVideoUrl,
 * the renderer's resolveMediaUrl port, …) legitimately hand an already-
 * prefixed URL through apiUrl again. A second concat produced
 * "/proxy/<port>/proxy/<port>/api/…", which the origin server 404s. */
function apiUrl(path) {
  if (BASE_PATH && (path === BASE_PATH || path.startsWith(BASE_PATH + "/"))) {
    return path;
  }
  return BASE_PATH + path;
}

/* ── Responsive breakpoints — SINGLE source of truth ───────────────────
 * The mobile breakpoint (768px) was hardcoded in ~7 JS call sites (bare
 * `innerWidth <= 768`, a local `MOBILE_BP`, two `matchMedia('(max-width:768px)')`
 * strings) that had to stay in lock-step with the CSS `@media(max-width:768px)`
 * master block. Any drift between them silently half-breaks the mobile layout
 * (e.g. the sidebar drawer opens with no backdrop). Consolidate onto ONE
 * constant + two tiny helpers so a future change is made in exactly one place.
 *
 * KEEP IN SYNC with the CSS master mobile block header in static/styles.css
 * (`@media(max-width:768px){ … OVERFLOW CONTAINMENT … }`) and the tablet-drawer
 * predicate (`@media(max-width:768px),(max-width:1024px) and (pointer:coarse)`).
 * If you change a number here, change it there too (guarded by
 * packages/tofu-core-rs/tests).
 *
 * `mobile` (768px, width-only) governs the phone compact layout + bottom sheet.
 * `tablet` (1024px, PAIRED WITH pointer:coarse) governs the portrait-tablet /
 * foldable slide-over drawer — the same viewport at which paper mode already
 * single-panes, so chat and paper stay consistent across our own surfaces. A
 * landscape tablet or a desktop at >1024px (or any fine-pointer device) keeps
 * the pinned two-pane layout because the pointer:coarse half is not satisfied. */
const TOFU_BP = Object.freeze({ mobile: 768, tablet: 1024 });
/** True when the viewport is at or below the mobile breakpoint (width test). */
function isMobileViewport() {
  return window.innerWidth <= TOFU_BP.mobile;
}
/** The mobile media-query string, e.g. '(max-width:768px)'. */
function mobileMediaQuery() {
  return '(max-width:' + TOFU_BP.mobile + 'px)';
}
/** The tablet-drawer media-query string — a coarse pointer at/below the tablet
 *  width. Matches the CSS paper-mode second predicate byte-for-byte. */
function tabletDrawerMediaQuery() {
  return '(max-width:' + TOFU_BP.tablet + 'px) and (pointer:coarse)';
}
/** True on a portrait tablet / foldable: touch-primary AND ≤ tablet width, but
 *  WIDER than a phone (a phone is already covered by isMobileViewport). Uses
 *  matchMedia so the pointer:coarse half is honored (a fine-pointer desktop
 *  narrowed to 900px stays on the desktop split). */
function isTabletDrawerViewport() {
  if (typeof window.matchMedia !== 'function') return false;
  return window.matchMedia(tabletDrawerMediaQuery()).matches
    && !isMobileViewport();
}
/** The union predicate the slide-over DRAWER behaviors gate on: a phone OR a
 *  portrait tablet. Any code that shows the backdrop / auto-collapses /
 *  swipe-toggles the sidebar must use THIS, not isMobileViewport alone, or the
 *  drawer opens on a tablet with no way to dismiss it. */
function isDrawerViewport() {
  return isMobileViewport() || isTabletDrawerViewport();
}
/** True when the user has asked the OS to minimize motion (accessibility /
 *  vestibular comfort). Animation code should check this and use instant
 *  scrolls / skip decorative transitions when it returns true. */
function prefersReducedMotion() {
  return typeof window.matchMedia === 'function'
    && window.matchMedia('(prefers-reduced-motion: reduce)').matches;
}
if (typeof window !== 'undefined') {
  runtimeScope.TOFU_BP = TOFU_BP;
  runtimeScope.isMobileViewport = isMobileViewport;
  runtimeScope.mobileMediaQuery = mobileMediaQuery;
  runtimeScope.tabletDrawerMediaQuery = tabletDrawerMediaQuery;
  runtimeScope.isTabletDrawerViewport = isTabletDrawerViewport;
  runtimeScope.isDrawerViewport = isDrawerViewport;
  runtimeScope.prefersReducedMotion = prefersReducedMotion;
}

/* ── Lazy KaTeX ESM chunk ── */
let _katexLoading = null;
function _ensureKatex() {
  if (katex) return Promise.resolve();
  if (_katexLoading) return _katexLoading;
  _katexLoading = loadKatex().then((module) => {
    katex = module.default || module;
    if (typeof markdownRenderer !== 'undefined') markdownRenderer.clearCache();
    const conv = typeof getActiveConv === 'function' && getActiveConv();
    if (conv) runtimeScope.requestAuthoritativeConversationRender(conv.id);
    window.dispatchEvent(new CustomEvent('katex:loaded'));
  });
  return _katexLoading;
}

const TAB_ID = Math.random().toString(36).slice(2, 10);
/* Conversation Sync v3 uses this tab id for invalidation wake hints. */

/* DB-first: conversations start empty and are populated by
 *   loadConversationCatalog() in initActiveTasks().
 *   localStorage is NO LONGER used for conversation metadata.
 *   This eliminates an entire class of desync / ghost bugs. */
let conversations = [];
try { localStorage.removeItem('claude_conversations'); } catch(_) {} /* clean up stale data */


/* ═══ Folder management ═══ */
let _folders = [];  // Array of {id, name, color, collapsed, order, createdAt}
let _foldersLoaded = false;  // true after first loadFolders() completes


/* ── (folders.js extracted here) ── */

let activeConvId = (() => {
    try { return sessionStorage.getItem('tofu_activeConvId') || null; }
    catch (_) { return null; }
  })(),
  pendingImages = [],
  pdfProcessing = 0;  // counter: # of in-flight PDF text-parses (see upload.js)
Object.defineProperties(runtimeScope, {
  activeConvId: {
    configurable: true,
    get: () => activeConvId,
  },
  conversations: {
    configurable: true,
    get: () => conversations,
  },
});
// The retained composer restores these four scalars before the image feature
// is ever requested. Keep the tiny state seam resident while the expensive
// image presenters and the owner-scoped image Offering list remain demand-loaded.
let _igSelectedModel = 'gemini-3.1-flash-image-preview';
let _igSelectedProviderId = '';
let _igSelectedAspect = '1:1';
let _igSelectedResolution = '1K';
let _igSelectedCount = 1;
let fetchEnabled = true,
  codeExecEnabled = false,
  browserEnabled = true,   // always on — no toggle; a connected extension gates the tools
  memoryEnabled = true,
  schedulerEnabled = false,
  autopilotEnabled = false,
  activeFlow = "",   // "" | "builtin:autopilot" | <orchestration id>
  imageGenEnabled = false,
  imageGenMode = false,
  humanGuidanceEnabled = false,
  searchMode = "multi",
  /* Two-tier capability dial (chat/studio). The ONE user-facing toolbar
   * control; setChatMode() expands it into the atomic tool flags above
   * (mirrors the backend packages/tofu-tasks/src/chat_mode). 'studio' ⟺ a project is
   * attached, so the derived state stays truthful. Default 'chat' matches the
   * everyday all-rounder + DEFAULT_CHAT_MODE on the backend. (The old lean
   * 'air' tier merged into 'chat'; legacy air/pro normalise forward.) */
  chatMode = "chat",
  /* Plan Mode — orthogonal read-only planning toggle (Codex plan.md
   * analogue). Composes with the chatMode dial instead of being a third
   * tier: planning WITH a project's read-only tools attached is the primary
   * case. Backend authority: packages/tofu-tasks/src (assembly wire
   * filter + dispatch rejection lane + prompt contract). */
  planMode = false,
  /* Delegate Mode — the root agent only orchestrates; spawn_agents workers do
   * all tool work. Backend authority: packages/tofu-tasks/src. */
  delegateMode = false,
  /* Per-conversation disabled tool rules (exact tool names, mcp__<server>__*,
   * or namespace:<ns>). Enforced authoritatively on backend with soft wire
   * revocation so prompt-cache prefixes stay intact. */
  disabledTools = [],
  debugVisible = false,
  sidebarSearchQuery = "";
Object.defineProperty(runtimeScope, 'memoryEnabled', {
  configurable: true,
  get: () => memoryEnabled,
});
/* Boot-path localStorage reads must never throw: one corrupted key (hand
 * edit, a truncated write in private mode, an older schema) would otherwise
 * kill module evaluation and white-screen the whole app (). */
function _safeJsonParse(raw, fallback) {
  if (raw == null) return fallback;
  try { return JSON.parse(raw); } catch (_) { return fallback; }
}
let serverModel = "aws.claude-opus-4.8";
let serverProvider = "";
let config = _safeJsonParse(
  (() => {
    try { return localStorage.getItem("claude_client_config"); }
    catch (_) { return null; }
  })(),
  {
    temperature: 1,
    maxTokens: 128000,
    thinkingBudget: 64000,
    /* NOTE: no thinkingEffort here — it is a LEGACY preset key read only by
     * the cost.js migration. Shipping it in the defaults made every fresh
     * profile "migrate" to a hardcoded model id nobody chose. */
    imageMaxWidth: 0,           // 0 = follow server upload-shrink policy (recommended)
    systemPrompt: "",
    model: "",               // "" = 未存储任何选择；占位展示由 cost.js 播种并标记 provisional
  },
);

/* Whole-config persists must never launder a PROVISIONAL display model into
 * a stored choice. config.model can hold a placeholder the user never picked
 * (the hardcoded boot placeholder or the server default, painted by
 * _applyModelUI with _modelIsProvisional=true); storing it made the next boot
 * validate a "selection" nobody made — the "aws.claude-opus-4.8 I never
 * chose" loop. Every localStorage write of claude_client_config goes through
 * here so a provisional model persists as "" and the next boot flows from
 * the server default again. */
function _configForPersist() {
  if (!config || !config._modelIsProvisional) return config;
  return Object.assign({}, config, {
    model: '', modelRef: null, preferredProviderId: '', externalRuntime: null, routing: {},
  });
}

/* Lazy bundles (settings-presenters save flow) persist through the same scrub
 * — expose it on the feature registry so the generated prelude can bind it. */
runtimeScope._configForPersist = _configForPersist;

/* ── (cost.js, debug_panel.js extracted here) ── */

function generateId() {
  return Date.now().toString(36) + Math.random().toString(36).slice(2, 8);
}

/* Client-side stable message id (Step 1 of unified chatInner rendering).
 *
 * The server backfills every persisted message with a UUID `_msgId` via
 * packages/tofu-tasks/src.  But a freshly created
 * client-side message (optimistic user push, streaming assistant
 * placeholder, image-gen result, …) is rendered into the DOM *before*
 * persistence — so the DOM has no stable handle for it yet.
 *
 * `_newClientMsgId()` mints a `tmp_<...>` id distinct from server UUIDs;
 * once the server persists the message and a Phase-2 reload arrives, the
 * server-assigned UUID overrides the temporary id (last-write-wins). */
function _newClientMsgId() {
  if (typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function') {
    return 'tmp_' + crypto.randomUUID();
  }
  return 'tmp_' + Date.now().toString(36) + '_' + Math.random().toString(36).slice(2, 10);
}

/* ── (HTML safety and error presentation now have typed owners) ── */

/* Look up a conversation object by id. Tolerates the `conversations`
 * global not being ready yet (very early init) and returns null when the
 * id is falsy or unknown. Canonical replacement for the open-coded
 * `conversations.find((c) => c.id === X)` scattered across the frontend;
 * `getActiveConv()` delegates to it. */
function getConvById(id) {
  if (!id || typeof conversations === "undefined" || !Array.isArray(conversations)) return null;
  return conversations.find((c) => c && c.id === id) || null;
}
// Stable read service for lazy domains. The function reads the live retained
// array on every call; publishing a captured conversation snapshot would drift.
runtimeScope.getConvById = getConvById;
function getActiveConv() {
  return getConvById(activeConvId);
}
/* Compatibility entry points forward semantic intent to the mounted Surface.
 * Scroll position, follow suspension and history windows have one typed owner. */
function _getChatContainer() {
  return document.getElementById("chatContainer");
}
function isNearBottom(threshold) {
  return runtimeScope.ConversationSurfacePresentation?.isNearLatest?.(threshold) ?? true;
}
function scrollToBottom(force) {
  runtimeScope.ConversationSurfacePresentation?.followLatest?.({ force: Boolean(force) });
  _updateScrollToBottomBtn();
}
function scrollChatToBottom() {
  runtimeScope.ConversationSurfacePresentation?.followLatest?.();
  _updateScrollToBottomBtn();
}
function _updateScrollToBottomBtn() {
  document.getElementById("scrollToBottomBtn")?.classList.toggle("visible", !isNearBottom(120));
}
let _scrollToBottomBtnFrame = 0;
function _scheduleScrollToBottomBtnUpdate() {
  if (typeof requestAnimationFrame !== "function") {
    _updateScrollToBottomBtn();
    return;
  }
  if (_scrollToBottomBtnFrame) return;
  _scrollToBottomBtnFrame = requestAnimationFrame(() => {
    _scrollToBottomBtnFrame = 0;
    _updateScrollToBottomBtn();
  });
}
if (typeof window !== "undefined") {
  runtimeScope.scrollChatToBottom = scrollChatToBottom;
  runtimeScope._updateScrollToBottomBtn = _updateScrollToBottomBtn;
  runtimeScope._scheduleScrollToBottomBtnUpdate = _scheduleScrollToBottomBtnUpdate;
}

function getToolRoundsFromMsg(msg) {
  // Batch execution gateways (legacy execute_tools and unified JSON-batch
  // execute) are wire/protocol adapters, not user-visible work. Keep the
  // persisted round intact for replay and diagnostics, but project only its
  // real child tools into every chat renderer.
  const visible = (rounds) => (rounds || []).filter(
    (r) => !isBatchExecutionGateway(r));
  // The inject sidecars must be rehydrated onto REAL rounds too, not only
  // onto the empty base — after a reload or turn-projection refresh a
  // turn normally has both. Returning `msg.toolRounds` directly here dropped
  // every swarm/peer/steer chip from exactly the common case.
  if (msg.toolRounds && msg.toolRounds.length > 0)
    return _rehydrateInjectRows(msg, visible(msg.toolRounds));
  const base = [];
  return _rehydrateInjectRows(msg, base);
}

/* ── Inbox-inject render-time rehydration ────────────────────────────────
 * The swarm / peer / user-steer inject lanes each render as a synthetic
 * in-timeline toolRound (flagged `_inboxInject` / `_peerInject` /
 * `_userSteerInject`). Those synthetic rows are DISPLAY-ONLY and are NEVER
 * persisted into the DB `toolRounds` (that array is the wire-replay /
 * prefix-cache source — a synthetic row lacking toolCallId/toolContent would
 * collapse the whole assistant turn to a lossy summary AND shift the wire
 * prefix). Instead the backend persists a DISPLAY-ONLY underscore sidecar on
 * the message: `_inboxInjects` / `_peerInjects` / `_userSteerInjects`. After a
 * reload or authoritative turn refresh, `msg.toolRounds` holds
 * ONLY real tool rounds, so we rebuild the synthetic rows here — on a COPY,
 * never mutating the canonical turn projection. Idempotent: if a live row exists for a
 * round (dedup key) we don't add a duplicate. */
/* ── Anchor-position a synthetic inject row inside a toolRounds array ──────
 * A mid-turn inject (steer / peer / async swarm) is CONSUMED at the model's
 * loop round `round_num`; the backend emits its chip event with
 * `round = round_num + 1` (1-based), while the REAL tool rounds of that same
 * loop iteration carry `llmRound = round_num` (0-based). So the row belongs
 * immediately ABOVE the first real round whose `llmRound === injectRound - 1`
 * (the top of the round that consumed it — "user speaks first, model responds
 * below"). `_spliceInjectRow` inserts it there; when no anchor round exists yet
 * (e.g. the inject landed before any tool ran this round) it falls back to the
 * tail. The row keeps `llmRound` UNSET so it never folds into the real round's
 * parallel-batch group (which would inflate the "N parallel calls" count) — it
 * renders as its own solo group that simply sorts above the anchor.
 * Mutates `arr` in place and returns it. */
function _spliceInjectRow(arr, row, anchorLlmRound) {
  if (!Array.isArray(arr)) return arr;
  const isSynthetic = (r) => r && (r._userSteerInject || r._peerInject
      || r._inboxInject || r._bgCommandInject || r._stallNudge);
  let at = -1;
  if (anchorLlmRound != null) {
    for (let i = 0; i < arr.length; i++) {
      const r = arr[i];
      if (r && !isSynthetic(r) && r.llmRound === anchorLlmRound) {
        at = i; break;
      }
    }
  }
  if (at >= 0) {
    arr.splice(at, 0, row);
    return arr;
  }
  /* Anchor round missing: the inject was consumed on a round that produced
   * no tool calls (e.g. the final prose-only round of a turn). Tail-dumping
   * the row after EVERY real round pushes it past the assistant's final
   * answer text, which reads as though the user steered after the reply.
   * Instead anchor it immediately AFTER the last real round — still above
   * the terminal prose, and truthful to "consumed at the end". */
  for (let i = arr.length - 1; i >= 0; i--) {
    const r = arr[i];
    if (r && !isSynthetic(r)) {
      arr.splice(i + 1, 0, row);
      return arr;
    }
  }
  arr.push(row);
  return arr;
}
if (typeof window !== "undefined") runtimeScope._spliceInjectRow = _spliceInjectRow;

/* Synthetic inject-row roundNums must be STABLE across render passes: the
 * live DOM sync keys groups (`S{roundNum}`) and slots (`data-prn`) by
 * roundNum, so deriving it from `out.length` re-keys the same chip on every
 * pass as real rounds stream in — each new key spawns a fresh DOM group and
 * the stale one is never collected (conv mt2x5y77kk19qc, 2026-08-21: one
 * intent-stall nudge rendered as THREE identical chips). Lane bases keep the
 * four lanes collision-free with each other and with real (small sequential)
 * roundNums; `+ injectRound` keeps one inject event's key fixed for the whole
 * turn, so rehydrate passes and live appends land on the SAME DOM node. */
const _INJECT_ROUND_BASE = { inbox: 9000000, peer: 9100000, steer: 9200000, stall: 9300000, bgcmd: 9400000 };
function _rehydrateInjectRows(msg, base) {
  if (!msg) return base;
  const swarm = Array.isArray(msg._inboxInjects) ? msg._inboxInjects : [];
  const peer = Array.isArray(msg._peerInjects) ? msg._peerInjects : [];
  const steer = Array.isArray(msg._userSteerInjects) ? msg._userSteerInjects : [];
  const bgcmd = Array.isArray(msg._bgCommandInjects) ? msg._bgCommandInjects : [];
  const stall = Array.isArray(msg._stallNudges) ? msg._stallNudges : [];
  if (!swarm.length && !peer.length && !steer.length && !bgcmd.length && !stall.length) return base;
  const out = base.slice();
  const _has = (pred) => out.some(pred);
  for (const s of swarm) {
    const rnd = s.round || 0;
    if (_has(r => r._inboxInject && r._inboxKey === "inbox:" + rnd)) continue;
    _spliceInjectRow(out, {
      roundNum: _INJECT_ROUND_BASE.inbox + rnd,
      status: "done",
      _inboxInject: true,
      _inboxKey: "inbox:" + rnd,
      inboxRound: rnd,
      inboxCount: s.count || 0,
      inboxAgentIds: Array.isArray(s.agentIds) ? s.agentIds.filter(Boolean) : [],
      inboxPreviews: Array.isArray(s.previews) ? s.previews : [],

      taskId: s.taskId ?? s._taskId,
      attemptId: s.attemptId ?? s._attemptId,
    }, rnd - 1);
  }
  for (const p of peer) {
    const rnd = p.round || 0;
    if (_has(r => r._peerInject && r._peerKey === "peer:" + rnd)) continue;
    _spliceInjectRow(out, {
      roundNum: _INJECT_ROUND_BASE.peer + rnd,
      status: "done",
      _peerInject: true,
      _peerKey: "peer:" + rnd,
      peerRound: rnd,
      peerCount: p.count || 0,
      peerPreviews: Array.isArray(p.previews) ? p.previews : [],

      taskId: p.taskId ?? p._taskId,
      attemptId: p.attemptId ?? p._attemptId,
    }, rnd - 1);
  }
  for (const s of steer) {
    if (s.deliveryState === 'queued') continue; // now owns a queued human Turn
    const rnd = s.round || 0;
    if (_has(r => r._userSteerInject && r._steerKey === "steer:" + rnd)) continue;
    _spliceInjectRow(out, {
      roundNum: _INJECT_ROUND_BASE.steer + rnd,
      status: "done",
      _userSteerInject: true,
      _steerKey: "steer:" + rnd,
      steerRound: rnd,
      steerCount: s.count || 0,
      steerPreviews: Array.isArray(s.previews) ? s.previews : [],
    }, rnd - 1);
  }
  for (const s of bgcmd) {
    const rnd = s.round || 0;
    if (_has(r => r._bgCommandInject && r._bgcmdKey === "bgcmd:" + rnd)) continue;
    _spliceInjectRow(out, {
      roundNum: _INJECT_ROUND_BASE.bgcmd + rnd,
      status: "done",
      _bgCommandInject: true,
      _bgcmdKey: "bgcmd:" + rnd,
      bgCommandRound: rnd,
      bgCommandCount: s.count || 0,
      bgCommandPreviews: Array.isArray(s.previews) ? s.previews : [],
    }, rnd - 1);
  }
  for (const s of stall) {
    const rnd = s.round || 0;
    if (_has(r => r._stallNudge && r._stallKey === "stall:" + rnd)) continue;
    _spliceInjectRow(out, {
      roundNum: _INJECT_ROUND_BASE.stall + rnd,
      status: "done",
      _stallNudge: true,
      _stallKey: "stall:" + rnd,
      stallRound: rnd,
      stallTool: s.tool || "",
      stallFailedRound: s.failedRound,
      stallBadge: s.badge || "",
      stallPrompt: s.prompt || "",
      stallMax: s.max || 1,
    }, rnd - 1);
  }
  return out;
}
if (typeof window !== "undefined") {
  runtimeScope._rehydrateInjectRows = _rehydrateInjectRows;
}


/* Conversation invalidation, catalog, cache statistics, Markdown, health, and
 * toast responsibilities live in their dedicated runtime sections. */
/* ===== migrated source: core/client_log_relay.js ===== */
/* Responsibility: relay the full browser console to logs/frontend.log.
   Entry: the installed runtimeScope.__clientLogRelay.flush port.
   Dependencies: native console/storage, typed demand clock, and late-bound
   apiUrl/push health.
   Contract: original console calls always win; 400 queued/200 per flush/800
   chars per line; outage batches fail soft without retry or recursive logs.
   Disable client-side with localStorage.tofu_client_log_relay='0'. */
(function () {
  'use strict';
  if (typeof window === 'undefined' || runtimeScope.__clientLogRelay) return;

  var MAX_BUF = 400;
  var MAX_FLUSH = 200;
  var MAX_MSG = 800;
  // The typed resolver preserves the 15/60-second direct/proxy profiles.
  var FLUSH_MS = clientLogFlushBaseDelayMs(document, location);
  var buf = [];
  var flushing = false;
  var urgentPending = false;
  var dropped = 0;
  var _flushScheduler = null;
  var sid = Date.now().toString(36) + Math.random().toString(36).slice(2, 8);

  function _enabled() {
    try { return localStorage.getItem('tofu_client_log_relay') !== '0'; }
    catch (e) { return true; }
  }

  function _push(lv, args) {
    var parts = [];
    for (var i = 0; i < args.length; i++) {
      var a = args[i];
      if (typeof a === 'string') { parts.push(a); continue; }
      if (a && typeof a === 'object' && typeof a.message === 'string') {
        parts.push(String(a.stack || ((a.name || 'Error') + ': ' + a.message)));
        continue;
      }
      try {
        var encoded = JSON.stringify(a);
        parts.push(encoded === undefined ? String(a) : encoded);
      }
      catch (e) { parts.push(String(a)); }
    }
    var msg = parts.join(' ');
    if (!msg) return;
    // Recursion guard: transport.ts logs onError:'null' failures without the URL,
    // so filter both the endpoint path and the server's relay failure message.
    if (msg.indexOf('/api/v4/logs/client') >= 0
        || msg.indexOf('browser log batch could not be durably stored') >= 0) return;
    if (msg.length > MAX_MSG) msg = msg.slice(0, MAX_MSG) + '…';
    var last = buf[buf.length - 1];
    if (last && last.lv === lv && last.msg === msg) {      // spam fold
      last.n = (last.n || 1) + 1;
    } else {
      buf.push({ t: Date.now(), lv: lv, msg: msg });
      if (buf.length > MAX_BUF) {
        buf.splice(0, buf.length - MAX_BUF);
        dropped++;
      }
    }
    if (_flushScheduler) _flushScheduler.demand();
  }

  ['log', 'info', 'warn', 'error'].forEach(function (fn) {
    var orig = console[fn];
    if (typeof orig !== 'function') return;
    console[fn] = function () {
      try { _push(fn === 'log' ? 'info' : fn, Array.prototype.slice.call(arguments)); }
      catch (e) { /* the relay never throws into app code */ }
      return orig.apply(console, arguments);
    };
  });

  function _relayUrl() {
    return (typeof apiUrl === 'function')
      ? apiUrl('/api/v4/logs/client') : '/api/v4/logs/client';
  }

  function flush(useBeacon) {
    if (!buf.length || flushing) return;
    if (typeof navigator !== 'undefined' && navigator.onLine === false) return;
    if (!useBeacon && !urgentPending && typeof pushGetLatency === 'function') {
      try {
        var network = pushGetLatency();
        if (network && (network.connected === false ||
            network.state === 'offline' || network.state === 'timeout')) return;
      } catch (e) { /* latency owner is optional during early boot */ }
    }
    if (!_enabled()) { buf.length = 0; return; }
    // Reserve one slot for the drop summary so the wire batch itself never
    // exceeds MAX_FLUSH (the remaining log line stays buffered for next time).
    urgentPending = false;
    var batch = buf.splice(0, Math.max(1, MAX_FLUSH - (dropped > 0 ? 1 : 0)));
    if (dropped > 0) {
      batch.unshift({ t: Date.now(), lv: 'warn',
        msg: '[client-log-relay] dropped ' + dropped + ' older line(s) — buffer cap' });
      dropped = 0;
    }
    var payload;
    try {
      payload = JSON.stringify({ session: sid, url: String(location.href), entries: batch });
    } catch (e) { return; }
    if (useBeacon && typeof navigator !== 'undefined' && navigator.sendBeacon) {
      try {
        navigator.sendBeacon(_relayUrl(), new Blob([payload], { type: 'application/json' }));
        if (_flushScheduler) _flushScheduler.demand();
        return;
      } catch (e) { /* fall through to fetch */ }
    }
    flushing = true;
    // Route through the ONE frontend→backend seam (the api.js isolation rule,
    // frontend/src): Api.logs.clientRelay carries
    // keepalive + silent-drop itself. Api absent = the bundle has not finished
    // evaluating (early pagehide) — drop the batch rather than hand-roll a
    // second channel (the never-amplify doctrine).
    var api = (typeof Api !== 'undefined' && Api.logs) || null;
    if (!api || typeof api.clientRelay !== 'function') { flushing = false; return; }
    var request;
    try { request = api.clientRelay(payload); }
    catch (e) { flushing = false; return; }
    return Promise.resolve(request).catch(function () {
      /* drop the batch — a down server must not be amplified by its own
       * telemetry; the next flush carries whatever is new. */
    }).then(function () { flushing = false; });
  }

  _flushScheduler = createClientLogFlushScheduler({
    baseDelayMs: FLUSH_MS,
    schedule: window,
    visibility: document,
    hasPending: function () { return buf.length > 0; },
    random: Math.random,
    flush: function () { return flush(false); },
  });
  if (typeof retainedCompositionLifecycle !== 'undefined') {
    retainedCompositionLifecycle.add(function () { _flushScheduler.destroy(); });
  }
  if (typeof window.addEventListener === 'function') {
    window.addEventListener('pagehide', function () { flush(true); });
  }

  runtimeScope.__clientLogRelay = {
    flush: function (options) {
      if (options && options.urgent === true) urgentPending = true;
      _flushScheduler.flushNow();
    },
    _buf: buf,
    _session: sid,
  };
})();
/* ===== migrated source: core/folders.js ===== */
/* ═══════════════════════════════════════════════════════════════════
   core/folders.js — extracted from core.js (split 2026-05-28)

   Folder CRUD: loadFolders, createFolder, updateFolder, deleteFolder, setConversationFolder, _migratePinnedToFolder.

   This file is concatenated by Vite's module graph AFTER the slim
   core.js shell — symbols share `window` scope so no exports needed.
   ═══════════════════════════════════════════════════════════════════ */

/* Bounded backoff retry for a failed FIRST folder load. Callers observe the
 * rejection for diagnostics, while this owner keeps the recovery lifecycle so
 * a transient fetch failure cannot hide the folder rail for the whole session.
 * The chain is self-cancelling: each attempt is a no-op once _foldersLoaded is
 * true (a success — from this retry, a create, or a cross-device push refresh —
 * flips it and the next scheduled tick returns early). */
let _folderLoadRetryTimer = 0;
let _folderLoadRetryAttempt = 0;
let _folderLoadFlight = null;
const _FOLDER_LOAD_RETRY_DELAYS = [1500, 4000, 10000, 30000];
function _scheduleFolderLoadRetry() {
  if (_foldersLoaded) return;                       // already recovered
  if (_folderLoadRetryTimer) return;                // a retry is already pending
  const delay = _FOLDER_LOAD_RETRY_DELAYS[
    Math.min(_folderLoadRetryAttempt, _FOLDER_LOAD_RETRY_DELAYS.length - 1)];
  _folderLoadRetryTimer = setTimeout(() => {
    _folderLoadRetryTimer = 0;
    if (_foldersLoaded) return;
    _folderLoadRetryAttempt++;
    Promise.resolve(loadFolders()).catch(e =>
      console.warn('[loadFolders] retry failed:', e && e.message));
  }, delay);
}

function _clearFolderLoadRetry() {
  if (_folderLoadRetryTimer) clearTimeout(_folderLoadRetryTimer);
  _folderLoadRetryTimer = 0;
  _folderLoadRetryAttempt = 0;
}

const _folderPresetMutations = createFolderPresetMutations({
  list: () => _folders,
  replace: rows => { _folders = rows; },
  create: (...args) => Api.folders.create(...args),
  update: (id, fields) => Api.folders.update(id, fields),

  remove: id => Api.folders.remove(id),
});

async function _loadFoldersOnce() {

  try {
    // Stale deliveries trigger a fresh read inside this same single flight.
    // Only a complete, current list may mark the catalog loaded.
    await _folderPresetMutations.loadConfirmed(() => Api.folders.list());
  } catch (e) {
    console.warn('[loadFolders] fetch failed — keeping current folders:', e.message);
    if (!_foldersLoaded) {
      /* First load failed: the sidebar stays fail-open and this existing
       * bounded chain heals it after connectivity returns. */
      _scheduleFolderLoadRetry();
    }
    throw e;
  }
  _foldersLoaded = true;
  _clearFolderLoadRetry();
  /* Trigger sidebar re-render so folder tabs appear immediately.
   *   On init, loadFolders() runs in parallel with loadConversationCatalog().
   *   If conversations arrived first, the sidebar rendered with foldersReady=false
   *   (hiding foldered convs). Now that folders are ready, re-render to show them. */
  if (typeof renderConversationList === 'function') renderConversationList();
  return _folders;
}

function loadFolders() {
  if (_folderLoadFlight) return _folderLoadFlight;
  const flight = _loadFoldersOnce();
  _folderLoadFlight = flight;
  const release = () => {
    if (_folderLoadFlight === flight) _folderLoadFlight = null;
  };
  flight.then(release, release);
  return flight;
}

function invalidateFolderProjection() {
  _folderPresetMutations.invalidate();
}

async function createFolder(name, color, projectPaths = [], readOnlyPaths = []) {
  const folder = await _folderPresetMutations.create(name, color, projectPaths, readOnlyPaths);
  // A create ACK confirms one record, not the complete initial catalog.
  if (!_foldersLoaded) {
    void loadFolders().catch(e => console.warn('[Folders] post-create refresh:', e.message));
  }
  renderConversationList();
  return folder;
}

/* Resolve the default project roots a folder contributes to a brand-new
 * conversation created inside it. A conversation created while a folder tab
 * is active inherits every bound root (the first is the primary project, the
 * rest become extra roots) so the user does not re-enter them per chat; an
 * empty list means the conversation starts unbound. Reads `projectPaths[]`
 * first and falls back to the legacy scalar `projectPath` for folders written
 * before the multi-root model. */
function folderDefaultProjectPaths(folderId) {
  const f = folderId ? getFolderById(folderId) : null;
  if (!f) return [];
  return folderPresetWorkspace(f).projectPaths;
}


function folderDefaultWorkspace(folderId) {
  return folderPresetWorkspace(folderId ? getFolderById(folderId) : null);
}

async function updateFolder(folderId, updates) {
  // The editor paints its local draft immediately. Only confirmed presets may
  // be inherited; failures must reach that editor, not disappear behind a toast.
  const updated = await _folderPresetMutations.update(folderId, updates);
  renderConversationList();
  return updated;
}

async function deleteFolder(folderId) {
  if (!getFolderById(folderId)) return false;
  // Keep the grouping and assignments intact while confirmation is pending.
  // A rejection reaches the dialog with no whole-record rollback race.
  await _folderPresetMutations.remove(folderId);
  for (const c of conversations) {
    if (c.folderId !== folderId) continue;
    c.folderId = null;
    ConvCache.put(c);
    Api.conversations.patchSettings(c.id, { folderId: null })
      .catch(e => console.warn('[deleteFolder] assignment sync failed:', e.message));
  }
  if (_activeFolderId === folderId) _activeFolderId = null;
  reconcileConversationCatalogMetadata(null);
  renderConversationList();
  return true;
}

function setConversationFolder(convId, folderId) {
  const c = getConvById(convId);
  if (!c) return;
  c.folderId = folderId || null;
  reconcileConversationCatalogMetadata(null);
  renderConversationList();
  /* Folder assignment is settings-plane data. Persist it through the
   * lightweight PATCH endpoint; transcript state is never involved. */
  Api.conversations.patchSettings(convId, { folderId: c.folderId })
    .catch(e => console.warn('[setConversationFolder] PATCH failed:', e.message));
  /* Write through to the metadata cache so a refresh cannot replay a stale
   * folderId while the authoritative catalog request is in flight. */
  ConvCache.put(c);
}

function getFolders() { return _folders; }
function getFolderById(id) { return _folders.find(f => f.id === id); }
function areFoldersLoaded() { return _foldersLoaded; }

/* ── Folder View Mode: when set, sidebar shows only this folder's conversations ── */
let _activeFolderId = null;
/* Tracks the in-flight member fetch per folder so the sidebar can show a
 * loading affordance (C4) and so a genuine empty folder (totalCount 0) is
 * distinguished from "members not loaded yet". */
let _folderMembersLoading = null;   // folderId currently being fetched, or null
const _folderMembersLoaded = new Set();  // folderIds whose members were merged
function getActiveFolderId() { return _activeFolderId; }

/**
 * Fetch a folder's members from the server (resolved by real folderId,
 * independent of the top-N sidebar window) and INCREMENTALLY merge them into
 * the in-memory `conversations` array. Members that sort past the sidebar cap —
 * and were therefore never in the sidebar's top-N list — become visible here.
 *
 * The merge is delegated to mergeConversationCatalogRows so it reuses the id-keyed
 * catalog merge path: an already-present conversation keeps its lifecycle
 * metadata; a new member is added as a visibility-gate-passing shell.
 */
async function loadFolderMembers(id) {
  if (!id) return;
  _folderMembersLoading = id;
  if (typeof renderConversationList === 'function') renderConversationList();
  try {
    const env = typeof Api !== 'undefined' && Api.conversations && Api.conversations.listByFolder
      ? await Api.conversations.listByFolder(id) : null;
    const rows = env && Array.isArray(env.items) ? env.items : [];
    if (typeof mergeConversationCatalogRows === 'function') {
      mergeConversationCatalogRows(rows);
    }
    _folderMembersLoaded.add(id);
  } catch (e) {
    console.warn('[loadFolderMembers] fetch failed for folder=%s: %s', id, e && e.message);
  } finally {
    if (_folderMembersLoading === id) _folderMembersLoading = null;
    if (typeof renderConversationList === 'function') renderConversationList();
  }
}

function setActiveFolderId(id) {
  _activeFolderId = id || null;
  renderConversationList();
  /* Fetch the folder's real members on first entry so a folder whose members
   * all sort past the sidebar window still shows them. Fire-and-forget: the
   * synchronous render above shows whatever is already in memory + a loading
   * affordance; loadFolderMembers re-renders when the merge lands. */
  if (_activeFolderId && !_folderMembersLoaded.has(_activeFolderId)) {
    loadFolderMembers(_activeFolderId);
  }
}

function _convSorter(a, b) {
  /* Date group FIRST so sections never interleave; the helpers live next to
   * _convDateGroupKey in ui/conversation_list.js. */
  const ga = _convGroupRank(a);
  const gb = _convGroupRank(b);
  if (ga !== gb) return ga - gb;
  /* Active (streaming / generating) conversations float to the top OF
   *   THEIR DATE GROUP so they are never pushed out of view when other
   *   conversations update — without breaking group contiguity. */
  const aAct = typeof convIsBusy === 'function' && convIsBusy(a) ? 1 : 0;
  const bAct = typeof convIsBusy === 'function' && convIsBusy(b) ? 1 : 0;
  if (aAct !== bAct) return bAct - aAct;
  return (b.updatedAt || b.createdAt || 0) - (a.updatedAt || a.createdAt || 0);
}

/**
 * Auto-migrate pinned conversations to a "⭐ 置顶" folder.
 * Called once after both loadFolders() and loadConversationCatalog() complete.
 * Creates the folder only if pinned convs exist and they aren't already in a folder.
 */
async function _migratePinnedToFolder() {
  const pinnedConvs = conversations.filter(c => c.pinned && !c.folderId);
  if (pinnedConvs.length === 0) return;

  // Check if "⭐ 置顶" folder already exists (from a previous migration)
  let starFolder = _folders.find(f => f.name === '⭐ 置顶');
  if (!starFolder) {
    starFolder = await createFolder('⭐ 置顶', '#f59e0b');
    if (!starFolder) { console.warn('[Folders] Failed to create migration folder'); return; }
  }

  for (const c of pinnedConvs) {
    c.folderId = starFolder.id;
    c.pinned = false;
    c.pinnedAt = 0;
    /* Pinned/folder migration is settings-plane data. */
    Api.conversations.patchSettings(c.id, { folderId: c.folderId, pinned: false, pinnedAt: 0 })
      .catch(e => console.warn('[Folders] Migration PATCH failed:', e.message));
    ConvCache.put(c);
  }
  reconcileConversationCatalogMetadata(null);
  renderConversationList();
  console.info('[Folders] Migrated %d pinned conversations to "⭐ 置顶" folder', pinnedConvs.length);
}
// Migrate legacy sessionStorage keys (chatui_* → tofu_*) once per page load.
// Keeps users who reload during the rename rollout from losing their active conv.
(function _migrateLegacyStorageKeys() {
  try {
    const _legacyMap = { 'chatui_activeConvId': 'tofu_activeConvId' };
    for (const [legacy, canonical] of Object.entries(_legacyMap)) {
      const v = sessionStorage.getItem(legacy);
      if (v != null && sessionStorage.getItem(canonical) == null) {
        sessionStorage.setItem(canonical, v);
        sessionStorage.removeItem(legacy);
      }
    }
  } catch (_e) { /* sessionStorage may be disabled — no-op */ }
})();
/* ===== migrated source: core/cost.js ===== */
/* ═══════════════════════════════════════════════════════════════════
   core/cost.js — extracted from core.js (split 2026-05-28)

   Per-message cost calculation: legacy preset migration and a bounded,
   server-authoritative calcCostCny batch fallback.

   This file is concatenated by Vite's module graph AFTER the slim
   core.js shell — symbols share `window` scope so no exports needed.
   ═══════════════════════════════════════════════════════════════════ */

// Migrate: legacy preset/effort keys → config.model (actual model_id)
// Old configs stored brand keys like "qwen", "gemini", "opus".
// New design stores the actual model_id directly in config.model.
const _LEGACY_PRESET_TO_MODEL = {
  'qwen': 'qwen3.6-plus', 'low': 'qwen3.6-plus',
  'gemini': 'gemini-3-flash-preview', 'gemini_flash': 'gemini-3-flash-preview',
  'minimax': 'MiniMax-M2.7', 'doubao': 'Doubao-Seed-2.0-pro',
  'opus': 'aws.claude-opus-4.7',
  'xhigh': 'aws.claude-opus-4.7',
  'medium': 'aws.claude-opus-4.7', 'high': 'aws.claude-opus-4.7', 'max': 'aws.claude-opus-4.7',
  // Early GPT-5.6 integration mistakenly represented Pro reasoning as a
  // separate SKU; the canonical form is gpt-5.6 + reasoning.mode='pro'.
  'gpt-5.6-pro': 'gpt-5.6',
};
if (!config.model || config.model === serverModel) {
  // Try migrating from old preset/effort keys
  const _oldPreset = config.preset || config.effort || config.thinkingEffort || '';
  if (_oldPreset && _LEGACY_PRESET_TO_MODEL[_oldPreset]) {
    config.model = _LEGACY_PRESET_TO_MODEL[_oldPreset];
  }
  if (!config.model) {
    /* Nothing stored anywhere: seed the pre-config placeholder as a PAINT
     * value only. Marking it provisional keeps whole-config persists (see
     * _configForPersist) from laundering a model the user never picked into
     * storage — the hardcoded placeholder may not exist in this deployment's
     * providers at all (aws.claude-opus-4.8 on a kimi-only deployment). */
    config.model = serverModel;
    config._modelIsProvisional = true;
  }
}
// Migrate thinking depth from compound presets
if (['medium','high','xhigh','max'].includes(config.preset) && !config.thinkingDepth) {
  config.thinkingDepth = config.preset;
}
delete config.effort; // clean up legacy key
delete config.preset; // clean up — no longer used
if (!config.defaultThinkingDepth) config.defaultThinkingDepth = 'medium';  // always set — no downstream || 'medium' needed
if (!config.thinkingDepth) config.thinkingDepth = config.defaultThinkingDepth;
// Migrate legacy hardcoded imageMaxWidth=1024 (the bug behind the "uploaded
// images are blurry" complaint). Old default was 1024+JPEG q=0.85, more
// aggressive than the backend's 2048+q=0.90 — so the client always won and
// the backend's better policy never applied. Now: 0 = follow server policy.
// Users who *intentionally* set a tighter cap keep their value.
if (config.imageMaxWidth === 1024) config.imageMaxWidth = 0;
// Auto-translate: send Chinese→English to LLM, show bilingual.
// Default OPT-IN (OFF) — matches the backend canonical
// lib.conv_config.AUTO_TRANSLATE_DEFAULT so the toolbar toggle display and
// every trigger path agree (the historical three-way default split).
let autoTranslate = _safeJsonParse(
  (() => {
    try { return localStorage.getItem("claude_auto_translate"); }
    catch (_) { return null; }
  })(),
  false,
);

let projectState = {
  active: false,
  path: "",
  fileCount: 0,
  dirCount: 0,
  totalSize: 0,
  languages: {},

  scanning: false,
  scanProgress: "",
  scanDetail: "",
  scannedAt: 0,
  extraRoots: [],  // [{name, path, fileCount, dirCount, totalSize, scanning}]
};
/* Write mode: default AUTO (no approval prompts) everywhere. A per-conversation
 * Manual override lives on conv.autoApply — restored on conv switch by
 * restoreConversationSettingsToComposer and persisted via
 * captureActiveConversationSettings. (Replaces the old
 * global localStorage `claude_auto_apply` switch, which made EVERY conversation
 * Manual once toggled and could never express a per-conv choice.) */
let autoApplyWrites = true;

// NOTE: the old client-side `pricingData` + `loadPricing()` pair was removed
// (2026-06) — it fetched /api/v4/pricing into a write-only variable and called
// a `_updatePricingDisplay()` that no longer exists. Cost math is now
// server-authoritative (packages/tofu-core-utils/src/cost_engine.rs + packages/tofu-core-utils/src/pricing via calcCostCny), and the
// settings model-picker reads `_modelPricingCache` (from /api/server-config),
// not this. Nothing consumed `pricingData`.

/* ── Pricing tables (server-side authoritative) ───────────────────────
 * Cost-from-usage math now lives in packages/tofu-core-utils/src/cost_engine.rs (port of the old
 * calcCostCny). The ONLY pricing data we still keep client-side is the
 * { model_id → {input, output} } map used by settings.js to render the
 * pricing column in the model picker — settings UI is display-only.
 *
 * The per-provider override map (`_providerPricingCache`) and the
 * per-tier Qwen / Gemini / MiniMax / Doubao tables that previously
 * lived here have all moved server-side (packages/tofu-core-utils/src/pricing).  Removing
 * them dropped ~70 lines of duplicate state out of the bundle.
 */
let _modelPricingCache = null;  // populated from /api/server-config (settings.js display)
// ── Cost calculation (server-authoritative) ──
//
// Pricing policy lives in packages/tofu-core-utils/src/cost_engine.rs + packages/tofu-core-utils/src/pricing. The browser uses only:
//   POST /api/v4/messages/cost/batch  → one batch for synchronous render misses
//
// Render paths call calcCostCny(usage, model, provider) synchronously.
// Behaviour:
//   - Cache hit  → return cached cost dict immediately.
//   - Cache miss → join the bounded micro-batch, return null. One
//                  authoritative repaint picks up every landed entry.
//   - Trivial 0  → return null (matches old behaviour).
//
// A Surface render is synchronous, so every miss in that call stack joins the
// same microtask batch instead of creating one request per historical Turn.

const _costCache = new Map();          // fp → cost dict (or null for "no charge")
const _costPending = new Set();        // fp values owned by an in-flight batch
const _costBatchQueue = new Map();     // fp → one pending server item
const _COST_CACHE_MAX = 512;
const _COST_BATCH_MAX = 512;
let _costBatchScheduled = false;

function _usageCountsForCost(usage) {
  if (!usage || typeof usage !== 'object') return { inp: 0, out: 0, cw: 0, cr: 0, thk: 0 };
  if (typeof normalizeTokenUsage === 'function') {
    const n = normalizeTokenUsage(usage);
    return {
      inp: n.totalInputTokens ?? n.inputTokens ?? 0,
      out: n.outputTokens ?? 0,
      cw: n.cacheWriteTokens ?? 0,
      cr: n.cacheReadTokens ?? 0,
      thk: n.thinkingTokens ?? 0,
    };
  }
  return {
    inp: usage.prompt_tokens || usage.input_tokens || usage.inputTokens || 0,
    out: usage.completion_tokens || usage.output_tokens || usage.outputTokens || 0,
    cw: usage.cache_write_tokens || usage.cache_creation_input_tokens || 0,
    cr: usage.cache_read_tokens || usage.cache_read_input_tokens || 0,
    thk: usage.reasoning_tokens || usage.thinking_tokens || 0,
  };
}

function _costFingerprint(usage, modelId, providerId) {
  if (!usage) return '';
  const { inp, out, cw, cr, thk } = _usageCountsForCost(usage);
  // Order-stable, compact key. Token counts uniquely identify the math.
  return [modelId || '', providerId || '', inp, out, cw, cr, thk].join('|');
}

function _resolveModelId(modelOrPreset) {
  let modelId = modelOrPreset || '';
  if (_LEGACY_PRESET_TO_MODEL[modelId]) modelId = _LEGACY_PRESET_TO_MODEL[modelId];
  return modelId;
}

function _capCostCache() {
  // Map preserves insertion order. Keep the declared ceiling exact even if a
  // whole render batch lands at once.
  while (_costCache.size > _COST_CACHE_MAX) {
    const oldest = _costCache.keys().next().value;
    if (oldest === undefined) break;
    _costCache.delete(oldest);
  }
}

async function _flushCostBatch() {
  _costBatchScheduled = false;
  const entries = Array.from(_costBatchQueue.entries());
  _costBatchQueue.clear();
  if (!entries.length) return;

  for (const [fp] of entries) _costPending.add(fp);
  let landed = false;
  try {
    const body = await Api.conversations.costBatch(
      entries.map(([, item]) => item),
    );
    const costs = body && Array.isArray(body.costs) ? body.costs : null;
    // An incomplete response is not authority for the omitted entries. Leave
    // every miss retryable on a later natural render instead of caching it as
    // a fabricated no-charge result.
    if (!costs || costs.length !== entries.length) return;
    for (let i = 0; i < entries.length; i++) {
      _costCache.set(entries[i][0], costs[i] || null);
    }
    _capCostCache();
    landed = true;
  } catch (_) {
    // Cost is display-only. A transport failure must not disturb the Turn;
    // the missing entry remains retryable on a later render.
  } finally {
    for (const [fp] of entries) _costPending.delete(fp);
  }

  if (!landed) return;
  const conversationId = typeof activeConvId !== 'undefined' ? activeConvId : null;
  if (conversationId
      && typeof runtimeScope.requestAuthoritativeConversationRender === 'function') {
    runtimeScope.requestAuthoritativeConversationRender(
      conversationId, { force: false, forceScroll: false },
    );
  }
}

function _queueCostLookup(fp, usage, modelId, providerId) {
  if (!fp || _costCache.has(fp) || _costPending.has(fp)
      || _costBatchQueue.has(fp)) return;
  // ConversationSurface renders at most 80 Turns. The higher fixed ceiling
  // also accommodates a lazily opened round breakdown while keeping both the
  // queue and one request bounded. Overflow stays retryable after repaint.
  if (_costBatchQueue.size >= _COST_BATCH_MAX) return;
  _costBatchQueue.set(fp, {
    usage,
    model: modelId,
    provider_id: providerId || null,
  });
  if (_costBatchScheduled) return;
  _costBatchScheduled = true;
  Promise.resolve().then(_flushCostBatch);
}

/**
 * Synchronous cost lookup. Returns the cached dict, or null when:
 *   - usage is empty / all zeros (no charge — matches JS old behaviour);
 *   - the value isn't in the cache yet (a fetch is kicked off).
 *
 * Render paths can call this on every redraw without flooding the network;
 * once the fetch resolves, the next render gets the value.
 */
function calcCostCny(usage, modelOrPreset, providerId) {
  if (!usage) return null;
  // Trivial-zero short-circuit (avoid even a fetch round-trip).
  const { inp, out, cw, cr, thk } = _usageCountsForCost(usage);
  if (inp === 0 && out === 0 && cw === 0 && cr === 0 && thk === 0) return null;

  const modelId = _resolveModelId(modelOrPreset);
  const fp = _costFingerprint(usage, modelId, providerId);
  if (_costCache.has(fp)) return _costCache.get(fp);
  if (_costPending.has(fp)) return null;
  _queueCostLookup(fp, usage, modelId, providerId);
  return null;
}
function formatCny(val) {
  if (val >= 1) return "¥" + val.toFixed(2);
  if (val >= 0.01) return "¥" + val.toFixed(3);
  return "¥" + val.toFixed(4);
}
/* ===== migrated source: core/debug_state.js ===== */
/* Post-boot diagnostics proxy; collection, bounds, and lifecycle live in
 * `core/debug-runtime-owner.ts` loaded right after first paint (or on first error). */
let _debugRuntimeOwner = null;
let _debugRuntimeLoading = null;
let _debugRuntimeDisposed = false;
const _earlyDiagRing = [];
const _pendingClientErrors = [];
const _pendingDebugSnapshots = [];
const _earlyDebugCache = Object.create(null);
const _earlyDebugRequests = Object.create(null);
runtimeScope.__tofuDiagRing = _earlyDiagRing;

function _ensureDebugRuntimeOwner() {
  if (_debugRuntimeOwner) return Promise.resolve(_debugRuntimeOwner);
  if (_debugRuntimeDisposed) return Promise.resolve(null);
  if (!_debugRuntimeLoading) {
    _debugRuntimeLoading = import('../core/debug-runtime-owner').then(({ createDebugRuntimeOwner }) => {
      if (_debugRuntimeDisposed) return null;
      const owner = createDebugRuntimeOwner({
        now: () => Date.now(),
        writeConsole: (level, message) => console.log(`[${level}]`, message),
        warnConsole: (message, error) => console.warn(message, error),
        currentUrl: () => location.href,
        userAgent: () => navigator.userAgent,
        conversationCount: () => conversations?.length || 0,
        report: (payload) => Api.clientError.report(payload),
        subscribeError: (listener) => {
          window.addEventListener('error', listener);
          return () => window.removeEventListener('error', listener);
        },
        subscribeUnhandledRejection: (listener) => {
          window.addEventListener('unhandledrejection', listener);
          return () => window.removeEventListener('unhandledrejection', listener);
        },
        resolveClipboardWrite: () => {
          const clipboard = typeof navigator !== 'undefined' ? navigator.clipboard : null;
          return clipboard?.writeText ? (text) => clipboard.writeText(text) : null;
        },
        createClipboardTextarea: () => document.createElement('textarea'),
        appendClipboardTextarea: (textarea) => document.body.appendChild(textarea),
        removeClipboardTextarea: (textarea) => textarea.remove(),
        executeClipboardCopy: () => { document.execCommand('copy'); },
        activeConversationId: () => activeConvId,
        conversations: () => conversations,
        config: () => config,
        visible: () => Boolean(debugVisible),
        setVisible: (value) => { debugVisible = value; },
        readTurnState: (conversationId) =>
          runtimeScope.ConversationTurnRead?.state?.(conversationId),
      });
      owner.start();
      if (typeof window !== 'undefined' && typeof window.removeEventListener === 'function') {
        window.removeEventListener('error', _onEarlyWindowError);
        window.removeEventListener('unhandledrejection', _onEarlyUnhandledRejection);
      }
      if (_earlyDiagRing.length) {
        owner.diagnosticRing.push(..._earlyDiagRing);
        if (owner.diagnosticRing.length > 80) {
          owner.diagnosticRing.splice(0, owner.diagnosticRing.length - 80);
        }
      }
      runtimeScope.__tofuDiagRing = owner.diagnosticRing;
      Object.assign(owner.shellState.cache, _earlyDebugCache);
      Object.assign(owner.shellState.requests, _earlyDebugRequests);
      _debugRuntimeOwner = owner;
      while (_pendingDebugSnapshots.length) {
        const [taskId, snapshot] = _pendingDebugSnapshots.shift();
        owner.shellState.recordSnapshot(taskId, snapshot);
      }
      while (_pendingClientErrors.length) {
        const [msg, extra] = _pendingClientErrors.shift();
        owner.reportClientError(msg, extra);
      }
      return owner;
    }).catch((error) => {
      _debugRuntimeLoading = null;
      console.warn('[DebugRuntime] lazy load failed:', error);
      return null;
    });
  }
  return _debugRuntimeLoading;
}

const _onEarlyWindowError = (event) => {
  if (_debugRuntimeOwner) return;
  _reportClientError(`[uncaught] ${String(event?.message ?? '')}`, {
    source: event?.filename,
    line: event?.lineno,
    col: event?.colno,
    stack: String(event?.error?.stack ?? '').slice(0, 1000),
  });
};
const _onEarlyUnhandledRejection = (event) => {
  if (_debugRuntimeOwner) return;
  const reason = event?.reason;
  _reportClientError(`[unhandledRejection] ${String(reason?.message ?? reason ?? 'unknown')}`, {
    stack: String(reason?.stack ?? '').slice(0, 1000),
  });
};
if (typeof window !== 'undefined' && typeof window.addEventListener === 'function') {
  window.addEventListener('error', _onEarlyWindowError);
  window.addEventListener('unhandledrejection', _onEarlyUnhandledRejection);
}
retainedCompositionLifecycle.add(() => {
  _debugRuntimeDisposed = true;
  if (typeof window !== 'undefined' && typeof window.removeEventListener === 'function') {
    window.removeEventListener('error', _onEarlyWindowError);
    window.removeEventListener('unhandledrejection', _onEarlyUnhandledRejection);
  }
  _debugRuntimeOwner?.dispose();
  _debugRuntimeOwner = null;
});

function debugLog(message, level = 'INFO') {
  if (_debugRuntimeOwner) {
    _debugRuntimeOwner.debugLog(message, level);
    return;
  }
  console.log(`[${level}]`, message);
  const line = `[${new Date().toISOString()}] [${level}] ${String(message ?? '').slice(0, 4000)}`;
  _earlyDiagRing.push(line);
  if (_earlyDiagRing.length > 80) _earlyDiagRing.shift();
}

function _reportClientError(message, extra) {
  if (_debugRuntimeOwner) {
    _debugRuntimeOwner.reportClientError(message, extra);
    return;
  }
  _pendingClientErrors.push([message, extra]);
  void _ensureDebugRuntimeOwner();
}

function _safeClipboardWrite(text) {
  if (_debugRuntimeOwner) return _debugRuntimeOwner.safeClipboardWrite(text);
  const value = String(text ?? '');
  const clipboard = typeof navigator !== 'undefined' ? navigator.clipboard : null;
  if (clipboard?.writeText) {
    return clipboard.writeText(value).catch(() =>
      _ensureDebugRuntimeOwner().then((owner) => owner?.safeClipboardWrite(value)));
  }
  return _ensureDebugRuntimeOwner().then((owner) => owner?.safeClipboardWrite(value));
}

function _riTaskIdForRound(round) {
  if (_debugRuntimeOwner) return _debugRuntimeOwner.taskIdForRound(round);
  if (round && typeof round === 'object') {
    const direct = round.taskId ?? round._taskId;
    if (direct) return String(direct);
  }
  return '';
}

const DebugShellState = Object.freeze({
  get activeConversationId() {
    return _debugRuntimeOwner ? _debugRuntimeOwner.shellState.activeConversationId : activeConvId;
  },
  get conversations() {
    return _debugRuntimeOwner ? _debugRuntimeOwner.shellState.conversations : conversations;
  },
  get config() {
    return _debugRuntimeOwner ? _debugRuntimeOwner.shellState.config : config;
  },
  get visible() {
    return _debugRuntimeOwner ? _debugRuntimeOwner.shellState.visible : Boolean(debugVisible);
  },
  set visible(value) {
    if (_debugRuntimeOwner) _debugRuntimeOwner.shellState.visible = Boolean(value);
    else debugVisible = Boolean(value);
  },
  get cache() {
    return _debugRuntimeOwner ? _debugRuntimeOwner.shellState.cache : _earlyDebugCache;
  },
  get requests() {
    return _debugRuntimeOwner ? _debugRuntimeOwner.shellState.requests : _earlyDebugRequests;
  },
  recordSnapshot(taskId, snapshot) {
    if (_debugRuntimeOwner) {
      _debugRuntimeOwner.shellState.recordSnapshot(taskId, snapshot);
      return;
    }
    _pendingDebugSnapshots.push([taskId, snapshot]);
    void _ensureDebugRuntimeOwner();
  },
  reportError: _reportClientError,
});

// Post-boot passive diagnostics: load crash journal + responsiveness monitor
// right after first paint so startup pays zero bytes while keeping continuous
// crash breadcrumb and freeze telemetry active.
let _pageCrashJournal = null;
let _disposePageCrashInputs = null;
let _bootReadySeen = false;
let _pendingCrashesDispatched = false;
const _sendPendingPageCrashes = () => {
  _bootReadySeen = true;
  if (!_pageCrashJournal || _pendingCrashesDispatched) return;
  _pendingCrashesDispatched = true;
  // Another tab's record is reported only to its own owner.
  void initCurrentUserId()
    .then((ownerId) => _pageCrashJournal.noteOwner(ownerId))
    .then(() => _pageCrashJournal.sendPending((report) => Api.clientCrash.report(report).catch((error) => {
      // The server refused the report itself; resending it cannot succeed.
      if (error?.status === 400 || error?.status === 413) return null;
      throw error;
    })));
};
window.addEventListener('tofu:boot-ready', _sendPendingPageCrashes);

let _responsivenessDisposed = false;
let _responsivenessInteractions = null;
let _responsivenessMonitor = null;
const _startPostBootResponsiveness = () => {
  if (_responsivenessDisposed) return;
  void _ensureDebugRuntimeOwner();
  void Promise.all([
    import('../core/page-crash-journal'),
    import('../core/page-crash-origin'),
    import('../core/browser-interaction-context'),
    import('../core/browser-responsiveness-monitor'),
  ]).then(([
    {
      crashContext, crashEnvironment, freezeEvidenceFromReport,
      installPageCrashInputs, newPageInstanceId, startPageCrashJournal,
    },
    { browserSessionId },
    { createBrowserInteractionContext },
    { responsivenessContext, startBrowserResponsivenessMonitor },
  ]) => {
    if (_responsivenessDisposed) return;
    _pageCrashJournal = startPageCrashJournal({
      storage: window.sessionStorage,
      lifecycle: window,
      wasDiscarded: () => Boolean(document.wasDiscarded),
      hasOpener: () => Boolean(window.opener),
      navigationType: () => performance.getEntriesByType?.('navigation')?.[0]?.type || '',
      now: () => Date.now(),
      newInstanceId: () => newPageInstanceId(crypto),
      environment: () => crashEnvironment(navigator, document),
      context: () => crashContext(location.hash, activeConvId,
        runtimeScope.ConversationTurnRead?.state?.(activeConvId)),
      crashReport: window.crashReport || null,
      originStorage: resolveBrowserLocalStorage() ?? null,
      locks: navigator.locks ?? null,
      browserSession: () => browserSessionId(document, () => newPageInstanceId(crypto),
        location.protocol === 'https:'),
      visibility: document,
    });
    _disposePageCrashInputs = installPageCrashInputs(_pageCrashJournal, window, console);
    if (_bootReadySeen) _sendPendingPageCrashes();

    _responsivenessInteractions = createBrowserInteractionContext(document, () => performance.now());
    _responsivenessMonitor = startBrowserResponsivenessMonitor({
      now: () => performance.now(),
      wallNow: () => Date.now(),
      schedule: window,
      lifecycle: window,
      interactionContext: (startMs, endMs) => _responsivenessInteractions.context(startMs, endMs),
      timeOriginMs: performance.timeOrigin,
      visibility: document,
      observe: (type, receive) => {
        if (typeof PerformanceObserver === 'undefined'
            || !PerformanceObserver.supportedEntryTypes.includes(type)) return null;
        const observer = new PerformanceObserver((list) => receive(list.getEntries()));
        observer.observe({ type, buffered: false });
        return { disconnect: () => observer.disconnect(), takeRecords: () => observer.takeRecords() };
      },
      context: () => responsivenessContext(activeConvId,
        runtimeScope.ConversationTurnRead?.state?.(activeConvId)),
      memory: () => performance.memory ?? null,
      domElementCount: () => document.getElementsByTagName('*').length,
      report: (message) => {
        console.warn(message);
        const evidence = freezeEvidenceFromReport(message);
        if (evidence) _pageCrashJournal?.recordFreeze(evidence);
        runtimeScope.__clientLogRelay?.flush({ urgent: true });
      },
    });
  }).catch((error) => {
    console.warn('[ResponsivenessMonitor] lazy load failed:', error);
  });
};
if (typeof window !== 'undefined' && typeof requestAnimationFrame === 'function') {
  requestAnimationFrame(() => _startPostBootResponsiveness());
} else {
  queueMicrotask(_startPostBootResponsiveness);
}
retainedCompositionLifecycle.add(() => {
  _responsivenessDisposed = true;
  window.removeEventListener('tofu:boot-ready', _sendPendingPageCrashes);
  _disposePageCrashInputs?.();
  _responsivenessMonitor?.dispose();
  _responsivenessInteractions?.dispose();
});
/* ===== migrated source: core/brand_logo.js ===== */
/* ═══════════════════════════════════════════════════════════════════
   core/brand_logo.js — THE single source of the brand mascot URL

   CACHE-BUST is the whole job. Every reference to the welcome mascot used to
   be a bare `static/icons/tofu-welcome.svg`, and the server serves icons with
   `cache-control: public, max-age=86400`. So any change to the file was
   invisible for up to 24h — a logo rollback looked like it "didn't happen",
   and the owner spent a day looking at art that had already been reverted.
   Role icons already solved this with a `?v=` token (orchestration-catalog.js
   `_ORCH_ICON_VER`); the main logo did not. `LOGO_VER` below is that token.
   Bump it whenever the art changes.

   ── ONE MASCOT, NO SWITCHING (owner decision, 2026-07-29) ──────────────
   This module briefly carried a skin registry so candidate mascots could be
   worn at runtime and judged in place. That mechanism is GONE, by explicit
   instruction: "I only want the original version … the others are too ugly
   and there is really no need to switch." It is the THIRD veto of mascot
   switching (the +40% redraw and the A2 soft-edge were each approved from a
   contact sheet and then reversed once live; the project-bar pet's in-bar
   switcher was cut for the same reason).

   So: do NOT reintroduce a skin list, a Settings picker, or a localStorage
   preference here. Judging brand art still requires seeing it in place — but
   the way to do that is to swap the shipped asset behind a bumped LOGO_VER
   on a branch, not to ship a wardrobe to users. packages/tofu-mcp/tests
   holds this as a ratchet: the module must resolve exactly one URL.

   Every render site MUST go through brandLogoImgAttrs() (or, for the two
   static tags in index.html, carry the same `?v=` token) — a hand-written
   bare path silently loses the cache-bust, which is the one failure this
   module exists to prevent.

   This file is concatenated by Vite's module graph; symbols share the global
   window scope. No exports.
   ═══════════════════════════════════════════════════════════════════ */

(function () {
  /* Bump on every change to the mascot art (defeats the 24h icon cache).
   * index.html's two static tags carry this same token — keep them in sync;
   * packages/tofu-mcp/tests asserts they match. */
  var LOGO_VER = '20260729a';

  /* The one shipped mascot. */
  var LOGO_PATH = '/static/icons/tofu-welcome.svg';

  function _base() {
    return (typeof BASE_PATH !== 'undefined' && BASE_PATH) ? BASE_PATH : '';
  }

  /** The brand mascot URL, always cache-busted. */
  function logoUrl() {
    return _base() + LOGO_PATH + '?v=' + LOGO_VER;
  }

  /** The <img> attribute soup every render site needs, as one string.
   *  Callers splice this into their template so the marker attribute and the
   *  cache-busted URL can never drift apart. */
  function brandLogoImgAttrs(size) {
    var s = size || 64;
    return 'src="' + logoUrl() + '" data-brand-logo="1" alt="Tofu" '
      + 'width="' + s + '" height="' + s + '"';
  }

  runtimeScope.LOGO_VER = LOGO_VER;
  runtimeScope.logoUrl = logoUrl;
  runtimeScope.brandLogoImgAttrs = brandLogoImgAttrs;
})();
const brandLogoImgAttrs = runtimeScope.brandLogoImgAttrs;

/* ===== migrated source: core/conv_apply_settings.js ===== */
/**
 * conv_apply_settings.js — settings-column → conversation adoption.
 *
 * This pure adapter is the one frontend boundary from the settings envelope
 * to the in-memory catalog row. contracts/conversation_settings_v1.json
 * declares every key read here; change the contract first.
 *
 * `projection` names the source: 'full' snapshot settings are authoritative
 * for every key, while 'partial' sources (catalog rows, local command echoes)
 * never clear state they do not carry.
 */

function _applySettingsToConv(conv, settings, projection = 'partial') {
  if (!settings) return;

  settings = protectHydratingProjectSettings(conv, settings);
  if (settings.model || settings.effort || settings.preset)
    conv.model = settings.model || settings.preset || settings.effort;
  if (settings.modelRef !== undefined)
    conv.modelRef = settings.modelRef && typeof settings.modelRef === 'object'
      ? Object.assign({}, settings.modelRef) : null;
  if (settings.preferredProviderId !== undefined)
    conv.preferredProviderId = settings.preferredProviderId || '';
  if (settings.externalRuntime !== undefined)
    conv.externalRuntime = settings.externalRuntime && typeof settings.externalRuntime === 'object'
      ? Object.assign({}, settings.externalRuntime) : null;
  if (settings.workerRuntime !== undefined)
    conv.workerRuntime = settings.workerRuntime && typeof settings.workerRuntime === 'object'
      ? Object.assign({}, settings.workerRuntime) : null;
  for (const key of ['provider_id', 'thinkingDepth', 'searchMode', 'imageGenModel', 'source', 'clonedFrom']) {
    if (settings[key]) conv[key] = settings[key];
  }
  for (const key of [
    'fetchEnabled', 'codeExecEnabled', 'browserEnabled', 'desktopEnabled',
    'memoryEnabled', 'schedulerEnabled', 'autopilotEnabled', 'activeFlow',
    'imageGenEnabled', 'imageGenMode', 'humanGuidanceEnabled',
    'imageGenCount', 'imageGenAspect', 'imageGenResolution',
    'projectPath', 'projectPaths', 'readOnlyPaths', 'autoTranslate',
    'pinned', 'pinnedAt', 'folderId', 'autopilotSummaries',
  ]) {
    if (settings[key] !== undefined) conv[key] = settings[key];
  }
  if (settings.planMode !== undefined) conv.planMode = settings.planMode === true;
  if (settings.delegateMode !== undefined) conv.delegateMode = settings.delegateMode === true;
  if (settings.disabledTools !== undefined) {
    conv.disabledTools = Array.isArray(settings.disabledTools)
      ? settings.disabledTools.filter(item => typeof item === 'string' && item.trim())
      : [];
  }
  if (settings.autoApply !== undefined) conv.autoApply = settings.autoApply !== false;
  if (settings.imageGenProviderId !== undefined) conv.imageGenProviderId = settings.imageGenProviderId || '';
  if (settings._coordinatorSource !== undefined)
    conv._coordinatorSource = typeof settings._coordinatorSource === 'string'
      && settings._coordinatorSource.length <= 256 ? settings._coordinatorSource : null;
  if (projection === 'full' || settings.paperDocument !== undefined)
    conv.paperDocument = settings.paperDocument || null;
}
/* ===== migrated source: core/conversation_catalog.js ===== */
/* Conversation catalog and metadata persistence.
 *
 * Responsibilities:
 *   - adapt authoritative sidebar rows into metadata-only shells;
 *   - hydrate metadata-only shells from IndexedDB;
 *   - persist conversation settings;
 *   - delegate every transcript read to ConversationTurnStore.
 *
 * Conversation Sync v3 owns every transcript Turn. This module never uploads,
 * rebases, repairs, or merges transcript content.
 */

const _conversationSettingsResolution = createConversationSettingsResolution({
  resolveConfig: (inputs, options) => Api.conversations.resolveConfig(inputs, options),
  resolveSettings: (inputs, options) => Api.conversations.resolveSettings(inputs, options),
  patchResolvedSettings: (id, inputs) => (
    Api.conversations.patchResolvedSettings(id, inputs)
  ),
  patchSettings: (id, settings) => (
    Api.conversations.patchSettings(id, settings)
  ),
});

async function persistConversationSettings(conv) {
  if (!conv?.id) return false;
  try {
    if (!conv._localOnly) {
      const response = await _conversationSettingsResolution.persist(
        conv.id, _buildConvSettingsInputs(conv),
      );
      if (!response?.ok) return false;
    }
    try {
      if (typeof ConvCache !== 'undefined') ConvCache.put(conv);
    }
    catch (error) {
      console.debug(`[conversation-catalog] cache refresh skipped: ${error?.message || error}`);
    }
    return true;
  } catch (error) {
    console.warn(`[conversation-catalog] settings sync failed for ${conv.id.slice(0, 8)}:`,
                 error?.message || error);
    return false;
  }
}

function _catalogRevision(row) {
  return Number.isInteger(row?.rev) ? row.rev : null;
}

/** Normalize the legacy count spellings at this single catalog boundary. */
function _catalogTurnCount(row) {
  if (!row) return 0;
  const value = row.messageCount != null ? row.messageCount
    : (row.msgCount != null ? row.msgCount : row.msg_count);
  const count = Number(value);
  return Number.isFinite(count) && count > 0 ? Math.floor(count) : 0;
}

function _newCatalogShell(row) {
  const count = _catalogTurnCount(row);
  const createdAt = row.createdAt || row.created_at || row.updatedAt
    || row.updated_at || row.cachedAt || Date.now();
  const shell = {
    id: row.id,
    title: row.title || 'Untitled',
    _serverTurnCount: count,
    _turnSnapshotRequired: count > 0,
    _localOnly: false,
    createdAt,
    updatedAt: row.updatedAt || row.updated_at || row.cachedAt || createdAt,
  };
  const revision = _catalogRevision(row);
  if (revision !== null) shell._serverRev = revision;
  if (typeof _applySettingsToConv === 'function') {
    _applySettingsToConv(shell, row.settings || {});
  }
  return shell;
}

function _mergeCatalogRow(local, row) {
  const previousRevision = Number.isInteger(local._serverRev)
    ? local._serverRev : null;
  const previousCount = Math.max(0, Number(local._serverTurnCount) || 0);
  const revision = _catalogRevision(row);
  const count = _catalogTurnCount(row);
  const revisionComparable = revision !== null && previousRevision !== null;
  const revisionOlder = revisionComparable && revision < previousRevision;
  const incomingUpdatedAt = Number(row.updatedAt || row.updated_at
    || row.createdAt || row.created_at || 0);
  const localUpdatedAt = Number(local.updatedAt || local.createdAt || 0);
  const metadataCurrent = !revisionOlder && (
    revisionComparable || !incomingUpdatedAt || incomingUpdatedAt >= localUpdatedAt
  );
  const bodyChanged = revisionComparable
    ? !revisionOlder && (revision > previousRevision || count !== previousCount)
    : count !== previousCount;

  local._localOnly = false;
  if (metadataCurrent) {
    local.title = row.title || local.title || 'Untitled';
    local.createdAt = row.createdAt || row.created_at || local.createdAt;
    local.updatedAt = row.updatedAt || row.updated_at || local.updatedAt;
    if (typeof _applySettingsToConv === 'function') {
      _applySettingsToConv(local, row.settings || {});
    }
  }
  /* A catalog response can arrive after a fresher Turn snapshot. Never let an
   * older revision rewind the count or re-arm hydration from stale metadata. */
  if (!revisionOlder) local._serverTurnCount = count;
  if (revision !== null
      && (previousRevision === null || revision > previousRevision)) {
    local._serverRev = revision;
  }
  if (bodyChanged) {
    local._turnSnapshotRequired = true;
    runtimeScope.ConversationTurnStore?.invalidateConversation?.(local.id);
  }
  return bodyChanged;
}

/* The sidebar busy projection (streaming dot / "answering" tag) derives
 * exclusively from client-side Turn state. A hard refresh holds that state
 * only for hydrated conversations, so every other live conversation read
 * idle until it was opened by hand. The server stamps `busy` on catalog
 * rows whose task registry still has live work (list_running_tasks); wake
 * exactly those shells the client does not already know are busy, so
 * hydration replays the running Turns and reconnects their attempt
 * streams — the same recovery a manual open performs. Every catalog merge
 * (full list, folder, older page, Coordinator worker page) applies it; the
 * in-flight set is per conversation so a wake for one page never swallows
 * another page's busy rows. */
const _serverBusyWakesInFlight = new Set();
const _deferredBusyWakeIds = new Set();
function _wakeServerBusyConversations(rows) {
  const turnStore = runtimeScope.ConversationTurnStore;
  if (!turnStore?.wakeConversation) return;
  if (typeof _worldHidesClassicChrome === 'function' && _worldHidesClassicChrome()) {
    for (const row of rows || []) {
      if (row?.busy && row.id) _deferredBusyWakeIds.add(row.id);
    }
    return;
  }
  const targets = [];
  for (const row of rows || []) {
    if (!row?.busy || !row.id || _serverBusyWakesInFlight.has(row.id)) continue;
    const conv = conversations.find((item) => item?.id === row.id);
    if (!conv) continue;
    if (typeof convIsBusy === 'function' && convIsBusy(conv)) continue;
    targets.push(conv);
  }
  if (!targets.length) return;
  for (const conv of targets) _serverBusyWakesInFlight.add(conv.id);
  runWithConcurrency(
    targets,
    (conv) => Promise.resolve(turnStore.wakeConversation(conv))
      .catch((error) => debugLog(
        `[conversation-catalog] busy wake failed for ${conv.id.slice(0, 8)}: ${error?.message || error}`,
        'warn',
      )),
    DEFAULT_ASYNC_POOL_CONCURRENCY,
  ).then(() => {
    if (typeof renderConversationList === 'function') renderConversationList();
  }).finally(() => {
    for (const conv of targets) _serverBusyWakesInFlight.delete(conv.id);
  });
}
runtimeScope.flushDeferredBusyWakes = () => {
  if (!_deferredBusyWakeIds.size) return;
  if (typeof _worldHidesClassicChrome === 'function' && _worldHidesClassicChrome()) return;
  const pending = [..._deferredBusyWakeIds].map((id) => ({ id, busy: true }));
  _deferredBusyWakeIds.clear();
  _wakeServerBusyConversations(pending);
};

/** Merge any folder/pagination/catalog rows through the same shell rules. */
function mergeConversationCatalogRows(rows) {
  if (!Array.isArray(rows) || rows.length === 0) return 0;
  const localById = new Map(conversations.map((conversation) =>
    [conversation.id, conversation]));
  let added = 0;
  for (const row of rows) {
    if (!row?.id) continue;
    const local = localById.get(row.id);
    if (local) {
      _mergeCatalogRow(local, row);
      continue;
    }
    const shell = _newCatalogShell(row);
    conversations.push(shell);
    localById.set(shell.id, shell);
    added++;
  }
  _wakeServerBusyConversations(rows);
  return added;
}

/** Paint cached catalog metadata before the authoritative list arrives. */
async function hydrateConversationCatalogFromCache() {
  try {
    if (typeof ConvCache === 'undefined' || !ConvCache.isAvailable()) return 0;
    let rows = [];
    if (ConvCache.getSidebarList) rows = await ConvCache.getSidebarList();
    if (!Array.isArray(rows) || rows.length === 0) {
      rows = await ConvCache.getAllMeta();
    }
    if (!Array.isArray(rows) || rows.length === 0) return 0;
    const known = new Set(conversations.map((conversation) => conversation.id));
    let added = 0;
    for (const row of rows) {
      if (!row?.id || known.has(row.id)) continue;
      const shell = _newCatalogShell(row);
      shell._fromCache = true;
      conversations.push(shell);
      known.add(shell.id);
      added++;
    }
    if (added) {
      conversations.sort(_convSorter);
      if (typeof renderConversationList === 'function') renderConversationList();
      console.log(
        `[conversation-catalog-cache] painted ${added} cached conversation(s) before server load`,
      );
    }
    return added;
  } catch (error) {
    debugLog(
      `hydrateConversationCatalogFromCache failed: ${error?.message || error}`,
      'warn',
    );
    return 0;
  }
}

function _applyAuthoritativeConversationCatalogRows(rows, totalCount) {
  const serverRows = rows.filter((row) => typeof row?.id === 'string' && row.id.length > 0);
  const serverIds = new Set(serverRows.map((row) => row.id));
  mergeConversationCatalogRows(serverRows);

  // Only a coherent, complete response proves that absent shells were deleted.
  const complete = Number.isSafeInteger(totalCount) && totalCount >= 0
    && totalCount === serverRows.length && serverRows.length === rows.length
    && serverIds.size === serverRows.length;
  if (complete) {
    for (const conversation of [...conversations]) {
      if (conversation._localOnly || serverIds.has(conversation.id)) continue;
      if (typeof _applyRemoteConvDeleted === 'function') {
        _applyRemoteConvDeleted(conversation.id);
      }
    }
  }

  conversations.sort(_convSorter);
  renderConversationList();
  /* Empty storage shells are intentionally reclaimed after boot, so only
   * sidebar-visible rows participate in later 304 snapshot validation. */
  return serverRows
    .filter((row) => _catalogTurnCount(row) > 0)
    .map((row) => row.id);
}

function _catalogContainsEveryAppliedRow(conversationIds) {
  if (conversationIds.size === 0) return true;
  const presentIds = new Set(conversations.map((conversation) => conversation?.id));
  for (const conversationId of conversationIds) {
    if (!presentIds.has(conversationId)) return false;
  }
  return true;
}

const _conversationCatalogLoader = createConversationCatalogLoader({
  requestCatalog: ({ headers, signal }) => Api.conversations.listMeta({
    headers,
    signal,
  }),
  applyAuthoritativeRows: _applyAuthoritativeConversationCatalogRows,
  hasEveryAppliedRow: _catalogContainsEveryAppliedRow,
  writeCache: (rows) => (
    typeof ConvCache !== 'undefined' && ConvCache.putSidebarList
      ? ConvCache.putSidebarList(rows) : Promise.resolve(0)
  ),
  warn: (message) => debugLog(`[conversation-catalog] ${message}`, 'warn'),
  onSettled: (succeeded) => runtimeScope.conversationCatalogAvailability?.settled(succeeded),
});
retainedCompositionLifecycle.add(() => _conversationCatalogLoader.destroy());

function serverLoadOk() {
  return _conversationCatalogLoader.serverLoadOk();
}

function getServerTotalCount() {
  return _conversationCatalogLoader.serverTotalCount();
}

function loadConversationCatalog() {
  return _conversationCatalogLoader.load();
}

async function hydrateConversationRuntime(convId) {
  const conv = conversations.find((conversation) => conversation?.id === convId);
  if (!conv) return null;
  const turnStore = runtimeScope.ConversationTurnStore;
  if (!turnStore?.hydrateConversation) {
    throw new Error('Conversation turn runtime is unavailable.');
  }
  await withProjectHydration(conv, () => turnStore.hydrateConversation(conv));
  conv._turnSnapshotRequired = false;
  /* _serverTurnCount stays the TurnRuntime projection of the lane total. The
   * loaded tail window is smaller, so recording it made every later catalog
   * row look changed and re-downloaded the whole window on the next visit. */
  if (typeof runtimeScope.loadCompactionHistory === 'function') {
    void runtimeScope.loadCompactionHistory(convId).catch((error) =>
      console.debug('[compaction] history hydrate failed:', error));
  }
  if (typeof _retriggerHgTranslations === 'function') {
    _retriggerHgTranslations(convId);
  }
  // Queue items are part of the snapshot just applied; do not read it again.
  return conv;
}
/* ===== migrated source: core/markdown.js ===== */
/* Runtime ports for the typed Markdown pipeline. Copy/fold controls below
 * retain the established delegated-action boundary; rendering policy and
 * cache lifetime are owned by frontend/src/markdown/. */
const markdownRenderer = createMarkdownRenderer({
  maximumCacheEntries: 300,
  getEnvironment: () => ({
    document: typeof document === 'undefined' ? null : document,
    parser: typeof marked === 'undefined' ? null : marked,
    sanitizer: typeof DOMPurify === 'undefined' ? null : DOMPurify,
    highlighter: typeof hljs === 'undefined' ? null : hljs,
    mathRenderer: typeof katex === 'undefined' ? null : katex,
    basePath: typeof BASE_PATH === 'undefined' ? '' : BASE_PATH,

    language: _i18nLang,
    text: t,
    projectActive: typeof projectState !== 'undefined' && Boolean(projectState && projectState.active),
  }),
  ensureMath: () => typeof _ensureKatex === 'function' ? _ensureKatex() : undefined,
  ensureHighlightLanguage: typeof ensureHljsLanguage === 'function' ? ensureHljsLanguage : undefined,
  canEnsureHighlightLanguage: typeof canEnsureHljsLanguage === 'function' ? canEnsureHljsLanguage : undefined,
  highlightCodeAsync: typeof highlightCodeInWorker === 'function' ? highlightCodeInWorker : undefined,
});
function renderMarkdown(text, options) {
  return markdownRenderer.render(text, options);
}
function toggleCodeBlock(btn) {
  const pre = btn.closest("pre");
  const c = pre.getAttribute("data-collapsed") === "true";
  pre.setAttribute("data-collapsed", c ? "false" : "true");
  btn.textContent = c ? "Collapse" : "Expand";
}
function copyCode(btn) {
  const code = btn.closest("pre").querySelector("code").textContent;
  _safeClipboardWrite(code);
  btn.textContent = "Copied!";
  setTimeout(() => (btn.textContent = "Copy"), 1500);
}
function _cellToMarkdown(cell) {
  /* Reconstruct approximate markdown from a table cell's DOM,
   * preserving bold, italic, and inline code formatting. */
  let md = '';
  cell.childNodes.forEach(node => {
    if (node.nodeType === 3) { // text node
      md += node.textContent;
    } else if (node.nodeType === 1) { // element
      const tag = node.tagName.toLowerCase();
      const inner = node.textContent;
      if (tag === 'strong' || tag === 'b') {
        md += '**' + inner + '**';
      } else if (tag === 'em' || tag === 'i') {
        md += '*' + inner + '*';
      } else if (tag === 'code') {
        md += '`' + inner + '`';
      } else {
        md += inner;
      }
    }
  });
  return md.replace(/\|/g, '\\|').trim();
}
function copyTableMarkdown(btn) {
  const wrapper = btn.closest(".md-table-wrapper");
  const table = wrapper.querySelector("table");
  if (!table) return;
  const rows = table.querySelectorAll("tr");
  if (!rows.length) return;
  const lines = [];
  rows.forEach((tr, i) => {
    const cells = tr.querySelectorAll("th, td");
    const vals = Array.from(cells).map(c => _cellToMarkdown(c));
    lines.push("| " + vals.join(" | ") + " |");
    if (i === 0) {
      lines.push("| " + vals.map(() => "---").join(" | ") + " |");
    }
  });
  _safeClipboardWrite(lines.join("\n"));
  btn.textContent = "Copied!";
  setTimeout(() => (btn.textContent = "Copy"), 1500);
}
/* ===== migrated source: core/toast.js ===== */
/* ═══════════════════════════════════════════════════════════════════
   core/toast.js — compatibility adapter over the single accessible
   toast authority (`frontend/src/ui/toast.ts`).

   Preserves all legacy `showToast` call forms (simple, UI-kit options,
   4-arg detail, and 5-arg background/async options with convId/convTitle
   click-to-jump-to-conversation) while emitting into the ONE `.ui-toast-region`
   stack so two toast systems never compete or overlap.
   ═══════════════════════════════════════════════════════════════════ */

function _stripEmoji(s) {
  if (!s) return '';
  if (typeof s !== 'string') {
    if (!s || typeof s !== 'object') return String(s);
    const message = typeof s.message === 'string' ? s.message
      : (typeof s.detail === 'string' ? s.detail : '');
    return message ? _stripEmoji(message) : '';
  }
  return String(s)
    .replace(/[\u{1F000}-\u{1FAFF}\u{2600}-\u{27BF}\u{2190}-\u{21FF}\u{2B00}-\u{2BFF}\u{FE0F}\u{2122}\u{2139}\u{2705}\u{2714}\u{2716}\u{274C}\u{2757}\u{26A0}]/gu, '')
    .replace(/^[\s\-–—:·•]+/, '')
    .trim();
}

const _toastTypes = {
  success: { variant: 'success', dur: 3000 },
  error:   { variant: 'error',   dur: 6000 },
  warning: { variant: 'warning', dur: 5000 },
  warn:    { variant: 'warning', dur: 5000 },
  info:    { variant: 'info',    dur: 3500 },
};

/**
 * showToast — flexible API delegated to `ui/toast.ts`:
 *   showToast("消息文本", "success")                 ← simple (message + type)
 *   showToast("消息文本", "info", "detail", 5000)    ← typed with detail
 *   showToast("✅", "Title", "detail", 5000, opts)   ← full (icon, title, detail, ms, opts)
 */
function showToast(iconOrMsg, titleOrType, detail, durationMs, opts) {
  let explicitDuration;
  if (titleOrType && typeof titleOrType === 'object') {
    const variant = titleOrType.variant;
    if (typeof titleOrType.duration === 'number') explicitDuration = titleOrType.duration;
    titleOrType = typeof variant === 'string' && variant in _toastTypes
      ? variant : 'info';
  }

  const isSimple = !titleOrType || (typeof titleOrType === 'string' && titleOrType in _toastTypes);
  let title;
  let type;
  let dur;

  if (isSimple) {
    type = (titleOrType && titleOrType in _toastTypes) ? titleOrType : 'info';
    title = iconOrMsg || '';
    dur = explicitDuration !== undefined
      ? explicitDuration
      : (typeof durationMs === 'number' ? durationMs : _toastTypes[type].dur);
  } else {
    title = titleOrType || '';
    dur = typeof durationMs === 'number' ? durationMs : 4000;
    if (/✅|✓|💡|saved|success/i.test(String(iconOrMsg) + String(title))) type = 'success';
    else if (/❌|✕|fail|error/i.test(String(iconOrMsg) + String(title))) type = 'error';
    else if (/⚠|warn/i.test(String(iconOrMsg) + String(title))) type = 'warning';
    else type = 'info';
  }

  const info = _toastTypes[type] || _toastTypes.info;
  const extra = opts && typeof opts === 'object' ? opts : {};

  const cleanTitle = _stripEmoji(title);
  const cleanDetail = _stripEmoji(detail);
  const _tt = (typeof t === 'function') ? t : null;
  const convId = extra.convId || '';
  const source = extra.convTitle
    ? { label: _tt ? _tt('toast.fromConv') : 'from', title: String(extra.convTitle) }
    : undefined;
  const onClick = typeof extra.onClick === 'function'
    ? extra.onClick
    : (convId && typeof loadConversation === 'function'
      ? () => loadConversation(convId)
      : undefined);

  const uiToast = typeof runtimeScope !== 'undefined' && typeof runtimeScope._uiToast === 'function'
    ? runtimeScope._uiToast
    : null;
  if (uiToast) {
    return uiToast(cleanDetail ? '' : cleanTitle, {
      variant: info.variant,
      title: cleanDetail ? cleanTitle : undefined,
      detail: cleanDetail || undefined,
      hint: extra.hint ? String(extra.hint) : undefined,
      source,
      duration: dur,
      onClick,
    });
  }
  return undefined;
}


/**
 * _ephemeralToast — a minimal "append a styled div to a scoped parent, fade it
 * out after N ms" toast for modal-local install confirmations.
 */
function _ephemeralToast(parent, className, text, ms, replace) {
  if (!parent) return null;
  if (replace !== false) {
    parent.querySelectorAll('.' + className.split(/\s+/)[0]).forEach((n) => n.remove());
  }
  const el = document.createElement('div');
  el.className = className;
  el.textContent = text;
  parent.appendChild(el);
  setTimeout(() => {
    el.style.transition = 'opacity .3s';
    el.style.opacity = '0';
    setTimeout(() => el.remove(), 300);
  }, ms || 3500);
  return el;
}
if (typeof window !== 'undefined') {
  runtimeScope.showToast = showToast;
  runtimeScope._ephemeralToast = _ephemeralToast;
}
/* ===== migrated source: api.js ===== */
/* Endpoint names and domain projections live in api/endpoint-registry/.
 * This temporary compatibility binding is deleted with the final retained
 * Api caller. HTTP, affinity and ApiError retain one typed transport owner. */
runtimeScope.Api = createEndpointRegistry(requiredApiTransport, () =>
  typeof _i18nLang !== 'undefined' ? _i18nLang : 'zh');
const Api = runtimeScope.Api;
// Collapse the cold-boot waterfall (identity, language, config, routing,
// folders, conversation catalog, pending resume) into one round-trip before
// retained runtime sections fire their initial reads.
if (typeof startWorkspaceBootstrap === 'function' && Api.bootstrap && typeof Api.bootstrap.get === 'function') {
  runtimeScope._workspaceBootstrapPromise = startWorkspaceBootstrap(() => Api.bootstrap.get({ onError: 'null', timeout: 15000 }));
}
/* ===== migrated source: push.js ===== */
/* Responsibility: multiplex non-conversation events over one /api/push socket.
   Entries: pushSubscribe, pushUnsubscribe, pushOnReconnect, pushOnBuildId,
   pushRpcRequest.
   Dependencies: WebSocket, page visibility, apiUrl, bounded timers, and
   the backend-availability offline gate (runtimeScope bridge).
   Conversation turns retain resumable SSE; handlers receive wire events. */

const _push = (() => {
  let _ws = null;
  let _reconnectTimer = null;
  let _handlers = new Map();       // key: `${channel}:${taskId}` → Set<fn>
  let _globalHandlers = new Map(); // key: channel → Set<fn>
  let _connected = false;
  let _connectedAt = 0;            // set on onopen, cleared on onclose; gate for attempt-counter reset
  let _reconnectAttempt = 0;
  let _everConnected = false;      // true once the FIRST onopen fired — distinguishes a genuine RECONNECT from the initial connect
  let _policyRefused = false;      // passive browser wake cannot bypass a 1008 refusal
  let _reconnectListeners = new Set();  // fn() called after a genuine reconnect (not the first connect)
  let _statusListeners = new Set();     // fn(connected: boolean) called on connected edge transitions
  let _lastPublishedConnected = false;
  let _pendingSends = [];          // control messages queued while disconnected ()
  // Correlated requests never use _pendingSends: replaying an RPC after a
  // reconnect would give an old request a new socket lifetime. The endpoint
  // transport owns an explicit HTTP fallback instead.
  let _rpcPending = new Map();
  let _rpcSequence = 0;
  const RPC_TIMEOUT_MS = 10000;
  // Connection must hold this long before we trust it as "healthy" and
  // reset the reconnect attempt counter. See onclose.
  const MIN_UPTIME_MS = 5000;

  // Ping/pong on the existing socket supplies the network indicator RTT.
  const PING_INTERVAL_MS = 4000;   // how often to probe while connected
  const PING_HIDDEN_INTERVAL_MS = 20000; // hidden tabs keep proof-of-life cheaply
  const PING_TIMEOUT_MS = 8000;    // no pong within this ⇒ treat as timed out (FLOOR)
  const PING_HIDDEN_TIMEOUT_MS = 30000; // background timer clamping is expected
  const PING_TIMEOUT_MAX_MS = 30000; // adaptive ceiling under a slow proxy/tunnel
  const BUILD_PROBE_INTERVAL_MS = 5 * 60 * 1000;
  const BUILD_ID_LISTENER_MAX = 8;
  // Scale the half-open verdict with observed RTT so a slow proxy cannot feed
  // a reconnect/full-refetch loop; background timer clamping gets a 30s floor.
  function _foregroundPingTimeoutMs() {
    const rtt = _latencyMs || 0;
    return Math.min(PING_TIMEOUT_MAX_MS, Math.max(PING_TIMEOUT_MS, rtt * 4));
  }

  function _pingTimeoutMs() {
    const foreground = _foregroundPingTimeoutMs();
    return _pageHidden() ? Math.max(PING_HIDDEN_TIMEOUT_MS, foreground) : foreground;
  }

  // While the availability monitor holds a confirmed-offline verdict, a
  // reconnect attempt can only mint a browser connection-refused line; the
  // monitor's single health-probe loop owns detection and its recovery path
  // nudges pushConnect() once the phase is online again. Fail open when the
  // bridge is absent (boot order, isolated tests).
  function _backendOffline() {
    try {
      return typeof runtimeScope !== 'undefined'
        && runtimeScope.BackendAvailabilityGate?.isOffline() === true;
    } catch (error) {
      return false;
    }
  }

  function _pageHidden() {
    // The Android WebView reports visible while backgrounded; the shell's
    // nativeVisibility bridge is the only reliable pocket signal there.
    return (typeof document !== 'undefined' && !!document.hidden)
      || (typeof runtimeScope !== 'undefined'
        && runtimeScope.nativeVisibility?.isHidden() === true);
  }

  function _pingIntervalMs() {
    return _pageHidden() ? PING_HIDDEN_INTERVAL_MS : PING_INTERVAL_MS;
  }
  let _pingTimer = null;
  let _pingTimeoutTimer = null;    // per-ping watchdog emits before the next tick
  // A hidden tab releases its WebSocket so several open Tofu tabs cannot
  // exhaust the browser's per-origin connection pool for foreground requests.
  // Resuming reconnects and replays subscriptions; the server owns the work.
  let _suspendedForHidden = false;
  // A socket that never opens is as dead as a silent open one: a client-side
  // forwarder can accept TCP while its tunnel carries no bytes, leaving the
  // browser's WebSocket in CONNECTING forever with no open/error/close event.
  // The deadline reuses the liveness ceiling already defined for inbound
  // silence, so an unopened transport cannot pin the badge to "reconnecting".
  let _connectTimer = null;
  let _lastPingSentAt = 0;         // outstanding proof-of-life watchdog timestamp
  let _pendingRttSentAt = 0;       // latest socket-local RTT correlation, even after data
  let _lastInboundAt = 0;          // last time ANY frame arrived (proof-of-life ledger)
  let _latencyMs = null;           // last measured RTT; null = unknown
  let _latencyState = 'unknown';   // unknown | good | ok | poor | timeout | offline
  // Why the socket is not open, for an honest indicator tooltip:
  // connecting | handshake (closed before open) | dropped | timeout | refused.
  let _downReason = 'connecting';
  let _latencyListeners = new Set();
  let _lastBuildProbeAt = 0;
  let _lastBuildId = null;
  let _buildIdListeners = new Set();

  function _observeBuildId(value) {
    if (typeof value !== 'string' || value.length > 180 ||
        !/^main-[A-Za-z0-9_-]+\.js$/.test(value) || value === _lastBuildId) return;
    _lastBuildId = value;
    for (const fn of [..._buildIdListeners]) {
      try { fn(value); }
      catch (e) { console.error('[Push] build-id listener error:', e); }
    }
  }

  function _emitLatency() {
    // Stamp each reading for diagnostics and late-subscriber presentation.
    const reading = getLatency();
    for (const fn of [..._latencyListeners]) {
      try { fn(reading); }
      catch (e) { console.error('[Push] latency listener error:', e); }
    }
    if (_connected !== _lastPublishedConnected) {
      _lastPublishedConnected = _connected;
      for (const fn of [..._statusListeners]) {
        try { fn(_connected); }
        catch (e) { console.error('[Push] status listener error:', e); }
      }
    }
  }

  function _classify(ms) {
    if (ms == null) return 'unknown';
    if (ms < 150) return 'good';
    if (ms < 400) return 'ok';
    return 'poor';
  }

  function _socketIsOpen() {
    return !!(_connected && _ws && _ws.readyState === WebSocket.OPEN);
  }

  function _rpcError(message, code, data) {
    const error = new Error(message || 'Control RPC failed');
    error.name = 'PushRpcError';
    error.code = code == null ? 'rpc_error' : code;
    error.data = data == null ? null : data;
    return error;
  }

  function _clearRpcEntry(entry) {
    if (entry.timeoutId != null) clearTimeout(entry.timeoutId);
    if (entry.signal && entry.abortListener) {
      entry.signal.removeEventListener('abort', entry.abortListener);
    }
  }

  function _cancelRpcOnWire(id) {
    if (!_socketIsOpen()) return;
    try {
      _ws.send(JSON.stringify({
        jsonrpc: '2.0', method: '$/cancelRequest', params: { id },
      }));
    } catch (e) {
      console.debug('[Push] RPC cancellation send failed:', e && e.message);
    }
  }

  function _rejectPendingRpc(error) {
    for (const entry of _rpcPending.values()) {
      _clearRpcEntry(entry);
      try { entry.reject(error); } catch (_) { /* Promise already settled */ }
    }
    _rpcPending.clear();
  }

  function _onRpcResponse(frame) {
    const id = frame && frame.id;
    const entry = _rpcPending.get(id);
    if (!entry) return;
    _rpcPending.delete(id);
    _clearRpcEntry(entry);
    if (Object.prototype.hasOwnProperty.call(frame, 'result')) {
      entry.resolve(frame.result);
      return;
    }
    const rpcError = frame.error && typeof frame.error === 'object'
      ? frame.error : {};
    entry.reject(_rpcError(
      rpcError.message || 'Control RPC failed',
      rpcError.code == null ? 'rpc_protocol' : rpcError.code,
      rpcError.data,
    ));
  }

  function request(method, params, options) {
    const opts = options || {};
    if (typeof method !== 'string' || !method || method.length > 128) {
      return Promise.reject(_rpcError('Invalid RPC method', 'rpc_protocol'));
    }
    const signal = opts.signal;
    if (signal && signal.aborted) {
      return Promise.reject(signal.reason || _rpcError('Request aborted', 'aborted'));
    }
    if (!_socketIsOpen()) {
      connect({ passive: true });
      return Promise.reject(_rpcError(
        'Control socket is unavailable', 'rpc_unavailable'));
    }
    const id = (_wsRid || 'socket') + '-rpc' + (++_rpcSequence);
    const timeoutMs = Math.max(
      1, Number(opts.timeout == null ? RPC_TIMEOUT_MS : opts.timeout) || RPC_TIMEOUT_MS);
    return new Promise((resolve, reject) => {
      const entry = {
        resolve, reject, signal, abortListener: null, timeoutId: null,
      };
      const rejectAndCancel = (error) => {
        if (_rpcPending.get(id) !== entry) return;
        _rpcPending.delete(id);
        _clearRpcEntry(entry);
        _cancelRpcOnWire(id);
        reject(error);
      };
      if (signal) {
        entry.abortListener = () => rejectAndCancel(
          signal.reason || _rpcError('Request aborted', 'aborted'));
        signal.addEventListener('abort', entry.abortListener, { once: true });
      }
      entry.timeoutId = setTimeout(() => rejectAndCancel(
        _rpcError('Control RPC timed out', 'rpc_timeout')), timeoutMs);
      _rpcPending.set(id, entry);
      try {
        _ws.send(JSON.stringify({
          jsonrpc: '2.0', id, method, params: params || {},
        }));
      } catch (error) {
        rejectAndCancel(_rpcError(
          (error && error.message) || 'Control RPC send failed',
          'rpc_disconnected'));
      }
    });
  }

  function _sendPing() {
    if (_suspendedForHidden) return;
    if (!_socketIsOpen()) return;
    // A still-outstanding ping older than the timeout means the pong never
    // came back AND no other frame arrived either (any inbound frame resets
    // the outstanding probe — see onmessage): the socket is HALF-OPEN —
    // TCP-dead but readyState still OPEN, so _ws.send() won't throw and no
    // onclose fires on its own. Push frames would silently stop forever with
    // no reconnect. Retire the failed transport and recover independently
    // of whether its TCP closing handshake ever finishes.
    if (_lastPingSentAt && Date.now() - _lastPingSentAt > _pingTimeoutMs()) {
      console.warn('[Push] ping timeout (%dms) — closing half-open socket to force reconnect',
        Date.now() - _lastPingSentAt);
      _recoverSilentSocket();
      return;   // do NOT probe again on a socket we've just declared dead
    }
    // Keep only ONE outstanding ping at a time. Re-sending (and overwriting
    // _lastPingSentAt) on every interval reset the outstanding ping's age
    // before the PING_TIMEOUT_MS window could ever elapse — so a half-open
    // socket on a foregrounded tab was NEVER detected. Wait for _onPong to
    // clear _lastPingSentAt before starting a fresh probe.
    if (_lastPingSentAt) return;
    _lastPingSentAt = Date.now();
    _pendingRttSentAt = _lastPingSentAt;
    const ping = { action: 'ping', t: _lastPingSentAt };
    const shouldProbeBuild = !_lastBuildProbeAt ||
      _lastPingSentAt - _lastBuildProbeAt >= BUILD_PROBE_INTERVAL_MS;
    if (shouldProbeBuild) ping.buildProbe = true;
    try {
      _ws.send(JSON.stringify(ping));
      if (shouldProbeBuild) _lastBuildProbeAt = _lastPingSentAt;
    }
    catch (e) { console.debug('[Push] ping send failed:', e); }
    // Arm a dedicated watchdog so the timeout is surfaced right at the window
    // edge instead of waiting for a later interval tick to notice the age.
    if (_pingTimeoutTimer) clearTimeout(_pingTimeoutTimer);
    _pingTimeoutTimer = setTimeout(_firePingTimeout, _pingTimeoutMs());
  }

  // Fired by the per-ping watchdog when a pong has not returned within
  // PING_TIMEOUT_MS. Emits the timeout state IMMEDIATELY (so the signal badge
  // stops showing a stale green reading) and retires the half-open socket
  // before requesting a replacement. Mirrors the interval
  // backstop branch in _sendPing but fires seconds sooner.
  function _firePingTimeout() {
    _pingTimeoutTimer = null;
    /* Any inbound frame (data OR pong) disarms this watchdog by clearing
     * _lastPingSentAt — so reaching the verdict below means total inbound
     * silence for the whole window: a genuinely half-open socket. */
    if (!_lastPingSentAt) return;   // a frame already cleared the outstanding ping
    console.warn('[Push] ping timeout (watchdog) — closing half-open socket to force reconnect');
    _recoverSilentSocket();
  }

  function _retireSocket(socket, latencyState = 'offline') {
    if (!socket || _ws !== socket) return false;
    // Retire logical ownership before publishing or waiting for TCP close.
    // Late callbacks cannot mutate a replacement or settle its RPC requests.
    if (_connectedAt && Date.now() - _connectedAt >= MIN_UPTIME_MS) {
      _reconnectAttempt = 0;
    }
    if (_connectTimer) { clearTimeout(_connectTimer); _connectTimer = null; }
    _downReason = _suspendedForHidden ? 'suspended'
      : _policyRefused ? 'refused'
        : latencyState === 'timeout' ? 'timeout'
          : _connected ? 'dropped' : 'handshake';
    _connected = false;
    _connectedAt = 0;
    _ws = null;
    _stopPinging();
    _lastInboundAt = 0;
    _latencyMs = null;
    _latencyState = latencyState;
    _rejectPendingRpc(_rpcError(
      'Control socket disconnected', 'rpc_disconnected'));
    _emitLatency();
    return true;
  }

  function _recoverSilentSocket() {
    const socket = _ws;
    if (!_retireSocket(socket, 'timeout')) return;
    try { socket.close(); }
    catch (e) { console.debug('[Push] force-close after ping timeout failed:', e); }
    // A dead transport may never complete its closing handshake, or report
    // normal closure after our explicit close. Neither cancels recovery.
    if (!_ws) _scheduleReconnect();
  }

  // A forwarder that accepts the TCP connection but carries no bytes never
  // fires onopen/onerror/onclose, so no ping watchdog ever starts. Retire the
  // unopened socket at the same liveness ceiling and request a replacement;
  // the badge then reports reason=handshake instead of a permanent spinner.
  function _fireConnectTimeout(socket) {
    _connectTimer = null;
    if (!socket || _ws !== socket || socket.readyState === WebSocket.OPEN) return;
    console.warn('[Push] handshake timed out (%dms) — retrying the push channel',
      PING_TIMEOUT_MAX_MS);
    if (!_retireSocket(socket)) return;
    try { socket.close(); }
    catch (e) { console.debug('[Push] force-close after handshake timeout failed:', e); }
    if (!_ws) _scheduleReconnect();
  }

  function _startPinging() {
    if (_pingTimer) return;
    _sendPing();
    _pingTimer = setInterval(_sendPing, _pingIntervalMs());
  }

  function _suspendForHidden() {
    if (_suspendedForHidden) return;
    _suspendedForHidden = true;
    if (_reconnectTimer) { clearTimeout(_reconnectTimer); _reconnectTimer = null; }
    const socket = _ws;
    if (!socket) { _stopPinging(); return; }
    _retireSocket(socket);
    try { socket.close(); }
    catch (e) { console.debug('[Push] hidden-tab close failed:', e); }
  }

  function _resumeFromHidden() {
    if (!_suspendedForHidden) return;
    _suspendedForHidden = false;
    connect();
  }

  function _refreshPingCadence() {
    if (_pageHidden()) {
      _suspendForHidden();
      return;
    }
    _resumeFromHidden();
    if (!_connected) {
      // Activation is fresh demand even after a clean proxy close. Consume a
      // throttled retry now; connect() coalesces repeated browser wake signals.
      if (!_pageHidden() && !_policyRefused && (_everConnected || _reconnectTimer)) connect();
      return;
    }
    if (_pingTimer) clearInterval(_pingTimer);
    _pingTimer = setInterval(_sendPing, _pingIntervalMs());
    if (_lastPingSentAt) {
      if (_pingTimeoutTimer) clearTimeout(_pingTimeoutTimer);
      const elapsed = Math.max(0, Date.now() - _lastPingSentAt);
      _pingTimeoutTimer = setTimeout(
        _firePingTimeout, Math.max(1, _pingTimeoutMs() - elapsed));
    }
    if (!_pageHidden()) {
      // The existing visibility-resume ping doubles as the build handshake;
      // no second listener, timer, or HTTP request is needed.
      _lastBuildProbeAt = 0;
      _sendPing();
    }
  }

  function _stopPinging() {
    if (_pingTimer) { clearInterval(_pingTimer); _pingTimer = null; }
    if (_pingTimeoutTimer) { clearTimeout(_pingTimeoutTimer); _pingTimeoutTimer = null; }
    _lastPingSentAt = 0;
    _pendingRttSentAt = 0;
    _lastBuildProbeAt = 0;
  }

  function _onPong(t) {
    if (!t || t !== _pendingRttSentAt) return;   // stale / mismatched pong
    _latencyMs = Date.now() - t;
    _latencyState = _classify(_latencyMs);
    _lastPingSentAt = 0;
    _pendingRttSentAt = 0;
    if (_pingTimeoutTimer) { clearTimeout(_pingTimeoutTimer); _pingTimeoutTimer = null; }
    _emitLatency();
  }

  if (runtimeScope.PageWakeCoordinator?.subscribe) {
    runtimeScope.PageWakeCoordinator.subscribe(_refreshPingCadence);
  } else {
    if (typeof document !== 'undefined' && document.addEventListener) {
      document.addEventListener('visibilitychange', _refreshPingCadence);
    }
    if (typeof window !== 'undefined' && window.addEventListener) {
      window.addEventListener('online', _refreshPingCadence);
    }
  }
  if (typeof window !== 'undefined' && window.addEventListener) {
    window.addEventListener('pageshow', _refreshPingCadence);
  }

  function _key(channel, taskId) { return `${channel}:${taskId}`; }

  /* Per-socket correlation id, minted once per connect attempt.
   *
   * A browser `WebSocket` cannot set custom headers, so the id rides a QUERY
   * PARAM instead of `X-Request-ID` (tofu-server::_resolve_inbound_rid honors
   * both channels, so it is one id space across transports). Reconnects mint
   * a FRESH id on purpose: each socket is its own session in the log, and
   * reusing one id across reconnects would merge unrelated lifetimes.
   *
   * Shares api.js's page prefix when available so a socket groups with the
   * HTTP requests from the same page load under one grep. */
  let _wsRid = '';
  let _wsRidSeq = 0;

  function _mintWsRid() {
    let page = '';
    try {
      if (typeof Api !== 'undefined' && Api && typeof Api.pageRequestId === 'function') {
        page = Api.pageRequestId() || '';
      }
    } catch (e) { /* api.js not loaded yet — fall back to a standalone id */ }
    if (!page) page = Math.random().toString(36).slice(2, 8);
    return page + '-ws' + (++_wsRidSeq);
  }

  /** The correlation id of the CURRENT socket ('' when never connected).
   *  Exposed so diagnostics can quote it alongside HTTP request ids. */
  function socketRequestId() { return _wsRid; }

  /* Session-bound same-origin proof from the page shell's boot config. A
   * gateway that rewrites Host (e.g. /proxy/15000 IDE forwarding) defeats the
   * server's Origin/Host check, and Chrome sends no Fetch Metadata on socket
   * handshakes. It travels as a subprotocol, never in the URL, so access,
   * gateway and devtools URL logs never record it. */
  function _originProof() {
    try {
      const raw = document.getElementById('tofu-boot-config')?.textContent;
      const proof = raw ? JSON.parse(raw).pushOriginProof : '';
      return typeof proof === 'string' ? proof : '';
    } catch (e) {
      console.debug('[Push] boot config unreadable:', e && e.message);
      return '';
    }
  }

  function _buildUrl() {
    const loc = window.location;
    const proto = loc.protocol === 'https:' ? 'wss:' : 'ws:';
    _wsRid = _mintWsRid();
    const base = `${proto}//${loc.host}${apiUrl('/api/push')}`;
    return base + (base.indexOf('?') === -1 ? '?' : '&') +
      '_rid=' + encodeURIComponent(_wsRid);
  }

  function _subprotocols() {
    const proof = _originProof();
    // The server selects tofu.push.v1; the proof entry is never echoed.
    return /^[0-9a-f]+$/.test(proof)
      ? ['tofu.push.v1', 'tofu.origin-proof.' + proof] : [];
  }

  function connect(options) {
    const passive = Boolean(options && options.passive);
    if (_pageHidden()) {
      _suspendForHidden();
      return;
    }
    if (_suspendedForHidden) return;
    if (_backendOffline()) return;
    if (_ws && (_ws.readyState === WebSocket.OPEN || _ws.readyState === WebSocket.CONNECTING)) {
      // Already connected/connecting. If the socket is OPEN, onopen has
      // already fired (and won't fire again), so a late caller — e.g. the
      // latency indicator initialising after some other module opened the
      // socket — would never get pinging started. Kick it off here; it's
      // idempotent (guarded by _pingTimer).
      if (_ws.readyState === WebSocket.OPEN && _connected) _startPinging();
      return;
    }

    // Passive callers (pushSubscribe, send, rpc) must NEVER cancel an active
    // exponential-backoff timer or bypass a 1008 policy refusal: resetting the
    // retry schedule on every subscription caused 403/502 reconnect storms.
    if (passive && (_reconnectTimer || _policyRefused)) {
      return;
    }

    // Explicit demand consumes an already-scheduled retry. Leaving it alive
    // can reconnect again after this attempt receives a terminal 1008 close.
    if (_reconnectTimer) { clearTimeout(_reconnectTimer); _reconnectTimer = null; }
    _policyRefused = false;
    const url = _buildUrl();
    // A CLOSING/CLOSED socket may not have delivered onclose yet. Clear its
    // logical ownership before constructing the replacement so senders queue
    // behind the new CONNECTING socket instead of calling send() on it under
    // the stale `_connected=true` bit.
    if (_ws) {
      _retireSocket(_ws);
      // A latency observer may synchronously establish the replacement.
      if (_ws) return;
    }
    let socket;
    try {
      const protocols = _subprotocols();
      socket = protocols.length ? new WebSocket(url, protocols) : new WebSocket(url);
      _ws = socket;
    } catch (e) {
      _ws = null;
      console.warn('[Push] WebSocket constructor failed:', e.message);
      _scheduleReconnect();
      return;
    }

    // A WebSocket stuck in CONNECTING receives none of onopen/onerror/onclose
    // when a local forwarder accepts TCP but forwards nothing. Bound the
    // handshake with the module's existing liveness ceiling so it is retired
    // and retried instead of leaving the channel down with no timer at all.
    _connectTimer = setTimeout(() => _fireConnectTimeout(socket), PING_TIMEOUT_MAX_MS);

    socket.onopen = () => {
      // A late event from a superseded socket must not mutate or send through
      // the current generation.
      if (_ws !== socket) return;
      if (_connectTimer) { clearTimeout(_connectTimer); _connectTimer = null; }
      _connected = true;
      _connectedAt = Date.now();
      _downReason = null;
      console.info('[Push] ✓ Connected');

      // Flush control messages queued while the socket was down.
      for (const m of _pendingSends) {
        socket.send(JSON.stringify(m));
      }
      _pendingSends = [];

      // Re-subscribe all active handlers
      for (const [key] of _handlers) {
        const sep = key.indexOf(':');
        const channel = key.slice(0, sep);
        const taskId = key.slice(sep + 1);
        socket.send(JSON.stringify({action: 'subscribe', channel, taskId}));
      }

      _startPinging();
      _emitLatency();

      /* Reconnect catch-up: fire reconnect listeners ONLY on a genuine
       *   re-open (a prior connection existed), never on the first connect —
       *   boot already loads the list, so firing here would double-load. While
       *   the socket was DOWN we may have MISSED `notify` frames (a sibling
       *   device's change), so a reconnect must trigger an immediate
       *   reconciliation — this is the third "回来即新" resume trigger. */
      if (_everConnected) {
        for (const fn of [..._reconnectListeners]) {
          try { fn(); } catch (e) { console.error('[Push] reconnect listener error:', e); }
        }
      }
      _everConnected = true;
    };

    socket.onmessage = (event) => {
      if (_ws !== socket) return;
      /* Proof-of-life ( ①b): ANY inbound frame — data, pong,
       * even an unparseable one — is bytes arriving on the wire, the very
       * definition of a NOT-half-open socket. Stamp the ledger BEFORE parsing
       * so even a malformed frame counts. */
      _lastInboundAt = Date.now();
      // Silence detection and RTT correlation are separate. Any inbound
      // bytes disarm the former; only the matching pong settles the latter.
      // Do this before parsing/dispatch so server heartbeats, stale pongs and
      // malformed frames cannot falsely close a communicating transport.
      _lastPingSentAt = 0;
      if (_pingTimeoutTimer) { clearTimeout(_pingTimeoutTimer); _pingTimeoutTimer = null; }
      let frame;
      try { frame = JSON.parse(event.data); }
      catch (e) { console.debug('[Push] dropped malformed frame:', e && e.message); return; }

      const channel = frame.channel;
      const taskId = frame.taskId;

      if (frame.type === 'pong') {
        _observeBuildId(frame.buildId);
        _onPong(frame.t);
        return;
      }
      if (frame.type === 'ping') return;

      if (frame.jsonrpc === '2.0') {
        _onRpcResponse(frame);
        return;
      }

      // Route to specific task handlers
      const key = _key(channel, taskId);
      const handlers = _handlers.get(key);
      if (handlers) {
        for (const fn of [...handlers]) {
          try { fn(frame); } catch (e) { console.error('[Push] Handler error:', e); }
        }
      }

      // Route to channel-wide handlers (subscribed with taskId='*')
      const globalKey = _key(channel, '*');
      // A frame whose own taskId is '*' already used this exact Set through
      // the specific-key branch above. Dispatching the wildcard branch again
      // applied connect snapshots and broadcast notifications twice.
      if (globalKey !== key) {
        const globalHandlers = _handlers.get(globalKey);
        if (globalHandlers) {
          for (const fn of [...globalHandlers]) {
            try { fn(frame); } catch (e) { console.error('[Push] Global handler error:', e); }
          }
        }
      }
    };

    socket.onerror = () => {
      if (_ws !== socket) return;
      console.debug('[Push] Connection error');
    };

    socket.onclose = (e) => {
      if (_ws !== socket) return;
      _policyRefused = e.code === 1008;
      // connect() is allowed to replace a CLOSING socket before its delayed
      // close event arrives. That old event cannot clear the new connection.
      // Reset attempt counter only when the connection actually held long
      // enough to be useful. Without this, a connection that opens then
      // closes within milliseconds would keep _reconnectAttempt=0 and
      // burn CPU reconnecting in a tight loop — onopen alone is not a
      // sufficient signal that the server is healthy.
      if (!_retireSocket(socket)) return;
      // Policy refusal is terminal. RFC 6455's 1011 is an unexpected server
      // condition, not an authorization denial; it must recover like 1006.
      if (e.code === 1008) {
        console.warn(`[Push] Server closed with permanent code ${e.code} — not reconnecting`);
        try {
          window.dispatchEvent(new CustomEvent('tofu:push-policy-refused', { detail: { code: e.code } }));
        } catch (_e) { /* ignore */ }
        return;
      }
      // Proxy idle timeouts and graceful server restarts send code 1000 on live
      // tabs; reconnect cleanly instead of leaving push silently dead.
      if (!_ws) _scheduleReconnect();
    };
  }

  function _scheduleReconnect() {
    if (_suspendedForHidden || _reconnectTimer || _backendOffline()) return;
    // Equal jitter: pick a random delay in [0.5 * base, base], where base grows
    // exponentially from 1 s up to 30 s. Keeps a strict non-zero floor (never
    // 0–50ms spin storms on handshake refusal) while still desynchronizing tabs.
    const baseDelay = Math.min(1000 * Math.pow(1.5, _reconnectAttempt), 30000);
    const delay = Math.round(baseDelay * (0.5 + Math.random() * 0.5));
    _reconnectAttempt++;
    _reconnectTimer = setTimeout(() => {
      _reconnectTimer = null;
      connect();
    }, delay);
  }

  function subscribe(channel, taskId, handler) {
    const key = _key(channel, taskId);
    let handlers = _handlers.get(key);
    const firstLocalSubscriber = !handlers || handlers.size === 0;
    if (!handlers) {
      handlers = new Set();
      _handlers.set(key, handlers);
    }
    handlers.add(handler);

    const msg = {action: 'subscribe', channel, taskId};
    if (_socketIsOpen()) {
      // The server tracks one membership per socket/key, while the browser
      // may have several local consumers. Only the 0→1 edge subscribes.
      if (firstLocalSubscriber) _ws.send(JSON.stringify(msg));
    } else {
      // _handlers is the durable subscription source. onopen replays each
      // unique key exactly once; a second pending queue sent every key twice.
      connect({ passive: true });
    }
  }

  function unsubscribe(channel, taskId, handler) {
    const key = _key(channel, taskId);
    const set = _handlers.get(key);
    let lastLocalSubscriber = false;
    if (set) {
      if (handler) {
        set.delete(handler);
        if (set.size === 0) {
          _handlers.delete(key);
          lastLocalSubscriber = true;
        }
      } else {
        _handlers.delete(key);
        lastLocalSubscriber = true;
      }
    }

    // Keep the server subscription alive while ANY local handler still owns
    // this key. Unsubscribing one of two consumers used to silently starve the
    // survivor until the next WebSocket reconnect.
    if (lastLocalSubscriber && _socketIsOpen()) {
      _ws.send(JSON.stringify({action: 'unsubscribe', channel, taskId}));
    }
  }

  function send(msg) {
    if (_socketIsOpen()) {
      _ws.send(JSON.stringify(msg));
    } else {
      /* Queue instead of silently dropping: a control command (e.g. abort)
       *   clicked inside a reconnect gap used to vanish with zero feedback —
       *   the user saw "stop does nothing". Cap the queue; drop oldest. */
      if (_pendingSends.length >= 50) {
        _pendingSends.shift();
        console.warn('[Push] send queue full — dropped oldest queued message');
      }
      _pendingSends.push(msg);
      connect({ passive: true });   // ensure a reconnect is in flight without breaking backoff
    }
  }

  function isConnected() { return _socketIsOpen(); }

  function getLatency() {
    // lastInboundAt doubles as the proof-of-life ledger's public readout —
    // diagnostics can tell "socket silent for N ms" apart from "closed".
    return {
      ms: _latencyMs,
      state: _latencyState,
      connected: _connected,
      everConnected: _everConnected,
      downReason: _connected ? null : _downReason,
      at: Date.now(),
      lastInboundAt: _lastInboundAt,
    };
  }

  function onLatency(fn) {
    if (typeof fn !== 'function') return () => {};
    _latencyListeners.add(fn);
    // Push the current reading immediately so a late subscriber isn't blank
    // until the next probe.
    try { fn(getLatency()); } catch (e) { console.error('[Push] latency listener error:', e); }
    return () => _latencyListeners.delete(fn);
  }

  /* Register a callback fired AFTER a genuine socket RECONNECT (not the first
   *   connect). Used by cross-device sync to reconcile missed `notify` frames
   *   the instant the push channel recovers. Returns an unsubscribe fn. */
  function onReconnect(fn) {
    if (typeof fn !== 'function') return () => {};
    _reconnectListeners.add(fn);
    return () => _reconnectListeners.delete(fn);
  }

  /* Build identity is a low-rate field on the existing pong control frame.
   * Replay the last valid value to late subscribers so boot ordering cannot
   * miss the first socket handshake. The cap makes the transport owner remain
   * bounded even if a caller forgets to unsubscribe. */
  function onBuildId(fn) {
    if (typeof fn !== 'function' || _buildIdListeners.size >= BUILD_ID_LISTENER_MAX) {
      return () => {};
    }
    _buildIdListeners.add(fn);
    if (_lastBuildId) {
      try { fn(_lastBuildId); }
      catch (e) { console.error('[Push] build-id listener error:', e); }
    }
    return () => _buildIdListeners.delete(fn);
  }

  function onStatusChange(fn) {
    if (typeof fn !== 'function') return () => {};
    _statusListeners.add(fn);
    return () => _statusListeners.delete(fn);
  }

  return { connect, subscribe, unsubscribe, send, request, isConnected, getLatency, onLatency, onReconnect, onStatusChange, onBuildId, socketRequestId };
})();

// Public API
function pushSubscribe(channel, taskId, handler) { _push.subscribe(channel, taskId, handler); }
function pushUnsubscribe(channel, taskId, handler) { _push.unsubscribe(channel, taskId, handler); }
function pushConnect() { _push.connect(); }
function pushIsConnected() { return _push.isConnected(); }
function pushGetLatency() { return _push.getLatency(); }
function pushOnLatency(fn) { return _push.onLatency(fn); }
function pushOnReconnect(fn) { return _push.onReconnect(fn); }
function pushOnStatusChange(fn) { return _push.onStatusChange(fn); }
function pushOnBuildId(fn) { return _push.onBuildId(fn); }
function pushRpcRequest(method, params, options) { return _push.request(method, params, options); }

// Lazy/typed modules have their own ESM scope. Publish stable transport
// functions through the private registry; retained sections keep using the
// lexical helpers above. These are functions over the live `_push` owner, not
// captured connection-state snapshots.
runtimeScope.pushSubscribe = pushSubscribe;
runtimeScope.pushUnsubscribe = pushUnsubscribe;
runtimeScope.pushIsConnected = pushIsConnected;
runtimeScope.pushOnReconnect = pushOnReconnect;
runtimeScope.pushOnStatusChange = pushOnStatusChange;
runtimeScope.pushOnLatency = pushOnLatency;
runtimeScope.pushRpcRequest = pushRpcRequest;
/* ===== migrated source: feature-bridge.js ===== */
/* Required Vite feature-entry bridge.
 *
 * The core shell is still a classic bundle, so inline handlers need small
 * globals before the Vite graph has evaluated. These stubs wait for the one
 * registered owner and invoke it exactly once. There is deliberately no
 * all-feature bundle, raw-script, or module-failure rollback path.
 */

function _onReady(fn) {
  try {
    if (document.readyState === 'loading')
      document.addEventListener('DOMContentLoaded', fn, { once: true });
    else fn();
  } catch (e) {
    console.error('[feature-bridge] ready callback failed:', e);
  }
}
runtimeScope._onReady = _onReady;

function _featureLoadError(name, error) {
  console.error('[feature-bridge] required owner ' + name + ' failed:', error);
  try {
    if (typeof showToast === 'function') showToast(t('feature.loadFailed'), 'error');
  } catch (_) { /* the console error remains authoritative */ }
}

function _invokeFeatureOwner(name, args, stub) {
  var bridge = window.TofuModules;
  if (!bridge || typeof bridge.invokeFeature !== 'function') return false;
  if (typeof bridge.canInvokeFeature === 'function' && !bridge.canInvokeFeature(name)) {
    _featureLoadError(name, new Error('No registered frontend owner'));
    return true;
  }
  Promise.resolve(bridge.invokeFeature(name, args, stub)).catch(function (error) {
    _featureLoadError(name, error);
  });
  return true;
}

function _installFeatureStub(name) {
  if (typeof runtimeScope[name] === 'function') return;
  var stub = function () {
    var args = Array.prototype.slice.call(arguments);
    if (_invokeFeatureOwner(name, args, stub)) return;

    var settled = false;
    var finish = function () {
      if (settled) return;
      settled = true;
      window.clearTimeout(timer);
      window.removeEventListener('tofu:modules-ready', finish);
      if (!_invokeFeatureOwner(name, args, stub)) {
        _featureLoadError(name, new Error('Vite module graph did not become ready'));
      }
    };
    var timer = window.setTimeout(finish, 5000);
    window.addEventListener('tofu:modules-ready', finish, { once: true });
  };
  runtimeScope[name] = stub;
}

const _FEATURE_ENTRY_POINTS = [
  'openOrchestration', 'togglePaperMode',
  '_paperPreviewReceipts', '_paperPreviewDiscover', '_paperPreviewOpen',
  'enterImageGenMode', 'exitImageGenMode', 'generateImageDirect',
  '_igCancelGeneration', '_igRetryGenerationTurn',
  'openProjectBrain', 'toggleProjectBrain',
  '_wireConvSyncPush',
  'openDailyReport', 'closeDailyReport',
  'openKnowledgeBase',
  'openProjectModal', 'closeProjectModal',
  'openBrowserExtensionModal', 'closeBrowserExtensionModal',
  'toggleDebug', 'closeDebug', 'copyDebugContent',
  'openRequestInspectorForTask', 'openToolDebugPanel',
  'openCompactionViewer', 'openSlidesEditor',
  'resolveWriteApproval', 'rejectAndDisableTool', 'submitStdinInput', 'submitStdinEof',
  'toggleConvToolsPopover',
  'submitHumanGuidanceChoice', 'submitHumanGuidanceFreeText',
  'selectBatchChoice', 'submitBatchAnswers',
  'openApplyModal', 'closeApplyModal', 'confirmApplyCode',
  '_toggleCostPopover',
  'openUpdateDialog', 'restartServer', 'shutdownServer', 'toggleTimerPanel',
  'toggleMemory', 'openMemoryModal', 'closeMemoryModal',
  'toggleMemoryAddForm', 'toggleMemoryFromModal',
  'installSkillFromFileInput', '_openSkillsStoreFromMemory',
  '_populateSkillsTab', '_populatePreferencesTab', '_renderSettingsUpdatePill',
  'closeUpdateModal', '_skillsSetScope', '_skillsFilter', '_skillsInstallFromInput',
  'refreshPreferences', 'savePreferences',
  'populateToolsInventory', 'searchToolsInventory',
  'openSettings', 'closeSettings', 'saveSettings', 'switchSettingsTab',
  'jumpToSetting',
  '_oauthLogin',
];

_FEATURE_ENTRY_POINTS.forEach(_installFeatureStub);
runtimeScope._FEATURE_ENTRY_POINTS = Object.freeze(_FEATURE_ENTRY_POINTS.slice());
/* ===== migrated source: export-images.js ===== */
/* Lazy adapter for phone-screen image export (frontend/src/features/export-images.ts). */
const ExportImages = (() => {
  function _ports() {
    return {
      getActiveConv: () => (typeof getActiveConv === 'function' ? getActiveConv() : null),
      getTurn: (convId, turnId) => runtimeScope.ConversationTurnStore
        ?.readRuntimeState?.(convId)?.turnsById?.[turnId],
      icon: (name, size) => (typeof Icon === 'function' ? Icon(name, size) : ''),
      showToast: (iconOrMsg, title, detail) => {
        if (typeof showToast === 'function') showToast(iconOrMsg, title, detail);
      },
    };
  }
  function _load() {
    return loadLazyFeature('exportImages', () => import('../features/export-images'));
  }
  return {
    exportMessage: (turnId) => _load().then((mod) => mod.exportMessage(turnId, _ports())),
    exportMessageWithPreview: (turnId) => _load().then((mod) => mod.exportMessageWithPreview(turnId, _ports())),
  };
})();
/* ===== migrated source: artifacts_proxy.js ===== */
/* Demand-loaded proxy for the Artifacts side panel (`artifacts-runtime.generated.js`).
 * Keeps conversations with `hasArtifacts === false` from fetching the ~50 KiB
 * artifact viewer + review/delivery presenters on first screen while preserving
 * the exact `runtimeScope.Artifacts` contract and hydration epoch fencing. */
(function () {
  "use strict";

  const _hints = new WeakMap();
  const _epochs = new WeakMap();
  let _loading = null;
  let _loaded = null;

  function _hideFilesButton() {
    const button = document.getElementById("convFilesBtn");
    if (button) button.style.display = "none";
  }

  function _load() {
    if (_loaded) return Promise.resolve(_loaded);
    if (!_loading) {
      const loader = runtimeScope._loadArtifactsRuntime;
      if (typeof loader !== "function") {
        return Promise.reject(new Error("Artifacts runtime loader is unavailable"));
      }
      _loading = Promise.resolve(loader()).then(function () {
        _loaded = runtimeScope.Artifacts;
        return _loaded;
      }, function (err) {
        _loading = null;
        throw err;
      });
    }
    return _loading;
  }

  runtimeScope.Artifacts = {
    open: function (id) {
      return _load().then(function (artifacts) { return artifacts.open(id); });
    },
    closePanel: function () {
      if (_loaded) _loaded.closePanel();
      else if (_loading) void _loading.then(function (artifacts) { artifacts.closePanel(); });
    },
    showLibrary: function () {
      return _load().then(function (artifacts) { return artifacts.showLibrary(); });
    },
    hydrateConversation: async function (conv, hasArtifacts) {
      if (!conv || !conv.id) return;
      const epoch = (_epochs.get(conv) || 0) + 1;
      _epochs.set(conv, epoch);
      _hints.set(conv, hasArtifacts);
      if (!runtimeScope.ConversationSurfacePresentation?.isMounted?.(conv.id)) return;
      if (hasArtifacts === false) {
        _hideFilesButton();
        return;
      }
      const artifacts = await _load();
      if (_epochs.get(conv) !== epoch) return;
      return artifacts.hydrateConversation(conv, _hints.get(conv));
    },
    activateConversation: function (conv) {
      _hideFilesButton();
      if (!conv || !_hints.has(conv) || _hints.get(conv) === false) return;
      const epoch = (_epochs.get(conv) || 0) + 1;
      _epochs.set(conv, epoch);
      void _load().then(function (artifacts) {
        if (_epochs.get(conv) !== epoch) return;
        return artifacts.hydrateConversation(conv, _hints.get(conv));
      });
    },
    refreshConversationFiles: function () {
      _hideFilesButton();
    },
    getConversationFiles: function () {
      return _loaded && typeof _loaded.getConversationFiles === "function"
        ? _loaded.getConversationFiles() : [];
    },
  };
})();
/* ===== migrated source: ui/conversation_list.js ===== */
/* ═══════════════════════════════════════════════════════════════════
   conversation list — extracted from ui.js (split 2026-05-28)

   Conversation list rendering — sidebar conv list, folder tabs, search.

   This file is concatenated by Vite's module graph — symbols share
   the same window scope as every other frontend/src/runtime/*.js file. No
   exports / imports needed.
   ═══════════════════════════════════════════════════════════════════ */

function formatConvTime(ts) {
  const labels = conversationTimestampLabels(
    ts, Date.now(), document.documentElement.lang,
    t('sidebar.dateToday'), t('sidebar.dateYesterday'),
  );
  if (!labels) return '';
  return `<span class="conv-date-text">${escapeHtml(labels.date)}</span><span class="conv-date-sep">·</span><span class="conv-date-time">${labels.time}</span>`;
}

/* ── Date grouping for the conversation list ──
 * Rows are sorted recency-first (_convSorter), so each date bucket is a
 * contiguous run. Each bucket gets a clickable header that folds its rows.
 * The ">30 days" ("older") bucket starts collapsed. */
const _CONV_OLDER_DAYS = 30;
/** Set of date-group keys currently collapsed. "older" starts collapsed by
 *  default; every other key only lands here via an explicit user toggle. */
const _collapsedConvGroups = new Set(['older']);
/** Keys the user has EXPLICITLY toggled this session. A user's choice always
 *  wins over the force-expand guards below (which exist only to stop the
 *  default-collapsed "older" bucket from hiding the whole list on load). */
const _userToggledConvGroups = new Set();

/** Classify a timestamp into a date-group key. */
/* Canonical date-group order for the sidebar sections. Sorting group-FIRST
 * keeps every date bucket a single contiguous run — the invariant the
 * grouped renderer relies on when emitting section headers. Floating active
 * conversations across group boundaries interleaved the sections into
 * 今天→昨天→今天 (duplicate headers). */
const _CONV_GROUP_RANK = { today: 0, yesterday: 1, prev7: 2, prev30: 3, older: 4 };

function _convGroupRank(c) {
  const r = _CONV_GROUP_RANK[_convDateGroupKey(c.updatedAt || c.createdAt)];
  return r === undefined ? _CONV_GROUP_RANK.older : r;
}

let _cachedStartTodayMs = 0;
let _cachedTomorrowStartMs = 0;
function _startOfTodayMs() {
  const nowMs = Date.now();
  if (nowMs >= _cachedStartTodayMs && nowMs < _cachedTomorrowStartMs) {
    return _cachedStartTodayMs;
  }
  const now = new Date(nowMs);
  _cachedStartTodayMs = new Date(now.getFullYear(), now.getMonth(), now.getDate()).getTime();
  _cachedTomorrowStartMs = new Date(now.getFullYear(), now.getMonth(), now.getDate() + 1).getTime();
  return _cachedStartTodayMs;
}

function _convDateGroupKey(ts) {
  if (!ts) return 'older';
  const startToday = _startOfTodayMs();
  const dayMs = 86400000;
  if (ts >= startToday) return 'today';
  if (ts >= startToday - dayMs) return 'yesterday';
  if (ts >= startToday - 6 * dayMs) return 'prev7';
  if (ts >= startToday - (_CONV_OLDER_DAYS - 1) * dayMs) return 'prev30';
  return 'older';
}

const _CONV_GROUP_I18N = {
  today: 'sidebar.dateToday',
  yesterday: 'sidebar.dateYesterday',
  prev7: 'sidebar.datePrev7',
  prev30: 'sidebar.datePrev30',
  older: 'sidebar.dateOlder',
};

/** Collapsible section-header markup for a date-group key + its row count. */
function _convGroupHeaderHtml(key, count, collapsed) {
  const label = t(_CONV_GROUP_I18N[key] || key);
  const chevron = `<svg class="conv-date-chevron" width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><polyline points="6 9 12 15 18 9"/></svg>`;
  return `<button type="button" class="conv-date-group${collapsed ? ' collapsed' : ''}" data-group="${key}" data-tofu-action="_toggleConvGroup('${key}')">` +
    `${chevron}<span class="conv-date-label">${label}</span><span class="conv-date-count">${count}</span></button>`;
}

/** Toggle a date group's collapsed state and re-render. */
function _toggleConvGroup(key) {
  _userToggledConvGroups.add(key);
  if (_collapsedConvGroups.has(key)) _collapsedConvGroups.delete(key);
  else _collapsedConvGroups.add(key);
  _lastConvListHash = "";          // force a full rebuild past the hash guard
  renderConversationList();
}

let _lastConvListHash = "";
let _lastConvStructHash = "";        // struct part of the split hash (row identity/order/title/date/folder)
let _lastRenderedSearchQuery = "";   // guard: skip background re-renders in search mode

/* Streamed Turn projections of every bound conversation (mostly background
 * Workers, many per second) only request the list: one render per display
 * frame serves them all. Direct calls stay synchronous and settle a pending
 * request. */
const _conversationListRender = createCoalescedRender(
  createAnimationFrameScheduler(globalThis), () => renderConversationList());
function requestConversationListRender() { _conversationListRender.request(); }

/* PERF: Fast-path for conversation switch — instead of rebuilding the
 * entire sidebar from scratch (O(N) HTML generation + innerHTML assignment),
 * just move the .active class between two DOM elements (O(1)).
 * Returns true if the fast-path was sufficient, false if a full rebuild is needed. */
let _lastActiveConvId = null;
function _swapActiveConvItem(newActiveId) {
  if (sidebarSearchQuery) return false; // search mode — need full rebuild
  const oldId = _lastActiveConvId;
  /* No-op only if the DOM already reflects the active state. A prior
   * hash-skipped render can leave _lastActiveConvId pointing at a conv
   * whose .active class was never applied (or applied to the wrong row),
   * which is what makes the active indicator dot + status tag silently
   * disappear. Verify the target row actually carries .active before
   * trusting the cache; otherwise fall through and re-apply it. */
  if (oldId === newActiveId) {
    if (!newActiveId) return true;
    const cur = document.querySelector(`.conv-item[data-conv-id="${CSS.escape(newActiveId)}"]`);
    if (cur && cur.classList.contains('active')) return true;
    if (!cur) return false; // not in DOM yet — need full rebuild
    document.querySelectorAll('.conv-item.active').forEach(el => {
      if (el !== cur) el.classList.remove('active');
    });
    cur.classList.add('active');
    _lastConvListHash = "";
    return true;
  }
  /* Locate the new row FIRST — if it isn't in the DOM yet we must NOT
   * mutate any state (neither _lastActiveConvId nor the old row's class),
   * otherwise the subsequent renderConversationList() can early-return on
   * a stale hash and leave the sidebar with no active row at all. */
  if (newActiveId) {
    const newEl = document.querySelector(`.conv-item[data-conv-id="${CSS.escape(newActiveId)}"]`);
    if (!newEl) {
      /* New conv not in DOM yet — need a full rebuild. Force the hash to
       * miss so the caller's renderConversationList() actually repaints. */
      _lastConvListHash = "";
      return false;
    }
    /* Clear .active from every currently-active row (defensive: there
     * should be exactly one, but a desynced cache may have left several),
     * then activate the target. */
    document.querySelectorAll('.conv-item.active').forEach(el => {
      if (el !== newEl) el.classList.remove('active');
    });
    newEl.classList.add('active');
  } else if (oldId) {
    const oldEl = document.querySelector(`.conv-item[data-conv-id="${CSS.escape(oldId)}"]`);
    if (oldEl) oldEl.classList.remove('active');
  }
  _lastActiveConvId = newActiveId;
  /* Invalidate the hash so a subsequent full renderConversationList()
   * won't skip due to stale hash (the hash includes active state). */
  _lastConvListHash = "";
  return true;
}

/* ── Folder tab bar ── */
let _lastFolderTabsHash = '';
let _lastFolderTabsContentHash = '';
let _lastFolderTabsStructHash = '';

/* i18n race fix: the locale chunk is a dynamic import that lands AFTER the
 * IndexedDB cache-first sidebar paint (hydrateConversationCatalogFromCache) on any cold
 * load — guaranteed on a cache-bypassing force refresh, where it queues
 * behind the multi-MB app chunk. Every t() read in that first paint therefore
 * renders the RAW KEY (sidebar.dateToday / sidebar.uncategorized / …), and
 * the hash guards above would skip every later repaint because the
 * conversation DATA never changed — leaving the keys stuck on screen.
 * _applyI18n() can't help either: this list is JS-built innerHTML without
 * data-i18n attributes. i18n ready() and every live language switch dispatch
 * `tofu:language-change` (same pattern as the pet / skills / settings /
 * memory panels), so invalidate ALL sidebar render guards and force one full
 * repaint once a real translation table exists. */
window.addEventListener('tofu:language-change', function () {
  if (!document.getElementById('convList')) return;
  _lastConvListHash = '';
  _lastConvStructHash = '';
  _lastRenderedSearchQuery = '';   // search-mode guard: force a rebuild too
  _lastFolderTabsHash = '';
  _lastFolderTabsContentHash = '';
  _lastFolderTabsStructHash = '';
  if (typeof renderConversationList === 'function') renderConversationList();
  if (!runtimeScope.paperMode) {
    const active = conversations.find(item => item.id === activeConvId);
    const topbar = document.getElementById('topbarTitle');
    const shown = active ? _conversationDisplayTitle(active.title, t('chat.newConversation')) : '';
    // The default sentinel and server role titles are shown through a localized label.
    if (topbar && active && shown !== active.title) {
      topbar.textContent = shown;
    } else if (topbar && !activeConvId
        && !topbar.querySelector('.topbar-folder-badge')) {
      topbar.textContent = _conversationDisplayTitle(
        'New Chat', t('chat.newConversation'));
    }
  }
});

/* Vertical project-rail collapsed/expanded state (icon-only ⇄ labeled),
 * persisted like the old expand state. Kept in localStorage so the choice
 * survives reloads and spans conversations. The toggle handler in
 * main_folders_mobile.js writes the SAME key. */
const RAIL_COLLAPSE_KEY = 'tofu_project_rail_collapsed';
const RAIL_HAS_FOLDERS_KEY = 'tofu_has_folders';
function _readRailCollapsed() {
  try { return localStorage.getItem(RAIL_COLLAPSE_KEY) === '1'; }
  catch (_e) { return false; }
}
/* Persist the "does this user have ≥1 folder" hint + keep the pre-paint
 * html[data-rail] attribute in sync. The inline script in index.html reads the
 * localStorage hint on the NEXT load to settle the sidebar width BEFORE first
 * paint (zero CLS). Syncing the attribute here also keeps THIS session correct
 * if the rail appears/disappears after load (first folder created, or the
 * zero-folder correction after a fresh install). */
function _persistRailHint(hasRail) {
  /* Runs on every list render: a rewrite of an equal value still writes
   * storage and restyles the document root. */
  try {
    if (hasRail) {
      if (localStorage.getItem(RAIL_HAS_FOLDERS_KEY) !== '1') localStorage.setItem(RAIL_HAS_FOLDERS_KEY, '1');
    } else if (localStorage.getItem(RAIL_HAS_FOLDERS_KEY) !== null) {
      localStorage.removeItem(RAIL_HAS_FOLDERS_KEY);
    }
  } catch (_e) { /* private-mode / disabled storage — hint is best-effort */ }
  try {
    const root = document.documentElement;
    const rail = hasRail ? (_readRailCollapsed() ? 'collapsed' : 'full') : null;
    if (rail === null) root.removeAttribute('data-rail');
    else if (root.getAttribute('data-rail') !== rail) root.setAttribute('data-rail', rail);
  } catch (_e) { /* no document root — non-DOM context */ }
}



function renderFolderTabs(folders, activeFolderId, allConvs) {
  const tabsEl = document.getElementById('folderTabs');
  if (!tabsEl) return;
  try {
    _renderFolderTabsInner(tabsEl, folders, activeFolderId, allConvs);
  } catch (e) {
    console.error('[renderFolderTabs] Error:', e);
    // On error, ensure the rail isn't left in a broken state — minimal fallback.
    try { tabsEl.innerHTML = '<div class="project-rail-list"><button class="folder-tab folder-tab-add" title="New folder"><svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5"><line x1="12" y1="5" x2="12" y2="19"/><line x1="5" y1="12" x2="19" y2="12"/></svg></button></div>'; } catch(_) {}
  }
}

/* Derive a 1–2 char monogram for a project tile. A single glyph is a poor
 * recognition cue (the owner's complaint), so we prefer two: initials of the
 * first two whitespace/`-`/`_`/`/`-separated words (e.g. "Machine Learning" →
 * "ML", "arxiv-papers" → "AP"); for a single word, its first two LETTERS
 * ("chatui" → "CH"). CJK names take the FIRST TWO characters as-is (already
 * dense and legible). Falls back to "•" for an empty/symbol-only name. */
function _folderMonogram(name) {
  const s = String(name || '').trim();
  if (!s) return '•';
  // CJK (Han/Hiragana/Katakana/Hangul) — two chars carry meaning; use them raw.
  if (/[\u3040-\u30ff\u3400-\u9fff\uac00-\ud7af]/.test(s)) {
    return Array.from(s).slice(0, 2).join('');
  }
  const words = s.split(/[\s\-_/.]+/).filter(Boolean);
  if (words.length >= 2) {
    return (words[0][0] + words[1][0]).toUpperCase();
  }
  const w = words[0] || s;
  return w.slice(0, 2).toUpperCase();
}

/* Deterministic tile background for a project whose owner never picked a color.
 * Without this, every uncolored folder fell back to the single `var(--accent)`,
 * so N uncolored projects were one indistinguishable color block — defeating
 * the at-a-glance recognition the rail exists for. We derive a STABLE hue by
 * hashing the folder id (falling back to name) and spreading it around the
 * wheel, at a fixed pastel S/L that reads on both dark and parchment themes.
 * Same folder → same color across every render/session (hash is pure). */
function _folderColor(f) {
  if (f && f.color) return f.color;
  const key = String((f && (f.id || f.name)) || '');
  if (!key) return 'var(--accent)';
  let h = 0;
  for (let i = 0; i < key.length; i++) {
    h = (h * 31 + key.charCodeAt(i)) >>> 0;
  }
  return `hsl(${h % 360} 52% 55%)`;
}

function _renderFolderTabsInner(tabsEl, folders, activeFolderId, allConvs) {
  const safeFolders = folders || [];
  const safeConvs = allConvs || [];

  /* ── Zero-folder degradation ──
   * A user who never made a folder must NOT be forced into a two-pane rail
   * layout. With 0 folders the rail is hidden entirely (single-column list,
   * exactly as before) and only the discreet "+ New folder" quick-add entry
   * point shows. The rail materializes once ≥1 folder exists. The sidebar
   * `.has-rail` class drives the CSS grid/flex split. */
  const sidebarEl = tabsEl.closest('.sidebar') || document.getElementById('sidebar');
  const hasRail = safeFolders.length > 0;
  if (sidebarEl) sidebarEl.classList.toggle('has-rail', hasRail);
  // Persist the width hint + sync html[data-rail] so the NEXT load paints at
  // the right width (zero CLS), and so an appear/disappear this session is
  // reflected on the root immediately.
  _persistRailHint(hasRail);
  if (!hasRail) {
    tabsEl.innerHTML = '';
    _lastFolderTabsHash = '';
    _lastFolderTabsContentHash = '';
    _lastFolderTabsStructHash = '';
    return;
  }
  tabsEl.style.display = '';

  // Single linear pass: compute per-folder counts, uncategorized count,
  // latest activity time, and active streaming flags together.
  const folderIds = new Set(safeFolders.map(f => f.id));
  const countMap = {};
  const lastActiveMap = {};
  const streamingFolderIds = new Set();
  let uncategorizedCount = 0;
  // Router chats open from the main coordinator's card, never as rows; a count must match the rows.
  const routerIds = new Set(runtimeScope.routerConversationIds?.() || []);
  for (const c of safeConvs) {
    const fid = c.folderId;
    const inKnownFolder = Boolean(fid && folderIds.has(fid));
    if (!routerIds.has(c.id)) {
      if (inKnownFolder) {
        countMap[fid] = (countMap[fid] || 0) + 1;
      } else {
        uncategorizedCount++;
      }
    }
    if (inKnownFolder) {
      const ts = c.updatedAt || c.createdAt || 0;
      if (!lastActiveMap[fid] || ts > lastActiveMap[fid]) {
        lastActiveMap[fid] = ts;
      }
      if (!streamingFolderIds.has(fid) && (convIsBusy(c) || c._translating || c._memoryPrefetching)) {
        streamingFolderIds.add(fid);
      }
    }
  }

  /* Reflect the persisted collapsed/expanded choice on the sidebar every
   * render (cheap class toggle, outside the structural fast path so it always
   * self-heals to the stored value). */
  const railCollapsed = _readRailCollapsed();
  if (sidebarEl) sidebarEl.classList.toggle('rail-collapsed', railCollapsed);

  // Split hash: content hash (folders/counts/names) vs active-tab hash
  // When only the active tab changes, skip full DOM rebuild and just swap .active class
  const _joinPaths = (val) => (Array.isArray(val) ? val.join('\u001f') : (val ? String(val) : ''));
  const streamKey = [...streamingFolderIds].sort().join(',');
  const structHash = `U${uncategorizedCount}|${safeFolders.map(f=>`${f.id}|${f.name}|${f.color||''}|${_joinPaths(f.projectPaths || f.projectPath)}|${_joinPaths(f.readOnlyPaths)}|${lastActiveMap[f.id]||0}|${countMap[f.id]||0}`).join(',')}`;
  const contentHash = `${structHash}|S${streamKey}`;
  const fullHash = `${activeFolderId||''}|${contentHash}`;
  if (fullHash === _lastFolderTabsHash) return;

  const contentChanged = contentHash !== _lastFolderTabsContentHash;
  const structChanged = structHash !== _lastFolderTabsStructHash;
  _lastFolderTabsHash = fullHash;
  _lastFolderTabsContentHash = contentHash;
  _lastFolderTabsStructHash = structHash;

  // Fast path: only active tab and/or streaming state changed — update classes in-place, no DOM rebuild
  if (!structChanged) {
    const btns = tabsEl.querySelectorAll('.folder-tab[data-folder-id]');
    btns.forEach(btn => {
      const fid = btn.dataset.folderId;
      btn.classList.toggle('active', fid === (activeFolderId || ''));
      const dot = btn.querySelector('.folder-tab-dot');
      if (dot) dot.classList.toggle('streaming', streamingFolderIds.has(fid));
    });
    return;
  }

  /* Rank by the project's most recent SIGNAL, counting creation as one: a
   * just-created project has no conversations yet, so activity-only ranking
   * scored it 0 and buried it at the rail bottom — exactly when the user is
   * about to file something into it. */
  const _folderSortTs = (f) => Math.max(lastActiveMap[f.id] || 0, f.createdAt || 0);
  const sortedFolders = [...safeFolders].sort((a, b) => _folderSortTs(b) - _folderSortTs(a) || (a.order || 0) - (b.order || 0));

  /* ── Vertical project rail ──
   * Each project is a full-width ROW (dot + name + count) so names of any
   * length align into clean columns — no ragged wrap. The rail scrolls
   * vertically when it overflows; there is no more +N expand toggle.
   * Row DOM contract is UNCHANGED from the pill era: `.folder-tab` with
   * `data-folder-id` (empty string = 未分类), an inner `.folder-tab-dot`
   * (streaming pulse) and `.folder-tab-name`, so _initFolderTabs' click /
   * context-menu / long-press / drag-drop handlers all keep working. */
  const railTitle = escapeHtml(t('sidebar.projects'));
  const collapseTip = railCollapsed ? escapeHtml(t('sidebar.expandRail')) : escapeHtml(t('sidebar.collapseRail'));
  let html = '';
  html += `<div class="project-rail-head">`;
  html += `<span class="project-rail-title">${railTitle}</span>`;
  html += `<button class="project-rail-collapse" title="${collapseTip}" aria-label="${collapseTip}">`;
  html += `<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><polyline points="15 18 9 12 15 6"/></svg>`;
  html += `</button></div>`;
  html += '<div class="project-rail-list">';

  // "未分类" row — conversations not in any folder (uses the inbox glyph as its "dot")
  const ucBadge = uncategorizedCount > 0 ? `<span class="folder-tab-count">${uncategorizedCount}</span>` : '';
  html += `<button class="folder-tab folder-tab-uncat${!activeFolderId ? ' active' : ''}" data-folder-id="" title="${escapeHtml(t('sidebar.uncategorized'))}">`;
  html += `<span class="folder-tab-dot folder-tab-inbox-dot"><svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="22 12 16 12 14 15 10 15 8 12 2 12"/><path d="M5.45 5.11L2 12v6a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2v-6l-3.45-6.89A2 2 0 0 0 16.76 4H7.24a2 2 0 0 0-1.79 1.11z"/></svg></span>`;
  html += `<span class="folder-tab-name">${escapeHtml(t('sidebar.uncategorized'))}</span>${ucBadge}</button>`;

  // Project rows
  for (const f of sortedFolders) {
    const fcolor = escapeHtml(_folderColor(f));
    const fname = escapeHtml(f.name);

    const roots = folderDefaultProjectPaths(f.id);
    const summary = roots.length ? t('folder.settings.rootCount', { n: roots.length }) : t('folder.settings.noRoots');
    const folderTip = escapeHtml([f.name, summary, ...roots].join('\n'));
    const isActive = activeFolderId === f.id;
    const cnt = countMap[f.id] || 0;
    const badge = cnt > 0 ? `<span class="folder-tab-count">${cnt}</span>` : '';
    const dotStreaming = streamingFolderIds.has(f.id) ? ' streaming' : '';
    const mono = _folderMonogram(f.name);
    html += '<div class="folder-tab-row">';
    html += `<button class="folder-tab${isActive ? ' active' : ''}" data-folder-id="${escapeHtml(f.id)}" title="${folderTip}" aria-label="${escapeHtml(f.name + ': ' + summary)}">`;
    html += `<span class="folder-tab-dot${dotStreaming}" style="background:${fcolor}" data-initial="${escapeHtml(mono)}" data-mono-len="${mono.length}"></span>`;
    html += `<span class="folder-tab-copy"><span class="folder-tab-name">${fname}</span><span class="folder-tab-summary">${escapeHtml(summary)}</span></span>${badge}`;
    html += `</button></div>`;
  }
  html += '</div>';
  // Footer "+ New project" row — always visible at the rail bottom.
  html += `<button class="folder-tab folder-tab-add" title="${escapeHtml(t('sidebar.newFolder'))}">`;
  html += `<span class="folder-tab-dot folder-tab-add-dot"><svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round"><line x1="12" y1="5" x2="12" y2="19"/><line x1="5" y1="12" x2="19" y2="12"/></svg></span>`;
  html += `<span class="folder-tab-name">${escapeHtml(t('sidebar.newFolder'))}</span>`;
  html += `</button>`;
  tabsEl.innerHTML = html;

  mountFolderConfigControls(tabsEl, t('folder.settings.title'));
}

/* ═══════════════════════════════════════════════════════════════════
 * PERF: Windowed conversation-list rendering.
 *
 * Rendering all N conversation rows synchronously (innerHTML of the full
 * `filtered` set) was the dominant cold-load long-task: with a couple
 * thousand convs it produced >2000 DOM children, ~65k total page nodes,
 * 700ms+ of forced reflow, and starved LCP. Instead we render only the
 * first page up-front and append further pages as a bottom sentinel
 * scrolls into the #convList viewport.
 *
 * Correctness contract with the three fast paths in renderConversationList:
 *   • The active conv is always forced into the FIRST page (see
 *     _renderConvWindow) so its .active indicator / status dot never
 *     depends on a row that hasn't been scrolled into existence.
 *   • The status-only fast path SKIPS rows not currently in the DOM
 *     (windowed-out) instead of bailing to a full rebuild — windowed rows
 *     read live status via _buildConvItemHTML when later appended.
 *   • _swapActiveConvItem already falls back to a full rebuild when its
 *     target row isn't found, which re-windows from the top.
 * ═══════════════════════════════════════════════════════════════════ */
const _CONV_WINDOW_PAGE = 50;          // rows rendered per page
const _CONV_WINDOW_PREFETCH_PX = 600;  // append the next page this far before the sentinel is reached
let _convVirtual = { observer: null, sentinel: null, loadMoreObserver: null };

/** Disconnect any active windowing/load-more observers and drop the sentinel ref. */
function _teardownConvVirtual() {
  if (_convVirtual.observer) {
    try { _convVirtual.observer.disconnect(); } catch (_e) { /* ignore */ }
    _convVirtual.observer = null;
  }
  if (_convVirtual.loadMoreObserver) {
    try { _convVirtual.loadMoreObserver.disconnect(); } catch (_e) { /* ignore */ }
    _convVirtual.loadMoreObserver = null;
  }
  _convVirtual.sentinel = null;
}

/**
 * Build the render plan for `filtered`: a flat list of items, each either a
 * date-group header, a conversation row, or the collapsed-"older" toggle.
 * `filtered` is recency-sorted so each date bucket is one contiguous run.
 * The ">30 days" bucket is collapsed behind a toggle unless expanded (or the
 * active conv lives in it, or it's the ONLY populated group — in those cases
 * it's force-expanded so its rows are always visible and clickable).
 *
 * @returns {Array<{type:'header'|'conv'|'older'|'older-collapse', key?:string, conv?:object, count?:number}>}
 */
function _buildConvPlan(filtered) {
  /* Per-group row counts so each header shows its size. */
  const counts = {};
  for (const c of filtered) {
    const key = _convDateGroupKey(c.updatedAt || c.createdAt);
    counts[key] = (counts[key] || 0) + 1;
  }
  /* Keep the active conv's group always expanded so its row never hides. */
  const activeKey = activeConvId
    ? (() => { const a = filtered.find(c => c.id === activeConvId); return a ? _convDateGroupKey(a.updatedAt || a.createdAt) : null; })()
    : null;

  /* Never auto-collapse the ONLY populated group. The "older" (>30d) bucket
   * starts collapsed, but for a user whose conversations are ALL older than 30
   * days that would hide every row behind a single collapsed header — the
   * sidebar looks empty and clicks land on nothing (no .conv-item is rendered).
   * When a single group holds all the rows, force it expanded regardless of
   * its remembered collapsed state, so there is always something to click. */
  const _soleGroupKey = Object.keys(counts).length === 1 ? Object.keys(counts)[0] : null;

  /* Bucket rows by group so each section header emits EXACTLY ONCE in
   * canonical rank order. (The contiguous-run walk would emit a duplicate
   * header whenever the incoming order isn't perfectly group-contiguous —
   * _convSorter now guarantees that, but bucketing makes the plan correct
   * for ANY input order, e.g. search results or the incremental fast path.) */
  const buckets = new Map();  // key -> conv[]
  for (const c of filtered) {
    const key = _convDateGroupKey(c.updatedAt || c.createdAt);
    let rows = buckets.get(key);
    if (!rows) { rows = []; buckets.set(key, rows); }
    rows.push(c);
  }
  const orderedKeys = [...buckets.keys()].sort((ka, kb) =>
    (_CONV_GROUP_RANK[ka] ?? _CONV_GROUP_RANK.older) - (_CONV_GROUP_RANK[kb] ?? _CONV_GROUP_RANK.older));

  /** @type {Array<{type:'header'|'conv', key?:string, count?:number, collapsed?:boolean, conv?:object}>} */
  const plan = [];
  for (const key of orderedKeys) {
    /* An explicit user toggle always wins; the active-conv / sole-group
     * force-expand only guards the default (never-user-touched) state so a
     * default-collapsed "older" bucket can't hide the whole list on load. */
    const collapsed = _collapsedConvGroups.has(key) &&
      (_userToggledConvGroups.has(key) || (key !== activeKey && key !== _soleGroupKey));
    plan.push({ type: 'header', key, count: buckets.get(key).length, collapsed });
    if (collapsed) continue;   // rows hidden under a collapsed header
    for (const c of buckets.get(key)) plan.push({ type: 'conv', conv: c });
  }
  return plan;
}

/** Render a single plan item to HTML. */
function _planItemHtml(item) {
  if (item.type === 'header') return _convGroupHeaderHtml(item.key, item.count, item.collapsed);
  const c = item.conv;
  return _buildConvItemHTML(c, escapeHtml(_conversationDisplayTitle(
    c.title, t('chat.newConversation'))), "");
}

/**
 * Render `filtered` into `listEl` with bottom-sentinel windowing. Renders
 * the first page (extended downward if needed so the active conv is always
 * included), then lazily appends subsequent pages on scroll. Rows are grouped
 * under date-section headers via the render plan from _buildConvPlan().
 */
function _renderConvWindow(listEl, filtered) {
  _teardownConvVirtual();

  const plan = _buildConvPlan(filtered);

  /* Ensure the active row is within the initial window so its .active
   * class + status dot are present immediately (sorted recent-first means
   * this is almost always near the top, but a click on an old conv can be
   * deep). Index is into the PLAN (headers shift positions). */
  let firstEnd = _CONV_WINDOW_PAGE;
  if (activeConvId) {
    const ai = plan.findIndex(it => it.type === 'conv' && it.conv.id === activeConvId);
    if (ai >= firstEnd) firstEnd = ai + 1;
  }
  firstEnd = Math.min(firstEnd, plan.length);

  let html = "";
  for (let i = 0; i < firstEnd; i++) {
    html += _planItemHtml(plan[i]);
  }
  listEl.innerHTML = html;

  /* Everything fits in the first window — no sentinel/observer needed. */
  if (firstEnd >= plan.length) return;

  let cursor = firstEnd;
  const sentinel = document.createElement('div');
  sentinel.className = 'conv-window-sentinel';
  sentinel.setAttribute('aria-hidden', 'true');
  listEl.appendChild(sentinel);
  _convVirtual.sentinel = sentinel;

  const obs = new IntersectionObserver((entries) => {
    /* Ignore stale callbacks from a sentinel that's been torn down. */
    if (_convVirtual.sentinel !== sentinel) return;
    if (!entries.some(e => e.isIntersecting)) return;

    const end = Math.min(cursor + _CONV_WINDOW_PAGE, plan.length);
    let frag = "";
    for (let i = cursor; i < end; i++) {
      frag += _planItemHtml(plan[i]);
    }
    sentinel.insertAdjacentHTML('beforebegin', frag);
    cursor = end;

    if (cursor >= plan.length) {
      _teardownConvVirtual();
      return;
    }
    /* The sentinel may still be inside the prefetch zone after the append
     * (true→true gives no new callback). Re-observe on the next frame to
     * force a fresh intersection check so paging chains until the sentinel
     * is pushed below the prefetch margin. */
    obs.unobserve(sentinel);
    requestAnimationFrame(() => {
      if (_convVirtual.sentinel === sentinel && _convVirtual.observer === obs) {
        obs.observe(sentinel);
      }
    });
  }, { root: listEl, rootMargin: `0px 0px ${_CONV_WINDOW_PREFETCH_PX}px 0px` });

  obs.observe(sentinel);
  _convVirtual.observer = obs;
}


/* ── C3/C4 — global keyset pagination of the sidebar window ─────────────
 * The top-N sidebar window (Epic D4) is a performance floor, not a ceiling:
 * conversations that sort past it must stay REACHABLE. While the server
 * total exceeds what is loaded, a "N earlier · Load more" affordance hangs
 * below the windowed list (CSS at styles.css .conv-load-more); clicking it —
 * or scrolling it into view — fetches the next keyset page
 * (Api.conversations.listPage) and merges it via mergeConversationCatalogRows. */
let _loadingMoreGlobalConvs = false;

// Search opens can add isolated, much older shells; they are not a page boundary.
let _globalConvPageBoundary = null;
function _oldestGlobalConvBoundary(rows) {
  let boundary = null;
  for (const c of rows) {
    if (!c?.id) continue;
    const ts = c.updatedAt || c.createdAt || 0;
    if (!boundary || ts < boundary.ts || (ts === boundary.ts && c.id < boundary.id)) {
      boundary = { ts, id: c.id };
    }
  }
  return boundary;
}

/* True only for the GLOBAL list (not a folder view, not search) when the
 * server reports more conversations than are currently in memory. */
function _hasMoreGlobalConvs() {
  if (typeof getActiveFolderId === 'function' && getActiveFolderId()) return false;
  const total = typeof getServerTotalCount === 'function' ? getServerTotalCount() : null;
  if (!Number.isFinite(total)) return false;
  return total > conversations.length;
}

function _unloadedGlobalConvCount() {
  const total = typeof getServerTotalCount === 'function' ? getServerTotalCount() : null;
  if (!Number.isFinite(total)) return 0;
  return Math.max(0, total - conversations.length);
}

/* Append the load-more affordance to `listEl` (no-op when caught up). */
function _appendLoadMoreAffordance(listEl) {
  if (!listEl || !_hasMoreGlobalConvs()) return;
  const n = _unloadedGlobalConvCount();
  const btn = document.createElement('button');
  btn.type = 'button';
  btn.className = 'conv-load-more';
  btn.textContent = (typeof t === 'function'
    ? t('sidebar.loadMoreEarlier')
    : '{n} earlier conversations not loaded · Load more').replace('{n}', String(n));
  btn.addEventListener('click', () => { loadMoreGlobalConvs(); });
  listEl.appendChild(btn);
  /* C3: scrolling the affordance into view auto-loads (same handler as the
   * click). The window sentinel pages IN-MEMORY rows; this pages the SERVER
   * once the in-memory rows run out. */
  if (typeof IntersectionObserver === 'function') {
    if (_convVirtual.loadMoreObserver) {
      try { _convVirtual.loadMoreObserver.disconnect(); } catch (_e) { /* ignore */ }
      _convVirtual.loadMoreObserver = null;
    }
    const obs = new IntersectionObserver((entries) => {
      if (!entries.some(e => e.isIntersecting)) return;
      obs.disconnect();
      if (_convVirtual.loadMoreObserver === obs) _convVirtual.loadMoreObserver = null;
      loadMoreGlobalConvs();
    }, { root: listEl, rootMargin: '0px 0px 200px 0px' });
    _convVirtual.loadMoreObserver = obs;
    obs.observe(btn);
  }
}

/* Fetch the next keyset page (cursor = oldest in-memory conv) and merge it. */
async function loadMoreGlobalConvs() {
  if (_loadingMoreGlobalConvs || !_hasMoreGlobalConvs()) return;
  _loadingMoreGlobalConvs = true;
  try {
    const boundary = _globalConvPageBoundary || _oldestGlobalConvBoundary(conversations);
    if (!boundary) return;
    const data = await Api.conversations.listPage(boundary.ts, boundary.id, 200);
    const rows = (data && (data.conversations || data.items)) || [];
    if (rows.length && typeof mergeConversationCatalogRows === 'function') {
      const added = mergeConversationCatalogRows(rows);

      _globalConvPageBoundary = _oldestGlobalConvBoundary(rows) || boundary;
      if (added > 0) renderConversationList();
    }
  } catch (e) {
    console.warn('[sidebar] loadMoreGlobalConvs failed:', e && e.message);
  } finally {
    _loadingMoreGlobalConvs = false;
  }
}

function renderConversationList() {
  _conversationListRender.settle();
  // The list view (not search) reconciles the Coordinator groups itself below.
  runtimeScope.presenceRefresh?.({ withoutGroups: !sidebarSearchQuery });
  const listEl = document.getElementById("convList"),
    statsEl = document.getElementById("sidebarSearchStats");
  if (!sidebarSearchQuery) {
    const _wasSearching = !!_lastRenderedSearchQuery;

    _sidebarSearchController.clear();
    _lastRenderedSearchQuery = "";   // reset when exiting search mode
    // Runs on every projected Turn change of any conversation.
    if (statsEl.classList.contains("visible")) statsEl.classList.remove("visible");
    const all = conversations.filter((c) =>
      (c._serverTurnCount || 0) > 0 || c._turnSnapshotRequired || Number.isInteger(c._serverRev)
      || (runtimeScope.ConversationTurnRead?.state?.(c)?.laneOrder?.main?.length || 0) > 0);

    const folders = typeof getFolders === 'function' ? getFolders() : [];
    const _activeFolderId = typeof getActiveFolderId === 'function' ? getActiveFolderId() : null;
    const foldersReady = typeof areFoldersLoaded === 'function' ? areFoldersLoaded() : true;

    const folderHash = folders.map(f => `${f.id}|${f.name}|${f.order}|${f.color||''}`).join(",");
    /* ── Render folder tabs (always, regardless of hash — tab visibility may change) ── */
    renderFolderTabs(folders, _activeFolderId, all);

    /* ── Filter by active folder tab (done BEFORE hashing so the hash and the
     *    in-place fast-path both operate on the actually-visible row set) ── */
    let filtered = all;
    if (_activeFolderId) {
      // Specific folder selected — show only its conversations
      const activeFolder = folders.find(f => f.id === _activeFolderId);
      if (!activeFolder) { // folder was deleted while viewing it
        if (typeof setActiveFolderId === 'function') setActiveFolderId(null);
        return;
      }
      filtered = all.filter(c => c.folderId === _activeFolderId);
    } else if (folders.length > 0) {
      // Default "未分类" view — show only conversations NOT in any folder
      const folderIds = new Set(folders.map(f => f.id));
      filtered = all.filter(c => !c.folderId || !folderIds.has(c.folderId));
    } else if (!foldersReady) {
      // Folders not yet loaded — FAIL OPEN: show every conversation. Hiding a
      // conv that carries a folderId behind a transient (or failed) folder load
      // makes real, server-present conversations invisible — the exact "I lose
      // conversations" symptom. A brief flash of a foldered conv in the
      // uncategorized view is strictly better than dropping it; once folders
      // load the normal branch re-partitions it correctly.
      filtered = all;
    }
    // else: folders loaded and empty — show everything (no folders exist)

    /* Coordinators and the conversations they started render in their groups:
     * the pinned entry, or a replaced Coordinator's row above the list. */
    const coordinatorId = document.querySelector('#projectCoordinatorEntry [data-coordinator-id]')?.dataset.coordinatorId;
    // Router chats open from the main coordinator's card, never as rows.
    const routerIds = new Set(runtimeScope.routerConversationIds?.() || []);
    if (routerIds.size) filtered = filtered.filter(c => !routerIds.has(c.id));
    const coordinatorGroups = runtimeScope.coordinatorConversationGroups;
    coordinatorGroups?.refresh(filtered);
    /* A view whose conversations all sit in Coordinator groups is not empty,
     * but its own pinned Coordinator alone does not fill it: that conversation
     * is never a row here. R12 gives every saved project its Router at
     * creation, so counting it hid each new project's empty state. */
    const viewHasConversations = filtered.some(c => c.id !== coordinatorId);
    filtered = filtered.filter(c => c.id !== coordinatorId && !c._coordinatorSource
      && !coordinatorGroups?.hasHistoryRow(c.id));

    /* ── Split hash: struct (row identity/order/title/date/folder) vs status
     *    (active / streaming / translating / memory-prefetch / awaiting-human).
     *    When only status changed we patch each row's .active class + dot +
     *    status tag IN PLACE — no innerHTML rebuild, no full reparse/relayout
     *    of the sidebar (the dominant long-task cost during a send's
     *    translate→stream→done lifecycle). Mirrors the folder-tab fast path. ── */
    /* DBG: per-row action buttons (copy-conv-ID) are baked into the row HTML
     * by _buildConvItemHTML under the debug flag — include it in the struct
     * hash or toggling debug mode in Settings early-returns here and the
     * buttons only appear on the next full page load. */
    const _structHash = `AF${_activeFolderId||''}|FL${foldersReady?1:0}|DBG${(typeof _featureFlags !== 'undefined' && _featureFlags.debug_mode)?1:0}|CG${[..._collapsedConvGroups].sort().join('.')}|VC${viewHasConversations?1:0}|F${folderHash}|` +
      filtered.map(c => `${c.id}|${c.title}|${c.updatedAt||""}|${c.folderId||""}|${(c.projectSummary && c.projectSummary.text) ? "S" : ""}`).join("\n");
    const _statusHash = filtered.map(c => {
      const f = _convStatusFlags(c);
      return `${c.id===activeConvId?1:0}${f.streaming?1:0}${f.translating?1:0}${f.memoryPrefetching?1:0}${f.awaitingHuman?1:0}${f.waiting?1:0}${f.errored?1:0}${f.incomplete?1:0}${f.unconfirmed?1:0}${f.rateLimited?1:0}${f.needsReview?1:0}|${f.background?.signature || ''}`;
    }).join(",");
    const _fullHash = `${_structHash}|||${_statusHash}`;
    if (_fullHash === _lastConvListHash) return;

    /* Coming out of search mode the DOM holds search-result rows (different
     * set/order/snippets) — force a full rebuild even if struct hash matches. */
    if (_wasSearching) _lastConvStructHash = "\u0000force-rebuild";
    const _structChanged = _structHash !== _lastConvStructHash;
    _lastConvListHash = _fullHash;
    _lastConvStructHash = _structHash;

    /* ── Fast path: only status changed → patch existing rows in place. ── */
    if (!_structChanged && filtered.length > 0 &&
        listEl.firstElementChild && !listEl.querySelector('.folder-view-empty')) {
      const rowsById = new Map();
      for (const item of listEl.querySelectorAll('.conv-item[data-conv-id]')) {
        const id = item.getAttribute('data-conv-id');
        if (id) rowsById.set(id, item);
      }
      for (const c of filtered) {
        const row = rowsById.get(c.id);
        /* Windowed rows not yet scrolled into view aren't in the DOM — skip
         * them (they pick up live status when appended) rather than bailing
         * to a full rebuild on every status tick. Struct-hash equality
         * guarantees the rendered rows are an exact prefix of `filtered`,
         * so a missing row always means "windowed out", never "desynced". */
        if (!row) continue;
        _applyConvItemStatus(row, c);
      }
      /* Keep _lastActiveConvId in sync so _swapActiveConvItem stays O(1). */
      _lastActiveConvId = activeConvId;
      return;
    }

    let listHtml = null;  // non-null only for the empty / special states below

    /* ── Empty state ── */
    if (filtered.length === 0 && !viewHasConversations && (_activeFolderId || folders.length > 0)) {
      const isUncategorized = !_activeFolderId;
      const emptyIcon = isUncategorized
        ? `<svg width="28" height="28" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" style="opacity:0.3;margin-bottom:8px"><polyline points="22 12 16 12 14 15 10 15 8 12 2 12"/><path d="M5.45 5.11L2 12v6a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2v-6l-3.45-6.89A2 2 0 0 0 16.76 4H7.24a2 2 0 0 0-1.79 1.11z"/></svg>`
        : `<svg width="28" height="28" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" style="opacity:0.3;margin-bottom:8px"><path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/></svg>`;
      const emptyText = isUncategorized ? t('sidebar.allCategorized') : t('sidebar.folderEmpty');
      const emptyHint = isUncategorized
        ? t('sidebar.newChatAppear')
        : t('sidebar.clickNewChat');
      listHtml = `<div class="folder-view-empty">${emptyIcon}` +
        `<div style="font-size:12px;color:var(--text-tertiary)">${emptyText}</div>` +
        `<div style="font-size:11px;color:var(--text-tertiary);opacity:0.6;margin-top:4px">${emptyHint}</div>` +
        `</div>`;
    }

    /* ── Render: the empty / special state goes through a plain innerHTML
     *    assignment; the normal (possibly large) list is windowed so the DOM
     *    node count and synchronous build cost stay bounded regardless of how
     *    many thousands of conversations exist. ── */
    if (listHtml !== null) {
      _teardownConvVirtual();
      listEl.innerHTML = listHtml;
    } else {
      _renderConvWindow(listEl, filtered);
      /* C3/C4: global list only — hang the keyset "load earlier" affordance
       * below the windowed rows (folder views filter a client-side subset,
       * so a global page count would mislead there). */
      if (!_activeFolderId) _appendLoadMoreAffordance(listEl);
    }
    /* Keep _lastActiveConvId in sync after a full rebuild so
     * _swapActiveConvItem can do O(1) swaps on subsequent switches. */
    _lastActiveConvId = activeConvId;
  } else {
    const query = sidebarSearchQuery;

    _lastRenderedSearchQuery = query;
    const local = searchByTitle(query).slice(0, 500).map(hit => ({
      ...hit, id: hit.conv.id, conversation: hit.conv,
    }));
    // Only settled catalog identity/title/revision changes invalidate search;
    // streaming presentation frames do not issue requests.
    const fingerprint = conversations.map(c => `${c.id}:${c.title}:${c._serverRev || 0}`).join('|');
    _sidebarSearchController.setQuery(query, local, fingerprint);
    refreshBackgroundConversationStatuses(
      _sidebarSearchController.snapshot().items.map(item => item.id),
    );
  }
}

function _renderSearchResults(results, query, listEl, statsEl, isPartial) {
  /* Search replaces the whole list DOM — stop any list-mode windowing
   * observer so it can't append conv rows into the search results. */
  _teardownConvVirtual();
  statsEl.classList.add("visible");
  const suffix = isPartial ? ` <span class="search-loading">${escapeHtml(t("sidebar.searching"))}</span>` : "";
  const countText = t(results.length !== 1 ? "sidebar.searchResults" : "sidebar.searchResult", { n: results.length });
  statsEl.innerHTML = `${escapeHtml(countText)}${suffix}`;
  if (results.length === 0 && isPartial) {
    listEl.innerHTML = `<div class="sidebar-search-empty"><div class="sidebar-search-empty-icon"></div>${escapeHtml(t("sidebar.searching"))}</div>`;
    _lastConvListHash = "";
    return;
  }
  if (results.length === 0) {
    /* split/join for literal {q} substitution — avoids $-pattern
     * interpretation in String.replace and keeps the query HTML-escaped. */
    const noMatch = escapeHtml(t("sidebar.searchNoMatches"))
      .split("{q}")
      .join(`<strong>${escapeHtml(query)}</strong>`);
    listEl.innerHTML = `<div class="sidebar-search-empty"><div class="sidebar-search-empty-icon"></div>${noMatch}</div>`;
    _lastConvListHash = "";
    return;
  }
  const items = results.map(
    ({ conv: c, matchField, matchSnippet, matchRole, matchTurnId, matchTurnOrdinal }) => {
      const tHtml =
        matchField === "title"
          ? highlightMatch(_conversationDisplayTitle(
            c.title, t('chat.newConversation')), query)
          : escapeHtml(_conversationDisplayTitle(
            c.title, t('chat.newConversation')));
      let snip = "";
      if (matchSnippet) {
        const ico = "";
        /* ID match: no role prefix ("You:"/"Claude:") — snippet is the ID itself. */
        if (matchField === "id") {
          snip = `<div class="conv-item-snippet">${highlightMatch(matchSnippet, query)}</div>`;
        } else {
          const rl = matchRole === "user" ? t("sidebar.searchRoleYou") : t("sidebar.searchRoleAssistant");
          snip = `<div class="conv-item-snippet">${ico} ${rl}: ${highlightMatch(matchSnippet, query)}</div>`;
        }
      }
      /* A body hit names its live Turn: activating the row opens it there. */
      const matchTurn = typeof matchTurnId === "string" && matchTurnId
        && Number.isSafeInteger(matchTurnOrdinal) && matchTurnOrdinal >= 0
        ? { turnId: matchTurnId, ordinal: matchTurnOrdinal } : null;
      return _buildConvItemHTML(c, tHtml, snip, matchTurn);
    },
  );
  const newHtml = items.join("");
  if (newHtml === _lastConvListHash) return;
  _lastConvListHash = newHtml;
  listEl.innerHTML = newHtml;
}

/* PERF: static action-button SVGs hoisted to module scope — these never
 * change per row, so building them once instead of per-conv shrinks the
 * per-item string work on every full rebuild. */
const _CONV_DEL_SVG = `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 6h18"/><path d="M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2"/><path d="M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6"/><line x1="10" y1="11" x2="10" y2="17"/><line x1="14" y1="11" x2="14" y2="17"/></svg>`;
const _CONV_CP_SVG = `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="9" y="9" width="13" height="13" rx="2" ry="2"/><path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1"/></svg>`;
const _CONV_DUP_SVG = `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="8" y="8" width="14" height="14" rx="2" ry="2"/><path d="M4 16c-1.1 0-2-.9-2-2V4c0-1.1.9-2 2-2h10c1.1 0 2 .9 2 2"/></svg>`;
const _CONV_EXPORT_SVG = `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><polyline points="7 10 12 15 17 10"/><line x1="12" y1="15" x2="12" y2="3"/></svg>`;
const _CONV_FOLDER_SVG = `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/></svg>`;
const _CONV_RENAME_SVG = `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M17 3a2.828 2.828 0 1 1 4 4L7.5 20.5 2 22l1.5-5.5L17 3z"/></svg>`;

/**
 * Compute the four mutually-relevant status flags for a conversation row.
 * Shared by the status-hash, full-rebuild HTML, and in-place patch paths so
 * all three agree on exactly when a dot / tag should show.
 *
 * @param {Object} c — conversation object
 * @returns {{streaming:boolean, translating:boolean, memoryPrefetching:boolean, awaitingHuman:boolean, waiting:boolean, errored:boolean, incomplete:boolean}}
 */
/**
 * Single busy predicate shared by the sidebar and composer. The answer is
 * derived exclusively from pending/running Turns in the normalized store.
 *
 * NOTE: this answers "is conv X busy", not "should the composer show Stop" — the
 * composer is always about ``activeConvId`` while the sidebar shows every conv,
 * so a lit background dot with an idle composer is correct when they refer to
 * different conversations.
 *
 * @param {Object} conv — conversation object
 * @returns {boolean}
 */
/* Every store transition publishes a new immutable Turn index, so the answer
 * is cached per index: the composer and each sidebar row share one scan of a
 * long transcript instead of reflecting over the Proxy for every call. */
const _busyByTurnIndex = new WeakMap();
function convIsBusy(conv) {
  if (!conv) return false;
  const turnsById = runtimeScope.ConversationTurnRead?.state?.(conv)?.turnsById;
  if (!turnsById) return false;
  let busy = _busyByTurnIndex.get(turnsById);
  if (busy === undefined) {
    busy = entityRecordValues(turnsById).some((turn) =>
      turn && (turn.status === 'pending' || turn.status === 'running'));
    if (isPublishedEntityRecord(turnsById)) _busyByTurnIndex.set(turnsById, busy);
  }
  return busy;
}

function _convStatusFlags(c) {
  const background = runtimeScope.sidebarBackgroundActivityFor?.(c.id) || null;
  const state = runtimeScope.ConversationTurnRead?.state?.(c);
  const turns = state ? (runtimeScope.ConversationTurnRead?.ordered?.(c) || []) : [];
  return {
    ...presentConversationActivity({
      turns,
      streaming: convIsBusy(c),
      livePhase: state?.livePhase,
      syncHealth: c._conversationSyncHealth?.state,
      autopilotSummaries: c.autopilotSummaries,
      catalog: c,
    }),
    background, translating: !!c._translating, memoryPrefetching: !!c._memoryPrefetching,
    needsReview: typeof conversationReview !== 'undefined' && conversationReview.observe(
      c.id, turns,
    ),
  };
}

runtimeScope.conversationLiveActivity = function (convId) {
  if (!convId || !Array.isArray(conversations)) return null;
  const conv = conversations.find((item) => item && item.id === convId);
  if (!conv) return null;
  const flags = _convStatusFlags(conv);
  if (flags.streaming) {
    return {
      label: flags.liveActivity?.label || t('sidebar.answering'),
      title: flags.liveActivity?.title || flags.liveActivity?.label || t('sidebar.answering'),
      streaming: true,
    };
  }
  if (flags.background?.label) {
    return {
      label: flags.background.label,
      title: flags.background.title || flags.background.label,
      streaming: !flags.background.queuedOnly,
    };
  }
  return null;
};

/**
 * Build the dot + status-tag HTML for a row given its status flags.
 * Priority: awaiting-human > translating > memory-prefetch > streaming.
 * @returns {{dotHtml:string, statusTag:string}}
 */
function _convStatusHtml(f) {
  let dotHtml = '';
  if (f.awaitingHuman) {
    dotHtml = `<div class="conv-awaiting-human-dot" title="${t('sidebar.awaitingInput')}"></div>`;
  } else if (f.translating) {
    dotHtml = `<div class="conv-translating-dot" title="${t('sidebar.translating')}"></div>`;
  } else if (f.memoryPrefetching) {
    dotHtml = `<div class="conv-memprefetch-dot" title="${t('sidebar.memoryPrefetch')}"></div>`;
  } else if (f.streaming) {
    dotHtml = f.unconfirmed
      ? `<div class="conv-streaming-dot conv-state-unconfirmed" title="${t('sidebar.stateUnconfirmed')}"></div>`
      : f.rateLimited
        ? `<div class="conv-streaming-dot conv-ratelimit-dot" title="${t('sidebar.rateLimited')}"></div>`
        : '<div class="conv-streaming-dot"></div>';
  } else if (f.errored) {
    dotHtml = `<div class="conv-error-dot" title="${t('sidebar.errorState')}"></div>`;
  } else if (f.background) {
    dotHtml = `<div class="${f.background.queuedOnly ? 'conv-waiting-dot' : 'conv-streaming-dot'} conv-background-dot" title="${escapeHtml(f.background.title)}"></div>`;
  } else if (f.waiting) {
    dotHtml = `<div class="conv-waiting-dot" title="${t('sidebar.waitingState')}"></div>`;
  } else if (f.incomplete) {
    dotHtml = `<div class="conv-incomplete-dot" title="${t('sidebar.incompleteState')}"></div>`;
  } else if (f.needsReview) {
    dotHtml = `<div class="conv-review-dot" title="${t('sidebar.reviewState')}"></div>`;
  }
  let statusTag = '';
  if (f.translating) {
    statusTag = `<span class="conv-status-tag conv-status-translating">${t('sidebar.translatingTag')}</span>`;
  } else if (f.memoryPrefetching) {
    statusTag = `<span class="conv-status-tag conv-status-memprefetch">${t('sidebar.memoryPrefetchTag')}</span>`;
  } else if (f.streaming) {
    const liveLabel = f.liveActivity?.label;
    const liveTitle = f.liveActivity?.title || liveLabel || t('sidebar.answering');
    statusTag = f.unconfirmed
      ? `<span class="conv-status-tag conv-state-unconfirmed" title="${escapeHtml(liveTitle || t('sidebar.stateUnconfirmed'))}">${t('sidebar.syncingTag')}</span>`
      : f.rateLimited
        ? `<span class="conv-status-tag conv-status-ratelimit" title="${escapeHtml(liveTitle || t('sidebar.rateLimited'))}">${t('sidebar.rateLimitedTag')}</span>`
        : `<span class="conv-status-tag conv-status-streaming" title="${escapeHtml(liveTitle)}">${escapeHtml(liveLabel || t('sidebar.answering'))}</span>`;
  } else if (f.errored) {
    statusTag = `<span class="conv-status-tag conv-status-error" title="${t('sidebar.errorState')}">${t('sidebar.errorTag')}</span>`;
  } else if (f.waiting && !f.background) {
    statusTag = `<span class="conv-status-tag conv-status-waiting" title="${t('sidebar.waitingState')}">${t('sidebar.waitingTag')}</span>`;
  } else if (f.incomplete && !f.background) {
    statusTag = `<span class="conv-status-tag conv-status-incomplete" title="${t('sidebar.incompleteState')}">${t('sidebar.incompleteTag')}</span>`;
  } else if (f.needsReview && !f.background && !f.awaitingHuman) {
    statusTag = `<span class="conv-status-tag conv-status-review" title="${t('sidebar.reviewState')}">${t('sidebar.reviewTag')}</span>`;
  }
  /* Background work is reported beside every other state (API_CONTRACT §2.19:
     independently of foreground Turn status); the foreground keeps the dot. */
  if (f.background) {
    statusTag += `<span class="conv-status-tag conv-status-background ${f.background.queuedOnly ? 'conv-status-waiting' : 'conv-status-streaming'}" title="${escapeHtml(f.background.title)}">${escapeHtml(f.background.label)}</span>`;
  }
  return { dotHtml, statusTag };
}

/**
 * PERF: patch a row's status (active class, leading dot, trailing status
 * tag) IN PLACE — no innerHTML rebuild of the whole list. Called by the
 * status-only fast path in renderConversationList(). Only mutates the dot
 * and status-tag nodes; the title / date / action buttons are untouched.
 */
function _applyConvItemStatus(row, c) {
  row.classList.toggle('active', c.id === activeConvId);
  const f = _convStatusFlags(c);
  const { dotHtml, statusTag } = _convStatusHtml(f);

  /* Leading dot: it's the first child of .conv-item when present (before
   * .conv-text). Reconcile by comparing the current dot markup. */
  const curDot = row.querySelector(':scope > .conv-translating-dot, :scope > .conv-memprefetch-dot, :scope > .conv-streaming-dot, :scope > .conv-awaiting-human-dot, :scope > .conv-error-dot, :scope > .conv-waiting-dot, :scope > .conv-incomplete-dot, :scope > .conv-review-dot');
  const curDotHtml = curDot ? curDot.outerHTML : '';
  if (curDotHtml !== dotHtml) {
    if (curDot) curDot.remove();
    if (dotHtml) row.insertAdjacentHTML('afterbegin', dotHtml);
  }

  /* Trailing status tag: lives inside .conv-date. */
  const dateEl = row.querySelector('.conv-date');
  if (dateEl) {
    const curTags = [...dateEl.querySelectorAll('.conv-status-tag')];
    const curTagHtml = curTags.map(tag => tag.outerHTML).join('');
    if (curTagHtml !== statusTag) {
      curTags.forEach(tag => tag.remove());
      if (statusTag) dateEl.insertAdjacentHTML('beforeend', statusTag);
    }
  }
}

/** Thin activity adapter: status-only paint, including server-only search hits.
 * No catalog invalidation, Turn hydration, search request, or list rebuild. */
function refreshBackgroundConversationStatuses(conversationIds) {
  const list = document.getElementById('convList');
  if (!list) return;
  const changed = new Set(conversationIds);
  const catalog = new Map(conversations.map(c => [c.id, c]));
  /* Coordinator-started rows are painted by their group, outside this list. */
  if (conversationIds.some(id => catalog.get(id)?._coordinatorSource)) {
    runtimeScope.coordinatorConversationGroups?.refresh();
  }
  const search = new Map(_sidebarSearchController.snapshot().items.map(hit => [hit.id, hit.conversation]));
  for (const row of list.querySelectorAll('.conv-item[data-conv-id]')) {
    const id = row.dataset.convId;
    if (!changed.has(id)) continue;
    const local = catalog.get(id), server = search.get(id);
    const conv = server && (!local || Number(local._serverRev || 0) < Number(server.rev || 0))
      ? { ...local, ...server } : local || server;
    if (conv) _applyConvItemStatus(row, conv);
  }
}

function _buildConvItemHTML(c, titleHtml, snippetHtml, matchTurn = null) {
  const f = _convStatusFlags(c);
  const { dotHtml, statusTag } = _convStatusHtml(f);
  const eid = escapeHtml(c.id);
  const turnAttrs = matchTurn
    ? ` data-match-turn-id="${escapeHtml(matchTurn.turnId)}" data-match-turn-ordinal="${matchTurn.ordinal}"`
    : '';
  const isActive = c.id === activeConvId ? " active" : "";
  const feishuBadge = c.source === 'feishu' ? `<span class="conv-feishu-badge" title="${t('sidebar.feishuConv')}">Feishu</span>` : '';
  const copyBadge = c.clonedFrom ? `<span class="conv-copy-badge" title="${t('sidebar.copyBadgeTip')}">${t('sidebar.copyBadge')}</span>` : '';
  const coordinatorBadge = c._coordinatorSource ? `<span class="conv-coordinator-badge">${t('projectCoordination.coordinator')}</span>` : '';
  // Sidebar conversation summaries are paused: backend generation is disabled,
  // so the row intentionally has no dormant presentation/action surface.
  const summaryBadge = '';
  const _isDebug = typeof _featureFlags !== 'undefined' && _featureFlags.debug_mode;
  const copyIdBtn = _isDebug ? `<button class="conv-action-btn conv-copy-id" data-conv-id="${eid}" title="${t('sidebar.copyConvId')}">${_CONV_CP_SVG}</button>` : '';
  const folderClass = c.folderId ? ' in-folder' : '';
  return `<div class="conv-item${isActive}${folderClass}" data-conv-id="${eid}"${turnAttrs} draggable="true" title="ID: ${eid}">${dotHtml}<div class="conv-text"><div class="conv-title">${feishuBadge}${summaryBadge}${titleHtml}</div>${snippetHtml || ""}<div class="conv-date">${formatConvTime(c.updatedAt || c.createdAt)}${copyBadge}${coordinatorBadge}${statusTag}</div></div><div class="conv-actions">${copyIdBtn}<button class="conv-action-btn conv-rename" data-conv-id="${eid}" title="${t('sidebar.renameConv')}">${_CONV_RENAME_SVG}</button><button class="conv-action-btn conv-ref" data-conv-id="${eid}" data-conv-title="${escapeHtml(c.title || 'Untitled')}" title="${t('sidebar.refConv')}">@</button><button class="conv-action-btn conv-folder-assign" data-conv-id="${eid}" title="${t('sidebar.moveToFolder')}">${_CONV_FOLDER_SVG}</button><button class="conv-action-btn conv-export" data-conv-id="${eid}" title="${t('sidebar.exportTranscript')}">${_CONV_EXPORT_SVG}</button><button class="conv-action-btn conv-dup" data-conv-id="${eid}" title="${t('sidebar.duplicate')}">${_CONV_DUP_SVG}</button><button class="conv-action-btn conv-delete" data-conv-id="${eid}" title="${t('sidebar.deleteConv')}">${_CONV_DEL_SVG}</button></div></div>`;
}

function highlightMatch(text, query) {
  if (!query) return escapeHtml(text);
  // Match the raw text, then escape each piece: matching escaped text would
  // split entities ("amp" inside &amp;) and never find "<" or "&".
  const raw = text ? String(text) : "";
  const pattern = new RegExp(query.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"), "gi");
  let html = "";
  let last = 0;
  for (const match of raw.matchAll(pattern)) {
    html += escapeHtml(raw.slice(last, match.index));
    html += `<span class="sidebar-search-highlight">${escapeHtml(match[0])}</span>`;
    last = match.index + match[0].length;
  }
  return html + escapeHtml(raw.slice(last));
}

/* ── Two-tier search: instant title match (local) + async content search (server) ── */
const _sidebarSearchController = createSidebarSearchController({
  fetchPage: (query, cursor, signal) => Api.conversations.searchPage(query, cursor, { signal }),
  render: state => {
    const listEl = document.getElementById('convList');
    const statsEl = document.getElementById('sidebarSearchStats');
    if (!listEl || !statsEl || sidebarSearchQuery.trim().toLowerCase() !== state.query) return;
    const byId = new Map(conversations.map(c => [c.id, c]));
    const results = state.items.map(hit => {
      const local = byId.get(hit.id);
      const server = hit.conversation;
      const localCurrent = local && (Number(local._serverRev || 0) >= Number(server.rev || 0));
      return { ...hit, conv: localCurrent ? local : { ...local, ...server } };
    });
    _renderSearchResults(results, state.query, listEl, statsEl,
      state.loading || state.error || state.truncated || state.coverage !== 'ready');
    statsEl.setAttribute('role', 'status');
    statsEl.setAttribute('aria-live', 'polite');
    const status = state.error ? 'sidebar.searchError' : state.loading ? 'sidebar.searching'
      : state.coverage === 'indexing' ? 'sidebar.searchIndexing'
      : state.truncated ? 'sidebar.searchTruncated'
      : state.coverage === 'partial' ? 'sidebar.searchPartial' : '';
    statsEl.textContent = t(results.length === 1 ? 'sidebar.searchResult' : 'sidebar.searchResults', { n: results.length })
      + (status ? ' — ' + t(status) : '');

    const emptyState = listEl.querySelector('.sidebar-search-empty');
    if (emptyState && status) emptyState.textContent = t(status);
    // Status/actions live outside row hashing, preserving focus across local rerenders.
    let controls = listEl.querySelector('.sidebar-search-controls');
    if (!controls) {
      controls = document.createElement('div');
      controls.className = 'sidebar-search-controls';
      listEl.appendChild(controls);
    }
    const addButton = (key, action) => {
      let button = controls.querySelector(`[data-search-control="${key}"]`);
      if (!button) {
        button = document.createElement('button');
        button.type = 'button';
        button.dataset.searchControl = key;
        button.addEventListener('click', action);
        controls.appendChild(button);
      }
      button.textContent = t(key);
      button.disabled = state.loading;
    };
    const retry = state.error || state.coverage !== 'ready';
    const more = !!state.nextCursor;
    for (const button of controls.querySelectorAll('button')) {
      if ((button.dataset.searchControl === 'sidebar.searchRetry' && !retry)
          || (button.dataset.searchControl === 'sidebar.searchLoadMore' && !more)) button.remove();
    }
    if (retry) addButton('sidebar.searchRetry', () => _sidebarSearchController.retry());
    if (more) addButton('sidebar.searchLoadMore', () => _sidebarSearchController.loadMore());
  },
});
retainedCompositionLifecycle.add(() => _sidebarSearchController.destroy());
// Search hits intentionally omit settings. Do not merge them into the catalog:
// loadConversation's shared resolveMissing owner fetches exact owned metadata
// on selection, before navigation. Otherwise an empty worker loses its project
// and may be purged before the selected conversation can open.

function searchByTitle(query) {
  if (!query) return [];
  const results = [];
  const seen = new Set();
  /* ── Conv ID match (exact or prefix) ──
   * IDs include ordinary chat IDs and prefixed coordinator-/worker- IDs.
   * If the user pastes an ID (full or partial ≥4 chars, no spaces), surface
   * that conversation first — lets you jump to a known ID without scrolling.
   * Gate by lowercase identifier characters + length ≥ 4 so prose doesn't
   * accidentally trigger an ID scan that overlaps with title text. */
  if (/^[a-z0-9_-]{4,}$/.test(query)) {
    for (const c of conversations) {
      if (c.id && c.id.toLowerCase().includes(query)) {
        results.push({
          conv: c,
          matchField: "id",
          matchSnippet: `ID: ${c.id}`,
          matchRole: null,
        });
        seen.add(c.id);
      }
    }
  }
  for (const c of conversations) {
    if (seen.has(c.id)) continue;
    if ((c.title || "").toLowerCase().includes(query)) {
      results.push({ conv: c, matchField: "title", matchSnippet: null });
      seen.add(c.id);
    }
  }
  return results;
}
/* ===== migrated source: ui/streaming_render.js ===== */
/* ═══════════════════════════════════════════════════════════════════
   streaming render — extracted from ui.js (split 2026-05-28)

   Autopilot disarm responses reconciled into backend-authored run metadata.
   Live transcript projection belongs exclusively to the typed Turn store.

   This file is concatenated by Vite's module graph — symbols share
   the same window scope as every other frontend/src/runtime/*.js file. No
   exports / imports needed.
   ═══════════════════════════════════════════════════════════════════ */

/**
 * Apply a BACKEND-AUTHORITATIVE autopilot run-concluded record onto a conv.
 *
 * ONE record per run (`{runId, status:'concluded', reason:'task_done'|
 * 'stopped', content?, translatedContent?, ts, _summaryId}`) carries BOTH the
 * terminal fold-fact AND the optional close-out report (a manual stop has no
 * `content`). It is human-only: stored backend-side under
 * `settings.autopilotSummaries[runId]`, mirrored here onto
 * `conv.autopilotSummaries[runId]`, never into the catalog shell.
 * (transcript) nor the LLM context. Idempotent + monotonic: a re-delivery
 * (reconnect / cold-replay / settings round-trip) overwrites the same runId
 * entry, but a bare `stopped` record NEVER clobbers an existing `task_done`
 * record that already carries a report.
 *
 * The disarm response returns this record so an idle disarm — no live stream
 * — folds instantly without a reload. Returns true iff a record was applied.
 */
function _applyAutopilotRunConcluded(conv, rec, runId) {
  if (!conv || !rec || typeof rec !== 'object') return false;
  runId = runId || rec.runId;
  if (!runId) return false;
  if (!conv.autopilotSummaries || typeof conv.autopilotSummaries !== 'object') {
    conv.autopilotSummaries = {};
  }
  const prior = conv.autopilotSummaries[runId];
  /* Monotonic merge: a manual `stopped` record must not erase an earlier
   * clean `task_done` record's report/verdict (they can race on close-out). */
  const priorIsCleanReport = !!(prior && prior.reason === 'task_done' && prior.content);
  const incomingIsBareStop = (rec.reason === 'stopped') && !rec.content;
  if (priorIsCleanReport && incomingIsBareStop) return false;
  const _reason = rec.reason || (prior && prior.reason) || 'task_done';
  const conclusion = {
    runId,
    status: rec.status || 'concluded',
    reason: _reason,
    content: rec.content || (prior && prior.content) || '',
    translatedContent: rec.translatedContent || (prior && prior.translatedContent) || '',
    /* The full stop report lives on the durable GoalRun transition; content
     * here is the bounded excerpt. Sticky like the report itself. */
    hasFullReport: !!(rec.hasFullReport || (prior && prior.hasFullReport)),
    ts: rec.ts || Date.now(),
    _summaryId: rec._summaryId || (prior && prior._summaryId) || '',
    /* Preserve the "stopped early — needs review" flag. A clean task_done
     * supersedes an incomplete stop (reason no-downgrade), so drop the flag
     * when the merged reason is task_done. */
    incomplete: (_reason !== 'task_done')
      && !!(rec.incomplete || (prior && prior.incomplete)),
    /* UNSENT — the `content` is a VU reply that was PRODUCED but never
     * delivered into the conversation (the run yielded to a human / was
     * superseded mid-flight). MUST survive this merge: it is the only thing
     * that lets the UI say "this was written but never sent" instead of
     * presenting it as a turn that happened. Dropping it here would make the
     * backend field dead on arrival — the "declared but never rendered"
     * failure this fix exists to end. Cleared by a clean task_done, same as
     * `incomplete`. */
    unsent: (_reason !== 'task_done')
      && !!(rec.unsent || (prior && prior.unsent)),
  };
  // Publish one immutable snapshot per receipt. The Surface selector compares
  // this map by identity; mutating an entry leaves an idle concluded run stale.
  conv.autopilotSummaries = { ...conv.autopilotSummaries, [runId]: conclusion };
  return true;
}

/**
 * Apply a disarm response's ``runConcluded`` record to the conv and re-render.
 *
 * The disarm endpoint (toggle-OFF / queue-cancel) is the manual-stop arm of
 * the conclude contract: it returns the SAME backend-authoritative record the
 * SSE ``autopilot_run_concluded`` event carries. Because a disarm can happen
 * when there is NO live SSE stream (the reply already finished — the idle case)
 * the client would otherwise never receive the concluded fact until a reload;
 * applying the response body here makes the run fold instantly. No-op when the
 * response carried no record (nothing was an autopilot run to conclude).
 */
function _applyDisarmResponse(convId, resp) {
  try {
    const rec = resp && resp.runConcluded;
    if (!rec) return;
    const conv = conversations.find(c => c.id === convId);
    if (!conv) return;
    if (!_applyAutopilotRunConcluded(conv, rec, rec.runId)) return;
    reconcileConversationCatalogMetadata(convId);
    try { if (typeof ConvCache !== 'undefined') ConvCache.put(conv); }
    catch (e) { /* non-fatal */ }
    if (activeConvId === convId) {
      runtimeScope.requestAuthoritativeConversationRender(
        convId, { forceScroll: true },
      );
    }
  } catch (e) {
    console.warn('[Autopilot] apply disarm response failed:', e && e.message);
  }
}
/* ===== migrated source: ui/popups.js ===== */
/* ═══════════════════════════════════════════════════════════════════
   popups — extracted from ui.js (split 2026-05-28)

   Selection popup, reply quotes, conversation references.

   This file is concatenated by Vite's module graph — symbols share
   the same window scope as every other frontend/src/runtime/*.js file. No
   exports / imports needed.
   ═══════════════════════════════════════════════════════════════════ */

// Temporary composition bridge; delete when composer orchestration migrates.
let _selectionPopup = null;
let _selectionPopupModule = null;
let _selectionPopupLoading = null;
let _selectionPopupTriggerAttached = false;
let _pendingReplyQuotes = [];

function _loadSelectionPopupModule() {
  if (_selectionPopupModule) return Promise.resolve(_selectionPopupModule);
  if (!_selectionPopupLoading) {
    _selectionPopupLoading = loadLazyFeature(
      'selectionPopup', () => import('../selection-popup'),
    ).then((mod) => {
      _selectionPopupModule = mod;
      return mod;
    }).catch((error) => {
      _selectionPopupLoading = null;
      throw error;
    });
  }
  return _selectionPopupLoading;
}

function _mountSelectionPopupNow() {
  if (_selectionPopup) return Promise.resolve(_selectionPopup);
  return _loadSelectionPopupModule().then((mod) => {
    if (_selectionPopup) return _selectionPopup;
    _selectionPopup = mod.createSelectionPopup({
      t,
      conversationId: () => getActiveConv()?.id || null,
      quote: ({ text }) => {
        _addReplyQuote(text);
        document.getElementById('userInput')?.focus();
      },
      branch: ({ conversationId, turnId, text }) => {
        if (getActiveConv()?.id !== conversationId) return Promise.resolve(false);
        const title = Array.from(text.replace(/\s+/g, ' ')).slice(0, 40).join('');
        return promptNewBranch(turnId, title, text);
      },
    });
    if (typeof retainedCompositionLifecycle !== 'undefined') {
      retainedCompositionLifecycle.add(_selectionPopup.destroy);
    }
    return _selectionPopup;
  }).catch(() => null);
}

function _initSelectionPopup() {
  if (_selectionPopupTriggerAttached || typeof document === 'undefined') return;
  _selectionPopupTriggerAttached = true;
  const onSelectCandidate = () => {
    if (_selectionPopup) return;
    const sel = window.getSelection?.();
    if (!sel || sel.isCollapsed || !sel.toString().trim()) return;
    const anchor = sel.anchorNode;
    const host = anchor?.nodeType === 1 ? anchor : anchor?.parentElement;
    if (!host?.closest?.('.chat-container')) return;
    void _mountSelectionPopupNow().then(() => {
      // Re-dispatch mouseup so the freshly mounted popup immediately shows for this selection.
      document.dispatchEvent(new Event('selectionchange'));
    });
  };
  document.addEventListener('mouseup', onSelectCandidate, { passive: true });
  document.addEventListener('touchend', onSelectCandidate, { passive: true });
  document.addEventListener('keyup', onSelectCandidate, { passive: true });
  if (typeof retainedCompositionLifecycle !== 'undefined') {
    retainedCompositionLifecycle.add(() => {
      document.removeEventListener('mouseup', onSelectCandidate);
      document.removeEventListener('touchend', onSelectCandidate);
      document.removeEventListener('keyup', onSelectCandidate);
      _selectionPopupTriggerAttached = false;
    });
  }
}

// ── Reply quotes: existing send/ACK/rollback owner retains the state. ──
function _addReplyQuote(text) {
  if (!text?.trim() || _pendingReplyQuotes.includes(text)) return;
  _pendingReplyQuotes.push(text);
  _renderReplyQuoteChips();
}

function _renderReplyQuoteChips() {
  let container = document.getElementById('reply-quote-container');
  if (!container) {
    if (!_pendingReplyQuotes.length) return;
    const inputActions = document.querySelector('.input-box .input-actions');
    if (!inputActions) return;
    container = document.createElement('div');
    container.id = 'reply-quote-container';
    container.className = 'reply-quote-container';
    inputActions.parentElement.insertBefore(container, inputActions);
  }
  if (!_pendingReplyQuotes.length && !_selectionPopupModule) {
    container.textContent = '';
    return;
  }
  if (_selectionPopupModule) {
    _selectionPopupModule.renderReplyQuotePreviews(container, _pendingReplyQuotes, t, _removeReplyQuote);
    return;
  }
  void _loadSelectionPopupModule().then((mod) => {
    if (container.isConnected) {
      mod.renderReplyQuotePreviews(container, _pendingReplyQuotes, t, _removeReplyQuote);
    }
  }).catch(() => {});
}

window.addEventListener('tofu:language-change', _renderReplyQuoteChips);

function _removeReplyQuote(idx) {
  _pendingReplyQuotes.splice(idx, 1);
  _renderReplyQuoteChips();
}

function clearReplyQuote() {
  _pendingReplyQuotes = [];
  _renderReplyQuoteChips();
}

/** Remove only quotes carried by an acknowledged composer submission. */
function consumePendingReplyQuotes(consumedQuotes) {
  for (const quote of consumedQuotes || []) {
    const index = _pendingReplyQuotes.indexOf(quote);
    if (index >= 0) _pendingReplyQuotes.splice(index, 1);
  }
  _renderReplyQuoteChips();
}

function getPendingReplyQuotes() {
  return _pendingReplyQuotes.length > 0 ? [..._pendingReplyQuotes] : null;
}
/** Re-queue quotes from an uncommitted composer submission (send rollback). */
function restorePendingReplyQuotes(quotes) {
  const missing = (quotes || []).filter(
    (quote) => !_pendingReplyQuotes.includes(quote),
  );
  if (missing.length > 0) _pendingReplyQuotes.unshift(...missing);
  _renderReplyQuoteChips();
}

// ══════════════════════════════════════════════════════
// Conversation Reference Chips (@-mention)
// ══════════════════════════════════════════════════════
const _pendingConvRefs = [];  // [{id, title}]

function addConvRef(convId, convTitle) {
  // Don't add duplicates or self-references
  const activeConv = getActiveConv();
  if (activeConv && activeConv.id === convId) {
    showToast?.(t('convRef.cannotRef'), "warning");
    return;
  }
  if (_pendingConvRefs.some(r => r.id === convId)) {
    showToast?.(t('convRef.alreadyRef'), "info");
    return;
  }
  _pendingConvRefs.push({ id: convId, title: convTitle || "Untitled" });
  _renderConvRefChips();
  // Focus the input and show confirmation
  document.getElementById("userInput")?.focus();
  const shortTitle = (convTitle || "Untitled").slice(0, 30) + (convTitle && convTitle.length > 30 ? "…" : "");
  showToast?.(t('convRef.referencedToast', { title: shortTitle }), "success");
}

function removeConvRef(index) {
  _pendingConvRefs.splice(index, 1);
  _renderConvRefChips();
}

/** Remove only references carried by an acknowledged composer submission. */
function consumePendingConvRefs(consumedRefs) {
  for (const consumed of consumedRefs || []) {
    const index = _pendingConvRefs.findIndex((candidate) =>
      candidate.id === consumed.id && candidate.title === consumed.title);
    if (index >= 0) _pendingConvRefs.splice(index, 1);
  }
  _renderConvRefChips();
}

function getPendingConvRefs() {
  return _pendingConvRefs.length > 0 ? _pendingConvRefs.map(r => ({...r})) : null;
}
/** Re-queue references from an uncommitted composer submission (rollback). */
function restorePendingConvRefs(refs) {
  const missing = (refs || []).filter((ref) => ref
    && !_pendingConvRefs.some((candidate) =>
      candidate.id === ref.id && candidate.title === ref.title));
  if (missing.length > 0) _pendingConvRefs.unshift(...missing);
  _renderConvRefChips();
}

function _renderConvRefChips() {
  let container = document.getElementById("conv-ref-container");
  if (!container) {
    if (!_pendingConvRefs.length) {
      const refBtn = document.getElementById("convRefBtn");
      if (refBtn) refBtn.classList.remove("has-refs");
      return;
    }
    container = document.createElement("div");
    container.id = "conv-ref-container";
    container.className = "conv-ref-container";
    // Place inside .input-box, just above .input-actions toolbar
    const inputActions = document.querySelector(".input-box .input-actions");
    if (inputActions) inputActions.parentElement.insertBefore(container, inputActions);
  }
  const items = _pendingConvRefs.map((ref) => {
    const localConv = (typeof conversations !== "undefined" ? conversations : []).find(c => c.id === ref.id);
    const msgCount = localConv
      ? (runtimeScope.ConversationTurnRead?.ordered?.(localConv)?.length
        || localConv._serverTurnCount || 0)
      : 0;
    return {
      id: ref.id,
      title: ref.title || "Untitled",
      subtitle: msgCount > 0 ? t('convRef.messagesCount', { n: msgCount }) : t('convRef.convRef'),
    };
  });
  if (typeof runtimeScope.renderConvRefChipsSurface === "function") {
    runtimeScope.renderConvRefChipsSurface(container, items, t('convRef.removeRef'), removeConvRef);
  } else {
    container.textContent = "";
    items.forEach((item, i) => {
      const chip = document.createElement("div");
      chip.className = "conv-ref-chip";
      chip.dataset.index = String(i);
      const icon = document.createElement("span");
      icon.className = "conv-ref-chip-icon";
      icon.textContent = "@";
      const info = document.createElement("span");
      info.className = "conv-ref-chip-info";
      const titleEl = document.createElement("span");
      titleEl.className = "conv-ref-chip-title";
      titleEl.textContent = item.title.length > 45 ? item.title.slice(0, 42) + "…" : item.title;
      const subEl = document.createElement("span");
      subEl.className = "conv-ref-chip-id";
      subEl.textContent = item.subtitle;
      info.append(titleEl, subEl);
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "conv-ref-chip-remove";
      btn.dataset.index = String(i);
      btn.title = t('convRef.removeRef');
      btn.textContent = "×";
      btn.addEventListener("click", (e) => {
        e.stopPropagation();
        removeConvRef(i);
      });
      chip.append(icon, info, btn);
      container.append(chip);
    });
  }
  // Update toolbar @ button active state
  const refBtn = document.getElementById("convRefBtn");
  if (refBtn) refBtn.classList.toggle("has-refs", _pendingConvRefs.length > 0);
}
/* ===== migrated source: ui/finish_info.js ===== */
/* ═══════════════════════════════════════════════════════════════════
   finish info — extracted from ui.js (split 2026-05-28)

   renderFinishInfo (usage/cost) + file-changes bar.

   This file is concatenated by Vite's module graph — symbols share
   the same window scope as every other frontend/src/runtime/*.js file. No
   exports / imports needed.
   ═══════════════════════════════════════════════════════════════════ */

// ═══════════════════════════════════════════════════════════════════
// Cost popover — a styled, click-to-open breakdown panel that replaces
//   the old raw `title=""` browser tooltip. Shows per-round token/cost,
//   the API key that served each round, and the cache-invalidation reason.
// ═══════════════════════════════════════════════════════════════════

// Warning triangle glyph for the collapsed cache-invalidation badge.
// The full cache-break translation table and popover breakdown live in the
// lazy `cost-popover` bundle (ui/finish_info_rich.js).
const _CP_WARN_SVG = '<svg class="cp-ico" width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M10.29 3.86 1.82 18a2 2 0 0 0 1.71 3h16.94a2 2 0 0 0 1.71-3L13.71 3.86a2 2 0 0 0-3.42 0z"/><line x1="12" y1="9" x2="12" y2="13"/><line x1="12" y1="17" x2="12.01" y2="17"/></svg>';

/**
 * Build the inner HTML of the cost popover for one assistant message.
 * Returns an HTML string (already escaped where needed).
 */

/* ── cost-popover family MOVED to ui/finish_info_rich.js (the migrated lazy-module graph, Epic-E  sub-8, 2026-08-01) — the popover builds lazily on first open from the _costCtxByMsg stash; _toggleCostPopover is a feature-bridge entry point. ── */


// ── Scroll branch panel to bottom ──
/* Lazily built cost-popover input keyed by stable Turn identity. The renderer
 * receives this id explicitly; it never re-resolves a positional message. */
var _costCtxByTurnId = new Map();
const _COST_CONTEXT_LIMIT = 500;

function _rememberCostContext(turnId, context) {
  if (!turnId) return;
  // Refresh insertion order for active Turns and keep this presentation cache
  // bounded even when the tab visits thousands of historical conversations.
  _costCtxByTurnId.delete(turnId);
  _costCtxByTurnId.set(turnId, context);
  while (_costCtxByTurnId.size > _COST_CONTEXT_LIMIT) {
    const oldestTurnId = _costCtxByTurnId.keys().next().value;
    if (!oldestTurnId) break;
    _costCtxByTurnId.delete(oldestTurnId);
  }
}

function clearFinishInfoPresentation(turnIds) {
  for (const turnId of turnIds || []) _costCtxByTurnId.delete(turnId);
}

function _quotaPct(value) {
  const n = Number(value);
  if (!Number.isFinite(n)) return '';
  return (Math.round(n * 10) / 10).toFixed(1).replace(/\.0$/, '');
}

function _quotaWindowLabel(minutes) {
  const n = Number(minutes || 0);
  if (n === 300) return t('quota.window5h');
  if (n === 10080) return t('quota.window7d');
  if (n > 0 && n % 1440 === 0) return t('quota.windowDays', { n: n / 1440 });
  if (n > 0 && n % 60 === 0) return t('quota.windowHours', { n: n / 60 });
  if (n > 0) return t('quota.windowMinutes', { n });
  return t('quota.windowUnknown');
}

function _quotaUsageTokens(usage) {
  if (!usage || typeof usage !== 'object') return 0;
  const total = Number(usage.total_tokens ?? usage.totalTokens);
  if (Number.isFinite(total) && total >= 0) return total;
  const input = Number(usage.prompt_tokens ?? usage.input_tokens ?? usage.inputTokens ?? 0);
  const output = Number(usage.completion_tokens ?? usage.output_tokens ?? usage.outputTokens ?? 0);
  return (Number.isFinite(input) && input > 0 ? input : 0)
    + (Number.isFinite(output) && output > 0 ? output : 0);
}

/** Latest account-wide Codex quota snapshot + observed deltas for this turn.
 *
 * Only calls whose upstream returned quota headers carry a snapshot, and one
 * turn can mix routes: a metered API-key main model plus an internal
 * compaction call on a ChatGPT subscription. Tokens are therefore summed over
 * snapshot-bearing calls only; when other token-bearing calls exist the turn
 * is mixed and `sources` names the calls behind the readings. A snapshot kept
 * only on the turn usage cannot be split by call, so it keeps the whole-turn
 * total. Summed adjacent-snapshot differences remain account-wide (concurrent
 * conversations may move the same counter), so the UI calls them "observed"
 * rather than exact cost.
 */
function _subscriptionQuotaForMessage(msg) {
  const rounds = msg.apiRounds || [];
  const snapshots = [];
  const sources = [];
  let turnTokens = 0;
  let otherCalls = 0;
  for (const rd of rounds) {
    const tokens = _quotaUsageTokens(rd && rd.usage);
    const q = rd && rd.usage && rd.usage._subscription_quota;
    if (!q) {
      if (tokens > 0) otherCalls += 1;
      continue;
    }
    snapshots.push(q);
    turnTokens += tokens;
    const model = String(rd.usage._dispatch?.model || rd.model || '').trim()
      || t('finishInfo.unknownValue');
    const source = rd.kind === 'compaction'
      ? t('finishInfo.quotaSourceCompaction', { model }) : model;
    if (!sources.includes(source)) sources.push(source);
  }
  const quotaCalls = snapshots.length;
  if (!quotaCalls) {
    if (!(msg.usage && msg.usage._subscription_quota)) return null;
    snapshots.push(msg.usage._subscription_quota);
    turnTokens = rounds.reduce(
      (sum, rd) => sum + _quotaUsageTokens(rd && rd.usage), 0,
    ) || _quotaUsageTokens(msg.usage);
    otherCalls = 0;
  }
  const latest = snapshots[snapshots.length - 1];
  const deltas = { primary: 0, secondary: 0 };
  const baselines = { primary: false, secondary: false };
  for (const snap of snapshots) {
    for (const name of ['primary', 'secondary']) {
      const win = snap && snap[name];
      if (!win || !win.has_previous_snapshot) continue;
      baselines[name] = true;
      const delta = Number(win.observed_delta_percent);
      if (Number.isFinite(delta) && delta > 0) deltas[name] += delta;
    }
  }
  return {
    latest, deltas, baselines, turnTokens, quotaCalls, otherCalls, sources,
  };
}

/** Wall-clock turn duration: 8.4s → "8.4s", 65s → "1m05s", 75m → "1h15m". */
function _formatTurnDuration(ms) {
  const totalSeconds = Math.max(0, Number(ms) || 0) / 1000;
  if (totalSeconds < 10) {
    return `${(Math.round(totalSeconds * 10) / 10).toFixed(1)}s`;
  }
  const seconds = Math.round(totalSeconds);
  if (seconds < 60) return `${seconds}s`;
  const minutes = Math.floor(seconds / 60);
  const remSeconds = seconds % 60;
  if (minutes < 60) return `${minutes}m${String(remSeconds).padStart(2, '0')}s`;
  const hours = Math.floor(minutes / 60);
  return `${hours}h${String(minutes % 60).padStart(2, '0')}m`;
}




/* WeakMap keyed on the details node: a node removed while closed is collected
 * instead of pinning its poll entry forever. The toggle handler is the only
 * writer, and _stopWaitingBlockPoll still runs on toggle/terminal/disconnect,
 * so no poll outlives an open, mounted block. */
const _waitingBlockPolls = new WeakMap();
function _waitText(key, fallback, values) {
  const value = typeof t === 'function' ? t(key, values) : '';
  return value && value !== key ? value : fallback;
}
function _waitingAgentChips(agents) {
  return (Array.isArray(agents) ? agents : []).map((agent) =>
    `<span class="wait-block-agent-chip"><b>${escapeHtml(String(agent?.role || '?'))}</b> ${escapeHtml(String(agent?.status || '?'))}</span>`).join('');
}
function renderWaitingOnBlock(waitingOn, context) {
  if (!waitingOn || waitingOn.kind !== 'swarm' || !waitingOn.swarmKey) return '';
  const note = waitingOn.autoResume
    ? _waitText('waitBlock.autoResume', 'Will continue automatically when the blocker settles.')
    : _waitText('waitBlock.manualResume', 'Resume manually when the blocker settles.');
  const key = String(waitingOn.swarmKey);
  return `<details class="wait-block" data-wait-swarm-key="${escapeHtml(key)}" data-wait-conv-id="${escapeHtml(context?.conversationId || '')}"><summary><span class="wait-block-icon">${Icon('hourglass', 14)}</span><span class="wait-block-title">${escapeHtml(_waitText('waitBlock.title', 'Waiting on background work'))}</span><span class="wait-block-note">${escapeHtml(note)}</span><span class="wait-block-snapshot">${_waitingAgentChips(waitingOn.agents)}</span></summary><div class="wait-block-body"><div class="wait-block-live">${escapeHtml(_waitText('waitBlock.viewStatus', 'View live status'))}</div></div></details>`;
}
function _stopWaitingBlockObservation(details) {
  const cleanup = _waitingBlockPolls.get(details);
  if (typeof cleanup === 'function') {
    try { cleanup(); } catch (_ignored) {}
  }
  _waitingBlockPolls.delete(details);
  if (typeof _activeWaitingBlocks !== 'undefined') _activeWaitingBlocks.delete(details);
  if (typeof _waitingBlockIO !== 'undefined' && _waitingBlockIO) {
    try { _waitingBlockIO.unobserve(details); } catch (_ignored) {}
  }
  if (details) details._waitPausedOffscreen = false;
}
function _renderWaitingBlockStatus(details, status) {
  const body = details.querySelector('.wait-block-body');
  if (!body) return;
  const rows = (Array.isArray(status?.agents) ? status.agents : []).map((agent) => `<div class="wait-block-agent-row"><code>${escapeHtml(String(agent?.id || '?'))}</code><span>${escapeHtml(String(agent?.role || '?'))}</span><span>${escapeHtml(String(agent?.status || '?'))}${agent?.rounds != null ? ` · ${escapeHtml(String(agent.rounds))} rounds` : ''}</span></div>`).join('');
  body.innerHTML = rows || `<div class="wait-block-live">${escapeHtml(_waitText('waitBlock.agentStatus', 'No live agent status yet.'))}</div>`;
}
function _readHydratedWaitBlockSnapshot(details) {
  const convId = details.getAttribute('data-wait-conv-id') || '';
  const swarmKey = details.getAttribute('data-wait-swarm-key') || '';
  if (!convId || !swarmKey || typeof runtimeScope === 'undefined') return null;
  const state = runtimeScope.ConversationTurnStore?.readRuntimeState?.(convId);
  if (!state || !state.turnsById) return null;
  const turns = Object.values(state.turnsById)
    .filter(Boolean)
    .sort((a, b) => Number(a.ordinal || 0) - Number(b.ordinal || 0));
  for (let i = turns.length - 1; i >= 0; i -= 1) {
    const turn = turns[i];
    const rounds = Array.isArray(turn?.projection?.toolRounds) ? turn.projection.toolRounds : [];
    for (let r = rounds.length - 1; r >= 0; r -= 1) {
      const snap = rounds[r]?._swarmSnapshot;
      if (!snap || !Array.isArray(snap.agents) || !snap.agents.length) continue;
      if (snap.swarm_key === swarmKey || snap.swarm_id === swarmKey || rounds[r]?.taskId === swarmKey) {
        return { agents: snap.agents, active: snap.settled !== true, known: true, terminated: snap.settled === true };
      }
    }
  }
  return null;
}
async function _refreshWaitingBlockOnce(details) {
  if (!details.isConnected || !details.open) {
    _stopWaitingBlockObservation(details);
    return false;
  }
  if (typeof Api === 'undefined' || !Api.swarm?.status) return false;
  try {
    const status = await Api.swarm.status(details.getAttribute('data-wait-swarm-key'));
    if (!details.isConnected || !details.open) return false;
    _renderWaitingBlockStatus(details, status);
    if (status?.terminated || (status?.known === true && status?.active === false)) {
      const body = details.querySelector('.wait-block-body');
      if (body && !body.querySelector('.wait-block-resolved')) {
        body.insertAdjacentHTML('afterbegin', `<div class="wait-block-resolved">${escapeHtml(_waitText('waitBlock.resolved', 'Background work resolved.'))}</div>`);
      }
      _stopWaitingBlockObservation(details);
      return true;
    }
  } catch (_ignored) {}
  return false;
}
const _activeWaitingBlocks = new Set();
let _waitingBlockIO = null;

function _ensureWaitingBlockIO() {
  if (_waitingBlockIO || typeof IntersectionObserver !== 'function') return _waitingBlockIO;
  _waitingBlockIO = new IntersectionObserver((entries) => {
    for (let i = 0; i < entries.length; i += 1) {
      const details = entries[i].target;
      if (!details.isConnected || !details.open) {
        _stopWaitingBlockObservation(details);
        continue;
      }
      if (!entries[i].isIntersecting) {
        // Pause push subscription while scrolled off-screen; resume cleanly on re-entry.
        const stop = _waitingBlockPolls.get(details);
        if (stop) {
          stop();
          _waitingBlockPolls.delete(details);
          details._waitPausedOffscreen = true;
        }
      } else if (details._waitPausedOffscreen) {
        details._waitPausedOffscreen = false;
        _startWaitingBlockObservation(details);
      }
    }
  }, { rootMargin: '400px 0px' });
  return _waitingBlockIO;
}

function _cleanupDetachedWaitBlocks() {
  for (const details of _activeWaitingBlocks) {
    if (!details.isConnected || !details.open) {
      _stopWaitingBlockObservation(details);
    }
  }
}
runtimeScope.cleanupDetachedWaitBlocks = _cleanupDetachedWaitBlocks;

function _startWaitingBlockObservation(details) {
  _cleanupDetachedWaitBlocks();
  _stopWaitingBlockObservation(details);
  details._waitPausedOffscreen = false;
  const swarmKey = details.getAttribute('data-wait-swarm-key') || '';
  const convId = details.getAttribute('data-wait-conv-id') || '';
  const hydrated = _readHydratedWaitBlockSnapshot(details);
  if (hydrated) {
    _renderWaitingBlockStatus(details, hydrated);
    if (hydrated.terminated) {
      const body = details.querySelector('.wait-block-body');
      if (body && !body.querySelector('.wait-block-resolved')) {
        body.insertAdjacentHTML('afterbegin', `<div class="wait-block-resolved">${escapeHtml(_waitText('waitBlock.resolved', 'Background work resolved.'))}</div>`);
      }
      return;
    }
  }
  // Event-driven observation over PushHub `swarm` channel (zero setInterval).
  const cleanups = [];
  const onSwarmFrame = (frame) => {
    if (!details.isConnected || !details.open) {
      _stopWaitingBlockObservation(details);
      return;
    }
    const frameKey = String(frame?.swarm_key || frame?.taskId || frame?.swarm_id || '');
    const frameConv = String(frame?.conv_id || frame?.convId || '');
    if (swarmKey && frameKey && frameKey !== swarmKey && (!convId || frameConv !== convId)) return;
    if (Array.isArray(frame?.agents)) {
      _renderWaitingBlockStatus(details, frame);
      if (frame.settled === true || frame.active === false || frame.type === 'swarm_done') {
        const body = details.querySelector('.wait-block-body');
        if (body && !body.querySelector('.wait-block-resolved')) {
          body.insertAdjacentHTML('afterbegin', `<div class="wait-block-resolved">${escapeHtml(_waitText('waitBlock.resolved', 'Background work resolved.'))}</div>`);
        }
        _stopWaitingBlockObservation(details);
      }
    } else {
      void _refreshWaitingBlockOnce(details);
    }
  };
  if (typeof pushSubscribe === 'function' && swarmKey) {
    pushSubscribe('swarm', swarmKey, onSwarmFrame);
    cleanups.push(() => {
      if (typeof pushUnsubscribe === 'function') pushUnsubscribe('swarm', swarmKey, onSwarmFrame);
    });
  }
  if (typeof pushOnReconnect === 'function') {
    const unsubReconnect = pushOnReconnect(() => { void _refreshWaitingBlockOnce(details); });
    if (typeof unsubReconnect === 'function') cleanups.push(unsubReconnect);
  }
  _activeWaitingBlocks.add(details);
  _ensureWaitingBlockIO()?.observe(details);
  _waitingBlockPolls.set(details, () => {
    for (const fn of cleanups) { try { fn(); } catch (_ignored) {} }
  });
  void _refreshWaitingBlockOnce(details);
}
/* Feature-detect, not existence-detect (the push.js pattern): bare-node
 * harnesses stub `document = {}` without addEventListener, and an existence
 * check alone crashes module evaluation there. */
if (typeof document !== 'undefined' && document.addEventListener) document.addEventListener('toggle', (event) => {
  const details = event.target;
  if (!details?.classList?.contains('wait-block')) return;
  if (details.open) _startWaitingBlockObservation(details);
  else _stopWaitingBlockObservation(details);
}, true);

function _isSubscriptionRouteProvider(providerId, subProvider) {
  if (typeof subProvider === 'string' && subProvider.trim()) return true;
  const pid = String(providerId || '').trim().toLowerCase();
  if (!pid) return false;
  if (pid.startsWith('oauth_') || pid.startsWith('local_cli:')) return true;
  return [
    'ark_coding_plan', 'bailian_coding_plan', 'bailian_token_plan',
    'baidu_token_plan', 'glm_coding_plan', 'tencent_coding_plan',
    'minimax_mplan', 'opencode_go', 'command_code', 'opendesign', 'kimi_code',
  ].includes(pid);
}

function _turnSubscriptionMeta(msg, providerId) {
  const rounds = Array.isArray(msg?.apiRounds) ? msg.apiRounds : [];
  let subProvider = '';
  let accountLabel = '';
  let subRounds = 0;
  let totalRounds = 0;
  for (const rd of rounds) {
    if (!rd || typeof rd !== 'object') continue;
    totalRounds += 1;
    const disp = (rd.usage && typeof rd.usage === 'object' && rd.usage._dispatch) || {};
    const rdSub = String(rd.subscriptionProvider || disp.subscription_provider || '').trim();
    const rdPid = String(rd.providerId || rd.provider_id || disp.provider_id || providerId || '').trim();
    if (_isSubscriptionRouteProvider(rdPid, rdSub)) {
      subRounds += 1;
      if (rdSub) subProvider = rdSub;
    }
    const acct = String(disp.account_label || rd.accountId || disp.account_id || '').trim();
    if (acct) accountLabel = acct;
  }
  const uDisp = (msg?.usage && typeof msg.usage === 'object' && msg.usage._dispatch) || {};
  if (!subProvider) subProvider = String(uDisp.subscription_provider || '').trim();
  if (!accountLabel) accountLabel = String(uDisp.account_label || uDisp.account_id || '').trim();
  const isSubscription = totalRounds > 0
    ? subRounds === totalRounds
    : _isSubscriptionRouteProvider(providerId, subProvider);
  const shortAccount = accountLabel.length > 18
    ? `${accountLabel.slice(0, 8)}…${accountLabel.slice(-6)}`
    : accountLabel;
  return { subProvider, accountLabel: shortAccount, fullAccount: accountLabel, isSubscription };
}

function renderFinishInfo(msg, turnId) {
  // A recovery command is pending locally but the authoritative ACK has not
  // arrived yet. Keep the same bubble visibly active and never flash its old
  // terminal settlement during that window.
  if (msg._commandPending) return "";
  const _turnStatus = msg._turnStatus || '';
  const _turnTerminal = ['completed', 'interrupted', 'truncated', 'failed']
    .includes(_turnStatus);
  if (!_turnTerminal) return "";
  const parts = [];
  const _mid = msg.model || msg.preset || msg.effort || "";
  const _pid = msg.provider_id || msg.providerId || "";
  const u = msg.usage || {};
  const _settledCost = msg.cost || null;
  const _tokens = normalizeTokenUsage(u, _settledCost);
  const fmt = (n) => {
    const v = Number(n);
    if (!Number.isFinite(v)) return '0';
    return v >= 1000000 ? (v / 1000000).toFixed(1) + "m" : v >= 1000 ? (v / 1000).toFixed(1) + "k" : v.toString();
  };
  const thk = _tokens.thinkingTokens ?? 0;

  // Model tag — auto-detect brand from model_id
  // The typed owner reads the canonical response-authoring round. It may use
  // a bounded main-round compatibility scan for old projections, but internal
  // compaction and discarded billing rows can never become the finish route.
  const _route = typeof resolveTurnServingRoute === 'function'
    ? resolveTurnServingRoute(msg)
    : { model: _mid, providerId: _pid, keyName: '', keyTail: '' };
  const _realModel = _route.model || _mid;
  const _realProvider = _route.providerId || _pid;
  const _subMeta = typeof _turnSubscriptionMeta === 'function'
    ? _turnSubscriptionMeta(msg, _realProvider)
    : { subProvider: '', accountLabel: '', fullAccount: '', isSubscription: false };
  // Friendly key display: prefer the last 4 chars of the real API key
  //   (rendered as ••1234), else account identifier for OAuth, else raw slot name.
  const _keyTail = _route.keyTail;
  const _keyDisplay = _keyTail ? ('••' + _keyTail) : (_subMeta.accountLabel || _route.keyName || "");

  if (_realModel) {
    const _brandModel = _route.brandModel || _realModel;
    const _brand = typeof _modelBrand === 'function'
      ? _modelBrand(_brandModel, _route.brandCreatorId)
      : (typeof _detectBrand === 'function' ? _detectBrand(_brandModel) : 'generic');
    const icon = (typeof _brandSvg === 'function') ? _brandSvg(_brand, 12) : Icon('star', 12);
    // Show the actual model id (e.g. "aws.claude-opus-4.8"), not the
    // friendly short name — the user wants the real upstream model here.
    const displayName = _realModel;
    // Runtime mapping is evidence-only; model metadata cannot supply an actual rung.
    const depth = typeof presentTurnReasoningMapping === 'function'
      ? presentTurnReasoningMapping(msg) : '';
    const depthStr = depth ? ` ${escapeHtml(depth)}` : '';
    parts.push(
      `<span class="finish-tag preset" data-preset="${_brand}" title="Model: ${escapeHtml(_realModel)}${depth ? ' · Depth: ' + escapeHtml(depth) : ''}">${icon} ${escapeHtml(displayName)}${depthStr}</span>`,
    );
  }

  const _modelRoute = msg.orchestration?.modelRoute;
  if (_modelRoute?.selectedModel && _modelRoute.resolvedModel
      && _modelRoute.selectedModel !== _modelRoute.resolvedModel) {
    const _modelRouteLabel = t('finishInfo.modelRouteTag', {
      from: _modelRoute.selectedModel,
      to: _modelRoute.resolvedModel,
    });
    const _modelRouteTip = t('finishInfo.modelRouteTip', {
      from: _modelRoute.selectedModel,
      to: _modelRoute.resolvedModel,
      role: _modelRoute.role || '?',
      tier: _modelRoute.tier || '?',
    });
    parts.push(
      `<span class="finish-tag warn model-route" title="${escapeHtml(_modelRouteTip)}">${escapeHtml(_modelRouteLabel)}</span>`,
    );
  }

  // Route tag — the actual provider + API-key slot that served this turn.
  if (_realProvider || _keyDisplay) {
    const _provName = (typeof _providerDisplayName === 'function')
      ? _providerDisplayName(_realProvider) : (_realProvider || "");
    const _routeBits = [];
    if (_provName) _routeBits.push(escapeHtml(_provName));
    if (_keyDisplay) _routeBits.push(escapeHtml(_keyDisplay));
    if (_routeBits.length) {
      const _routeTip = [
        _realProvider ? `Provider: ${escapeHtml(_realProvider)}` : "",
        _keyDisplay ? `Key: ${escapeHtml(_keyDisplay)}` : "",
        _realModel ? `Actual model: ${escapeHtml(_realModel)}` : "",
      ].filter(Boolean).join("\n");
      parts.push(`<span class="finish-tag route" title="${_routeTip}">${_routeBits.join(" · ")}</span>`);
    }
  }

  // Sticky experiment arm — persisted with the real usage/cost snapshot so
  // live completion and reload show the same assignment.
  const _costExperiment = msg.costExperiment;
  if (_costExperiment && _costExperiment.status === 'assigned' && _costExperiment.arm) {
    const _arm = _costExperiment.arm;
    const _armLabel = _arm === 'optimized'
      ? t('settings.costExperimentArmOptimized')
      : t('settings.costExperimentArmControl');
    const _expTip = `${t('settings.costExperiment')}: ${_costExperiment.experiment_id || ''}`;
    parts.push(`<span class="finish-tag cost-experiment ${escapeHtml(_arm)}" title="${escapeHtml(_expTip)}">A/B · ${escapeHtml(_armLabel)}</span>`);
  }

  const _presentation = (typeof runtimeScope.ConversationTurnStore !== 'undefined')
    ? runtimeScope.ConversationTurnStore.finishPresentation({
        status: _turnStatus, settlement: msg._turnSettlement || {},
      }) : null;
  const _terminalError = (msg._turnSettlement || {}).error || msg.error;
  const _terminalEnv = (typeof normalizeErrorEnvelope === 'function')
    ? normalizeErrorEnvelope(_terminalError) : null;
  const _kindLabel = (typeof errorEnvelopeKindLabel === 'function')
    ? errorEnvelopeKindLabel(_terminalError) : '';
  const _detail = _presentation?.detail;
  const _presentationDetail = (typeof _detail === 'string')
    ? _detail : (_detail ? JSON.stringify(_detail) : '');
  const _detailText = _terminalEnv && typeof errorEnvelopeMessage === 'function'
    ? errorEnvelopeMessage(_terminalEnv)
    : (_presentationDetail
       || (typeof _terminalError === 'string' ? _terminalError : ''));
  /* A goal-mode/flow worker step can fail inside a turn that later
   * completes: its durable message carries msg.error. Render the error tag
   * on THAT message instead of a ✓ over the failure text. */
  if (_turnStatus === 'completed' && !_terminalError) {
    const _completedLabel = _presentation?.label || 'Completed';
    parts.push(`<span class="finish-tag ok" title="${escapeHtml(_completedLabel)}" aria-label="${escapeHtml(_completedLabel)}">${Icon('check', 12)}</span>`);
  } else if (_turnStatus === 'failed' || _terminalError) {
    const _failedTone = (_terminalEnv?.severity === 'warning'
      || _presentation?.tone === 'warning') ? 'warn' : 'err';
    const _failedLabel = (_presentation?.label === 'Refused' ? t('finishInfo.reasonRefused') : '')
      || _kindLabel || t('finishInfo.reasonFailed');
    const _failedTip = _detailText || t('finishInfo.reasonFailedTip');
    const _failedIcon = _failedTone === 'warn'
      ? Icon('alertTriangle', 12) : Icon('x', 12);
    const _kindAttr = _terminalEnv?.kind
      ? ` data-error-kind="${escapeHtml(_terminalEnv.kind)}"` : '';
    parts.push(`<span class="finish-tag ${_failedTone} terminal-failure"${_kindAttr} title="${escapeHtml(_failedTip)}">${_failedIcon}${escapeHtml(_failedLabel)}</span>`);
  } else {
    const _warnLabel = _presentation?.label === 'Refused'
      ? t('finishInfo.reasonRefused') : (_presentation?.label || _turnStatus);
    parts.push(`<span class="finish-tag warn" title="${escapeHtml(_detailText)}">${escapeHtml(_warnLabel)}</span>`);
  }
  /* The typed presenter selects the server's proven execution duration. */
  const _timing = typeof presentTurnExecutionTiming === 'function'
    ? presentTurnExecutionTiming(
      msg.timingTrace, Number(msg._turnUpdatedAt) || 0, msg._taskId || undefined,
    ) : { settledAtMs: Number(msg._turnUpdatedAt) || 0, durationMs: null };
  const _tSettled = _timing.settledAtMs;
  if (_tSettled > 0) {
    const _settledDate = new Date(_tSettled);
    if (!Number.isNaN(_settledDate.getTime())) {
      const _clockText = _settledDate.toLocaleTimeString([], {
        hour: '2-digit', minute: '2-digit', second: '2-digit',
      });
      const _hasDuration = _timing.durationMs !== null
        && (typeof _formatTurnDuration === 'function');
      const _durationText = _hasDuration
        ? _formatTurnDuration(_timing.durationMs) : '';
      const _fullStamp = _settledDate.toLocaleString([], {
        year: 'numeric', month: '2-digit', day: '2-digit',
        hour: '2-digit', minute: '2-digit', second: '2-digit',
      });
      const _timingTip = _hasDuration
        ? t('finishInfo.timingTip', { time: _fullStamp, duration: _durationText })
        : t('finishInfo.timingTipNoDuration', { time: _fullStamp });
      const _timingLabel = _durationText
        ? `${_clockText} · ${_durationText}` : _clockText;
      parts.push(
        `<span class="finish-tag timing" title="${escapeHtml(_timingTip)}">` +
        `${Icon('clock', 12)} ${escapeHtml(_timingLabel)}</span>`,
      );
    }
  }
  if (u) {
    const inp = _tokens.totalInputTokens ?? 0;
    const out = _tokens.outputTokens ?? 0;
    // API rounds info
    const rounds = msg.apiRounds || [];
    const numRounds = rounds.length;
    const _tokenText = value => value === null ? t('finishInfo.unknownValue') : fmt(value);
    const _emptyZeroRoundPlaceholder = u.rounds === 0
      && !('prompt_tokens' in u)
      && !_settledCost
      && (_tokens.totalInputTokens ?? 0) === 0
      && (_tokens.outputTokens ?? 0) === 0
      && (_tokens.cacheReadTokens ?? 0) === 0
      && (_tokens.cacheWriteTokens ?? 0) === 0
      && thk === 0;
    if (!_emptyZeroRoundPlaceholder
        && Object.values(_tokens).some(value => value !== null)) {
      // Equal total input/output can have radically different prices when one
      // request reuses a warm prefix and another re-bills it uncached. Keep
      // the collapsed footer honest by showing the backend's convention-safe
      // split at a glance; the rich popover remains the per-round drill-down.
      const _estPrefix = (u.estimated === true || msg.usageComplete === false) ? '~' : '';
      let tokText = _estPrefix + escapeHtml(t('finishInfo.inputSplit', {
        total: _tokenText(_tokens.totalInputTokens),
        uncached: _tokenText(_tokens.inputTokens),
        cache: _tokenText(_tokens.cacheReadTokens),
        output: _tokenText(_tokens.outputTokens),
      }));
      if (thk > 0)
        tokText += ` <span style="color:#a78bfa;opacity:0.8">(${fmt(thk)}${t('msg.thinking')})</span>`;
      parts.push(`<span class="token-tag">${tokText}</span>`);
    }
    // typeof-guarded for the repository's isolated-function harnesses and
    // script-tag degraded mode, which can load renderFinishInfo without the
    // helper prefix.  The production bundle always provides the helper.
    const _quota = (typeof _subscriptionQuotaForMessage === 'function')
      ? _subscriptionQuotaForMessage(msg) : null;
    if (_quota) {
      const _labels = [];
      const _tips = [];
      let _delta = 0;
      let _hasBaseline = false;
      for (const name of ['primary', 'secondary']) {
        const win = _quota.latest && _quota.latest[name];
        if (!win || !Number.isFinite(Number(win.remaining_percent))) continue;
        const wl = _quotaWindowLabel(win.window_minutes);
        const remain = _quotaPct(win.remaining_percent);
        const used = _quotaPct(win.used_percent);
        _labels.push(t('finishInfo.quotaRemainingShort', { window: wl, remaining: remain }));
        _tips.push(t('finishInfo.quotaWindowDetail', {
          window: wl, used, remaining: remain,
        }));
        _delta = Math.max(_delta, Number(_quota.deltas[name]) || 0);
        _hasBaseline = _hasBaseline || _quota.baselines[name];
      }
      if (_labels.length) {
        let observed = '';
        if (_delta > 0) {
          observed = t('finishInfo.quotaObservedDelta', { delta: _quotaPct(_delta) });
          _tips.push(observed);
        } else if (_hasBaseline) {
          observed = t('finishInfo.quotaObservedNoTick');
          _tips.push(observed);
        }
        const _mixedTurn = _quota.otherCalls > 0;
        const _sources = _quota.sources.join(t('finishInfo.listSepDot'));
        let exactTokens = '';
        if (_quota.turnTokens > 0) {
          exactTokens = _mixedTurn
            ? t('finishInfo.quotaSubscriptionTokens', { tokens: fmt(_quota.turnTokens) })
            : t('finishInfo.quotaTurnTokens', { tokens: fmt(_quota.turnTokens) });
        }
        if (_mixedTurn) {
          _tips.unshift(t('finishInfo.quotaMixedTurnDetail', {
            calls: _quota.quotaCalls, other: _quota.otherCalls, source: _sources,
          }));
        } else if (exactTokens) {
          _tips.push(t('finishInfo.quotaTurnTokensDetail', {
            tokens: fmt(_quota.turnTokens),
          }));
        }
        _tips.push(t('finishInfo.quotaCaveat'));
        /* One flex item per fact, never one monolithic joined blob: the
         * finish row's flex-wrap can only break BETWEEN items, and every
         * tag is white-space:nowrap, so a single joined quota string
         * (~half the row wide) dropped whole to the next line whenever it
         * missed the remaining space by a pixel — stranding half of line 1
         * empty. Split facts pack greedily and wrap one by one. The group
         * prefix rides on the first fact; every fact keeps the full detail
         * tooltip so hover anywhere in the group shows the same breakdown. */
        const _facts = _labels.slice();
        if (exactTokens) _facts.push(exactTokens);
        if (observed) _facts.push(observed);
        const _prefix = _mixedTurn
          ? t('finishInfo.quotaPrefixWithSource', { source: _sources })
          : t('finishInfo.quotaPrefix');
        _facts[0] = `${_prefix} · ${_facts[0]}`;
        const _quotaTip = escapeHtml(_tips.join('\n'));
        for (const _fact of _facts) {
          parts.push(`<span class="subscription-quota-tag" title="${_quotaTip}">${escapeHtml(_fact)}</span>`);
        }
      }
    }
    const cw = _tokens.cacheWriteTokens ?? 0;
    const cr = _tokens.cacheReadTokens ?? 0;
    // Enhanced cost display with per-round breakdown.
    // Prefer cost from the authoritative settled-turn projection. Fall back
    // to lazy calculation while the live terminal projection is arriving or
    // for historical turns persisted without `projection.cost`.
    const _costModel = _realModel || _mid || msg._conversationModel || "";
    const _costProvider = _realProvider || _pid || msg._conversationProviderId || "";
    const costInfo = _settledCost || calcCostCny(u, _costModel, _costProvider);
    if (costInfo && Number.isFinite(Number(costInfo.costCny)) && costInfo.costCny > 0) {
      /* Epic-E sub-8: the popover builds LAZILY on first open — the
       * builder lives in ui/finish_info_rich.js and the feature bridge
       * prepares its lazy ESM domain before dispatching _toggleCostPopover.
       * Stash the build context by stable Turn identity; embed nothing. */
      if (turnId) _rememberCostContext(turnId, {
        costInfo, rounds, numRounds, u, inp, out, cw, cr, thk,
        mid: _costModel, pid: _costProvider, taskId: msg._taskId || '',
        toolRounds: msg.toolRounds || [],
        isSubscription: _subMeta.isSubscription,
        subscriptionProvider: _subMeta.subProvider,
        accountLabel: _subMeta.accountLabel,
      });
      let savingsHtml = "";
      if (Number.isFinite(Number(costInfo.cacheSavingsCny)) && costInfo.cacheSavingsCny > 0)
        savingsHtml = ` <span class="cost-savings">↓${(costInfo.cacheSavingsCny >= 0.01 ? "¥" + costInfo.cacheSavingsCny.toFixed(3) : "¥" + costInfo.cacheSavingsCny.toFixed(4))}</span>`;
      // At-a-glance cache-miss marker: if any round had a cache break,
      //   surface a small warning glyph on the COLLAPSED tag so the user
      //   notices without opening the popover. The full reason is inside.
      let breakHtml = "";
      const _brokenRounds = rounds.filter(rd => rd.cacheBreak);
      if (_brokenRounds.length) {
        const _fmtReason = typeof runtimeScope._cacheBreakReason === 'function'
          ? runtimeScope._cacheBreakReason : null;
        const _reasons = _fmtReason
          ? _brokenRounds.map(rd => _fmtReason(rd.cacheBreak)).filter(Boolean)
          : [];
        // Only assert a cause when the backend actually supplied one (and the
        // lazy cost-popover breakdown dictionary is already loaded). Otherwise
        // state the round count plainly and show full detail on click.
        const _tip = _reasons.length
          ? t('finishInfo.cacheBreakSummary', { n: _brokenRounds.length, reasons: _reasons.join(t('finishInfo.listSepSemi')) })
          : t('finishInfo.cacheBreakSummaryPlain', { n: _brokenRounds.length });
        breakHtml = ` <span class="cost-cache-warn" title="${escapeHtml(_tip)}">${_CP_WARN_SVG}</span>`;
      }
      const _subPrefixHtml = _subMeta.isSubscription
        ? `<span class="cost-sub-badge">${escapeHtml(t('finishInfo.quotaPrefix'))} · ≈</span>`
        : '';
      parts.push(
        `<span class="cost-tag cost-tag-detail${_brokenRounds.length ? ' cost-tag-warn' : ''}${_subMeta.isSubscription ? ' cost-tag-subscription' : ''}" tabindex="0" role="button" ` +
        `data-tofu-action="_toggleCostPopover(event,this)">` +
        `${_subPrefixHtml}${formatCny(costInfo.costCny)}${savingsHtml}${breakHtml}` +
        `<span class="cost-popover-data" hidden></span>` +
        `</span>`,
      );
    }
  }
  // Clickable trace tag — click to copy full trace_id (debug mode only)
  if (typeof _featureFlags !== 'undefined' && _featureFlags.debug_mode) {
    const _allTraces = (msg.apiRounds || []).map(rd => (rd.usage || {}).trace_id).filter(Boolean);
    const _lastTrace = _allTraces.length ? _allTraces[_allTraces.length - 1] : ((msg.usage || {}).trace_id || '');
    if (_lastTrace) {
      const _allStr = _allTraces.length > 1 ? _allTraces.join('\n') : _lastTrace;
      // Escape for safe embedding inside inline onclick JS string literal (single-quoted)
      const _jsSafe = _allStr.replace(/\\/g, '\\\\').replace(/'/g, "\\'").replace(/\n/g, '\\n');
      parts.push(
        `<span class="finish-tag" style="cursor:pointer;opacity:0.6;font-size:0.8em" title="${escapeHtml(t('finishInfo.traceCopyTip', { ids: _allStr }))}" data-tofu-action="_safeClipboardWrite('${_jsSafe}');this.textContent='copied'">${escapeHtml(_lastTrace.slice(0,8))}</span>`
      );
    }
  }
  if (msg.fallbackModel) {
    /* The cause is rendered as VISIBLE text, not only in the hover title.
     *   A tooltip is unreachable on touch and easy to miss on desktop, so a
     *   settled fallback used to read as "回退 → kimi-k3" with no cause at
     *   all — the reason (often an entire upstream HTML error page) was
     *   locked inside `title`. Formatting comes from the shared
     *   typed error-presentation owner so this tag and the live streaming
     *   banner can never name the same failure differently. */
    const _fb = (typeof fallbackCauseParts === 'function')
      ? fallbackCauseParts(msg)
      /* The composition prelude binds the typed presentation owner before this
       * retained adapter. The guard is for isolated JSDOM harnesses that load
       * finish_info.js alone; degrade to the verbatim cause rather than
       * throwing and killing the whole finish bar. */
      : { kindLabel: '', detail: String(msg.fallbackReason || msg.fallbackKind || ''),
          shown: '', hasCause: false };
    const _reasonLine = _fb.detail || _fb.kindLabel
      ? t('finishInfo.fallbackReason', { reason: _fb.detail || _fb.kindLabel })
      : "";
    const _tip = t('finishInfo.fallbackTip', { from: msg.fallbackFrom || "?", to: msg.fallbackModel, reason: _reasonLine });
    parts.push(
      `<span class="finish-tag warn" title="${escapeHtml(_tip)}">${escapeHtml(t('finishInfo.fallbackTag'))} → ${escapeHtml(msg.fallbackModel)}</span>`,
    );
    if (_fb.hasCause) {
      parts.push(
        `<span class="finish-tag warn fb-cause" title="${escapeHtml(_fb.detail || _fb.kindLabel)}">` +
        (_fb.kindLabel ? `<span class="fb-cause-kind">${escapeHtml(_fb.kindLabel)}</span>` : '') +
        (_fb.shown ? `<span class="fb-cause-detail">${escapeHtml(_fb.shown)}</span>` : '') +
        `</span>`,
      );
    }
  }
  const waitingBlock = renderWaitingOnBlock(msg.waitingOn, {
    conversationId: msg._conversationId,
  });
  if (waitingBlock) parts.push(waitingBlock);
  if (parts.length === 0) return "";
  return `<div class="message-finish">${parts.join("")}</div>`;
}
/* ===== migrated source: ui/tool_rounds_proxy.js ===== */
/* Demand-loaded proxy for `tool-rounds-runtime.generated.js` (`ui/tool_rounds.js`
 * + `ui/tool_rounds_rich.js` + all specialty tool presenters, ~415 KiB raw).
 * Prose-only / Welcome / Office sessions download zero bytes of tool-round
 * code; the first tool-bearing turn loads the bundle once and hydrates pending
 * tool blocks seamlessly in place. */
let _toolRoundsLoaded = false;
let _toolRoundsLoadPromise = null;
let _toolRoundsPendingSeq = 0;
const _toolRoundsPendingNodes = new Map();
const _toolCardProxyListeners = new Set();
let _toolCardUnsubscribeReal = null;

function _hydratePendingToolRounds() {
  if (typeof document === 'undefined') {
    _toolRoundsPendingNodes.clear();
    return;
  }
  const nodes = document.querySelectorAll('[data-tool-rounds-pending]');
  for (const el of nodes) {
    const id = el.getAttribute('data-tool-rounds-pending');
    const entry = id ? _toolRoundsPendingNodes.get(id) : null;
    if (!entry) continue;
    _toolRoundsPendingNodes.delete(id);
    const html = entry.render();
    if (!html) continue;
    const blockHost = el.closest('.conversation-block');
    const tpl = document.createElement('template');
    tpl.innerHTML = html;
    el.replaceWith(tpl.content);
    if (blockHost && '_tofuRenderedHtml' in blockHost) {
      delete blockHost._tofuRenderedHtml;
    }
  }
  _toolRoundsPendingNodes.clear();
}

function _ensureToolRoundsLoaded() {
  if (_toolRoundsLoaded) return Promise.resolve();
  if (!_toolRoundsLoadPromise) {
    const loader = runtimeScope._loadToolRoundsRuntime;
    if (typeof loader !== 'function') {
      return Promise.reject(new Error('Tool rounds runtime loader unavailable'));
    }
    const pending = Promise.resolve(loader()).then(() => {
      _toolRoundsLoaded = true;
      const realCard = runtimeScope._toolCardPresentationImpl;
      if (realCard && !_toolCardUnsubscribeReal && typeof realCard.subscribe === 'function') {
        _toolCardUnsubscribeReal = realCard.subscribe(() => {
          // Snapshot before iterating: repaint listeners (renderProgramBlock /
          // renderToolBlock) unsubscribe and re-subscribe a new closure, which
          // would otherwise cause an infinite live-Set iteration loop.
          for (const listener of [..._toolCardProxyListeners]) {
            try { listener(); } catch (error) { console.warn('[ToolCards] listener error:', error); }
          }
        });
      }
      _hydratePendingToolRounds();
      for (const listener of [..._toolCardProxyListeners]) {
        try { listener(); } catch (error) { console.warn('[ToolCards] hydration listener error:', error); }
      }
      if (typeof activeConvId === 'string' && activeConvId) {
        runtimeScope.requestAuthoritativeConversationRender?.(activeConvId, { forceScroll: false });
      }
    }).catch((error) => {
      if (_toolRoundsLoadPromise === pending) _toolRoundsLoadPromise = null;
      throw error;
    });
    _toolRoundsLoadPromise = pending;
  }
  return _toolRoundsLoadPromise;
}

const toolCardPresentation = Object.freeze({
  subscribe(listener) {
    if (typeof listener !== 'function') return () => {};
    _toolCardProxyListeners.add(listener);
    return () => { _toolCardProxyListeners.delete(listener); };
  },
  refresh() {
    runtimeScope._toolCardPresentationImpl?.refresh?.();
  },
  renderCardHtml(round, chrome) {
    return runtimeScope._toolCardPresentationImpl?.renderCardHtml?.(round, chrome) ?? '';
  },
  renderGenericCardHtml(round, chrome) {
    return runtimeScope._toolCardPresentationImpl?.renderGenericCardHtml?.(round, chrome) ?? '';
  },
  failureText(round) {
    return runtimeScope._toolCardPresentationImpl?.failureText?.(round) ?? '';
  },
});
runtimeScope.refreshToolCards = () => toolCardPresentation.refresh();

function _queuePendingToolRound(label, render) {
  const id = String(++_toolRoundsPendingSeq);
  _toolRoundsPendingNodes.set(id, { render });
  void _ensureToolRoundsLoaded().catch(() => undefined);
  return `<div class="ptool-line" data-tool-rounds-pending="${id}"><span class="ptool-text">${escapeHtml(label || '')}</span></div>`;
}

function _renderToolSlot(round, allRounds) {
  if (_toolRoundsLoaded && typeof runtimeScope._renderToolSlotImpl === 'function') {
    return runtimeScope._renderToolSlotImpl(round, allRounds);
  }
  const label = String(round?.query || round?.toolName || '');
  return _queuePendingToolRound(label, () => (
    typeof runtimeScope._renderToolSlotImpl === 'function'
      ? runtimeScope._renderToolSlotImpl(round, allRounds) : ''
  ));
}

function renderToolRoundsHTML(rounds, isStreaming, segments) {
  if (!rounds || rounds.length === 0) return '';
  if (_toolRoundsLoaded && typeof runtimeScope._renderToolRoundsHTMLImpl === 'function') {
    return runtimeScope._renderToolRoundsHTMLImpl(rounds, isStreaming, segments);
  }
  const label = String(rounds[0]?.query || rounds[0]?.toolName || '');
  return _queuePendingToolRound(label, () => (
    typeof runtimeScope._renderToolRoundsHTMLImpl === 'function'
      ? runtimeScope._renderToolRoundsHTMLImpl(rounds, isStreaming, segments) : ''
  ));
}

function renderSegmentTimelineHTML(segments, msg, idx) {
  if (_toolRoundsLoaded && typeof runtimeScope._renderSegmentTimelineHTMLImpl === 'function') {
    return runtimeScope._renderSegmentTimelineHTMLImpl(segments, msg, idx);
  }
  return _queuePendingToolRound('', () => (
    typeof runtimeScope._renderSegmentTimelineHTMLImpl === 'function'
      ? runtimeScope._renderSegmentTimelineHTMLImpl(segments, msg, idx) : ''
  ));
}

function _dispatchToolRoundsAction(name, args) {
  const fn = runtimeScope[name];
  if (_toolRoundsLoaded && typeof fn === 'function') return fn.apply(null, args);
  return _ensureToolRoundsLoaded().then(() => {
    const loaded = runtimeScope[name];
    return typeof loaded === 'function' ? loaded.apply(null, args) : undefined;
  }).catch(() => undefined);
}

function _cmdBackgroundClick() { return _dispatchToolRoundsAction('_cmdBackgroundClickImpl', arguments); }
function _cmdInterruptClick() { return _dispatchToolRoundsAction('_cmdInterruptClickImpl', arguments); }
function _cmdBodyToggle() { return _dispatchToolRoundsAction('_cmdBodyToggleImpl', arguments); }
function _cmdOutputOpenToggle() { return _dispatchToolRoundsAction('_cmdOutputOpenToggleImpl', arguments); }
function _openExternalAsset() { return _dispatchToolRoundsAction('_openExternalAssetImpl', arguments); }
function _timerWatcherToggle() { return _dispatchToolRoundsAction('_timerWatcherToggleImpl', arguments); }
function _timerInstructionToggle() { return _dispatchToolRoundsAction('_timerInstructionToggleImpl', arguments); }
function _timerPollToggle() { return _dispatchToolRoundsAction('_timerPollToggleImpl', arguments); }
/* ===== migrated source: ui/workunit_tracker.js ===== */
/* Explicit composition ports only. Work-unit tracker loads on demand when a
 * `.ptool-work-card` actually mounts in the conversation. */
let _workUnitCards = null;
let _workUnitTrackerPromise = null;
function _wuScanSoon() {
  if (_workUnitCards) {
    _workUnitCards.demand();
    return;
  }
  if (!_workUnitTrackerPromise) {
    const pending = Promise.resolve(loadWorkUnitTrackerModule()).then(({ createWorkUnitTracker }) => {
      if (!_workUnitCards) {
        _workUnitCards = createWorkUnitTracker({
          document,
          text: (key, fallback) => t(key, fallback),
          ownerId: () => runtimeScope._currentUserId,
          getSnapshot: id => Api.tasks.workUnitSnapshot(id),
          humanResponse: (id, response) => Api.chat.humanResponse(id, response),
          abort: id => Api.tasks.abort(id),
          scenes: id => Api.motion.scenes(id),
          regenerate: (id, scene) => Api.motion.regenScene(id, scene),
          resolveUrl: path => resolveWorkUnitResourceUrl(path),
          sceneFileUrl: (id, scene) => Api.motion.sceneFileUrl(id, scene),
          openSlides: (id, page, total) => runtimeScope.openSlidesEditor?.(id, page, total),
          prefill: message => _wuFillComposer(message),
          notify: (title, body) => { if (typeof showToast === 'function') showToast('', title, body, 2600); },
        });
        retainedCompositionLifecycle.add(() => _workUnitCards?.dispose());
      }
      _workUnitCards.demand();
    }).catch((error) => {
      if (_workUnitTrackerPromise === pending) _workUnitTrackerPromise = null;
      throw error;
    });
    _workUnitTrackerPromise = pending;
  }
}
function _wuFillComposer(message) {
  prefillWorkUnitComposer(document, message, () => updateSendButton());
}
runtimeScope.TofuComposerPrefill = _wuFillComposer;
/* ===== migrated source: ui/turn_nav.js ===== */
/* TurnStore/Surface bridge only; compact UI is owned by turn-navigation.ts. */
let _turnNavigation = null;
let _turnNavigationHost = null;
let _turnNavigationConvId = '';
let _turnJumpEpoch = 0;

function scrollToTurn(turnId, target) {
  const stableTurnId = typeof turnId === 'string' ? turnId : '';
  if (!stableTurnId) return;
  const epoch = ++_turnJumpEpoch;
  const conversationId = typeof getActiveConv === 'function' ? getActiveConv()?.id : '';
  if (typeof conversationId !== 'string' || !conversationId) return;
  const reveal = runtimeScope.ConversationSurfacePresentation?.revealTurn;
  if (reveal?.(conversationId, stableTurnId, target)) return;
  runtimeScope.requestAuthoritativeConversationRender(conversationId, { forceScroll: false });
  if (typeof requestAnimationFrame === 'function') {
    requestAnimationFrame(() => requestAnimationFrame(() => {
      if (epoch !== _turnJumpEpoch || typeof getActiveConv !== 'function'
        || getActiveConv()?.id !== conversationId) return;
      if (!runtimeScope.ConversationSurfacePresentation?.revealTurn?.(conversationId, stableTurnId, target)) {
        console.warn('[turnNav] Turn node unavailable after convergence:', stableTurnId);
      }
    }));
  }
}

/* Open a conversation at one Turn (a sidebar search body hit): select it,
 * page the Turn in by its lane ordinal, then reveal it. A Turn that no longer
 * exists leaves the conversation open at its ordinary position. */
async function openConversationAtTurn(conversationId, turn) {
  const epoch = ++_turnJumpEpoch;
  await loadConversation(conversationId);
  const active = () => (epoch === _turnJumpEpoch && typeof getActiveConv === 'function'
    && getActiveConv()?.id === conversationId ? getActiveConv() : null);
  const conv = active();
  if (!conv) return;
  try {
    await runtimeScope.ConversationTurnStore.hydrateConversationRound(
      conv, 'main', { turnId: turn.turnId, ordinal: turn.ordinal });
  } catch (error) {
    console.warn('[turnNav] search match Turn unavailable:', error?.message || error);
    return;
  }
  if (active()) scrollToTurn(turn.turnId);
}
/* The office world's "show in the conversation" (features/world.ts) uses this same owner. */
runtimeScope.openConversationAtTurn = openConversationAtTurn;

/* "Answer in conversation" (the studio question card, a '?' lead in the sidebar's lead office): open the
 * conversation scrolled to the question's own card, highlighted, with the composer replying to it (a
 * removable reply-quote chip that carries the question id, so the sent message answers that question).
 * `question` names one ({ turnId, ordinal, guidanceId }); without it the newest open question is used.
 * Pure selection lives in conversation/application/question-focus.ts. */
async function openConversationAtQuestion(conversationId, question) {
  const epoch = ++_turnJumpEpoch;
  await loadConversation(conversationId);
  const active = () => (epoch === _turnJumpEpoch && typeof getActiveConv === 'function'
    && getActiveConv()?.id === conversationId ? getActiveConv() : null);
  const conv = active();
  if (!conv) return false;
  const guidanceId = typeof question?.guidanceId === 'string' ? question.guidanceId : '';
  if (question?.turnId && Number.isInteger(question.ordinal) && question.ordinal > 0) {
    try {
      await runtimeScope.ConversationTurnStore.hydrateConversationRound(
        conv, 'main', { turnId: question.turnId, ordinal: question.ordinal });
    } catch (error) {
      // The loaded tail may still hold it; the lookup below decides.
      console.warn('[turnNav] question Turn unavailable:', error?.message || error);
    }
  }
  if (!active()) return false;
  const focus = findQuestionFocus(runtimeScope.ConversationTurnRead?.ordered?.(conv) || [], guidanceId);
  if (!focus) {
    if (question?.turnId) scrollToTurn(question.turnId);
    return false;
  }
  scrollToTurn(focus.turnId, { guidanceId: focus.guidanceId });
  if (typeof _addReplyQuote === 'function') _addReplyQuote(focus.quote);
  document.getElementById('userInput')?.focus({ preventScroll: true });
  return true;
}
runtimeScope.openConversationAtQuestion = openConversationAtQuestion;

let _turnNavigationModule = null;
let _turnNavigationPromise = null;
let _turnNavigationLatestConv = null;

function _mountTurnNavigationWithModule(mod, nav) {
  _turnNavigation?.destroy();
  _turnNavigationHost = nav;
  _turnNavigation = nav ? mod.createTurnNavigation({
    host: nav,
    translate: (key, params) => t(key, params),
    scrollToTurn,
    directoryKey: (id) => runtimeScope.ConversationTurnStore.roundDirectoryKey(id),
    directory: async (id, offset, limit, anchor) => {
      const active = typeof getActiveConv === 'function' ? getActiveConv() : null;
      if (!active || active.id !== id) throw new Error('Conversation changed');
      return runtimeScope.ConversationTurnStore.loadConversationRoundDirectory(active, 'main', offset, limit, anchor);
    },
    hydrateRound: async (id, entry) => {
      const active = typeof getActiveConv === 'function' ? getActiveConv() : null;
      if (!active || active.id !== id) throw new Error('Conversation changed');
      await runtimeScope.ConversationTurnStore.hydrateConversationRound(active, 'main', entry);
    },
    loadEarlier: async (conversationId, beforeOrdinal) => {
      const conv = typeof getActiveConv === 'function' ? getActiveConv() : null;
      if (!conv || conv.id !== conversationId) return;
      await runtimeScope.ConversationTurnStore.loadConversationTurnPage(conv, 'main', beforeOrdinal, 64);
    },
  }) : null;
}

function buildTurnNav(conv) {
  const nav = document.getElementById('turnNav');
  const conversationId = conv?._localOnly ? '' : conv?.id || '';
  if (conversationId !== _turnNavigationConvId || nav !== _turnNavigationHost) _turnJumpEpoch++;
  _turnNavigationConvId = conversationId;
  _turnNavigationLatestConv = conv;
  if (!nav) {
    _turnNavigation?.destroy();
    _turnNavigation = null;
    _turnNavigationHost = null;
    return;
  }
  const state = conversationId
    ? runtimeScope.ConversationTurnStore?.readRuntimeState?.(conversationId)
    : null;
  if (!_turnNavigationModule) {
    const hasTurns = Boolean(conversationId && ((state?.laneOrder?.main?.length || 0) > 0 || (conv?._serverTurnCount || 0) > 0));
    if (!hasTurns) {
      nav.dataset.empty = 'true';
      return;
    }
    if (!_turnNavigationPromise) {
      _turnNavigationPromise = loadLazyFeature(
        'turnNavigation', () => import('../features/conversation-bar/turn-navigation'),
      ).then((mod) => {
        _turnNavigationModule = mod;
        buildTurnNav(_turnNavigationLatestConv);
        return mod;
      }).catch((error) => {
        _turnNavigationPromise = null;
        throw error;
      });
    }
    return;
  }
  if (nav !== _turnNavigationHost) {
    _mountTurnNavigationWithModule(_turnNavigationModule, nav);
  }
  _turnNavigation?.update(conversationId, state || null);
}

function updateActiveTurn() {
  const container = typeof _getChatContainer === 'function'
    ? _getChatContainer() : document.getElementById('chatContainer');
  const inner = document.getElementById('chatInner');
  if (container && inner) _turnNavigation?.updateActive(container, inner);
}
/* ===== migrated source: ui/swarm_proxy.js ===== */
/* Demand-loaded proxy for `swarm-runtime.generated.js` (`streaming_swarm_panel.js`
 * + `swarm_live_projection.js`, ~88 KiB raw). Non-swarm conversations pay zero
 * download cost on startup; the first swarm tool round, dock launch, or swarm
 * SSE frame loads the bundle once and replays/hydrates seamlessly in place. */
const _SW_RECONCILE_FAST_MS = 2500;
let _swarmLoaded = false;
let _swarmLoadPromise = null;
let _swarmPendingSeq = 0;
const _swarmPendingPanels = new Map();
const _swarmPendingFrames = [];

function _swarmPresentationRoundKey(round, index) {
  return String(
    round?.toolCallId || round?._swarmKey || round?._swarmRunId || round?.taskId
    || (round?.roundNum != null ? `rn:${round.roundNum}` : `idx:${index}`),
  );
}

function _hydratePendingSwarmPanels() {
  if (typeof document === 'undefined') {
    _swarmPendingPanels.clear();
    return;
  }
  const nodes = document.querySelectorAll('[data-swarm-pending]');
  for (const el of nodes) {
    const id = el.getAttribute('data-swarm-pending');
    const entry = id ? _swarmPendingPanels.get(id) : null;
    if (!entry) continue;
    _swarmPendingPanels.delete(id);
    const html = runtimeScope._buildSwarmPanelHTML?.(entry.round, entry.allRounds, entry.inspectorAnchorHtml);
    if (!html) continue;
    const blockHost = el.closest('.conversation-block');
    const tpl = document.createElement('template');
    tpl.innerHTML = html;
    el.replaceWith(tpl.content);
    if (blockHost && '_tofuRenderedHtml' in blockHost) {
      delete blockHost._tofuRenderedHtml;
    }
  }
  _swarmPendingPanels.clear();
}

function _ensureSwarmRuntime() {
  if (_swarmLoaded) return Promise.resolve();
  if (!_swarmLoadPromise) {
    const loader = runtimeScope._loadSwarmRuntime;
    if (typeof loader !== 'function') {
      return Promise.reject(new Error('Swarm runtime loader is unavailable'));
    }
    _swarmLoadPromise = Promise.resolve(loader()).then(() => {
      _swarmLoaded = true;
      const queued = _swarmPendingFrames.splice(0, _swarmPendingFrames.length);
      for (const frame of queued) {
        if (frame.kind === 'phase') runtimeScope._handleSwarmPhase?.(frame.ev, frame.c);
        else runtimeScope._handleSwarmAgent?.(frame.ev, frame.c);
      }
      _hydratePendingSwarmPanels();
      runtimeScope._refreshSwarmDock?.();
    }, (error) => {
      _swarmLoadPromise = null;
      throw error;
    });
  }
  return _swarmLoadPromise;
}

function _buildSwarmPanelHTML(round, allRounds, inspectorAnchorHtml) {
  if (_swarmLoaded && typeof runtimeScope._buildSwarmPanelHTML === 'function') {
    return runtimeScope._buildSwarmPanelHTML(round, allRounds, inspectorAnchorHtml);
  }
  const id = String(++_swarmPendingSeq);
  _swarmPendingPanels.set(id, { round, allRounds, inspectorAnchorHtml });
  void _ensureSwarmRuntime().catch(() => undefined);
  return `<div class="sw-panel sw-panel-pending" data-swarm-pending="${id}"></div>`;
}

function _recoverSwarmAgents(round, allRounds) {
  if (_swarmLoaded && typeof runtimeScope._recoverSwarmAgents === 'function') {
    return runtimeScope._recoverSwarmAgents(round, allRounds);
  }
  void _ensureSwarmRuntime().catch(() => undefined);
  return [];
}

function _handleSwarmPhase(ev, c) {
  if (_swarmLoaded && typeof runtimeScope._handleSwarmPhase === 'function') {
    return runtimeScope._handleSwarmPhase(ev, c);
  }
  _swarmPendingFrames.push({ kind: 'phase', ev, c });
  void _ensureSwarmRuntime().catch(() => undefined);
}

function _handleSwarmAgent(ev, c) {
  if (_swarmLoaded && typeof runtimeScope._handleSwarmAgent === 'function') {
    return runtimeScope._handleSwarmAgent(ev, c);
  }
  _swarmPendingFrames.push({ kind: 'agent', ev, c });
  void _ensureSwarmRuntime().catch(() => undefined);
}

function _swDemandReconciliation(delayMs) {
  if (_swarmLoaded && typeof runtimeScope._swDemandReconciliation === 'function') {
    return runtimeScope._swDemandReconciliation(delayMs);
  }
  void _ensureSwarmRuntime().then(() => {
    runtimeScope._swDemandReconciliation?.(delayMs);
  }).catch(() => undefined);
}

function _swarmToggleClass(el, selector, cls) {
  if (_swarmLoaded && typeof runtimeScope._swarmToggleClass === 'function') {
    return runtimeScope._swarmToggleClass(el, selector, cls);
  }
  void _ensureSwarmRuntime().then(() => {
    runtimeScope._swarmToggleClass?.(el, selector, cls);
  }).catch(() => undefined);
}

async function _swarmCopyAgentId(el, evt) {
  await _ensureSwarmRuntime();
  return runtimeScope._swarmCopyAgentId?.(el, evt);
}
/* ===== migrated source: ui/send_button.js ===== */
/* Composer send/stop control derived from authoritative turn state. */
function _activeConversationAttemptIds(conv) {
  return conv
    ? [...(runtimeScope.ConversationTurnRead?.activeAttemptIds?.(conv) || [])]
    : [];
}

function _stopTranslation(conv) {
  Api.chat.abortConv(conv.id).catch((error) =>
    console.warn('[stop] translation abort marker failed:', error));
  conv._translateAborted = true;
  conv._translating = false;
  const controller = conv._translateAbortCtrl;
  conv._translateAbortCtrl = null;
  // Send-time translation runs inside the generation-start lease. Ending it
  // ends that startup too; a live startup Stop would invite repeat clicks that
  // each re-send the conversation abort while the send recovers.
  if (controller && controller === conv._genStartCtrl) {
    conv._genStartStop = controller;
    conv._genStartCtrl = null;
  }
  controller?.abort();
  updateSendButton();
  renderConversationList();
}

function _stopGenerationStartup(conv) {
  Api.chat.abortConv(conv.id).catch((error) =>
    console.warn('[stop] startup abort marker failed:', error));
  const controller = conv._genStartCtrl;
  conv._genStartStop = controller;
  conv._genStartCtrl = null;
  controller?.abort();
  updateSendButton();
  renderConversationList();
}

function updateSendButton() {
  const conv = getActiveConv();
  const translating = Boolean(conv?._translating);
  const startupConnecting = Boolean(conv?._genStartCtrl);
  const turnBusy = Boolean(conv && convIsBusy(conv));
  // A stopped startup still awaits its submission's answer; show it stopping.
  const turnStore = runtimeScope.ConversationTurnStore;
  const attemptStop = conv && turnStore?.attemptStopState?.(conv);
  const stop = () => {
    if (!conv || conv._genStartStop) return;
    if (translating) {
      _stopTranslation(conv);
      return;
    }
    if (startupConnecting) {
      _stopGenerationStartup(conv);
      return;
    }
    turnStore?.stopActiveAttempts?.(conv);
  };
  const state = updateComposerSendControls({
    document,
    sendBlocked: isBootSendBlocked(),
    blockedLabel: t('boot.sendPaused'),
    translating,
    startupConnecting,
    turnBusy,
    stopping: Boolean(conv?._genStartStop || attemptStop),
    hasAttachmentDraft: pendingImages.length > 0
      || (typeof pendingPdfTexts !== 'undefined' && pendingPdfTexts.length > 0)
      || (typeof pendingVideos !== 'undefined' && pendingVideos.length > 0),
    queueCount: conv ? _dispatchableQueueCount(conv.id) : 0,
    labels: {
      send: t('orch.ai.send'),
      sendTitle: t('paper.send'),
      stop: t('branch.stopGen'),
      stopping: t('stop.stopping'),
      stopRefresh: !conv?._genStartStop && attemptStop === 'refresh' ? t('projectCoordination.refresh') : undefined,
    },
    onSend: sendMessage,
    onStop: stop,
    requestRefresh: updateSendButton,
  });
  if (typeof _setAgentModeLocked === 'function') _setAgentModeLocked(state.busy);
}
/* ===== migrated source: ui/stream_lifecycle.js ===== */
/* ═══════════════════════════════════════════════════════════════
   ui/stream_lifecycle.js — post-Turn orchestration side effects

   Downstream helpers: request a Surface refresh, translate Human-Guidance
   responses, and refresh the context gauge after a Turn settles.

   These are downstream lifecycle callers. Turn content is always painted by
   ConversationSurface; this module retains only orchestration side effects.

   Concatenated through the runtime manifest; it never owns conversation DOM.
   ═══════════════════════════════════════════════════════════════ */

function showStreamingUIForConv(convId, opts) {
  const conv = conversations.find((item) => item.id === convId);
  if (!conv || convId !== activeConvId) return;
  runtimeScope.requestAuthoritativeConversationRender(
    convId, { force: Boolean(opts?.forceRebuild), forceScroll: false },
  );
  updateSendButton();
}
function _retriggerHgTranslations(convId) {
  const conv = conversations.find(c => c.id === convId);
  if (!conv) return;
  const _hgAutoTrans = convAutoTranslate(conv);
  if (!_hgAutoTrans) return;
  const assistantTurn = runtimeScope.ConversationTurnRead?.latest?.(
    conv,
    (turn) => turn.actor === 'assistant'
      && Array.isArray(turn.projection?.toolRounds),
  );
  for (const r of assistantTurn?.projection?.toolRounds || []) {
    const presentation = humanGuidancePresentation.read(
      convId, r.guidanceId || '',
    );
    if (r.status === 'awaiting_human' && r.guidanceQuestion
        && !presentation?.translatedQuestion && !presentation?.translating) {
      console.log(`[HG-Translate] Re-triggering translation for guidance=${r.guidanceId} after reconnect`);
      _autoTranslateHumanGuidance(convId, r.roundNum, r.guidanceQuestion, r.guidanceType || 'free_text', r.guidanceOptions || []);
    }
  }
}

/**
 * Auto-translate Human Guidance question & options (EN→CN).
 * Called when a `human_guidance_request` SSE event arrives and conv.autoTranslate is ON.
 * Translates asynchronously; re-renders the HG card when translation completes.
 */
function _findHumanGuidanceRound(conv, roundNum, guidanceId) {
  const turn = runtimeScope.ConversationTurnRead?.latest?.(
    conv,
    (candidate) => candidate.actor === 'assistant'
      && Array.isArray(candidate.projection?.toolRounds)
      && candidate.projection.toolRounds.some((round) => (
        guidanceId ? round.guidanceId === guidanceId : round.roundNum === roundNum
      )),
  );
  return turn?.projection?.toolRounds?.find((round) => (
    guidanceId ? round.guidanceId === guidanceId : round.roundNum === roundNum
  )) || null;
}

async function _autoTranslateHumanGuidance(convId, roundNum, question, responseType, options) {
  const conv = conversations.find(c => c.id === convId);
  if (!conv) return;
  const round = _findHumanGuidanceRound(conv, roundNum, '');
  if (!round || round.status !== 'awaiting_human') return;
  const guidanceId = String(round.guidanceId || '');
  if (!guidanceId) return;

  // Mark as translating (shows spinner in the card)
  humanGuidancePresentation.patch(
    convId, guidanceId, { translating: true },
  );

  // ── Build a single translation batch: question + all option labels + descriptions ──
  // Concatenate all texts with a separator to make a single API call (cheaper & faster)
  const SEP = '\n‖‖‖\n'; // unique separator unlikely to appear in content
  const parts = [question];
  /* Defensive: ensure `options` is an array before iterating. Some
   *   upstream callers (e.g. legacy persisted rounds) can pass null,
   *   a JSON string, or an object. */
  let _optsArr = options;
  if (typeof _optsArr === 'string') {
    try { _optsArr = JSON.parse(_optsArr); }
    catch (_e) { _optsArr = []; }
  }
  if (!Array.isArray(_optsArr)) _optsArr = [];
  if (responseType === 'choice' && _optsArr.length > 0) {
    for (const opt of _optsArr) {
      parts.push((opt && opt.label) || '');
      parts.push((opt && opt.description) || '');
    }
  }
  const batchText = parts.join(SEP);

  try {
    console.log(`[HG-Translate] Starting EN→CN translation for guidance=${round.guidanceId}, parts=${parts.length}`);
    const translated = await _callTranslateAPI(batchText, 'Chinese', 'English');
    // Split back by separator
    const translatedParts = translated.split(/\n?‖‖‖\n?/);

    // Re-find the authoritative round (it may have settled during the request).
    const conv2 = conversations.find(c => c.id === convId);
    if (!conv2) return;
    const round2 = _findHumanGuidanceRound(conv2, roundNum, guidanceId);
    if (!round2 || round2.status !== 'awaiting_human') return;

    const translatedQuestion = translatedParts[0] || question;
    const translatedOptions = [];
    if (responseType === 'choice' && Array.isArray(_optsArr)
        && translatedParts.length > 1) {
      for (let i = 0; i < _optsArr.length; i++) {
        const labelIdx = 1 + i * 2;
        const descIdx = 2 + i * 2;
        translatedOptions.push({
          ...(translatedParts[labelIdx]
            ? { label: translatedParts[labelIdx] } : {}),
          ...(translatedParts[descIdx] && _optsArr[i]?.description
            ? { description: translatedParts[descIdx] } : {}),
        });
      }
    }
    humanGuidancePresentation.patch(convId, guidanceId, {
      translating: false,
      translatedQuestion,
      translatedOptions,
    });

    console.log(`[HG-Translate] ✓ Translation done for guidance=${guidanceId}, ` +
      `question: ${question.length}→${translatedQuestion.length} chars`);
  } catch (e) {
    console.warn(`[HG-Translate] Translation failed: ${e.message} — showing original`);
    humanGuidancePresentation.patch(
      convId, guidanceId, { translating: false },
    );
  }
}

/* Projection repaint is the per-round refresh point for the context gauge;
 * the updater is frame-coalesced and skips unchanged writes. */
function _cvRefreshContextGauge() {
  if (typeof runtimeScope !== 'undefined'
      && typeof runtimeScope.updateContextBar === 'function') {
    runtimeScope.updateContextBar();
  }
}
/* ===== migrated source: translation_proxy.js ===== */
/* Demand-loaded proxy for async conversation translation (`translation-runtime.generated.js`).
 * Keeps idle/non-translated conversations from downloading the 15.6 KiB translation
 * polling and projection adapter on first screen while preserving every sync/async seam. */

const _UILANG_TO_TARGET_PROXY = {
  zh: 'Chinese', 'zh-cn': 'Chinese', 'zh-tw': 'Chinese',
  en: 'English', ja: 'Japanese', ko: 'Korean',
  fr: 'French', de: 'German', es: 'Spanish', ru: 'Russian',
};

function _uiTranslateTarget() {
  const language = (typeof _i18nLang !== 'undefined' && _i18nLang)
    ? String(_i18nLang).toLowerCase() : 'zh';
  return _UILANG_TO_TARGET_PROXY[language] || 'Chinese';
}

let _translationLoadPromise = null;
let _translationLoaded = false;

function _ensureTranslationRuntime() {
  if (_translationLoaded) return Promise.resolve();
  if (!_translationLoadPromise) {
    const loader = runtimeScope._loadTranslationRuntime;
    if (typeof loader !== 'function') {
      return Promise.reject(new Error('Translation runtime loader is unavailable'));
    }
    _translationLoadPromise = Promise.resolve(loader()).then(() => {
      _translationLoaded = true;
    }, (error) => {
      _translationLoadPromise = null;
      throw error;
    });
  }
  return _translationLoadPromise;
}

async function _isAlreadyInTarget(text, targetLanguage) {
  if (!text || typeof text !== 'string' || text.replace(/\s+/g, '').length < 8) return false;
  await _ensureTranslationRuntime();
  return runtimeScope._isAlreadyInTarget(text, targetLanguage);
}

async function _callTranslateAPI(text, targetLang, sourceLang) {
  await _ensureTranslationRuntime();
  return runtimeScope._callTranslateAPI(text, targetLang, sourceLang);
}

async function _runManualTurnTranslation(conv, turnId, sourceText) {
  if (!conv || !turnId || !String(sourceText || '').trim()) return;
  await _ensureTranslationRuntime();
  return runtimeScope._runManualTurnTranslation(conv, turnId, sourceText);
}

async function _resumePendingTranslations(convId) {
  const conv = conversations.find((item) => item?.id === convId);
  if (!conv) return;
  const hasActiveAttempts = Boolean(
    runtimeScope.ConversationTurnRead?.activeAttemptIds?.(convId)?.length,
  );
  if (!_translationLoaded && !hasActiveAttempts) return;
  await _ensureTranslationRuntime();
  return runtimeScope._resumePendingTranslations(convId);
}

if (typeof pushSubscribe === 'function') {
  pushSubscribe('translate', '*', (frame) => {
    if (!frame?.convId || !frame.turnId || runtimeScope.__translatePushWired) return;
    void _ensureTranslationRuntime().then(() => {
      return runtimeScope._handleTranslatePushFrame?.(frame);
    }).catch((error) => {
      console.debug('[Translate] lazy push load failed:', error?.message || error);
    });
  });
}
/* ===== migrated source: upload_proxy.js ===== */
/* Demand-loaded proxy for file upload, image shrink, PDF/VLM, archive, and video
 * pipelines (`upload-runtime.generated.js`, ~55 KiB). Ordinary text chats and
 * fresh boots with no pending VLM session pay zero chunk download cost. */

var pendingPdfTexts = [];
var pendingVideos = [];
var _DOC_EXTS = new Set([
  '.docx', '.doc', '.pptx', '.ppt', '.xlsx', '.xls',
  '.txt', '.md', '.markdown', '.csv', '.tsv',
  '.json', '.jsonl', '.xml', '.html', '.htm',
  '.log', '.yaml', '.yml', '.toml', '.ini', '.cfg',
  '.rst', '.tex', '.bib', '.srt', '.vtt',
  '.py', '.js', '.ts', '.java', '.c', '.cpp', '.h', '.hpp',
  '.go', '.rs', '.rb', '.php', '.sh', '.bash', '.zsh',
  '.css', '.scss', '.less', '.sql', '.r', '.m', '.swift',
]);
var _ARCHIVE_EXTS_PROXY = new Set([
  '.zip', '.tar', '.tgz', '.tbz2', '.txz', '.gz', '.bz2', '.xz',
]);

function _getFileExt(name) {
  const s = String(name || '');
  const i = s.lastIndexOf('.');
  return i >= 0 ? s.slice(i).toLowerCase() : '';
}

function _isArchiveFile(f) {
  const mt = (f?.type || '').toLowerCase();
  if (mt === 'application/zip' || mt === 'application/x-zip-compressed'
      || mt === 'application/x-tar' || mt === 'application/gzip'
      || mt === 'application/x-gzip' || mt === 'application/x-bzip2'
      || mt === 'application/x-xz') return true;
  const n = (f?.name || '').toLowerCase();
  return _ARCHIVE_EXTS_PROXY.has(_getFileExt(n)) || n.endsWith('.tar.gz')
    || n.endsWith('.tar.bz2') || n.endsWith('.tar.xz');
}

let _uploadLoadPromise = null;
let _uploadLoaded = false;

function _ensureUploadRuntime() {
  if (_uploadLoaded) return Promise.resolve();
  if (!_uploadLoadPromise) {
    const loader = runtimeScope._loadUploadRuntime;
    if (typeof loader !== 'function') {
      return Promise.reject(new Error('Upload runtime loader is unavailable'));
    }
    _uploadLoadPromise = Promise.resolve(loader()).then(() => {
      _uploadLoaded = true;
    }, (error) => {
      _uploadLoadPromise = null;
      throw error;
    });
  }
  return _uploadLoadPromise;
}

function _vlmSaveState() {
  if (_uploadLoaded) return runtimeScope._vlmSaveState?.();
  if (pendingPdfTexts.length === 0) _vlmClearState();
}

function _vlmClearState() {
  if (_uploadLoaded) return runtimeScope._vlmClearState?.();
  try { sessionStorage.removeItem('tofu_vlm_pending'); } catch (_e) { /* ignore */ }
}

async function _vlmRestoreState() {
  let hasSaved = false;
  try {
    const raw = sessionStorage.getItem('tofu_vlm_pending')
      || sessionStorage.getItem('chatui_vlm_pending');
    hasSaved = Boolean(raw && raw !== '[]');
  } catch (_e) { hasSaved = false; }
  if (!hasSaved && !_uploadLoaded) return;
  await _ensureUploadRuntime();
  return runtimeScope._vlmRestoreState?.();
}

function renderImagePreviews() {
  if (_uploadLoaded) return runtimeScope.renderImagePreviews?.();
  if (pendingImages.length === 0 && pendingPdfTexts.length === 0 && pendingVideos.length === 0) {
    const c = document.getElementById('imagePreviews');
    if (c) c.innerHTML = '';
    return;
  }
  void _ensureUploadRuntime().then(() => runtimeScope.renderImagePreviews?.());
}

async function _waitForImageProcessing() {
  if (!_uploadLoaded && pendingImages.length === 0) return;
  await _ensureUploadRuntime();
  return runtimeScope._waitForImageProcessing?.();
}

async function _waitForPendingArchives() {
  if (!_uploadLoaded && !pendingPdfTexts.some((e) => e?._archive)) return;
  await _ensureUploadRuntime();
  return runtimeScope._waitForPendingArchives?.();
}

async function _waitForPendingVideos() {
  if (!_uploadLoaded && pendingVideos.length === 0) return;
  await _ensureUploadRuntime();
  return runtimeScope._waitForPendingVideos?.();
}

function _archivePayloadForSend(archive) {
  if (_uploadLoaded && typeof runtimeScope._archivePayloadForSend === 'function') {
    return runtimeScope._archivePayloadForSend(archive);
  }
  return archive;
}

function _documentPayloadForSend(entry) {
  if (_uploadLoaded && typeof runtimeScope._documentPayloadForSend === 'function') {
    return runtimeScope._documentPayloadForSend(entry);
  }
  return entry;
}

function _videoPayloadForSend(entry) {
  if (_uploadLoaded && typeof runtimeScope._videoPayloadForSend === 'function') {
    return runtimeScope._videoPayloadForSend(entry);
  }
  return entry;
}

async function handleFileUpload(e) {
  const input = e?.target;
  const files = input?.files ? Array.from(input.files) : [];
  if (input) input.value = '';
  if (!files.length) return;
  await _ensureUploadRuntime();
  return runtimeScope.handleFileUpload?.({ target: { files, value: '' } });
}

async function _handleImageDrop(file) {
  await _ensureUploadRuntime();
  return runtimeScope._handleImageDrop?.(file);
}

async function handlePDFUpload(file) {
  await _ensureUploadRuntime();
  return runtimeScope.handlePDFUpload?.(file);
}

async function handleArchiveUpload(file) {
  await _ensureUploadRuntime();
  return runtimeScope.handleArchiveUpload?.(file);
}

async function handleDocUpload(file) {
  await _ensureUploadRuntime();
  return runtimeScope.handleDocUpload?.(file);
}

async function _routeComposerFile(file) {
  await _ensureUploadRuntime();
  return runtimeScope._routeComposerFile?.(file);
}

async function processImageFile(file) {
  await _ensureUploadRuntime();
  return runtimeScope.processImageFile?.(file);
}

async function _ensureOwnedImageAttachment(image, signal) {
  if (image.attachmentId) return { kind: 'image', attachmentId: image.attachmentId };
  await _ensureUploadRuntime();
  return runtimeScope._ensureOwnedImageAttachment(image, signal);
}

async function openVideoUrl(url) {
  await _ensureUploadRuntime();
  return runtimeScope.openVideoUrl?.(url);
}

async function removeImage(i) {
  if (_uploadLoaded) return runtimeScope.removeImage?.(i);
  pendingImages.splice(i, 1);
  renderImagePreviews();
}

async function removePdfText(i) {
  if (_uploadLoaded) return runtimeScope.removePdfText?.(i);
  pendingPdfTexts.splice(i, 1);
  renderImagePreviews();
}

async function removeVideo(i) {
  if (_uploadLoaded) return runtimeScope.removeVideo?.(i);
  pendingVideos.splice(i, 1);
  renderImagePreviews();
}

runtimeScope._vlmParseEntry = async function (...args) {
  await _ensureUploadRuntime();
  return runtimeScope._vlmParseEntry?.(...args);
};

async function previewPendingImage(i) {
  await _ensureUploadRuntime();
  return runtimeScope.previewPendingImage?.(i);
}

async function previewPendingPdfText(i) {
  await _ensureUploadRuntime();
  return runtimeScope.previewPendingPdfText?.(i);
}

function openImagePreview(src) {
  if (!src) return;
  if (_uploadLoaded && typeof runtimeScope.openImagePreview === 'function') {
    return runtimeScope.openImagePreview(src);
  }
  void _ensureUploadRuntime().then(() => runtimeScope.openImagePreview?.(src));
}

function openTextPreview(title, meta, text) {
  if (_uploadLoaded && typeof runtimeScope.openTextPreview === 'function') {
    return runtimeScope.openTextPreview(title, meta, text);
  }
  void _ensureUploadRuntime().then(() => runtimeScope.openTextPreview?.(title, meta, text));
}

function closePreview() {
  if (_uploadLoaded && typeof runtimeScope.closePreview === 'function') {
    return runtimeScope.closePreview();
  }
}
/* ===== migrated source: voice.js ===== */
/* Demand-loaded voice boot/action bridge. Behavior and disposal live in
 * `features/voice-input.ts` and `features/voice/audio-capabilities.ts`, kept
 * off the first-paint startup bundle and loaded post-boot / on click. */
let _voiceModule = null;
let _voiceModulePromise = null;
let _voiceDestroyed = false;
let _voiceDeferred = false;
let _pendingAudioRoutingRevision = null;

function _ensureVoiceModule() {
  if (_voiceDestroyed) return Promise.resolve(null);
  if (_voiceModule) return Promise.resolve(_voiceModule);
  if (!_voiceModulePromise) {
    _voiceModulePromise = Promise.all([
      loadLazyFeature('voiceInput', () => import('../features/voice-input')),
      import('../features/voice/audio-capabilities'),
    ]).then(([voiceMod, audioMod]) => {
      if (_voiceDestroyed) return null;
      _voiceModule = { voice: voiceMod, audio: audioMod };
      if (_pendingAudioRoutingRevision !== null) {
        const rev = _pendingAudioRoutingRevision;
        _pendingAudioRoutingRevision = null;
        void audioMod.audioCapabilities.routingAccepted(rev);
      }
      return _voiceModule;
    }).catch((error) => {
      _voiceModulePromise = null;
      console.warn('[Voice] lazy load failed:', error);
      return null;
    });
  }
  return _voiceModulePromise;
}

runtimeScope.initVoiceInput = () => {
  if (_voiceDestroyed) return;
  if (typeof _worldHidesClassicChrome === 'function' && _worldHidesClassicChrome()) {
    _voiceDeferred = true;
    return;
  }
  _voiceDeferred = false;
  const run = () => {
    if (_voiceDestroyed) return;
    if (typeof _worldHidesClassicChrome === 'function' && _worldHidesClassicChrome()) {
      _voiceDeferred = true;
      return;
    }
    // Wait for initial bootstrap/model-routing settlement so applyRouting's
    // _audioCapabilitiesRoutingAccepted(rev) coalesces into the single initial
    // /api/v4/audio/capabilities read instead of triggering a second fetch.
    const settleRouting = runtimeScope._initialModelRoutingPromise
      || runtimeScope._workspaceBootstrapPromise
      || Promise.resolve();
    void Promise.resolve(settleRouting).catch(() => null).then(() => {
      if (_voiceDestroyed) return null;
      if (typeof _worldHidesClassicChrome === 'function' && _worldHidesClassicChrome()) {
        _voiceDeferred = true;
        return null;
      }
      return _ensureVoiceModule();
    }).then((bundle) => {
      if (!_voiceDestroyed) bundle?.voice?.initVoiceInput?.();
    });
  };
  if (typeof window !== 'undefined' && typeof window.requestIdleCallback === 'function') {
    window.requestIdleCallback(run, { timeout: 2500 });
  } else {
    setTimeout(run, 600);
  }
};
runtimeScope.flushDeferredVoice = () => {
  if (_voiceDeferred && !_voiceDestroyed
      && !(typeof _worldHidesClassicChrome === 'function' && _worldHidesClassicChrome())) {
    runtimeScope.initVoiceInput();
  }
};
runtimeScope.toggleVoiceInput = () => {
  void _ensureVoiceModule().then((bundle) => {
    if (_voiceDestroyed || !bundle) return;
    bundle.voice.initVoiceInput();
    bundle.voice.toggleVoiceInput();
  });
};
runtimeScope._audioCapabilitiesRoutingAccepted = (revision) => {
  if (_voiceModule) {
    void _voiceModule.audio.audioCapabilities.routingAccepted(revision);
    return;
  }
  _pendingAudioRoutingRevision = revision;
};
retainedCompositionLifecycle.add(() => {
  _voiceDestroyed = true;
  _voiceModule?.voice?.destroyVoiceInput?.();
});
/* ===== migrated source: project_state.js ===== */
/* project_state.js — the project STATE subset (CORE bundle), split out of
 * project.js 2026-08-01 (Epic-E  sub-7).
 *
 * Stays in core because these are called from boot / first-paint / SSE paths:
 * main.js:1354-1355 (loadProjectStatus + _updateAutoApplyUI at boot, BARE),
 * sse_handlers_tool.js:177 + sse_handlers_misc.js:389 (_applyProjectData on
 * project SSE events, BARE), main_conv_lifecycle.js (_restoreConvProject on
 * conversation switch), main.js:588 + presence.js +
 * project-brain*.js (_saveConvProjectPath / _getConvProjectPath), and the
 * always-visible project-bar render+interact cluster (_updateProjectUI /
 * toggleProjectBarReadOnly / toggleAutoApply / clearProject).
 *
 * The demand-loaded sibling project.js owns the workspace modal, browser,
 * and folder-drop UI. Coding approvals/stdin/apply-code remain in the small
 * retained execution-interactions.js section. Core state is exposed to the
 * modal through an explicit live port; reverse cleanup uses an optional owner
 * object and never loads the modal merely because a project was cleared.
 */

function toggleAutoApply() {
  autoApplyWrites = !autoApplyWrites;
  _updateAutoApplyUI();
  /* Per-conversation override (2026-08-21 policy: default Auto; Manual only
   * when the user explicitly switches THIS conversation). Stamp the conv and
   * persist through the standard conversation-settings seam (local capture +
   * debounced
   * server PATCH), so the choice survives reloads and conv switches. */
  const conv = getActiveConv();
  if (conv) {
    conv.autoApply = autoApplyWrites;
    captureActiveConversationSettings();
  }
  debugLog(
    "Write mode: " +
      (autoApplyWrites ? "Auto (no confirmation)" : "Manual (confirm each)"),
    "success",
  );
}

function _updateAutoApplyUI() {
  const btn = document.getElementById("autoApplyToggle");
  if (!btn) return;
  btn.classList.toggle("auto-mode", autoApplyWrites);
  btn.querySelector(".autoapply-label").textContent = t(autoApplyWrites
    ? 'conversationBar.auto' : 'conversationBar.manual');
  btn.title = t(autoApplyWrites ? 'conversationBar.autoHint' : 'conversationBar.manualHint');
  btn.setAttribute('aria-label', btn.title);
  btn.setAttribute('aria-pressed', String(autoApplyWrites));
}

// Per-conversation project path helpers

function _saveConvProjectPath(path, extraPaths, readOnlyPaths) {
  _conversationProjectController.begin();
  const conv = getActiveConv();

  if (!conv) {
    _conversationProjectController.chooseDraft({
      projectPath: path || '', projectPaths: path ? [path, ...(extraPaths || [])] : [],
      readOnlyPaths: readOnlyPaths || [],
    });
    return;
  }
  if (conv) {
    conv.projectPath = path || "";
    // Persist ALL project paths (primary + extras) so they survive conversation switches
    conv.projectPaths = [];
    if (path) conv.projectPaths.push(path);
    if (Array.isArray(extraPaths)) {
      for (const ep of extraPaths) {
        if (ep && !conv.projectPaths.includes(ep)) conv.projectPaths.push(ep);
      }
    }
    // Persist the read-only subset (parallel list, mirrors backend model).
    //   Only keep entries that are actually among the configured paths.
    if (Array.isArray(readOnlyPaths)) {
      conv.readOnlyPaths = readOnlyPaths.filter(p => p && conv.projectPaths.includes(p));
    } else {
      conv.readOnlyPaths = [];
    }
    noteConversationProjectChoice(conv);
    reconcileConversationCatalogMetadata(conv.id);
    persistConversationSettings(conv);
  }
  _restoreConvProject(conv);
}

function _getConvProjectPath(conv) {
  return (conv && conv.projectPath) || "";
}

// Turn reconciliation requests a background refresh independently of whether
// the Project workspace presenter has ever been opened.
async function rescanProject() {
  if (!projectState.active) return;
  try {
    const resp = await Api.project.rescan();
    const data = resp ? await resp.json().catch(() => ({})) : {};
    if (resp && resp.ok) {
      _applyProjectData(data);
      debugLog("Project refreshed", "success");
    }
  } catch (e) {
    debugLog("Rescan failed: " + e.message, "warn");
  }
}



// Temporary retained adapter; delete when project presentation moves to TypeScript.
function _hasProjectComposerDraft() {
  // Cleanup suggestions are derived from a past paste, not sendable draft
  // content. A late suggestion can outlive an emptied textarea; counting it
  // independently blocks both model and project restoration on navigation.
  return !!(document.getElementById('userInput')?.value.trim()
    || pendingImages.length || pendingPdfTexts.length
    || (typeof pendingVideos !== 'undefined' && pendingVideos.length));
}
const _conversationProjectController = createConversationProjectController({
  activeId: () => activeConvId,
  exists: id => conversations.some(conv => conv && conv.id === id),
  apply: data => {
    if (projectState && typeof projectState === 'object'
        && data && typeof data === 'object' && data !== projectState) {
      for (const k of Object.keys(projectState)) {
        if (!Object.prototype.hasOwnProperty.call(data, k)) delete projectState[k];
      }
      Object.assign(projectState, data);
    } else {
      projectState = data;
    }
    _updateProjectUI();
  },
});
function _restoreConvProject(conv, eligible) {
  const restored = _conversationProjectController.restore(conv, eligible);
  _enrichConvProjectContext(conv, eligible);
  return restored;
}

/* Conversations restored from SAVED settings carry no server-measured context:
 * the scoped root registry is an ephemeral cache that stays cold until a turn
 * registers roots. Everything the turn rail shows beyond the saved paths —
 * the checked-out git branch above all — is measured from the root itself, so
 * read it once per restore. This is ENRICHMENT ONLY: the result never selects
 * or appends a root (`applyProjectGitState` writes branch fields and nothing
 * else), and a response that lands after the user switched away is dropped. */
function _enrichConvProjectContext(conv, eligible) {
  const id = conv && conv.id;
  if (!id || activeConvId !== id || !conversations.some(x => x && x.id === id)
      || (eligible && !eligible())) return;
  const primaryPath = typeof _getConvProjectPath === 'function' ? _getConvProjectPath(conv) : (conv.projectPath || '');
  const extraPaths = typeof _getConvExtraProjectPaths === 'function' ? _getConvExtraProjectPaths(conv) : (conv.extraProjectPaths || []);
  const pathsKey = JSON.stringify([primaryPath, extraPaths]);
  const last = _enrichConvProjectContext._last;
  if (eligible && last && last.eligible === eligible && last.id === id && last.pathsKey === pathsKey) {
    return;
  }
  _enrichConvProjectContext._last = { eligible, id, pathsKey };
  const current = _conversationProjectController.beginEnrichment();
  const stillCurrent = () => current() && activeConvId === id
    && conversations.some(x => x && x.id === id)
    && (!eligible || eligible());
  Promise.resolve(Api.project.status(id))
    .then((data) => {
      if (!data || !stillCurrent()) return;
      if (typeof runtimeScope.applyProjectGitState === 'function'
          && (Object.prototype.hasOwnProperty.call(data, 'gitBranch')
              || Object.prototype.hasOwnProperty.call(data, 'gitBranches'))) {
        runtimeScope.applyProjectGitState(data);
      }
    })
    .catch(() => { /* branch context is optional enrichment */ });
}


let _projectBarFolders = [];

let _projectContextView = null;

async function clearProject() {
  // Detach this conversation locally; do not clear another worker's registry.
  _saveConvProjectPath("");
  const clearedProjectState = {
    active: false, path: "", fileCount: 0, dirCount: 0, totalSize: 0,
    languages: {}, scanning: false, scanProgress: "", scanDetail: "",
    scannedAt: 0, extraRoots: [], readOnly: false,
  };
  if (projectState && typeof projectState === 'object') {
    for (const k of Object.keys(projectState)) {
      if (!Object.prototype.hasOwnProperty.call(clearedProjectState, k)) delete projectState[k];
    }
    Object.assign(projectState, clearedProjectState);
  } else {
    projectState = clearedProjectState;
  }
  _updateProjectUI();
  const projectModalPresentation = runtimeScope.ProjectModalPresentation;
  if (projectModalPresentation
      && typeof projectModalPresentation.resetAfterProjectClear === 'function') {
    projectModalPresentation.resetAfterProjectClear();
  }
  // Repaint the optional attachment action; all chat capabilities remain available.
  if (typeof onProjectCleared === 'function') onProjectCleared();
  debugLog("Project cleared", "success");
}

function _applyProjectData(data) {
  // Unscoped server/SSE status is enrichment only, not workspace authority.
  if (!projectStatusMatchesWorkspace(data, projectState)) return;
  const nextProjectState = {
    ...projectState,
    active: true,
    path: data.path || projectState.path,
    fileCount: data.fileCount ?? projectState.fileCount,
    dirCount: data.dirCount ?? projectState.dirCount,
    totalSize: data.totalSize ?? projectState.totalSize,
    languages: data.languages || projectState.languages,
    scanning: data.scanning ?? false,
    scanProgress: data.scanProgress || "",
    scanDetail: data.scanDetail || "",
    scannedAt: data.scannedAt ?? projectState.scannedAt,
  };
  if (projectState && typeof projectState === 'object') {
    for (const k of Object.keys(projectState)) {
      if (!Object.prototype.hasOwnProperty.call(nextProjectState, k)) delete projectState[k];
    }
    Object.assign(projectState, nextProjectState);
  } else {
    projectState = nextProjectState;
  }
  // Merge in extra roots — backend always sends extraRoots[] in get_state()
  if (Array.isArray(data.extraRoots)) {
    projectState.extraRoots = projectState.extraRoots.map((root, index) => ({
      ...data.extraRoots[index], ...root,
    }));
  }
  // Primary root read-only flag (backend sends `readOnly` in get_state()).
  // Read-only policy also belongs to conversation settings, not global status.
  // Cross-DC indicator from backend
  if (data.crossDC) {
    projectState.crossDC = data.crossDC;
  } else {
    projectState.crossDC = null;
  }
  /* Git branch context — the backend now probes each root's checked-out
   * branch (gitBranch / gitBranches). Hand it to the info-rail's live
   * branch state FIRST (it owns the per-turn rail re-render + the
   * branch-switch signal), then repaint the project bar. A mid-run
   * `git checkout` surfaces here via the turn-reconciliation rescan that
   * re-fetches project status. */
  if (typeof runtimeScope.applyProjectGitState === 'function'
      && (Object.prototype.hasOwnProperty.call(data, 'gitBranch')
          || Object.prototype.hasOwnProperty.call(data, 'gitBranches'))) {
    runtimeScope.applyProjectGitState(data);
  }
  _updateProjectUI();
}

function _updateProjectUI() {
  /* Every projectState mutation funnels through here to repaint the
   *   project bar — attach / clear / rollback / restore / remote-state —
   *   with the state already final. So this is THE seam that re-resolves
   *   the Project-Brain surfaces (collab bar + an open Brain panel), which
   *   key on getActiveConv()/projectState: sprinkling the refresh at
   *   individual callers left the same stale-bar window on the clear and
   *   attach paths that the newChat-only fix closed. Cheap: presenceRefresh
   *   renders are fingerprint-gated and its refetch is debounced. */
  if (typeof runtimeScope.presenceRefresh === 'function') runtimeScope.presenceRefresh();
  if (typeof runtimeScope.projectBrainRefresh === 'function') runtimeScope.projectBrainRefresh();
  const bar = document.getElementById("projectBar");
  const badge = document.getElementById("projectBadge");
  const toggle = document.getElementById("projectToggle");
  badge?.classList.toggle('visible', !!projectState.active);
  toggle?.classList.toggle('active', !!projectState.active);
  if (bar && !_projectContextView) {
    _projectContextView = createProjectContext({
      bar, t,
      manage: () => runtimeScope.openProjectModal(),

      openPaper: () => { if (activeConvId) runtimeScope._paperPreviewOpen(activeConvId); },
      clear: () => { void clearProject(); },
      toggleReadOnly: index => { void toggleProjectBarReadOnly(index); },
    });
  }

  // ── Render folder badges ──
  // BUG FIX: Build badge list directly from projectState instead of
  // calling _syncFoldersFromState() which would overwrite _mpFolders.
  // _mpFolders is the user's in-progress edits in the modal — clobbering
  // it here creates a race: background poll → _updateProjectUI →
  // _syncFoldersFromState silently restores removed paths, making them
  // impossible to delete from the modal.
  const _barFolders = [];
  if (projectState.active && projectState.path) {
    _barFolders.push({ path: projectState.path, readOnly: !!projectState.readOnly });
  }
  if (projectState.active && projectState.extraRoots && projectState.extraRoots.length) {
    for (const r of projectState.extraRoots) {
      const p = typeof r === 'string' ? r : r.path;
      const ro = typeof r === 'object' ? !!r.readOnly : false;
      if (p && !_barFolders.some((b) => b.path === p)) {
        _barFolders.push({ path: p, readOnly: ro });
      }
    }
  }
  _projectBarFolders = _barFolders;
  const dc = projectState.active && projectState.crossDC;
  _projectContextView?.update({
    roots: _barFolders,
    status: dc && dc.latencyClass !== 'local'
      ? t('conversationBar.remoteStatus', { cluster: dc.cluster || '', latency: dc.latencyMs || '?' }) : '',
  });
  _updateAutoApplyUI();
}

/* Toggle a project-bar folder badge between writable and read-only in place,
   without opening the modal.  Mirrors _mpToggleReadOnly + mpApplyFolders:
   recompute the full path / read-only sets from the current projectState,
   flip the clicked root, then optimistically repaint + reconcile with the
   backend via /api/project/set_paths (the only endpoint that carries the
   read-only policy).  On failure we revert and report the error. */
/* Derive the conversation's {allPaths, roList} from an _applyProjectData-shaped
   server state object (get_state() output). The BACKEND is the single source of
   truth for the read-only policy, so we persist what it returns — never a guess. */
function _deriveConvPathsFromState(data) {
  const allPaths = [];
  const roList = [];
  if (data && data.path) {
    allPaths.push(data.path);
    if (data.readOnly) roList.push(data.path);
  }
  for (const r of (data && data.extraRoots) || []) {
    const p = typeof r === 'string' ? r : r.path;
    const ro = typeof r === 'object' && !!r.readOnly;
    if (p && !allPaths.includes(p)) {
      allPaths.push(p);
      if (ro) roList.push(p);
    }
  }
  return { allPaths, roList };
}

async function toggleProjectBarReadOnly(index, event) {
  // The badge lives inside #projectBarFolders, whose own onclick opens the
  // project modal. Stop the click here so toggling never pops the modal.
  if (event) { event.stopPropagation(); event.preventDefault(); }
  const entry = _projectBarFolders[index];
  if (!entry || !entry.path) return;

  // Rebuild the ordered path list + read-only set from current state so we
  // never drop extra roots or lose ordering (primary must stay first).
  const folders = _projectBarFolders.map((f) => f.path);
  const readOnly = new Set(_projectBarFolders.filter((f) => f.readOnly).map((f) => f.path));
  if (readOnly.has(entry.path)) readOnly.delete(entry.path);
  else readOnly.add(entry.path);
  const roList = folders.filter((p) => readOnly.has(p));

  const _prevProjectState = { ...projectState, extraRoots: (projectState.extraRoots || []).slice() };

  // Explicit user policy is conversation-owned even while validation is pending.
  _saveConvProjectPath(folders[0], folders.slice(1), roList);
  debugLog(`${entry.path} → ${readOnly.has(entry.path) ? 'read-only' : 'writable'}`, "success");

  const current = _conversationProjectController.beginMutation();

  try {
    const resp = await Api.project.setPaths(folders, roList);
    const data = resp ? await resp.json().catch(() => ({})) : {};
    if (!resp || !resp.ok) throw new Error(data.error || "Failed");
    if (!current()) return; // navigation, restore or a newer selection owns the bar
    // Single source of truth: render + persist EXACTLY what the backend returned.
    const { allPaths, roList: srvRo } = _deriveConvPathsFromState(data);
    _saveConvProjectPath(allPaths[0] || '', allPaths.slice(1), srvRo);
    _applyProjectData(data);
  } catch (e) {
    if (!current()) return; // never restore the previous conversation's roots
    const previous = _deriveConvPathsFromState(_prevProjectState);
    _saveConvProjectPath(previous.allPaths[0] || '', previous.allPaths.slice(1), previous.roList);
    debugLog(`Read-only toggle failed: ${e.message}`, "error");
  }
}


async function loadProjectStatus() {

  _updateProjectUI();
  // A status repaint is not a newer project choice: preserve the generation
  // that lets the pending authoritative hydration update this same view.
  const conv = getActiveConv();
  const current = _conversationProjectController.capture();
  return _restoreConvProject(conv, () => current() && getActiveConv() === conv);
}
/* ===== migrated source: main/conversation_turn_store.js ===== */
let _roleAvatarIcons = null;
function _resolveRoleAvatarIcons() {
  if (!_roleAvatarIcons && typeof createRoleAvatarIcons === 'function') {
    _roleAvatarIcons = createRoleAvatarIcons(
      typeof BASE_PATH === 'string' ? BASE_PATH : '',
    );
  }
  return _roleAvatarIcons;
}

function _throttledTurnCachePut(conv) {
  try {
    if (typeof ConvCache === 'undefined' || !conv) return;
    const now = Date.now();
    if (now - (conv._lastTurnCachePutAt || 0) < 1000) return;
    conv._lastTurnCachePutAt = now;
    ConvCache.put(conv);
  } catch (_e) { /* local cache is best-effort */ }
}

function _nativeTurnState(conv, turnId) {
  const store = runtimeScope.ConversationTurnStore?.ensureRuntimeStore?.(conv?.id);
  const state = store?.getState?.();
  const turn = state?.turnsById?.[turnId];
  return turn ? { store, state, turn } : null;
}

function _nextGeneratedNativeTurn(state, inputTurn) {
  const laneId = inputTurn?.laneId || 'main';
  const ordered = state?.laneOrder?.[laneId] || [];
  const position = ordered.indexOf(inputTurn?.turnId);
  if (position < 0) return null;
  for (const candidateId of ordered.slice(position + 1)) {
    const candidate = state.turnsById[candidateId];
    if (candidate && ['assistant', 'planner'].includes(candidate.actor)) return candidate;
    if (candidate?.actor === 'human') break;
  }
  return null;
}

function _nativeRegenerateInputOptions(resolved, inputEdit) {
  const inputTurn = resolved.state.turnsById?.[resolved.turn.parentTurnId];
  if (!inputTurn) return {};
  let inputProjection = inputTurn.projection || {};
  let shouldUpdateInput = false;
  if (inputEdit) {
    /* The editor reports the message's images AFTER its edits. Replace rather
     * than append: a kept image is already in the projection, and removal
     * would be impossible if the reported list were merged back in. */
    if (inputEdit.images) {
      inputProjection = { ...inputProjection, images: [...inputEdit.images] };
    }
    inputProjection = _nativeTurnEditProjection(
      inputProjection, String(inputEdit.content ?? ''),
    );
    shouldUpdateInput = true;
  }
  if (typeof runtimeScope.buildTurnCtxSnapshot === 'function'
      && typeof rebindTurnInputContext === 'function') {
    inputProjection = rebindTurnInputContext(
      inputProjection, runtimeScope.buildTurnCtxSnapshot(),
    );
    shouldUpdateInput = true;
  }
  return shouldUpdateInput ? {
    inputUpdate: inputProjection,
    expectedInputProjectionRevision: Number(inputTurn.projectionRevision || 0),
  } : {};
}

/* Recovery never creates a durable browser flag. A page reload leaves the
 * ordinary settled Stop/Continue/Regenerate controls as the only continuation.
 * Demand-loaded on first 429 fallback click so startup pays zero bytes. */
let _explicitFallbackRecoveryReal = null;
let _explicitFallbackRecoveryLoading = null;
function _ensureExplicitFallbackRecovery() {
  if (_explicitFallbackRecoveryReal) return Promise.resolve(_explicitFallbackRecoveryReal);
  if (!_explicitFallbackRecoveryLoading) {
    _explicitFallbackRecoveryLoading = loadLazyFeature(
      'explicitFallbackRecovery',
      () => import('../conversation/application/explicit-fallback-recovery'),
    ).then(({ createExplicitFallbackRecovery }) => {
      if (_explicitFallbackRecoveryReal) return _explicitFallbackRecoveryReal;
      _explicitFallbackRecoveryReal = createExplicitFallbackRecovery({
        hydrate(conversationId) {
          return runtimeScope.ConversationTurnStore.hydrateConversation({ id: conversationId });
        },
        subscribe(conversationId, changed) {
          const store = runtimeScope.ConversationTurnStore.ensureRuntimeStore(conversationId);
          return store.subscribe(changed);
        },
        readState(conversationId) {
          return runtimeScope.ConversationTurnStore.readRuntimeState(conversationId);
        },
        async prepareTarget(offer, state, signal) {
          const conv = (typeof conversations !== 'undefined'
            ? conversations.find(item => item?.id === offer.conversationId) : null)
            || { id: offer.conversationId };
          const phase = state.livePhase;
          const turn = state.turnsById[offer.turnId];
          const active = state.activeAttemptPhase?.attemptId
            ? state.activeAttemptPhase.attemptId === offer.attemptId
            : turn?.currentAttemptId === offer.attemptId;
          if (!active || !configuredFallbackPhaseOffer(
              phase, turn, _registeredFallbackRoute(offer.conversationId))
              || state.commandPending[offer.turnId]
              || turn.projectionRevision !== offer.projectionRevision
              || turn.currentAttemptId !== offer.attemptId
              || turn.projection?.model && turn.projection.model !== offer.currentModel) {
            throw new Error('The 429 wait or fallback route changed; no Attempt was stopped.');
          }
          const previous = _captureFallbackSelectionEffects();
          try {
            const row = _registeredModels.find(item => item.model_id === offer.model);
            if (!row || selectModelRoute(row) !== true
                || config.model !== offer.model) {
              throw new Error('The configured fallback is not an available chat route.');
            }
            const resolved = await _buildConvConfig(conv);
            /* The read resolved the fallback route explicitly selected above. Do
             * not let its conv_settings write-back silently switch it later. */
            if (signal.aborted) throw new DOMException('Recovery superseded', 'AbortError');
            if (resolved.disableModelFallback === true) {
              throw new Error('This execution disables model fallback.');
            }
            for (const key of ['autopilot', 'activeFlow', 'flowDefinition', 'flowBuiltin', 'flowId', '_projectDispatchAdmission']) {
              if (resolved[key]) throw new Error('Explicit fallback is limited to ordinary main-lane chat.');
            }
            return { config: resolved };
          } finally {
            _restoreFallbackSelectionEffects(previous);
          }
        },
        contextInputUpdate(turn, state) {
          return _nativeResumeCtxOptions({ turn, state }, 'checkpoint_resume');
        },
        regenerateInputUpdate(turn, state) {
          return _nativeRegenerateInputOptions({ turn, state });
        },
        abortAttempt(attemptId) {
          return runtimeScope.ConversationTurnStore.abortAttempt(attemptId);
        },
        operateAttempt(command) {
          return runtimeScope.ConversationTurnStore.operateConversation(
            { id: command.conversationId }, command.turnId, command.operation, command.config, {
              commandId: command.commandId,
              ...(command.resumeAnchor ? { resumeAnchor: command.resumeAnchor } : {}),
              ...(command.inputUpdate ? { inputUpdate: command.inputUpdate } : {}),
              ...(command.expectedInputProjectionRevision !== undefined
                ? { expectedInputProjectionRevision: command.expectedInputProjectionRevision } : {}),
            },
          );
        },
        hasAuthoritativeCommand(conversationId, commandId) {
          return runtimeScope.ConversationTurnStore.hasAuthoritativeCommand(conversationId, commandId);
        },
        reportError(error) {
          if (typeof showToast === 'function') {
            showToast(error?.message || 'Explicit fallback recovery failed', 'error');
          }
        },
        commandId: createTurnCommandId,
      });
      return _explicitFallbackRecoveryReal;
    }).catch((error) => {
      _explicitFallbackRecoveryLoading = null;
      throw error;
    });
  }
  return _explicitFallbackRecoveryLoading;
}
const _explicitFallbackRecovery = Object.freeze({
  retryOffer() {
    return _explicitFallbackRecoveryReal ? _explicitFallbackRecoveryReal.retryOffer() : null;
  },
  use(offer) {
    return _ensureExplicitFallbackRecovery().then((owner) => owner.use(offer));
  },
  retry() {
    return _explicitFallbackRecoveryReal ? _explicitFallbackRecoveryReal.retry() : Promise.resolve();
  },
});

/* Resume operations that reopen an interrupted attempt on the same lane.
 * Mirrors the server-side _RESUME_MODEL_SWITCH_OPERATIONS set: only these
 * may carry the contextSnapshot-only rebind that records a pause →
 * switch-model → continue on the submitted turn's info rail. */
const _RESUME_CTX_OPERATIONS = new Set([
  'continue', 'checkpoint_resume', 'answer_guidance']);

function _nativeResumeCtxOptions(resolved, operation) {
  if (!_RESUME_CTX_OPERATIONS.has(operation)) return {};
  if (typeof runtimeScope.buildTurnCtxSnapshot !== 'function'
      || typeof resumeCtxInputUpdate !== 'function') return {};
  const inputUpdate = resumeCtxInputUpdate(runtimeScope.buildTurnCtxSnapshot());
  if (!inputUpdate) return {};
  const inputTurn = resolved?.state?.turnsById?.[resolved.turn.parentTurnId];
  return {
    inputUpdate,
    expectedInputProjectionRevision: Number(inputTurn?.projectionRevision || 0),
  };
}
const _laterTurnsReviewPorts = Object.freeze({
  showChoice: (config) => showChoice(config),
  translate: (key, params) => (typeof t === 'function' ? t(key, params) : key),
  formatTime(epochMs) {
    const value = new Date(epochMs);
    return Number.isNaN(value.getTime()) ? '' : value.toLocaleString([], {
      month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit',
    });
  },
});

/* Regenerating a Turn that is not the latest of its lane would discard every
 * later Turn, the owner's own messages included (a resume completes it in
 * place and keeps them). The server refuses that (409 LaterTurnsRefusal)
 * until the owner acknowledges exactly the Turns it lists; keep is the first
 * and default choice. Resolves the command response, or null when the owner
 * kept the later Turns. */
async function _operateWithLaterTurnsReview(conv, resolved, turnId, operation, cfg, options) {
  let current = options;
  let retriedEmptyClosure = false;
  for (;;) {
    try {
      return await runtimeScope.ConversationTurnStore.operateConversation(
        conv, turnId, operation, cfg, current,
      );
    } catch (error) {
      const refusal = await laterTurnsRefusal(error);
      if (!refusal) throw error;
      if (refusal.closure.count === 0 && !retriedEmptyClosure) {
        /* The Turns the owner agreed to discard are already gone: nothing
         * later remains, so the command no longer needs an acknowledgement. */
        retriedEmptyClosure = true;
        current = {
          ...current,
          commandId: laterTurnsDiscardCommandId(options.commandId, []),
          discardLaterTurnIds: undefined,
          discardLaterTurnsReviewRevision: undefined,
        };
        continue;
      }
      const acknowledged = await reviewLaterTurnsDiscard(
        refusal, resolved.turn.laneId || 'main', _laterTurnsReviewPorts,
      );
      if (!acknowledged) return null;
      current = {
        ...current,
        commandId: laterTurnsDiscardCommandId(options.commandId, acknowledged, refusal.reviewRevision),
        discardLaterTurnIds: acknowledged,
        discardLaterTurnsReviewRevision: refusal.reviewRevision,
      };
    }
  }
}

async function _operateNativeTurn(conv, turnId, operation, inputEdit) {
  const resolved = _nativeTurnState(conv, turnId);
  if (!resolved || typeof runtimeScope.ConversationTurnStore === 'undefined') return false;
  if (entityRecordValues(resolved.state.turnsById || {}).some(turn =>
    turn && (turn.status === 'pending' || turn.status === 'running'))) {
    if (typeof showToast === 'function') {
      showToast('Stop the current attempt before starting another operation.', 'info');
    }
    return false;
  }
  try {
    const operationOptions = {
      commandId: `${operation}:${turnId}:${resolved.turn.projectionRevision || 0}`,
      ...(operation === 'regenerate'
        ? _nativeRegenerateInputOptions(resolved, inputEdit)
        : _nativeResumeCtxOptions(resolved, operation)),
    };
    const cfg = await _buildConvConfig(conv);
    const response = await _operateWithLaterTurnsReview(
      conv, resolved, turnId, operation, cfg, operationOptions,
    );
    return response !== null;
  } catch (error) {
    try { await runtimeScope.ConversationTurnStore.hydrateConversation(conv); }
    catch (_ignored) { /* authoritative recovery is best effort */ }
    if (typeof showToast === 'function') {
      showToast(error?.message || `${operation} failed`, 'error');
    }
    return false;
  }
}

/* Pending-resume bridge (runtimeScope.PendingResume): hydrate an interrupted
 * conversation, then run the EXACT manual "继续" path (_operateNativeTurn) on
 * its newest resumable turn — config resolution, ctx rebind, idempotent
 * command identity, and error toasts stay identical to a user click. */
async function _resumeInterruptedConversationById(conversationId) {
  const catalog = typeof conversations !== 'undefined' ? conversations : [];
  const conv = catalog.find((item) => item && item.id === conversationId)
    || { id: conversationId };
  const service = runtimeScope.ConversationTurnStore;
  if (!service || typeof service.hydrateConversation !== 'function') return false;
  try {
    await service.hydrateConversation(conv);
  } catch (error) {
    console.warn('[PendingResume] hydrate failed for', conversationId, error);
    return false;
  }
  const pick = await pickPendingResumeTurn(
    runtimeScope.ConversationTurnRead?.ordered?.(conv) || [],
  );
  if (!pick) return false;
  return _operateNativeTurn(conv, pick.turnId, pick.operation);
}

/* Late ask_human answer: the settled turn's settlement still offers
 * answer_guidance, so the answer completes the interrupted question round
 * inside a fresh attempt instead of reviving the dead process-local request. */
async function _answerHumanGuidanceLate(conv, turnId, responseText) {
  const resolved = _nativeTurnState(conv, turnId);
  if (!resolved || typeof runtimeScope.ConversationTurnStore === 'undefined') {
    throw new Error('Unknown turn; refresh the authoritative snapshot.');
  }
  if (entityRecordValues(resolved.state.turnsById || {}).some(turn =>
    turn && (turn.status === 'pending' || turn.status === 'running'))) {
    throw new Error('Stop the current attempt before answering.');
  }
  const cfg = await _buildConvConfig(conv);
  await runtimeScope.ConversationTurnStore.operateConversation(
    conv, turnId, 'answer_guidance', cfg, {
      commandId: `answer_guidance:${turnId}:${resolved.turn.projectionRevision || 0}`,
      humanResponse: responseText,
      ..._nativeResumeCtxOptions(resolved, 'answer_guidance'),
    },
  );
}
runtimeScope.answerHumanGuidanceLate = _answerHumanGuidanceLate;

async function _regenerateNativeInput(conv, inputTurnId) {
  const resolved = _nativeTurnState(conv, inputTurnId);
  const target = resolved && _nextGeneratedNativeTurn(resolved.state, resolved.turn);
  if (!target) {
    if (typeof showToast === 'function') {
      showToast('No generated turn follows this input.', 'error');
    }
    return;
  }
  return _operateNativeTurn(conv, target.turnId, 'regenerate');
}

function _nativeTurnEditProjection(projection, content) {
  const nextProjection = { ...projection, content };
  delete nextProjection.originalContent;
  delete nextProjection.translatedContent;
  delete nextProjection.translation;
  return nextProjection;
}

async function _commitNativeTurnEdit(conv, turnId, projection, content) {
  try {
    await runtimeScope.ConversationTurnStore.updateConversationTurn(
      conv, turnId, _nativeTurnEditProjection(projection, content),
    );
    return true;
  } catch (error) {
    try { await runtimeScope.ConversationTurnStore.hydrateConversation(conv); }
    catch (_ignored) { /* authoritative recovery is best effort */ }
    if (typeof showToast === 'function') {
      showToast(error?.message || 'Edit failed', 'error');
    }
    return false;
  }
}

function _findRenderedNativeTurnNode(turnId) {
  const root = document.getElementById('chatInner');
  if (!root) return null;
  const safeId = typeof CSS !== 'undefined' && CSS.escape
    ? CSS.escape(turnId) : String(turnId).replace(/[^\w-]/g, '');
  return root.querySelector(`[data-turn-id="${safeId}"]`);
}

/* Transient copy chrome: swap the copy glyph for a check on clipboard
 * success.  Kept out of the view model on purpose — the surface only
 * re-renders the action bar when the action list changes, so a DOM-level
 * flash survives unrelated commits and harmlessly vanishes on a real one. */
function _flashTurnCopyFeedback(turnId, blockId) {
  const turnNode = _findRenderedNativeTurnNode(turnId);
  if (!turnNode) return;
  let scope = turnNode;
  let action = 'copy';
  if (blockId) {
    /* Block ids carry colons ('text:llm-1') — match by dataset, not by a
     * CSS-escaped attribute selector. */
    scope = Array.from(turnNode.querySelectorAll('[data-block-id]')).find(
      node => node.dataset.blockId === blockId,
    ) || null;
    action = 'copy-block';
    if (!scope) return;
  }
  const button = scope.querySelector?.(
    `button[data-conversation-action="${action}"]`,
  );
  const icon = button?.querySelector?.('svg.msg-action-icon');
  if (!button || !icon) return;
  if (!button._tofuCopyFlash) {
    const checkIcon = icon.cloneNode(false);
    const checkPath = icon.ownerDocument.createElementNS(
      'http://www.w3.org/2000/svg', 'path',
    );
    checkPath.setAttribute('d', 'M20 6 9 17l-5-5');
    checkPath.setAttribute('stroke', 'currentColor');
    checkPath.setAttribute('stroke-width', '2');
    checkPath.setAttribute('stroke-linecap', 'round');
    checkPath.setAttribute('stroke-linejoin', 'round');
    checkIcon.appendChild(checkPath);
    button._tofuCopyFlash = { originalIcon: icon, checkIcon, timer: 0 };
    icon.replaceWith(checkIcon);
    button.classList.add('msg-action-btn--copied');
  }
  clearTimeout(button._tofuCopyFlash.timer);
  button._tofuCopyFlash.timer = setTimeout(() => {
    const flash = button._tofuCopyFlash;
    button._tofuCopyFlash = null;
    if (flash?.checkIcon.parentNode === button) {
      flash.checkIcon.replaceWith(flash.originalIcon);
    }
    button.classList.remove('msg-action-btn--copied');
  }, 1500);
}

/* Snapshot images carry server-relative previews ('/api/images/<f>' or a lazy
 * '/api/v4/conversations/.../images/<i>?projectionRevision=N' read). An <img>
 * outside the renderer must apply the same BASE_PATH resolution, or the thumb
 * 404s behind a reverse proxy. */
function _turnImageDisplayUrl(url) {
  const value = String(url || '');
  return typeof apiUrl === 'function' && value.startsWith('/') ? apiUrl(value) : value;
}

function _isLazyTurnImagePreview(image) {
  return typeof image?.preview === 'string'
    && image.preview.startsWith('/api/v4/conversations/')
    && !image.url && !image.base64;
}

function _blobToBase64(blob) {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(String(reader.result || '').split(',')[1] || '');
    reader.onerror = () => reject(reader.error || new Error('Image read failed'));
    reader.readAsDataURL(blob);
  });
}

/* A lazily projected image has no bytes in the browser (base64 stripped) and
 * its preview is fenced to the CURRENT projection revision, which the edit
 * itself bumps. Writing it back verbatim would leave a turn image that can
 * never load again and that the model cannot see. Re-home those bytes as an
 * uploaded image so the edited projection references a durable URL. */
async function _durableEditedImages(images, resend) {
  return Promise.all((images || []).map(async (image) => {
    if (!_isLazyTurnImagePreview(image)) {
      return resend ? _ensureOwnedImageAttachment(image) : image;
    }
    const response = await Api.images.readTurnImage(image.preview);
    if (!response?.ok) throw new Error(`Image reload failed (${response.status})`);
    const blob = await response.blob();
    const mediaType = blob.type || image.mediaType || 'image/png';
    const base64 = await _blobToBase64(blob);
    if (resend) return _ensureOwnedImageAttachment({ base64, mediaType });
    const uploaded = await Api.images.upload({ base64, mediaType });
    if (!uploaded?.url) throw new Error('Image upload failed');
    return { ...image, mediaType, url: uploaded.url, preview: uploaded.url };
  }));
}

async function _editNativeTurn(conv, turnId) {
  const resolved = _nativeTurnState(conv, turnId);
  if (!resolved) return;
  const projection = resolved.turn.projection || {};
  const currentText = resolved.turn.actor === 'human'
    ? (projection.originalContent || projection.content || '')
    : (projection.content || '');
  const hasAttachments = Boolean(
    projection.images?.length || projection.videos?.length
      || projection.pdfTexts?.length || projection.attachments?.length,
  );
  if (typeof openTurnInlineEditor === 'function') {
    const session = await openTurnInlineEditor({
      conversationId: conv.id,
      turnId,
      text: currentText,
      allowEmpty: hasAttachments,
      canResend: resolved.turn.actor === 'human'
        && Boolean(_nextGeneratedNativeTurn(resolved.state, resolved.turn)),
      /* Submitted images seed the editor's attachment strip so they stay
       * visible — and removable — while the message is being edited. */
      existingImages: (projection.images || []).map((image) => ({
        payload: image,
        preview: _turnImageDisplayUrl(
          typeof image?.preview === 'string' ? image.preview : image?.url),
      })),
      findTurnNode: _findRenderedNativeTurnNode,
      translate: (key) => (typeof t === 'function' ? t(key) : key),
      /* Paste-to-attach inside the edit session: reuse the composer's shared
       * compress + upload core so the entry shape matches a send-draft image
       * exactly ({base64, mediaType, preview, sizeKB, url?}). The composer
       * pendingImages draft is NOT touched — this attaches to the turn. */
      onImageAttach: typeof processImageFile === 'function'
        ? async (file) => {
          try {
            const d = await processImageFile(file);
            return { payload: d, preview: d.preview || d.url || '' };
          } catch (_error) {
            if (typeof showToast === 'function') {
              showToast(
                typeof t === 'function' ? t('upload.imageSkipped') : 'Image skipped',
                'warning',
              );
            }
            return null;
          }
        }
        : undefined,
      async onSubmit({ text, resend, images: editedImages }) {
        let images;
        try {
          images = editedImages && await _durableEditedImages(editedImages, resend);
        } catch (error) {
          if (typeof showToast === 'function') {
            showToast(error?.message || 'Edit failed', 'error');
          }
          return false;
        }
        if (resend) {
          const fresh = _nativeTurnState(conv, turnId);
          const target = fresh
            && _nextGeneratedNativeTurn(fresh.state, fresh.turn);
          if (target) {
            return _operateNativeTurn(conv, target.turnId, 'regenerate', {
              content: text,
              images,
            });
          }
          if (typeof showToast === 'function') {
            showToast('No generated turn follows this input.', 'error');
          }
          return false;
        }
        /* Same replace semantics as resend: the strip is the message's full
         * image list, so dropped images must disappear from the projection. */
        const nextProjection = images
          ? { ...projection, images: [...images] }
          : projection;
        return _commitNativeTurnEdit(conv, turnId, nextProjection, text);
      },
    });
    if (session) return;
  }
  /* Turns windowed out of the DOM keep the detached prompt path. */
  if (typeof showPrompt !== 'function') return;
  const edited = await showPrompt(
    typeof t === 'function' ? t('msgAction.edit') : 'Edit message',
    { defaultValue: currentText },
  );
  if (edited == null) return;
  const content = String(edited).trim();
  if (!content && !hasAttachments) return;
  await _commitNativeTurnEdit(conv, turnId, projection, content);
}

async function _deleteNativeTurn(conv, turnId) {
  const resolved = _nativeTurnState(conv, turnId);
  if (!resolved) return;
  const turnIds = [turnId];
  if (resolved.turn.actor === 'human') {
    const generated = _nextGeneratedNativeTurn(resolved.state, resolved.turn);
    if (generated) turnIds.push(generated.turnId);
  }
  const confirmed = typeof showConfirm !== 'function' || await showConfirm(
    turnIds.length > 1 ? 'Delete this turn and its reply?' : 'Delete this message?',
    { danger: true },
  );
  if (!confirmed) return;
  try {
    await runtimeScope.ConversationTurnStore.deleteConversationTurns(conv, turnIds);
  } catch (error) {
    try { await runtimeScope.ConversationTurnStore.hydrateConversation(conv); }
    catch (_ignored) { /* authoritative recovery is best effort */ }
    if (typeof showToast === 'function') {
      showToast(error?.message || 'Delete failed', 'error');
    }
  }
}

/** Human-only promotion of an assistant conclusion into executable Charter.
 * The conclusion is prefilled from the authoritative Turn projection, and a
 * registered immutable Checker version is mandatory. */
async function _promoteNativeDecision(conv, turnId, projection) {
  const projectPath = String(conv?.projectPath || '').trim();
  const api = typeof Api !== 'undefined' ? Api.project : null;
  if (!projectPath || !api?.brainCheckers || !api?.promoteDecision) {
    if (typeof showToast === 'function') {
      showToast('Attach a project before promoting a decision.', 'warning');
    }
    return;
  }
  try {
    const sourceText = String(
      projection?.originalContent || projection?.content || '',
    ).trim();
    const catalog = await api.brainCheckers(projectPath);
    const checkers = Array.isArray(catalog?.items)
      ? catalog.items.filter(item => item?.enabled) : [];
    if (!checkers.length) {
      if (typeof showToast === 'function') {
        showToast(
          'No checker is registered. Register one in Project Charter first, or export the answer to docs.',
          'warning',
        );
      }
      if (typeof runtimeScope.openProjectBrain === 'function') {
        runtimeScope.openProjectBrain({ tab: 'charter', path: projectPath });
      }
      return;
    }
    if (typeof showPrompt !== 'function') return;
    const decisionText = await showPrompt('Promote as executable decision', {
      defaultValue: sourceText.slice(0, 4000),
    });
    if (!String(decisionText || '').trim()) return;
    const choices = checkers.map(item =>
      `${item.checkerId}@${item.version} — ${item.label || item.checkerId}`,
    );
    const selected = await showPrompt(
      `Select checker version:\n${choices.join('\n')}`,
      { defaultValue: `${checkers[0].checkerId}@${checkers[0].version}` },
    );
    if (!String(selected || '').trim()) return;
    const match = /^(.+)@(\d+)$/.exec(String(selected).trim());
    const checker = match && checkers.find(item =>
      String(item.checkerId) === match[1]
        && Number(item.version) === Number(match[2]),
    );
    if (!checker) {
      if (typeof showToast === 'function') {
        showToast('Choose an exact registered checker ID and version.', 'error');
      }
      return;
    }
    const identity = `decision:${conv.id}:${turnId}`.slice(0, 128);
    await api.promoteDecision(projectPath, {
      decisionId: identity,
      text: String(decisionText).trim(),
      checkerRef: { id: checker.checkerId, version: checker.version },
      sourceConversationId: conv.id,
      sourceTurnId: turnId,
    });
    if (typeof showToast === 'function') {
      showToast('Decision promoted with its checker.', 'success');
    }
  } catch (error) {
    if (typeof showToast === 'function') {
      showToast(error?.message || 'Decision promotion failed', 'error');
    }
  }
}

async function _createNativeBranch(conv, parentTurnId) {
  if (!conv || !parentTurnId
      || typeof runtimeScope.ConversationTurnStore === 'undefined') return;
  const title = typeof showPrompt === 'function'
    ? await showPrompt(typeof t === 'function' ? t('branch.namePrompt') : 'Branch name')
    : '';
  if (!title?.trim()) return;
  try {
    await runtimeScope.ConversationTurnStore.createBranchLane(
      conv, parentTurnId, { title: title.trim(), kind: 'branch' },
    );
  } catch (error) {
    if (typeof showToast === 'function') {
      showToast(error?.message || 'Branch creation failed', 'error');
    }
  }
}

async function _createNativeBranchFromSelection(
  conv, parentTurnId, title, selectedText,
) {
  if (!conv || !parentTurnId || !title?.trim()
      || typeof runtimeScope.ConversationTurnStore === 'undefined') return false;
  const { createSelectionBranch } = await loadLazyFeature(
    'selectionBranch', () => import('../selection-branch'),
  );
  return createSelectionBranch({
    create: () => runtimeScope.ConversationTurnStore.createBranchLane(
      conv, parentTurnId, {
        title: title.trim(), kind: 'branch',
        anchorText: String(selectedText || '').slice(0, 200),
        parentSelection: String(selectedText || ''),
      },
    ),
    isCurrent: () => getActiveConv()?.id === conv.id,
    open: laneId => {
      runtimeScope.ConversationSurfacePresentation?.setExpandedBranchLane?.(conv.id, laneId);
      _openNativeBranchComposer(conv, parentTurnId, laneId);
      document.getElementById('userInput')?.focus();
    },
    error: error => {
      if (typeof showToast === 'function') {
        showToast(error?.message || t('selection.failed'), 'error');
      }
    },
  });
}

const _nativeBranchComposer = createBranchComposerSession();

function _nativeBranchDescriptor(conv, parentTurnId, laneId) {
  const state = runtimeScope.ConversationTurnStore
    ?.ensureRuntimeStore?.(conv.id)?.getState?.();
  const parent = state?.turnsById?.[parentTurnId];
  return parent?.projection?._branchLanes?.find(
    descriptor => descriptor?.laneId === laneId,
  ) || null;
}

function _renderNativeBranchComposerChrome() {
  const target = _nativeBranchComposer.current();
  const input = document.getElementById('userInput');
  if (input) {
    input.placeholder = target
      ? (typeof t === 'function'
        ? t('branch.inputPlaceholder', { title: target.title })
        : `Reply in ${target.title}`)
      : t('chat.messagePlaceholder');
  }
  let banner = document.getElementById('branch-mode-banner');
  if (!target) {
    if (banner) banner.remove();
    return;
  }
  if (!banner) {
    banner = document.createElement('div');
    banner.id = 'branch-mode-banner';
    banner.className = 'branch-mode-banner';
    const inputBox = document.querySelector('.input-box');
    if (inputBox?.parentElement) inputBox.parentElement.insertBefore(banner, inputBox);
  }
  const label = document.createElement('span');
  label.className = 'branch-mode-banner-text';
  label.textContent = typeof t === 'function'
    ? t('branch.modeBanner', { title: target.title })
    : `Replying in ${target.title}`;
  const close = document.createElement('button');
  close.type = 'button';
  close.className = 'branch-mode-banner-exit';
  close.textContent = `✕ ${typeof t === 'function' ? t('branch.exit') : 'Exit'}`;
  close.addEventListener('click', closeBranchPanel);
  banner.replaceChildren(label, close);
}

function _openNativeBranchComposer(conv, parentTurnId, laneId) {
  const descriptor = _nativeBranchDescriptor(conv, parentTurnId, laneId);
  if (!descriptor) return;
  _nativeBranchComposer.open({
    conversationId: conv.id,
    parentTurnId,
    laneId,
    title: descriptor.title || 'Branch',
  });
  _renderNativeBranchComposerChrome();
}

function _closeNativeBranchComposer(collapseSurface) {
  const previous = _nativeBranchComposer.close();
  _renderNativeBranchComposerChrome();
  if (collapseSurface && previous) {
    runtimeScope.ConversationSurfacePresentation?.setExpandedBranchLane?.(
      previous.conversationId, null,
    );
  }
}

function closeBranchPanel() {
  _closeNativeBranchComposer(true);
}

function isBranchModeActive() {
  return _nativeBranchComposer.isActive(
    typeof activeConvId === 'string' ? activeConvId : undefined,
  );
}

function getActiveBranchContext() {
  return _nativeBranchComposer.current();
}

window.addEventListener('tofu:language-change', _renderNativeBranchComposerChrome);

async function sendBranchMessage(text, images) {
  const target = _nativeBranchComposer.current();
  const conv = typeof getActiveConv === 'function' ? getActiveConv() : null;
  if (!target || !conv || conv.id !== target.conversationId) return;
  const store = runtimeScope.ConversationTurnStore.ensureRuntimeStore(conv.id);
  const state = store.getState();
  const laneTurnIds = state.laneOrder[target.laneId] || [];
  const live = [...laneTurnIds].reverse().map(turnId => state.turnsById[turnId])
    .find(turn => turn && (turn.status === 'pending' || turn.status === 'running'));
  if (live) return;
  let replyQuotes = [];
  if (typeof getPendingReplyQuotes === 'function') {
    replyQuotes = getPendingReplyQuotes() || [];
    if (replyQuotes.length) clearReplyQuote();
  }
  const rawImages = Array.isArray(images) ? images : [];
  let normalizedImages = rawImages;
  if (rawImages.length && typeof _ensureOwnedImageAttachment === 'function') {
    normalizedImages = await Promise.all(rawImages.map((image) =>
      _ensureOwnedImageAttachment(image)));
  }
  const payload = {
    text: String(text || ''),
    images: normalizedImages,
    ...(replyQuotes.length ? { replyQuotes } : {}),
  };
  try {
    const config = await _buildConvConfig(conv);
    const descriptor = _nativeBranchDescriptor(
      conv, target.parentTurnId, target.laneId,
    ) || { laneId: target.laneId, title: target.title };
    await runtimeScope.ConversationTurnStore.submitBranch(
      conv,
      { ...descriptor, laneId: target.laneId },
      target.parentTurnId,
      payload,
      config,
      {
        commandId: typeof _newClientMsgId === 'function'
          ? _newClientMsgId() : `branch:${target.laneId}:${Date.now()}`,
        kind: 'branch_reply',
        actor: 'assistant',
      },
    );
  } catch (error) {
    try { await runtimeScope.ConversationTurnStore.hydrateConversation(conv); }
    catch (_ignored) { /* best-effort recovery */ }
    if (typeof showToast === 'function') {
      showToast(error?.message || 'Branch send failed', 'error');
    }
  }
}

function promptNewBranch(parentTurnId, preTitle, selectedText) {
  const conv = typeof getActiveConv === 'function' ? getActiveConv() : null;
  if (!conv || !parentTurnId) return Promise.resolve(false);
  return _createNativeBranchFromSelection(
    conv, parentTurnId, preTitle || String(selectedText || '').slice(0, 40), selectedText,
  );
}

async function _deleteNativeBranch(conv, parentTurnId, laneId) {
  if (!conv || !parentTurnId || !laneId
      || typeof runtimeScope.ConversationTurnStore === 'undefined') return;
  const confirmed = typeof showConfirm !== 'function' || await showConfirm(
    typeof t === 'function' ? t('branch.deleteConfirm') : 'Delete this branch?',
    { danger: true },
  );
  if (!confirmed) return;
  const state = _nativeTurnState(conv, parentTurnId)?.state;
  const live = [...(state?.laneOrder?.[laneId] || [])].reverse()
    .map(id => state.turnsById[id])
    .find(turn => turn?.currentAttemptId
      && ['pending', 'running'].includes(turn.status));
  if (live?.currentAttemptId) {
    runtimeScope.ConversationTurnStore.abortAttempt(live.currentAttemptId)
      .catch(error => console.warn('[ConversationSurface] branch abort failed', error));
  }
  try {
    await runtimeScope.ConversationTurnStore.deleteBranchLane(
      conv, parentTurnId, laneId,
    );
  } catch (error) {
    try { await runtimeScope.ConversationTurnStore.hydrateConversation(conv); } catch (_e) { /* best effort */ }
    if (typeof showToast === 'function') showToast('Branch delete failed', 'error');
  }
}

function _stopNativeBranch(conv, laneId) {
  if (!conv || !laneId || typeof runtimeScope.ConversationTurnStore === 'undefined') return;
  const store = runtimeScope.ConversationTurnStore.ensureRuntimeStore(conv.id);
  const ids = store.getState().laneOrder[laneId] || [];
  const live = [...ids].reverse().map(id => store.getState().turnsById[id]).find(turn =>
    turn?.currentAttemptId && ['pending', 'running'].includes(turn.status));
  if (live?.currentAttemptId) {
    runtimeScope.ConversationTurnStore.abortAttempt(live.currentAttemptId)
      .catch(error => console.warn('[ConversationSurface] branch stop failed', error));
  }
}

async function _removeNativeQueueItem(conv, queueId) {
  const service = runtimeScope.ConversationTurnStore;
  if (!conv || !queueId || !service?.cancelQueuedTurn) return;
  try {
    const response = await service.cancelQueuedTurn(conv, queueId);
    if (!response?.cancelled) throw new Error('Queue removal was rejected');
    const projection = response.inputTurn?.projection || {};
    const attachments = Array.isArray(projection.attachments)
      ? projection.attachments : [];
    if (response.inputTurn && typeof _restoreCapturedComposerDraft === 'function') {
      _restoreCapturedComposerDraft({
        inputValue: projection.originalContent || projection.content || '',
        images: Array.isArray(projection.images) ? projection.images : [],
        pdfTexts: [
          ...(Array.isArray(projection.pdfTexts) ? projection.pdfTexts : []),
          ...attachments.filter((item) => item?.kind === 'document'),
        ],
        videos: [
          ...(Array.isArray(projection.videos) ? projection.videos : []),
          ...attachments.filter((item) => item?.kind === 'video'),
        ],
        replyQuotes: Array.isArray(projection.replyQuotes)
          ? projection.replyQuotes : [],
        convRefs: Array.isArray(projection.convRefs) ? projection.convRefs : [],
      });
    }
    if (typeof updateSendButton === 'function') updateSendButton();
  } catch (error) {
    if (typeof showToast === 'function') showToast('Queue removal failed', 'error');
    console.warn('[ConversationSurface] queue removal failed', error);
  }
}

async function _mutateNativeTurnFiles(conv, turnId, operation, resumeRequest) {
  const service = runtimeScope.ConversationTurnStore;
  if (!conv || !turnId || !service?.mutateConversationFileChanges) return;
  const current = service.ensureRuntimeStore(conv.id)
    .getState().turnsById[turnId];
  const count = current?.projection?.fileChanges?.count || 0;
  if (operation === 'undo' && !resumeRequest && typeof showConfirm === 'function') {
    const confirmed = await showConfirm(
      typeof t === 'function'
        ? t('project.undoTurnConfirm', { count })
        : `Undo changes to ${count} file${count === 1 ? '' : 's'}?`,
      { danger: true },
    );
    if (!confirmed) return;
  }
  try {
    const response = await service.mutateConversationFileChanges(
      conv, turnId, operation, resumeRequest,
    );
    const effect = response?.effect || {};
    if (typeof showToast === 'function') {
      const amount = operation === 'undo' ? effect.undone : effect.redone;
      showToast(
        operation === 'undo' ? '↩️' : '↪️',
        operation === 'undo' ? 'Undo Complete' : 'Redo Complete',
        Number.isFinite(Number(amount))
          ? `${operation === 'undo' ? 'Reverted' : 'Re-applied'} ${amount} file change${
              Number(amount) === 1 ? '' : 's'}`
          : '',
        4000,
      );
    }
    if (typeof rescanProject === 'function') void rescanProject();
  } catch (error) {
    if (typeof showToast === 'function') {
      showToast(
        error?.body?.message || error?.message
          || `${operation === 'undo' ? 'Undo' : 'Redo'} failed`,
        'error',
      );
    }
  }
}

const _nativeTurnRenderers = createLazyClassicConversationRenderers({

  configuredFallbackTarget: _registeredFallbackRoute,
  explicitFallbackRetry(conversationId, turnId) {
    const retry = _explicitFallbackRecovery.retryOffer();
    return retry?.conversationId === conversationId && retry.turnId === turnId
      ? { model: retry.model } : null;
  },
  usageRecovery: {
    inspect(conversationId, turnId, signal) {
      return conversationSyncApi.usageRecovery(conversationId, turnId, { signal, timeout: 30_000 });
    },
    recover(conversationId, turnId, body) {
      return conversationSyncApi.recoverUsage(conversationId, turnId, body);
    },
    createCommandId: createTurnCommandId,
    onAccepted(conversationId) {
      const conv = conversations.find(item => item?.id === conversationId) || { id: conversationId };
      void runtimeScope.ConversationTurnStore.hydrateConversation(conv)
        .catch(error => console.warn('[UsageRecovery] authoritative refresh failed', error));
    },
  },
  choiceInteractions(conversationId, turnId) {
    return _guidanceAnswerPorts(conversationId, turnId, (request) => replyToGuidanceInChat(request));
  },
  inspectToolEffect(reference, signal) {
    return conversationSyncApi.inspectToolEffect(
      reference.conversationId, reference.turnId, reference.operationId, reference.ownerScope,
      { signal, timeout: 30_000 },
    );
  },
  subscribeToolCards(listener) {
    return toolCardPresentation.subscribe(listener);
  },
  debugEnabled() {
    return typeof _featureFlags !== 'undefined' && !!_featureFlags?.debug_mode;
  },
  loadToolResult(reference, signal) {
    return conversationSyncApi.turnToolResult(
      reference.conversationId, reference.turnId, reference.roundIndex,
      reference.projectionRevision, reference.ownerScope,
      { signal, timeout: 30_000 },
    );
  },
  renderSafeMarkdownHtml(markdown, options) {
    return typeof renderMarkdown === 'function'
      ? renderMarkdown(markdown, options)
      : escapeHtml(markdown);
  },
  renderTurnAvatarHtml(turn) {
    const initiator = turn?.metadata?.origin?.initiator;
    if (initiator === 'peer' || initiator === 'operator') {
      return '<svg width="18" height="18" viewBox="0 0 24 24" fill="none" '
        + 'stroke="currentColor" stroke-width="2" stroke-linecap="round" '
        + 'stroke-linejoin="round"><path d="M17 21v-2a4 4 0 0 0-4-4H5a4 '
        + '4 0 0 0-4 4v2"/><circle cx="9" cy="7" r="4"/><path '
        + 'd="M23 21v-2a4 4 0 0 0-3-3.87M16 3.13a4 4 0 0 1 0 7.75"/></svg>';
    }
    if (turn.actor === 'planner') {
      return _resolveRoleAvatarIcons()?.plannerHtml || '';
    }
    if (turn.actor === 'critic' || turn.actor === 'virtual_user') {
      return _resolveRoleAvatarIcons()?.criticHtml || '';
    }
    if (turn.actor === 'human' && (!initiator || initiator === 'human')) {
      return _resolveRoleAvatarIcons()?.userHtml || '';
    }
    return _resolveRoleAvatarIcons()?.workerHtml || '';
  },
  renderTurnContextParts(block) {
    const rendered = runtimeScope.renderTurnCtxNote?.(block?.value?.snapshot);
    return rendered && typeof rendered === 'object'
      ? { fold: rendered.fold || '', rail: rendered.rail || '' }
      : null;
  },
  renderToolBlockHtml(block, turn) {
    /* A settled turn can never receive a human-guidance answer again — the
     * backend pending-request map is process-local and the blocked handler
     * either finalized the round itself (user Stop) or died with the process
     * (server restart, which leaves the persisted round at awaiting_human
     * forever). The renderer downgrades those leftovers to an expired,
     * non-interactive card off this flag. */
    const turnSettled = !(turn.status === 'pending' || turn.status === 'running');
    const sourceRound = block.round || {
      attemptId: block.source?.attemptId,
      taskId: block.source?.taskId,
      roundNum: block.source?.llmRound == null ? undefined : Number(block.source.llmRound) + 1,
      llmRound: block.source?.llmRound,
      agentId: block.source?.agentId,
      toolCallId: block.toolCallId,
      toolName: block.name,
      toolArgs: block.input,
      toolContent: block.result?.content,
      result: block.result,
      status: block.result?.status ?? (!turnSettled ? 'searching' : undefined),
    };
    /* A settled turn that died inside ask_human keeps the persisted question
     * round at awaiting_human forever. When its settlement offers the
     * answer_guidance resume option for THIS question, the expired card
     * stays answerable: the late answer becomes the round's tool result in
     * a new attempt and generation continues from the answered call. */
    const resumeOptions = turn.source?.settlement?.resumeOptions;
    const answerGuidanceOfferedFor = (round) => {
      const guidanceId = typeof round?.guidanceId === 'string'
        ? round.guidanceId : '';
      return turnSettled && Boolean(guidanceId)
        && Array.isArray(resumeOptions)
        && resumeOptions.some((option) => (
          option?.operation === 'answer_guidance'
          && option?.anchor?.guidanceId === guidanceId
        ));
    };
    const decorateRound = (round) => {
      /* A resumed Turn contains rounds from several attempts. Prefer the
       * round-owned task; using the Turn's latest task made every historical
       * R-link open the resumed executor and erased the only presentation
       * boundary between repeated llmRound counters. */
      const ownedTaskId = round?.taskId || round?._taskId || '';
      const compatibleLatestTask = !round?.attemptId
        || round.attemptId === turn.attemptId;
      const taskId = ownedTaskId || (compatibleLatestTask ? turn.taskId : '');
      return {
        ...humanGuidancePresentation.decorate(
          turn.source.conversationId, round,
        ),
        _turnId: turn.turnId,
        _turnSettled: turnSettled,
        ...(answerGuidanceOfferedFor(round) ? { _hgAnswerGuidance: true } : {}),
        ...(taskId ? { _taskId: taskId } : {}),
      };
    };
    const round = decorateRound(sourceRound);
    const allRounds = Array.isArray(turn.source.projection.toolRounds)
      // Sibling title/swarm lookup reads canonical args/result identity only.
      // Reuse the immutable source array so its WeakMap title index is computed
      // once per projection; decorate only the displayed row's local guidance.
      ? turn.source.projection.toolRounds : [round];
    if (typeof _renderToolSlot === 'function') return _renderToolSlot(round, allRounds);
    return typeof renderToolRoundsHTML === 'function'
      ? renderToolRoundsHTML([round], turn.status === 'pending' || turn.status === 'running')
      : '';
  },
  renderInjectionBlockHtml(block, turn) {
    const fieldByChannel = {
      inbox: '_inboxInjects', peer: '_peerInjects',
      'user-steer': '_userSteerInjects', 'stall-nudge': '_stallNudges',
      'background-command': '_bgCommandInjects',
    };
    const field = fieldByChannel[block.channel];
    if (!field || typeof _rehydrateInjectRows !== 'function') return '';
    const projection = { [field]: block.items };
    const rounds = _rehydrateInjectRows(projection, []).map((round) => ({
      ...humanGuidancePresentation.decorate(
        turn.source.conversationId, round,
      ),
      _turnId: turn.turnId,
      ...(turn.taskId ? { _taskId: turn.taskId } : {}),
    }));
    if (typeof _renderToolSlot === 'function') {
      return rounds.map(round => _renderToolSlot(round, rounds)).join('');
    }
    return typeof renderToolRoundsHTML === 'function'
      ? renderToolRoundsHTML(rounds, false) : '';
  },
  renderTurnFooterHtml(turn) {
    if (turn.actor === 'human'
        || !['completed', 'interrupted', 'truncated', 'failed'].includes(turn.status)) {
      return '';
    }
    if (typeof renderFinishInfo !== 'function') return '';
    /* Finish presentation consumes the selected Turn directly.  Do not join
     * back through the positional compatibility message array: that would
     * make an otherwise keyed render depend on array order and a second
     * projection snapshot. */
    const conv = typeof getConvById === 'function'
      ? getConvById(turn.source.conversationId) : null;
    const finishProjection = {
      ...turn.source.projection,
      _conversationId: turn.source.conversationId,
      _conversationModel: conv?.model || conv?.settings?.model || '',
      _conversationProviderId: conv?.provider_id || conv?.settings?.preferredProviderId || '',
      ...(turn.taskId ? { _taskId: turn.taskId } : {}),
      _turnStatus: turn.status,
      _turnSettlement: turn.source.settlement || {},
      /* Only the completion-date fallback comes from the TurnRecord.
       * Execution duration is already folded in projection.timingTrace. */
      _turnUpdatedAt: Number(turn.source.updatedAt) || 0,
      _commandPending: turn.commandPending || null,
      waitingOn: turn.source.projection.waitingOn,
    };
    if (turn.metadata.fallbackInTimeline) {
      delete finishProjection.fallbackModel;
      delete finishProjection.fallbackFrom;
      delete finishProjection.fallbackReason;
      delete finishProjection.fallbackKind;
    }
    const html = renderFinishInfo(finishProjection, turn.turnId);
    if (!html) return '';
    const holder = document.createElement('div');
    holder.innerHTML = html;
    const finish = holder.firstElementChild;
    return finish?.classList.contains('message-finish') ? finish.innerHTML : html;
  },
  renderContextProvenanceHtml,
  contextProvenanceFacts,
  renderProvenanceBlockHtml(block) {
    const value = block.value || {};
    const passive = { ...value };
    const awaiting = !value.mcpLoginHint?.phase || value.mcpLoginHint.phase === 'awaiting_approval';
    if (awaiting) delete passive.mcpLoginHint;
    if (Array.isArray(passive.preferencesLearned)) {
      passive.preferencesLearned = passive.preferencesLearned.filter(item => !item.pending);
      if (!passive.preferencesLearned.length) delete passive.preferencesLearned;
    }
    return (awaiting ? renderMcpLoginHintHtml(value.mcpLoginHint) : '')
      + renderTurnProvenanceHtml(passive)
      + renderPreferenceLearnedHtml(value.preferencesLearned);
  },
  resolveMediaUrl(url) {
    return typeof apiUrl === 'function' && String(url || '').startsWith('/')
      ? apiUrl(url) : String(url || '');
  },
  /* Rich-response figures own their bitmap as an object URL, so they cannot
   * reach the Markdown lightbox through source markup. Same opener, same
   * zoom behavior. */
  previewImage(source) {
    if (typeof openImagePreview === 'function') openImagePreview(source);
  },
  localizedText(key, fallback, values) {
    const localizedValues = values && typeof values === 'object'
      ? { ...values } : values;
    const reasonKey = localizedValues?.reasonKey;
    if (reasonKey && typeof t === 'function') {
      const reason = t(reasonKey);
      if (reason && reason !== reasonKey) localizedValues.reason = reason;
    }
    const translated = typeof t === 'function' ? t(key, localizedValues) : '';
    return translated && translated !== key ? translated : fallback;
  },
  /* Lazy full stop report for one concluded goal run: the fold record only
   * carries the bounded excerpt; fetch the complete text persisted with the
   * durable GoalRun transition. */
  fetchAutopilotRunReport(runId) {
    if (!runId || typeof activeConvId !== 'string' || !activeConvId) {
      return Promise.resolve(null);
    }
    if (!(typeof Api !== 'undefined' && Api.chat?.autopilotReport)) {
      return Promise.resolve(null);
    }
    return Api.chat.autopilotReport(activeConvId, runId)
      .then((result) => (result && typeof result.report === 'string'
        ? { report: result.report } : null))
      .catch(() => null);
  },
  async resumeGoalRun(runId) {
    const [{ createOrchestrationTaskRequestClient }, { installOrchestrationApiClient, resolveOrchestrationApiClient }] = await Promise.all([
      import('../features/orchestration/task-request'),
      import('../features/orchestration/api-client'),
    ]);
    installOrchestrationApiClient(Api);
    const result = await createOrchestrationTaskRequestClient({
      api: resolveOrchestrationApiClient(Api),
    }).resume(runId);
    return { ok: result.ok === true, status: Number(result.status || 0),
      runId: String(result.runId || ''), error: String(result.error || '') };
  },
  roleLabel(turn) {
    const translate = (key, fallback) => {
      const translated = typeof t === 'function' ? t(key) : '';
      return translated && translated !== key ? translated : fallback;
    };
    const initiator = turn?.metadata?.origin?.initiator;
    const originLabels = {
      autopilot: ['initiator.autopilot', 'Autonomous'],
      proactive: ['initiator.proactive', 'Scheduled check'],
      timer: ['initiator.timer', 'Timer'],
      brain: ['initiator.brain', 'Lead dispatch'],
      peer: ['peer.senderLabel', 'Coordination'],
      operator: ['peer.operatorLabel', 'Operator'],
      swarm: ['initiator.swarm', 'Auto-continued'],
    };
    if (originLabels[initiator]) {
      const [key, fallback] = originLabels[initiator];
      return translate(key, fallback);
    }
    if (turn.actor === 'human') {
      return translate('role.you', 'You');
    }
    if (turn.actor === 'virtual_user') {
      return translate('initiator.leadSchedule', 'System sync');
    }
    if (turn.actor === 'assistant') {
      const convId = turn?.source?.conversationId || '';
      const coordRole = typeof runtimeScope !== 'undefined'
        ? runtimeScope.coordinatorRoleForConversation?.(convId) : null;
      if (coordRole === 'router') return translate('world.role.router', 'Global Router');
      if (coordRole === 'watchdog') return translate('world.role.watchdog', 'Watchdog');
      if (coordRole === 'lead' || convId.startsWith('coordinator-')) {
        return translate('coordinator.roleLead', 'Project Lead');
      }
      return 'Agent';
    }
    return {
      planner: 'Planner', critic: 'Critic',
    }[turn.actor] || turn.actor;
  },
  actionLabel(action, turn, actionView) {
    const keys = {
      copy: 'msgAction.copy', inspect: 'msgAction.inspect', review: 'turnReview.title',
      edit: 'msgAction.edit', regenerate: 'msgAction.regen',
      resume: 'msgAction.continue', translate: 'msgAction.translate',
      export: 'msgAction.export', 'promote-decision': 'msgAction.promoteDecision',
      branch: 'branch.add', delete: 'msgAction.delete',
    };
    const fallbacks = {
      copy: 'Copy', inspect: 'Inspect', review: 'Task acceptance', edit: 'Edit', regenerate: 'Regen',
      resume: 'Continue',
      translate: 'Translate', export: 'Export',
      'promote-decision': 'Promote as decision', branch: 'Branch', delete: 'Delete',
    };
    /* A failed turn whose settlement offers no resumable checkpoint still
     * renders the generic 'resume' action; label it for what it does. */
    const labelAction = action === 'resume'
        && actionView?.operation === 'regenerate' ? 'regenerate' : action;
    const key = labelAction === 'translate'
        && turn?.metadata?.translation?.available
        && turn.metadata.translation.displayMode === 'translated'
      ? 'msgAction.original' : (keys[labelAction] || labelAction);
    const translated = typeof t === 'function' ? t(key) : '';
    const fallback = labelAction === 'translate' && key === 'msgAction.original'
      ? 'Original' : (fallbacks[labelAction] || labelAction);
    return translated && translated !== key ? translated : fallback;
  },
  formatTimestamp(timestamp) {
    const value = new Date(timestamp);
    return Number.isNaN(value.getTime()) ? '' : value.toLocaleString([], {
      year: 'numeric', month: '2-digit', day: '2-digit',
      hour: '2-digit', minute: '2-digit',
    });
  },
});

let _planDecisionBarImpl = null;
let _planDecisionBarPromise = null;
let _planDecisionActiveConvId = null;
const _planDecisionBarOptions = {
  translate(key) {
    return typeof t === 'function' ? t(key) : '';
  },
  onContinueDiscussion(conversationId) {
    if (typeof activeConvId !== 'undefined' && activeConvId !== conversationId) return;
    if (typeof setAgentMode === 'function') setAgentMode('plan');
    document.getElementById('userInput')?.focus();
  },
  async onExecute(conversationId, decision, contextMode) {
    const service = runtimeScope.ConversationTurnStore;
    const conv = service?.findConversation?.(conversationId)
      || (typeof conversations !== 'undefined'
        ? conversations.find(item => item?.id === conversationId) : null);
    if (!conv || !service?.executeConversationPlan
        || (typeof activeConvId !== 'undefined'
          && activeConvId !== conversationId)) {
      throw new Error('Conversation execution runtime is unavailable.');
    }
    const config = await _buildConvConfig(conv);
    const hadAutopilot = Boolean(conv.autopilotEnabled);
    await service.executeConversationPlan(
      conv,
      decision.sourceTurnId,
      decision.planId,
      decision.sourceProjectionRevision,
      contextMode,
      config,
    );
    if (typeof activeConvId !== 'undefined' && activeConvId === conversationId) {
      if (typeof _applyAgentModeUI === 'function') _applyAgentModeUI('standard');
      if (typeof _applyFlowUI === 'function') _applyFlowUI('');
      if (typeof _applyImageGenUI === 'function') _applyImageGenUI(false);
      if (hadAutopilot && typeof _disarmAutopilot === 'function') {
        _disarmAutopilot();
      }
      if (typeof updateSendButton === 'function') updateSendButton();
    }
    if (typeof ConvCache !== 'undefined') void ConvCache.put(conv);
  },
  onError(error, conversationId) {
    const conv = runtimeScope.ConversationTurnStore?.findConversation?.(
      conversationId,
    ) || (typeof conversations !== 'undefined'
      ? conversations.find(item => item?.id === conversationId) : null);
    if (conv) {
      void runtimeScope.ConversationTurnStore?.hydrateConversation?.(conv)
        .catch(() => {});
    }
    if (typeof showToast === 'function'
        && (typeof activeConvId === 'undefined'
          || activeConvId === conversationId)) {
      showToast(
        error?.body?.message || error?.message || 'Plan execution failed',
        'error',
      );
    }
  },
};
const _planDecisionBar = {
  activateConversation(conversationId) {
    _planDecisionActiveConvId = conversationId || null;
    _planDecisionBarImpl?.activateConversation(_planDecisionActiveConvId);
  },
  render(node, conversationId, decision) {
    if (_planDecisionBarImpl) {
      _planDecisionBarImpl.render(node, conversationId, decision);
      return;
    }
    if (!_planDecisionBarPromise) {
      _planDecisionBarPromise = loadLazyFeature(
        'planDecisionBar', () => import('../conversation/ui/plan-decision-bar'),
      ).then(({ createPlanDecisionBar }) => {
        _planDecisionBarImpl = createPlanDecisionBar(_planDecisionBarOptions);
        _planDecisionBarImpl.activateConversation(_planDecisionActiveConvId);
        return _planDecisionBarImpl;
      }).catch((error) => {
        _planDecisionBarPromise = null;
        throw error;
      });
    }
    void _planDecisionBarPromise.then((bar) => {
      if (node.isConnected) bar.render(node, conversationId, decision);
    }).catch(() => {});
  },
};

let _paperPreviewChangesImpl = null;
let _paperPreviewChangesPromise = null;
function _ensurePaperPreviewChanges() {
  if (_paperPreviewChangesImpl) return Promise.resolve(_paperPreviewChangesImpl);
  if (!_paperPreviewChangesPromise) {
    _paperPreviewChangesPromise = loadLazyFeature(
      'paperPreviewChanges', () => import('../features/paper/preview-changes'),
    ).then(({ createPaperPreviewChanges }) => {
      _paperPreviewChangesImpl = createPaperPreviewChanges({
        changed(changes) {
          const entry = runtimeScope._paperPreviewReceipts;
          if (typeof entry === 'function') void Promise.resolve(entry(changes)).catch((error) => {
            console.warn('[PaperPreview] feature unavailable:', error);
          });
        },
        discover(conversationId, hint) {
          runtimeScope._paperPreviewDiscover(conversationId, hint);
        },
        activated(conversationId) {
          const entry = featureRegistry._paperPreviewActivate;
          if (typeof entry === 'function') entry(conversationId);
          const conv = runtimeScope.ConversationTurnStore?.findConversation?.(conversationId);
          if (conv?.paperDocument) runtimeScope._paperPreviewDiscover(conversationId);
        },
      });
      return _paperPreviewChangesImpl;
    }).catch((error) => {
      _paperPreviewChangesPromise = null;
      throw error;
    });
  }
  return _paperPreviewChangesPromise;
}
function _stateHasPaperPreviewSignal(conversationId, state) {
  const conv = runtimeScope.ConversationTurnStore?.findConversation?.(conversationId);
  if (conv?.paperDocument || typeof featureRegistry._paperPreviewActivate === 'function') return true;
  const turns = state?.turnsById ? Object.values(state.turnsById) : [];
  for (let i = turns.length - 1; i >= 0; i -= 1) {
    const proj = turns[i]?.projection;
    if (!proj) continue;
    const files = proj.fileChanges?.files || proj.modifiedFileList;
    if (Array.isArray(files)) {
      for (const f of files) {
        if (f?.source === 'overleaf' || (typeof f?.path === 'string' && /\.(?:tex|ltx|bib|cls|sty|bst)$/i.test(f.path))) {
          return true;
        }
      }
    }
    const rounds = proj.toolRounds;
    if (Array.isArray(rounds)) {
      for (const r of rounds) {
        const tn = typeof r?.toolName === 'string' ? r.toolName : '';
        if (tn.startsWith('mcp__overleaf__') || tn.startsWith('paper_')) return true;
      }
    }
  }
  return false;
}
runtimeScope.PaperPreviewPresentation = Object.freeze({
  activateConversation(conversationId) {
    if (_paperPreviewChangesImpl) {
      _paperPreviewChangesImpl.activateConversation(conversationId);
      return;
    }
    if (!conversationId) return;
    const conv = runtimeScope.ConversationTurnStore?.findConversation?.(conversationId);
    if (!conv?.paperDocument && typeof featureRegistry._paperPreviewActivate !== 'function') return;
    void _ensurePaperPreviewChanges().then((impl) => impl.activateConversation(conversationId)).catch(() => {});
  },
  observe(conversationId, state, update) {
    if (_paperPreviewChangesImpl) {
      _paperPreviewChangesImpl.observe(conversationId, state, update);
      return;
    }
    if (!_stateHasPaperPreviewSignal(conversationId, state)) return;
    void _ensurePaperPreviewChanges().then((impl) => {
      impl.activateConversation(activeConvId === conversationId ? conversationId : null);
      impl.observe(conversationId, state, update);
    }).catch(() => {});
  },
});

runtimeScope.PlanDecisionPresentation = Object.freeze({
  activateConversation(conversationId) {
    _planDecisionBar.activateConversation(conversationId || null);
  },
});

let _automationTimeClient = null;
function _loadAutomationTimeClient() {
  if (_automationTimeClient) return Promise.resolve(_automationTimeClient);
  return import('../api/automations').then(({ createAutomationManagementClient }) => {
    if (!_automationTimeClient) _automationTimeClient = createAutomationManagementClient();
    return _automationTimeClient;
  });
}

// Demand-loaded turn review dialog: startup pays zero bytes until opened.
let _turnReviewReal = null;
let _turnReviewLoading = null;
let _turnReviewActiveConvId = null;
function _ensureTurnReviewPresentation() {
  if (_turnReviewReal) return Promise.resolve(_turnReviewReal);
  if (!_turnReviewLoading) {
    _turnReviewLoading = loadLazyFeature(
      'turnReview',
      () => import('../features/turn-review/presentation'),
    ).then(({ createTurnReviewPresentation }) => {
      if (_turnReviewReal) return _turnReviewReal;
      _turnReviewReal = createTurnReviewPresentation({
        activeConversationId: () => typeof getActiveConv === 'function' ? getActiveConv()?.id || null : null,
        load: (convId, turnId, signal) => Api.conversations.turnReview(convId, turnId, signal),
        save: (convId, turnId, command, signal) => Api.conversations.saveTurnReview(convId, turnId, command, signal),
        facts: (convId, signal) => Api.conversations.workingFacts(convId, signal),
        outputs: async (convId, signal) => {
          const value = await Api.artifacts.forConv(convId, signal);
          if (!Array.isArray(value?.artifacts)) throw new Error(t('turnReview.outputsError'));
          return value.artifacts.map(item => ({ id: String(item.id), title: String(item.title || '') }));
        },
        openOutput: id => window.open(Api.artifacts.viewUrl(id), '_blank', 'noopener'),
        text: (key, fallback) => { const value = t(key); return value && value !== key ? value : fallback; },
        reportError: message => { if (typeof showToast === 'function') showToast(message, 'error'); },
      });
      if (_turnReviewActiveConvId) _turnReviewReal.activate(_turnReviewActiveConvId);
      return _turnReviewReal;
    }).catch((error) => {
      _turnReviewLoading = null;
      throw error;
    });
  }
  return _turnReviewLoading;
}
const _turnReviewPresentation = Object.freeze({
  open(convId, turnId) {
    return _ensureTurnReviewPresentation().then((owner) => owner.open(convId, turnId));
  },
  activate(convId) {
    _turnReviewActiveConvId = convId || null;
    _turnReviewReal?.activate(convId);
  },
  observe(convId, turnsById) {
    _turnReviewReal?.observe(convId, turnsById);
  },
  disposeConversation(convId) {
    _turnReviewReal?.disposeConversation(convId);
  },
  destroy() {
    _turnReviewReal?.destroy();
    _turnReviewReal = null;
  },
});
if (typeof retainedCompositionLifecycle !== 'undefined') {
  retainedCompositionLifecycle.add(() => _turnReviewPresentation.destroy());
}

let _postCommitReadFrame = 0;
function _schedulePostCommitReadPhase() {
  if (typeof requestAnimationFrame !== 'function') {
    runtimeScope.renderBackgroundAgents?.();
    _updateScrollToBottomBtn();
    runtimeScope.scheduleRailTracks?.();
    return;
  }
  if (_postCommitReadFrame) return;
  _postCommitReadFrame = requestAnimationFrame(() => {
    _postCommitReadFrame = 0;
    runtimeScope.renderBackgroundAgents?.();
    _updateScrollToBottomBtn();
    runtimeScope.scheduleRailTracks?.();
    runtimeScope.cleanupDetachedWaitBlocks?.();
  });
}

const _conversationSurfaceController = createConversationSurfaceController({
  loadTaskTimePresentations(conversationId, attemptId, signal) {
    return _loadAutomationTimeClient().then((client) => client.presentations(conversationId, attemptId, { signal }));
  },
  taskTimePresentationError(error) {
    debugLog(`[automation-time] ${error?.message || error}`);
  },
  isActive(conversationId) {
    return typeof activeConvId !== 'undefined' && activeConvId === conversationId;
  },
  getContainer() {
    return document.getElementById('chatInner');
  },
  schedule: createAnimationFrameScheduler(globalThis).schedule,
  nativeRenderers: {
    ..._nativeTurnRenderers,
    renderPlanDecision(node, decision, context) {
      _planDecisionBar.activateConversation(context.conversationId);
      _planDecisionBar.render(node, context.conversationId, decision);
    },
  },
  requestInspectorEnabled() {
    return Boolean(
      typeof _featureFlags !== 'undefined' && _featureFlags?.debug_mode,
    );
  },
  /* Settled turns whose projection predates the server-side cost fold have
   * no authoritative msg.cost; renderFinishInfo falls back to calcCostCny,
   * whose micro-batch lands AFTER the render commit. The batch then requests
   * an authoritative re-render, but nothing in the Turn changed, so the
   * surface footer compare would skip the re-render and the ¥ tag never
   * appears. The signature makes the fill visible to that compare. Cache
   * misses return null and simply rejoin the already-queued batch — no extra
   * requests. */
  costSignatureSnapshot: (() => {
    const SETTLED = new Set(['completed', 'interrupted', 'truncated', 'failed']);
    const unpriced = new WeakMap();
    const priced = new WeakMap();
    return function costSignatureSnapshot(state) {
      const signatures = new Map();
      const turnsById = typeof calcCostCny === 'function' ? state?.turnsById : null;
      if (!turnsById) return signatures;
      let list = unpriced.get(turnsById);
      if (!list) {
        list = entityRecordKeys(turnsById).flatMap((id) => {
          const turn = turnsById[id];
          return turn && turn.actor === 'assistant' && SETTLED.has(turn.status)
            && turn.projection && !turn.projection.cost && turn.projection.usage ? [[id, turn]] : [];
        });
        if (isPublishedEntityRecord(turnsById)) unpriced.set(turnsById, list);
      }
      const conv = typeof getConvById === 'function'
        ? getConvById(state?.conversationId || (typeof activeConvId !== 'undefined' ? activeConvId : null))
        : null;
      const fallbackModel = conv?.model || conv?.settings?.model || '';
      const fallbackProvider = conv?.provider_id || conv?.settings?.preferredProviderId || '';
      for (const [id, turn] of list) {
        let value = priced.get(turn);
        if (value === undefined) {
          const p = turn.projection;
          const cost = calcCostCny(
            p.usage,
            p.model || fallbackModel,
            p.providerId || p.provider_id || fallbackProvider,
          );
          if (cost && cost.costCny > 0) priced.set(turn, value = String(cost.costCny));
        }
        if (value !== undefined) signatures.set(id, value);
      }
      return signatures;
    };
  })(),
  getScrollViewport() {
    return document.getElementById('chatContainer');
  },
  windowing: {
    label(direction, count) {
      return t(
        direction === 'earlier' ? 'chat.loadEarlierTurns' : 'chat.loadLaterTurns',
        { n: count },
      );
    },
    blockLabel(count) {
      return t('chat.loadEarlierBlocks', { n: count });
    },

    historyStatusLabel(state) {
      return t(state === 'loading' ? 'chat.historyLoading' : 'chat.historyFailed');
    },

    historyRetryLabel() { return t('chat.historyRetry'); },
  },
  roundOutlineLabel(key, n) {
    return t(key, { n });
  },
  transportNoticeLabel(state) {
    const keys = {
      recovering: 'sync.transportRecovering',
      degraded: 'sync.transportDegraded',
      offline: 'sync.transportOffline',
    };
    if (state === 'recovering') {
      const failure = getActiveConv()?._conversationSyncFailure;
      if (failure) {
        // Keep the banner on one readable line: the typed envelope lives in
        // the toast/log, the first line carries the human reason.
        return t('sync.transportLoadFailed', {
          reason: String(failure).split('\n')[0],
        });
      }
    }
    return t(keys[state] || 'sync.transportRecovering');
  },
  onIntent(intent) {
    const conv = typeof getActiveConv === 'function' ? getActiveConv() : null;
    if (!conv || conv.id !== intent.conversationId) return;
    if (intent.type === 'load-earlier-turns' && intent.laneId) {
      return runtimeScope.ConversationTurnStore?.loadConversationTurnPage?.(
        conv, intent.laneId, intent.beforeOrdinal, intent.limit,
      );
    }
    if (intent.type === 'remove-queue' && intent.queueId) {
      void _removeNativeQueueItem(conv, intent.queueId);
      return;
    }
    if (intent.type === 'open-project-brain') {
        if (typeof runtimeScope.openProjectBrain === 'function') {
          runtimeScope.openProjectBrain();
        }
      return;
    }
    if (intent.type === 'open-conversation' && intent.operation) {
      if (typeof loadConversation === 'function') loadConversation(intent.operation);
      return;
    }
    if (intent.type === 'open-compaction' && intent.operation) {
        if (typeof runtimeScope.openCompactionViewer === 'function') {
          runtimeScope.openCompactionViewer(conv.id, intent.operation);
      }
      return;
    }
    if (intent.type === 'cancel-image-generation') {
      runtimeScope._igCancelGeneration?.();
      return;
    }
    if (intent.type === 'open-artifact' && intent.operation) {
      runtimeScope.Artifacts?.open?.(intent.operation);
      return;
    }
    const safeAttachmentUrl = (value, allowImageData) => {
      const raw = typeof value === 'string' ? value.trim() : '';
      if (/^(?:https?:|blob:)/i.test(raw)) return raw;
      // Root-relative API URLs must carry the deployment BASE_PATH (same as
      // the renderer's resolveMediaUrl port), or the modal requests them
      // from the server root and 404s when the app is served under a subpath.
      if (raw.startsWith('/')) {
        return typeof apiUrl === 'function' ? apiUrl(raw) : raw;
      }
      if (/^\.\.?\//.test(raw)) return raw;
      return allowImageData && /^data:image\/(?:avif|gif|jpe?g|png|webp);base64,/i.test(raw)
        ? raw : '';
    };
    /* Injection-lane (steer/peer) thumbnails carry their own previewSource
     * and need no positional attachments lookup or turn-scoped projection;
     * open them before the turn guard so a direct source still reaches the
     * lightbox. */
    if (intent.type === 'preview-image' && typeof intent.previewSource === 'string') {
      const source = safeAttachmentUrl(intent.previewSource, true);
      if (source && typeof openImagePreview === 'function') openImagePreview(source);
      return;
    }
    if (!intent.turnId) return;
    if (intent.type === 'open-diff-drawer') {
      runtimeScope.openDiffReviewDrawer?.({ turnId: intent.turnId });
      return;
    }
    if (intent.type === 'resume-file-undo' || intent.type === 'resume-file-redo') {
      if (intent.fileChangesRequest) {
        void _mutateNativeTurnFiles(
          conv,
          intent.turnId,
          intent.type === 'resume-file-undo' ? 'undo' : 'redo',
          intent.fileChangesRequest,
        );
      }
      return;
    }
    if (intent.type === 'undo-turn-files' || intent.type === 'redo-turn-files') {
      void _mutateNativeTurnFiles(
        conv,
        intent.turnId,
        intent.type === 'undo-turn-files' ? 'undo' : 'redo',
      );
      return;
    }
    const resolved = _nativeTurnState(conv, intent.turnId);
    const transientTurn = runtimeScope.ConversationTransientTurns?.get?.(
      conv.id, intent.turnId,
    );
    if (!resolved && !transientTurn) return;
    if (intent.type === 'review' && resolved?.turn?.actor === 'assistant' && resolved.turn.laneId === 'main') {
      void _turnReviewPresentation.open(conv.id, intent.turnId); return;
    }
    const projection = resolved?.turn?.projection || transientTurn?.projection || {};
    const attachmentIndex = Number.parseInt(intent.operation || '', 10);
    if (intent.type === 'toggle-branch' && intent.laneId) {
      if (intent.operation === 'open') {
        _openNativeBranchComposer(conv, intent.turnId, intent.laneId);
      } else {
        _closeNativeBranchComposer(false);
      }
      return;
    }
    else if (intent.type === 'delete-branch' && intent.laneId) {
      void _deleteNativeBranch(conv, intent.turnId, intent.laneId);
    }
    else if (intent.type === 'stop-branch' && intent.laneId) {
      _stopNativeBranch(conv, intent.laneId);
    }
    else if (intent.type === 'preview-image'
        && (typeof intent.previewSource === 'string'
          || Number.isInteger(attachmentIndex))) {
      /* Injection-lane (steer/peer) thumbnails carry their own previewSource;
       * ordinary bubble images resolve through the positional images[] index. */
      const source = typeof intent.previewSource === 'string'
        ? safeAttachmentUrl(intent.previewSource, true)
        : safeAttachmentUrl(
          projection.images?.[attachmentIndex]?.preview, true,
        );
      if (source && typeof openImagePreview === 'function') openImagePreview(source);
    }
    else if (intent.type === 'preview-generated-image'
        && Number.isInteger(attachmentIndex)) {
      const source = safeAttachmentUrl(
        projection.imageGeneration?.results?.[attachmentIndex]?.imageUrl, true,
      );
      if (source && typeof openImagePreview === 'function') openImagePreview(source);
    }
    else if (intent.type === 'retry-image-generation'
        && Number.isInteger(attachmentIndex)) {
      runtimeScope._igRetryGenerationTurn?.(conv, intent.turnId, attachmentIndex);
    }
    else if (intent.type === 'open-media' && intent.operation) {
      const mediaAttachment = projection.attachments?.find(
        (item) => item?.attachmentId === intent.operation,
      );
      const isImage = mediaAttachment?.kind === 'image'
        || /^image\//i.test(String(mediaAttachment?.mimeType || ''));
      const source = safeAttachmentUrl(mediaAttachment?.sourceUrl, isImage);
      if (source && isImage && typeof openImagePreview === 'function') openImagePreview(source);
      else if (source && typeof openVideoUrl === 'function') openVideoUrl(source);
    }
    else if (intent.type === 'open-video' && Number.isInteger(attachmentIndex)) {
      const videoEntry = projection.videos?.[attachmentIndex];
      const source = safeAttachmentUrl(
        videoEntry?.sourceUrl || videoEntry?.video_url, false,
      );
      if (source && typeof openVideoUrl === 'function') openVideoUrl(source);
    }
    else if (intent.type === 'preview-document' && Number.isInteger(attachmentIndex)) {
      const documentAttachment = projection.pdfTexts?.[attachmentIndex];
      if (documentAttachment && typeof openTextPreview === 'function') {
        openTextPreview(
          documentAttachment.name || 'Document',
          `${documentAttachment.pages || '?'} pages`,
          documentAttachment.text || '',
        );
      }
    }
    else if (intent.type === 'copy' && typeof _safeClipboardWrite === 'function') {
      const translatedSegments = (projection.segments || []).filter(segment =>
        (segment.type === 'text' || segment.type === 'thinking')
          && segment.translatedText).map(segment => segment.translatedText);
      const copyText = intent.operation === 'copy-translated'
        ? (projection.translatedContent || translatedSegments.join('\n\n')
          || projection.content || '')
        : (projection.originalContent || projection.content || '');
      _safeClipboardWrite(copyText)
        .then(() => _flashTurnCopyFeedback(intent.turnId))
        .catch(() => {});
    }
    else if (intent.type === 'copy-block' && intent.blockId
        && typeof _safeClipboardWrite === 'function') {
      /* Per-block copy: resolve the exact segment the button belongs to.
       * The turn-level Copy above only reaches projection.content (the final
       * answer); mid-turn prose lives on its own text segment. */
      const segment = (projection.segments || []).find(item =>
        item && item.blockId === intent.blockId && item.type === 'text');
      if (segment) {
        const actor = (resolved?.turn || transientTurn)?.actor;
        const terminalish = Boolean(segment.terminal || segment.deliverable);
        const authoritative = terminalish
          ? (projection.content ?? segment.text) : segment.text;
        const humanOriginal = actor === 'human' && terminalish
          ? projection.originalContent : undefined;
        const original = humanOriginal || authoritative || '';
        const translated = humanOriginal ? authoritative
          : (segment.translatedText
            || (terminalish ? projection.translatedContent : undefined));
        const blockText = intent.operation === 'copy-translated' && translated
          ? translated : original;
        _safeClipboardWrite(blockText)
          .then(() => _flashTurnCopyFeedback(intent.turnId, intent.blockId))
          .catch(() => {});
      } else if (intent.blockId.startsWith('coordinator-report:')) {
        /* A Coordinator report read inside the reply that published it keeps
         * its own Turn: copy that report, never the hosting reply. */
        const report = _nativeTurnState(conv, intent.blockId.slice('coordinator-report:'.length))
          ?.turn?.projection || {};
        const reportText = intent.operation === 'copy-translated' && report.translatedContent
          ? report.translatedContent : (report.content || '');
        _safeClipboardWrite(reportText)
          .then(() => _flashTurnCopyFeedback(intent.turnId, intent.blockId))
          .catch(() => {});
      }
    }
    else if (intent.type === 'inspect' && intent.operation
        && typeof runtimeScope.openRequestInspectorForTask === 'function') {
      void runtimeScope.openRequestInspectorForTask(intent.operation);
    }
    else if (intent.type === 'edit') {
      void _editNativeTurn(conv, intent.turnId);
    }
    else if (intent.type === 'regenerate') {
      void _regenerateNativeInput(conv, intent.turnId);
    }
    else if (intent.type === 'resume' && intent.operation) {
      void _operateNativeTurn(conv, intent.turnId, intent.operation);
    }
    else if (intent.type === 'use-configured-fallback') {
      const phase = resolved?.state?.livePhase;
      const offer = configuredFallbackPhaseOffer(
        phase, resolved?.turn, _registeredFallbackRoute(conv.id),
      );
      if (offer) void _explicitFallbackRecovery.use(offer);
    }
    else if (intent.type === 'retry-configured-fallback') {
      const retry = _explicitFallbackRecovery.retryOffer();
      if (retry?.conversationId === conv.id && retry.turnId === intent.turnId) {
        void _explicitFallbackRecovery.retry();
      }
    }
    else if (intent.type === 'translate') {
      void _runManualTurnTranslation(
        conv, intent.turnId, projection.content || '',
      );
    }
    else if (intent.type === 'export') {
      if (typeof ExportImages !== 'undefined') {
        ExportImages.exportMessageWithPreview(intent.turnId);
      }
    }
    else if (intent.type === 'promote-decision') {
      void _promoteNativeDecision(conv, intent.turnId, projection);
    }
    else if (intent.type === 'branch') void _createNativeBranch(conv, intent.turnId);
    else if (intent.type === 'delete') void _deleteNativeTurn(conv, intent.turnId);
  },
  onConversationMounted(conv) {
    _turnReviewPresentation.activate(conv.id);
    runtimeScope.Artifacts?.activateConversation?.(conv);
  },
  afterConversationCommit(conv, state, _force, viewModel, mountedTurnIds) {
    if (conversationReview.viewed(conv.id,
      runtimeScope.ConversationTurnRead.ordered(conv),
      mountedTurnIds)) renderConversationList();
    /* A cold selection commits its empty state before the snapshot lands.
     * Its served model is still unknown there, so the notice the selection
     * held keeps the composer still until a commit with Turns replaces it. */
    const awaitingSnapshot = conv._turnSnapshotRequired && !viewModel?.mainLane?.turns?.length;
    if (!awaitingSnapshot) {
      renderComposerModelNotice(document.getElementById('composerModelNotice'), viewModel, {
        localizedText: (key, fallback, values) => {
          const label = t(key, values);
          return label && label !== key ? label : undefined;
        },
      });
    }

    runtimeScope.ConversationTurnStore?.notifyRenderedState?.(
      conv.id, state,
      mountedTurnIds,
    );
    /* Defer layout-reading post-commit work (scroll-to-bottom button,
     * background agent dock mount, and context-rail track geometry) into a
     * single coalesced rAF read phase so DOM writes never trigger synchronous
     * forced reflow inside the same commit task. */
    _schedulePostCommitReadPhase();
    if (typeof buildTurnNav === 'function') buildTurnNav(conv);
    if (typeof _cvRefreshContextGauge === 'function') _cvRefreshContextGauge();
    if (typeof reconcileTurnInlineEditors === 'function') {
      reconcileTurnInlineEditors();
    }
    runtimeScope.syncConversationDock?.();
  },
});

const _conversationTransientTurnOverlay = createTransientTurnOverlay();

runtimeScope.ConversationSurfacePresentation = Object.freeze({
  activateConversation(conversationId) {
    _turnReviewPresentation.activate(conversationId || null);
  },
  isMounted(conversationId) {
    return _conversationSurfaceController.isMounted(conversationId);
  },
  ownsConversation(conversationId) {
    return _conversationSurfaceController.ownsConversation(conversationId);
  },
  revealTurn(conversationId, turnId, target) {
    return _conversationSurfaceController.revealTurn(conversationId, turnId, target);
  },
  isNearLatest(threshold) {
    return _conversationSurfaceController.isNearLatest(threshold);
  },
  followLatest(intent) {
    _conversationSurfaceController.followLatest(intent);
  },
  setTranslationActivity(conversationId, turnId, activity) {
    _conversationSurfaceController.setTranslationActivity(
      conversationId, turnId, activity || null,
    );
  },
  setExpandedBranchLane(conversationId, laneId) {
    _conversationSurfaceController.setExpandedBranchLane(conversationId, laneId || null);
  },
});

function _conversationReadState(conversationOrId) {
  const conversationId = typeof conversationOrId === 'string'
    ? conversationOrId : conversationOrId?.id;
  return conversationId
    ? runtimeScope.ConversationTurnStore?.readRuntimeState?.(conversationId) || null
    : null;
}

/* Ports of the one ask_human answer control (rich-response/guidance-answer.ts) for one question's Turn:
 * the classic card answers in the open conversation; a card outside it (the studio person panel) first
 * opens that conversation so the quoted chat reply leaves through the same composer and send pipeline. */
function _guidanceAnswerPorts(conversationId, turnId, replyInChat, options = {}) {
  return createAuthenticatedChoiceInteractionPorts({
    conversationId, turnId,
    commandId: createTurnCommandId,
    text: (key, fallback) => { const value = typeof t === 'function' ? t(key) : ''; return value && value !== key ? value : fallback; },
    replyInChat,
    displayTranslation: (request) => _guidanceDisplayTranslation(request),
    deferDisplayTranslation: Boolean(options.deferDisplayTranslation),
  });
}
runtimeScope.guidanceAnswerPorts = (conversationId, turnId, options) => _guidanceAnswerPorts(
  conversationId, turnId, async (request) => {
    if (getActiveConv()?.id !== request.conversationId) await loadConversation(request.conversationId);
    return replyToGuidanceInChat(request);
  }, options);

/* A question card reads in the conversation's language: when the conversation translates, the question
 * and its options are shown translated (EN->CN, the same browser translation the retained question
 * overlay uses, cached in its presentation store); null leaves them as written. */
const _GUIDANCE_TRANSLATION_SEPARATOR = '\n‖‖‖\n';
async function _guidanceDisplayTranslation({ conversationId, guidanceId, question, options, descriptions }) {
  if (typeof document !== 'undefined'
      && document.body?.dataset?.workspace === 'world'
      && (!document.body?.dataset?.conversationDock || document.body?.dataset?.conversationDock === 'closed')) {
    return null;
  }
  const conv = conversations.find(item => item?.id === conversationId);
  if (!conv || !convAutoTranslate(conv)) return null;
  const project = (state) => state?.translatedQuestion ? {
    question: state.translatedQuestion,
    options: options.map((option, index) => state.translatedOptions?.[index]?.label || option),
    descriptions: descriptions.map((text, index) => state.translatedOptions?.[index]?.description || text),
  } : null;
  const known = project(humanGuidancePresentation.read(conversationId, guidanceId));
  if (known) return known;
  const parts = [question, ...options.flatMap((option, index) => [option, descriptions[index] || ''])];
  // A question already written in the target language is its own display copy; translating it would
  // spend a model call and hold the card's first paint for a result identical to the original.
  try {
    if (await _isAlreadyInTarget(parts.filter(Boolean).join(' '), 'Chinese')) return null;
  } catch {
    // Detection is an optimization; a failed probe falls through to the translator.
  }
  const translated = String(await _callTranslateAPI(parts.join(_GUIDANCE_TRANSLATION_SEPARATOR), 'Chinese', 'English') || '')
    .split(/\n?‖‖‖\n?/);
  if (!translated[0]) return null;
  const translatedOptions = options.map((_option, index) => ({
    ...(translated[1 + index * 2] ? { label: translated[1 + index * 2] } : {}),
    ...(translated[2 + index * 2] && descriptions[index] ? { description: translated[2 + index * 2] } : {}),
  }));
  return project(humanGuidancePresentation.patch(conversationId, guidanceId, {
    translating: false, translatedQuestion: translated[0], translatedOptions,
  }));
}

runtimeScope.ConversationTurnRead = Object.freeze({
  state: _conversationReadState,
  activeAttemptIds(conversationOrId) {
    return activeConversationAttemptIds(_conversationReadState(conversationOrId));
  },
  activeMainAttemptId(conversationOrId) {
    return activeMainConversationAttemptId(_conversationReadState(conversationOrId));
  },
  ordered(conversationOrId, laneId) {
    return orderedConversationTurns(
      _conversationReadState(conversationOrId), laneId || 'main',
    );
  },
  latest(conversationOrId, predicate, laneId) {
    return latestConversationTurn(
      _conversationReadState(conversationOrId), predicate, laneId || 'main',
    );
  },
  hasActor(conversationOrId, actor, laneId) {
    return conversationHasActor(
      _conversationReadState(conversationOrId), actor, laneId || 'main',
    );
  },
});

const _backgroundActivityEvidenceChanged = (state, update) => (
  runtimeScope._backgroundActivityEvidenceChangedImpl
    ? runtimeScope._backgroundActivityEvidenceChangedImpl(state, update)
    : false
);
let _lastSurfaceComp = null;
function _bridgeComposedUpdate(conv, state, transientState, presentationState, repaint) {
  const prev = _lastSurfaceComp;
  const ids = runtimeScope.ConversationSwarmPresentation?.overlaidTurnIds?.(presentationState) || [];
  _lastSurfaceComp = conv?.id ? { convId: conv.id, state, presentationState, plain: transientState === state, ids } : null;
  const u = repaint?.update;
  if (!u || presentationState === state || !prev || prev.convId !== conv?.id || u.previousState !== prev.state
      || !u.changes || u.changes.reset || transientState !== state || !prev.plain || ids.length !== prev.ids.length) {
    return repaint || {};
  }
  const dirty = new Set(u.changes.turnIds);
  const prevSet = new Set(prev.ids);
  if (!ids.every((id) => prevSet.has(id) && (dirty.has(id) || presentationState.turnsById[id] === prev.presentationState.turnsById[id]))) {
    return repaint || {};
  }
  return { ...repaint, update: { ...u, previousState: prev.presentationState } };
}
function _renderConversationSurfaceState(conv, state, repaint) {
  _pageCrashJournal.noteContext();

  // The reducer receipt (store-driven renders only) lets both observers skip
  // Turns a transition did not write.
  const update = repaint?.update;
  if (_backgroundActivityEvidenceChanged(state, update)) runtimeScope.refreshBackgroundActivity?.();
  if (conv && !conv._localOnly) {
    runtimeScope.CompactionHistoryState?.observe?.(
      conv.id, conversationCompactionArchiveIds(state, update),
    );
  }
  const transientState = _conversationTransientTurnOverlay.compose(state);
  const presentationState = runtimeScope.ConversationSwarmPresentation?.compose?.(
    conv, state, transientState,
  ) || transientState;
  const effectiveRepaint = _bridgeComposedUpdate(
    conv, state, transientState, presentationState, repaint,
  );
  return _conversationSurfaceController.render(
    conv,
    presentationState,
    effectiveRepaint,
  );
}

runtimeScope.ConversationTransientTurns = Object.freeze({
  upsert(conv, turn) {
    if (!conv || !turn) return false;
    _conversationTransientTurnOverlay.upsert(turn);
    const store = runtimeScope.ConversationTurnStore?.ensureRuntimeStore?.(conv.id);
    return store ? _renderConversationSurfaceState(conv, store.getState()) : false;
  },
  remove(conv, turnId) {
    if (!conv || !turnId) return false;
    const removed = _conversationTransientTurnOverlay.remove(conv.id, turnId);
    const store = runtimeScope.ConversationTurnStore?.ensureRuntimeStore?.(conv.id);
    if (store) _renderConversationSurfaceState(conv, store.getState());
    return removed;
  },
  replace(conv, previousTurnId, turn) {
    if (!conv || !turn) return false;
    if (previousTurnId && previousTurnId !== turn.turnId) {
      _conversationTransientTurnOverlay.remove(conv.id, previousTurnId);
    }
    _conversationTransientTurnOverlay.upsert(turn);
    const store = runtimeScope.ConversationTurnStore?.ensureRuntimeStore?.(conv.id);
    return store ? _renderConversationSurfaceState(conv, store.getState()) : false;
  },
  get(conversationId, turnId) {
    return _conversationTransientTurnOverlay.get(conversationId, turnId);
  },
  clear(conversationId) {
    _conversationTransientTurnOverlay.clear(conversationId);
  },
});

/* Sole repaint bridge for retained feature modules. A side effect may request
 * convergence, but only the authoritative keyed Surface may write chat DOM. */
runtimeScope.renderAuthoritativeConversationSurface = function (conversationId, repaint) {
  const service = runtimeScope.ConversationTurnStore;
  const conv = typeof conversations !== 'undefined'
    ? conversations.find(item => item?.id === conversationId) : null;
  if (!service || !conv) return false;
  const store = service.ensureRuntimeStore(conversationId);
  const state = store?.getState?.();
  if (!state || (!store._snapshotLoaded
      && entityRecordKeys(state.turnsById || {}).length === 0)) return false;
  return _renderConversationSurfaceState(conv, state, repaint);
};

/* Retained feature modules may request convergence, but never choose a DOM
 * renderer. If a snapshot is already present this commits synchronously;
 * otherwise one coalesced hydration feeds TurnStore and Surface. */
runtimeScope.requestAuthoritativeConversationRender = function (
  conversationId, repaint,
) {
  if (runtimeScope.renderAuthoritativeConversationSurface(
    conversationId, repaint || {},
  )) return true;
  const service = runtimeScope.ConversationTurnStore;
  const conv = service?.findConversation?.(conversationId)
    || (typeof conversations !== 'undefined'
      ? conversations.find(item => item?.id === conversationId) : null);
  if (!service?.ensureRuntimeStore || !conv) return false;
  const store = service.ensureRuntimeStore(conversationId);
  const state = store?.getState?.();
  const rendered = state
    ? _renderConversationSurfaceState(conv, state, repaint || {}) : false;
  if (store?._snapshotLoaded || conv._localOnly) return Boolean(rendered);
  if (!service.hydrateConversation) return Boolean(rendered);
  Promise.resolve(service.hydrateConversation(conv)).catch((error) => {
    console.warn(
      '[ConversationSurface] authoritative render hydration failed:',
      error?.message || error,
    );
  });
  return true;
};

(function installConversationTurnStore(global) {
  'use strict';
  const _mountedTurnNodeById = new Map();
  let _mountedTurnCacheConvId = '';
  function _findMountedTurnNode(conversationId, turnId) {
    if (activeConvId !== conversationId) return null;
    const chatInner = document.getElementById('chatInner');
    if (!chatInner) return null;
    if (_mountedTurnCacheConvId !== conversationId) {
      _mountedTurnNodeById.clear();
      _mountedTurnCacheConvId = conversationId;
    }
    const cached = _mountedTurnNodeById.get(turnId);
    if (cached && cached.isConnected
        && cached.getAttribute('data-turn-id') === turnId
        && chatInner.contains(cached)) {
      return cached;
    }
    const found = chatInner.querySelector(`[data-turn-id="${CSS.escape(turnId)}"]`) || null;
    if (found) _mountedTurnNodeById.set(turnId, found);
    else _mountedTurnNodeById.delete(turnId);
    return found;
  }
  runtimeScope.ConversationTurnStore = createConversationTurnRuntime({
    api: conversationSyncApi,
    streamClientId: requiredApiTransport.pageRequestId(),

    snapshotViewport: (() => {
      let cachedWidth = 0;
      let cachedHeight = 0;
      let observedPane = null;
      let resizeObserver = null;
      const ensureObserved = (pane) => {
        if (!pane || pane === observedPane) return;
        observedPane = pane;
        if (typeof ResizeObserver === 'function') {
          if (!resizeObserver) {
            resizeObserver = new ResizeObserver((entries) => {
              const box = entries?.[0]?.contentRect;
              if (box) {
                cachedWidth = box.width > 0 ? Math.round(box.width) : 0;
                cachedHeight = box.height > 0 ? Math.round(box.height) : 0;
              }
            });
            if (typeof retainedCompositionLifecycle !== 'undefined') {
              retainedCompositionLifecycle.add(() => { resizeObserver?.disconnect(); resizeObserver = null; observedPane = null; });
            }
          } else {
            resizeObserver.disconnect();
          }
          resizeObserver.observe(pane);
        }
      };
      return function snapshotViewport() {
        const pane = document.getElementById('chatContainer');
        ensureObserved(pane);
        return {
          width: cachedWidth || window.innerWidth,
          height: cachedHeight || window.innerHeight,
        };
      };
    })(),
    findConversation(conversationId) {
      if (typeof conversations === 'undefined' || !Array.isArray(conversations)) return null;
      return conversations.find(item => item?.id === conversationId) || null;
    },
    persist: _throttledTurnCachePut,
    onConversationInvalidated(conversationId) {
      _conversationSurfaceController.invalidateTaskTimePresentations(conversationId);
    },
    onStateApplied(conv, state, update) {
      _turnReviewPresentation.observe(conv.id, state.turnsById);
      /* The main lane is kept in ordinal order, so its latest reviewed reply is
       * the whole review input; reading it from the end leaves the rest of a
       * long transcript untouched on every streamed event. */
      const reviewed = latestConversationTurn(state,
        (turn) => isReviewedReply(conv.id, turn), 'main');
      conversationReview.observe(conv.id, reviewed ? [reviewed] : []);
      if (activeConvId === conv.id) runtimeScope.PaperPreviewPresentation.activateConversation(conv.id);
      runtimeScope.PaperPreviewPresentation.observe(conv.id, state, update);
    },
    onDebugFrame(conversationId, frame) {
      /* Durable evidence frames (turn_lifecycle _DEBUG_EVIDENCE_EVENTS).
       * Route to the debug presenter, which is demand-loaded: the port is
       * only installed once the debug panel / Request Inspector chunk has
       * loaded, so a frame that lands before then is a clean no-op (the
       * panel's cold path /debug-messages covers a later open). */
      try {
        runtimeScope.DebugPresentationState?.ingestEvidenceFrame?.(
          conversationId, frame,
        );
      } catch (error) {
        console.warn('[debug-panel] evidence frame failed:',
          frame && frame.type, error);
      }
    },
    isActive(conv) {
      return typeof activeConvId !== 'undefined' && activeConvId === conv.id;
    },
    isDomStale(conv) {
      return typeof activeConvId !== 'undefined' && activeConvId === conv.id
        && !_conversationSurfaceController.ownsConversation(conv.id);
    },
    applySettings(conv, settings, projection) {
      const previousPaper = JSON.stringify(conv.paperDocument || null);
      if (typeof _applySettingsToConv === 'function') _applySettingsToConv(conv, settings, projection);
      if (activeConvId === conv.id && previousPaper !== JSON.stringify(conv.paperDocument || null)) {
        runtimeScope._paperPreviewDiscover(conv.id);
      }
    },
    applySnapshotMetadata(conv, snapshot) {
      // A successful snapshot is the one fact that clears a prior open
      // failure; health alone cannot prove the projection was replaced.
      conv._conversationSyncFailure = '';
      void runtimeScope.Artifacts?.hydrateConversation?.(
        conv,
        typeof snapshot?.hasArtifacts === 'boolean'
          ? snapshot.hasArtifacts : undefined,
      );
    },
    renderState(conv, state, repaint) {
      return _renderConversationSurfaceState(conv, state, repaint);
    },
    getTurnMountToken: (() => {
      const tracker = createTurnMountTracker({
        root: typeof document === 'undefined'
          ? undefined
          : (document.getElementById('chatContainer') || document),
        observer: typeof MutationObserver === 'function' ? MutationObserver : undefined,
        findTurn: _findMountedTurnNode,
      });
      if (typeof retainedCompositionLifecycle !== 'undefined') {
        retainedCompositionLifecycle.add(() => tracker.destroy());
      }
      return tracker.getToken;
    })(),
    isTurnMounted(conversationId, turnId) {
      const node = _findMountedTurnNode(conversationId, turnId);
      if (!node || !node.isConnected || node.hidden) return false;
      // O(1) visibility check matching 01-workspace-dock.css / 38-devices-pill.css
      // without invoking node.checkVisibility() (which forces synchronous Blink style recalc).
      const body = document.body;
      const ws = body?.dataset?.workspace;
      if ((ws === 'world' && body?.dataset?.conversationDock !== 'chat')
          || ws === 'devices'
          || (!ws && document.documentElement?.dataset?.landing === 'world')) {
        return false;
      }
      return !node.closest('[hidden]');
    },
    disposeRenderedState(conversationId) {
      if (_mountedTurnCacheConvId === conversationId) {
        _mountedTurnNodeById.clear();
        _mountedTurnCacheConvId = '';
      }
      if (_lastSurfaceComp?.convId === conversationId) _lastSurfaceComp = null;
      _turnReviewPresentation.disposeConversation(conversationId);
      const modelNotice = document.getElementById('composerModelNotice');
      if (modelNotice?.dataset.conversationId === conversationId) {
        renderComposerModelNotice(modelNotice, null);
      }
      const state = runtimeScope.ConversationTurnRead?.state?.(conversationId);
      if (typeof clearFinishInfoPresentation === 'function') {
        clearFinishInfoPresentation(entityRecordKeys(state?.turnsById || {}));
      }
      humanGuidancePresentation.clearConversation(conversationId);
      _conversationSurfaceController.disposeConversation(conversationId);
      _conversationTransientTurnOverlay.clear(conversationId);
    },
    deferTerminalRelease: typeof global.requestAnimationFrame === 'function'
      ? (release) => global.requestAnimationFrame(() =>
          global.requestAnimationFrame(() => release()))
      : undefined,
    onStopUnconfirmed() {
      if (typeof showToast === 'function') showToast('停止请求未确认，请重试', 'warning');
    },
    buildNavigation(conv) {
      // When a Surface paint is already pending, afterConversationCommit will
      // update the scroll-to-bottom button and turn nav immediately after the
      // DOM commits — avoiding a duplicate pre-rAF synchronous layout read.
      if (conv?.id && !_conversationSurfaceController.ownsConversation(conv.id)) return;
      _updateScrollToBottomBtn();
      if (typeof buildTurnNav === 'function') buildTurnNav(conv);
    },
    renderConversationList: typeof requestConversationListRender === 'function'
      ? requestConversationListRender : undefined,
    updateSendButton: typeof updateSendButton === 'function'
      ? updateSendButton : undefined,
    onTurnSettled(conv, turn) {
      runtimeScope._maybeAutoGenerateTitleForSettledTurn?.(conv, turn);
    },
    onProtocolError(error) {
      console.warn('[ConversationSync] stream protocol error:', error && error.message);
    },
    onResyncError(error, turnId) {
      console.warn('[ConversationSync] snapshot recovery failed for turn',
                   turnId, error?.message || error);
    },
    onHealth(conversationId) {
      if (typeof renderConversationList === 'function') renderConversationList();
      if (conversationId === activeConvId) {
        runtimeScope.requestAuthoritativeConversationRender?.(
          conversationId, { force: false, forceScroll: false },
        );
      }
    },
  });
  runtimeScope.createTurnState = runtimeScope.ConversationTurnStore.emptyState;
  runtimeScope.reduceTurnState = runtimeScope.ConversationTurnStore.reducer;
})(window);
/* ===== migrated source: main/main_conv_lifecycle.js ===== */
/**
 * Responsibility: retained conversation shell create/open/delete/clone lifecycle.
 * Entry points: newChat, loadConversation, deleteConversation, duplicateConversation.
 * Dependencies: precomposed runtimeScope, catalog/settings/UI adapters; runs before main.js.
 */

/* Compose an informative one-string toast for a failed conversation open.
 * The transport already carries the server's typed failure (error envelope /
 * RFC 7807 problem) on the thrown ApiError; showing only ``error.message``
 * collapsed every failure class into the bare bilingual kind title
 * ("内部错误 / Internal error") with zero recovery signal. Append the
 * occurrence detail (typed violation, storage code, exception class) so the
 * actual error type always reaches the user. */
function _conversationLoadFailureText(error) {
  const envelope = (typeof normalizeErrorEnvelope === 'function')
    ? normalizeErrorEnvelope(
        (error && typeof error === 'object' && error.envelope)
        || (error && typeof error === 'object' && error.body && error.body.error)
        || null)
    : null;
  const problem = (error && typeof error === 'object' && error.problem) || null;
  const headline = (error && error.message)
    || (envelope && typeof errorEnvelopeMessage === 'function'
      ? errorEnvelopeMessage(envelope) : '') || '';
  const detail = (envelope && envelope.detail)
    || (problem && typeof problem.detail === 'string' ? problem.detail : '')
    || '';
  const base = String(headline || '').trim() || 'Conversation failed to load';
  const extra = String(detail || '').trim();
  const withDetail = (extra && !base.includes(extra)) ? `${base}\n${extra}` : base;
  const requestId = error && typeof error.requestId === 'string'
    ? error.requestId : '';
  return error?.status === 500 && requestId && !withDetail.includes(requestId)
    ? `${withDetail}\nRequest ID: ${requestId}` : withDetail;
}

// A stale last-active id (deleted conversation, owner switch, cleared server
// state) is normal boot input, not a user-visible failure. Only the explicit
// navigation path may toast a missing conversation.
function _conversationNotFound(error) {
  const status = Number(
    (error && (error.status || (error.problem && error.problem.status))) || 0,
  );
  return status === 404
    || /conversation not found/i.test(String((error && error.message) || ''));
}

function _forgetRestoredConversation(id) {
  conversations = conversations.filter(conversation => conversation.id !== id);
  try { ConvCache.remove(id); } catch (_) { /* cache is best-effort */ }
  try {
    if (sessionStorage.getItem('tofu_activeConvId') === id) {
      sessionStorage.removeItem('tofu_activeConvId');
    }
  } catch (_) { /* storage disabled */ }
  try {
    if (localStorage.getItem('tofu_lastActiveConvId') === id) {
      localStorage.removeItem('tofu_lastActiveConvId');
    }
  } catch (_) { /* storage disabled */ }
  renderConversationList();
}

function _recoverRestoredConversation(id) {
  // The user may have chosen another conversation while the exact fetch was
  // in flight; never yank them back to the boot fallback.
  if (activeConvId && activeConvId !== id) return;
  _forgetRestoredConversation(id);
  if (activeConvId === id) activeConvId = null;
  if (!activeConvId && conversations.length > 0) {
    loadConversation(conversations[0].id, { restore: true });
    return;
  }
  if (!activeConvId && typeof newChat === 'function') newChat();
}

// Fence authoritative link resolution against subsequent navigation (including drafts).
const _projectConversationNavigation = createProjectConversationNavigation();

function newChat() {

  _projectConversationNavigation.invalidate();
  _conversationModelController.begin();
  _purgeEmptyConvs();
  const prevConv = getActiveConv();
  if (prevConv) {
    /* Never persist a provisional model paint. */
    // Navigation does not commit a draft's model to the outgoing conversation.
    prevConv.searchMode = searchMode || "multi";
    prevConv.fetchEnabled = !!fetchEnabled;
    prevConv.codeExecEnabled = !!codeExecEnabled;
    prevConv.browserEnabled = !!browserEnabled;
    prevConv.memoryEnabled = !!memoryEnabled;
    prevConv.autopilotEnabled = !!autopilotEnabled;
    prevConv.activeFlow = activeFlow || '';
    prevConv.imageGenEnabled = !!imageGenEnabled;
    prevConv.imageGenMode = !!imageGenMode;
    if (imageGenMode) {
      prevConv.imageGenModel = _igSelectedModel || '';
      prevConv.imageGenProviderId = _igSelectedProviderId || '';
      prevConv.imageGenCount = _igSelectedCount || 1;
      prevConv.imageGenAspect = _igSelectedAspect || '1:1';
      prevConv.imageGenResolution = _igSelectedResolution || '1K';
    }
    prevConv.autoTranslate = !!autoTranslate;
    /* Navigation never commits the composer's possibly unrelated project. */
  }
  const hasInput = _hasProjectComposerDraft();
  _conversationProjectController.begin();
  activeConvId = null;
  runtimeScope.ConversationSurfacePresentation?.activateConversation?.(null);

  composerTranslationStatus.refresh();
  renderComposerModelNotice(document.getElementById('composerModelNotice'), null);
  runtimeScope.updateBackgroundActivity?.({ refresh: false });
  try { sessionStorage.removeItem('tofu_activeConvId'); } catch (_) {}
  runtimeScope.ConversationTurnStore?.reconcileConversationActivity?.(
    prevConv?.id,
  );
  runtimeScope.PlanDecisionPresentation?.activateConversation(null);
  runtimeScope.PaperPreviewPresentation?.activateConversation(null);
  runtimeScope.Artifacts?.refreshConversationFiles?.();
  runtimeScope.activateTurnCtxConversation?.(null);
  if (typeof _cinemaDirectorController !== 'undefined') _cinemaDirectorController.refresh?.('');
  /* Show folder context in topbar when creating a new chat from folder view */
  const selectedFolderId = typeof getActiveFolderId === 'function' ? getActiveFolderId() : null;
  // New draft identity owns confirmed folder defaults once, even with text.
  // Carrying an explicit target/private draft preserves its original identity.
  _conversationProjectController.startDraft({
    folderId: selectedFolderId,
    defaults: typeof folderDefaultWorkspace === 'function'
      ? folderDefaultWorkspace(selectedFolderId) : null,
    preserveExplicit: !prevConv && hasInput,
  });
  const _newChatFolderId = _conversationProjectController.captureDraftIdentity().folderId;
  const _newChatFolder = _newChatFolderId && typeof getFolderById === 'function' ? getFolderById(_newChatFolderId) : null;
  const topbarEl = document.getElementById("topbarTitle");
  const _newChatLabel = _conversationDisplayTitle(
    'New Chat', t('chat.newConversation'));
  if (topbarEl) {
    topbarEl.removeAttribute('data-i18n');
    topbarEl.removeAttribute('data-i18n-once');
    topbarEl.textContent = _newChatLabel;
  }
  renderConversationList();
  runtimeScope.DebugPresentationState?.clear();
  const chatInnerEl = document.getElementById("chatInner");
  if (chatInnerEl) {
    chatInnerEl.innerHTML =
      `<div class="welcome" id="welcome"><div class="welcome-icon" aria-hidden="true"><img ${brandLogoImgAttrs(64)}></div><h2 class="tofu-brand"><span class="tofu-brand-t">T</span><span class="tofu-brand-o1">o</span><span class="tofu-brand-f">f</span><span class="tofu-brand-u">u</span><small>豆腐</small></h2></div>`;
  }
  if (!(typeof _worldHidesClassicChrome === 'function' && _worldHidesClassicChrome())) {
    runtimeScope.mountStudioLaunchpad?.(document.getElementById('welcomeStudioLaunchpadHost'));
  }
  paintNewChatFolderBadges(document, _newChatFolder || null);
  buildTurnNav(null);
  renderPendingQueueUI(null);
  // A brand-new conversation has no latch — hide any lingering banner.
  updateSendButton();
  if (!hasInput) _resetToolsToDefaults();
  // Project-Brain surfaces re-resolve through the local _updateProjectUI funnel.
  if (typeof runtimeScope.updateContextBar === 'function') runtimeScope.updateContextBar();
}
function loadConversation(id, options = {}) {
  const restore = options && options.restore === true;

  // Delete this bridge with retained navigation; the typed owner resolves links
  // outside the loaded catalog without bypassing TurnStore transcript hydration.
  const missing = _projectConversationNavigation.resolveMissing(id, {
    contains: (key) => conversations.some((conversation) => conversation.id === key),
    fetch: (key) => Api.conversations.get(key, { onError: 'throw' }),
    merge: (row) => {
      _globalConvPageBoundary ||= _oldestGlobalConvBoundary(conversations);
      mergeConversationCatalogRows([row]);
    },
    navigate: loadConversation,
    error: (error) => {
      if (restore && _conversationNotFound(error)) {
        _recoverRestoredConversation(id);
        return;
      }
      if (typeof showToast === 'function') showToast(_conversationLoadFailureText(error), 'error');
    },
  });
  if (missing) return missing;
  let projectRestoreEligible = _conversationProjectController.begin();
  const modelRestoreEligible = _conversationModelController.begin();
  _purgeEmptyConvs();
  // ── Exit branch mode when switching conversations ──
  if (typeof closeBranchPanel === "function" && typeof isBranchModeActive === "function" && isBranchModeActive()) {
    closeBranchPanel();
  }
  /* Snapshot the outgoing conversation's settings, but defer persistence
   * until after the new Surface owns the DOM. Settings writes never carry a
   * transcript; ConversationTurnStore remains the only transcript authority. */
  const prevConv = getActiveConv();
  let _needsDeferredSave = false;
  if (prevConv && prevConv.id !== id) {
    /* See captureActiveConversationSettings: switching AWAY from a conv must not stamp a
     *   provisional default paint onto it. This is the exact path that turned
     *   a mispainted composer into persisted corruption. */
    // Navigation does not commit a draft's model to the outgoing conversation.
    const outgoingSettings = {
      searchMode: searchMode || "multi",
      fetchEnabled: !!fetchEnabled,
      codeExecEnabled: !!codeExecEnabled,
      browserEnabled: !!browserEnabled,
      memoryEnabled: !!memoryEnabled,
      schedulerEnabled: !!schedulerEnabled,
      autopilotEnabled: !!autopilotEnabled,
      activeFlow: activeFlow || '',
      imageGenEnabled: !!imageGenEnabled,
      imageGenMode: !!imageGenMode,
      humanGuidanceEnabled: !!humanGuidanceEnabled,
      disabledTools: typeof _normalizeDisabledToolRules === 'function' ? _normalizeDisabledToolRules(disabledTools) : [],
    };
    if (imageGenMode) {
      outgoingSettings.imageGenModel = _igSelectedModel || '';
      outgoingSettings.imageGenProviderId = _igSelectedProviderId || '';
      outgoingSettings.imageGenCount = _igSelectedCount || 1;
      outgoingSettings.imageGenAspect = _igSelectedAspect || '1:1';
      outgoingSettings.imageGenResolution = _igSelectedResolution || '1K';
    }
    const _prevTaskActive = typeof convIsBusy === 'function' && convIsBusy(prevConv);
    if (!_prevTaskActive) {
      outgoingSettings.autoTranslate = !!autoTranslate;
    }
    /* Project bindings change only through explicit selection or send.
     * Compare only the captured fields, before mutating the shell: viewing an
     * unchanged conversation needs neither metadata reconciliation nor a PATCH. */
    _needsDeferredSave = Object.entries(outgoingSettings).some(([key, value]) => {
      if (Array.isArray(value)) {
        const prev = Array.isArray(prevConv[key]) ? prevConv[key] : [];
        return prev.length !== value.length || prev.some((item, idx) => item !== value[idx]);
      }
      return prevConv[key] !== value;
    });
    if (_needsDeferredSave) Object.assign(prevConv, outgoingSettings);
  }
  activeConvId = id;
  runtimeScope.ConversationSurfacePresentation?.activateConversation?.(id);

  composerTranslationStatus.refresh();
  holdComposerModelNotice(document.getElementById('composerModelNotice'));
  const draftOwner = getActiveConv();
  if (draftOwner?._unsentComposerDraft) {
    const draft = draftOwner._unsentComposerDraft;
    delete draftOwner._unsentComposerDraft;
    _restoreCapturedComposerDraft(draft);
  }
  runtimeScope.updateBackgroundActivity?.({ refresh: false });
  try { sessionStorage.setItem('tofu_activeConvId', id); } catch (_) {}
  runtimeScope.ConversationTurnStore?.reconcileConversationActivity?.(
    prevConv?.id, id,
  );
  runtimeScope.PlanDecisionPresentation?.activateConversation(id);
  runtimeScope.PaperPreviewPresentation?.activateConversation(id);
  runtimeScope.Artifacts?.refreshConversationFiles?.();
  runtimeScope.activateTurnCtxConversation?.(id);
  if (typeof _cinemaDirectorController !== 'undefined') _cinemaDirectorController.refresh?.(id);
  /* If loading a conv that doesn't belong to the active folder view, exit it */
  if (typeof getActiveFolderId === 'function' && getActiveFolderId()) {
    const _loadedConv = conversations.find(c => c.id === id);
    if (_loadedConv && _loadedConv.folderId !== getActiveFolderId()) {
      setActiveFolderId(null);
    }
  }
  if (typeof closeBranchPanel === "function") closeBranchPanel();
  const c = conversations.find((x) => x.id === id);
  if (!c) return;

  /* One navigation token owns both the immediate projection and the optional
   * enrichment it starts. A conversation ID alone cannot tell a late response
   * from an earlier visit of the same chat (A -> B -> A), so the token is the
   * visit identity; a cold hydration restore reuses it. */
  projectRestoreEligible = _conversationProjectController.begin();
  _restoreConvProject(c, projectRestoreEligible);
  const topbarTitleEl = document.getElementById("topbarTitle");
  if (topbarTitleEl) {
    topbarTitleEl.textContent =
      _conversationDisplayTitle(c.title, t('chat.newConversation'));
  }
  /* PERF: Use fast-path O(1) active-class swap instead of O(N) full sidebar rebuild.
   * Full renderConversationList() is only needed when the conv isn't in the DOM yet
   * (e.g. newly created conversation). The fast path just moves the CSS .active class
   * between two existing DOM elements — zero HTML generation, zero innerHTML. */
  if (!_swapActiveConvItem(id)) {
    renderConversationList();
  }

  /* Transfer DOM ownership synchronously, then hydrate one authoritative
   * snapshot. The Surface clears the outgoing conversation immediately and
   * preserves its own scroll anchor while Turn data converges. */
  if (c._turnSnapshotRequired) {
    runtimeScope.requestAuthoritativeConversationRender(c.id);

    void (async () => {
      if (typeof hydrateConversationRuntime !== 'function') {
        console.error('[loadConversation] conversation turn runtime is unavailable');
        if (typeof showToast === 'function') {
          showToast('Conversation runtime is unavailable. Reload the page.', 'error');
        }
        return;
      }
      try {
        // One snapshot hydrates turns, attempts, revision, and settings.
        await hydrateConversationRuntime(c.id);
        c._conversationSyncFailure = '';
        if (activeConvId === id) {
          runtimeScope.requestAuthoritativeConversationRender(c.id);
          if (typeof restoreConversationSettingsToComposer === 'function') restoreConversationSettingsToComposer(c, modelRestoreEligible);
          _restoreConvProject(c, projectRestoreEligible);
        }
        _resumePendingTranslations(id);
      } catch (error) {
        if (restore && _conversationNotFound(error)) {
          _recoverRestoredConversation(id);
          return;
        }
        c._turnSnapshotRequired = true;
        // The Surface's recovery banner reads the same typed failure so the
        // owner sees the server's own reason, not a generic spinner.
        c._conversationSyncFailure = _conversationLoadFailureText(error);
        console.error('[loadConversation] authoritative hydration failed:',
                      error?.message || error);
        if (activeConvId === id) {
          renderComposerModelNotice(document.getElementById('composerModelNotice'), null);
        }
        if (activeConvId === id && typeof showToast === 'function') {
          showToast(_conversationLoadFailureText(error), 'error');
        }
      }
    })();
  } else {
    runtimeScope.requestAuthoritativeConversationRender(c.id);
    _resumePendingTranslations(id);
  }

  /* A warm TurnStore already owns an exact snapshot cursor. Reopen its ordered
   * SSE suffix instead of downloading the Turn window again on every sidebar
   * selection. The typed wake boundary owns the cold-store fallback and reset
   * policy; this retained selection path never requests a snapshot directly. */
  if (!c._turnSnapshotRequired) {
    const turnStore = runtimeScope.ConversationTurnStore;
    if (typeof turnStore?.wakeConversation === 'function') {
      turnStore.wakeConversation(c).catch(error => {
        console.warn('[loadConversation] turn-native wake failed:', error?.message || error);
      });
    } else {
      console.warn('[loadConversation] conversation turn runtime is unavailable');
    }
  }

  renderPendingQueueUI(id);
  // The snapshot and resumed ordered stream already include authoritative queue state.
  updateSendButton();
  runtimeScope.DebugPresentationState?.onConversationSwitch(id);
  /* Project binding is part of authoritative settings. The selection above
   * already projected this warm conversation's saved roots; repeating it here
   * reread the same project and duplicated optional enrichment. Cold opens
   * remain restored after Turn hydration, when the snapshot may change them. */
  /* Restore settings only after the authoritative Turn snapshot is ready. */
  if (!c._turnSnapshotRequired) restoreConversationSettingsToComposer(c, modelRestoreEligible);

  /* Persist outgoing settings after the new conversation is interactive.
   * setTimeout(0) keeps the settings PATCH off the critical paint path. */
  if (_needsDeferredSave && prevConv) {
    const pc = prevConv;
    setTimeout(() => {
      /* FIX: Pass null instead of pc.id — saving tool state on conversation
       * switch is a metadata-only change, NOT new conversation activity.
       * Passing pc.id would bump updatedAt = Date.now(), which makes the
       * outgoing conversation jump to the top of the sidebar even though
       * the user only viewed it without making any changes. */
      reconcileConversationCatalogMetadata(null);
      if ((runtimeScope.ConversationTurnRead?.ordered?.(pc)?.length || 0) > 0) {
        persistConversationSettings(pc);
      }
    }, 0);
  }
}
async function deleteConversation(id, e) {
  if (e && e.stopPropagation) e.stopPropagation();
  const conv = conversations.find((c) => c.id === id);
  if (!conv) return;

  /* Optimistic UI is local to this tab. Cross-tab deletion is published only
   * after Sidecar commits, so a failed request never removes data elsewhere. */
  const attemptIds = typeof _activeConversationAttemptIds === 'function'
    ? _activeConversationAttemptIds(conv) : [];
  await Promise.allSettled(attemptIds.map(attemptId =>
    runtimeScope.ConversationTurnStore.abortAttempt(attemptId)));

  const origIndex = conversations.indexOf(conv);
  const wasActive = (activeConvId === id);
  conversations = conversations.filter((c) => c.id !== id);
  try { ConvCache.remove(id); } catch (_) { /* cache is best-effort */ }
  runtimeScope.ConversationTurnStore?.disposeConversation?.(id);
  if (wasActive) {
    if (conversations.length > 0) loadConversation(conversations[0].id);
    else newChat();
  } else renderConversationList();

  if (conv._localOnly) {
    if (typeof showToast === 'function') {
      showToast(t('sidebar.convDeleted'), 'success');
    }
    return;
  }
  try {
    const response = await Api.conversations.remove(id);
    if (!response?.ok) throw new Error(`HTTP ${response?.status || 0}`);
    if (typeof _broadcastToTabs === 'function') {
      _broadcastToTabs('conv_deleted', { convId: id });
    }
    _showUndoDeleteToast(conv, origIndex, wasActive);
  } catch (error) {
    const index = Math.max(0, Math.min(origIndex, conversations.length));
    if (!conversations.some((item) => item.id === id)) {
      conversations.splice(index, 0, conv);
    }
    try { ConvCache.put(conv); } catch (_) { /* cache is best-effort */ }
    if (wasActive) loadConversation(id);
    else renderConversationList();
    debugLog(`[deleteConv] authoritative delete failed: ${error?.message || error}`, 'warn');
    if (typeof showToast === 'function') {
      showToast('❌', t('sidebar.convDeleteFailed'), error?.message || '', 6000);
    }
  }
}

/* Restore only after the server has atomically rebuilt the header and turn
 * graph. Browser state is a disposable projection and is never uploaded. */
async function _restoreDeletedConversation(deletedConv, origIndex, wasActive) {
  if (!deletedConv?.id) return;
  if (conversations.some(c => c.id === deletedConv.id)) {
    if (wasActive) loadConversation(deletedConv.id);
    else renderConversationList();
    return;
  }
  try {
    const result = await Api.conversations.restore(deletedConv.id);
    const restored = deletedConv;
    restored._localOnly = false;
    restored._serverRev = Number(result?.rev || 0);
    restored._serverTurnCount = Number(result?.turnCount || 0);
    restored._turnSnapshotRequired = restored._serverTurnCount > 0;
    runtimeScope.ConversationTurnStore?.invalidateConversation?.(restored.id);
    const index = Math.max(0, Math.min(origIndex, conversations.length));
    conversations.splice(index, 0, restored);
    try { ConvCache.put(restored); } catch (_) { /* cache is best-effort */ }
    if (typeof _broadcastToTabs === 'function') {
      _broadcastToTabs('conv_restored', { convId: restored.id });
    }
    if (wasActive) loadConversation(restored.id);
    else renderConversationList();
    if (typeof showToast === 'function') {
      showToast(t('sidebar.convRestored'), 'success');
    }
  } catch (error) {
    debugLog(`[deleteConv] authoritative restore failed: ${error?.message || error}`, 'warn');
    if (typeof showToast === 'function') {
      showToast('❌', t('sidebar.convRestoreFailed'), error?.message || '', 6000);
    }
  }
}

/* Dedicated undo toast for conversation deletion. The generic showToast()
 * has no action-button affordance, so this builds a small toast with an Undo
 * button. Auto-dismisses after the timeout (deletion stands). */
function _showUndoDeleteToast(deletedConv, origIndex, wasActive) {
  const c = document.getElementById('toastContainer');
  if (!c) return;
  const title = deletedConv.title || 'Untitled';
  const el = document.createElement('div');
  el.className = 'toast t-info toast-undo';
  el.innerHTML =
    `<div class="toast-icon-wrap t-info"><svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><polyline points="3 6 5 6 21 6"/><path d="M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6m3 0V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2"/></svg></div>` +
    `<div class="toast-body">` +
      `<span class="toast-title">${escapeHtml(t('sidebar.convDeleted'))}</span>` +
      `<span class="toast-detail">${escapeHtml(title)}</span>` +
    `</div>` +
    `<button class="toast-undo-btn" type="button">${escapeHtml(t('sidebar.undoDelete'))}</button>` +
    `<div class="toast-progress t-info" style="width:100%;animation:toastTimer 6000ms linear forwards"></div>`;

  let timer, done = false;
  const dismiss = () => {
    if (done) return;
    done = true;
    el.classList.add('removing');
    setTimeout(() => el.remove(), 300);
  };
  el.querySelector('.toast-undo-btn').addEventListener('click', () => {
    if (done) return;
    done = true;
    clearTimeout(timer);
    el.remove();
    void _restoreDeletedConversation(deletedConv, origIndex, wasActive);
  });
  c.appendChild(el);
  timer = setTimeout(dismiss, 6000);
  /* Pause the countdown on hover so a deliberating user isn't rushed. */
  const prog = el.querySelector('.toast-progress');
  el.addEventListener('mouseenter', () => {
    clearTimeout(timer);
    if (prog) prog.style.animationPlayState = 'paused';
  });
  el.addEventListener('mouseleave', () => {
    if (prog) prog.style.animationPlayState = 'running';
    timer = setTimeout(dismiss, 2000);
  });
}

// ══════════════════════════════════════════════════════
// Duplicate (copy) a conversation as a completely independent new conversation
// ══════════════════════════════════════════════════════
/**
 * Pick the message that names the actual clone failure.
 *
 * The clone route reports a live source as 409 `conversation_active` and a
 * storage refusal as 503 whose problem detail carries the storage code. One
 * generic "unavailable or still generating" line was shown for all of them,
 * so a storage or size failure sent the user waiting for a generation that
 * had already finished.
 */
function _conversationCloneFailureKey(error) {
  const status = Number(error && error.status) || 0;
  const detail = String(
    (error && error.problem && error.problem.detail)
    || (error && error.body && error.body.detail)
    || '',
  );
  if (status === 404) return 'convLifecycle.copyFailedMissing';
  if (status === 409) {
    return detail === 'conversation_active'
      ? 'convLifecycle.copyFailedGenerating'
      : 'convLifecycle.copyFailedBody';
  }
  if (status === 502 || status === 503 || status === 504
      || detail.startsWith('database_')) {
    return 'convLifecycle.copyFailedStorage';
  }
  return 'convLifecycle.copyFailedBody';
}

/**
 * Save the complete transcript as a Markdown file.
 *
 * This is the recovery path when the atomic clone cannot produce a copy: the
 * clone is one bounded transaction, while an export is a read the user can
 * always keep. It is deliberately not a silent fallback inside the copy path —
 * a copy must copy or say why it could not.
 */
async function _downloadConversationTranscript(id) {
  const conv = conversations.find((item) => item.id === id);
  const label = (conv && conv.title) || id;
  try {
    if (typeof Api === 'undefined' || !Api.conversations
        || typeof Api.conversations.exportMarkdown !== 'function') {
      throw new Error('transcript export is unavailable in this client');
    }
    const text = await Api.conversations.exportMarkdown(id);
    if (typeof text !== 'string' || !text) {
      throw new Error('the server returned an empty transcript');
    }
    const slug = String(label).replace(/[^\w\u4e00-\u9fff.-]+/g, '-').replace(/^-+|-+$/g, '').slice(0, 60);
    const url = URL.createObjectURL(new Blob([text], { type: 'text/markdown;charset=utf-8' }));
    const anchor = document.createElement('a');
    anchor.href = url;
    anchor.download = `${slug || id}.md`;
    document.body.appendChild(anchor);
    anchor.click();
    anchor.remove();
    setTimeout(() => URL.revokeObjectURL(url), 500);
    if (typeof showToast === "function") {
      showToast("", t('convLifecycle.exported'), t('convLifecycle.exportedBody', { title: label }), 3000);
    }
  } catch (error) {
    debugLog(`[exportConv] transcript export failed: ${error?.message || error}`, 'warn');
    if (typeof showToast === "function") {
      showToast("", t('convLifecycle.exportFailed'), t('convLifecycle.exportFailedBody'), 4000);
    }
  }
}

const _conversationCloneFlights = new Set();
async function duplicateConversation(id, e) {
  if (e && e.stopPropagation) e.stopPropagation();
  const srcConv = conversations.find((c) => c.id === id);
  if (!srcConv || srcConv._localOnly || _conversationCloneFlights.has(id)) return;
  const newId = generateId();
  const title = (srcConv.title || 'Untitled') + t('convLifecycle.copySuffix');
  _conversationCloneFlights.add(id);
  if (typeof showToast === "function") {
    showToast("", t('convLifecycle.copying'), t('convLifecycle.copyingBody', { title: srcConv.title }), 2000);
  }
  try {
    const result = await Api.conversations.clone(id, newId, title);
    await loadConversationCatalog();
    let newConv = conversations.find((item) => item.id === newId);
    if (!newConv) {
      newConv = _newCatalogShell({
        id: newId,
        title,
        msgCount: Number(result?.turnCount || 0),
        createdAt: Date.now(),
        updatedAt: Date.now(),
        rev: Number(result?.rev || 0),
        settings: { clonedFrom: id },
      });
      conversations.unshift(newConv);
      renderConversationList();
    }
    loadConversation(newId);
    if (typeof showToast === "function") {
      showToast("", t('convLifecycle.copied'), t('convLifecycle.copiedBody', { title: srcConv.title }), 3000);
    }
  } catch (error) {
    debugLog(`[duplicateConv] authoritative clone failed: ${error?.message || error}`, 'warn');
    if (typeof showToast === "function") {
      // The failure text names what happened; the export hint is the way out.
      // A copy the server cannot make is still a conversation the user can keep.
      const message = t(_conversationCloneFailureKey(error));
      showToast("", t('convLifecycle.copyFailed'), `${message} ${t('convLifecycle.copyFailedExportHint')}`, 6000);
    }
  } finally {
    _conversationCloneFlights.delete(id);
  }
}

// ══════════════════════════════════════════════════════
// Rename a conversation — inline dialog + manual title edit
// ══════════════════════════════════════════════════════

/**
 * Apply a new title to a conversation: update in-memory state, the topbar
 * (if active), the sidebar, and persist title-only to the server. Marks the
 * conversation as user-titled so the auto-generator never overwrites it.
 */
function _applyConvTitle(conv, title) {
  conv.title = title;
  conv._titleEdited = true;          // block auto-title from overwriting
  /* Pass null — a rename is a metadata-only change, NOT new activity, so we
   * don't want to bump updatedAt and reorder the sidebar. */
  reconcileConversationCatalogMetadata(null);
  if (activeConvId === conv.id) {
    const tb = document.getElementById("topbarTitle");
    if (tb) tb.textContent = title;
  }
  renderConversationList();
  if (typeof ConvCache !== "undefined") { try { ConvCache.put(conv); } catch (_) { /* best-effort */ } }
  Api.conversations.setTitle(conv.id, title)
    .catch(err => console.warn(`[renameConv] setTitle failed: ${err && err.message}`));
}

/** Show an inline dialog to rename a conversation (mirrors folder rename UX). */
function _promptRenameConversation(convId) {
  const conv = conversations.find(c => c.id === convId);
  if (!conv) return;

  const existing = document.getElementById('_convRenameDialog');
  if (existing) existing.remove();

  const overlay = document.createElement('div');
  overlay.id = '_convRenameDialog';
  overlay.className = 'conv-rename-overlay';
  overlay.innerHTML = `
    <div class="conv-rename-card" role="dialog" aria-modal="true">
      <div class="conv-rename-head">
        <svg class="conv-rename-icon" viewBox="0 0 24 24" width="18" height="18" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 20h9"></path><path d="M16.5 3.5a2.12 2.12 0 0 1 3 3L7 19l-4 1 1-4Z"></path></svg>
        <span>${t('sidebar.renameConvTitle')}</span>
      </div>
      <input type="text" class="conv-rename-input" id="_convRenameInput"
             placeholder="${t('sidebar.renameConvPh')}" maxlength="60" autocomplete="off" spellcheck="false">
      <div class="conv-rename-actions">
        <button class="conv-rename-btn cancel" id="_convRenameCancel">${t('folder.cancel')}</button>
        <button class="conv-rename-btn ok" id="_convRenameOk">${t('folder.ok')}</button>
      </div>
    </div>
  `;
  document.body.appendChild(overlay);

  const nameInput = document.getElementById('_convRenameInput');
  nameInput.value = conv.title || '';
  setTimeout(() => { nameInput.focus(); nameInput.select(); }, 50);

  function _close() { overlay.remove(); }

  function _submit() {
    const name = nameInput.value.trim();
    if (!name || name === conv.title) { _close(); return; }
    _applyConvTitle(conv, name);
    _close();
  }

  document.getElementById('_convRenameOk').addEventListener('click', _submit);
  document.getElementById('_convRenameCancel').addEventListener('click', _close);
  overlay.addEventListener('click', (e) => { if (e.target === overlay) _close(); });
  nameInput.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') { e.preventDefault(); _submit(); }
    if (e.key === 'Escape') _close();
  });
}

/**
 * Auto-generate a conversation title after its first turn completes.
 * Fire-and-forget: skips when the user has manually edited the title, when
 * the conversation is too short, or when generation was already attempted.
 * On success, updates in-memory state + sidebar + topbar (the server has
 * already persisted the title as part of the generate-title endpoint).
 */
function _maybeAutoGenerateTitleForSettledTurn(conv, turn) {
  if (!conv?.id || turn?.laneId !== 'main' || turn.status !== 'completed'
      || !['assistant', 'planner'].includes(turn.actor)) {
    return false;
  }
  void _maybeAutoGenerateTitle(conv.id);
  return true;
}

async function _maybeAutoGenerateTitle(convId) {
  const conv = conversations.find(c => c.id === convId);
  if (!conv) return;
  /* Opt-in: only auto-generate when the user has enabled it in Settings.
   * Defaults to false — editors title conversations manually. */
  if (typeof config === 'undefined' || !config.autoGenerateTitle) return;
  if (conv._titleEdited || conv._titleAutoGenerated) return;
  const turns = runtimeScope.ConversationTurnRead?.ordered?.(conv) || [];
  const hasUser = turns.some(turn => turn.actor === 'human');
  /* Only fire on the FIRST user-facing output turn. Planner is a durable
   * actor in Plan/Autopilot modes and is presented as the assistant response.
   * The _title* flags are runtime-
   *   only (not persisted), so after a page reload they're gone; gating on
   *   "exactly one output so far" ensures we never regenerate the
   *   title on later turns of a reloaded conversation — which would clobber a
   *   title the user manually set in a previous session. */
  const outputCount = turns.filter(turn =>
    turn.actor === 'assistant' || turn.actor === 'planner').length;
  if (!hasUser || outputCount !== 1) return;
  conv._titleAutoGenerated = true;   // attempt-once guard (set before await)
  try {
    const res = await Api.conversations.generateTitle(convId);
    if (!res || !res.title) return;
    // Re-find: the conv may have been deleted/replaced during the await.
    const fresh = conversations.find(c => c.id === convId);
    if (!fresh || fresh._titleEdited) return;   // user renamed mid-flight — respect it
    fresh.title = res.title;
    reconcileConversationCatalogMetadata(null);
    if (activeConvId === convId) {
      const tb = document.getElementById("topbarTitle");
      if (tb) tb.textContent = res.title;
    }
    renderConversationList();
    if (typeof ConvCache !== "undefined") { try { ConvCache.put(fresh); } catch (_) { /* best-effort */ } }
  } catch (err) {
    console.warn(`[autoTitle] generateTitle failed for ${convId.slice(0,8)}: ${err && err.message}`);
  }
}
if (typeof window !== 'undefined') {
  runtimeScope._promptRenameConversation = _promptRenameConversation;
  runtimeScope._maybeAutoGenerateTitle = _maybeAutoGenerateTitle;
  runtimeScope._maybeAutoGenerateTitleForSettledTurn =
    _maybeAutoGenerateTitleForSettledTurn;
}

// ══════════════════════════════════════════════════════

// ══════════════════════════════════════════════════════

// ══════════════════════════════════════════════════════
//  Shared config/settings builders for /api/chat/send and /api/chat/regenerate
// ══════════════════════════════════════════════════════

// Merge policy remains server-authoritative in lib/conv_config/.

/**
 * Build the global-toolbar overrides dict — fields the user has
 * touched in the current session. Read from window-scoped globals.
 */
function _buildToolbarOverrides() {
  return {
    maxTokens: config.maxTokens,
    // Only the saved depth carries user intent; the server derives the
    // compatibility toggle from it when resolving this submission.
    model: config.model || serverModel,
    systemPrompt: config.systemPrompt || '',
    systemPromptMode: config.systemPromptMode || 'append',
    systemPromptBlocks: config.systemPromptBlocks || {},
    thinkingDepth: config.thinkingDepth,
    temperature: config.temperature,
    /* Provider/model identity the user pinned via the per-row provider chip.
     * resolve_conv_config reads preferredProviderId/modelRef from OVERRIDES
     * for the active conversation, so omitting them here made every send fall
     * back to the conv's stored (usually blank) value — silently discarding a
     * fresh chip pick and auto-routing to the wrong provider. Mirror
     * captureComposerModel so the submitted config matches what the composer
     * shows. A provisional (never-picked) model clears these, matching
     * captureComposerModel's model:undefined contract. */
    preferredProviderId: config._modelIsProvisional
      ? '' : (config.preferredProviderId || ''),
    modelRef: config._modelIsProvisional
      ? null
      : (config.modelRef ? Object.assign({}, config.modelRef) : null),
    externalRuntime: config._modelIsProvisional
      ? null
      : (config.externalRuntime ? Object.assign({}, config.externalRuntime) : null),
    routing: config._modelIsProvisional
      ? {}
      : (config.preferredProviderId
        ? { preferred_provider_id: config.preferredProviderId } : {}),
    searchMode,
    fetchEnabled,
    codeExecEnabled,
    memoryEnabled,
    schedulerEnabled,
    browserEnabled,
    imageGenEnabled,
    imageGenMode,
    imageGenModel: _igSelectedModel,
    imageGenProviderId: _igSelectedProviderId,
    imageGenCount: _igSelectedCount,
    imageGenAspect: _igSelectedAspect,
    imageGenResolution: _igSelectedResolution,
    humanGuidanceEnabled,
    autopilot: autopilotEnabled,
    activeFlow: activeFlow || '',
    chatMode: (typeof chatMode !== 'undefined' ? chatMode : 'chat'),
    planMode: (typeof planMode !== 'undefined' ? !!planMode : false),
    autoTranslate: !!autoTranslate,
    // OUTPUT-side translate target: the UI language the reply is rendered into
    // (model → human). The backend maps this code to a language name and
    // translates the assistant reply to it instead of the old Chinese hard-pin.
    uiLang: (typeof _i18nLang !== 'undefined' ? _i18nLang : 'zh'),
    autoApply: autoApplyWrites,
    /* _browserClientId is refreshed only while the browser extension dialog is
     * open. Outside it, fall back to the DOM stamp the LOCAL extension left
     * on this document (origin_marker.js) so a conversation started without
     * ever opening the panel still pins automation to THIS machine instead
     * of drifting across the owner's other connected browsers. */
    browserClientId: runtimeScope._browserClientId ||
      ((typeof document !== 'undefined' && document.documentElement)
        ? document.documentElement.getAttribute('data-tofu-browser-bridge')
        : '') || null,
    cache: Object.assign({}, config.cache || {}),
    tools: Object.assign({}, config.tools || {}),
    responses: Object.assign({}, config.responses || {}),
    compaction: Object.assign({}, config.compaction || {}),
    serverModel,
    serverProvider: typeof serverProvider !== 'undefined' ? serverProvider : '',
  };
}

function _buildConvSnapshot(conv, isActive) {
  return buildConversationSettingsSnapshot(
    conv,
    isActive ? _getConvProjectPath(conv) : conv.projectPath,
    typeof _i18nLang !== 'undefined' ? _i18nLang : undefined,
  );
}

function _buildConvConfigInputs(conv) {
  const isActive = (conv.id === activeConvId);
  const convSettings = _buildConvSnapshot(conv, isActive);
  const overrides = _buildToolbarOverrides();
  /* Runtime config carries the rung the slider paints, never the
   * follow-the-model token while a rung is shown: the active conversation's
   * from the composer, any other conversation's from its own saved route.
   * Settings persistence (_buildConvSettingsInputs) keeps the saved depth. */
  if (isActive) {
    overrides.thinkingDepth = _routeThinkingDepth(config.thinkingDepth);
  } else {
    convSettings.thinkingDepth = _routeThinkingDepth(conv.thinkingDepth, {
      model: conv.model || serverModel,
      modelRef: conv.modelRef,
      preferredProviderId: conv.preferredProviderId,
    });
  }
  return {
    conv_settings: convSettings,
    overrides,
    server_defaults: {
      serverModel,
      serverProvider: typeof serverProvider !== 'undefined' ? serverProvider : '',
    },
    is_active: isActive,
  };
}

async function _buildConvConfig(conv) {
  return _conversationSettingsResolution.resolveConfig(
    _buildConvConfigInputs(conv),
  );
}

function _buildConvSettingsInputs(conv, overrides) {
  return {
    conv_settings: _buildConvSnapshot(conv, false),
    overrides: overrides || _buildToolbarOverrides(),
  };
}

async function _buildConvSettings(conv) {
  return _conversationSettingsResolution.resolveSettings(
    _buildConvSettingsInputs(conv),
  );
}

async function _buildConvSubmission(conv, workspace = captureConversationProject(conv), options = {}) {
  // Freeze roots for this command, not a later project choice during parsing.
  const submissionConv = { ...conv, ...workspace };
  const configInputs = _buildConvConfigInputs(submissionConv);
  configInputs.overrides.model = conv.model || configInputs.overrides.model;
  // The depth captured at send, as the rung the composer painted for it.
  configInputs.overrides.thinkingDepth = _routeThinkingDepth(conv.thinkingDepth);
  return _conversationSettingsResolution.resolveSubmission(
    configInputs,
    _buildConvSettingsInputs(submissionConv, configInputs.overrides),
    options,
  );
}
/* ===== migrated source: main/main_send_pipeline.js ===== */
/* ═══════════════════════════════════════════════════════════════════
   main send pipeline — extracted from main.js (split 2026-05-28)

   Send pipeline: sendMessage, autopilot followup, queue UI, queued-task reconnect.

   This file is concatenated by Vite's module graph BEFORE main.js so
   the boot IIFE can reference these symbols. Symbols share `window`
   scope — no imports / exports needed.
   ═══════════════════════════════════════════════════════════════════ */

/**
 * Ask the human how to deliver a message SENT WHILE a turn is generating.
 * Shown ONLY when a task is already running for `convId` (caller-gated). The
 * dialog auto-closes with 'cancel' if that running turn ends while it's open
 * (liveCheck), so a moot choice never lingers on screen; like a dismissal or a
 * missing dialog service, nothing is sent without the human's choice and the
 * message stays in the composer for an ordinary send.
 *
 * @param {string} convId
 * @returns {Promise<'steer'|'queue'|'cancel'>}
 */
async function _promptInjectMode(convId) {
  /* Talking to a bound Coordinator (a project's, the Global Router or the
   * Watchdog) is chat: steer into its live reply without asking (the server
   * queues the message once that window closed). */
  if (runtimeScope.isCoordinatorConversation?.(convId)) return 'steer';
  if (typeof showChoice !== 'function') return 'cancel';
  const _tt = (k, d) => (typeof t === 'function' ? (t(k) !== k ? t(k) : d) : d);
  // Inline SVGs (§3.4 — no emoji). steer = pen-to-line (interject into the
  // live reply); queue = stacked lines (a fresh turn in line).
  const steerIcon =
    '<svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 20h9"/><path d="M16.5 3.5a2.12 2.12 0 0 1 3 3L7 19l-4 1 1-4z"/></svg>';
  const queueIcon =
    '<svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><line x1="8" y1="6" x2="21" y2="6"/><line x1="8" y1="12" x2="21" y2="12"/><line x1="8" y1="18" x2="21" y2="18"/><line x1="3" y1="6" x2="3.01" y2="6"/><line x1="3" y1="12" x2="3.01" y2="12"/><line x1="3" y1="18" x2="3.01" y2="18"/></svg>';
  const choice = await showChoice({
    title: _tt('inject.promptTitle', '正在生成中 — 这条消息怎么发送？'),
    options: [
      {
        value: 'steer',
        label: _tt('inject.labelSteer', '插入当前回复'),
        subtitle: _tt('inject.subSteer', '在下一个工具调用边界注入,让模型立刻看到'),
        icon: steerIcon,
        accent: true,
      },
      {
        value: 'queue',
        label: _tt('inject.labelQueue', '排到下一轮'),
        subtitle: _tt('inject.subQueue', '当前回复结束后作为新一轮自动发送'),
        icon: queueIcon,
      },
      {
        value: 'cancel',
        label: _tt('common.cancel', '取消'),
        subtitle: _tt('inject.subCancel', '保留输入内容,暂不发送'),
      },
    ],
    dismissValue: 'cancel',
    liveCheck: () => {
      const c = conversations.find((x) => x.id === convId);
      return Boolean(runtimeScope.ConversationTurnRead?.activeMainAttemptId?.(c));
    },
  });
  return choice === 'steer' || choice === 'queue' ? choice : 'cancel';
}
if (typeof window !== 'undefined') runtimeScope._promptInjectMode = _promptInjectMode;

const _composerSubmissionGate = createComposerSubmissionGate();
const _NEW_CONVERSATION_SUBMISSION_LANE = 'new-conversation';

function _sameCapturedItems(left, right) {
  return Array.isArray(left) && Array.isArray(right)
    && left.length === right.length
    && left.every((item, index) => item === right[index]);
}

function _sameCapturedValues(left, right) {
  return Array.isArray(left) && Array.isArray(right)
    && left.length === right.length
    && left.every((item, index) =>
      JSON.stringify(item) === JSON.stringify(right[index]));
}

function _composerCommandId(draft) {
  const owner = conversations.find((conv) => conv.id === draft.convId);
  const previous = owner?._retryableComposerCommand;
  if (previous
      && previous.convId === draft.convId
      && previous.inputValue === draft.inputValue
      && _sameCapturedItems(previous.images, draft.images)
      && _sameCapturedItems(previous.pdfTexts, draft.pdfTexts)
      && _sameCapturedItems(previous.videos, draft.videos)
      && _sameCapturedValues(previous.replyQuotes, draft.replyQuotes)
      && _sameCapturedValues(previous.convRefs, draft.convRefs)) {
    return previous.commandId;
  }
  const commandId = (typeof _newClientMsgId === 'function')
    ? _newClientMsgId()
    : ('cmd_' + Date.now().toString(36) + Math.random().toString(36).slice(2, 10));
  if (owner) owner._retryableComposerCommand = { ...draft, commandId };
  return commandId;
}

function _forgetComposerCommand(commandId) {
  for (const owner of conversations) {
    if (owner._retryableComposerCommand?.commandId === commandId) {
      delete owner._retryableComposerCommand;
      break;
    }
  }
}

function _withoutCapturedItems(current, captured) {
  const consumed = new Set(captured || []);
  return (current || []).filter((item) => !consumed.has(item));
}

/**
 * Clear exactly the captured draft from the composer. Runs IMMEDIATELY on
 * send (the optimistic echo owns the user bubble from that moment) and again
 * after acknowledgement — both passes are idempotent, so content or
 * attachments added while the request was in flight stay in the composer.
 */
function _replacePendingArray(target, next) {
  if (Array.isArray(target) && Array.isArray(next)) {
    target.splice(0, target.length, ...next);
    return target;
  }
  return next;
}

function _clearCapturedComposerDraft(draft) {
  if (activeConvId !== draft.convId) return;
  const input = document.getElementById('userInput');
  if (input && input.value === draft.inputValue) {
    input.value = '';
    input.style.height = 'auto';
  }
  pendingImages = _replacePendingArray(pendingImages, _withoutCapturedItems(pendingImages, draft.images));
  pendingPdfTexts = _replacePendingArray(pendingPdfTexts, _withoutCapturedItems(pendingPdfTexts, draft.pdfTexts));
  pendingVideos = _replacePendingArray(pendingVideos, _withoutCapturedItems(pendingVideos, draft.videos));
  if (typeof consumePendingReplyQuotes === 'function') {
    consumePendingReplyQuotes(draft.replyQuotes);
  }
  if (typeof consumePendingConvRefs === 'function') {
    consumePendingConvRefs(draft.convRefs);
  }
  if (pendingPdfTexts.length > 0) {
    if (typeof _vlmSaveState === 'function') _vlmSaveState();
  } else {
    if (typeof _vlmClearState === 'function') _vlmClearState();
    const progress = document.getElementById('pdfProgress');
    if (progress) progress.style.display = 'none';
  }
  if (typeof renderImagePreviews === 'function') renderImagePreviews();
}

/**
 * Roll back the optimistic composer clear when the turn command did NOT
 * commit (network failure, definitive rejection, pre-commit stop): the
 * captured text and attachments return so a retry sends the exact same
 * draft, while anything typed or attached afterwards stays untouched.
 */
function _restoreCapturedComposerDraft(draft) {
  if (activeConvId !== draft.convId) {
    const owner = conversations.find((conv) => conv.id === draft.convId);
    if (owner) owner._unsentComposerDraft = draft;
    return;
  }
  const input = document.getElementById('userInput');
  if (input && draft.inputValue) {
    input.value = input.value
      ? input.value + '\n\n' + draft.inputValue
      : draft.inputValue;
    input.style.height = 'auto';
  }
  const stableItemId = (item) => item && typeof item === 'object'
    ? (item.attachmentId || item.id || item._msgId || item.url || item.path || item)
    : item;
  const restoreItems = (current, captured) => {
    const restored = [...(current || [])];
    const present = new Set(restored.map(stableItemId));
    for (const item of captured || []) {
      const stableId = stableItemId(item);
      if (present.has(stableId)) continue;
      present.add(stableId);
      restored.push(item);
    }
    return restored;
  };
  pendingImages = _replacePendingArray(pendingImages, restoreItems(pendingImages, draft.images));
  pendingPdfTexts = _replacePendingArray(pendingPdfTexts, restoreItems(pendingPdfTexts, draft.pdfTexts));
  pendingVideos = _replacePendingArray(pendingVideos, restoreItems(pendingVideos, draft.videos));
  if (typeof restorePendingReplyQuotes === 'function') {
    restorePendingReplyQuotes(draft.replyQuotes);
  }
  if (typeof restorePendingConvRefs === 'function') {
    restorePendingConvRefs(draft.convRefs);
  }
  if (pendingPdfTexts.length > 0 && typeof _vlmSaveState === 'function') {
    _vlmSaveState();
  }
  if (typeof renderImagePreviews === 'function') renderImagePreviews();
}

/**
 * Consume only the exact draft acknowledged by the server. Content or
 * attachments added while the request was in flight remain in the composer.
 */
function _consumeAcceptedComposerDraft(draft) {
  _clearCapturedComposerDraft(draft);
  _forgetComposerCommand(draft.commandId);
  if (!draft.recentModelUseRecorded
      && typeof runtimeScope.pushRecentModel === 'function') {
    draft.recentModelUseRecorded = true;
    runtimeScope.pushRecentModel(draft.submittedModelId);
  }
}

function _commandIsVisibleInAuthority(conv, commandId) {
  return Boolean(conv?.id && commandId
    && runtimeScope.ConversationTurnStore
      ?.hasAuthoritativeCommand?.(conv.id, commandId));
}

/**
 * The durable input Turn a command committed, found through its attempt's
 * `commandId`. Used when the ACK was lost but the commit is authoritative: the
 * receipt must then describe what authority actually stored.
 */
function _committedInputTurn(conv, commandId) {
  const state = runtimeScope.ConversationTurnRead?.state?.(conv);
  if (!state || !commandId) return null;
  for (const attempt of Object.values(state.attemptsById || {})) {
    if (attempt?.commandId !== commandId) continue;
    const turn = state.turnsById?.[attempt.turnId];
    if (turn) return turn;
  }
  return null;
}

function _isLaneBusySendError(error) {
  const code = error?.body?.error?.code
    || error?.body?.code
    || error?.response?.error?.code
    || error?.code;
  return code === 'lane_busy' || code === 'turn_in_progress';
}
/**
 * Paint the submitted user message IMMEDIATELY as a transient overlay Turn.
 * The durable TurnStore stays untouched; the acknowledgement swaps in the
 * authoritative human turn (same visible content) and every send exit path
 * removes this echo exactly once.
 */
function _showOptimisticUserTurn(conv, draftProjection) {
  if (typeof createOptimisticTurnPair !== 'function'
      || !runtimeScope.ConversationTransientTurns) {
    return [];
  }
  const pair = createOptimisticTurnPair({
    conversationId: conv.id,
    commandId: draftProjection._msgId,
    text: draftProjection.content,
    timestamp: draftProjection.timestamp,
    images: draftProjection.images,
    attachments: draftProjection.attachments,
    pdfTexts: draftProjection.pdfTexts,
    videos: draftProjection.videos,
    replyQuotes: draftProjection.replyQuotes,
    convRefs: draftProjection.convRefs,
    contextSnapshot: draftProjection._ctx,
  });
  runtimeScope.ConversationTransientTurns.upsert(conv, pair.inputTurn);
  runtimeScope.ConversationTransientTurns.upsert(conv, pair.outputTurn);
  return [pair.inputTurn.turnId, pair.outputTurn.turnId];
}

function _removeOptimisticUserTurn(conv, turnIds) {
  if (!conv || !runtimeScope.ConversationTransientTurns) return;
  for (const turnId of turnIds || []) {
    runtimeScope.ConversationTransientTurns.remove(conv, turnId);
  }
}

/**
 * Re-label the optimistic assistant container in place as the send command
 * advances (connecting → translating), so preparation never stacks a second
 * agent bubble. Active-lane insertions use the composer receipt instead.
 */
function _updateOptimisticAssistantPhase(conv, turnId, phase, label) {
  if (!conv || !turnId
      || typeof withOptimisticAssistantPreparation !== 'function'
      || typeof runtimeScope.ConversationTransientTurns?.get !== 'function') {
    return false;
  }
  const current = runtimeScope.ConversationTransientTurns.get(conv.id, turnId);
  if (!current) return false;
  runtimeScope.ConversationTransientTurns.upsert(
    conv, withOptimisticAssistantPreparation(current, phase, label));
  return true;
}

function _applyAcceptedConversationTitle(conv, draft) {
  if (!draft.shouldSetTitle || !draft.text) return;
  const titleText = stripNoTranslateTags(draft.text);
  conv.title = titleText.slice(0, 60) + (titleText.length > 60 ? '...' : '');
  if (activeConvId === conv.id) {
    const title = document.getElementById('topbarTitle');
    if (title) title.textContent = conv.title;
  }
}

function _sendAbortError() {
  try {
    return new DOMException('Send cancelled', 'AbortError');
  } catch (_error) {
    const error = new Error('Send cancelled');
    error.name = 'AbortError';
    return error;
  }
}

async function sendMessage() {
  if (isBootSendBlocked()) {
    showToast(t('boot.sendPaused'), 'info');
    return;
  }
  // Local composer slash command: `/tools` opens the conversation tools
  // manager popover directly without sending a chat message.
  {
    const _slashInput = document.getElementById('userInput');
    const _slashText = (_slashInput?.value || '').trim().toLowerCase();
    if ((_slashText === '/tools' || _slashText === '/mcp')
        && pendingImages.length === 0 && pendingVideos.length === 0) {
      if (_slashInput) {
        _slashInput.value = '';
        _slashInput.style.height = 'auto';
      }
      runtimeScope.toggleConvToolsPopover?.(null, _slashText === '/mcp' ? 'mcp' : '');
      return;
    }
  }
  /* A stale restore can carry both flags. Plan wins so direct artifact
   * generation cannot bypass the backend's read-only authority. */
  if (imageGenMode && !planMode) {
    runtimeScope.generateImageDirect?.();
    return;
  }
  if (typeof isBranchModeActive === 'function' && isBranchModeActive()) {
    const branchCtx = getActiveBranchContext();
    if (branchCtx && pendingVideos.length === 0) {
      const input = document.getElementById('userInput');
      const text = (input?.value || '').trim();
      if (!text && pendingImages.length === 0) return;
      if (pendingImages.length > 0) await _waitForImageProcessing();
      if (!text && pendingImages.length === 0) return;
      const imgs = [...pendingImages];
      pendingImages = _replacePendingArray(pendingImages, []);
      renderImagePreviews();
      input.value = '';
      input.style.height = 'auto';
      sendBranchMessage(text, imgs.length ? imgs : null);
      return;
    }
  }
  const selectionAtSend = activeConvId;
  const lane = String(selectionAtSend || _NEW_CONVERSATION_SUBMISSION_LANE);
  const pending = _composerSubmissionGate.isPending(lane);
  const reportPending = () => {
    if (activeConvId === selectionAtSend && typeof showToast === 'function') {
      showToast(t('send.preparing'), 'info');
    }
  };
  if (pending) {
    reportPending();
    // The first caller owns completion/error handling. Repeated UI events
    // only record intent; their handlers must return without waiting for ACK.
    void _composerSubmissionGate.run(lane, async () => false);
    return;
  }
  const notice = setTimeout(reportPending, 1500);
  try {
    await _composerSubmissionGate.run(lane, async () => {
      if (activeConvId !== selectionAtSend) return false;
      return Boolean(await _submitComposerDraft());
    });
  } catch (error) {
    // Preparation is before the optimistic-draft transaction. Its failures
    // still need a visible outcome and must release the submission lane.
    const detail = error?.body?.error?.detail || error?.body?.error?.message
      || error?.message || String(error);
    debugLog('Send preparation failed: ' + detail, 'error');
    if (typeof showToast === 'function') showToast(detail, 'error');
  } finally {
    clearTimeout(notice);
  }
}

async function _submitComposerDraft() {
  const selectionBeforePreparation = activeConvId;
  const input = document.getElementById('userInput');
  if (!input) return;
  const initialText = input.value.trim();
  const hasPendingIntent = Boolean(runtimeScope.peekPendingComposerIntent?.());
  if (!initialText && !hasPendingIntent && pendingImages.length === 0
      && pendingPdfTexts.length === 0 && pendingVideos.length === 0) {
    return;
  }

  const pendingLogClean = (typeof runtimeScope !== 'undefined' && runtimeScope._pendingLogClean)
    || (typeof _pendingLogClean !== 'undefined' ? _pendingLogClean : null);
  if (pendingLogClean) {
    const cleanup = pendingLogClean;
    const descriptions = cleanup.ops.map((operation) => operation.desc).join('、');
    const applyCleanup = await showConfirm(
      t('send.logNoiseConfirm', {
        chars: cleanup.savedChars.toLocaleString(),
        pct: cleanup.savedPct,
        ops: descriptions,
      }),
      { okText: t('send.logNoiseClean'), cancelText: t('send.logNoiseKeep') },
    );
    if (activeConvId !== selectionBeforePreparation) return;
    if (applyCleanup) {
      input.value = input.value.replace(cleanup.originalText, cleanup.cleanedText);
      debugLog(
        'Log noise auto-cleaned on send: saved ' + cleanup.savedChars + ' chars',
        'success',
      );
    }
    if (typeof runtimeScope !== 'undefined' && typeof runtimeScope.hideLogCleanBanner === 'function') {
      runtimeScope.hideLogCleanBanner();
    } else if (typeof hideLogCleanBanner === 'function') {
      hideLogCleanBanner();
    }
  }

  if (pendingVideos.length > 0 && typeof _waitForPendingVideos === 'function') {
    await awaitSendPreparation(_waitForPendingVideos(), t('send.preparationTimeout'));
  }
  if (activeConvId !== selectionBeforePreparation) return;
  if (pendingImages.length > 0) {
    await awaitSendPreparation(_waitForImageProcessing(), t('send.preparationTimeout'));
  }
  if (activeConvId !== selectionBeforePreparation) return;
  // The project roots are captured below; an archive mounts its root only
  // after its upload, so let it settle first.
  if (pendingPdfTexts.some((entry) => entry?._archive && entry.method === 'parsing')
      && typeof _waitForPendingArchives === 'function') {
    await awaitSendPreparation(_waitForPendingArchives(), t('send.preparationTimeout'),
      undefined, 2 * 60 * 1000);
  }
  if (activeConvId !== selectionBeforePreparation) return;
  const finalText = input.value.trim();
  if (!finalText && !hasPendingIntent && pendingImages.length === 0
      && pendingPdfTexts.length === 0 && pendingVideos.length === 0) {
    return;
  }

  let conv = getActiveConv();
  if (conv?._genStartCtrl) return;
  const modelAtSend = captureComposerModel(config);
  const selectedConvId = activeConvId;
  if (conv?._turnSnapshotRequired) {
    if (!runtimeScope.ConversationTurnStore) {
      throw new Error('Conversation turn runtime is unavailable.');
    }
    try {
      await withProjectHydration(conv, () => runtimeScope.ConversationTurnStore.hydrateConversation(conv));
    } catch (hydrateError) {
      /* Snapshot reads are bounded, so a stalled server rejects here instead
       * of latching the composer lock until reload. Keep the draft and
       * continue: submitConversation re-hydrates cold stores itself, and a
       * repeat failure lands in the send catch path with the draft kept. */
      console.warn(
        '[sendMessage] pre-submit hydration failed:',
        hydrateError?.message || hydrateError,
      );
    }
  }
  // Navigation during hydration leaves the draft untouched rather than
  // submitting it with another conversation's composer settings.
  if (activeConvId !== selectedConvId) return;
  if (!conv) {
    const now = Date.now();
    conv = {
      id: generateId(),
      title: 'New Chat',
      createdAt: now,
      updatedAt: now,
      _localOnly: true,
    };
    // Includes explicit empty roots. Never re-inherit from the sidebar filter
    // or mutable folder defaults at first send.
    Object.assign(conv, _conversationProjectController.captureDraftIdentity());
    conversations.unshift(conv);
    activeConvId = conv.id;
    // The minted conversation now owns this submission; a slow ACK must not
    // block sending from the next empty new-chat composer.
    _composerSubmissionGate.rekey(_NEW_CONVERSATION_SUBMISSION_LANE, conv.id);
    try { sessionStorage.setItem('tofu_activeConvId', conv.id); } catch (_) {}
    captureActiveConversationSettings();
    renderConversationList();
  }

  // Capture after cold settings hydration, before further asynchronous work.
  // A draft or ambient project bar can never rebind this conversation.
  const projectAtSend = captureConversationProject(conv);
  const folderAtSend = conv.folderId;
  commitComposerModel(conv, modelAtSend);
  const convId = conv.id;
  const capturedReplyQuotes = typeof getPendingReplyQuotes === 'function'
    ? [...(getPendingReplyQuotes() || [])] : [];
  const capturedConvRefs = typeof getPendingConvRefs === 'function'
    ? [...(getPendingConvRefs() || [])] : [];
  const draft = {
    convId,
    inputValue: input.value,
    text: finalText,
    images: [...pendingImages],
    pdfTexts: [...pendingPdfTexts],
    videos: [...pendingVideos],
    replyQuotes: capturedReplyQuotes,
    convRefs: capturedConvRefs,
    shouldSetTitle: !runtimeScope.ConversationTurnRead?.hasActor?.(conv, 'human'),
  };
  let injectMode;
  if (runtimeScope.ConversationTurnRead?.activeMainAttemptId?.(conv)) {
    injectMode = await _promptInjectMode(convId);
    if (injectMode === 'cancel') return false;
  }
  draft.commandId = _composerCommandId(draft);

  const referencedDocuments = draft.pdfTexts.filter(
    (documentAttachment) => documentAttachment?.attachmentId,
  );
  /* A mounted archive (workspace root) is NOT a parsed document: it has no
   * attachmentId and no extracted-text body. It joins the file lane as a typed
   * `kind:'archive'` entry (name, size, stored path) so the sent message shows
   * it and the model is told where it lives — never as a 0-char document. */
  const legacyDocuments = [
    ...draft.pdfTexts.filter(
      (documentAttachment) => !documentAttachment?.attachmentId && !documentAttachment?._archive,
    ),
    ...draft.pdfTexts.filter(
      (archive) => archive?._archive && archive.method === 'archive' && archive._archivePath,
    ).map((archive) => (typeof _archivePayloadForSend === 'function'
      ? _archivePayloadForSend(archive) : archive)),
  ];
  const referencedVideos = draft.videos.filter(
    (video) => video?.attachmentId,
  );
  const readyLegacyVideos = draft.videos.filter(
    (video) => video && !video.attachmentId && !video._status,
  );
  const capturedTurnIntent = typeof runtimeScope.consumePendingComposerIntent === 'function'
    ? runtimeScope.consumePendingComposerIntent() : null;
  const visibleText = finalText || capturedTurnIntent?.displayLabel || '';
  const msgPayload = {
    text: visibleText,
    images: [...draft.images],
    timestamp: Date.now(),
    _msgId: draft.commandId,
    ...(capturedTurnIntent ? { turnIntent: capturedTurnIntent } : {}),
  };
  const mediaAttachments = [
    ...referencedDocuments.map((documentAttachment) =>
      typeof _documentPayloadForSend === 'function'
        ? _documentPayloadForSend(documentAttachment) : documentAttachment),
    ...referencedVideos.map((video) =>
      typeof _videoPayloadForSend === 'function'
        ? _videoPayloadForSend(video) : video),
  ];
  if (mediaAttachments.length > 0) msgPayload.attachments = mediaAttachments;
  if (legacyDocuments.length > 0) msgPayload.pdfTexts = legacyDocuments;
  const turnContext = typeof runtimeScope.buildTurnCtxSnapshot === 'function'
    ? runtimeScope.buildTurnCtxSnapshot() : null;
  if (turnContext) msgPayload.ctx = turnContext;
  if (readyLegacyVideos.length > 0) {
    msgPayload.videos = readyLegacyVideos.map((video) =>
      typeof _videoPayloadForSend === 'function'
        ? _videoPayloadForSend(video) : video);
  }
  if (draft.replyQuotes.length > 0) msgPayload.replyQuotes = draft.replyQuotes;
  if (draft.convRefs.length > 0) msgPayload.convRefs = draft.convRefs;
  if (folderAtSend) msgPayload.folderId = folderAtSend;

  const draftProjection = {
    role: 'user',
    content: visibleText,
    images: msgPayload.images,
    timestamp: msgPayload.timestamp,
    _msgId: msgPayload._msgId,
  };
  if (msgPayload.attachments) draftProjection.attachments = msgPayload.attachments;
  if (msgPayload.pdfTexts) draftProjection.pdfTexts = msgPayload.pdfTexts;
  if (msgPayload.replyQuotes) draftProjection.replyQuotes = msgPayload.replyQuotes;
  if (msgPayload.convRefs) draftProjection.convRefs = msgPayload.convRefs;
  if (msgPayload.videos) draftProjection.videos = msgPayload.videos;
  if (turnContext) draftProjection._ctx = turnContext;

  /* The lease is only the stop button's cancellation scope. Deadlines belong
   * to each attempt inside retryTransientSendStartup: a whole-send timer
   * shorter than the resolver's own recovery window abandoned sends that
   * were about to succeed and made the user resend by hand. */
  const sendStart = createSendStartupLease(conv, { timeoutMs: 0 });
  let willTranslate = false;

  let translationWait = null;
  let accepted = false;
  let userStopped = false;
  /* Only an ordinary idle send starts an optimistic conversation pair.
   * Steer/queue preparation belongs to the shared composer receipt; the
   * existing live assistant must never gain a fabricated successor. */
  _clearCapturedComposerDraft(draft);
  let optimisticTurnIds = [];
  let optimisticEchoCleared = true;
  const clearOptimisticEcho = () => {
    if (optimisticEchoCleared) return;
    optimisticEchoCleared = true;
    _removeOptimisticUserTurn(conv, optimisticTurnIds);
  };
  const showOptimisticEcho = (deliveryMode) => {
    if (deliveryMode === 'steer' || deliveryMode === 'queue') {
      optimisticTurnIds = [];
      optimisticEchoCleared = true;
      _removeTranslatingBubble(convId);
      const presentation = { message: draftProjection.content };
      if (translationWait) composerTranslationStatus.update(translationWait, presentation);
      else translationWait = composerTranslationStatus.begin(convId, 'send', presentation);
      return;
    }
    optimisticTurnIds = _showOptimisticUserTurn(conv, draftProjection);
    optimisticEchoCleared = false;
  };
  const showSendPreparation = (phase, label) => {
    if (_updateOptimisticAssistantPhase(conv, optimisticTurnIds[1], phase, label)) {
      return;
    }
    // Insertion preparation already has a stable, message-bearing receipt.
    if (translationWait?.message !== undefined) return;
    // A degraded ordinary-send bridge may still need the existing fallback.
    if (activeConvId !== convId) return;
    if (phase === 'translating') {
      _renderTranslatingBubble();
    } else {
      _renderTranslatingBubble(label);
    }
  };
  const announceAutomaticRetry = ({ retry, error }) => {
    debugLog('Send retry #' + retry + ' after a transient failure: '
      + (error?.message || String(error)), 'warn');
    showSendPreparation('connecting', t('send.retrying', { n: retry }));
  };
  showOptimisticEcho(injectMode);
  if (activeConvId === convId) {
    const welcome = document.getElementById('welcome');
    if (welcome) welcome.remove();
  }
  showSendPreparation('connecting', t('sidebar.connecting'));
  updateSendButton();
  renderConversationList();

  try {
    await _waitForVlmParsing(draftProjection, convId, sendStart.signal);
    if (sendStart.signal.aborted) throw _sendAbortError();
    if (draftProjection.pdfTexts) {
      /* A document still uploading at capture settled during the wait. One
       * that now has a server reference joins the attachment lane (the same
       * rule as capture); one that failed or never finished is dropped rather
       * than reaching the model as an empty document. */
      const settledReferences = draftProjection.pdfTexts.filter(
        (documentAttachment) => documentAttachment?.attachmentId,
      );
      const legacy = draftProjection.pdfTexts.filter(
        (documentAttachment) => documentAttachment
          && !documentAttachment.attachmentId
          && documentAttachment.method !== 'failed'
          && documentAttachment.method !== 'parsing',
      );
      if (settledReferences.length > 0) {
        msgPayload.attachments = [
          ...(msgPayload.attachments || []),
          ...settledReferences.map((documentAttachment) =>
            typeof _documentPayloadForSend === 'function'
              ? _documentPayloadForSend(documentAttachment) : documentAttachment),
        ];
      }
      if (legacy.length > 0) msgPayload.pdfTexts = legacy;
      else delete msgPayload.pdfTexts;
      if (legacy.length + settledReferences.length < draftProjection.pdfTexts.length) {
        const skipped = t('upload.documentSkipped');
        if (typeof showToast === 'function') showToast(skipped, 'warning');
        else debugLog(skipped, 'warn');
      }
    }

    const {
      config: sendConfig,
      settings: sendSettings,
    } = await retryTransientSendStartup({
      signal: sendStart.signal,
      run: (signal) => _buildConvSubmission(conv, {
        ...projectAtSend, folderId: folderAtSend,
      }, { signal }),
      onRetry: announceAutomaticRetry,
    });
    draft.submittedModelId = sendConfig.model;
    sendConfig.assistantMsgId = (typeof _newClientMsgId === 'function')
      ? _newClientMsgId()
      : ('tmp_' + Date.now().toString(36) + Math.random().toString(36).slice(2, 8));
    willTranslate = Boolean(
      sendConfig.autoTranslate
      && /[\u4e00-\u9fff\u3400-\u4dbf]/.test(finalText),
    );
    if (willTranslate) {
      conv._translating = true;

      if (!translationWait) translationWait = composerTranslationStatus.begin(convId, 'send');
      conv._translateAborted = false;
      conv._translateAbortCtrl = sendStart.controller;
      showSendPreparation('translating', t('sidebar.translating'));
      updateSendButton();
      renderConversationList();
    }

    if (sendStart.signal.aborted) throw _sendAbortError();
    if (typeof runtimeScope.updateContextBar === 'function') {
      runtimeScope.updateContextBar();
    }
    if (!runtimeScope.ConversationTurnStore) {
      throw new Error('Turn runtime unavailable — reload the page.');
    }
    let acknowledgement;
    let selectedInjectMode = injectMode;
    let ownedImagePayload;
    for (let submissionAttempt = 0; submissionAttempt < 2; submissionAttempt += 1) {
      try {
        if (!ownedImagePayload && draft.images.length) {
          const images = await Promise.all(draft.images.map((image) =>
            _ensureOwnedImageAttachment(image, sendStart.signal)));
          ownedImagePayload = { ...msgPayload, images };
        }
        /* Every repeat sends the same frozen request and command identity,
         * so a commit whose ACK was lost replays instead of duplicating.
         * A Stop never aborts the request already sent: its answer (aborted
         * by the Stop fence, or committed and then stopped) is the only
         * authority on whether the Turn exists; an immediate re-read can
         * race the commit and restore a draft the server also kept. */
        acknowledgement = await retryTransientSendStartup({
          signal: sendStart.signal,
          inFlightOnCancel: 'settle',
          run: (signal) => runtimeScope.ConversationTurnStore.submitConversation(
            conv, (ownedImagePayload || msgPayload),
            sendConfig, {
              ...buildTurnSubmissionExtra({
                commandId: draft.commandId,
                settings: sendSettings,
                config: sendConfig,
                signal,
                injectMode: selectedInjectMode,
              }),
              ...(capturedTurnIntent ? { turnIntent: capturedTurnIntent } : {}),
            }),
          onRetry: announceAutomaticRetry,
        });
        break;
      } catch (submissionError) {
        if (submissionAttempt > 0 || selectedInjectMode
            || !_isLaneBusySendError(submissionError)) {
          throw submissionError;
        }
        /* The lane became busy after the idle preflight. Return the timeline
         * and composer to their exact pre-send state before asking for new
         * authority; retry then reuses the same idempotency command identity. */
        clearOptimisticEcho();
        _restoreCapturedComposerDraft(draft);
        const racedChoice = await _promptInjectMode(convId);
        if (racedChoice === 'cancel') {
          _forgetComposerCommand(draft.commandId);
          return false;
        }
        selectedInjectMode = racedChoice;
        _clearCapturedComposerDraft(draft);
        showOptimisticEcho(selectedInjectMode);
      }
    }

    if (acknowledgement?.aborted) {
      clearOptimisticEcho();
      _restoreCapturedComposerDraft(draft);
      _forgetComposerCommand(draft.commandId);
      debugLog('Send cancelled before the turn was created.', 'info');
      return;
    }
    accepted = Boolean(
      acknowledgement?.submittedTurn
      || acknowledgement?.turn
      || acknowledgement?.queued
      || acknowledgement?.steered,
    );
    if (!accepted) {
      throw new Error('The server returned an invalid turn acknowledgement.');
    }

    if (translationWait) {
      const projection = acknowledgement.submittedTurn?.projection;
      composerTranslationStatus.finish(translationWait,
        projection?.translation?.sendFailure || projection?._translateFailed
          ? 'failed' : 'completed',
        projection?.translation?.model || projection?._translateModel);
    }

    clearOptimisticEcho();
    _consumeAcceptedComposerDraft(draft);
    _applyAcceptedConversationTitle(conv, draft);
    runtimeScope.ConversationSurfacePresentation?.followLatest?.();
    renderConversationList();
    buildTurnNav(conv);

    userStopped = Boolean(conv._translateAborted || sendStart.stoppedByUser());
    if (userStopped && runtimeScope.ConversationTurnRead?.activeMainAttemptId?.(conv)) {
      await runtimeScope.ConversationTurnStore.abortConversation(conv);
    }
    if (acknowledgement.steered) {
      debugLog(t('steer.injected'), 'info');
      if (typeof showToast === 'function') showToast(t('steer.injected'), 'success');
    } else if (acknowledgement.queued) {
      const position = Number(acknowledgement.position || 0);
      const steerFallback = acknowledgement.steerFallback === true;
      debugLog(steerFallback
        ? 'Steer window closed; message queued at position ' + position + '.'
        : 'Message queued at position ' + position + '.', 'info');
      if (typeof showToast === 'function') {
        showToast(
          t(steerFallback ? 'queue.steerFallbackToast' : 'queue.queuedToast',
            { n: position }),
          'info',
        );
      }
    } else {
      debugLog('Turn accepted: ' + draft.commandId, 'success');
    }
  } catch (error) {
    userStopped = Boolean(conv._translateAborted || sendStart.stoppedByUser());
    clearOptimisticEcho();
    let committed = false;
    try {
      await withProjectHydration(conv, () => runtimeScope.ConversationTurnStore?.hydrateConversation(conv));
      committed = _commandIsVisibleInAuthority(conv, draft.commandId);
      if (committed) {
        accepted = true;
        /* Authority holds the commit, so the receipt must describe it. The
         * `finally` block is only correct for a send that did NOT commit;
         * leaving this to it rendered a successful queued send as
         * "提交未完成". */
        if (translationWait) {
          const projection = _committedInputTurn(conv, draft.commandId)?.projection;
          composerTranslationStatus.finish(translationWait,
            projection?.translation?.sendFailure || projection?._translateFailed
              ? 'failed' : 'completed',
            projection?.translation?.model || projection?._translateModel);
        }
        _consumeAcceptedComposerDraft(draft);
        _applyAcceptedConversationTitle(conv, draft);
        runtimeScope.ConversationSurfacePresentation?.followLatest?.();
        if (userStopped && runtimeScope.ConversationTurnRead?.activeMainAttemptId?.(conv)) {
          await runtimeScope.ConversationTurnStore.abortConversation(conv);
        }
      }
    } catch (refreshError) {
      console.warn(
        '[sendMessage] authoritative recovery failed:',
        refreshError?.message || refreshError,
      );
    }

    if (!committed) {
      _restoreCapturedComposerDraft(draft);
    }
    if (!committed && userStopped) {
      _forgetComposerCommand(draft.commandId);
      try {
        await Api.chat.abortConv(convId);
      } catch (abortError) {
        console.warn('[sendMessage] conversation abort marker failed:', abortError);
      }
    }
    const responseStatus = Number(
      error?.status || error?._status || error?.response?.status || 0,
    );
    // A 5xx/timeout can arrive after the command committed but before its ACK.
    // Keep its identity until authority confirms or a definitive 4xx rejects
    // it, including across explicit retries after storage has recovered.
    if (!committed && responseStatus >= 400 && responseStatus < 500
        && responseStatus !== 408 && responseStatus !== 429) {
      _forgetComposerCommand(draft.commandId);
    }
    if (!committed && !userStopped) {
      const detail = sendFailureToastDetail(error, convId, responseStatus);
      debugLog('Turn command failed: ' + detail, 'error');
      if (typeof showToast === 'function') {
        showToast(detail, 'error');
      }
    }
  } finally {
    clearOptimisticEcho();

    if (translationWait) composerTranslationStatus.finish(translationWait,
      userStopped || sendStart.signal.aborted ? 'cancelled' : 'failed');
    sendStart.finish();
    if (willTranslate) {
      conv._translating = false;
      conv._translateAborted = false;
      conv._translateAbortCtrl = null;
    }
    /* The status bubble lives in the conversation's transient overlay, which
     * survives view switches — remove it even if the user navigated away
     * mid-send, otherwise it pins to the bottom as a stale 翻译中… row. */
    _removeTranslatingBubble(convId);
    if (activeConvId === convId) {
      if (!accepted
          && (runtimeScope.ConversationTurnRead?.ordered?.(conv) || []).length === 0) {
        runtimeScope.requestAuthoritativeConversationRender(convId);
      }
    }
    renderConversationList();
    updateSendButton();
  }
  /* The outer serializer may drain one send intent received while this
   * command was in flight. Transient failures never reach this point; a user
   * stop or definitive failure is a hard boundary that leaves the restored
   * draft with the user. */
  return accepted && !userStopped;
}

// ══════════════════════════════════════════════════════
//  Non-blocking background translation → auto-start assistant
// ══════════════════════════════════════════════════════

// Input translation is part of the accepted turn command. Output translation
// starts from the turn-settlement callback in conversation_turn_store.js.

// ══════════════════════════════════════════════════════
//  Pending Message Queue — dispatch, UI, cancel
// ══════════════════════════════════════════════════════

/**
 * Count of DISPATCHABLE queued messages for a conversation.
 *
 * Mirrors the backend's `_get_queue_depth` (packages/tofu-server/src/execution_host), which
 * excludes the legacy autopilot marker (kind='autopilot'). That compatibility
 * row is not dispatchable; the new ``goal_continuation`` command is. Every frontend
 * gate that means "is there pending work the backend will start next?" MUST
 * use this — using the raw Map length instead makes an armed-but-idle
 * legacy marker look like a permanently stuck queued message (ghost "Dispatching…"
 * bubble + a doomed ~15s _checkForQueuedTask retry loop).
 */
function _dispatchableQueueCount(convId) {
  return _queueItemsForConversation(convId)
    .filter((item) => item && item.kind !== 'autopilot').length;
}
if (typeof window !== 'undefined') runtimeScope._dispatchableQueueCount = _dispatchableQueueCount;

/** Read the queue from the same immutable store that projects the transcript. */
function _queueItemsForConversation(convId) {
  if (!convId || !runtimeScope.ConversationTurnStore) return [];
  const state = runtimeScope.ConversationTurnStore.readRuntimeState?.(convId);
  return Array.isArray(state?.queueItems) ? state.queueItems : [];
}

async function _waitForVlmParsing(userMsg, convId, signal) {
  if (!userMsg.pdfTexts || userMsg.pdfTexts.length === 0) return;
  // 2026-05-06 (Option C): with parallel uploads, some entries may still be
  // in the TEXT-parse phase when sendMessage fires. Wait for those first —
  // `method === 'parsing'` means the text-extract call is still in flight.
  const MAX_TEXT_WAIT = 300; // 5 min safety cap (large PDFs can take 2 min)
  for (let i = 0; i < MAX_TEXT_WAIT; i++) {
    if (signal?.aborted) throw _sendAbortError();
    const stillExtracting = userMsg.pdfTexts.filter(p => p && p.method === 'parsing');
    if (stillExtracting.length === 0) break;
    if (i === 0) {
      console.log(`%c[Upload-Wait] Waiting for ${stillExtracting.length} PDF text-parse(s)…`, 'color:#f59e0b;font-weight:bold');
    }
    await new Promise(r => setTimeout(r, 1000));
  }
  // Check if any PDFs are still VLM-parsing
  const parsing = userMsg.pdfTexts.filter(p => p.vlmStatus === 'parsing');
  if (parsing.length === 0) {
    console.log('%c[VLM-Wait] All PDFs already done, no wait needed', 'color:#22c55e');
    return;
  }
  console.log(`%c[VLM-Wait] Waiting for ${parsing.length} PDF(s) to finish VLM parsing…`, 'color:#f59e0b;font-weight:bold');
  const _vlmTurnId = 'transient:vlm-document-processing';
  const _showVlmStatus = (detail) => {
    if (activeConvId !== convId || !runtimeScope.ConversationTransientTurns) return;
    const conv = conversations.find((item) => item?.id === convId);
    if (!conv) return;
    runtimeScope.ConversationTransientTurns.upsert(
      conv,
      createTransientStatusTurn({
        conversationId: convId,
        turnId: _vlmTurnId,
        phase: 'document_processing',
        label: 'Waiting for VLM PDF parsing…',
        detail,
      }),
    );
  };
  const _removeVlmStatus = () => {
    const conv = conversations.find((item) => item?.id === convId);
    if (conv) runtimeScope.ConversationTransientTurns?.remove?.(conv, _vlmTurnId);
  };
  if (activeConvId === convId) {
    _showVlmStatus('');
    scrollToBottom();
  }
  try {
    // Poll until all PDFs finish VLM (done/done-skipped/failed/timeout/unavailable)
    const MAX_VLM_WAIT = 180; // 180 × 1s = 3 minutes max
    for (let attempt = 0; attempt < MAX_VLM_WAIT; attempt++) {
      if (signal?.aborted) throw _sendAbortError();
      await new Promise(r => setTimeout(r, 1000));
      const stillParsing = userMsg.pdfTexts.filter(p => p.vlmStatus === 'parsing');
      if (stillParsing.length === 0) {
        console.log(`%c[VLM-Wait] ✓ All PDFs VLM-done (waited ${attempt}s)`, 'color:#22c55e;font-weight:bold');
        break;
      }
      if (activeConvId === convId) {
        const progress = stillParsing.map(p =>
          `${p.name.slice(0, 15)}${p.vlmProgress ? ': ' + p.vlmProgress : ''}`);
        _showVlmStatus(`VLM parsing: ${progress.join(', ')} (${attempt}s)`);
      }
    }
  } finally {
    _removeVlmStatus();
  }
}

/* ── Input-area queue bar ───────────────────────────────────────────────
 * Regular queued messages are rendered INLINE in the transcript by the
 * ConversationSurface (``conversation-queue-item``), so this bar must NOT
 * repeat them. The only queue entry the transcript view-model deliberately
 * excludes is the legacy AUTOPILOT sentinel. New Goal Mode continuations are
 * regular turn-native queue rows and render inline with other pending turns.
 */
const _QUEUE_ICON_AUTOPILOT = `<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><circle cx="12" cy="12" r="9"/><circle cx="12" cy="12" r="3"/><path d="M12 3v6M12 15v6M3 12h6M15 12h6"/></svg>`;
const _QUEUE_ICON_X = `<svg width="10" height="10" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round"><path d="M5 5l14 14M19 5L5 19"/></svg>`;

/**
 * Render a legacy autopilot marker above the input area.
 *
 * Real queued messages appear inline in the transcript (ConversationSurface);
 * this bar only paints the autopilot sentinel, which the transcript
 * view-model filters out.
 *
 * CROSS-CONV BLEED GUARD — the input-bar marker is a SINGLE shared DOM node
 * (``#pendingQueueBar`` in ``#pendingQueueContainer``), while TurnStore owns
 * one queue per conversation. Every DOM mutation must therefore be gated on
 * ``convId === activeConvId``: queue refresh, autopilot arm/disarm, and
 * TurnStore hydration run asynchronously, so work for conversation A can finish after the
 * user switched to conv B and unconditionally paint A's marker into B's visible
 * bar. The normalized store is still updated for the inactive conversation;
 * only its paint is suppressed.
 *
 * The removal branch (``queue-removing``+timeout) is likewise gated so a stale
 * empty render for an inactive conv can't tear down the bar that
 * currently belongs to the active conv.
 */
function renderPendingQueueUI(convId) {
  const _isActive = (typeof activeConvId !== 'undefined') && convId === activeConvId;
  let container = document.getElementById("pendingQueueBar");
  const sentinels = _queueItemsForConversation(convId)
    .filter((item) => item && item.kind === 'autopilot');
  if (sentinels.length === 0) {
    if (container && _isActive) {
      container.classList.add('queue-removing');
      setTimeout(() => {
        /* Idempotent: only remove if nothing repainted since. A later
         * ``renderPendingQueueUI(activeConvId)`` clears ``queue-removing`` when
         * it repopulates the same container. */
        if (container && container.parentNode && container.classList.contains('queue-removing')) {
          container.remove();
        }
      }, 200);
    }
    return;
  }
  if (!_isActive) return;
  if (!container) {
    container = document.createElement("div");
    container.id = "pendingQueueBar";
    container.className = "pending-queue-bar";
    const queueHost = document.getElementById("pendingQueueContainer");
    if (queueHost) queueHost.appendChild(container);
  }
  container.classList.remove('queue-removing');
  /* Cancel on the sentinel row = DISARM (not just queue-remove). */
  const apLabel = (typeof t === 'function') ? t('autopilot.pendingTakeover') : 'Autonomous continuation queued';
  const apCancelTitle = (typeof t === 'function') ? t('autopilot.cancelTakeover') : 'Cancel autonomous continuation';
  const headerLabel = (typeof t === 'function') ? t('autopilot.armedShort') : 'Autonomous mode armed';
  const rows = sentinels.map(() => `<div class="pending-queue-item pending-queue-autopilot">
    <span class="queue-item-number queue-item-autopilot-icon">${_QUEUE_ICON_AUTOPILOT}</span>
    <span class="queue-item-text">${escapeHtml(apLabel)}</span>
    <button class="queue-item-cancel" data-tofu-action="cancelAutopilotMarker('${convId}')" title="${escapeHtml(apCancelTitle)}">${_QUEUE_ICON_X}</button>
  </div>`).join("");
  container.innerHTML = `<div class="queue-header">
    <span class="queue-header-label">${escapeHtml(headerLabel)}</span>
  </div><div class="queue-items">${rows}</div>`;
}

/**
 * Cancel a legacy autopilot marker from the queue bar. The disarm endpoint
 * also cancels current GoalRun/queued-continuation state.
 */
function cancelAutopilotMarker(convId) {
  if (typeof Api !== 'undefined' && Api.chat && Api.chat.disarmAutopilot) {
    Api.chat.disarmAutopilot(convId)
      .then((resp) => {
        /* Fold the just-concluded run instantly even with no live stream. */
        if (typeof _applyDisarmResponse === 'function') _applyDisarmResponse(convId, resp);
        if (typeof _refreshServerQueue === 'function') _refreshServerQueue(convId);
      })
      .catch((e) => console.warn('[Autopilot] disarm (queue cancel) failed:', e && e.message));
  }
  /* Reflect the cancel in the toolbar toggle for the active conv. */
  const _conv = (typeof getActiveConv === 'function') ? getActiveConv() : null;
  if (_conv && _conv.id === convId && typeof autopilotEnabled !== 'undefined' && autopilotEnabled
      && typeof _applyAutopilotUI === 'function') {
    _applyAutopilotUI(false);
    if (typeof captureActiveConversationSettings === 'function') captureActiveConversationSettings();
  }
  debugLog('Autopilot canceled — virtual user will not take over', 'info');
}
if (typeof window !== 'undefined') runtimeScope.cancelAutopilotMarker = cancelAutopilotMarker;

async function _refreshServerQueue(convId) {
  const conv = conversations.find((item) => item && item.id === convId);
  if (!conv) return;
  try {
    await withProjectHydration(conv, () => runtimeScope.ConversationTurnStore.hydrateConversation(conv));
    renderPendingQueueUI(convId);
    updateSendButton();
  } catch (err) {
    console.warn('[Queue] authoritative refresh failed:', err);
  }
}
/* ===== migrated source: main/main_toolbar_ui.js ===== */
/* Toolbar composition: mode/agent/Flow actions and startup policy. Model-picker
 * projection, rendering, search and popup lifecycle live in the typed owner;
 * this section injects services and retains model/persistence actions until
 * their state authority migrates. Composed after the ESM prelude, before boot. */

// ══════════════════════════════════════════════════════
//  The ESM prelude installs the typed model-capability controller. Retained
//  consumers keep only a fail-open boundary; they never recreate taxonomy
//  state or a second hardcoded exclusion list.
// ══════════════════════════════════════════════════════
/** One-shot warning when an isolated entry omits the typed capability port.
 *  Kept debounced (per-page-load) so a big model list doesn't spam the console.
 *  Referenced by guarded filters here and in visibility_defaults.js. */
var _modelCapsMissingWarned = false;
function _warnModelCapsMissing() {
  if (_modelCapsMissingWarned) return;
  _modelCapsMissingWarned = true;
  try { console.warn('[Tofu] isChatModel unavailable — showing all models unfiltered (non-chat models may appear in the picker)'); } catch (_) {}
}
if (typeof window !== 'undefined') runtimeScope._warnModelCapsMissing = _warnModelCapsMissing;

// Everyday chat capabilities; aliases air/pro/studio normalize to chat.
// Keep this wire-default table in parity with packages/tofu-tasks/src.
const _CHAT_MODE_DEFAULTS = {
  chat: {
    searchMode: 'multi',
    fetchEnabled: true,
    codeExecEnabled: true,
    memoryEnabled: true,
  },
};
if (typeof window !== 'undefined') runtimeScope._CHAT_MODE_DEFAULTS = _CHAT_MODE_DEFAULTS;

function _applyChatModeUI(mode) {
  chatMode = 'chat';
  const d = _CHAT_MODE_DEFAULTS.chat;
  if (typeof _applySearchModeUI === 'function') _applySearchModeUI(d.searchMode);
  if (typeof _applyFetchEnabledUI === 'function') _applyFetchEnabledUI(d.fetchEnabled);
  if (typeof _applyCodeExecUI === 'function') _applyCodeExecUI(d.codeExecEnabled);
  if (typeof _applyMemoryUI === 'function') _applyMemoryUI(d.memoryEnabled);
  paintOptionalProjectAttachment(document, t);
  if (typeof updateSubmenuCounts === 'function') updateSubmenuCounts();
}
if (typeof window !== 'undefined') runtimeScope._applyChatModeUI = _applyChatModeUI;

// Compatibility action names only: remove when the shell template binds its
// optional project action directly. No capability selection or project gating.
function toggleChatModeMenu(e) {
  if (e) e.stopPropagation();
  runtimeScope.openProjectModal();
}
if (typeof window !== 'undefined') runtimeScope.toggleChatModeMenu = toggleChatModeMenu;
function closeChatModeMenu() {
  document.getElementById('chatModeMenu')?.classList.remove('open');
}
if (typeof window !== 'undefined') runtimeScope.closeChatModeMenu = closeChatModeMenu;
function setChatMode(mode) {
  if (mode === 'studio') runtimeScope.openProjectModal();
  _applyChatModeUI('chat');
  captureActiveConversationSettings();
}
if (typeof window !== 'undefined') runtimeScope.setChatMode = setChatMode;
function onProjectAttached() {
  paintOptionalProjectAttachment(document, t);
}
if (typeof window !== 'undefined') runtimeScope.onProjectAttached = onProjectAttached;
function onProjectCleared() {
  paintOptionalProjectAttachment(document, t);
}
if (typeof window !== 'undefined') runtimeScope.onProjectCleared = onProjectCleared;


// ══════════════════════════════════════════════════════
// Agent interaction mode — Standard / Delegate / Plan / Autopilot
//
// One radio surface projects the planMode / autopilotEnabled / delegateMode
// wire flags. Optional project attachment is a separate workspace action.
// ══════════════════════════════════════════════════════

const _AGENT_MODE_LABEL_KEYS = Object.freeze({
  standard: 'toolbar.standardMode',
  delegate: 'toolbar.delegateMode',
  plan: 'toolbar.planMode',
  autopilot: 'toolbar.autopilot',
});

function _paintAgentModeUI() {
  const mode = resolveAgentMode(planMode, autopilotEnabled, delegateMode);
  const workflowSelected = !!activeFlow;
  const trigger = document.getElementById('agentModeToggle');
  if (trigger) {
    trigger.dataset.mode = workflowSelected ? 'workflow' : mode;
    trigger.classList.toggle(
      'has-active', workflowSelected || mode !== 'standard');
  }
  const label = document.getElementById('agentModeLabel');
  const labelKey = _AGENT_MODE_LABEL_KEYS[mode];
  if (label) {
    if (workflowSelected) {
      label.removeAttribute('data-i18n');
      label.textContent = _flowDisplayName(activeFlow);
    } else {
      label.dataset.i18n = labelKey;
      label.textContent = typeof t === 'function' ? t(labelKey) : labelKey;
    }
  }
  document.querySelectorAll('#agentModeMenu .agent-mode-item').forEach((item) => {
    const selected = !workflowSelected && item.dataset.mode === mode;
    item.classList.toggle('selected', selected);
    item.classList.toggle('active', selected);
    item.setAttribute('aria-checked', selected ? 'true' : 'false');
  });
}

/* Paint-only and atomic: restore paths use this without persisting. */
function _applyAgentModeUI(mode) {
  const flags = agentModeFlags(mode);
  planMode = flags.planMode;
  autopilotEnabled = flags.autopilotEnabled;
  delegateMode = flags.delegateMode;
  const autopilotBadge = document.getElementById('autopilotBadge');
  if (autopilotBadge) autopilotBadge.style.display = autopilotEnabled ? '' : 'none';
  _paintAgentModeUI();
}
if (typeof window !== 'undefined') runtimeScope._applyAgentModeUI = _applyAgentModeUI;

/* Compatibility paint ports for retained callers. User actions go through
 * setAgentMode(), which also owns persistence and Autopilot disarm. */
function _applyPlanModeUI(on) {
  _applyAgentModeUI(on ? 'plan'
    : resolveAgentMode(false, autopilotEnabled, delegateMode));
}
if (typeof window !== 'undefined') runtimeScope._applyPlanModeUI = _applyPlanModeUI;

/* One accepted turn owns an immutable interaction config. All controls that
 * can change the loop owner (Agent mode, Flow, or a Plan-required capability)
 * consult the same guard so a secondary switch cannot visually bypass the
 * disabled Agent-mode trigger during start/stop handshakes. */
function _agentInteractionChangeBlocked() {
  const conv = typeof getActiveConv === 'function' ? getActiveConv() : null;
  if (!conv) return false;
  return Boolean(
    (typeof convIsBusy === 'function' && convIsBusy(conv))
    || conv._translating || conv._genStartCtrl
    || runtimeScope.ConversationTurnStore?.attemptStopState?.(conv)
  );
}
if (typeof window !== 'undefined') {
  runtimeScope._agentInteractionChangeBlocked = _agentInteractionChangeBlocked;
}

function _setAgentModeLocked(on) {
  const locked = !!on, ariaDisabled = String(locked);
  const trigger = document.getElementById('agentModeToggle');
  for (const c of [trigger, document.getElementById('flowToggle')]) {
    if (!c) continue;
    if (c.disabled !== locked) c.disabled = locked;
    if (c.getAttribute('aria-disabled') !== ariaDisabled) c.setAttribute('aria-disabled', ariaDisabled);
  }
  if (trigger) {
    const titleKey = locked ? 'toolbar.agentModeLockedTooltip' : 'toolbar.agentModeTooltip';
    if (trigger.getAttribute('data-i18n-title') !== titleKey) trigger.setAttribute('data-i18n-title', titleKey);
    const title = typeof t === 'function' ? t(titleKey) : trigger.title;
    if (trigger.title !== title) trigger.title = title;
  }
  document.querySelectorAll('#agentModeMenu button, .mobile-agent-mode-item, #mobileFlow, #flowMenuList button')
    .forEach(item => { if (item.disabled !== locked) item.disabled = locked; });
  if (locked) {
    const sm = document.getElementById('submenuAgentMode');
    sm?.classList.remove('open');
    sm?.querySelector('.submenu-trigger')?.classList.remove('open');
    if (trigger?.getAttribute('aria-expanded') !== 'false') trigger?.setAttribute('aria-expanded', 'false');
    _flowMenuRenderGeneration++;
  }
}
if (typeof window !== 'undefined') runtimeScope._setAgentModeLocked = _setAgentModeLocked;

function setAgentMode(requestedMode) {
  if (_agentInteractionChangeBlocked()) return false;
  const mode = normalizeAgentMode(requestedMode);
  const wasAutopilot = autopilotEnabled;
  if (typeof _applyFlowUI === 'function') _applyFlowUI('');
  _applyAgentModeUI(mode);
  if (typeof _applyImageGenUI === 'function') _applyImageGenUI(false);
  if (mode === 'plan' && typeof _applyHumanGuidanceUI === 'function') {
    _applyHumanGuidanceUI(true);
  }
  if (wasAutopilot && mode !== 'autopilot') _disarmAutopilot();
  captureActiveConversationSettings();
  if (typeof updateSubmenuCounts === 'function') updateSubmenuCounts();
  _closeAgentModeMenu();
  debugLog(`Agent mode: ${mode}`, 'success');
  return true;
}
if (typeof window !== 'undefined') runtimeScope.setAgentMode = setAgentMode;

/* Legacy callable names remain for extensions and old cached markup. */
function togglePlanMode() {
  return setAgentMode(planMode ? 'standard' : 'plan');
}
if (typeof window !== 'undefined') runtimeScope.togglePlanMode = togglePlanMode;

/* Cached integrations may still ask for a mode; attachments do not select it. */
function _deriveChatModeFromFlags(conv) {
  return 'chat';
}
if (typeof window !== 'undefined') runtimeScope._deriveChatModeFromFlags = _deriveChatModeFromFlags;

/* Provider preference chip: a real popover, not a native <select> — the
 * OS popup ignores page styling entirely and rendered as an alien widget
 * inside the polished panel. The menu lives on document.body so the
 * scrolling list container can never clip it; one menu exists at a time. */
/* Temporary picker seam; delete when toolbar model actions migrate. Display,
 * search and popup resources belong to one typed owner; persistence stays here. */
let _modelPickerUi = null;
let _extRuntimes = [];
const _extWarmedSubs = new Set();
function _getModelPickerUi(list = document.getElementById('presetDropdownList') || document.getElementById('presetDropdown')) {
  if (_modelPickerUi) return _modelPickerUi;
  _modelPickerUi = createModelPicker({
    window, document, list,
    selection: () => ({
      modelId: config.model || serverModel,
      preferredProviderId: config._modelIsProvisional
        ? (typeof serverProvider !== 'undefined' ? serverProvider : '')
        : (config.preferredProviderId || ''),
      modelRef: config.modelRef,
      externalRuntime: config.externalRuntime || null,
    }),
    hiddenModels: () => _hiddenModels,
    isChatModel: model => { if (typeof runtimeScope.isChatModel === 'function') return runtimeScope.isChatModel(model); _warnModelCapsMissing(); return true; },
    groupKey: model => model.routing_v2 ? (model.pending_identity ? '__pending_identity__' : (model.creator_id || '__models__'))
      : runtimeScope.modelGroupKey({ brand: model.brand, name: model.provider_name }, model),
    groupLabel: (key, model) => model.routing_v2 ? (model.pending_identity ? t('settings.matrixProviderModels')
      : runtimeScope.modelCreatorLabel(model.creator_id || '', model.creator_name || '', model.model_id || '')) : runtimeScope.modelGroupLabel(key, model.provider_name),
    compare: typeof _compareModelsByDisplayName === 'function' ? _compareModelsByDisplayName : undefined,
    fold: typeof runtimeScope.modelDisplayUnits === 'function' ? runtimeScope.modelDisplayUnits : undefined,
    recentIds: () => typeof runtimeScope.recentModels === 'function' ? runtimeScope.recentModels() : [],
    shortName: id => typeof _modelShortName === 'function' ? _modelShortName(id) : id,
    brand: model => {
      const brand = (model.brand || '').trim(), credential = brand === 'oauth' || brand === 'adapter';
      if (!(model.routing_v2 && !model.pending_identity) && brand && !credential) return brand;
      if (!(model.routing_v2 && !model.pending_identity) && credential) return runtimeScope.modelGroupKey({ brand: model.brand, name: model.provider_name }, model);
      return typeof _modelBrand === 'function' ? _modelBrand(model.model_id, model.creator_id)
        : (typeof _detectBrand === 'function' ? _detectBrand(model.model_id) : 'generic');
    },
    icon: (brand, size) => typeof _brandSvg === 'function' ? _brandSvg(brand, size) : '', text: t,
    select: model => (model.external_runtime || model.routing_v2) ? selectModelRoute(model) : selectModel(model.model_id),
    restartRuntime: () => { if (typeof restartServer === 'function') restartServer(); },
    isCoordinatorConversation: () => {
      const conv = typeof getActiveConv === 'function' ? getActiveConv() : null;
      const id = conv?.id || '';
      return Boolean(id && (runtimeScope.isCoordinatorConversation?.(id) || conv?._coordinatorSource || String(id).startsWith('coordinator-')));
    },
    openSettings: target => {
      if (typeof runtimeScope.openSettings === 'function') runtimeScope.openSettings();
      if (typeof runtimeScope.switchSettingsTab === 'function') {
        runtimeScope.switchSettingsTab(target === 'providers' ? 'api' : 'preset');
      }
    },
  });
  if (typeof retainedCompositionLifecycle !== 'undefined') retainedCompositionLifecycle.add(() => _modelPickerUi?.destroy());
  return _modelPickerUi;
}
function _modelRoutingDropdownModels(doc) {
  const covered = new Set((doc?.providers || []).map(p => p.provider_id));
  return (doc ? projectModelPickerCatalog(doc, _reasoningControls) : [])
    .concat(projectExternalRuntimeCatalog(_extRuntimes, covered));
}
function _refreshExtRouting() {
  Api?.modelRouting?.get?.({ timeout: 15000 }).then(r => { if (r) _adoptModelRoutingResponse(r); }).catch(() => {});
}
function _setExtRuntime(entry) {
  if (!entry?.subscription) return;
  _extRuntimes = _extRuntimes.filter(x => x?.subscription !== entry.subscription);
  if (entry.connected) _extRuntimes.push(entry);
  const rows = _modelRoutingDropdownModels(_modelPickerLastRouting);
  _populateModelDropdown(rows, Boolean(_modelPickerLastRouting || rows.length));
  _applyModelUI(config._modelIsProvisional ? null : config.model);
  if (entry.connected && entry.models?.length) _refreshExtRouting();
}
if (typeof window !== 'undefined') {
  const onExt = () => { _refreshServerConfigAfterSave?.(); _refreshExtRouting(); };
  window.addEventListener('tofu:ext-models', onExt);
  if (typeof retainedCompositionLifecycle !== 'undefined') retainedCompositionLifecycle.add(() => window.removeEventListener('tofu:ext-models', onExt));
}
function _refreshModelPickerSelection() { _modelPickerUi?.refreshSelection(); }
/* `authoritative`: the list comes from accepted routing (current or last-good).
 * The config phase can populate before any routing has arrived; that
 * placeholder is not an authoritative absence of image models. Availability is
 * re-applied on every population so a later authority re-shows the entry. */
function _populateModelDropdown(models, authoritative = true) {
  const dropdown = document.getElementById('presetDropdownList') || document.getElementById('presetDropdown');
  if (!dropdown || !Array.isArray(models)) return;
  _registeredModels = models;
  if (authoritative) _registeredModelsLoaded = true;
  _getModelPickerUi(dropdown).populate(models, {
    loading: !authoritative,
    routingDocument: _modelPickerLastRouting,
  });
  if (typeof _applyImageGenAvailability === 'function') _applyImageGenAvailability();
}

/* Validate config.model against the provider list, falling back when the
 * stored value doesn't exist in this deployment (fresh open-source deploys,
 * provider removals). Provenance-aware: a PROVISIONAL config.model is a
 * painted placeholder (hardcoded boot value / server default), not a stored
 * choice — validating it would "fall back" from a model the user never
 * picked and warn every boot (the "aws.claude-opus-4.8 I never selected"
 * loop), so the provisional case validates serverModel instead. */
function _reconcileConfigModelAvailability(chatModels) {
  const availableIds = new Set((chatModels || []).map(m => m.model_id));
  const currentModel = config._modelIsProvisional
    ? serverModel
    : (config.model || serverModel);
  if (!currentModel || availableIds.has(currentModel)) return;
  console.warn('[Config] Selected model is unavailable; keeping selection:', currentModel);
}
/* Load independent config policy and owner routing in parallel. Config's
 * hidden-model policy applies before the routing catalog and effort ladder. */
function _loadServerConfigAndPopulate() {
  return _modelPickerStartup.load();
}
/* Settings Save committed and applied the routing authority itself, so the
 * post-save repaint only needs the miscellaneous config projection. Refetching
 * the full aggregate here cost a ~550KB round trip and re-parse on every save. */
function _refreshServerConfigAfterSave() {
  return _modelPickerStartup.refreshConfig();
}
/* Temporary bridge while Settings and composer still share the retained
 * shell. Remove with that shell; projection/lifecycle stay in the typed owner. */
function _adoptModelRoutingResponse(response) {
  return _modelPickerStartup.adoptRouting(response);
}
let _modelPickerLastRouting = null;
let _configuredFallbackModelId = '';
let _configuredFallbackProviderId = '';
function _registeredFallbackRoute(conversationId) {
  const conv = typeof conversations !== 'undefined'
    ? conversations.find(item => item?.id === conversationId) : null;
  if (config.disableModelFallback === true || conv?.disableModelFallback === true
      || typeof config.model !== 'string' || !_registeredModelsLoaded) return null;
  const row = _registeredModels.find(model => model.model_id === _configuredFallbackModelId);
  if (!row || (typeof runtimeScope.isChatModel === 'function'
      && !runtimeScope.isChatModel(row))) return null;
  const preferredId = _configuredFallbackProviderId || row.provider_id || '';
  const preferredOption = preferredId && Array.isArray(row.provider_options)
    ? row.provider_options.find(opt => opt.provider_id === preferredId) : null;
  const preferredName = preferredOption?.provider_name || row.provider_name || '';
  return {
    model: row.model_id,
    ...(preferredId ? { providerId: preferredId } : {}),
    ...(preferredName ? { providerName: preferredName } : {}),
  };
}
const _modelPickerStartup = createModelPickerStartup({
  loadConfig: signal => Api.serverConfig.get({ signal, timeout: 15000 }),
  loadRouting: signal => Api.modelRouting.get({ signal, timeout: 15000 }),
  routingRevision: response => response?.revision ?? response?.model_routing?.revision,
  onBootReady: callback => {
    window.addEventListener('tofu:boot-ready', callback);
    return () => window.removeEventListener('tofu:boot-ready', callback);
  },

  isActive: () => !_effectiveHidden(),
  onActivityChange: callback => {
    document.addEventListener('visibilitychange', callback);
    return () => document.removeEventListener('visibilitychange', callback);
  },
  probeBootReady: async () => {
    const boot = await Api.get('/api/v4/boot', { onError: 'throw', timeout: 5000 });
    return boot?.status === 'ready';
  },
  applyConfig: data => {
      if (!data) throw new Error('Server config unavailable');
      /* Feature flags share this required first-screen response. Missing data
       * (older server / optional projection failure) makes the loader use its
       * dedicated endpoint fallback; unchanged refreshes repaint nothing. */
      void loadFeatureFlags(data.feature_flags);
      /* The context rail consumes this compact projection from the same
       * startup response. It must never fetch full MCP schemas just to count
       * them; the owner is loaded later in the composed script but registered
       * before this promise continuation can run. */
      if (data.mcp_tool_summary) runtimeScope.applyMcpToolSummary?.(data.mcp_tool_summary);
      if (data.model_pricing) _modelPricingCache = data.model_pricing;
      if (data.upload && typeof data.upload === 'object') runtimeScope._uploadShrinkPolicy = data.upload;
      if (data.context && typeof data.context === 'object') {
        runtimeScope._contextPolicy = data.context;
        runtimeScope.updateContextBar?.();
      }
      if (data.translation && typeof data.translation === 'object') runtimeScope._translationPolicy = data.translation;
      if (data.capability_taxonomy) runtimeScope.applyCapabilityTaxonomy?.(data.capability_taxonomy);
      _hiddenModels = new Set(data.hidden_models || []);
      _hiddenIgModels = new Set(data.hidden_ig_models || []);
      runtimeScope._loadIgModels?.();
      const cfgDefault = data.model_defaults?.default_model;
      if (cfgDefault) serverModel = cfgDefault;
      if (typeof serverProvider !== 'undefined') serverProvider = String(data.model_defaults?.default_provider_id || '').trim();
      _configuredFallbackModelId = String(data.model_defaults?.fallback_model || '').trim();
      _configuredFallbackProviderId = String(data.model_defaults?.fallback_provider_id || '').trim();
      if (Array.isArray(data.external_runtimes)) {
        _extRuntimes = data.external_runtimes;
        for (const [sub, fn] of [['antigravity', Api?.oauth?.antigravityStatus], ['opencode', Api?.oauth?.opencodeStatus]]) {
          const item = !_extWarmedSubs.has(sub) && _extRuntimes.find(e => e?.subscription === sub && e.connected && e.availability !== 'no_route' && e.refreshing && !e.models?.length);
          if (item && fn) {
            _extWarmedSubs.add(sub);
            fn({}).then(r => r?.state === 'ready' && r.models?.length && _setExtRuntime({ ...item, refreshing: false, models: r.models })).catch(() => {});
          }
        }
      }
      const _configModels = _modelRoutingDropdownModels(_modelPickerLastRouting);
      _populateModelDropdown(_configModels, Boolean(_modelPickerLastRouting || _configModels.length));

      /* The routing GET was launched in parallel; the coordinator applies
       * it only after hidden-model and capability policies above are ready. */
      _applyModelUI(config._modelIsProvisional ? null : config.model);
  },
  applyRouting: routingResponse => {
        const routingDocument = routingResponse && routingResponse.model_routing;

        if (!routingDocument) throw new Error('Model routing unavailable');
        _modelPickerLastRouting = routingDocument;
        // Accepted routing is a wake hint; the audio API owns callability.
        runtimeScope._audioCapabilitiesRoutingAccepted?.(routingResponse.revision ?? routingDocument.revision);
        _reasoningControls = Array.isArray(routingResponse?.reasoning_controls)
          ? routingResponse.reasoning_controls : undefined;
        const v2Models = _modelRoutingDropdownModels(
          routingDocument);
        /* A successful empty authority is authoritative too: never fabricate
         * a selectable model from the provisional server default. */
        _populateModelDropdown(v2Models, true);
        if (v2Models.length) {
          const selectedRef = config.modelRef;
          const selected = v2Models.find(row => {
            if (!selectedRef || typeof selectedRef !== 'object') return false;
            if (selectedRef.offering_id) {
              return row.provider_id === selectedRef.provider_id
                && row.offering_id === selectedRef.offering_id;
            }
            return row.creator_id === selectedRef.creator_id
              && row.model_id === selectedRef.model_id
              && (row.provider_id || '') === (config.preferredProviderId || '');
          });
          if (selected) _applyModelUI(config._modelIsProvisional ? null : selected.model_id);
          const routedChatModels = v2Models.filter(row => {
            if (_hiddenModels.has(row.model_id)) return false;
            return typeof runtimeScope.isChatModel !== 'function'
              || runtimeScope.isChatModel(row);
          });
          _reconcileConfigModelAvailability(routedChatModels);
        }
        _applyModelUI(config._modelIsProvisional ? null : config.model);
        _maybeAutoOpenSettings(routingDocument);
  },
  showFailure: error => {
    console.warn('[model picker] owner catalog load failed:', error?.message || error);
    /* Never turn a transport failure into a fake one-model authority. */
    const dropdown = document.getElementById('presetDropdownList');
    if (dropdown) {
      if (_modelPickerLastRouting && ![401, 403].includes(error?.status)) {
        _populateModelDropdown(_modelRoutingDropdownModels(_modelPickerLastRouting));
      } else {
        _modelPickerLastRouting = null;
        _registeredModels = [];
        dropdown.innerHTML = '';
      }
      dropdown.querySelectorAll('.ps-dd-loading').forEach(row => row.remove());
      const retry = document.createElement('button');
      retry.type = 'button';
      retry.className = 'ps-dd-loading';
      retry.dataset.i18n = 'toolbar.retryLoadingModels';
      retry.textContent = t('toolbar.retryLoadingModels');
      retry.addEventListener('click', () => {
        if (!_modelPickerLastRouting) _populateModelDropdown([], false);
        void _modelPickerStartup.load();
      }, { once: true });
      dropdown.appendChild(retry);
    }
    void loadFeatureFlags();
  },
});
retainedCompositionLifecycle.add(() => _modelPickerStartup.destroy());

/* Auto-open settings for explicit setup or an empty owner v2 authority. */
function _maybeAutoOpenSettings(modelRoutingDocument) {
  const params = new URLSearchParams(window.location.search);
  const fromBootstrap = params.get('setup') === '1';
  const accesses = modelRoutingDocument?.provider_accesses || [];
  const credentials = modelRoutingDocument?.credentials || [];
  const noKeys = !_extRuntimes.some(e => e?.connected && e.availability !== 'no_route')
    && (!accesses.some(a => a.enabled) || !credentials.some(c => c.enabled));

  if (fromBootstrap || noKeys) {
    // Clean up the URL so ?setup=1 doesn't persist on reload
    if (fromBootstrap) {
      const cleanUrl = window.location.pathname + window.location.hash;
      window.history.replaceState(null, '', cleanUrl);
    }
    // Open settings after a short delay for the UI to settle
    setTimeout(() => {
      /* The first-run wizard supersedes the bare "open Settings to the
       * providers tab" behaviour: it asks the ONE question a new user can
       * answer (API key vs subscription) and drives the existing surfaces
       * from there. ?setup=1 forces it past the dismissal flag; the no-keys
       * trigger respects it so a skipped wizard never re-nags. */
      if (typeof runtimeScope.maybeShowOnboarding === 'function') {
        // The owner exists: either it opened the wizard or the user already
        // dismissed it. Both outcomes are authoritative. Falling through on
        // the latter used to reopen the legacy Settings modal after every
        // reload, contradicting the durable onboarding dismissal.
        runtimeScope.maybeShowOnboarding({ force: fromBootstrap });
        return;
      }
      // Wizard module absent (stale bundle) — the old surface still works.
      if (typeof runtimeScope.openSettings === 'function') {
        runtimeScope.openSettings();
        // Switch to the API/providers tab
        if (typeof runtimeScope.switchSettingsTab === 'function') {
          runtimeScope.switchSettingsTab('api');
        }
        // Show a helpful hint
        const hint = document.getElementById('settingsStatusHint');
        if (hint) {
          hint.textContent = noKeys
            ? '⚠️ No API keys configured — please add a provider to get started.'
            : '✅ Server started successfully! Review your API configuration below.';
          hint.style.color = noKeys ? '#f7768e' : '#9ece6a';
        }
      }
    }, 500);
  }
}

function togglePresetDropdown(event) { _getModelPickerUi().toggle(event); }
function _commitSelectedModel(modelId, logLine) {
  _applyModelUI(modelId);
  _refreshModelPickerSelection();
  commitComposerModel(getActiveConv(), captureComposerModel(config));
  runtimeScope.pushRecentModel?.(modelId);
  try { localStorage.setItem('claude_client_config', JSON.stringify(_configForPersist())); }
  catch (e) { debugLog(`[selectModel] localStorage save failed: ${e.message}`, 'error'); }
  captureActiveConversationSettings();
  debugLog(logLine, 'success');
}
function selectModel(modelId) {
  const registered = _registeredModels.find(m => m.model_id === modelId);
  if (registered && (registered.external_runtime || registered.routing_v2)) return selectModelRoute(registered);
  Object.assign(config, { modelRef: null, preferredProviderId: '', externalRuntime: null, routing: {} });
  const depthSuffix = _isThinkingCapable(modelId) && config.thinkingDepth ? ` [${config.thinkingDepth.toUpperCase()}]` : '';
  _commitSelectedModel(modelId, `Model: ${modelId}${depthSuffix}`);
}
function selectModelRoute(modelRow) {
  if (!modelRow?.model_id) return false;
  const preferredProviderId = modelRow.external_runtime ? '' : (modelRow.provider_id || '');
  Object.assign(config, modelRow.external_runtime ? {
    modelRef: null, preferredProviderId: '', routing: {}, externalRuntime: { ...modelRow.external_runtime },
  } : {
    externalRuntime: null,
    modelRef: modelRow.pending_identity
      ? { provider_id: modelRow.provider_id, offering_id: modelRow.offering_id }
      : { creator_id: modelRow.creator_id, model_id: modelRow.model_id },
    preferredProviderId,
    routing: preferredProviderId ? { preferred_provider_id: preferredProviderId } : {},
  });
  _commitSelectedModel(modelRow.model_id, `服务商: ${modelRow.provider_name || '自动'} · 模型: ${modelRow.model_id}`);
  return true;
}

/* Explicit 429 recovery selects through the real picker, but the successor's
 * model is not a new composer preference. Snapshot and restore every ordinary
 * selection side effect, including the recent-model and local-config caches. */
function _cloneModelFields(src) {
  return {
    model: src.model,
    modelRef: src.modelRef ? { ...src.modelRef } : null,
    preferredProviderId: src.preferredProviderId || '',
    externalRuntime: src.externalRuntime ? { ...src.externalRuntime } : null,
  };
}
function _captureFallbackSelectionEffects() {
  const conv = typeof getActiveConv === 'function' ? getActiveConv() : null;
  const readLs = k => { try { return localStorage.getItem(k); } catch (_) { return null; } };
  return {
    config: { ..._cloneModelFields(config), routing: { ...(config.routing || {}) }, provisional: config._modelIsProvisional },
    conv: conv ? { value: conv, ..._cloneModelFields(conv), thinkingDepth: conv.thinkingDepth } : null,
    recentStored: readLs('tofu_recent_models'),
    stored: readLs('claude_client_config'),
  };
}
function _restoreFallbackSelectionEffects(snapshot) {
  Object.assign(config, _cloneModelFields(snapshot.config), {
    routing: snapshot.config.routing, _modelIsProvisional: snapshot.config.provisional,
  });
  if (snapshot.conv?.value) Object.assign(snapshot.conv.value, _cloneModelFields(snapshot.conv), { thinkingDepth: snapshot.conv.thinkingDepth });
  const writeLs = (k, v) => { try { v === null ? localStorage.removeItem(k) : localStorage.setItem(k, v); } catch (_) {} };
  writeLs('tofu_recent_models', snapshot.recentStored);
  writeLs('claude_client_config', snapshot.stored);
  _applyModelUI(snapshot.config.provisional ? null : snapshot.config.model);
  _refreshModelPickerSelection();
}
function toggleAutoTranslate() {
  _applyAutoTranslateUI(!autoTranslate);
  captureActiveConversationSettings();
  toolCardPresentation.refresh();
  debugLog(`Auto-Translate: ${autoTranslate ? "ON" : "OFF"}`, "success");
  let translateHintShown = null;
  try { translateHintShown = localStorage.getItem("claude_translate_hint_shown"); } catch (_) {}
  if (autoTranslate && !translateHintShown) {
    try { localStorage.setItem("claude_translate_hint_shown", "1"); } catch (_) {}
    showToast("", "Translation Tip", "Select text and press Ctrl+J to wrap it in &lt;notranslate&gt; — that part won't be translated.", 8000);
  }
}
function _applyAutoTranslateUI(enabled) {
  if (enabled !== undefined) {
    autoTranslate = !!enabled;
    try { localStorage.setItem("claude_auto_translate", JSON.stringify(autoTranslate)); } catch (_) {}
  }
  document.getElementById("translateToggle")?.classList.toggle("active", autoTranslate);
  const badge = document.getElementById("translateBadge");
  if (badge) badge.style.display = autoTranslate ? "" : "none";
}

function _closeToolbarSubmenus() {
  document.querySelectorAll(".toolbar-submenu.open").forEach(s => {
    s.classList.remove("open");
    const tr = s.querySelector(".submenu-trigger");
    if (tr) { tr.classList.remove("open"); tr.setAttribute('aria-expanded', 'false'); }
  });
}
function toggleSubmenu(id) {
  const el = document.getElementById(id);
  if (!el) return;
  const wasOpen = el.classList.contains("open");
  _closeToolbarSubmenus();
  if (!wasOpen) {
    el.classList.add("open");
    const tr = el.querySelector(".submenu-trigger");
    if (tr) { tr.classList.add("open"); tr.setAttribute('aria-expanded', 'true'); }
  }
}
document.addEventListener("click", e => {
  if (!(e.target instanceof Element)) return;
  if (!e.target.closest(".toolbar-submenu")) _closeToolbarSubmenus();
});

function updateSubmenuCounts() {
  /* Track whether any count pill's VISIBILITY flipped (display:none ↔
   * inline-block).  That pill is the only thing here that changes the
   * toolbar's natural content width — when it appears, the box must be
   * re-measured or the model name (.ps-label) truncates to fit the stale
   * --toolbar-w.  We reflow ONLY on an actual visibility change so plain
   * recomputes (e.g. depth toggles) stay free. */
  let widthChanged = false;
  const _setCount = (el, count) => {
    if (!el) return;
    el.textContent = count;
    const want = count > 0;
    if (el.classList.contains("visible") !== want) widthChanged = true;
    el.classList.toggle("visible", want);
  };

  // Gate the AI-drawing extra by model availability: hide the whole row when
  //   NO image-gen model is configured (a dead button otherwise). Uses the
  //   registered-model list captured at boot.
  _applyImageGenAvailability();

  // Extras drawer count = every orthogonal capability the user turned on.
  // (Scheduler, Swarm and Browser are default tools — no toggles — so they
  // don't count.)
  const extrasCount = (autoTranslate ? 1 : 0) + (humanGuidanceEnabled ? 1 : 0)
    + (imageGenEnabled ? 1 : 0);
  _setCount(document.getElementById("submenuExtrasCount"), extrasCount);
  const extrasTrigger = document.querySelector("#submenuExtras .submenu-trigger");
  if (extrasTrigger) extrasTrigger.classList.toggle("has-active", extrasCount > 0);

  /* A pill appeared/disappeared → toolbar's intrinsic width shifted by the
   * pill's box.  Re-measure so .ps-label gets its space back. */
  if (widthChanged && typeof _scheduleReflow === "function") _scheduleReflow();
}

/* Hide the AI-drawing toggle(s) when no image-gen model is configured — a
 * button that can't do anything is worse than an absent one. Detection reuses
 * the registered-model list (_registeredModels, replaced by the authenticated
 * v2 projection). Best-effort: if the list isn't ready yet we leave the row
 * visible; a successfully loaded empty authority is an authoritative absence. */
function _hasImageGenModel() {
  const models = (typeof _registeredModels !== 'undefined' && _registeredModels) || [];
  for (const m of models) {
    const caps = (m && m.capabilities) || [];
    for (let i = 0; i < caps.length; i++) {
      if (caps[i] === 'image_gen' || caps[i] === 'video_gen'
          || caps[i] === 'music_gen' || caps[i] === 'speech_gen') {
        return true;
      }
    }
  }
  return false;
}
if (typeof window !== 'undefined') runtimeScope._hasImageGenModel = _hasImageGenModel;

function _applyImageGenAvailability() {
  if (!_registeredModelsLoaded) return;
  const ok = _hasImageGenModel();
  // Keep #imageGenModeBtn & #mobileImageGenModeBtn (first-class 4-modality
  // Creation Studio entry) always visible — Creation Studio renders the Asset
  // Gallery and a 1-click subscription unlock CTA when no media route is bound.
  // Only hide the agent-chat image-tool toggle when no media model exists.
  const ids = ['imageGenToggle', 'mobileImageGenToggle'];
  for (const id of ids) {
    const el = document.getElementById(id);
    if (el) el.style.display = ok ? '' : 'none';
  }
  // If image-gen was somehow enabled but no model exists, turn it off so the
  // wire config never asks for a tool the server can't honor.
  if (!ok && typeof imageGenEnabled !== 'undefined' && imageGenEnabled
      && typeof _applyImageGenToolUI === 'function') {
    _applyImageGenToolUI(false);
  }
}
if (typeof window !== 'undefined') runtimeScope._applyImageGenAvailability = _applyImageGenAvailability;

function cycleSearchMode() {
  const modes = ["off", "multi"];
  const idx = modes.indexOf(searchMode === "single" ? "multi" : searchMode);
  _applySearchModeUI(modes[(idx + 1) % modes.length]);
  captureActiveConversationSettings();
  debugLog(`Search: ${searchMode}`, "success");
}

// ══════════════════════════════════════════════════════
// Autopilot (Virtual User auto-replies until VU emits TASK_DONE)
// ══════════════════════════════════════════════════════
function _applyAutopilotUI(enabled) {
  _applyAgentModeUI(enabled ? 'autopilot'
    : resolveAgentMode(planMode, false));
}

/* Turning Goal Mode off cancels its live/queued command and clears legacy
 * marker state. Paint-only restore paths never call this mutating port. */
function _disarmAutopilot() {
  const conv = typeof getActiveConv === 'function' ? getActiveConv() : null;
  if (conv && typeof Api !== 'undefined' && Api.chat?.disarmAutopilot) {
    Api.chat.disarmAutopilot(conv.id).then((response) => {
      if (typeof _applyDisarmResponse === 'function') {
        _applyDisarmResponse(conv.id, response);
      }
      if (typeof _refreshServerQueue === 'function') _refreshServerQueue(conv.id);
    }).catch((error) => console.warn(
      '[Autopilot] disarm failed:', error?.message || error));
  }
}

/**
 * Arm autopilot for the active conversation — the explicit "hand it over"
 * gesture (empty send while autopilot is ON).
 *
 * While an ordinary reply is streaming, the backend enqueues one explicit
 * Goal continuation behind that already-accepted turn. It is visible and
 * cancellable like other queued turns, survives reload, and never mutates the
 * running task's interpreter. An already-active GoalRun needs no successor.
 */
function _maybeArmAutopilot() {
  const conv = getActiveConv();
  if (!conv) return;
  if (!(typeof Api !== 'undefined' && Api.chat && Api.chat.armAutopilot)) return;
  Api.chat.armAutopilot(conv.id).then((r) => {
    if (r && r.armed) {
      debugLog("Goal Mode armed — continuation is active or queued", "success");
      if (typeof showToast === "function") {
        showToast("", t('autopilot.armedTitle'), t('autopilot.armedBody'), 4000);
      }
    }
    /* Hydrate the explicit continuation or active state projection. */
    if (typeof _refreshServerQueue === 'function') _refreshServerQueue(conv.id);
  }).catch((e) => console.warn('[Autopilot] arm failed:', e && e.message));
}
if (typeof window !== 'undefined') runtimeScope._maybeArmAutopilot = _maybeArmAutopilot;

/**
 * Kick autopilot on the active conversation when its reply has ALREADY
 * finished — the "push it forward" gesture (empty-Enter, autopilot ON, not
 * streaming). Creates a normal durable continuation turn and starts the same
 * GoalRun + FlowExecutor path used by an ordinary Goal Mode request.
 *
 * No-op when something is still streaming (the arm path covers that) or when
 * autopilot is off.
 */
async function _kickAutopilot() {
  const conv = getActiveConv();
  if (!conv) return;
  if (typeof autopilotEnabled !== 'undefined' && !autopilotEnabled) return;
  const streaming = typeof convIsBusy === 'function' && convIsBusy(conv);
  if (streaming) return;
  if (!(typeof Api !== 'undefined' && Api.chat && Api.chat.kickAutopilot)) return;
  let cfg = {};
  try {
    if (typeof _buildConvConfig === 'function') cfg = await _buildConvConfig(conv);
  } catch (e) {
    console.warn('[Autopilot] kick: _buildConvConfig failed, using defaults:', e && e.message);
  }
  try {
    const r = await Api.chat.kickAutopilot(conv.id, cfg);
    if (r && r.taskId) {
      debugLog('Autopilot taking over — virtual user is composing the next reply', 'success');
      try {
        await refreshConversationRuntime(conv.id);
      } catch (syncError) {
        console.warn(
          '[Autopilot] kick accepted; authoritative refresh will retry:',
          syncError && syncError.message,
        );
      }
      renderConversationList();
      updateSendButton();
    }
  } catch (e) {
    /* 409 = a task is already running for this conv (arm path applies). */
    console.warn('[Autopilot] kick failed:', e && e.message);
  }
}
if (typeof window !== 'undefined') runtimeScope._kickAutopilot = _kickAutopilot;

// ══════════════════════════════════════════════════════
// Debug-only saved Flow choices inside Agent Mode. Selection is exclusive.
// ══════════════════════════════════════════════════════

function _flowCatalogSnapshot() {
  return typeof _orchestrationFlowCatalog !== 'undefined'
      && _orchestrationFlowCatalog
    ? _orchestrationFlowCatalog.snapshot() : [];
}

function _applyFlowUI(flowVal) {
  /* A builtin Flow remains distinct from standalone Autopilot mode. */
  activeFlow = flowVal || '';
  // Reflect the radio-style selection in the unified dropdown list.
  document.querySelectorAll('#flowMenuList .flow-menu-item').forEach(el => {
    const selected = (el.dataset.flow || '') === activeFlow;
    el.classList.toggle('selected', selected);
    el.setAttribute('aria-selected', selected ? 'true' : 'false');
    el.setAttribute('aria-checked', selected ? 'true' : 'false');
    el.setAttribute('tabindex', selected ? '0' : '-1');
  });
  _paintAgentModeUI();
  if (typeof updateMobileSheet === 'function') updateMobileSheet();
}

function _reconcileActiveFlowCatalog(custom) {
  const picker = _loadedOrchestrationFlowPicker;
  if (!picker || typeof picker.reconcileOrchestrationFlowSelection !== 'function') return false;
  const next = picker.reconcileOrchestrationFlowSelection(activeFlow, custom, true);
  if (next === activeFlow) return false;
  _applyFlowUI(next);
  const conv = typeof getActiveConv === 'function' ? getActiveConv() : null;
  if (conv) {
    conv.activeFlow = next;
    if (typeof scheduleConversationSettingsPersist === 'function') {
      scheduleConversationSettingsPersist(conv);
    }
  }
  if (typeof updateSubmenuCounts === 'function') updateSubmenuCounts();
  if (typeof debugLog === 'function') {
    debugLog(t('toolbar.flowRemoved'), 'warning');
  }
  return true;
}

function _flowDisplayName(flowVal) {
  const picker = _loadedOrchestrationFlowPicker;
  if (picker && typeof picker.orchestrationFlowPickerDisplayName === 'function') {
    return picker.orchestrationFlowPickerDisplayName(
      flowVal, _flowCatalogSnapshot(), t);
  }
  if (flowVal) {
    void _ensureOrchestrationFlowPicker().then(() => _syncActiveFlowLabel()).catch(() => {});
  }
  return String(flowVal || '');
}

function _syncActiveFlowLabel() {
  _paintAgentModeUI();
  if (typeof updateMobileSheet === 'function') updateMobileSheet();
}

function setActiveFlow(flowVal) {
  /* Keep builtin flows on the Flow path; do not alias them to Agent Mode. */
  if (_agentInteractionChangeBlocked()) return false;
  const wasAutopilot = autopilotEnabled;
  const nextFlow = String(flowVal || '');
  if (nextFlow) {
    _applyAgentModeUI('standard');
    if (typeof _applyImageGenUI === 'function') _applyImageGenUI(false);
    if (wasAutopilot) _disarmAutopilot();
  }
  _applyFlowUI(nextFlow);
  captureActiveConversationSettings();
  if (typeof updateSubmenuCounts === 'function') updateSubmenuCounts();
  debugLog(
    activeFlow ? `Flow: ${_flowDisplayName(activeFlow)} — runs on the orchestration engine`
               : "Flow: none",
    "success",
  );
  _closeAgentModeMenu();
  return true;
}

function _closeAgentModeMenu() {
  const submenu = document.getElementById('submenuAgentMode');
  if (!submenu || !submenu.classList.contains('open')) return false;
  submenu.classList.remove('open');
  const trigger = document.getElementById('agentModeToggle');
  trigger?.classList.remove('open');
  trigger?.setAttribute('aria-expanded', 'false');
  _flowMenuRenderGeneration++;
  return true;
}

function toggleAgentModeMenu(event) {
  if (event) event.stopPropagation();
  const submenu = document.getElementById('submenuAgentMode');
  if (!submenu) return false;
  const willOpen = !submenu.classList.contains('open');
  if (!willOpen) return _closeAgentModeMenu();
  toggleSubmenu('submenuAgentMode');
  const workflows = document.getElementById('agentWorkflowSection');
  if (workflows && workflows.style.display !== 'none') _populateFlowMenu();
  return true;
}

function handleAgentModeMenuTriggerKey(event) {
  if (!event || (event.key !== 'ArrowDown' && event.key !== 'ArrowUp')) {
    return false;
  }
  event.preventDefault();
  event.stopPropagation();
  const menu = document.getElementById('submenuAgentMode');
  const wasOpen = !!menu?.classList.contains('open');
  if (!wasOpen) toggleAgentModeMenu();
  const rows = document.querySelectorAll(
    '#agentModeMenu [role="radio"]:not(:disabled)');
  if (!rows.length) return false;
  let row = Array.prototype.find.call(rows, candidate =>
    candidate.getAttribute('aria-checked') === 'true');
  if (!row) row = event.key === 'ArrowUp' ? rows[rows.length - 1] : rows[0];
  const focusRow = () => {
    if (!menu?.classList.contains('open') || !row.isConnected || row.disabled) return;
    row.focus();
  };
  const focusRowWhenVisible = (remainingFrameChecks) => {
    if (!menu?.classList.contains('open') || !row.isConnected || row.disabled) return;
    const visibility = typeof window.getComputedStyle === 'function'
      ? window.getComputedStyle(row).visibility
      : 'visible';
    if (visibility !== 'hidden') {
      focusRow();
      return;
    }
    if (remainingFrameChecks > 0) {
      window.requestAnimationFrame(() => {
        focusRowWhenVisible(remainingFrameChecks - 1);
      });
    }
  };
  /* The popover animates visibility for 160 ms. Chromium refuses focus while
   * that transition still computes to hidden, so wait for a paintable frame.
   * Keep the retry bounded in case a future style intentionally stays hidden. */
  if (!wasOpen && typeof window !== 'undefined'
      && typeof window.requestAnimationFrame === 'function') {
    window.requestAnimationFrame(() => { focusRowWhenVisible(30); });
  } else {
    focusRow();
  }
  return true;
}

let _flowMenuRenderGeneration = 0;

function openOrchestrationFromAgentMode() {
  _closeAgentModeMenu();
  if (typeof closeMobileSheet === 'function') closeMobileSheet();
  /* The Studio stylesheet lives in the lazy features/orchestration chunk.
   * Only the feature-bridge stub on runtimeScope loads that chunk; calling
   * the lexical openOrchestration directly mounts the shell unstyled. */
  const lexical = typeof openOrchestration === 'function' ? openOrchestration : null;
  const routed = (typeof runtimeScope !== 'undefined'
      && typeof runtimeScope.openOrchestration === 'function'
      && runtimeScope.openOrchestration !== lexical)
    ? runtimeScope.openOrchestration
    : lexical;
  if (!routed) return false;
  routed();
  return true;
}

function _renderFlowMenu(custom) {
  const list = document.getElementById("flowMenuList");
  const picker = _loadedOrchestrationFlowPicker;
  if (!list || !picker || typeof picker.projectOrchestrationFlowPickerItems !== 'function') {
    return false;
  }
  const focused = list.contains(document.activeElement)
    ? document.activeElement.getAttribute('data-flow') : null;
  const catalog = typeof _orchestrationFlowCatalog !== 'undefined'
    ? _orchestrationFlowCatalog : null;
  let catalogNoticeVisible = false;
  if (typeof picker.renderOrchestrationFlowCatalogNotice === 'function') {
    catalogNoticeVisible = picker.renderOrchestrationFlowCatalogNotice(
      document.getElementById('flowMenuStatus'), catalog, t);
  }
  const items = picker.projectOrchestrationFlowPickerItems(custom, t, {
    includeNone: false, includeBuiltins: false,
  });
  list.innerHTML = items.length ? items.map(it => {
    const sel = it.flow === activeFlow;
    const on = sel ? 'true' : 'false';
    return `<button type="button" class="flow-menu-item${sel ? ' selected' : ''}" role="radio" aria-checked="${on}" aria-selected="${on}" data-flow="${escapeHtml(it.flow)}"><span class="flow-menu-icon">${picker.orchestrationFlowPickerIcon(it.flow)}</span><span class="flow-menu-text"><span class="flow-menu-name">${escapeHtml(it.name)}</span><span class="flow-menu-desc">${escapeHtml(it.desc)}</span></span><span class="flow-menu-check">✓</span></button>`;
  }).join('') : (catalogNoticeVisible ? ''
    : `<div class="agent-workflow-empty">${escapeHtml(t('toolbar.noSavedWorkflows'))}</div>`);
  if (typeof picker.wireOrchestrationFlowPicker === 'function') {
    const focusTrigger = () => document.getElementById('agentModeToggle')?.focus();
    picker.wireOrchestrationFlowPicker(list, {
      onSelect(flow) { setActiveFlow(flow); focusTrigger(); },
      onEscape() { if (_closeAgentModeMenu()) focusTrigger(); },
    });
  }
  if (focused !== null) {
    const rows = list.querySelectorAll('[role="radio"][data-flow]');
    const row = Array.prototype.find.call(rows, candidate =>
      (candidate.getAttribute('data-flow') || '') === focused);
    if (row) row.focus();
  }
  _paintAgentModeUI();
  return true;
}

async function _populateFlowMenu() {
  const list = document.getElementById("flowMenuList");
  if (!list) return;
  const owner = ++_flowMenuRenderGeneration;
  await _ensureOrchestrationFlowPicker();
  if (owner !== _flowMenuRenderGeneration) return false;
  const catalog = typeof _orchestrationFlowCatalog !== 'undefined'
      && _orchestrationFlowCatalog ? _orchestrationFlowCatalog : null;
  const request = catalog ? catalog.load() : Promise.resolve([]);
  _renderFlowMenu(catalog ? catalog.snapshot() : []);
  const custom = await request;
  if (owner !== _flowMenuRenderGeneration) return false;
  return _renderFlowMenu(custom);
}

/* ═══ Folder management UI ═══ */
/* ===== migrated source: main/main_folders_mobile.js ===== */
/* ═══════════════════════════════════════════════════════════════════
   main folders mobile — extracted from main.js (split 2026-05-28)

   Folder picker / tabs / drag-drop + sidebar + mobile sheet + mobile backend section.

   This file is concatenated by Vite's module graph BEFORE main.js so
   the boot IIFE can reference these symbols. Symbols share `window`
   scope — no imports / exports needed.
   ═══════════════════════════════════════════════════════════════════ */

/** Show a dropdown under the folder-assign button to pick or create a folder */
function _showFolderPicker(convId, anchorEl) {
  // Remove any existing picker
  _closeFolderPicker();
  const conv = conversations.find(c => c.id === convId);
  if (!conv) return;

  const folders = typeof getFolders === 'function' ? getFolders() : [];
  const picker = document.createElement('div');
  picker.className = 'folder-picker';
  picker.id = '_folderPicker';

  let html = `<div class="folder-picker-title">${t('folder.moveToFolder')}</div>`;
  // "Remove from folder" option if currently in a folder
  if (conv.folderId) {
    html += `<div class="folder-picker-item folder-picker-remove" data-folder-id="">` +
      `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>` +
      `${t('folder.removeFromFolder')}</div>`;
  }
  // Existing folders
  for (const f of folders) {
    const active = conv.folderId === f.id ? ' active' : '';
    const dot = f.color ? `<span class="folder-color-dot" style="background:${escapeHtml(f.color)}"></span>` : '';
    html += `<div class="folder-picker-item${active}" data-folder-id="${escapeHtml(f.id)}">${dot}${escapeHtml(f.name)}</div>`;
  }
  // "New folder" option
  html += `<div class="folder-picker-divider"></div>`;
  html += `<div class="folder-picker-item folder-picker-new">` +
    `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round"><line x1="12" y1="5" x2="12" y2="19"/><line x1="5" y1="12" x2="19" y2="12"/></svg>` +
    `${t('folder.newFolder')}</div>`;

  picker.innerHTML = html;

  // Position near the anchor button
  document.body.appendChild(picker);
  const rect = anchorEl.getBoundingClientRect();
  picker.style.top = Math.min(rect.bottom + 4, window.innerHeight - picker.offsetHeight - 8) + 'px';
  picker.style.left = Math.min(rect.left, window.innerWidth - picker.offsetWidth - 8) + 'px';

  // Handle clicks
  picker.addEventListener('click', async (ev) => {
    ev.stopPropagation();
    if (!(ev.target instanceof Element)) return;
    const item = ev.target.closest('.folder-picker-item');
    if (!item) return;

    if (item.classList.contains('folder-picker-new')) {
      _closeFolderPicker();
      _promptCreateFolder(convId);
      return;
    }
    const folderId = item.dataset.folderId;
    setConversationFolder(convId, folderId || null);
    _closeFolderPicker();
    if (folderId) {
      const f = getFolderById(folderId);
      if (typeof showToast === 'function') showToast('', t('folder.movedToFolder'), f ? f.name : '', 2000);
    } else {
      if (typeof showToast === 'function') showToast('', t('folder.removedFromFolder'), '', 2000);
    }
  });

  // Close on outside click
  setTimeout(() => {
    document.addEventListener('click', _closeFolderPicker, { once: true });
  }, 0);
}

function _closeFolderPicker() {
  const p = document.getElementById('_folderPicker');
  if (p) p.remove();
}

/* Temporary folder-dialog ports: all editor/browser behavior lives in the typed
 * owner. Remove this seam when the retained sidebar composition migrates. */
let _folderSettingsDialog = null;
let _folderSettingsRequest = 0;

/** Replace the open project dialog; only the latest request opens once its owner has loaded. */
function _openFolderSettingsDialog(open) {
  if (_folderSettingsDialog) _folderSettingsDialog.dispose();
  _folderSettingsDialog = null;
  const request = ++_folderSettingsRequest;
  loadFolderSettingsDialog().then(module => {
    if (request === _folderSettingsRequest) _folderSettingsDialog = open(module);
  }).catch(error => {
    if (typeof showToast === 'function') showToast(error.message || String(error), 'error');
  });
}

function _folderSettingsPorts(assignConvId) {
  return {
    t,
    create: async values => {
      const folder = await createFolder(values.name, values.color, values.projectPaths, values.readOnlyPaths);
      if (!folder) throw new Error(t('folder.createFailed'));
      return folder;
    },
    onSaved: folder => {
      if (assignConvId) setConversationFolder(assignConvId, folder.id);
      renderConversationList();
    },
    update: async (id, values) => {
      const folder = await updateFolder(id, values);
      if (!folder) throw new Error(t('folder.settings.saveFailed'));
      renderConversationList();
      return folder;
    },
    reload: async id => {
      await loadFolders();
      const folder = getFolderById(id);
      if (!folder) throw new Error(t('folder.settings.reloadFailed'));
      return folder;
    },
    browse: (path, showHidden, signal) => Api.project.browse(path, showHidden, { onError: 'throw', signal }),
    mkdir: (parent, name) => Api.project.mkdir(parent, name),
    rmdir: path => Api.project.rmdir(path),
    browseStorage: () => window.sessionStorage,
    recent: () => Api.project.recentList(),
    recentClear: () => Api.project.recentClear(),
    remove: async id => {
      const result = await deleteFolder(id);
      if (!result) throw new Error(t('folder.deleteFailed'));
      if (getActiveFolderId() === id) setActiveFolderId(null);
      renderConversationList();
      return result;
    },
  };
}

/** Create with a name alone, optionally assigning the captured conversation. */
function _promptCreateFolder(assignConvId) {
  const ports = _folderSettingsPorts(assignConvId);
  if (!assignConvId) ports.onSaved = folder => { setActiveFolderId(folder.id); renderConversationList(); };
  _openFolderSettingsDialog(module => module.openFolderSettings(ports));
}

/** Kept action name for registry compatibility; this is Project settings. */
function _promptRenameFolder(folderId) {
  const folder = getFolderById(folderId);
  if (!folder) return;
  _openFolderSettingsDialog(module => module.openFolderSettings(_folderSettingsPorts(), folder));
}

function _confirmDeleteFolder(folderId) {
  const folder = getFolderById(folderId);
  if (!folder) return;
  _openFolderSettingsDialog(module => module.openFolderDeleteConfirmation(t, folder, _folderSettingsPorts().remove));
}

/** Toggle the vertical project rail between labeled and icon-only, persisting
 * the choice (same localStorage key the renderer reads back). */
const _RAIL_COLLAPSE_KEY = 'tofu_project_rail_collapsed';
function _toggleProjectRail() {
  const sidebar = document.getElementById('sidebar');
  if (!sidebar) return;
  const collapsed = !sidebar.classList.contains('rail-collapsed');
  sidebar.classList.toggle('rail-collapsed', collapsed);
  try { localStorage.setItem(_RAIL_COLLAPSE_KEY, collapsed ? '1' : '0'); }
  catch (e) { console.warn('[rail] persist collapse failed: %s', e); }
  // Keep the pre-paint html[data-rail] hint in sync so the NEXT load paints at
  // the matching (full vs collapsed) rail width — zero CLS across the toggle.
  try {
    if (document.documentElement.hasAttribute('data-rail')) {
      document.documentElement.setAttribute('data-rail', collapsed ? 'collapsed' : 'full');
    }
  } catch (e) { /* non-DOM context */ }
  // Refresh the collapse button's tooltip to match the new state.
  const btn = document.querySelector('.project-rail-collapse');
  if (btn) {
    const tip = collapsed ? t('sidebar.expandRail') : t('sidebar.collapseRail');
    btn.title = tip;
    btn.setAttribute('aria-label', tip);
  }
}

/** Initialize the project-rail interactions (rail lives in #folderTabs). */
function _initFolderTabs() {
  const tabsEl = document.getElementById('folderTabs');
  if (!tabsEl) return;

  // ── Quick "+ New folder" entry point (shown when 0 folders exist) ──
  const quickAdd = document.getElementById('folderQuickAdd');
  if (quickAdd) {
    quickAdd.addEventListener('click', (e) => {
      e.stopPropagation();
      _promptCreateFolder(null);
    });
  }

  // Click: rail collapse toggle, new-folder footer, or switch project.

  const disposeConfigInteractions = installFolderConfigInteractions(tabsEl, {
    settings: _promptRenameFolder,
    context: _showFolderTabMenu,
  });
  window.addEventListener('pagehide', event => {
    if (!event.persisted) disposeConfigInteractions();
  });
  tabsEl.addEventListener('click', (e) => {
    if (!(e.target instanceof Element)) return;
    const collapseBtn = e.target.closest('.project-rail-collapse');
    if (collapseBtn) { e.stopPropagation(); _toggleProjectRail(); return; }
    const settingsBtn = e.target.closest('.folder-tab-settings');
    if (settingsBtn) {
      e.stopPropagation();
      _promptRenameFolder(settingsBtn.dataset.folderConfigId);
      return;
    }
    const tab = e.target.closest('.folder-tab, .folder-tab-add');
    if (!tab) return;
    e.stopPropagation();
    if (tab.classList.contains('folder-tab-add')) {
      _promptCreateFolder(null);
      return;
    }
    const folderId = tab.dataset.folderId;
    setActiveFolderId(folderId || null);
  });

  // Right-click / context menu on folder tabs (rename/delete)
  tabsEl.addEventListener('contextmenu', (e) => {
    if (!(e.target instanceof Element)) return;
    const tab = e.target.closest('.folder-tab');
    if (!tab || tab.classList.contains('folder-tab-add') || !tab.dataset.folderId) return;
    e.preventDefault();
    e.stopPropagation();
    _showFolderTabMenu(tab.dataset.folderId, e.clientX, e.clientY);
  });

  /* Touch long-press → rename/delete menu. Mobile browsers don't reliably
   * fire `contextmenu` on a long-press, so on touch devices that menu was
   * unreachable. A 500ms hold (cancelled by movement or an early release)
   * opens the same _showFolderTabMenu. `_lpFired` suppresses the click that
   * a tap-release would otherwise deliver (which switches folders). */
  if ("ontouchstart" in window) {
    let _lpTimer = null, _lpFired = false, _lpX = 0, _lpY = 0;
    const _lpCancel = () => { if (_lpTimer) { clearTimeout(_lpTimer); _lpTimer = null; } };
    tabsEl.addEventListener('touchstart', (e) => {
      _lpFired = false;
      if (!(e.target instanceof Element)) return;
      const touch = e.touches[0];
      const tab = touch && e.target.closest('.folder-tab');
      if (!tab || tab.classList.contains('folder-tab-add') || !tab.dataset.folderId) return;
      _lpX = touch.clientX; _lpY = touch.clientY;
      const fid = tab.dataset.folderId;
      _lpCancel();
      _lpTimer = setTimeout(() => {
        _lpTimer = null; _lpFired = true;
        _showFolderTabMenu(fid, _lpX, _lpY);
      }, 500);
    }, { passive: true });
    tabsEl.addEventListener('touchmove', (e) => {
      const touch = e.touches[0];
      if (touch && (Math.abs(touch.clientX - _lpX) > 10 || Math.abs(touch.clientY - _lpY) > 10)) _lpCancel();
    }, { passive: true });
    tabsEl.addEventListener('touchend', _lpCancel, { passive: true });
    tabsEl.addEventListener('touchcancel', _lpCancel, { passive: true });
    // Swallow the click that follows a long-press so the folder isn't switched.
    tabsEl.addEventListener('click', (e) => {
      if (_lpFired) { _lpFired = false; e.stopPropagation(); e.preventDefault(); }
    }, true);
  }

  // Drag-and-drop: allow dragging conversations onto folder tabs
  tabsEl.addEventListener('dragover', (e) => {
    if (!_dragConvId) return;
    if (!(e.target instanceof Element)) return;
    const tab = e.target.closest('.folder-tab');
    if (!tab || tab.classList.contains('folder-tab-add')) return;
    e.preventDefault();
    e.dataTransfer.dropEffect = 'move';
    tabsEl.querySelectorAll('.folder-tab').forEach(t => t.classList.remove('folder-tab-drop'));
    tab.classList.add('folder-tab-drop');
  });

  tabsEl.addEventListener('dragleave', (e) => {
    if (!(e.target instanceof Element)) return;
    const tab = e.target.closest('.folder-tab');
    if (tab) tab.classList.remove('folder-tab-drop');
  });

  tabsEl.addEventListener('drop', (e) => {
    e.preventDefault();
    const convId = _dragConvId || e.dataTransfer.getData('text/plain');
    if (!convId) return;
    if (!(e.target instanceof Element)) return;
    const tab = e.target.closest('.folder-tab');
    if (!tab || tab.classList.contains('folder-tab-add')) return;
    const folderId = tab.dataset.folderId || null;
    tabsEl.querySelectorAll('.folder-tab').forEach(t => t.classList.remove('folder-tab-drop'));
    setConversationFolder(convId, folderId);
    const f = folderId ? getFolderById(folderId) : null;
    if (f) {
      if (typeof showToast === 'function') showToast('', t('folder.movedToFolder'), f.name, 2000);
    } else if (!folderId) {
      if (typeof showToast === 'function') showToast('', t('folder.removedFromFolder'), '', 2000);
    }
  });
}

/** Show context menu for a folder tab (rename/delete) */
function _showFolderTabMenu(folderId, x, y) {
  // Remove existing
  const old = document.getElementById('_folderTabMenu');
  if (old) old.remove();

  const f = getFolderById(folderId);
  if (!f) return;

  const menu = document.createElement('div');
  menu.id = '_folderTabMenu';
  menu.className = 'folder-tab-menu';
  menu.innerHTML = `
    <div class="folder-tab-menu-item" data-action="rename">
      <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M17 3a2.828 2.828 0 1 1 4 4L7.5 20.5 2 22l1.5-5.5L17 3z"/></svg>
      ${t('folder.settings.title')}
    </div>
    <div class="folder-tab-menu-item folder-tab-menu-delete" data-action="delete">
      <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="3 6 5 6 21 6"/><path d="M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6m3 0V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2"/></svg>
      ${t('folder.deleteAction')}
    </div>
  `;
  document.body.appendChild(menu);

  // Position
  const mw = menu.offsetWidth, mh = menu.offsetHeight;
  menu.style.left = Math.min(x, window.innerWidth - mw - 8) + 'px';
  menu.style.top = Math.min(y, window.innerHeight - mh - 8) + 'px';

  makeFolderContextMenuAccessible(menu);

  menu.addEventListener('click', (e) => {
    if (!(e.target instanceof Element)) return;
    const item = e.target.closest('.folder-tab-menu-item');
    if (!item) return;
    menu.remove();
    if (item.dataset.action === 'rename') _promptRenameFolder(folderId);
    else if (item.dataset.action === 'delete') _confirmDeleteFolder(folderId);
  });

  // Close on outside click
  setTimeout(() => {
    document.addEventListener('click', function _close() {
      menu.remove();
      document.removeEventListener('click', _close);
    }, { once: true });
  }, 0);
}

/* ── Drag-and-drop conversations — drag from convList, drop on folder tabs ── */
let _dragConvId = null;
function _initFolderDragDrop() {
  const convList = document.getElementById('convList');
  if (!convList) return;

  function _onDragStart(e) {
    if (!(e.target instanceof Element)) return;
    const item = e.target.closest('.conv-item');
    if (!item || !item.dataset.convId) return;
    _dragConvId = item.dataset.convId;
    e.dataTransfer.effectAllowed = 'move';
    e.dataTransfer.setData('text/plain', item.dataset.convId);
    item.classList.add('conv-dragging');
    // Highlight folder tabs as drop targets
    setTimeout(() => {
      const tabsEl = document.getElementById('folderTabs');
      if (tabsEl) tabsEl.classList.add('folder-tabs-drop-active');
    }, 0);
  }

  function _onDragEnd() {
    _dragConvId = null;
    document.querySelectorAll('.conv-dragging').forEach(el => el.classList.remove('conv-dragging'));
    const tabsEl = document.getElementById('folderTabs');
    if (tabsEl) {
      tabsEl.classList.remove('folder-tabs-drop-active');
      tabsEl.querySelectorAll('.folder-tab-drop').forEach(t => t.classList.remove('folder-tab-drop'));
    }
  }

  convList.addEventListener('dragstart', _onDragStart);
  convList.addEventListener('dragend', _onDragEnd);
}


function toggleSidebar() {
  const sidebar = document.getElementById("sidebar");
  const backdrop = document.getElementById("sidebarBackdrop");
  sidebar.classList.toggle("collapsed");
  // Mobile only: show/hide backdrop overlay
  if (backdrop) {
    const isDrawer = isDrawerViewport();
    const isOpen = !sidebar.classList.contains("collapsed");
    backdrop.classList.toggle("visible", isDrawer && isOpen);
  }
  /* Sidebar width change affects available space for toolbar */
  setTimeout(_scheduleReflow, 250);  /* after sidebar transition finishes */
}

/* ── Mobile: auto-collapse sidebar on load ── */
(function initMobileLayout() {
  if (isDrawerViewport()) {
    const sidebar = document.getElementById("sidebar");
    if (sidebar && !sidebar.classList.contains("collapsed")) {
      sidebar.classList.add("collapsed");
    }
  }
})();

/* ═══ Mobile "More" Bottom Sheet ═══
 * Mirrors the state of the desktop toolbar toggles (codeExec, memory,
 * translate, browser, imageGen, humanGuidance, swarm, and Agent Mode).
 * Each item reads the live state from the existing toggle elements. */

// Remove these action-name bridges when the shell binds directly to the typed owner.
function toggleMobileSheet() {
  composerOptionsSheet.toggle();
}

function closeMobileSheet() {
  composerOptionsSheet.close();
}

function updateMobileSheet() {
  paintOptionalProjectAttachment(document, t);

  const agentMode = resolveAgentMode(planMode, autopilotEnabled, delegateMode);
  document.querySelectorAll('.mobile-agent-mode-item').forEach((item) => {
    const selected = !activeFlow && item.dataset.mode === agentMode;
    item.classList.toggle('active', selected);
    item.setAttribute('aria-checked', selected ? 'true' : 'false');
  });
  const workflowItem = document.getElementById('mobileFlow');
  const workflowLabel = document.getElementById('mobileFlowLabel');
  if (workflowItem) workflowItem.classList.toggle('active', !!activeFlow);
  if (workflowLabel) {
    if (activeFlow && typeof _flowDisplayName === 'function') {
      workflowLabel.removeAttribute('data-i18n');
      workflowLabel.textContent = _flowDisplayName(activeFlow);
    } else {
      workflowLabel.dataset.i18n = 'mobile.workflowDesc';
      workflowLabel.textContent = typeof t === 'function'
        ? t('mobile.workflowDesc') : 'mobile.workflowDesc';
    }
  }

  /* Sync each mobile sheet item's .active class with the desktop toggle state.
   * codeExec / memory are gone — the capability mode owns them now. */
  const map = {
    mobileTranslate:   "translateToggle",
    mobileImageGen:    "imageGenToggle",
    mobileHumanGuidance: "humanGuidanceToggle"
  };
  let activeCount = agentMode === 'standard' && !activeFlow ? 0 : 1;
  for (const [mobileId, desktopId] of Object.entries(map)) {
    const mobileEl = document.getElementById(mobileId);
    const desktopEl = document.getElementById(desktopId);
    if (!mobileEl || !desktopEl) continue;
    const isActive = desktopEl.classList.contains("active");
    mobileEl.classList.toggle("active", isActive);
    if (isActive) activeCount++;
  }
  /* Update the "more" button to show if any toggles are active */
  const moreBtn = document.getElementById("mobileMoreBtn");
  if (moreBtn) moreBtn.classList.toggle("has-active", activeCount > 0);
  /* Also update desktop submenu counts (they still exist in DOM) */
  if (typeof updateSubmenuCounts === "function") updateSubmenuCounts();
  /* Sync mobile depth section visibility + active state */
  updateMobileDepth();
  /* Sync the Context section — the compaction entry point (the desktop
   * context sphere is display:none below 900px, so this is the only mobile
   * access). Reflect live usage % + disable "compact now" while a task runs
   * (mirrors the desktop popover's busy guard), and hide "view history" when
   * this conversation has no compaction snapshots. */
  updateMobileContext();
}

/** Sync the mobile bottom-sheet Context section with live usage + state. */
function updateMobileContext() {
  const section = document.getElementById("mobileContextSection");
  if (!section) return;
  const conv = (typeof getActiveConv === "function") ? getActiveConv() : null;
  const summary = (typeof runtimeScope.contextUsageSummary === "function")
    ? runtimeScope.contextUsageSummary() : null;

  /* "Compact now" — while a task is live the server schedules it for the
   * running reply's next model call instead of rewriting mid-turn. */
  const compactItem = document.getElementById("mobileCompactNow");
  const desc = document.getElementById("mobileCompactDesc");
  const busy = Boolean(conv && typeof convIsBusy === 'function' && convIsBusy(conv));
  if (compactItem) {
    compactItem.classList.toggle("disabled", !conv);
    if (desc) {
      if (busy) {
        desc.textContent = (typeof t === "function")
          ? t("compactNow.schedule") : "Compact at the next model call";
      } else if (summary && summary.hasUsage) {
        /* Show the live percentage so the user sees WHY they'd compact. */
        desc.textContent = (typeof t === "function")
          ? t("mobile.compactUsage", { pct: summary.pct }) : (summary.pct + "% used");
      } else {
        desc.textContent = (typeof t === "function")
          ? t("mobile.compactDesc") : "Compact this conversation to free context";
      }
    }
  }

  /* "View history" — only meaningful when snapshots exist. */
  const histItem = document.getElementById("mobileCompactHistory");
  if (histItem) {
    const hasHistory = !!(summary && summary.compactions > 0);
    histItem.style.display = hasHistory ? "" : "none";
  }
}
if (typeof window !== "undefined") runtimeScope.updateMobileContext = updateMobileContext;

/** Run manual compaction from the mobile sheet, then close it. Delegates to
 * the same closure the desktop context sphere uses (reload + re-render +
 * gauge drop + toast), so behaviour is identical across surfaces. */
function _mobileCompactNow() {
  const item = document.getElementById("mobileCompactNow");
  if (item && item.classList.contains("disabled")) return;
  const cid = (typeof activeConvId !== "undefined") ? activeConvId : null;
  if (!cid) return;
  closeMobileSheet();
  if (typeof runtimeScope.runManualCompaction === "function") {
    runtimeScope.runManualCompaction(cid);
  } else {
    console.warn("[mobileCompact] runManualCompaction not loaded");
  }
}
if (typeof window !== "undefined") runtimeScope._mobileCompactNow = _mobileCompactNow;

/**
 * Sync the mobile bottom sheet depth bar with the desktop depth bar.
 * Shows/hides the section based on whether the model supports thinking depth.
 */
function updateMobileDepth() {
  _updateDepthButtons(_composerDepthIntent(config.thinkingDepth));
}

/* ── Reflow toolbar on window resize / orientation change ── */
window.addEventListener('resize', (function() {
  let tid;
  /* Remember the last drawer-vs-desktop state so we only act on a CROSSING
   * (a tablet rotating portrait↔landscape, or a resize past the breakpoint) —
   * not on every keyboard-driven resize event within the same layout class. */
  let _wasDrawer = (typeof isDrawerViewport === 'function') && isDrawerViewport();
  return function() {
    clearTimeout(tid);
    tid = setTimeout(function() {
      _scheduleReflow();
      const nowDrawer = isDrawerViewport();
      const sidebar = document.getElementById("sidebar");
      const bd = document.getElementById('sidebarBackdrop');
      if (nowDrawer && !_wasDrawer) {
        /* Crossed INTO the drawer viewport (e.g. landscape→portrait tablet):
         * the CSS just turned .sidebar into a fixed slide-over. If it was left
         * expanded from the desktop split it would now cover the chat with no
         * backdrop, so collapse it — same guard as initMobileLayout on load. */
        if (sidebar && !sidebar.classList.contains("collapsed")) {
          sidebar.classList.add("collapsed");
        }
        if (bd) bd.classList.remove('visible');
      } else if (!nowDrawer && _wasDrawer) {
        /* Crossed OUT to the pinned two-pane layout: drop the drawer backdrop
         * (and un-collapse so the desktop sidebar is visible again). */
        if (bd) bd.classList.remove('visible');
        if (sidebar) sidebar.classList.remove("collapsed");
      }
      _wasDrawer = nowDrawer;
    }, 120);
  };
})());

/* ── Mobile: swipe-to-open sidebar + swipe-to-close ── */
(function initMobileGestures() {
  if (!("ontouchstart" in window)) return;

  let touchStartX = 0, touchStartY = 0, touchDelta = 0, tracking = false, direction = null;
  const EDGE_WIDTH = 30;       // px from left edge to start tracking
  const SWIPE_THRESHOLD = 60;  // px to confirm a swipe

  /* A bottom sheet / portaled panel is a modal surface: a horizontal swipe on
   * it must NOT reach the sidebar-drawer gesture, otherwise the drawer opens
   * BEHIND the sheet. Covers #mobileSheet, #mobileFlowSheet, the portaled
   * timer panel and its shared backdrop. */
  function _isMobileOverlayOpen() {
    return !!document.querySelector(
      ".mobile-bottom-sheet.open, .mobile-panel-portaled.visible, " +
      ".mobile-panel-backdrop.open, .mobile-bottom-sheet-backdrop.open");
  }

  document.addEventListener("touchstart", function(e) {
    if (_isMobileOverlayOpen()) { tracking = false; return; }
    const t = e.touches[0];
    touchStartX = t.clientX;
    touchStartY = t.clientY;
    touchDelta = 0;
    direction = null;
    const sidebar = document.getElementById("sidebar");
    const isCollapsed = sidebar.classList.contains("collapsed");
    // Track: swipe from left edge to open, or swipe on open sidebar/backdrop to close
    if (isCollapsed && touchStartX < EDGE_WIDTH) {
      tracking = true;
    } else if (!isCollapsed) {
      tracking = true;
    }
  }, { passive: true });

  document.addEventListener("touchmove", function(e) {
    if (!tracking) return;
    const t = e.touches[0];
    const dx = t.clientX - touchStartX;
    const dy = t.clientY - touchStartY;
    // Lock direction on first significant move
    if (!direction) {
      if (Math.abs(dx) > 8 || Math.abs(dy) > 8) {
        direction = Math.abs(dx) > Math.abs(dy) ? "horizontal" : "vertical";
      }
    }
    if (direction === "horizontal") {
      touchDelta = dx;
    }
  }, { passive: true });

  document.addEventListener("touchend", function(e) {
    if (!tracking || direction !== "horizontal") {
      tracking = false;
      return;
    }
    const sidebar = document.getElementById("sidebar");
    const isCollapsed = sidebar.classList.contains("collapsed");
    if (isCollapsed && touchDelta > SWIPE_THRESHOLD) {
      // Swipe right from edge → open
      toggleSidebar();
    } else if (!isCollapsed && touchDelta < -SWIPE_THRESHOLD) {
      // Swipe left → close
      toggleSidebar();
    }
    tracking = false;
  }, { passive: true });

  // Mobile: close submenus/dropdowns when tapping outside
  document.addEventListener("click", function(e) {
    if (!isMobileViewport()) return;
    // Close open toolbar submenus
    document.querySelectorAll(".toolbar-submenu.open").forEach(sub => {
      if (!sub.contains(/** @type {Node} */ (e.target))) sub.classList.remove("open");
    });
    // Close preset dropdown
    const pw = document.querySelector(".preset-toggle-wrapper.open");
    if (pw && !pw.contains(/** @type {Node} */ (e.target))) pw.classList.remove("open");
  });
})();

/* ── Mobile: auto-collapse sidebar on conversation select ── */
(function patchMobileConvSelect() {
  // After the page loads, intercept conversation clicks
  document.addEventListener("click", function(e) {
    if (!isDrawerViewport()) return;
    if (!(e.target instanceof Element)) return;
    const convItem = e.target.closest(".conv-item");
    if (convItem) {
      // Let the real click handler fire first, then close sidebar
      setTimeout(() => {
        const sidebar = document.getElementById("sidebar");
        if (sidebar && !sidebar.classList.contains("collapsed")) {
          toggleSidebar();
        }
      }, 150);
    }
  });
})();

// Paperclip (Lucide) SVG used inline in the input-send hint where the
// {clip} token appears. 13px so it sits on the text baseline.
const _CLIP_SVG = '<svg class="input-hint-clip" width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="m16 6-8.414 8.586a2 2 0 0 0 2.829 2.829l8.414-8.586a4 4 0 1 0-5.657-5.657l-8.379 8.551a6 6 0 1 0 8.485 8.485l8.379-8.551"/></svg>';

// Turn a hint template containing the literal `{clip}` token into safe HTML:
// every non-token segment is HTML-escaped, the token becomes the inline SVG.
function _renderHintHtml(tmpl) {
  return String(tmpl).split('{clip}').map(escapeHtml).join(_CLIP_SVG);
}

function _inputSendHintText() {
  // Returns the footer hint TEMPLATE for the normal (non-image-gen) input mode,
  // honoring config.inputSendMode and the current i18n language. The returned
  // string contains a `{clip}` token; render via _renderHintHtml() into innerHTML.
  const m = (typeof config !== 'undefined' && config && config.inputSendMode) === 'ctrl_enter'
    ? 'ctrl_enter' : 'enter';
  try {
    if (typeof t === 'function') {
      return t(m === 'ctrl_enter' ? 'input.hintCtrlEnter' : 'input.hintEnter');
    }
  } catch (_) { /* fall through */ }
  return m === 'ctrl_enter'
    ? 'Ctrl+Enter send · Enter / Shift+Enter newline · {clip} or drop files'
    : 'Enter send · Ctrl+Enter / Shift+Enter newline · {clip} or drop files';
}

function refreshInputSendHint() {
  // Update the #inputHint footer if we are not in image-gen mode.
  try {
    if (typeof imageGenMode !== 'undefined' && imageGenMode) return;
    const hint = document.getElementById('inputHint');
    if (hint) hint.innerHTML = _renderHintHtml(_inputSendHintText());
  } catch (_) { /* noop */ }
}
if (typeof window !== 'undefined') runtimeScope.refreshInputSendHint = refreshInputSendHint;
window.addEventListener('tofu:language-change', refreshInputSendHint);

function _insertNewlineAtCursor(ta) {
  const start = ta.selectionStart;
  const end = ta.selectionEnd;
  ta.value = ta.value.substring(0, start) + '\n' + ta.value.substring(end);
  ta.selectionStart = ta.selectionEnd = start + 1;
  ta.dispatchEvent(new Event('input', { bubbles: true }));
}

function _getSendMode() {
  // 'enter' (default) — Enter sends, Ctrl+Enter newline
  // 'ctrl_enter'      — Ctrl+Enter sends, Enter newline
  // Shift+Enter always inserts a newline regardless of mode.
  const m = (typeof config !== 'undefined' && config && config.inputSendMode) || 'enter';
  return m === 'ctrl_enter' ? 'ctrl_enter' : 'enter';
}

function _doSendOrGenerate() {
  if (imageGenMode) { runtimeScope.generateImageDirect?.(); return; }
  /* Empty-send while streaming = "take over from here" arm gesture.
   * During streaming the composer button IS the Stop button, so pressing
   * Enter on an empty input is a free, non-conflicting gesture. If autopilot
   * is on we queue a Goal continuation behind the current accepted turn. A
   * non-empty send still queues a real message
   * (which takes priority over autopilot), so this only fires when empty. */
  const _inp = document.getElementById("userInput");
  const _empty = !(_inp && _inp.value.trim())
    && (typeof pendingImages === 'undefined' || pendingImages.length === 0)
    && (typeof pendingPdfTexts === 'undefined' || pendingPdfTexts.length === 0);
  if (_empty) {
    const _conv = (typeof getActiveConv === 'function') ? getActiveConv() : null;
    const _streaming = _conv && typeof convIsBusy === 'function'
      && convIsBusy(_conv);
    if (typeof autopilotEnabled !== 'undefined' && autopilotEnabled) {
      /* Empty-send = the explicit "hand it over" gesture. ARM creates a
       * cancellable durable continuation when a turn is currently live. */
      if (typeof _maybeArmAutopilot === 'function') _maybeArmAutopilot();
      /* If the conversation has already finished (no live task), also KICK so
       * the VU starts composing the next reply now — there is no end-of-turn
       * hook to fire otherwise. While streaming, queue settlement dispatches
       * the explicit continuation through the normal turn lane. */
      if (!_streaming && typeof _kickAutopilot === 'function') _kickAutopilot();
    }
    return;  // never call sendMessage() with empty input
  }
  sendMessage();
}
/* ===== migrated source: main/main_input_handling.js ===== */
/* ═══════════════════════════════════════════════════════════════════
   main input handling — extracted from main.js (split 2026-05-28)

   Input handling: handleKeyDown, _wrapSelectionNoTranslate, theme toggle, sidebar search.

   This file is concatenated by Vite's module graph BEFORE main.js so
   the boot IIFE can reference these symbols. Symbols share `window`
   scope — no imports / exports needed.
   ═══════════════════════════════════════════════════════════════════ */


function handleKeyDown(e) {
  // IME composition guard: when an IME (e.g. Chinese pinyin) is composing,
  // pressing Enter is meant to commit the candidate / pending input — NOT
  // to send the message. Browsers expose this via `e.isComposing` and the
  // legacy `keyCode === 229` sentinel. Bail out early so the IME handles
  // the keystroke naturally. Matches IM conventions (Feishu / WeChat etc).
  if (e.key === "Enter" && (e.isComposing || e.keyCode === 229)) {
    return;
  }
  // Option (macOS) and Alt (Windows/Linux) share altKey. Insert explicitly
  // because modified Enter is not a native textarea newline on every platform.
  if (e.key === "Enter" && e.altKey) {
    e.preventDefault();
    _insertNewlineAtCursor(e.target);
    return;
  }
  // Shift+Enter ALWAYS inserts a newline (let browser default run).
  if (e.key === "Enter" && e.shiftKey && !e.ctrlKey) {
    return;
  }
  const mode = _getSendMode();
  if (mode === 'ctrl_enter') {
    // Ctrl+Enter → send; plain Enter → newline (default behavior, don't prevent).
    if (e.key === "Enter" && e.ctrlKey && !e.shiftKey) {
      e.preventDefault();
      _doSendOrGenerate();
      return;
    }
    // plain Enter — let the textarea insert a newline naturally.
  } else {
    // Default 'enter' mode: Enter → send; Ctrl+Enter → newline.
    if (e.key === "Enter" && !e.ctrlKey && !e.shiftKey) {
      e.preventDefault();
      _doSendOrGenerate();
      return;
    }
    if (e.key === "Enter" && e.ctrlKey) {
      e.preventDefault();
      _insertNewlineAtCursor(e.target);
      return;
    }
  }
  // Ctrl+J — wrap selected text in <notranslate> tags (skip translation)
  if ((e.key === "j" || e.key === "J") && e.ctrlKey && !e.metaKey && !e.altKey) {
    e.preventDefault();
    _wrapSelectionNoTranslate(e.target);
    return;
  }
  // Escape exits image gen mode or branch mode
  if (e.key === "Escape") {
    if (imageGenMode) {
      e.preventDefault();
      runtimeScope.exitImageGenMode?.();
      return;
    }
    if (typeof isBranchModeActive === "function" && isBranchModeActive()) {
      e.preventDefault();
      closeBranchPanel();
      return;
    }
  }
}

/**
 * Wrap the selected text in the textarea with <notranslate> tags.
 * If no text is selected, insert an empty <notranslate></notranslate> pair
 * with cursor positioned in the middle.
 */
function _wrapSelectionNoTranslate(textarea) {
  if (!textarea || textarea.tagName !== 'TEXTAREA') return;
  const start = textarea.selectionStart;
  const end = textarea.selectionEnd;
  const text = textarea.value;
  const selected = text.substring(start, end);
  const tag = '<notranslate>';
  const closeTag = '</notranslate>';
  const before = text.substring(0, start);
  const after = text.substring(end);
  textarea.value = before + tag + selected + closeTag + after;
  // Position cursor: if had selection, select the wrapped text; else put cursor inside tags
  if (selected) {
    textarea.selectionStart = start + tag.length;
    textarea.selectionEnd = start + tag.length + selected.length;
  } else {
    textarea.selectionStart = textarea.selectionEnd = start + tag.length;
  }
  textarea.focus();
  // Trigger auto-resize
  textarea.dispatchEvent(new Event('input', { bubbles: true }));
}


// ══════════════════════════════════════════════════════
//  Settings — Tabbed Panel
// ══════════════════════════════════════════════════════

// _serverConfig is declared in settings.js

// ── Settings functions moved to settings.js ──


// ══════════════════════════════════════════════════════
//  Theme System
// ══════════════════════════════════════════════════════
const _THEMES = ["dark", "light", "tofu"];

function _getCurrentTheme() {
  try { return localStorage.getItem("claude_ui_theme") || "tofu"; }
  catch (_) { return "tofu"; }
}
function applyTheme(theme) {
  if (!_THEMES.includes(theme)) theme = "tofu";
  /* Always set data-theme attribute — no special "no-attribute" default */
  document.documentElement.setAttribute("data-theme", theme);
  try { localStorage.setItem("claude_ui_theme", theme); } catch (_) {}
  // Update picker in settings modal
  document.querySelectorAll(".theme-option").forEach((el) => {
    el.classList.toggle("active", el.dataset.theme === theme);
  });
  debugLog(`Theme → ${theme}`, "success");
}
function selectTheme(theme) {
  applyTheme(theme);
}


/* Cost dashboard aliases — moved to myday.js */

// ── Sidebar search (expandable from header button) ──
function initSidebarSearch() {
  const input = document.getElementById("sidebarSearchInput");
  let timer = null;
  input.addEventListener("input", () => {
    clearTimeout(timer);
    timer = setTimeout(() => {
      sidebarSearchQuery = input.value.trim().toLowerCase();
      /* Exit folder view when searching — search should cover all conversations */
      if (sidebarSearchQuery && typeof getActiveFolderId === 'function' && getActiveFolderId()) {
        setActiveFolderId(null);
      }
      renderConversationList();
    }, 300);
  });
  input.addEventListener("keydown", (e) => {
    if (e.key === "Escape") {
      e.preventDefault();
      closeSidebarSearch();
    }
  });
}

/** Toggle sidebar search panel open/closed */
function toggleSidebarSearch() {
  const wrapper = document.getElementById("sidebarSearchWrapper");
  const toggle = document.getElementById("sidebarSearchToggle");
  if (!wrapper) return;
  const isOpen = wrapper.style.display !== "none";
  if (isOpen) {
    closeSidebarSearch();
  } else {
    wrapper.style.display = "";
    toggle?.classList.add("active");
    toggle?.setAttribute("aria-expanded", "true");
    const input = document.getElementById("sidebarSearchInput");
    if (input) { input.focus(); input.select(); }
  }
}

/** Close sidebar search and clear results */
function closeSidebarSearch() {
  const wrapper = document.getElementById("sidebarSearchWrapper");
  const toggle = document.getElementById("sidebarSearchToggle");
  const input = document.getElementById("sidebarSearchInput");
  const restoreFocus = wrapper?.contains(document.activeElement);
  if (input) input.value = "";
  sidebarSearchQuery = "";
  document.getElementById("sidebarSearchStats")?.classList.remove("visible");
  if (wrapper) wrapper.style.display = "none";
  toggle?.classList.remove("active");
  toggle?.setAttribute("aria-expanded", "false");
  if (restoreFocus) toggle?.focus();
  renderConversationList();
}
/* ===== migrated source: diag_collect.js ===== */
/* ═══════════════════════════════════════════════════════════════════
   diag_collect.js — one-click diagnostics collector

   Exposes runtimeScope.__tofuCollectDiagnostics(): a Promise<string> resolving to a
   JSON blob describing the client's current state. The Android WebView shell's
   "Copy diagnostics" FAB (tofu-android WebScreen.kt) calls this via
   evaluateJavascript() and writes the result to the NATIVE clipboard, so a user
   can hand the maintainer exactly the evidence needed when the SPA is wedged.

   HARD RULE: this must NEVER throw and NEVER depend on app state being healthy.
   Every field is guarded; a partial blob is more useful than an exception. It
   is strictly read-only and never creates a second transcript request.
   ═══════════════════════════════════════════════════════════════════ */

(function () {
  'use strict';

  function _safe(fn, dflt) {
    try { return fn(); } catch (_) { return dflt; }
  }

  /* Snapshot the catalog shell and its authoritative TurnState read model. */
  function _activeConvSnapshot() {
    return _safe(function () {
      var id = (typeof activeConvId !== 'undefined') ? activeConvId : null;
      if (!id || typeof conversations === 'undefined') return { activeConvId: id };
      var c = conversations.find(function (x) { return x && x.id === id; });
      if (!c) return { activeConvId: id, found: false };
      var state = runtimeScope.ConversationTurnRead?.state?.(c);
      return {
        activeConvId: id,
        found: true,
        turnSnapshotRequired: !!c._turnSnapshotRequired,
        inMemoryTurnCount: runtimeScope.ConversationTurnRead?.ordered?.(c)?.length || 0,
        serverTurnCount: c._serverTurnCount || 0,
        revision: state?.conversationRevision || 0,
        transport: state?.transport || 'unavailable',
        activeAttemptCount:
          runtimeScope.ConversationTurnRead?.activeAttemptIds?.(c)?.length || 0,
        livePhase: state?.livePhase || null,
      };
    }, { error: 'activeConv snapshot failed' });
  }

  function _surfaceSnapshot() {
    return _safe(function () {
      var surface = document.querySelector(
        '[data-conversation-surface="turn-store"]',
      );
      if (!surface) return null;
      return {
        conversationId: surface.dataset.conversationId || null,
        revision: Number(surface.dataset.conversationRevision || 0),
        transport: surface.dataset.transport || null,
        turnNodeCount: surface.querySelectorAll('[data-turn-id]').length,
      };
    }, null);
  }

  function _conversationSyncConfig() {
    return {
      protocol: 'conversation-sync-v3',
      authority: 'sidecar-turn-store',
      browserTranscriptCache: 'none',
    };
  }

  function _liveStateProbe() {
    return _safe(function () {
      var id = (typeof activeConvId !== 'undefined') ? activeConvId : null;
      if (!id) return { skipped: 'no active conversation' };
      var state = runtimeScope.ConversationTurnRead?.state?.(id);
      if (!state) return {
        protocol: 'conversation-sync-v3',
        conversationId: id,
        skipped: 'TurnStore state unavailable',
      };
      return {
        protocol: 'conversation-sync-v3',
        conversationId: id,
        revision: state.conversationRevision || 0,
        transport: state.transport || 'unavailable',
        turnCount: runtimeScope.ConversationTurnRead?.ordered?.(id)?.length || 0,
        activeAttemptCount:
          runtimeScope.ConversationTurnRead?.activeAttemptIds?.(id)?.length || 0,
        livePhase: state.livePhase || null,
      };
    }, { error: 'live TurnStore probe failed' });
  }

  function _collectDiagnosticsLegacy() {
    var blob = {
      collectedAt: new Date().toISOString(),
      note: 'Tofu client diagnostics — paste this to the maintainer.',
      location: _safe(function () { return location.href; }, null),
      userAgent: _safe(function () { return navigator.userAgent; }, null),
      viewport: _safe(function () {
        return {
          innerWidth: window.innerWidth,
          innerHeight: window.innerHeight,
          dpr: window.devicePixelRatio,
          vh100: document.documentElement.style.getPropertyValue('--vh100') || '(unset)',
        };
      }, null),
      bundle: _safe(function () {
        var s = document.querySelector('script[src*="bundle-"]');
        return s ? (s.getAttribute('src') || '').replace(/^.*\//, '') : '(dev, unbundled)';
      }, null),
      conversationCount: _safe(function () {
        return (typeof conversations !== 'undefined') ? conversations.length : null;
      }, null),
      conversationSync: _conversationSyncConfig(),
      surface: _surfaceSnapshot(),
      activeConv: _activeConvSnapshot(),
      recentLog: _safe(function () { return (runtimeScope.__tofuDiagRing || []).slice(-60); }, []),
    };
    blob.liveStateProbe = _liveStateProbe();
    return Promise.resolve(JSON.stringify(blob, null, 2));
  }

  /* Prefer the typed, independently cached Vite chunk when it is available.
   * Keep the full collector above as rollback authority: stale manifests,
   * blocked module requests, and older Android WebViews must still produce the
   * diagnostic blob precisely when the rest of the SPA is unhealthy. */
  runtimeScope.__tofuCollectDiagnostics = function () {
    var modern = _safe(function () {
      return window.TofuModules && window.TofuModules.collectDiagnostics;
    }, null);
    if (typeof modern === 'function') {
      try {
        return Promise.resolve(modern.call(window.TofuModules)).then(
          function (value) { return value; },
          function () { return _collectDiagnosticsLegacy(); }
        );
      } catch (_) {
        return _collectDiagnosticsLegacy();
      }
    }
    return _collectDiagnosticsLegacy();
  };
})();
/* ===== migrated source: main.js ===== */
/* ═══════════════════════════════════════════
   main.js — Chat Core, Toolbar, Init
   Composer orchestrator: submits Turn commands and manages catalog settings,
   wires toolbar UI, and boots the app.
   Feature modules live in separate files:
     image-gen.js, log-clean.js, translation.js,
     upload.js, project.js, memory.js, myday.js
   ═══════════════════════════════════════════ */

/* pendingPdfTexts → defined in upload.js */
/* _pendingLogClean → defined in log-clean.js */

// ── Conversation CRUD ──
function _purgeEmptyConvs() {
  const before = conversations.length;
  const purged = [];
  conversations = conversations.filter((c) => {
    /* A conv carrying a project mount is NEVER "empty": the attachment is
     *   deliberate per-conv state that exists ONLY client-side until the first
     *   message lands (both sync paths skip 0-message convs), so purging it
     *   here is unrecoverable — every switch away silently destroyed the new
     *   conversation AND its project bar state (2026-08-21 report: "switching
     *   conversations loses the project bar's per-conv state"; frontend.log
     *   showed the user re-attaching via mpApplyFolders 4× in 7 minutes). */
    const turnCount = runtimeScope.ConversationTurnRead?.ordered?.(c)?.length || 0;
    const keep = turnCount > 0 || c.id === activeConvId || (c._serverTurnCount || 0) > 0 || c._turnSnapshotRequired
      || !!c.projectPath || Number.isInteger(c._serverRev);
    if (!keep) purged.push(`${c.id.slice(0,8)}(turns=${turnCount},srv=${c._serverTurnCount||0},snapshotRequired=${!!c._turnSnapshotRequired})`);
    return keep;
  });
  if (purged.length > 0) {
    console.warn(`[_purgeEmptyConvs] Purged ${purged.length} empty convs: ${purged.join(', ')}`);
  }
}
// ── Per-conversation tool state helpers ──
/* ── Brand detection for model_id — typed owner alias from _prelude.js ── */
const _DEPTH_ICONS  = { off: '', medium: '', high: '', xhigh: '', max: '', ultra: '' };
const _DEPTH_ICON_FALLBACK = '';
/* Models whose model_id indicates thinking/depth support.
 * Uses server-provided thinking_default from _registeredModels;
 * falls back to regex before server config loads. */
let _reasoningControls; // undefined only for rolling-upgrade backends without controls
/* Controls for one route selection ({model, modelRef, preferredProviderId}). */
function _reasoningOptionsFor(selection) {
  if (selection?.externalRuntime && typeof selection.externalRuntime === 'object') {
    return {
      levels: ['default'],
      visible: false,
      defaultDepth: 'default',
      available: true,
      notice: '',
    };
  }
  const ref = selection.modelRef;
  return projectReasoningControl(_reasoningControls,
    ref?.model_id && ref.model_id !== selection.model ? null : ref,
    selection.preferredProviderId || (selection._modelIsProvisional && typeof serverProvider !== 'undefined' ? serverProvider : '') || '',
    /* The composer can display a model with no confirmed v2 ref yet: a
     * provisional server default painted before modelRef is resolved, or a
     * fresh conversation that never stored one. A null ref would project
     * 'unconfigured' even though the displayed model IS the intent, so fall
     * back to the exact model_id (unique across the v2 picker) when no ref
     * matched. */
    selection.model);
}
function _composerReasoningOptions() {
  return _reasoningOptionsFor(config);
}
function _isThinkingCapable(modelId) {

  if (_reasoningControls !== undefined) return !!_composerReasoningOptions()?.visible;
  if (_registeredModels.length > 0) {
    const reg = _registeredModels.find(m => m.model_id === modelId);
    if (reg) return !!reg.thinking_default;
  }
  // Fallback regex before server config loads
  return /claude|opus|sonnet|gemini|qwen|doubao|minimax|deepseek/i.test(modelId);
}
/* The saved depth the slider renders. An unset depth follows the route's
 * declared default once controls are known; rendering never rewrites it. */
function _composerDepthIntent(depth) {
  return depth || (_reasoningControls === undefined ? config.defaultThinkingDepth : 'default');
}
/* The depth a turn submits for a saved depth on a route: the rung the slider
 * paints for it (thinking-depth-slider.ts effectiveThinkingDepth). */
function _routeThinkingDepth(depth, selection = config) {
  return effectiveThinkingDepth(_composerDepthIntent(depth),
    _reasoningOptionsFor(selection) ?? _isThinkingCapable(selection.model));
}
/* Registered model list — replaced by the authenticated v2 projection at boot. */
let _registeredModels = [];   // [{ model_id, brand, thinking_default, capabilities }]
let _registeredModelsLoaded = false;
/* Hidden models — loaded from server config, not shown in dropdown */
let _hiddenModels = new Set();
function _paperModelPickerState() {
  return {
    models: _registeredModels,
    hiddenModels: _hiddenModels,
    selectedModel: (config && config.model) || serverModel || '',
  };
}
/* Hidden image gen models — loaded from server config, not shown in image gen picker */
var _hiddenIgModels = new Set();  // shared with image-gen.js

/* _modelShortName is composed from core/model-display-names in _prelude.js. */

/* Track what _applyModelUI last applied so we can skip redundant work */
let _lastAppliedModelId = null;
let _lastAppliedIsThinking = null;

const _conversationModelController = createConversationModelController({
  hasDraft: () => _hasProjectComposerDraft(),
  selection: () => captureComposerModel(config),
});
function _applyModelUI(modelId) {
  /* SINGLE RESOLVER. This function — and ONLY this function — decides what
   *   to paint when a conversation has no stored model. Callers MUST pass the
   *   conversation's own value (or nothing at all); they must NOT pre-resolve
   *   `|| serverModel` themselves.
   *
   *   Why it matters: the write-back sites persist `config.model`, so the
   *   composer's value becomes the conversation's stored identity. A model id
   *   is therefore EITHER an explicit choice (selectModel / a value restored
   *   from the conv) OR a mere DISPLAY fallback. Only this function can tell
   *   the two apart — and only if the fallback is applied HERE. When a caller
   *   pre-resolved `conv.model || serverModel`, every value arrived truthy,
   *   `_modelIsProvisional` was permanently false, and the guard below it was
   *   dead code: the kimi-k3 default was still laundered into storage
   *   (2026-07-27, conv ms352oniikgq10 — an Opus 5 conversation whose composer
   *   painted the global default, which the next tool-toggle then PATCHed over
   *   the real stored model).
   *
   *   Contract: falsy `modelId` => "this conversation stored nothing" => paint
   *   the default but mark it PROVISIONAL so it is never written down. */
  const _provisional = !modelId;
  if (!modelId) modelId = serverModel;
  /* Legacy preset migration */
  if (typeof _LEGACY_PRESET_TO_MODEL !== 'undefined' && _LEGACY_PRESET_TO_MODEL[modelId]) {
    modelId = _LEGACY_PRESET_TO_MODEL[modelId];
  }
  config.model = modelId;
  config._modelIsProvisional = _provisional;
  const _extRuntime = !_provisional && config.externalRuntime && typeof config.externalRuntime === 'object'
    ? config.externalRuntime : null;
  const _matchedRow = _registeredModels.find(m => m.model_id === modelId
    && Boolean(m.external_runtime) === Boolean(_extRuntime))
    || _registeredModels.find(m => m.model_id === modelId);
  const brand = _extRuntime
    ? (_matchedRow?.brand || _extRuntime.subscription || 'antigravity')
    : (typeof _modelBrand === 'function'
      ? _modelBrand(modelId, _matchedRow?.creator_id)
      : (typeof _detectBrand === 'function' ? _detectBrand(modelId) : 'generic'));
  const shortName = (_matchedRow && _matchedRow.display_name && _matchedRow.display_name !== _matchedRow.model_id)
    ? _matchedRow.display_name
    : _modelShortName(modelId);
  const isThinking = _isThinkingCapable(modelId);
  const depth = _composerDepthIntent(config.thinkingDepth);
  const _modelPaintKey = `${modelId}|${_extRuntime?.subscription || ''}|${shortName}`;
  const paintBadge = () => {
    const modelBadge = document.getElementById("modelBadge");
    if (modelBadge) {
      if (isThinking && depth !== 'off') {
        modelBadge.innerHTML = `${shortName} &middot; ${_DEPTH_ICONS[depth] || _DEPTH_ICON_FALLBACK} ${THINKING_DEPTH_LABELS[depth] || depth}`;
      } else modelBadge.textContent = shortName;
    }
    const effortBadge = document.getElementById("presetEffortBadge");
    if (effortBadge) {
      if (isThinking && depth && depth !== 'off') {
        effortBadge.textContent = THINKING_DEPTH_LABELS[depth] || depth;
        effortBadge.hidden = false;
      } else {
        effortBadge.textContent = '';
        effortBadge.hidden = true;
      }
    }
  };
  if (_lastAppliedModelId === _modelPaintKey && _lastAppliedIsThinking === isThinking) {
    _updateDepthButtons(depth);
    paintBadge();
    if (typeof _refreshModelPickerSelection === 'function') _refreshModelPickerSelection();
    return;
  }
  _lastAppliedModelId = _modelPaintKey;
  _lastAppliedIsThinking = isThinking;
  paintBadge();

  // Update toggle button
  const toggle = document.getElementById("presetToggle");
  if (toggle) {
    toggle.setAttribute("data-model", modelId);
    toggle.setAttribute("data-brand", String(brand));
    const iconEl = toggle.querySelector(".ps-icon");
    const labelEl = toggle.querySelector(".ps-label");
    if (labelEl) {
      /* Don't show depth in toggle label — the depth bar buttons right next to it
       * already show which depth is active. Removing the suffix keeps the toggle compact. */
      labelEl.textContent = shortName;
    }
    if (iconEl) {
      if (brand !== 'generic' && typeof _brandSvg === 'function') {
        iconEl.innerHTML = _brandSvg(brand, 12);
      } else if (isThinking) {
        iconEl.innerHTML = _DEPTH_ICONS[depth] || _DEPTH_ICON_FALLBACK;
      } else {
        iconEl.textContent = '';
      }
    }
  }

  if (typeof _refreshModelPickerSelection === 'function') _refreshModelPickerSelection();
  _updateDepthButtons(depth);

  /* Show/hide the thinking-depth section. It now lives INSIDE the model
   * dropdown (folded out of the toolbar row), so its visibility no longer
   * changes the toolbar's intrinsic width — no reflow is needed for it, and
   * the row-fade transition machinery is gone. Just show it for
   * thinking-capable models, hide it otherwise. */
  const depthBar = document.getElementById("thinkingDepthSection");
  if (depthBar && _reasoningControls === undefined) depthBar.style.display = isThinking ? '' : 'none';
  document.getElementById("presetWrapper")?.classList.remove("open");
  /* Resize .input-inner to fit toolbar content — the model label width may
   * have changed. (Depth visibility no longer affects width — see above.) */
  _scheduleReflow();
  /* Refresh the context health bar — the model's context window changed,
   * so the same token count maps to a different fill % and zone. */
  if (typeof runtimeScope.updateContextBar === 'function') runtimeScope.updateContextBar();
}
/* _scheduleReflow: coalesce multiple _reflowToolbar requests into a single
 * rAF callback.  Without this, rapid UI changes (e.g. _resetToolsToDefaults
 * calling _applyModelUI + _applyImageGenUI) would each schedule their own
 * _reflowToolbar, causing 2-3× redundant forced-layout cycles per frame. */
let _reflowPending = false;
function _scheduleReflow() {
  if (_reflowPending) return;
  _reflowPending = true;
  requestAnimationFrame(() => {
    _reflowPending = false;
    _reflowToolbar();
  });
}

/* _reflowToolbar: measure the toolbar's natural (unwrapped) width, then set
 * --toolbar-w on .input-inner so the textarea + toolbar share a cohesive width,
 * so the textarea + toolbar share a cohesive width.
 *
 * How it works:
 *   1. Temporarily set --toolbar-w to 9999px so the toolbar can lay out at its
 *      natural (unwrapped) width without being constrained.
 *   2. Measure all direct children of .input-actions to get the true content width.
 *   3. Set --toolbar-w to that measured value (clamped to viewport - padding).
 *   4. (Removed) --chat-w is no longer synced — chat area is decoupled.
 */
let _lastToolbarReflowSig = '';

function _reflowToolbar() {
  const inputBox = document.querySelector('.input-box');
  const isIgMode = inputBox && inputBox.classList.contains('ig-active');
  const bar = document.querySelector(isIgMode ? '.ig-toolbar' : '.input-actions');
  if (!bar) return;
  const inputInner = document.querySelector('.input-inner');
  if (!inputInner) return;

  /* Bail if the input area is hidden (e.g. Paper Reading Mode sets
   * .input-area display:none). While hidden, every child's
   * getBoundingClientRect() returns width 0, so the measured sum collapses
   * and we'd write the Math.max(480) floor → a scrunched toolbar that
   * persists after returning to chat. Skip entirely; exitPaperMode()
   * re-runs the reflow once the area is visible again. */
  if (inputInner.offsetParent === null) return;

  /* Skip the 9999px blow-out + forced synchronous layout when neither the
   * toolbar's visible child structure/labels nor viewport/theme/font status
   * changed since the last settled measurement. */
  const vw = document.documentElement.clientWidth;
  const theme = document.documentElement.getAttribute('data-theme') || '';
  const fontStatus = (document.fonts && document.fonts.status) || '';
  let sig = (isIgMode ? '1' : '0') + '|' + vw + '|' + theme + '|' + fontStatus;
  for (const ch of bar.children) {
    if (ch.classList.contains('ig-flex')) continue;
    sig += '|' + ch.className + ':' + (ch.hidden ? 'h' : '') + ':'
      + (ch.style && ch.style.display || '') + ':' + (ch.textContent || '').trim();
  }
  const existingToolbarW = inputInner.style.getPropertyValue('--toolbar-w');
  if (existingToolbarW && sig === _lastToolbarReflowSig) return;

  /* 1. Blow out max-width so toolbar lays out naturally */
  inputInner.style.transition = 'none';
  inputInner.style.setProperty('--toolbar-w', '9999px');

  /* 2. Measure children's natural width using getBoundingClientRect for
   *    sub-pixel accuracy (offsetWidth rounds to integer, losing ~0.5px
   *    per child — with 10+ children this can undercount by 5-8px,
   *    causing the model name to be truncated).
   *    Skip .ig-flex spacer — it has flex:1 so at 9999px it expands
   *    to fill all available space, inflating the sum enormously.
   *    Include horizontal margins — they sit outside the border box
   *    but consume space in flex layout on top of gap.
   *    IMPORTANT: Skip margin-left/right = 'auto' — getComputedStyle
   *    resolves auto margins to the USED value (the pixel amount of
   *    distributed free space). At --toolbar-w: 9999px, an auto margin
   *    resolves to thousands of px, grossly inflating the measurement. */
  let w = 0;
  let visibleKids = 0;
  for (const ch of bar.children) {
    if (ch.classList.contains('ig-flex')) continue;
    const cs = getComputedStyle(ch);
    if (cs.display === 'none') continue;
    const rect = ch.getBoundingClientRect();
    if (rect.width === 0) continue;
    /* Only add explicit (non-auto) margins — auto margins distribute
     * free space and are NOT part of the element's intrinsic size.
     * getComputedStyle resolves auto to "auto" (string) in some browsers,
     * or to the used pixel value (huge at 9999px) in others.
     * Guard both: check for "auto" string AND cap at a sane maximum. */
    const mlRaw = cs.marginLeft;
    const mrRaw = cs.marginRight;
    const ml = (mlRaw === 'auto' || parseFloat(mlRaw) > 50) ? 0 : (parseFloat(mlRaw) || 0);
    const mr = (mrRaw === 'auto' || parseFloat(mrRaw) > 50) ? 0 : (parseFloat(mrRaw) || 0);
    w += rect.width + ml + mr;
    visibleKids++;
  }
  const style = getComputedStyle(bar);
  const gap = parseFloat(style.gap) || parseFloat(style.columnGap) || 0;
  const padL = parseFloat(style.paddingLeft) || 0;
  const padR = parseFloat(style.paddingRight) || 0;
  w += gap * Math.max(0, visibleKids - 1) + padL + padR;

  /* 3. Clamp to viewport and apply.
   *    Round up (ceil) so sub-pixel fractions don't cause compression.
   *    Add 1px safety margin to absorb any remaining rounding in
   *    browser's gap/margin computation that getBoundingClientRect
   *    might not perfectly capture. */
  w = Math.ceil(w) + 1;
  const maxW = vw - 48; /* 24px padding each side */
  /* Floor the composer to the chat reading column so the input box lines up
   * with the Turns above it, instead of collapsing to the (now much
   * narrower) decluttered-toolbar content width — on a wide landscape display
   * a ~540px toolbar under an 820px message column reads as "input too narrow".
   * Read `--msg-measure`, the SINGLE source of the reading measure, so the
   * composer tracks the message column per resolution; the measured toolbar
   * width can still EXPAND beyond it when the content genuinely needs more
   * room. The min(…,maxW) cap still wins on a narrow window so we never
   * overflow the viewport.
   *
   * ⚠️ DO NOT read `.chat-inner`'s max-width here. It used to be the measure,
   * but .chat-inner is now a three-track grid ([text][gap][rail]) whose
   * max-width is the measure PLUS the rail furniture — reading it floored the
   * composer at ~1178px under an 820px message column, i.e. an input box
   * visibly wider than the text it belongs to. Measured desync in every
   * roomy state before this changed; guarded by the composer-alignment
   * assertion in packages/tofu-turn-lifecycle/tests. */
  let readingFloor = 820;
  const chatInner = document.querySelector('.chat-inner');
  if (chatInner) {
    const mw = parseFloat(
      getComputedStyle(chatInner).getPropertyValue('--msg-measure'));
    if (mw && isFinite(mw)) readingFloor = mw;
  }
  w = Math.min(Math.max(w, readingFloor), maxW);
  /* Add border width of .input-box (varies by theme: 1.5px default, 2.5px tofu) */
  const boxBorder = inputBox
    ? (parseFloat(getComputedStyle(inputBox).borderLeftWidth) || 0)
      + (parseFloat(getComputedStyle(inputBox).borderRightWidth) || 0)
    : 3;
  w += boxBorder;

  _lastToolbarReflowSig = sig;
  inputInner.style.setProperty('--toolbar-w', w + 'px');

  /* Re-enable transition after a frame so the initial set is instant */
  requestAnimationFrame(() => {
    inputInner.style.transition = '';
  });

}
/* Re-measure toolbar after web fonts finish loading — font-display:swap
 * means the first _reflowToolbar may measure with fallback font metrics.
 * Once the real font loads, glyph widths change and the preset label
 * may need more space. */
if (document.fonts && document.fonts.ready) {
  document.fonts.ready.then(() => {
    /* Suppress the .input-inner max-width .4s transition for THIS re-snap.
     * With preload the metrics usually already match (no-op), but on a cold
     * cache the glyph widths still change here — without this guard the width
     * delta animates as a visible 0.4s "settle". Restore the transition on the
     * next frame so genuine user-driven width changes still animate. */
    const inner = document.querySelector('.input-inner');
    const prev = inner ? inner.style.transition : null;
    if (inner) inner.style.transition = 'none';
    _reflowToolbar();
    if (inner) {
      requestAnimationFrame(() => { inner.style.transition = prev || ''; });
    }
  });
}
/* _mirrorRailGeometry: copy the rail grant (--rail-w/--rail-gap) from
 * .chat-inner onto .input-inner, so the composer's left-edge lock
 * (styles.css `.input-inner` margin-left) replays .chat-inner's centering
 * math with the SAME furniture values. The chatpane container query that
 * decides the grant only reaches .chat-inner's subtree and CANNOT be
 * extended to a composer ancestor: container-type:inline-size carries
 * layout containment, which would re-parent the mobile bottom-sheet
 * dropdowns' position:fixed (≤768px .preset-dropdown) from the viewport to
 * the band. The ResizeObserver covers every grant flip (sidebar toggle,
 * drawer open/close, window resize): a flip only happens when
 * .chat-container's inline size crosses the threshold, which IS a resize. */
/* The adaptive rail width. Resolved against the pane so the rail absorbs
 * every pixel beyond measure+avatar+gap up to a cap, and squeezes below its
 * 232px floor before the text measure may drop under its 700px floor. The
 * constants mirror the .chat-inner grant comment in 01-shell-navigation.css
 * and the derived floor in packages/tofu-turn-lifecycle/tests. */
const _RAIL_MIN_PANE = 1056;
const _RAIL_GAP = 24;
const _RAIL_CAP = 480;
const _RAIL_FURNITURE = 52 + 48; /* avatar track + chat-inner padding */
const _MEASURE_FLOOR = 700;
/* The prose (.md-content) sits INSIDE .message-content, which carries the
 * bubble inset (padding + border, ~36px across themes) — the geometry sweep
 * measures the rendered prose, so the rail floor must leave room for the
 * inset ON TOP of the 700px measure floor, or the squeezed band starves the
 * text by exactly the inset. */
const _MEASURE_INSET = 36;

function _adaptiveRailWidth(paneW, msgMeasure) {
  if (paneW < _RAIL_MIN_PANE) return 0;
  /* The floor leaves the prose at its 700px measure floor; shave 1px so a
   * pane a fraction under an integer width (1098.9px at a 1100 viewport)
   * still clears the floor instead of truncating to 699.9. */
  const floor = paneW - _RAIL_FURNITURE - _RAIL_GAP - (_MEASURE_FLOOR + _MEASURE_INSET) - 1;
  const surplus = paneW - msgMeasure - _RAIL_FURNITURE - _RAIL_GAP;
  return Math.min(Math.max(floor, surplus), _RAIL_CAP);
}

function _mirrorRailGeometry() {
  const chatInner = document.querySelector('.chat-inner');
  const inputInner = document.querySelector('.input-inner');
  const cont = document.querySelector('.chat-container');
  if (!chatInner || !inputInner) return;
  /* Compute the grant HERE from .chat-container's inline size — the exact
   * pane (viewport − sidebar − drawer), the same width the `chatpane`
   * container query keys on. A percentage or cqw inside the CSS grid-track
   * clamp resolves against .chat-inner's OWN width (a grid-cycle fallback),
   * which ballooned the rail to ~1000px at a 1900px pane instead of the
   * container's surplus — so the resolved pixel value is owned here and
   * written to BOTH .chat-inner and the composer (.input-area carries the
   * SAME drawer margin-right, so the two bands always share one width and
   * one grant). .chat-inner's inline value overrides the stylesheet's 232px
   * fallback; clearing it (no rail) restores the stylesheet default. */
  const paneW = cont ? cont.clientWidth : 0;
  const dockOpen = document.body.classList.contains('conv-dock-open');
  const msgMeasure = parseFloat(
    getComputedStyle(chatInner).getPropertyValue('--msg-measure')) || 820;
  const granted = dockOpen ? 0 : _adaptiveRailWidth(paneW, msgMeasure);
  const rw = granted > 0 ? granted + 'px' : '';
  const rg = granted > 0 ? _RAIL_GAP + 'px' : '';
  /* Skip the write when unchanged — a no-op setProperty still invalidates
   * style, and the RO fires per frame during the drawer/sidebar animation. */
  if (chatInner.style.getPropertyValue('--rail-w') !== rw)
    chatInner.style.setProperty('--rail-w', rw);
  if (chatInner.style.getPropertyValue('--rail-gap') !== rg)
    chatInner.style.setProperty('--rail-gap', rg);
  const outRW = granted > 0 ? granted + 'px' : '0px';
  const outRG = granted > 0 ? _RAIL_GAP + 'px' : '0px';
  if (inputInner.style.getPropertyValue('--rail-w') !== outRW)
    inputInner.style.setProperty('--rail-w', outRW);
  if (inputInner.style.getPropertyValue('--rail-gap') !== outRG)
    inputInner.style.setProperty('--rail-gap', outRG);
}
function _installRailGeometryMirror() {
  _mirrorRailGeometry();
  const cont = document.querySelector('.chat-container');
  if (cont && typeof ResizeObserver === 'function') {
    try { new ResizeObserver(_mirrorRailGeometry).observe(cont); }
    catch (err) { console.warn('rail-geometry mirror ResizeObserver failed:', err); }
  }
}

/* ── Thinking Depth Selection ── */
function selectThinkingDepth(depth) {

  const controls = _composerReasoningOptions();
  if (controls && !controls.levels.includes(depth)) return;
  config.thinkingDepth = depth;
  /* The legacy compatibility toggle is server-derived from thinkingDepth at
   * submission; no client-side enabled mirror is kept. */
  /* PERF: Lightweight path — only update depth-related UI elements.
   * The previous code called _applyModelUI(config.model) which:
   *   1. Iterated ALL model dropdown items via querySelectorAll
   *   2. Scheduled _reflowToolbar (3-4 forced synchronous layouts)
   * None of that is needed for a depth toggle — the model hasn't changed,
   * the toolbar structure hasn't changed, only the badge text and active
   * button highlight need updating. */
  _updateDepthButtons(depth);
  const shortName = _modelShortName(config.model);
  const modelBadge = document.getElementById("modelBadge");
  if (modelBadge) {
    if (depth === 'off') {
      modelBadge.textContent = shortName;
    } else {
      modelBadge.innerHTML = `${shortName} &middot; ${_DEPTH_ICONS[depth] || _DEPTH_ICON_FALLBACK} ${THINKING_DEPTH_LABELS[depth] || depth}`;
    }
  }
  const effortBadge = document.getElementById("presetEffortBadge");
  if (effortBadge) {
    if (depth && depth !== 'off') {
      effortBadge.textContent = THINKING_DEPTH_LABELS[depth] || depth;
      effortBadge.hidden = false;
    } else {
      effortBadge.textContent = '';
      effortBadge.hidden = true;
    }
  }
  const toggle = document.getElementById("presetToggle");
  if (toggle) {
    const iconEl = toggle.querySelector(".ps-icon");
    if (iconEl) {
      const brand = typeof _modelBrand === 'function'
        ? _modelBrand(config.model)
        : (typeof _detectBrand === 'function' ? _detectBrand(config.model) : 'generic');
      if (brand === 'generic') iconEl.innerHTML = _DEPTH_ICONS[depth] || _DEPTH_ICON_FALLBACK;
    }
  }
  /* FIX: Persist depth to conv object immediately.  Without this,
   * conv.thinkingDepth stays stale (e.g. 'off') while config.thinkingDepth
   * is updated (e.g. 'max').  If an async operation like
   * loadConversationCatalog triggers restoreConversationSettingsToComposer
   * before the user sends, it clobbers config.thinkingDepth back to
   * conv.thinkingDepth
   * → backend receives the stale depth → no thinking generated. */
  commitComposerModel(getActiveConv(), captureComposerModel(config));
  captureActiveConversationSettings();
  try { localStorage.setItem("claude_client_config", JSON.stringify(_configForPersist())); }

  catch (e) { debugLog(`[selectThinkingDepth] localStorage save failed: ${e.message}`, 'error'); }
}
runtimeScope.selectThinkingDepth = selectThinkingDepth;

// Demand-loaded interactive slider widget; pure depth policy lives in thinking-depth-policy.ts.
let _thinkingDepthSliderImpl = null;
let _thinkingDepthSliderPromise = null;
let _thinkingDepthSliderDestroyed = false;
let _thinkingDepthSliderLastSync = null;
function _ensureThinkingDepthSlider() {
  if (_thinkingDepthSliderDestroyed) return Promise.resolve(null);
  if (_thinkingDepthSliderImpl) return Promise.resolve(_thinkingDepthSliderImpl);
  if (!_thinkingDepthSliderPromise) {
    _thinkingDepthSliderPromise = loadLazyFeature(
      'thinkingDepthSlider', () => import('../features/thinking-depth-slider'),
    ).then(({ createThinkingDepthSlider }) => {
      if (_thinkingDepthSliderDestroyed) return null;
      _thinkingDepthSliderImpl = createThinkingDepthSlider({
        document, translate: (key) => t(key), commit: (depth) => selectThinkingDepth(depth),
      });
      if (_thinkingDepthSliderLastSync) {
        _thinkingDepthSliderImpl.sync(_thinkingDepthSliderLastSync[0], _thinkingDepthSliderLastSync[1]);
      }
      return _thinkingDepthSliderImpl;
    }).catch((error) => {
      _thinkingDepthSliderPromise = null;
      console.warn('[ThinkingDepthSlider] lazy load failed:', error);
      return null;
    });
  }
  return _thinkingDepthSliderPromise;
}
if (typeof document !== 'undefined') {
  const _wakeThinkingSlider = (event) => {
    const target = event?.target;
    if (target instanceof Element && target.closest('[data-thinking-depth-slider], #modelPickerTrigger, #modelDropdown')) {
      void _ensureThinkingDepthSlider();
    }
  };
  document.addEventListener('pointerdown', _wakeThinkingSlider, { capture: true, passive: true });
  document.addEventListener('focusin', _wakeThinkingSlider, { capture: true, passive: true });
  retainedCompositionLifecycle.add(() => {
    document.removeEventListener('pointerdown', _wakeThinkingSlider, true);
    document.removeEventListener('focusin', _wakeThinkingSlider, true);
  });
}
retainedCompositionLifecycle.add(() => {
  _thinkingDepthSliderDestroyed = true;
  _thinkingDepthSliderImpl?.destroy();
});
function _updateDepthButtons(activeDepth) {
  const options = _composerReasoningOptions() ?? _isThinkingCapable(config.model);
  _thinkingDepthSliderLastSync = [activeDepth, options];
  if (_thinkingDepthSliderImpl) {
    _thinkingDepthSliderImpl.sync(activeDepth, options);
  } else if (typeof window !== 'undefined' && typeof requestAnimationFrame === 'function') {
    // Load asynchronously after first paint so visible slider tracks sync cleanly without taxing startup.
    requestAnimationFrame(() => { void _ensureThinkingDepthSlider(); });
  }
}
function _applySearchModeUI(mode) {
  // 'single' is a retired mode — fold legacy values into 'multi'.
  if (mode === "single") mode = "multi";
  const modes = ["off", "multi"];
  if (!modes.includes(mode)) mode = "off";
  searchMode = mode;
  const titles = {
    off: "Search",
    multi: "Search",
  };
  const labels = { off: "OFF", multi: "∞" };
  const badgeTexts = { multi: "∞ MULTI SEARCH" };
  const toggle = document.getElementById("searchModeToggle");
  if (toggle) {
    toggle.setAttribute("data-mode", searchMode);
    toggle.setAttribute("aria-pressed", String(searchMode !== "off"));
    toggle.querySelector(".sm-label").textContent = titles[searchMode];
    toggle.querySelector(".sm-mode-pill").textContent = labels[searchMode];
  }
  const badge = document.getElementById("searchBadge");
  if (badge) {
    if (searchMode === "off") badge.classList.remove("visible");
    else {
      badge.setAttribute("data-mode", searchMode);
      badge.innerHTML = `<span class="sb-dot"></span>${badgeTexts[searchMode]}`;
      badge.classList.add("visible");
    }
  }
  // fetch is bundled with search — auto-enable when search is on
  if (mode !== "off") {
    _applyFetchEnabledUI(true);
  }
}
function _applyFetchEnabledUI(enabled) {
  fetchEnabled = true; // always on — no longer toggleable
}
function _paintToolExposureState(element, exposed, available = true) {
  if (!element) return;
  // Whether an inactive tool can still be found by its internal name is an
  // implementation detail, not a second state the user needs to reason about.
  // Keep the normal checked/unchecked treatment and only surface a badge when
  // the capability is genuinely unavailable.
  element.classList.remove('discoverable');
  element.classList.toggle('tool-unavailable', !available);
  element.dataset.toolExposure = !available
    ? 'blocked' : (exposed ? 'visible' : 'searchable');
  if (available) {
    delete element.dataset.exposureLabel;
  } else {
    element.dataset.exposureLabel = typeof t === 'function'
      ? t('toolbar.toolExposureBlocked')
      : '不可用';
  }
}
if (typeof window !== 'undefined') {
  runtimeScope._paintToolExposureState = _paintToolExposureState;
}
function _applyCodeExecUI(enabled) {
  codeExecEnabled = !!enabled;
  const row = document.getElementById("codeExecToggle");
  row?.classList.toggle("active", codeExecEnabled);
  _paintToolExposureState(row, codeExecEnabled);
  document
    .getElementById("codeExecBadge")
    ?.classList.toggle("visible", codeExecEnabled);
}
function _applyBrowserUI(enabled) {
  browserEnabled = true; // always on — no longer toggleable
}
function _applyMemoryUI(enabled) {
  memoryEnabled = !!enabled;
  document
    .getElementById("memoryToggle")
    ?.classList.toggle("active", memoryEnabled);
  document
    .getElementById("memoryBadge")
    ?.classList.toggle("visible", memoryEnabled);
  /* memory.js is DEFERRED (Epic-E sub-9): the modal button painter is
   * absent until the lazy ESM domain lands — gate, or the composer-settings
   * application path throws ReferenceError. */
  runtimeScope._updateMemoryModalBtn?.();
}
function _applyImageGenToolUI(enabled) {
  imageGenEnabled = !!enabled;
  const row = document.getElementById("imageGenToggle");
  row?.classList.toggle("active", imageGenEnabled);
  _paintToolExposureState(row, imageGenEnabled);
}
function toggleImageGenTool() {
  _applyImageGenToolUI(!imageGenEnabled);
  captureActiveConversationSettings();
  if (typeof updateSubmenuCounts === 'function') updateSubmenuCounts();
  debugLog(`Image Gen Tool: ${imageGenEnabled ? 'ON' : 'OFF'}`, imageGenEnabled ? 'success' : 'info');
}
const _GATEWAY_TOOLS = new Set(['search_tools', 'execute', 'execute_tools', 'execute_program']);
function _normalizeDisabledToolRules(raw) {
  if (!Array.isArray(raw)) return [];
  const seen = new Set();
  for (const item of raw) {
    if (typeof item !== 'string') continue;
    const rule = item.trim();
    if (!rule || rule.length > 160 || _GATEWAY_TOOLS.has(rule)) continue;
    seen.add(rule);
  }
  return Array.from(seen).sort();
}
function _applyDisabledToolsUI(list) {
  disabledTools = _normalizeDisabledToolRules(list);
  const count = disabledTools.length;
  document.getElementById('convToolsTrigger')?.classList.toggle('has-active', count > 0);
  const badge = document.getElementById('convToolsDisabledBadge');
  if (badge) {
    badge.textContent = count > 0 ? `-${count}` : '';
    badge.classList.toggle('visible', count > 0);
    badge.hidden = count === 0;
  }
  document.querySelectorAll('.ptool-tool-search-disable-btn[data-tool-name]').forEach((el) => {
    const off = _isConversationToolDisabled(el.dataset.toolName || '');
    el.classList.toggle('is-disabled', off);
    el.setAttribute('aria-pressed', off ? 'true' : 'false');
    el.textContent = typeof t === 'function'
      ? t(off ? 'toolSearch.enableInConv' : 'toolSearch.disableInConv')
      : (off ? 'Disabled' : 'Disable');
  });
  runtimeScope._onConversationDisabledToolsChanged?.(disabledTools.slice());
}
function _isConversationToolDisabled(name, ns = '') {
  const clean = String(name || '').trim();
  if (!clean) return false;
  if (disabledTools.includes(clean)) return true;
  if (clean.startsWith('mcp__')) {
    const srv = clean.split('__')[1];
    if (srv && (disabledTools.includes(`mcp__${srv}__*`) || disabledTools.includes(`namespace:${srv.toLowerCase()}`))) return true;
    if (disabledTools.includes('namespace:mcp')) return true;
  }
  return Boolean(ns && disabledTools.includes(`namespace:${String(ns).trim().toLowerCase()}`));
}
function _persistDisabledTools(nextList) {
  _applyDisabledToolsUI(nextList);
  const conv = getActiveConv();
  if (conv) {
    conv.disabledTools = disabledTools.slice();
    reconcileConversationCatalogMetadata(null);
    scheduleConversationSettingsPersist(conv, 150);
  }
}
function getConversationDisabledTools() { return disabledTools.slice(); }
function setConversationToolDisabled(rule, disable) {
  const clean = String(rule || '').trim();
  if (!clean || _GATEWAY_TOOLS.has(clean)) return false;
  const next = new Set(disabledTools);
  if (disable ? next.has(clean) : !next.has(clean)) return false;
  if (disable) next.add(clean); else next.delete(clean);
  _persistDisabledTools(Array.from(next));
  if (typeof showToast === 'function' && typeof t === 'function') {
    showToast(t(disable ? 'convTools.toastDisabled' : 'convTools.toastEnabled', { name: clean }), disable ? 'info' : 'success');
  }
  return true;
}
function toggleConversationToolDisabled(rule, buttonEl) {
  const clean = String(rule || '').trim();
  if (!clean) return false;
  const off = disabledTools.includes(clean);
  const ok = setConversationToolDisabled(clean, !off);
  buttonEl?.classList?.toggle('is-disabled', !off);
  return ok;
}
function restoreAllConversationTools() {
  if (!disabledTools.length) return false;
  _persistDisabledTools([]);
  if (typeof showToast === 'function' && typeof t === 'function') {
    showToast(t('convTools.toastRestoredAll'), 'success');
  }
  return true;
}
if (typeof window !== 'undefined') {
  Object.assign(runtimeScope, {
    _applyDisabledToolsUI,
    _getActiveConvId: () => getActiveConv()?.id || '',
    getConversationDisabledTools,
    setConversationToolDisabled,
    toggleConversationToolDisabled,
    restoreAllConversationTools,
  });
}
function _applyHumanGuidanceUI(enabled) {
  humanGuidanceEnabled = !!enabled;
  const row = document.getElementById("humanGuidanceToggle");
  row?.classList.toggle("active", humanGuidanceEnabled);
  _paintToolExposureState(row, humanGuidanceEnabled);
}
function toggleHumanGuidance() {
  const disablingRequiredPlanGuidance = humanGuidanceEnabled && planMode;
  if (disablingRequiredPlanGuidance
      && typeof _agentInteractionChangeBlocked === 'function'
      && _agentInteractionChangeBlocked()) return false;
  _applyHumanGuidanceUI(!humanGuidanceEnabled);
  if (!humanGuidanceEnabled && planMode
      && typeof _applyPlanModeUI === 'function') {
    _applyPlanModeUI(false);
  }
  captureActiveConversationSettings();
  if (typeof updateSubmenuCounts === 'function') updateSubmenuCounts();
  debugLog(`Human Guidance: ${humanGuidanceEnabled ? 'ON' : 'OFF'}`, humanGuidanceEnabled ? 'success' : 'info');
  return true;
}
let _lastImageGenMode = null;   // track previous state to skip redundant reflows
function _applyImageGenUI(enabled) {
  const prev = imageGenMode;
  imageGenMode = !!enabled;
  const box = document.querySelector('.input-box');
  if (box) box.classList.toggle('ig-active', imageGenMode);
  document.getElementById('imageGenModeBtn')?.classList.toggle('active', imageGenMode);
  // Update placeholder and hint
  const textarea = document.getElementById('userInput');
  if (textarea) textarea.placeholder = imageGenMode
    ? t('ig.placeholder')
    : t('chat.messagePlaceholder');
  const hint = document.getElementById('inputHint');
  if (hint) hint.innerHTML = _renderHintHtml(imageGenMode
    ? t('ig.hint')
    : _inputSendHintText());
  /* Reflow toolbar only if the mode actually changed — switching between
   * ig-active / normal swaps the visible toolbar so re-measure is needed.
   * But on conv switch where both convs have imageGenMode=false, skip. */
  if (prev !== imageGenMode || _lastImageGenMode === null) {
    _lastImageGenMode = imageGenMode;
    _scheduleReflow();
  }
}

const _cinemaDirectorController = (() => {
  let instance = null;
  let loading = null;
  let installedDoc = null;
  const ports = {
    getConvId: () => (typeof activeConvId === 'string' ? activeConvId : ''),
    getApi: () => (typeof Api !== 'undefined' && Api?.motion ? Api.motion : null),
    submitIntent: (intentPayload) => {
      const convId = typeof activeConvId === 'string' ? activeConvId : '';
      return runtimeScope.submitTurnIntent?.(convId, intentPayload);
    },
    sendPrompt: (promptText) => {
      const convId = typeof activeConvId === 'string' ? activeConvId : '';
      return runtimeScope.submitTurnIntent?.(convId, {
        intent: 'cinema.action',
        params: { action: 'custom', detail: String(promptText || '') },
        displayLabel: String(promptText || '').slice(0, 500),
      });
    },
    fillPrompt: (promptText) => {
      runtimeScope.attachPendingComposerIntent?.({
        intent: 'deliverables.start',
        params: { topic: String(promptText || '') },
        displayLabel: String(promptText || '').slice(0, 200),
      });
    },
    showToast: (msg, type) => {
      if (typeof showToast === 'function') showToast(msg, type);
    },
    onVisibilityChange: () => {
      if (typeof _scheduleReflow === 'function') _scheduleReflow();
    },
    onSnapshotChange: () => {
      runtimeScope.syncConversationDock?.();
    },
  };
  const ensure = () => {
    if (instance) return Promise.resolve(instance);
    if (!loading) {
      const load = runtimeScope._loadCinemaDirector;
      if (typeof load !== 'function') return Promise.resolve(null);
      loading = Promise.resolve(load()).then((mod) => {
        instance = mod.createCinemaDirectorController(ports);
        if (installedDoc) instance.install(installedDoc);
        return instance;
      }).catch((error) => {
        loading = null;
        console.warn('[cinema-director] lazy load failed:', error);
        return null;
      });
    }
    return loading;
  };
  return {
    install(doc) {
      if (installedDoc) return;
      installedDoc = doc;
      if (instance) { instance.install(doc); return; }
      doc.addEventListener('click', (ev) => {
        if (instance) return;
        const target = ev.target?.closest?.('[data-cinema-action]');
        if (!target) return;
        ev.preventDefault();
        void ensure().then((ctrl) => { if (ctrl) target.click(); });
      }, true);
    },
    refresh(convId) {
      if (!convId) {
        if (instance) instance.refresh('');
        else if (installedDoc) {
          installedDoc.querySelector('.input-box')?.classList.remove('deliverables-active');
        }
        return;
      }
      if (instance) { instance.refresh(convId); return; }
      void ensure().then((ctrl) => ctrl?.refresh(convId));
    },
    scheduleRefresh() {
      if (instance) { instance.scheduleRefresh(); return; }
      void ensure().then((ctrl) => ctrl?.scheduleRefresh());
    },
    closeDrawer() {
      instance?.closeDrawer();
    },
    getSnapshot() {
      return instance ? instance.getSnapshot?.() ?? null : null;
    },
    openSlideStudio(deckPath, convId, page) {
      if (instance) { instance.openSlideStudio?.(deckPath, convId, page); return; }
      void ensure().then((ctrl) => ctrl?.openSlideStudio?.(deckPath, convId, page));
    },
    openVideoTheater(src, caption, opts) {
      if (instance) { instance.openVideoTheater?.(src, caption, opts); return; }
      void ensure().then((ctrl) => ctrl?.openVideoTheater?.(src, caption, opts));
    },
    previewImage(src, caption) {
      if (instance) { instance.previewImage?.(src, caption); return; }
      void ensure().then((ctrl) => ctrl?.previewImage?.(src, caption));
    },
  };
})();
if (typeof document !== 'undefined') {
  _cinemaDirectorController.install(document);
}

function captureActiveConversationSettings() {
  const conv = getActiveConv();
  if (!conv) return;
  /* NEVER launder a paint-time default into stored truth. config.model may
   *   be a DISPLAY fallback (serverModel) chosen only because this conv had
   *   nothing stored; persisting it would overwrite the conversation's real
   *   model with the global default and make the next send run on the wrong
   *   model. Only a value the user actually chose (or one restored from the
   *   conv itself) is durable. A conv with no model simply keeps none — the
   *   composer still renders the default, it just stops being written down. */
  // Model identity is committed only by explicit model/depth selection or send.
  /* FIX: Track the selected image gen model separately so pure image-gen
   * conversations accurately record which model was actually used, without
   * polluting the chat model field (which _applyModelUI reads on restore). */
  if (imageGenMode) {
    conv.imageGenModel = _igSelectedModel || '';
    conv.imageGenProviderId = _igSelectedProviderId || '';
    conv.imageGenCount = _igSelectedCount || 1;
    conv.imageGenAspect = _igSelectedAspect || '1:1';
    conv.imageGenResolution = _igSelectedResolution || '1K';
  }
  conv.searchMode = searchMode || "multi";
  conv.fetchEnabled = !!fetchEnabled;
  conv.codeExecEnabled = !!codeExecEnabled;
  conv.browserEnabled = !!browserEnabled;
  /* Device tools are the Home's decision (Devices page: Home ceiling ∩ device switch;
   * packages/tofu-front-rs/host/src/routes/conversations.rs), never a per-conversation browser switch. */
  conv.memoryEnabled = !!memoryEnabled;
  conv.schedulerEnabled = !!schedulerEnabled;
  conv.autopilotEnabled = !!autopilotEnabled;
  conv.activeFlow = activeFlow || '';
  conv.imageGenEnabled = !!imageGenEnabled;
  conv.imageGenMode = !!imageGenMode;
  conv.humanGuidanceEnabled = !!humanGuidanceEnabled;
  conv.chatMode = chatMode || 'chat';
  conv.planMode = !!planMode;
  conv.delegateMode = !!delegateMode;
  conv.disabledTools = _normalizeDisabledToolRules(disabledTools);
  /* Tool/settings capture is not a project selection. A draft may deliberately
   * carry a different composer project across conversation navigation. */
  /* Do not overwrite autoTranslate on a conversation with an active Turn.
   * The autoTranslate state is frozen at send-time. If the user toggles it OFF
   * while viewing this conversation, its running attempt must still use the
   * accepted command value rather than a later composer-global value. */
  const _taskActive = typeof convIsBusy === 'function' && convIsBusy(conv);
  if (!_taskActive) {
    conv.autoTranslate = !!autoTranslate;
  }
  /* FIX: Pass null instead of conv.id — toggling tools is a metadata-only
   * change, NOT new conversation activity.  Passing conv.id bumps
   * updatedAt = Date.now(), making the conversation jump to the top of the
   * sidebar just because the user toggled a tool button. */
  reconcileConversationCatalogMetadata(null);
  /* Settings persist independently of Turn content. Local-only shells refresh
   * their metadata cache; server-owned conversations use the unified settings
   * PATCH. Rapid composer changes coalesce into one write. */
  scheduleConversationSettingsPersist(conv);
}

// ── Debounced conversation-settings persistence ──
const _conversationSettingsPersistTimers = new Map();
function scheduleConversationSettingsPersist(conv, delayMs = 1500) {
  if (!conv?.id) return;
  const existing = _conversationSettingsPersistTimers.get(conv.id);
  if (existing) clearTimeout(existing);
  _conversationSettingsPersistTimers.set(conv.id, setTimeout(async () => {
    _conversationSettingsPersistTimers.delete(conv.id);
    try {
      const persisted = await persistConversationSettings(conv);
      if (!persisted) {
        console.warn(
          `[ConversationSettings] persist rejected for ${conv.id.slice(0, 8)}`,
        );
      }
    } catch (err) {
      console.warn(`[ConversationSettings] persist error: ${err.message}`);
    }
  }, delayMs));
}

function restoreConversationSettingsToComposer(conv, modelEligible) {
  /* Old/local snapshots may predate Plan Mode's exclusivity contract and carry
   * incompatible execution modes at the same time. Normalize the painted
   * runtime without writing during restore; the backend independently
   * fail-closes the accepted task config at its authority boundary. */
  const _workflowSelectionVisible = Boolean(
    typeof _featureFlags !== 'undefined' && _featureFlags.debug_mode);
  const _restoredInteraction = normalizeConversationInteractionModes(
    _workflowSelectionVisible ? conv : Object.assign({}, conv, {
      activeFlow: '',
    }));
  const _restoredPlanMode = _restoredInteraction.agentMode === 'plan';
  const _restoredWorkflowMode = _restoredInteraction.agentMode !== 'standard'
    || !!_restoredInteraction.activeFlow;
  if (modelEligible ? modelEligible() : !_hasProjectComposerDraft()) {
  config.thinkingDepth = conv.thinkingDepth || null;   // ← restore depth BEFORE model UI (let _applyModelUI normalize)
  config.modelRef = (conv.modelRef && typeof conv.modelRef === 'object')
    ? Object.assign({}, conv.modelRef) : null;
  config.preferredProviderId = conv.preferredProviderId || '';
  config.externalRuntime = (conv.externalRuntime && typeof conv.externalRuntime === 'object')
    ? Object.assign({}, conv.externalRuntime) : null;
  config.routing = config.preferredProviderId
    ? { preferred_provider_id: config.preferredProviderId } : {};
  /* Pass the conversation's OWN value only — no `|| serverModel` here. A conv
   * that stored nothing must reach _applyModelUI as falsy so the default it
   * paints is marked provisional and never written back. */
  _applyModelUI(conv.model || conv.preset || conv.effort);
  }
  _applySearchModeUI(conv.searchMode || "multi");
  _applyFetchEnabledUI(true);  // always on
  _applyCodeExecUI(!!conv.codeExecEnabled);
  _applyBrowserUI(true);  // always on
  _applyMemoryUI(conv.memoryEnabled !== undefined ? !!conv.memoryEnabled : true);
  _applyAgentModeUI(_restoredInteraction.agentMode);
  _applyFlowUI(_restoredInteraction.activeFlow);
  _applyImageGenToolUI(!!conv.imageGenEnabled);
  _applyImageGenUI(_restoredWorkflowMode ? false : !!conv.imageGenMode);
  _applyHumanGuidanceUI(_restoredPlanMode ? true : !!conv.humanGuidanceEnabled);
  if (typeof _applyDisabledToolsUI === 'function') _applyDisabledToolsUI(conv.disabledTools || []);
  /* Per-conv write-mode override; absent means the global default (Auto). */
  autoApplyWrites = conv.autoApply !== undefined ? !!conv.autoApply : true;
  _updateAutoApplyUI();
  // Project attachment is independent from everyday capabilities and Flow.
  if (typeof _applyChatModeUI === 'function') _applyChatModeUI('chat');
  /* Restore the image gen model + parameters from conv settings */
  if (conv.imageGenModel) _igSelectedModel = conv.imageGenModel;
  _igSelectedProviderId = conv.imageGenProviderId || '';
  if (conv.imageGenCount) _igSelectedCount = conv.imageGenCount;
  if (conv.imageGenAspect) _igSelectedAspect = conv.imageGenAspect;
  if (conv.imageGenResolution) _igSelectedResolution = conv.imageGenResolution;
  /* Auto-translate toggle: restore the per-conv frozen value, BUT never pull
   *   a live global-ON down to a conv that was frozen OFF — otherwise opening
   *   an old conversation silently turns the user's global "auto-translate on"
   *   off, and the on-open retro-translate (convAutoTranslateEffective, which
   *   reads this same global) never fires. When the global is ON we keep it ON;
   *   the per-conv freeze still governs the in-flight send path via
   *   convAutoTranslate. */
  if (typeof autoTranslate !== 'undefined' && autoTranslate) {
    _applyAutoTranslateUI(true);
  } else {
    _applyAutoTranslateUI(convAutoTranslate(conv));
  }
  if (typeof updateSubmenuCounts === 'function') updateSubmenuCounts();
  if (typeof runtimeScope.updateContextBar === 'function') runtimeScope.updateContextBar();
  /* Re-filter the cross-conversation presence strip to this conversation's
   *   project root immediately; the signal-driven owner has no fallback poll. */
  if (typeof runtimeScope.presenceRefresh === 'function') runtimeScope.presenceRefresh();
  /* If the Project Brain panel is open, re-resolve its feed to the new
   *   conversation's project (two projects must never bleed into one view). */
  if (typeof runtimeScope.projectBrainRefresh === 'function') runtimeScope.projectBrainRefresh();
  /* Reflow after restoring composer state (toolbar width may differ). */
  _scheduleReflow();
}
function _resetToolsToDefaults() {
  config.thinkingDepth = config.defaultThinkingDepth;   // ← reset to default depth BEFORE applying model UI (let _applyModelUI normalize)
  config.externalRuntime = null;
  /* A brand-new chat has stored nothing — pass nothing, so the default is
   * painted as provisional rather than immediately owned. */
  _applyModelUI();
  _applySearchModeUI("multi");
  _applyFetchEnabledUI(true);
  _applyCodeExecUI(false);
  _applyBrowserUI(true);
  _applyMemoryUI(true);
  /* Execution strategy is independent from project attachment. Every new
   * conversation starts in Standard agent mode; attaching a project changes
   * only the capability tier and the project projection. */
  _applyAgentModeUI('standard');
  _applyFlowUI('');
  _applyImageGenToolUI(false);
  _applyImageGenUI(false);
  if (typeof _applyCinemaModeUI === 'function') _applyCinemaModeUI(false);
  /* Human Guidance was never reset here, so a new chat silently inherited it
   * from whatever conversation came before — and since entering Plan mode
   * force-enables it (setAgentMode('plan') → _applyHumanGuidanceUI(true)),
   * any single Plan use left it ON for every subsequent new chat. Same
   * class of bug as the Desktop flag above: reset it to the default OFF. */
  _applyHumanGuidanceUI(false);
  if (typeof _applyDisabledToolsUI === 'function') _applyDisabledToolsUI([]);
  /* New chat defaults to the Chat tier (everyday all-rounder). This runs the
   * derivation setters again, but they were just set to matching defaults
   * above, so it's a no-op paint + segmented-control highlight. */
  if (typeof _applyChatModeUI === 'function') _applyChatModeUI('chat');
  if (runtimeScope.paperMode && typeof runtimeScope.exitPaperMode === 'function') runtimeScope.exitPaperMode();
  _applyAutoTranslateUI(convAutoTranslate(null));
  /* Reset image gen creative mode settings to defaults */
  _igSelectedAspect = '1:1';
  _igSelectedResolution = '1K';
  _igSelectedCount = 1;
  _igSelectedProviderId = '';
  if (typeof updateSubmenuCounts === 'function') updateSubmenuCounts();
  /* Reflow toolbar after resetting tools (toolbar width may differ). */
  _scheduleReflow();
}

/* ═══════════════════════════════════════════════════════════════════
   Functions originally defined here (newChat, loadConversation,
   sendMessage, initActiveTasks, ...) live in the
   `frontend/src/runtime/main/` subpackage. The bundler concatenates them BEFORE
   this file (see `Vite's module graph::the migrated module graph`), so by the time
   the boot IIFE below runs every symbol is in window scope.
   ═══════════════════════════════════════════════════════════════════ */


/** WebView layout ownership is native; retained boot keeps only its ordered seam. */
function _installViewportHeightGuard() {
  retainedCompositionLifecycle.add(installViewportHeightGuard(window, document, {
    isMobileViewport,
    maintainConversationFollow: () => scrollToBottom(),
  }));
}

function _loadedBuildId() {
  /* The boot graph's own entry script tag carries the content hash:
   * <script type="module" src="static/vite/assets/main-<hash>.js">. */
  const el = document.querySelector(
    'script[src*="/static/vite/assets/main-"], script[src^="static/vite/assets/main-"]');
  const src = el ? (el.getAttribute('src') || '') : '';
  const m = src.match(/assets\/(main-[^/?#]+\.js)/);
  return m ? m[1] : null;
}

function _startBuildWatch() {
  if (typeof buildWatchController !== 'undefined') buildWatchController.start();
}

// ── Event bindings ──
(function init() {
  try {
  // WebView zero-height guard FIRST — before any layout-dependent init, so the
  // document has a real pixel height for the flex chain to fill.
  try { _installViewportHeightGuard(); } catch (_) {}
  /* Fail loudly if the sole TurnStore -> Surface composition seam is absent. */
  if (typeof runtimeScope.requestAuthoritativeConversationRender !== 'function') {
    const _surfaceBootMessage = '[ConversationSurface] MISSING at boot — ' +
      'the typed conversation composition graph is incomplete.';
    console.error(_surfaceBootMessage);
    try {
      const banner = document.createElement('div');
      banner.style.cssText = 'position:fixed;top:0;left:0;right:0;z-index:99999;' +
        'background:#7f1d1d;color:#fff;padding:10px 16px;' +
        'font:13px/1.4 monospace;text-align:center;';
      banner.textContent = _surfaceBootMessage;
      (document.body || document.documentElement).appendChild(banner);
    } catch (_) { /* the console error remains the fallback */ }
  }
  // ── Init model toggle from config ──
  (function initModelToggle() {
    _applyModelUI(config.model);
    runtimeScope._initialModelRoutingPromise = Promise.resolve(_loadServerConfigAndPopulate()).catch(() => {});
  })();
  // Apply stored input-send-mode hint text on load
  try { refreshInputSendHint(); } catch (_) {}
  /* Composer left-edge lock: mirror the rail grant onto .input-inner now
   * (first paint) and on every .chat-container resize (sidebar/drawer/
   * window). Without the boot call the composer renders one frame with the
   * no-rail defaults and then snaps. */
  try { _installRailGeometryMirror(); } catch (e) { console.warn('rail mirror install failed:', e); }
  // fetchToggle / fetchBadge removed — fetch is always on
  document
    .getElementById("codeExecToggle")
    ?.classList.toggle("active", codeExecEnabled);
  document
    .getElementById("codeExecBadge")
    ?.classList.toggle("visible", codeExecEnabled);
  document
    .getElementById("memoryToggle")
    ?.classList.toggle("active", memoryEnabled);
  document
    .getElementById("memoryBadge")
    ?.classList.toggle("visible", memoryEnabled);
  if (typeof updateSubmenuCounts === "function") updateSubmenuCounts();
  const reportInteractionFailure = error => {
    console.warn('[ApplicationInteraction]', error);
    showToast(error instanceof Error ? error.message : String(error), 'error');
  };
  retainedCompositionLifecycle.add(installApplicationInteractions({
    window, document,
    diffReview: {
      contextIdentity: () => activeConvId,
      text: (key, fallback) => t(key) || fallback,
      addQuote: quote => { if (!(getPendingReplyQuotes() || []).includes(quote)) _addReplyQuote(quote); },
      reportFailure: reportInteractionFailure,
    },
    initializeFolders: () => { _initFolderDragDrop(); _initFolderTabs(); },
    sidebar: {
      activate: (id, turn) => (turn ? openConversationAtTurn(id, turn) : loadConversation(id)),
      copy: _safeClipboardWrite,
      duplicate: duplicateConversation, delete: deleteConversation,
      exportTranscript: (id) => _downloadConversationTranscript(id),
      rename: _promptRenameConversation, reference: addConvRef, assignFolder: _showFolderPicker,
      reportFailure: reportInteractionFailure,
    },
    composer: {
      contextIdentity: () => activeConvId,
      pendingCleanOriginalText: () => runtimeScope._pendingLogClean?.originalText || null,
      handleImage: _handleImageDrop, detectLogNoise: text => runtimeScope.detectLogNoise(text),
      showLogClean: result => runtimeScope.showLogCleanBanner?.(result),
      hideLogClean: () => runtimeScope.hideLogCleanBanner?.(),
      reportFailure: reportInteractionFailure,
    },
    files: {
      enabled: !('ontouchstart' in window),
      modalOwnsFiles: () => !!(runtimeScope._tofuProjectModalOpen || runtimeScope._tofuKnowledgeModalOpen),
      paperMode: () => !!runtimeScope.paperMode,
      isArchive: file => typeof _isArchiveFile === 'function' && _isArchiveFile(file),
      isDocument: file => _DOC_EXTS.has(_getFileExt(file.name)),
      handlePaper: file => runtimeScope._handlePaperFileDrop?.(file),
      handlePdf: handlePDFUpload, handleImage: _handleImageDrop,
      handleArchive: handleArchiveUpload, handleDocument: handleDocUpload,
      handleOther: _routeComposerFile,
      labels: paper => paper ? { title: 'Drop PDF to read', hint: 'PDF files only in Paper Reading Mode' }
        : { title: 'Drop files here', hint: 'Images · PDF · Word · Excel · PPT · Text · ZIP/TAR source archives' },
      reportFailure: reportInteractionFailure,
    },
    geometry: { updateActiveTurn, updateScrollButton: _updateScrollToBottomBtn,
      reportFailure: error => console.warn('[InputAreaGeometry]', error) },
    shortcuts: {
      toggleSearch: toggleSidebarSearch, closeSearch: closeSidebarSearch,
      openCommandPalette: () => runtimeScope.openCommandPalette?.(),
      openShortcutsHelp: () => runtimeScope.openShortcutsHelp?.(),
      openDiffReviewDrawer: () => runtimeScope.openDiffReviewDrawer?.(),
      openSettings: () => runtimeScope.openSettings?.(),
      toggleSidebar: () => toggleSidebar(),
      toggleConversationDock: () => runtimeScope.toggleConversationDock?.(),
      closeApply: closeApplyModal, closePreview,
      closeMemory: () => runtimeScope.closeMemoryModal?.(),
      closeUpdate: () => runtimeScope.closeUpdateModal?.(),
      closeSysPrompt: () => runtimeScope.closeSysPromptModal?.(),
      closeProjectBrain: () => runtimeScope.closeProjectBrain?.(),
      closeSettings: () => runtimeScope.closeSettings(), closeProject: () => runtimeScope.closeProjectModal(),
      closeBrowserExtension: () => runtimeScope.closeBrowserExtensionModal(), closeDailyReport: () => runtimeScope.closeDailyReport(),
    },
  }));
  initSidebarSearch();
  /* Voice input — probe backend capability + browser support; the mic button
     stays hidden unless a transcription model is configured. Fire-and-forget. */
  if (typeof runtimeScope.initVoiceInput === 'function') { runtimeScope.initVoiceInput(); }
  /* DB-first boot: conversations[] starts empty and is populated by
   *   loadConversationCatalog() inside initActiveTasks().
   *   The sidebar shows a brief loading indicator (~16ms) until the
   *   server responds.  This eliminates all localStorage desync bugs.
   *   On failure we fall back to the IndexedDB cache + a backoff retry
   *   (see _bootReconnectWithBackoff below). */
  /* Restore the exact saved identity through ordinary conversation navigation.
   *   Without a saved identity, fall back to the most recent conversation. */
  /* sessionStorage is PER-TAB and dies on a browser close/reopen — it only
   *   survives an in-tab reload. Fall back to the localStorage mirror (written
   *   on every leave via _persistLastActiveConv below) so a genuine COLD open
   *   (new tab / browser restarted) still knows the last-active conversation,
   *   matching ChatGPT's restore-your-last-chat behaviour. */
  const _restoredConvId = sessionStorage.getItem('tofu_activeConvId')
    || (function () { try { return localStorage.getItem('tofu_lastActiveConvId'); } catch (_e) { return null; } })()
    || null;
  newChat();  /* show welcome screen immediately */
  {
    const convList = document.getElementById('conversationList');
    if (convList) convList.innerHTML = '<div style="text-align:center;padding:18px 0;color:#999;font-size:13px">Loading…</div>';
  }
  /* Backend liveness and Sidecar readiness are separate typed verdict owners.
   * Their overlapping startup health reads share one body-safe request flight;
   * neither owner can block catalog/folder initialization. */
  backendAvailabilityMonitor.start();
  networkIndicator.start();
  // Coalesce cold-boot storage readiness check with GET /api/v4/bootstrap
  // (which embeds ready.ok + ready.storageReady) so a healthy cold boot never
  // fires a duplicate /api/health probe alongside bootstrap. Any non-ready or
  // failed bootstrap immediately runs storageAvailabilityMonitor.check().
  const _bootPromiseForStorage = runtimeScope._workspaceBootstrapPromise;
  if (_bootPromiseForStorage && typeof _bootPromiseForStorage.then === 'function') {
    void _bootPromiseForStorage.then((payload) => {
      if (payload?.ready?.ok === true && payload.ready.storageReady === true) return;
      return storageAvailabilityMonitor.check();
    }, () => storageAvailabilityMonitor.check());
  } else {
    void storageAvailabilityMonitor.check();
  }

  let _bootCatalogSettled = false;
  let _bootRestoreDeferred = false;
  runtimeScope.flushDeferredBootRestore = () => {
    if (!_bootRestoreDeferred) return;
    if (typeof _worldHidesClassicChrome === 'function' && _worldHidesClassicChrome()) return;
    _bootRestoreDeferred = false;
    if (activeConvId || typeof loadConversation !== 'function') return;
    if (_bootCatalogSettled) {
      _bootRestoreActiveConv(_restoredConvId);
      if (activeConvId) _resumePendingTranslations(activeConvId);
    } else {
      let _target = null;
      if (_restoredConvId && conversations.find(c => c.id === _restoredConvId)) {
        _target = _restoredConvId;
      } else if (!_restoredConvId && conversations.length > 0) {
        _target = conversations[0].id;
      }
      if (_target) loadConversation(_target, { restore: true });
    }
  };

  // ── Restore PDF/VLM state from sessionStorage (survives page refresh) ──
  if (typeof _vlmRestoreState === 'function') {
    _vlmRestoreState().catch(e => console.warn('[VLM-Restore] Failed:', e));
  }

  /* Paint the sidebar from the IndexedDB cache IMMEDIATELY, before the
   *   server round-trip. On a flaky tunnel / mobile network the boot fetch
   *   can throw (`Failed to fetch`) and previously left a dead "Loading…"
   *   placeholder. Cache-first paint shows metadata-only catalog rows with
   *   zero network dependency; TurnStore hydrates the selected transcript
   *   from Conversation Sync v3. */
  if (typeof hydrateConversationCatalogFromCache === 'function') {
    hydrateConversationCatalogFromCache().then(() => {
      /* First-open seamlessness (ChatGPT-parity): the moment the cached
       *   sidebar is painted, open the user's LAST-ACTIVE conversation from the
       *   cache — BEFORE the catalog round-trip. loadConversation transfers
       *   Surface ownership immediately and starts authoritative hydration, so
       *   a returning user lands directly in their conversation instead of
       *   staring at the "New Chat" welcome for the whole boot fetch on a slow /
       *   flaky tunnel (the welcome→snap-to-conv flash). Gated to the EXACT
       *   restored id found in the cache — NEVER the conversations[0] fallback,
       *   which stays in the post-server _bootRestoreActiveConv where the list
       *   is authoritative — and only while still on the welcome screen
       *   (activeConvId null ⇒ the user hasn't navigated yet). The post-server
       *   _bootRestoreActiveConv then no-ops this branch (it early-returns on a
       *   set activeConvId), and TurnStore hydration is idempotent, so the later
       *   server reconcile is a surgical in-place
       *   refresh, not a re-open. */
      if (!activeConvId && typeof loadConversation === 'function') {
        if (typeof _worldHidesClassicChrome === 'function' && _worldHidesClassicChrome()) {
          _bootRestoreDeferred = true;
          return;
        }
        let _target = null;
        if (_restoredConvId && conversations.find(c => c.id === _restoredConvId)) {
          /* Specific last-active conv IS in the cache → transfer its Surface
           *   immediately, then hydrate Turns. Covers in-tab reload AND a
           *   cold open whose localStorage mirror resolves in the cache. */
          _target = _restoredConvId;
        } else if (!_restoredConvId && conversations.length > 0) {
          /* COLD open with NO known id (first-ever visit's mirror empty, or
           *   storage cleared): open the MOST-RECENT cached conversation.
           *   hydrateConversationCatalogFromCache sorts with _convSorter (active-first,
           *   then updatedAt desc), so conversations[0] is the newest — the
           *   sidebar's top row. This kills the cold-open "New Chat welcome →
           *   snap to a conversation after the full round-trip" flicker too. */
          _target = conversations[0].id;
        }
        /* When _restoredConvId is set but NOT in the cache, we deliberately do
         *   NOTHING here: it can't be painted instantly anyway, and opening
         *   conversations[0] would strand the user on the wrong conv (the
         *   post-server _bootRestoreActiveConv opens the real id once the
         *   authoritative server list confirms it). */
        if (_target) loadConversation(_target, { restore: true });
      }
    }).catch(e => debugLog(`cache hydrate: ${e.message}`, 'warn'));
  }

  /* Cold-open restore mirror. sessionStorage.tofu_activeConvId is per-tab and
   *   dies on a browser quit, so mirror the active conv id into localStorage on
   *   every "leaving" signal — visibilitychange→hidden (the reliable one on
   *   mobile/tablet, where pagehide/beforeunload often don't fire) plus pagehide
   *   (desktop tab close). Boot reads this as the fallback restore id. Guarded
   *   on a non-null activeConvId so exiting on a blank new chat never clobbers
   *   the last REAL conversation. Best-effort; storage may be disabled. */
  const _persistLastActiveConv = () => {
    try { if (activeConvId) localStorage.setItem('tofu_lastActiveConvId', activeConvId); }
    catch (_e) { /* storage disabled — no-op */ }
  };
  window.addEventListener('pagehide', _persistLastActiveConv);
  const _onHidePersist = () => {
    // The Android shell-hide flip arrives as a synthetic visibilitychange
    // with document.visibilityState still 'visible' — persist on it too, so
    // a backgrounded-then-killed app still restores the last conversation.
    if (document.visibilityState === 'hidden'
        || runtimeScope.nativeVisibility?.isHidden() === true) {
      _persistLastActiveConv();
    }
  };
  if (runtimeScope.PageWakeCoordinator?.subscribe) {
    runtimeScope.PageWakeCoordinator.subscribe(_onHidePersist);
  } else {
    document.addEventListener('visibilitychange', _onHidePersist);
  }

  /* Resolve this tab's storage owner before any push subscriber is wired.
   * Conversation and folder invalidations compare
   *   frame.userId against runtimeScope._currentUserId; a frame that arrives
   *   before this resolves is rejected. Personal installs receive ownerId=1
   *   from the same request principal boundary as every storage operation.
   *
   *   The enclosing boot scope is NOT async, so the ordering is expressed
   *   as a promise chain rather than `await`: the subscribers are wired in
   *   the .then(), i.e. strictly after the identity settles. initCurrentUserId
   *   never rejects (it swallows its own errors), but .catch() is kept so a
   *   future change there can never strand the subscribers unwired. A failed
   *   probe leaves push fail-closed and is retried on resume/reconnect. */
  const _identityReady = (typeof initCurrentUserId === 'function')
    ? initCurrentUserId().catch(() => {})
    : Promise.resolve();

  _identityReady.then(() => {
    /* Event-driven cross-device sync: subscribe to the server's `notify`
     *   push so a sibling device's change (new turn / rename / delete / folder)
     *   reconciles in real time. */
    if (typeof _wireConvSyncPush === 'function') _wireConvSyncPush();

    // Offer the updated bundle when push reports a different build identity.
    if (typeof _startBuildWatch === 'function') _startBuildWatch();
  });


  initActiveTasks().then(() => {
    /* Decide reconnect by OBSERVABLE OUTCOME, not by a thrown error.
     *   loadConversationCatalog swallows Failed to fetch (try/catch →
     *   debugLog) and RESOLVES, so the .catch below never fires on the tunnel
     *   drop it targets. serverLoadOk() is the truth: false on throw / !resp.ok
     *   (→ reconnect), true on a real 200-with-data OR a legitimate 304. */
    const _ok = (typeof serverLoadOk === 'function') ? serverLoadOk() : true;
    if (!_ok) {
      debugLog('[boot] server load did not succeed — starting reconnect backoff', 'warn');
      _bootReconnectWithBackoff();
    } else {
      _clearBootReconnectBanner();
    }
    _bootCatalogSettled = true;
    renderConversationList();
    if (typeof _worldHidesClassicChrome === 'function' && _worldHidesClassicChrome()) {
      _bootRestoreDeferred = true;
    } else {
      _bootRestoreActiveConv(_restoredConvId);
    }
    /* Restart batch-resume prompt: offer to continue conversations the boot
     * recovery settled as interrupted. Runs once per page load; failures are
     * swallowed inside (a null payload simply shows nothing). */
    if (typeof runtimeScope.PendingResume?.maybeShow === 'function') {
      void runtimeScope.PendingResume.maybeShow();
    }
    // After task reconnection, resume any pending translation tasks for active conv
    if (activeConvId) _resumePendingTranslations(activeConvId);
  }).catch(e => {
    debugLog(`Boot load failed: ${e.message}`, 'warn');
    /* Even if server load fails, the app is still usable — user can create new
     *   chats, and cached conversations are already painted. Show a visible,
     *   non-blocking "reconnecting" state and retry with backoff. */
    renderConversationList();
    _bootReconnectWithBackoff();
  });
  if (typeof _initSelectionPopup === "function") _initSelectionPopup();
  loadProjectStatus();
  _updateAutoApplyUI();
  _applyAutoTranslateUI();
  /* Conversation Sync v3 owns resume and periodic revalidation in
   * core/conversation_invalidation.js. */
  // ── Tab visibility: resume pending translations when user switches back ──
  let _translateResumeTimer = null;
  const _onTranslateVisible = () => {
    if (document.visibilityState === 'visible'
        && runtimeScope.nativeVisibility?.isHidden() !== true && activeConvId) {
      // Small delay to let the page settle after tab switch; coalesce repeated wakes.
      if (_translateResumeTimer) clearTimeout(_translateResumeTimer);
      _translateResumeTimer = setTimeout(() => {
        _translateResumeTimer = null;
        if (activeConvId) {
          _resumePendingTranslations(activeConvId);
        }
      }, 500);
    }
  };
  if (runtimeScope.PageWakeCoordinator?.onWake) {
    runtimeScope.PageWakeCoordinator.onWake(_onTranslateVisible);
  } else {
    document.addEventListener('visibilitychange', _onTranslateVisible);
  }

  // ── Theme init ──
  applyTheme(_getCurrentTheme());

  // ── Toolbar layout: no overflow detection needed ──
  // CSS flex cascade (min-width:0 chain) handles truncation of .ps-label automatically.
  // .input-actions-scroll uses flex:0 1 auto to size-to-content without greedy fill.

  debugLog(
    `App initialized. tab=${TAB_ID} BASE_PATH="${BASE_PATH}"`,
    "success",
  );

  } catch (_initErr) {
    console.error('[main.js] ❌ Init crashed:',
      _initErr && (_initErr.stack || _initErr.message) || String(_initErr));
  }
  // Signal to loading-guard stubs that all scripts have loaded (MUST run even on error)
  if (typeof _markScriptsLoaded === 'function') _markScriptsLoaded();

  /* ── Boot reconnect: visible non-blocking banner + guarded backoff retry ──
   *
   * When the initial conversation load fails (common through a flaky VS Code
   * port-forward tunnel on mobile), the sidebar has already been painted from
   * the IndexedDB cache. We show a small, dismissible banner explaining that
   * we're showing CACHED conversations and reconnecting — NOT that the list is
   * complete — then retry loadConversationCatalog() with exponential
   * backoff. On success the id-keyed merge reconciles the cached shells and
   * the banner clears.
   *
   * Concurrency: _bootLoadInFlight guards against stacking with the 60s
   * refresh timer / cross-tab triggers so a flaky tunnel can't spawn a pile of
   * overlapping fetches. */
  /* Restore the last active conversation from before a page refresh — but
   *   ONLY when the user hasn't already navigated during this (possibly slow)
   *   server load. The sidebar is painted from the IndexedDB cache instantly,
   *   so on a poor connection the user can click into a conversation (or start
   *   a new-chat send) BEFORE the boot load resolves. newChat() reset
   *   activeConvId=null at boot and nothing but a user action sets it during
   *   the load, so a non-null activeConvId here means "the user already chose
   *   what to view" — restoring/auto-selecting now would yank them off it (the
   *   "loading finished and suddenly switched my conversation" bug) and, for a
   *   _turnSnapshotRequired target, flash the loading skeleton at the top. Only act when
   *   they're still on the welcome screen (activeConvId still null). */
  function _bootRestoreActiveConv(restoredId) {
    if (activeConvId) return;  // user already navigated during the load — leave them be
    // Catalog omission is not deletion; navigation resolves and fences the exact ID.
    if (restoredId) {
      loadConversation(restoredId, { restore: true });
      return;
    }
    if (conversations.length > 0) {
      const input = document.getElementById('userInput');
      const hasInput = input && input.value.trim().length > 0;
      if (!hasInput) loadConversation(conversations[0].id, { restore: true });
    }
  }

  function _showBootReconnectBanner() {
    if (document.getElementById('boot-reconnect-banner')) return;
    const banner = document.createElement('div');
    banner.id = 'boot-reconnect-banner';
    /* If the storage warning (z-index 10000, top:0) is already showing,
     *   offset below it so the two STACK instead of overlapping at top:0 (the
     *   9999 boot banner would otherwise be hidden behind it). */
    const _storageBanner = document.getElementById('storage-warning-banner');
    const _topOffset = _storageBanner ? (_storageBanner.offsetHeight || 44) : 0;
    banner.style.cssText =
      'position:fixed;top:' + _topOffset + 'px;left:0;right:0;z-index:9999;' +
      'background:#b45309;color:#fff;padding:8px 14px;font-size:13px;' +
      'text-align:center;box-shadow:0 2px 8px rgba(0,0,0,.3);' +
      'display:flex;align-items:center;justify-content:center;gap:8px;';
    /* SVG glyph per CLAUDE.md §3.4 — no emoji for UI status. */
    const _bannerText = (typeof t === 'function')
      ? t('conn.bootReconnect')
      : '离线，显示缓存的对话，正在重连…';
    banner.innerHTML =
      '<span style="display:inline-flex"><svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M21 12a9 9 0 1 1-6.219-8.56"/></svg></span>' +
      '<span>' + _bannerText + '</span>';
    document.body.prepend(banner);
  }

  function _clearBootReconnectBanner() {
    const b = document.getElementById('boot-reconnect-banner');
    if (b) b.remove();
  }

  runtimeScope.conversationCatalogAvailability = createConversationCatalogAvailability({
    show: _showBootReconnectBanner,
    clear: _clearBootReconnectBanner,
  });

  async function _bootReconnectWithBackoff() {
    /* Idempotent: the boot promise's .then(!ok) and .catch both call this, and
     *   though a promise settles once (so a single boot can't double-fire), we
     *   don't want to depend on that invariant — a second entry (future caller,
     *   re-boot path) must NOT spawn a concurrent backoff loop / second banner.
     *   window-scoped so it survives even if this IIFE is re-evaluated. */
    if (runtimeScope._bootReconnectStarted) {
      debugLog('[boot-reconnect] already running — not starting a second loop', 'warn');
      return;
    }
    runtimeScope._bootReconnectStarted = true;
    runtimeScope.conversationCatalogAvailability?.retryStarted();
    const _delays = [2000, 4000, 8000, 15000, 30000];
    try {
      for (let i = 0; i < _delays.length; i++) {
        await new Promise(r => setTimeout(r, _delays[i]));
        /* Acquire the shared self-healing in-flight lease. `_acquireBootLoad`
         *   is a no-op-returns-false when another load holds a FRESH lease, but
         *   reclaims a STALE one (a prior load that never settled through the
         *   tunnel) so a wedged load can't disable boot reconnect forever.
         *   Fall back to the bare latch only if the invalidation owner failed
         *   to initialize before main.js. */
        const _acq = (typeof runtimeScope._acquireBootLoad === 'function')
          ? runtimeScope._acquireBootLoad
          : () => { if (runtimeScope._bootLoadInFlight) return false; runtimeScope._bootLoadInFlight = Date.now(); return true; };
        const _rel = (typeof runtimeScope._releaseBootLoad === 'function')
          ? runtimeScope._releaseBootLoad
          : () => { runtimeScope._bootLoadInFlight = 0; };
        if (!_acq()) continue;  // another load (timer/cross-tab) holds a fresh lease
        try {
          await loadConversationCatalog();
          /* The call swallows errors + resolves, so success is the observable
           *   flag, not the absence of a throw. */
          if (typeof serverLoadOk !== 'function' || serverLoadOk()) {
            /* Converge folders immediately when the catalog reconnects instead
             *   of waiting for the folder owner's bounded retry timer. The
             *   single-flight loader shares this request with any retry/push
             *   refresh already in progress. */
            if (typeof loadFolders === 'function' &&
                typeof areFoldersLoaded === 'function' && !areFoldersLoaded()) {
              await Promise.resolve(loadFolders()).catch(e =>
                debugLog(`[boot-reconnect] folder reload failed: ${e && e.message}`, 'warn'));
            }
            renderConversationList();
            debugLog(`[boot-reconnect] recovered on attempt ${i + 1}`, 'success');
            return;
          }
          debugLog(`[boot-reconnect] attempt ${i + 1}: still not reachable`, 'warn');
        } catch (e) {
          debugLog(`[boot-reconnect] attempt ${i + 1} threw: ${e.message}`, 'warn');
        } finally {
          _rel();
        }
      }
      debugLog('[boot-reconnect] gave up after backoff; 60s timer will keep trying', 'warn');
    } finally {
      /* Release the idempotency latch so a LATER genuine failure (or the 60s
       *   timer detecting a fresh drop) can restart the backoff loop. */
      runtimeScope._bootReconnectStarted = false;
    }
  }
})();
/* ===== migrated source: compaction-viewer-state.js ===== */
/* Demand-loaded proxy for `core/compaction-history-state.ts`; startup pays zero
 * bytes until a conversation carries compaction archives or requests history. */
const _EMPTY_COMPACTION_HISTORY = Object.freeze([]);
let _compactionHistoryReal = null;
let _compactionHistoryLoading = null;

function _ensureCompactionHistoryState() {
  if (_compactionHistoryReal) return Promise.resolve(_compactionHistoryReal);
  if (!_compactionHistoryLoading) {
    _compactionHistoryLoading = import('../core/compaction-history-state')
      .then(({ createCompactionHistoryState }) => {
        if (!_compactionHistoryReal) {
          _compactionHistoryReal = createCompactionHistoryState({
            list: (conversationId) => Api.compactions.list(conversationId),
            onRefresh: () => {
              if (typeof runtimeScope.updateContextBar === 'function') {
                runtimeScope.updateContextBar();
              }
            },
          });
        }
        return _compactionHistoryReal;
      })
      .catch((error) => {
        _compactionHistoryLoading = null;
        throw error;
      });
  }
  return _compactionHistoryLoading;
}

const CompactionHistoryState = Object.freeze({
  count(conversationId) {
    return _compactionHistoryReal ? _compactionHistoryReal.count(conversationId) : null;
  },
  get(conversationId) {
    return _compactionHistoryReal ? _compactionHistoryReal.get(conversationId) : _EMPTY_COMPACTION_HISTORY;
  },
  list(conversationId, options) {
    return _ensureCompactionHistoryState().then((state) => state.list(conversationId, options));
  },
  refresh(conversationId) {
    return _ensureCompactionHistoryState().then((state) => state.refresh(conversationId));
  },
  observe(conversationId, archiveIds) {
    if (_compactionHistoryReal) {
      _compactionHistoryReal.observe(conversationId, archiveIds);
      return;
    }
    if (!Array.isArray(archiveIds) || archiveIds.length === 0) return;
    void _ensureCompactionHistoryState().then((state) => state.observe(conversationId, archiveIds)).catch(() => {});
  },
});

function getCompactionHistory(conversationId) {
  return CompactionHistoryState.get(conversationId);
}

function loadCompactionHistory(conversationId) {
  return CompactionHistoryState.refresh(conversationId);
}
/* ===== migrated source: context-bar.js ===== */
/* Context policy/accounting and manual compaction adapter. Presentation is owned by context-meter.ts. */
(function () {
  'use strict';

  /* ── Context-window policy.  The authoritative limits + compaction
   *    thresholds live in Python (packages/tofu-tasks/src/compaction) and are served
   *    via /api/v4/server-config → cached on `runtimeScope._contextPolicy` by
   *    _loadServerConfigAndPopulate().  We DO NOT re-derive them here — a
   *    hard-coded copy silently drifted (the JS threshold was stuck at 0.82
   *    vs the real 0.90, and the regex limit table missed learned overrides).
   *
   *    Policy shape (see build_context_policy()):
   *      { default_limit, output_reserve, compaction_reserve,
   *        summary_trigger_ratio, working_set_tokens,
   *        per_model: { <model_id>: <limit> } }
   *
   *    `_FALLBACK_LIMIT` is used only before the config has loaded (or if the
   *    fetch failed) — it must never be the primary source of truth. */
  const _CRIT_THRESHOLD = 0.95;

  function _policy() {
    return (typeof window !== 'undefined' && runtimeScope._contextPolicy) || null;
  }

  /* Fraction of the FULL context window at which the server force-compacts.
   * The server triggers on the lower of `usable * summary_trigger_ratio` and
   * `working_set_tokens` (when non-zero), where
   * `usable = limit - output_reserve - compaction_reserve`, so the
   * full-window fraction is model-dependent. Compute it exactly from the
   * policy for the given limit; fall back to a conservative 0.82 only until
   * the policy loads. */
  function _compactThreshold(limit) {
    const p = _policy();
    if (!p || !limit) return 0.82;
    /* Mirror packages/tofu-compaction/src — a fixed
     * output_reserve can exceed a small window, so usable is floored at
     * min_usable_ratio of the limit.  Keep this in lock-step with the server
     * or the "hot" zone won't line up with the real auto-compact trigger. */
    const raw = limit - (p.output_reserve || 0) - (p.compaction_reserve || 0);
    const usable = Math.max(raw, limit * (p.min_usable_ratio || 0.5));
    if (usable <= 0) return 0.82;
    const ratio = (p.summary_trigger_ratio || 0.9);
    const windowTrigger = usable * ratio;
    const workingSet = Number(p.working_set_tokens || 0);
    const effectiveTrigger = workingSet > 0
      ? Math.min(windowTrigger, workingSet)
      : windowTrigger;
    return Math.min(0.99, effectiveTrigger / limit);
  }

  function _resolveContextProfile(modelId, providerId) {
    const p = _policy();
    const unknown = { window: null, source: 'unknown', exact: false };
    if (!p || !modelId || !p.per_model) return unknown;
    const key = (providerId || '') + '::' + modelId;
    const value = p.per_model[key] != null ? p.per_model[key] : p.per_model[modelId];
    if (value && typeof value === 'object') return value;
    /* Compatibility with an older server that returned bare integer entries. */
    if (Number(value) > 0) return { window: Number(value), source: 'legacy', exact: false };
    if (Number(p.default_limit) > 0) {
      return { window: Number(p.default_limit), source: 'legacy_default', exact: false };
    }
    return unknown;
  }

  function _resolveContextLimit(modelId, providerId) {
    return _resolveContextProfile(modelId, providerId).window;
  }

  function _activeConv() {
    return getConvById(typeof activeConvId !== 'undefined' ? activeConvId : null);
  }

  function _activeModel(conv) {
    if (conv && conv.model) return conv.model;
    if (typeof config !== 'undefined' && config && config.model) return config.model;
    if (typeof serverModel !== 'undefined' && serverModel) return serverModel;
    return '';
  }

  function _activeProvider(conv) {
    if (conv && conv.provider_id) return conv.provider_id;
    if (typeof config !== 'undefined' && config) return config.provider_id || '';
    return '';
  }

  /* Reduce a single usage dict (one API round) to "total prompt tokens
   * sent on that round".  Anthropic convention: prompt_tokens is the
   * uncached residual only — when cache_* are non-zero and the residual
   * is <= cache, the real total is inp + cw + cr.  Otherwise (OpenAI
   * convention) prompt_tokens already includes cache. Mirrors ui.js:1853. */
  function _promptTokensFromUsage(u) {
    if (!u) return 0;
    if (typeof normalizeTokenUsage === 'function') return normalizeTokenUsage(u).totalInputTokens ?? 0;
    const inp = u.prompt_tokens || u.input_tokens || u.inputTokens || 0;
    const cw = u.cache_write_tokens || u.cache_creation_input_tokens || u.cacheWriteTokens || 0;
    const cr = u.cache_read_tokens || u.cache_read_input_tokens || u.cacheReadTokens || 0;
    return (cw > 0 || cr > 0) && inp < cw + cr ? inp + cw + cr : inp;
  }

  /* Estimate the size of the prompt the model JUST received — the
   * closest available proxy for what the NEXT request will look like.
   * Source priority (most → least live):
   *
   *   1. `projection._liveLastRoundUsage.tokensIn` — populated by the
   *      `round_usage` SSE event (packages/tofu-tasks/src
   *      :_emit_round_usage) the moment each LLM round lands.  This is
   *      what makes the gauge move between tool rounds, BEFORE the
   *      `done` event arrives.  Server-side already normalized
   *      Anthropic-vs-OpenAI cache convention into a single number.
   *   1b. `projection.lastRoundUsage.tokensIn` — the durable equivalent of
   *      (1): the round_usage frame's reading folded into the durable turn
   *      projection (packages/tofu-turn-lifecycle/src). This is the
   *      ONLY live source under turn-native protocol, where the v1 SSE lane
   *      (and its round_usage handler) never runs.
   *   2. `projection.apiRounds[-1].usage` — populated at settlement.
   *      Used for completed Turns on reload
   *      (when `_liveLastRoundUsage` is gone) and at the moment a
   *      task transitions from streaming to done.
   *   3. `projection.usage / N` — last-ditch average, ONLY when N is known
   *      from a non-empty `apiRounds` (e.g. every round's usage read
   *      zero on stream-anomaly rounds).  `msg.usage` is the
   *      per-message ACCUMULATED sum across all rounds (see
   *      packages/tofu-tasks/src) — tokens BILLED, not
   *      tokens currently in the prompt — so with N unknown it must
   *      not be presented as a prompt size. Projections with no apiRounds
   *      show no reading rather
   *      than a fabricated one.
   *
   * Walks assistant Turns newest-first and returns the first usable
   * reading. Skips zero readings so an in-flight bubble with no usage
   * yet doesn't shadow the previous turn's number. */
  function _lastUsageTokens(conv) {
    if (!conv) return 0;
    const state = runtimeScope.ConversationTurnRead?.state?.(conv);
    const turns = runtimeScope.ConversationTurnRead?.ordered?.(conv) || [];

    /* ── Gauge scheme B, correctly ordered by RECENCY (the "ball never drops
     *    after /compact" bug). A manual compaction rewrites the conversation to
     *      [system] + [anchor?] + [summary] + [preserved reserve turns...]
     *    The preserved reserve assistants sit AFTER the summary in ARRAY order
     *    but ran BEFORE it, so they still carry their PRE-compaction usage (the
     *    huge old prompt size). A naive newest-by-INDEX walk reads that stale
     *    number first and the liquid never falls. The summary carries the true
     *    post-compaction size in `_estimatedPromptTokens` and, being minted at
     *    compaction time, has the NEWEST timestamp — so if it is at least as
     *    recent as every real-usage assistant, it must win. A genuinely newer
     *    real turn (typed after the compaction) naturally supersedes it. */
    let summaryEst = 0, summaryTs = -1;
    for (let i = turns.length - 1; i >= 0; i--) {
      const turn = turns[i];
      const projection = turn.projection || {};
      if (turn.actor === 'assistant' && projection._isCompactionSummary
          && projection._estimatedPromptTokens > 0) {
        summaryEst = projection._estimatedPromptTokens;
        summaryTs = projection.timestamp || turn.updatedAt || 0;
        break;                                   // newest summary by index
      }
    }

    for (let i = turns.length - 1; i >= 0; i--) {
      const turn = turns[i];
      const m = turn.projection || {};
      if (turn.actor !== 'assistant') continue;
      /* A real-usage reading only supersedes the summary estimate when its
       * message is strictly NEWER than the summary — otherwise it is a
       * preserved reserve turn that ran before the compaction and carries a
       * stale (pre-compaction) prompt size. */
      if (summaryEst > 0 && (m.timestamp || turn.updatedAt || 0) <= summaryTs) continue;
      // 1. Live in-flight reading from the round_usage SSE event.
      const liveUsage = state?.liveRoundUsageByTurn?.[turn.turnId];
      if (liveUsage && liveUsage.tokensIn > 0) {
        return liveUsage.tokensIn;
      }
      // 1b. turn-native turn lane: the same per-round reading, folded into the
      //     durable turn projection by packages/tofu-turn-lifecycle/src
      //     (stashed as task._lastRoundUsage by llm_fallback._emit_round_usage
      //     on every response-authoring round, so it is fresh BETWEEN tool
      //     rounds — apiRounds only lands at finalize). Riding the projection means it survives
      //     projection rebuilds, reconnect tail-hydration and slim-delta
      //     windows, none of which session-only SSE state could. Compaction
      //     and discarded billing calls remain accounting-only apiRounds.
      if (m.lastRoundUsage && m.lastRoundUsage.tokensIn > 0) {
        return m.lastRoundUsage.tokensIn;
      }
      // 2. Final apiRounds breakdown (post-done event).
      if (Array.isArray(m.apiRounds) && m.apiRounds.length) {
        const authoritativeUsage = typeof latestAgentApiRoundUsage === 'function'
          ? latestAgentApiRoundUsage(m.apiRounds) : null;
        if (authoritativeUsage) {
          const tokens = _promptTokensFromUsage(authoritativeUsage);
          if (tokens > 0) return tokens;
        }
        // Compatibility for isolated retained-section harnesses. Production
        // composes the typed selector above; this path still excludes both
        // historical auxiliary row shapes.
        for (let j = m.apiRounds.length - 1; j >= 0; j--) {
          const round = m.apiRounds[j] || {};
          if (round.kind === 'compaction'
              || /(?:^|[-_])(?:discarded|compaction)(?:$|[-_])/i
                .test(round.tag || '')) continue;
          const t = _promptTokensFromUsage(round.usage);
          if (t > 0) return t;
        }
      }
      // 3. Last-ditch average over the KNOWN round count. The divisor
      //    comes from apiRounds; a genuinely LEGACY message (pre-turn
      //    protocol, no `_turnId`) may still fall back to ÷1 — its usage
      //    IS the whole turn's bill, which for the single-round turns of
      //    that era equals the prompt. A TURN-NATIVE message missing
      //    apiRounds is the dropped-projection shape (2026-08-20: the turn-native
      //    turn projection stripped apiRounds, so every reloaded message
      //    fell through to ÷1 and presented a 35-round 1.3M bill as one
      //    prompt — fake "1.3M / 1.1M = 100%" on a real ~170k prompt).
      //    For those, no reading beats a fabricated one.
      if (m.usage) {
        const t = _promptTokensFromUsage(m.usage);
        const n = typeof agentApiRoundCount === 'function'
          ? agentApiRoundCount(m.apiRounds)
          : (Array.isArray(m.apiRounds) && m.apiRounds.length) || 0;
        if (t > 0 && n > 0) return n > 1 ? Math.round(t / n) : t;
      }
    }
    // 4. No real-usage reading newer than the compaction summary — fall back to
    //    the server-computed post-compaction estimate (scheme B). This is what
    //    makes the liquid drop immediately after a /compact even though the
    //    preserved reserve turns still carry their old usage. Server fact, not
    //    a client inference.
    return summaryEst;
  }

  /* Read compaction history from its endpoint-backed presentation cache.
   * Transcript Turns carry only the compaction summary block they own. */
  function _collectCompactions(conv) {
    if (!conv) return [];
    return [...(runtimeScope.getCompactionHistory?.(conv.id) || [])];
  }

  /* Listed archive count, or null while no listing has settled. */
  function _countCompactions(conv) {
    const count = conv ? runtimeScope.CompactionHistoryState?.count?.(conv.id) : null;
    return Number.isFinite(count) ? Math.max(0, count) : null;
  }

  let _state = null;

  // One manual request per page. It may finish offscreen, but only its own
  // conversation can display progress; repeated clicks never duplicate POSTs.
  let _manualCompactionId = null;
  // Protected or busy conversations answer with a server-held working-view
  // request; at most one cancellation is in flight per page.
  const _scheduledCompactions = createScheduledCompactions();
  let _cancellingCompactionId = null;

  function _turnCount(conv) {
    return conv ? (runtimeScope.ConversationTurnRead?.ordered?.(conv) || []).length : 0;
  }

  function _tt(key, fallback, vars) {
    return (typeof t === 'function') ? t(key, vars) : fallback;
  }

  function _convHasLiveTask(conv) {
    return Boolean(conv && typeof convIsBusy === 'function' && convIsBusy(conv));
  }

  function _meterSnapshot() {
    const conv = _activeConv();
    const busy = _convHasLiveTask(conv);
    const convId = conv ? conv.id : null;
    const scheduled = _scheduledCompactions.pending(convId, { busy, turns: _turnCount(conv) });
    const request = scheduled ? _scheduledCompactions.current(convId) : null;
    const historyRows = _collectCompactions(conv);
    const latestCompaction = historyRows.length ? historyRows[historyRows.length - 1] : null;
    return Object.assign({}, contextUsageSummary(), {
      convId,
      busy,
      compactionScheduled: scheduled,
      compactionAppliesAt: request ? request.appliesAt : null,
      compactionCancelPending: !!convId && _cancellingCompactionId === convId,

      compacting: !!_manualCompactionId && _manualCompactionId === conv?.id,
      compactionPending: !!_manualCompactionId,
      hasHistory: historyRows.length > 0,
      latestCompaction,
    });
  }

  function _ensureBar() {
    if (_state && _state.el.isConnected) return _state;
    const host = document.getElementById('convStatusStrip');
    if (!host) return null;
    if (_state) _state.destroy();
    _state = createContextMeter({
      host,
      translate: _tt,
      read: _meterSnapshot,
      onCompact: _runManualCompaction,
      onCancelScheduled: _cancelScheduledCompaction,
      onHistory: (convId) => runtimeScope.openCompactionViewer?.(convId),
      workingFacts: {
        load: (id, signal) => Api.conversations.workingFacts(id, signal),
        save: (id, command, signal) => Api.conversations.saveWorkingFact(id, command, signal),
        consumers: (id, cursor, signal) => Api.conversations.workingFactConsumers(id, cursor, signal),
      },
    });
    return _state;
  }

  function _openLiveSummaryCard(convId) { _state?.openLiveSummary(convId); }
  function _appendLiveSummary(convId, chunk) { _state?.appendLiveSummary(convId, chunk); }
  function _closeLiveSummaryCard() { _state?.closeLiveSummary(); }

  /* Push handler for the ('compaction', convId) channel. Grows the overlay on
   * each delta; the terminal states (done/failed) are handled by the POST
   * closure (which reloads the real card), so here they only stop the stream. */
  function _onCompactionPush(convId, ev) {
    if (!ev || (ev.taskId && ev.taskId !== convId)
        || _manualCompactionId !== convId || _activeConv()?.id !== convId) return;
    if (ev.type === 'summary_start') {
      _openLiveSummaryCard(convId);
    } else if (ev.type === 'summary_delta') {
      _appendLiveSummary(convId, ev.text || '');
    }
    // summary_done / summary_failed: the POST closure takes over (authoritative
    // hydration + Surface commit or terminal toast), so it owns teardown.
  }

  /* ── The full success CLOSURE: POST → hydrate Turns → re-render the
   *    boundary card → refresh context usage (scheme B). Without
   *    the reload+re-render the user would click and see nothing change
   *    (the durable Turn graph was rewritten server-side).
   *
   * TOAST CONTRACT (do not regress): AT MOST ONE toast per invocation, and it
   * is always a TERMINAL toast (success / nothing / failed / busy). There is
   * NO optimistic "starting" toast — the context control conveys in-progress. So
   * "正在压缩" and "无需压缩" can never appear together. */
  async function _runManualCompaction(convId) {
    if (!convId || _manualCompactionId) return;
    /* A running task never blocks the request: the server schedules a
     * working-view compaction for its next model call instead. */

    /* Resolve to a single {msg, level} terminal outcome, THEN toast once. */
    let outcome = null;
    _manualCompactionId = convId;
    _doUpdate();
    /* B: subscribe to the live-summary push channel BEFORE the POST so we don't
     * miss the summary_start the backend emits as soon as summarization begins.
     * Best-effort — pushSubscribe may be unavailable (older bundle / no socket);
     * the POST + reload closure works regardless. */
    let _pushHandler = null;
    if (typeof pushSubscribe === 'function') {
      _pushHandler = (ev) => _onCompactionPush(convId, ev);
      try { pushSubscribe('compaction', convId, _pushHandler); }
      catch (e) { console.debug('[compactNow] push subscribe failed', e); _pushHandler = null; }
    }
    try {
      let res;
      try {
        res = await Api.compactions.compactNow(convId, {});
      } catch (err) {
        const code = err && err.code;
        if (code === 'nothing_to_compact') {
          // Not a failure — a neutral, informative note (context already lean).
          outcome = { msg: _tt('compactNow.nothing', '上下文已很精简，暂无需压缩'), level: 'info' };
        } else {
          outcome = { msg: _tt('compactNow.failed', '压缩失败'), level: 'error' };
        }
        return;
      }
      if (!res || !res.ok) {
        // Non-throwing client: map the same codes so behavior is identical.
        const code = res && res.code;
        if (code === 'nothing_to_compact') {
          outcome = { msg: _tt('compactNow.nothing', '上下文已很精简，暂无需压缩'), level: 'info' };
        } else {
          outcome = { msg: _tt('compactNow.failed', '压缩失败'), level: 'error' };
        }
        return;
      }

      /* Scheduled (protected or busy conversation): nothing was rewritten,
       * so there is nothing to reload; a model call compacts the working view. */
      const scheduledConv = getConvById(convId);
      const scheduled = _scheduledCompactions.accept(convId, res, {
        busy: _convHasLiveTask(scheduledConv), turns: _turnCount(scheduledConv) });
      if (scheduled) {
        outcome = { msg: scheduledCompactionNotice(scheduled, _tt), level: 'info' };
        return;
      }

      /* ── CLOSURE: make the rewrite visible ── */
      try {
        if (typeof ConvCache !== 'undefined' && ConvCache && ConvCache.remove) {
          await ConvCache.remove(convId);       // drop stale IDB copy
        }
      } catch (e) { console.warn('[compactNow] cache invalidate failed', e); }
      const c = getConvById(convId);
      if (c) {
        c._turnSnapshotRequired = true;                     // force a server re-fetch
        try {
          if (typeof hydrateConversationRuntime === 'function') {
            await hydrateConversationRuntime(convId);
          }
        } catch (e) { console.warn('[compactNow] reload failed', e); }
        if (convId === activeConvId) {
          runtimeScope.requestAuthoritativeConversationRender(
            c.id, { forceScroll: false },
          ); // re-render → boundary card shows
        }
      }
      updateContextBar();                        // gauge scheme B drops the level
      if (res.archiveId != null && typeof flashGaugeForArchive === 'function') {
        flashGaugeForArchive(res.archiveId);     // refresh compaction count
      }
      const tb = res.tokensBefore || 0, ta = res.tokensAfter || 0;
      const fmt = (n) => n >= 1000 ? (n / 1000).toFixed(0) + 'k' : String(n);
      const tokenPrefix = res.tokenCountKind === 'estimated' ? '≈' : '';
      outcome = {
        msg: _tt('compactNow.done', '已压缩：{before} → {after} tokens（-{pct}%）',
                 { before: tokenPrefix + fmt(tb), after: tokenPrefix + fmt(ta),
                   pct: res.reductionPct != null ? res.reductionPct : 0 }),
        level: 'success',
      };
    } finally {
      _manualCompactionId = null;
      _doUpdate();
      // B: tear down the live-summary stream — the settled boundary card from
      // the authoritative Surface commit, or the terminal toast, now stands in.
      if (_pushHandler && typeof pushUnsubscribe === 'function') {
        try { pushUnsubscribe('compaction', convId, _pushHandler); }
        catch (e) { console.debug('[compactNow] push unsubscribe failed', e); }
      }
      _closeLiveSummaryCard();
      if (outcome && typeof showToast === 'function') {
        showToast(outcome.msg, outcome.level);
      }
    }
  }

  /* Withdraw the acknowledged scheduled request; one terminal toast. */
  async function _cancelScheduledCompaction(convId) {
    const request = _scheduledCompactions.current(convId);
    if (!convId || !request || _cancellingCompactionId) return;
    _cancellingCompactionId = convId;
    _doUpdate();
    let outcome = null;
    try {
      const result = readCancelledCompaction(
        await Api.compactions.cancelScheduled(convId, request.requestId));
      if (!result) throw new Error('Malformed cancellation reply');
      _scheduledCompactions.forget(convId);
      outcome = cancelledCompactionNotice(result, _tt);
    } catch (err) {
      console.warn('[compactNow] cancel failed', err);
      outcome = { msg: _tt('compactNow.cancelFailed', 'Could not cancel the scheduled compaction'),
                  level: 'error' };
    } finally {
      _cancellingCompactionId = null;
      _doUpdate();
      if (outcome && typeof showToast === 'function') showToast(outcome.msg, outcome.level);
    }
  }

  let _scheduled = false;

  function updateContextBar() {
    if (_scheduled) return;
    _scheduled = true;
    requestAnimationFrame(() => {
      _scheduled = false;
      _doUpdate();
    });
  }

  function _doUpdate() {
    const s = _ensureBar();
    if (s) s.update(_meterSnapshot());
    runtimeScope.syncConversationDock?.();
  }

  /* Existing event entry point retained; compactions update quietly. */
  function flashGaugeForArchive(archiveId) {
    if (archiveId != null) updateContextBar();
  }

  /* Read real prompt-segment breakdown, throughput, and cumulative session cost
   * strictly from durable turn projections & live round telemetry (zero invented values). */
  function _contextTelemetrySummary(conv, used, limit) {
    const empty = {
      systemTokens: null,
      cachedTokens: null,
      historyTokens: null,
      headroomTokens: Number(limit) > 0 && used > 0 ? Math.max(0, limit - used) : null,
      tokensPerSec: null,
      sessionCostUsd: null,
    };
    if (!conv) return empty;
    const state = runtimeScope.ConversationTurnRead?.state?.(conv);
    const turns = runtimeScope.ConversationTurnRead?.ordered?.(conv) || [];
    if (!turns.length) return empty;

    let systemTokens = null;
    let cachedTokens = null;
    let tokensPerSec = null;
    let totalCostUsd = 0;
    let hasCost = false;

    const positiveNumber = (v) => {
      const n = Number(v);
      return Number.isFinite(n) && n > 0 ? n : null;
    };

    const readCached = (u) => {
      if (!u || typeof u !== 'object') return null;
      return positiveNumber(
        u.cacheReadTokens ?? u.cache_read_tokens ?? u.cache_read_input_tokens ?? u.cachedTokens ?? u.cached_tokens,
      );
    };
    const readSystem = (u) => {
      if (!u || typeof u !== 'object') return null;
      return positiveNumber(u.systemTokens ?? u.system_tokens ?? u.systemPromptTokens ?? u.system_prompt_tokens);
    };

    // Accumulate real session cost across assistant turns.
    for (let i = 0; i < turns.length; i++) {
      const turn = turns[i];
      if (turn.actor !== 'assistant') continue;
      const proj = turn.projection || {};
      const costObj = proj.cost && typeof proj.cost === 'object' ? proj.cost : null;
      const usageObj = proj.usage && typeof proj.usage === 'object' ? proj.usage : null;
      const usd = positiveNumber(
        costObj?.costUsd ?? costObj?.cost_usd ?? usageObj?.costUsd ?? usageObj?.cost_usd,
      );
      if (usd !== null) {
        totalCostUsd += usd;
        hasCost = true;
      }
    }

    // Walk newest assistant turn first for latest prompt breakdown & throughput.
    for (let i = turns.length - 1; i >= 0; i--) {
      const turn = turns[i];
      if (turn.actor !== 'assistant') continue;
      const proj = turn.projection || {};
      const liveUsage = state?.liveRoundUsageByTurn?.[turn.turnId];
      const latestApiUsage = Array.isArray(proj.apiRounds) && proj.apiRounds.length
        ? (typeof latestAgentApiRoundUsage === 'function'
          ? latestAgentApiRoundUsage(proj.apiRounds)
          : (proj.apiRounds[proj.apiRounds.length - 1]?.usage || null))
        : null;
      const sources = [liveUsage, proj.lastRoundUsage, latestApiUsage, proj.usage];

      if (cachedTokens === null) {
        for (const src of sources) {
          const val = readCached(src);
          if (val !== null) { cachedTokens = val; break; }
        }
      }
      if (systemTokens === null) {
        for (const src of sources) {
          const val = readSystem(src);
          if (val !== null) { systemTokens = val; break; }
        }
      }
      if (tokensPerSec === null) {
        for (const src of sources) {
          const explicit = positiveNumber(src?.tokensPerSec ?? src?.tokens_per_sec);
          if (explicit !== null) { tokensPerSec = explicit; break; }
        }
        if (tokensPerSec === null) {
          const outTok = positiveNumber(
            liveUsage?.tokensOut ?? liveUsage?.outputTokens ?? proj.lastRoundUsage?.tokensOut
            ?? latestApiUsage?.completion_tokens ?? latestApiUsage?.output_tokens ?? latestApiUsage?.outputTokens
            ?? proj.usage?.completion_tokens ?? proj.usage?.output_tokens ?? proj.usage?.outputTokens,
          );
          const durMs = positiveNumber(
            proj.durationMs ?? proj.elapsedMs
            ?? (turn.updatedAt && turn.createdAt && turn.updatedAt > turn.createdAt
              ? (turn.updatedAt - turn.createdAt)
              : null),
          );
          if (outTok !== null && durMs !== null) {
            const sec = durMs > 1000 ? durMs / 1000 : durMs;
            if (sec > 0) tokensPerSec = outTok / sec;
          }
        }
      }
      if (cachedTokens !== null && systemTokens !== null && tokensPerSec !== null) break;
    }

    const boundedSys = systemTokens !== null && used > 0 ? Math.min(used, systemTokens) : systemTokens;
    const boundedCache = cachedTokens !== null && used > 0
      ? Math.min(Math.max(0, used - (boundedSys || 0)), cachedTokens)
      : cachedTokens;
    const historyTokens = (used > 0 && (boundedSys !== null || boundedCache !== null))
      ? Math.max(0, used - (boundedSys || 0) - (boundedCache || 0))
      : null;

    return {
      systemTokens: boundedSys,
      cachedTokens: boundedCache,
      historyTokens,
      headroomTokens: Number(limit) > 0 && used > 0 ? Math.max(0, limit - used) : null,
      tokensPerSec,
      sessionCostUsd: hasCost ? totalCostUsd : null,
    };
  }

  /* Read-only accounting snapshot shared with other conversation surfaces. */
  function contextUsageSummary() {
    const conv  = _activeConv();
    const model = _activeModel(conv);
    const profile = _resolveContextProfile(model, _activeProvider(conv));
    const limit = profile.window;
    const used = _lastUsageTokens(conv);
    const known = Number(limit) > 0;
    const pctRaw = known ? Math.min(1, used / limit) : 0;
    let zone = known ? 'ok' : 'unknown';
    if (known && pctRaw >= _CRIT_THRESHOLD)          zone = 'crit';
    else if (known && pctRaw >= _compactThreshold(limit)) zone = 'hot';
    else if (known && pctRaw >= 0.60)                     zone = 'warn';
    const telemetry = _contextTelemetrySummary(conv, used, limit);
    return {
      used, limit, zone, pctRaw,
      pct: known ? Math.round(pctRaw * 100) : null,
      source: profile.source || 'unknown',
      exact: profile.exact === true,
      known,
      hasUsage: used > 0,
      compactions: _countCompactions(conv),
      ...telemetry,
    };
  }

  runtimeScope.updateContextBar = updateContextBar;
  runtimeScope.flashGaugeForArchive = flashGaugeForArchive;
  runtimeScope._resolveContextLimit = _resolveContextLimit;
  runtimeScope._resolveContextProfile = _resolveContextProfile;
  runtimeScope.runManualCompaction = _runManualCompaction;
  runtimeScope.contextUsageSummary = contextUsageSummary;

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', updateContextBar, { once: true });
  } else {
    updateContextBar();
  }
})();
/* ===== migrated source: background_activity_proxy.js ===== */
/* Demand-loaded proxy for `background-activity-runtime.generated.js` (~37 KiB raw).
 * Loaded post-boot in `preloadIdleFeatures()` or immediately on demand when
 * background agents/commands or swarm activity appear. */
let _bgActivityLoaded = false;
let _bgActivityLoadPromise = null;

function _ensureBackgroundActivityLoaded() {
  if (_bgActivityLoaded) return Promise.resolve();
  if (!_bgActivityLoadPromise) {
    const loader = runtimeScope._loadBackgroundActivityRuntime;
    if (typeof loader !== 'function') return Promise.resolve();
    const pending = Promise.resolve(loader()).then(() => {
      _bgActivityLoaded = true;
    }).catch((error) => {
      if (_bgActivityLoadPromise === pending) _bgActivityLoadPromise = null;
      console.warn('[BackgroundActivity] lazy load failed:', error);
    });
    _bgActivityLoadPromise = pending;
  }
  return _bgActivityLoadPromise;
}

runtimeScope.ensureBackgroundActivityRuntime = _ensureBackgroundActivityLoaded;
runtimeScope.updateBackgroundActivity = (options) => {
  if (_bgActivityLoaded) return;
  if (options && options.refresh === false) return;
  void _ensureBackgroundActivityLoaded().then(() => {
    if (_bgActivityLoaded && runtimeScope._updateBackgroundActivityImpl) {
      runtimeScope._updateBackgroundActivityImpl(options);
    }
  });
};
runtimeScope.backgroundActivitySwarms = () => [];
runtimeScope.readDockAgentItems = () => [];
runtimeScope.readDockBackgroundCommands = () => [];
runtimeScope.renderBackgroundAgents = () => {};
runtimeScope.mountBackgroundAgents = () => {};
runtimeScope.sidebarBackgroundActivityFor = () => null;
/* ===== migrated source: presence_proxy.js ===== */
/* Thin startup proxy for the lazy `presence` runtime bundle (`presence.js` +
 * project-coordination-surface, global-router, router-watchdog,
 * coordinator-conversation-group). Keeps ~114 KiB of coordination/router UI
 * out of the critical startup bundle while hydrating immediately on first
 * presence refresh or coordination interaction. */
let _presenceRuntimePromise = null;
let _presenceProxyDeferred = false;

function _ensurePresenceRuntime() {
  if (runtimeScope.__presenceWired) return Promise.resolve();
  if (!_presenceRuntimePromise) {
    const loader = runtimeScope._loadPresenceRuntime;
    if (typeof loader !== 'function') return Promise.resolve();
    _presenceRuntimePromise = Promise.resolve()
      .then(() => loader())
      .catch((error) => {
        _presenceRuntimePromise = null;
        console.warn('[presence] lazy runtime load failed:', error);
      });
  }
  return _presenceRuntimePromise;
}

if (!runtimeScope.__presenceWired) {
  runtimeScope.isCoordinatorConversation = () => false;
  runtimeScope.coordinatorRoleForConversation = (id) => (
    typeof id === 'string' && id.startsWith('coordinator-') ? 'lead' : null
  );
  runtimeScope.routerConversationIds = () => [];
  runtimeScope.presenceRefresh = () => {
    // Keep the ~114 KiB presence bundle and its eager /router, /watchdog, and
    // paginated /coordination/conversations reads idle while `#/world` hides
    // classic chat chrome. Leaving `#/world` or opening docked chat flushes it.
    if (typeof _worldHidesClassicChrome === 'function' && _worldHidesClassicChrome()) {
      _presenceProxyDeferred = true;
      return;
    }
    _presenceProxyDeferred = false;
    void _ensurePresenceRuntime();
  };
  runtimeScope.flushDeferredPresence = () => {
    if (typeof _worldHidesClassicChrome === 'function' && _worldHidesClassicChrome()) return;
    runtimeScope.flushDeferredVoice?.();
    runtimeScope.flushDeferredBusyWakes?.();
    if (typeof runtimeScope.ensureBackgroundActivityRuntime === 'function') {
      void runtimeScope.ensureBackgroundActivityRuntime();
    }
    if (_presenceProxyDeferred) {
      _presenceProxyDeferred = false;
      void _ensurePresenceRuntime();
    }
  };
  runtimeScope.observeCoordinatorProgress = (progress) => {
    void _ensurePresenceRuntime().then(() => {
      if (runtimeScope.__presenceWired) runtimeScope.observeCoordinatorProgress?.(progress);
    });
  };
  runtimeScope.recoverProjectCoordination = () => {
    void _ensurePresenceRuntime().then(() => {
      if (runtimeScope.__presenceWired) runtimeScope.recoverProjectCoordination?.();
    });
  };
  runtimeScope.ensureRouterWatchdogConversation = () => (
    _ensurePresenceRuntime().then(() => (
      runtimeScope.__presenceWired ? runtimeScope.ensureRouterWatchdogConversation?.() : undefined
    ))
  );
}
/* ===== migrated source: info-rail.js ===== */
/* ═══════════════════════════════════════════════════════════════════
   info-rail.js — Per-turn context note (a fact card, not a UI snapshot)

   Each USER turn carries a small note in the right gutter describing what
   the turn ACTUALLY ran with. Two-phase lifecycle:

     • SEND (client) — `buildTurnCtxSnapshot()` captures the LIVE toolbar
       state (workspace roots, tools, modes, model, depth, git branch) and
       freezes it onto `userMsg._ctx`. This is a best-effort SNAPSHOT and
       may drift from truth for up to a few seconds — the user can pause in
       the composer and switch preset / toggle a mode between send and the
       stream actually starting.
     • DONE (server-authoritative) — the DONE SSE frame ships the FACT
       card (`actualModel` / `actualDepth` / `actualModes`).
       `reconcileTurnCtxCapsule()` OVERWRITES the snapshot
       fields with those facts, so the note settles as the truth: which
       model actually answered (after any dispatcher fallback), which
       thinking depth actually applied, and which run-mode set was live
       server-side.

   Between SEND and DONE the note may briefly display the send-time
   snapshot — that is the honest "fact-not-yet-in" state, not a bug.

   ── Live state (branch + checklist) ──
   Two rows are deliberately LIVE, not frozen: the workspace git branch and
   the running turn's checklist. A turn is long-lived — the agent can
   `git checkout` mid-run, and every `todo_write` rewrites the plan — so a
   send-time snapshot would lie for most of the turn. The rail therefore
   re-renders those rows from the CURRENT live state on every
   branch/checklist change, and re-reconciles the persisted snapshot for
   the ACTIVE turn so a mid-turn reload still paints the latest state.
   The frozen send-time values stay on the snapshot (`snap.git` as
   captured at send) for history; the live patch path overwrites them.

   ── Public API ──
     runtimeScope.buildTurnCtxSnapshot()               — capture current context (or null).
     runtimeScope.renderTurnCtxNote(snapshot)          — snapshot → { fold, rail } HTML
        strings (two surfaces with DIFFERENT DOM homes — see renderTurnCtxNote).
        A bridge: the markup is owned by the typed module
        frontend/src/conversation/ui/turn-context-rail (see its AGENTS.md);
        this section only supplies the retained catalog/branch services.
        Deletion path: the Surface port takes those services directly.
     runtimeScope.reconcileTurnCtxCapsule(snap, fact)  — overwrite snap in place
        with facts from the done event; `fact` fields are ALL optional:
          { actualModel?, actualDepth?, actualModes? }. Returns true when
          anything changed. Called from sse_pipeline.js on every done frame.
     runtimeScope.applyProjectGitState(projectData)    — ingest a project
        status payload ({gitBranch, gitBranches}) into the live branch
        state; re-renders live rails + notifies on a real switch.
     runtimeScope.updateTurnCtxTodos(todos, opts)      — ingest a checklist
        state (todo_write round / done todoState); re-renders live rails.
     runtimeScope.activateTurnCtxConversation(convId)   — bind the live rows
        (git + checklist) to a newly-active conversation and CLEAR any
        previous chat's live state, so a running turn's rows never leak
        across conversations. Called on conversation open / new-chat.
   ═══════════════════════════════════════════════════════════════════ */
(function () {
  'use strict';

  /* NOTE on global access: the toolbar state (searchMode, browserEnabled,
   * …) and `config`/`serverModel` are declared with `let` in core.js. Such
   * top-level `let`/`const` bindings live in the shared SCRIPT lexical scope
   * — readable as bare identifiers by every classic script (bundled or dev)
   * — but they are NOT properties of `window`. So we reference them directly,
   * each guarded by `typeof` against load-order races. Do NOT switch to
   * `window[name]`: it would always be undefined. */

  function _short(p) {
    const parts = String(p).split('/').filter(Boolean);
    if (parts.length <= 2) return p;
    return parts.slice(-2).join('/');
  }

  /* ── Collect workspace roots from projectState ───────────────────
   * Returns [{path, short, readOnly}], primary first. */
  function _collectRoots() {
    const ps = (typeof projectState !== 'undefined') ? projectState : null;
    if (!ps || !ps.active || !ps.path) return [];
    const out = [];
    out.push({ path: ps.path, short: _short(ps.path), readOnly: !!ps.readOnly });
    if (Array.isArray(ps.extraRoots)) {
      for (const r of ps.extraRoots) {
        const p = typeof r === 'string' ? r : (r && r.path);
        if (!p || out.some((o) => o.path === p)) continue;
        const ro = (typeof r === 'object' && r) ? !!r.readOnly : false;
        out.push({ path: p, short: _short(p), readOnly: ro });
      }
    }
    return out;
  }

  /* ── MCP rail state ──────────────────────────────────────────────
   * MCP tools are NOT a composer toggle — they come from connected MCP
   * servers (lib/mcp). The already-required server-config response carries
   * a compact server/count projection for first paint; Settings carries the
   * same projection on catalog and per-tool mutation responses. The rail
   * therefore owns no request, timer, or schema-sized cache. Shape:
   *   { servers: [{name, count}], total: <enabledToolCount> }. */
  const _MCP_RAIL_MAX_SERVERS = 64;
  const _MCP_RAIL_MAX_NAME_CHARS = 120;
  const _MCP_RAIL_MAX_TOOL_COUNT = 100000;
  let _mcpRail = { servers: [], total: 0 };

  function applyMcpToolSummary(summary) {
    const rows = summary && Array.isArray(summary.servers) ? summary.servers : [];
    const counts = new Map();
    for (const row of rows) {
      if (counts.size >= _MCP_RAIL_MAX_SERVERS) break;
      const name = typeof row?.name === 'string'
        ? row.name.trim().slice(0, _MCP_RAIL_MAX_NAME_CHARS) : '';
      const numericCount = Number(row?.count);
      const count = Number.isFinite(numericCount)
        ? Math.min(_MCP_RAIL_MAX_TOOL_COUNT, Math.max(0, Math.floor(numericCount))) : 0;
      if (!name || count < 1 || counts.has(name)) continue;
      counts.set(name, count);
    }
    const servers = Array.from(counts, ([name, count]) => ({ name, count }))
      .sort((left, right) => left.name.localeCompare(right.name));
    _mcpRail = {
      servers,
      total: servers.reduce((sum, row) => sum + row.count, 0),
    };
  }

  /* ── Collect the active-tool set ─────────────────────────────────
   * Returns [{label, tone}]. Only ENABLED tools are listed (plus the
   * search mode, which is shown whenever it's not "off", and each
   * connected MCP server). */
  function _collectTools() {
    const out = [];
    const sm = (typeof searchMode !== 'undefined') ? searchMode : 'off';
    if (sm && sm !== 'off') {
      out.push({ label: sm === 'single' ? 'Search' : 'Search ×N', tone: 'search' });
    }
    if (typeof fetchEnabled !== 'undefined' && fetchEnabled) out.push({ label: 'Fetch', tone: 'net' });
    if (typeof codeExecEnabled !== 'undefined' && codeExecEnabled) out.push({ label: 'Code Exec', tone: 'code' });
    if (typeof memoryEnabled !== 'undefined' && memoryEnabled) out.push({ label: 'Memory', tone: 'ai' });
    // Scheduler and Browser are default tools (always on, no toggle) — like
    // read_files / todo they are intentionally NOT shown as per-turn chips
    // (would be constant noise). The reconcile rule below still maps the
    // scheduler fn names defensively.
    if (typeof imageGenEnabled !== 'undefined' && imageGenEnabled) out.push({ label: 'Image Gen', tone: 'ai' });
    if (typeof humanGuidanceEnabled !== 'undefined' && humanGuidanceEnabled) out.push({ label: 'Ask User', tone: 'ai' });
    if (typeof autoTranslate !== 'undefined' && autoTranslate) out.push({ label: 'Translate', tone: 'ai' });
    // MCP: one chip per connected server, labeled "MCP: <server> ×N".
    // MCP is on by default (no composer toggle); a server being connected
    // means its tools are live for the turn.
    for (const srv of (_mcpRail.servers || [])) {
      const cnt = srv.count > 1 ? ' ×' + srv.count : '';
      out.push({ label: 'MCP: ' + srv.name + cnt, tone: 'mcp' });
    }
    return out;
  }

  /* ── Collect the active orchestration mode(s) ────────────────────
   * Modes (Autopilot / Swarm / a named flow) are distinct
   * from tools: they change HOW the turn runs, not which capability it
   * can reach. They get their own always-visible badge on the collapsed
   * bar. A flow supersedes the Autopilot toggle. Returns
   * [{label, tone:'mode'}]. */
  function _collectModes() {
    const out = [];
    const flow = (typeof activeFlow !== 'undefined') ? activeFlow : '';
    if (flow) {
      const name = (typeof _flowDisplayName === 'function') ? _flowDisplayName(flow) : 'Flow';
      out.push({ label: name, tone: 'mode' });
    } else {
      if (typeof autopilotEnabled !== 'undefined' && autopilotEnabled) {
        const autoLabel = (typeof t === 'function') ? t('toolbar.autopilot') : 'Autonomous';
        out.push({ label: autoLabel && autoLabel !== 'toolbar.autopilot' ? autoLabel : 'Autonomous', tone: 'mode' });
      }
    }
    return out;
  }

  /* ── Collect the git branch state ────────────────────────────────
   * projectState.gitBranch / gitBranches are kept live by
   * applyProjectGitState (fed by every project status payload). The
   * snapshot records the primary branch and each root's own branch, so
   * every workspace line of the rail reads `root:branch`.
   * Returns { branch, branches: [{path, branch}] } or null. */
  function _collectGit() {
    const ps = (typeof projectState !== 'undefined') ? projectState : null;
    if (!ps) return null;
    const branches = [];
    const seen = new Set();
    const rows = Array.isArray(ps.gitBranches) ? ps.gitBranches : [];
    for (const row of rows) {
      const path = typeof row?.path === 'string' ? row.path : '';
      const branch = typeof row?.branch === 'string' ? row.branch.trim() : '';
      if (!path || !branch || seen.has(path)) continue;
      seen.add(path);
      branches.push({ path, branch: branch.slice(0, 80) });
    }
    let branch = typeof ps.gitBranch === 'string' ? ps.gitBranch.trim() : '';
    if (!branch && branches.length) branch = branches[0].branch;
    if (!branch) return null;
    /* A status payload without per-root probes names the primary's branch. */
    return { branch, branches: branches.length ? branches : [{ path: ps.path || '', branch }] };
  }

  function _resolveModel() {
    if (typeof config !== 'undefined' && config && config.model) return config.model;
    if (typeof serverModel !== 'undefined' && serverModel) return serverModel;
    return '';
  }
  /**
   * Capture the current context as a plain serializable snapshot.
   * Returns null when there's nothing worth recording.
   */
  function buildTurnCtxSnapshot() {
    const modelId = _resolveModel();
    const savedDepth = (typeof config !== 'undefined' && config && config.thinkingDepth) || '';
    /* The note is a FACT card: it names the depth this turn submits — the
     * rung the slider paints (_routeThinkingDepth) — never a catalog guess. */
    const depthRaw = (typeof _routeThinkingDepth === 'function'
      ? _routeThinkingDepth(savedDepth) : savedDepth) || '';
    const _isThink = (typeof _isThinkingCapable === 'function') ? _isThinkingCapable(modelId) : false;
    const snap = {
      roots: _collectRoots().map((r) => ({ short: r.short, path: r.path, ro: r.readOnly })),
      tools: _collectTools(),
      modes: _collectModes(),
      model: modelId,
      depth: _isThink ? depthRaw : '',
      git: _collectGit(),
      /* The live checklist is attached by the patch path, not here: at
       * send time there is no list yet (the model writes it DURING the
       * turn), so a send-time snapshot of `_liveTodos` would be empty
       * noise. History turns read their final list back off the
       * persisted snapshot the patch path froze. */
    };
    if (!snap.roots.length && !snap.tools.length && !snap.modes.length
        && !snap.model && !snap.git) return null;
    return snap;
  }

  /* Retained services of the typed rail renderer
   * (frontend/src/conversation/ui/turn-context-rail, the single owner of the
   * rail's markup): the catalog's model names, the brand marks the model
   * picker paints, and the branch the workspace is on now. */
  const _railHost = {
    text(key, fallback, values) {
      const localized = t(key, values);
      if (localized && localized !== key) return localized;
      return String(fallback).replace(/\{(\w+)\}/g, (token, name) => (
        values && Object.prototype.hasOwnProperty.call(values, name) ? String(values[name]) : token));
    },
    modelLabel(modelId) {
      return (typeof _modelShortName === 'function') ? _modelShortName(modelId) : modelId;
    },
    brandIconHtml(modelId) {
      if (typeof _brandSvg !== 'function') return '';
      if (typeof _modelBrand === 'function') return _brandSvg(_modelBrand(modelId), 16);
      if (typeof _detectBrand === 'function') return _brandSvg(_detectBrand(modelId), 16);
      return '';
    },
    currentGit: _collectGit,
  };

  /**
   * Render a captured or persisted snapshot into the per-turn context
   * surfaces: `{fold, rail}` HTML strings, or '' when there is nothing to
   * show. The two have DIFFERENT DOM homes: the rail (`.turn-ctx`) is a
   * direct child of the Turn, absolutely positioned into the rail column the
   * pane owns and stretched into the track its sticky card travels (see
   * "Rail tracks" below); the fold (`.tctx-fold`)
   * sits inside `.message-content` and shows exactly when the pane cannot
   * grant the track. Keep them separate: spliced as one string, the fold
   * auto-placed into the zero-width rail track and painted nothing.
   */
  function _humanizeSnapshotModes(snap) {
    if (!snap || typeof snap !== 'object' || !Array.isArray(snap.modes) || !snap.modes.length) {
      return snap;
    }
    const autoLabel = (typeof t === 'function') ? t('toolbar.autopilot') : 'Autonomous';
    const localizedAuto = autoLabel && autoLabel !== 'toolbar.autopilot' ? autoLabel : 'Autonomous';
    let changed = false;
    const nextModes = snap.modes.map((m) => {
      const raw = typeof m === 'string' ? m.trim() : (m && typeof m.label === 'string' ? m.label.trim() : '');
      if (!/^(?:autopilot|builtin:autopilot)$/i.test(raw)) return m;
      changed = true;
      return typeof m === 'string' ? localizedAuto : { ...m, label: localizedAuto };
    });
    return changed ? { ...snap, modes: nextModes } : snap;
  }

  function renderTurnCtxNote(snap) {
    return renderTurnContextRailHtml(_humanizeSnapshotModes(snap), _railHost) || '';
  }

  /* "+N" toggle + rail click guard. Delegated at document level so it
   * survives every re-render of the message list without per-node listener
   * bookkeeping. Expanding grows the card IN FLOW — no overlay, no paint
   * containment to escape; the card's CSS height bound absorbs the growth
   * and the track is unchanged. The card is hit-testable (it scrolls, paths
   * have hover titles), but a click ANYWHERE inside the rail must never be
   * seen by a message-level delegated handler — so every rail click is
   * swallowed here, toggle or not. */
  function _onTctxClick(ev) {
    const rail = (ev.target && ev.target.closest)
      ? ev.target.closest('.turn-ctx') : null;
    if (!rail) return;
    const btn = ev.target.closest('[data-tctx-more]');
    if (btn) {
      /* The toggle sits on its section heading and gates the hidden
       * .tctx-overflow group of the same row. Search the toggle's parent
       * first, then the row, so a differently-shaped row (checklist) still
       * resolves its own overflow. */
      const scope = btn.parentNode;
      const row = btn.closest('.tctx-row');
      const hidden = (scope && scope.querySelector('.tctx-overflow'))
        || (row && row.querySelector('.tctx-overflow'));
      if (hidden) {
        const opening = hidden.hasAttribute('hidden');
        if (opening) hidden.removeAttribute('hidden');
        else hidden.setAttribute('hidden', '');
        btn.setAttribute('aria-expanded', opening ? 'true' : 'false');
        btn.textContent = opening ? t('turnCtx.showLess') : t('turnCtx.showMore', {count: hidden.children.length});
      }
    }
    ev.stopPropagation();
  }

  /* ── Rail tracks ─────────────────────────────────────────────────
   * The rail root (`.turn-ctx`) is absolutely positioned at the TOP of its
   * own turn's box (out of flow so it never inflates the row). That box is
   * short — an input turn is often one line — while the round's reply fills
   * screens below it, and the context must move along with the reading
   * until the next round arrives (2026-09-08 owner report).
   *
   * Each rail root is therefore a TRACK: stretched from its host's top down
   * to the host of the next visible rail in the same lane, or to the end of
   * the transcript. Its card (`.tctx-card`) is `position: sticky` inside it
   * (23-reading-context-rail.css), so the browser does the travel — pinned
   * under the pane's top edge inside its round, pushed out exactly as the
   * next round's card arrives, in one continuous motion, in the same frame
   * as the scroll. The card is bounded by its track and by the pane height
   * published here, so a card with more facts than fit scrolls within itself
   * and its last section is reachable from anywhere in the round.
   *
   * This replaced a follower that translated each card from a scroll
   * listener and sized it to the free track below it: the card trailed the
   * compositor's scroll by a frame or more (worst while a stream kept the
   * main thread busy), and a card taller than the pane hung below its edge,
   * unreachable until the reader scrolled to the round's end (2026-11-01
   * owner report).
   *
   * Assistant turns can also carry context; treating only human turns as
   * boundaries stacks two cards. An input persisted without a context
   * snapshot is not a boundary: the preceding card keeps its seat beside
   * that round instead of leaving the gutter empty.
   *
   * Script measures LAYOUT only. A track's length is a difference of host
   * positions, which scrolling never changes; it changes when content inside
   * or above a round changes size (streaming, disclosures, re-renders, a
   * rail appearing). The pane height changes with the window and composer.
   * Resizes are measured before the frame paints; structure changes take a
   * pass coalesced to the next frame; nothing runs on scroll. */
  /* Matches `@container chatpane (min-width: 1056px)` in 23-reading-context-rail.css. */
  const _RAIL_VISIBLE_MIN_WIDTH_PX = 1056;
  let _railTracksScheduled = false;
  let _railTracksObserved = [];
  let _railTracksRO = null;
  let _railTracksHadVisible = false;
  /* Per-container IntersectionObserver tracking which turns intersect the
   * viewport so only the 1-3 visible rounds (plus the single covering host
   * above the viewport top) receive `data-tctx-in-view="true"` (lifting
   * content-visibility: auto). Every other off-screen turn keeps
   * content-visibility: auto untouched. */
  const _railContainerIO = new WeakMap();
  const _railVisibleTurns = new WeakMap();
  const _railObservedTurns = new WeakSet();
  const _railActiveInViewHosts = new WeakMap();
  /* The length last written per track: a fractional px value does not
   * round-trip through the CSSOM serializer, so compare with the write. */
  const _railTrackLength = new WeakMap();

  function _setRailTrack(rail, length) {
    if (_railTrackLength.get(rail) === length) return;
    _railTrackLength.set(rail, length);
    rail.style.height = length === null ? '' : length + 'px';
  }

  function _syncVisibleRailHosts(cont) {
    const visible = _railVisibleTurns.get(cont);
    const desired = new Set();
    if (visible && visible.size > 0) {
      let firstVisible = null;
      for (const turn of visible) {
        if (!turn.isConnected) {
          visible.delete(turn);
          continue;
        }
        if (turn.dataset?.hasContextRail === 'true') desired.add(turn);
        if (!firstVisible || (firstVisible.compareDocumentPosition(turn) & Node.DOCUMENT_POSITION_PRECEDING)) {
          firstVisible = turn;
        }
      }
      if (firstVisible && firstVisible.dataset?.hasContextRail !== 'true') {
        for (let prev = firstVisible.previousElementSibling; prev; prev = prev.previousElementSibling) {
          if (prev.dataset?.hasContextRail === 'true') {
            desired.add(prev);
            break;
          }
        }
      }
    }
    if (desired.size === 0) {
      // First paint before IntersectionObserver delivers initial entries:
      // keep only the latest railed turn active so the tail rail paints cleanly.
      const railed = cont.querySelectorAll('.message[data-has-context-rail="true"]');
      if (railed.length > 0) desired.add(railed[railed.length - 1]);
    }
    let prevActive = _railActiveInViewHosts.get(cont);
    if (!prevActive) {
      prevActive = new Set();
      _railActiveInViewHosts.set(cont, prevActive);
    }
    let changed = false;
    for (const host of prevActive) {
      if (!desired.has(host)) {
        if (host.isConnected && 'tctxInView' in host.dataset) delete host.dataset.tctxInView;
        prevActive.delete(host);
        changed = true;
      }
    }
    for (const host of desired) {
      if (!prevActive.has(host)) {
        if (host.dataset.tctxInView !== 'true') host.dataset.tctxInView = 'true';
        prevActive.add(host);
        changed = true;
      }
    }
    return changed;
  }

  function _ensureContainerIntersectionObserver(cont) {
    if (typeof IntersectionObserver !== 'function') return null;
    let io = _railContainerIO.get(cont);
    if (!io) {
      const visibleSet = new Set();
      _railVisibleTurns.set(cont, visibleSet);
      io = new IntersectionObserver((entries) => {
        for (let i = 0; i < entries.length; i += 1) {
          const entry = entries[i];
          if (entry.isIntersecting) visibleSet.add(entry.target);
          else visibleSet.delete(entry.target);
        }
        if (_syncVisibleRailHosts(cont)) _scheduleRailTracks();
      }, { root: cont, rootMargin: '120px 0px' });
      _railContainerIO.set(cont, io);
    }
    const turns = cont.querySelectorAll('.conversation-turn');
    for (let i = 0; i < turns.length; i += 1) {
      const turn = turns[i];
      if (!_railObservedTurns.has(turn)) {
        _railObservedTurns.add(turn);
        io.observe(turn);
      }
    }
    return io;
  }

  /* Writes only track lengths, the pane height and paint state, none of
   * which resizes an observed box, so it is safe inside a resize callback.
   * Strict two-phase read-then-write: reading offsetParent / rects / computed
   * style after setting --tctx-pane-h or rail.style.height forces a full-tree
   * style recalc + layout on every container and rail. */
  function _measureRailTracks() {
    const containers = document.querySelectorAll('.chat-container');
    if (!containers.length) {
      _railTracksHadVisible = false;
      return;
    }
    const hasIO = typeof IntersectionObserver === 'function';
    let anyLive = false;
    const plan = [];
    for (const cont of containers) {
      const paneClientH = cont.clientHeight;
      if (paneClientH <= 0) continue;
      const railVisible = cont.clientWidth >= _RAIL_VISIBLE_MIN_WIDTH_PX;
      const nextRailVisible = railVisible ? 'true' : 'false';
      const writeRailVisible = cont.dataset.railVisible !== nextRailVisible;
      const paneHeight = paneClientH + 'px';
      const writePaneH = cont.style.getPropertyValue('--tctx-pane-h') !== paneHeight;
      const hidden = [];
      const live = [];
      if (!railVisible) {
        for (const rail of cont.querySelectorAll('.turn-ctx')) hidden.push(rail);
      } else {
        if (hasIO) {
          _ensureContainerIntersectionObserver(cont);
          _syncVisibleRailHosts(cont);
        }
        for (const rail of cont.querySelectorAll('.turn-ctx')) {
          if (rail.hidden) {
            hidden.push(rail);
            continue;
          }
          const host = rail.parentElement;
          if (hasIO && host && host.dataset?.tctxInView !== 'true') continue;
          if (rail.offsetParent === null) hidden.push(rail);
          else live.push(rail);
        }
      }
      if (live.length) anyLive = true;
      const transcript = live.length ? cont.querySelector('.chat-inner') : null;
      let tracks = null;
      if (live.length && transcript) {
        const contR = cont.getBoundingClientRect();
        /* The last track ends with the transcript's in-flow content, or at the
         * pane's bottom while the transcript is shorter than the pane. Never
         * the scroll height, which a track's own extent could feed. */
        const end = Math.max(transcript.getBoundingClientRect().bottom,
          contR.top + cont.clientTop + paneClientH - cont.scrollTop);
        /* Pre-index the next visible railed sibling per host in one linear pass
         * across all railed hosts in this container so in-view tracks end cleanly
         * at the next railed round even when that next round is still off-screen. */
        const nextHostByHost = new Map();
        const lastHostByLane = new Map();
        for (const rail of cont.querySelectorAll('.turn-ctx')) {
          if (rail.hidden) continue;
          const host = rail.parentElement;
          const lane = host?.parentElement;
          if (!host || !lane) continue;
          const prev = lastHostByLane.get(lane);
          if (prev && prev !== host) nextHostByHost.set(prev, host);
          lastHostByLane.set(lane, host);
        }
        const hostTopCache = new Map();
        /* Every .tctx-card inside one container shares the same padding/border
         * tokens, so read computed insets once per container instead of per rail. */
        let sharedInsets = null;
        tracks = live.map((rail) => {
          const host = rail.parentElement;
          let nextTop = end;
          /* The next visible card, a new round's or a railed assistant's,
           * ends this one. Sibling hosts keep independent lanes from
           * constraining each other. Hidden/empty rails never reserve a
           * boundary. */
          const nextHost = nextHostByHost.get(host);
          if (nextHost) {
            let cachedTop = hostTopCache.get(nextHost);
            if (cachedTop === undefined) {
              cachedTop = nextHost.getBoundingClientRect().top;
              hostTopCache.set(nextHost, cachedTop);
            }
            nextTop = cachedTop;
          }
          const card = rail.querySelector(':scope > .tctx-card');
          let insets = 0;
          if (card) {
            if (sharedInsets === null) {
              const style = getComputedStyle(card);
              sharedInsets = (parseFloat(style.paddingTop) || 0) + (parseFloat(style.paddingBottom) || 0)
                + (parseFloat(style.borderTopWidth) || 0) + (parseFloat(style.borderBottomWidth) || 0);
            }
            insets = sharedInsets;
          }
          /* From the track's own top: its grid placement inside the host may
           * start below the host's border edge, and its top never depends on
           * the length written below. */
          return { rail, insets,
            length: Math.max(0, nextTop - rail.getBoundingClientRect().top) };
        });
      }
      plan.push({ cont, paneHeight, writePaneH, nextRailVisible, writeRailVisible, hidden, tracks });
    }
    _railTracksHadVisible = anyLive;
    for (const item of plan) {
      if (item.writeRailVisible) item.cont.dataset.railVisible = item.nextRailVisible;
      if (item.writePaneH) item.cont.style.setProperty('--tctx-pane-h', item.paneHeight);
      for (const rail of item.hidden) {
        /* Fold mode / empty rail: drop its track so a re-granted rail
         * never resurrects a stale length. toggle(false) leaves an absent
         * class untouched; remove() rewrites the class attribute. */
        _setRailTrack(rail, null);
        rail.classList.toggle('tctx-no-space', false);
      }
      if (!item.tracks) continue;
      for (const { rail, length, insets } of item.tracks) {
        _setRailTrack(rail, length);
        /* A card cannot shrink below its padding, so a shorter track would
         * paint a sliver of it over the next card. Suppress it without
         * display:none/hidden, which would drop this rail from the next pass
         * and prevent recovery when space returns. */
        rail.classList.toggle('tctx-no-space', length <= insets);
      }
    }
  }

  function _railTrackPass() {
    /* Partial-DOM guard: bare-node harnesses and SSR shims stub `document`
     * with only readyState/addEventListener. Bailing here keeps those loads
     * inert without changing the real-browser path (where querySelectorAll
     * always exists). */
    if (typeof document === 'undefined'
        || typeof document.querySelectorAll !== 'function') return;
    runtimeScope.mountBackgroundAgents?.();
    _measureRailTracks();
    _observeRailTrackLayout();
  }

  /* Lengthen the tracks before this frame paints. A stream grows the
   * transcript and follows its end in one frame; a pass a frame later let
   * the last card paint pushed up by that growth, then snap back. A pane
   * resize can also move the agent section between card and fold, which
   * mounts in-flow content and so stays on the coalesced pass. */
  function _onRailTrackResize(entries) {
    const containerResized = entries.some((entry) => entry.target.classList.contains('chat-container'));
    // Short-circuit immediately during streaming growth (.chat-inner resize)
    // when zero visible .turn-ctx rails exist in the viewport.
    if (!containerResized && !_railTracksHadVisible) return;
    _scheduleRailTracks();
  }

  /* chat-inner's box changes with streaming growth and every content resize;
   * the chat container's with the window, sidebar, drawer and composer (the
   * pane height). Track writes never change these observed boxes, so the
   * observer cannot self-feed. Explicit commit notifications
   * (`runtimeScope.scheduleRailTracks`) replace the old subtree MutationObserver
   * on `.chat-container` so streaming tokens never wake a DOM mutation scan. */
  function _observeRailTrackLayout() {
    if (typeof ResizeObserver === 'undefined') return;
    const nodes = [];
    document.querySelectorAll('.chat-container').forEach((c) => {
      nodes.push(c);
      const inner = c.querySelector('.chat-inner');
      if (inner) nodes.push(inner);
      _ensureContainerIntersectionObserver(c);
    });
    const same = nodes.length === _railTracksObserved.length
      && nodes.every((n, i) => n === _railTracksObserved[i]);
    if (same) return;
    if (_railTracksRO) _railTracksRO.disconnect();
    else _railTracksRO = new ResizeObserver(_onRailTrackResize);
    _railTracksObserved = nodes;
    nodes.forEach((n) => _railTracksRO.observe(n));
  }

  function _scheduleRailTracks() {
    if (_railTracksScheduled) return;
    _railTracksScheduled = true;
    if (typeof requestAnimationFrame !== 'function') {
      _railTracksScheduled = false;
      _railTrackPass();
      return;
    }
    requestAnimationFrame(() => {
      _railTracksScheduled = false;
      _railTrackPass();
    });
  }

  /* Fact-card fields on the done frame the reconcile MAY overwrite. Kept as
   * a named list so a test / audit can enumerate what "settles" at done. */
  const _CTX_FACT_FIELDS = ['actualModel', 'actualDepth', 'actualModes'];

  /**
   * Reconcile a captured/persisted turn-ctx snapshot against the done
   * frame's authoritative fact card. Mutates `snap` in place; returns true
   * when anything changed. `fact.actualModel` / `fact.actualDepth` /
   *      `fact.actualModes` are the server-authoritative record of what
   *      the turn actually ran with. When present they OVERWRITE
   *      `snap.model` / `snap.depth` / `snap.modes` verbatim so the note
   *      settles as the truth after a dispatcher fallback or a preset
   *      switched in the pause between send and stream-start. See the
   *      file-header contract at the top for the send-vs-done lifecycle.
   *
   * @param {object} snap — a captured/persisted turn-ctx snapshot (msg._ctx).
   * @param {object} fact — done-event projection; ALL fields optional:
   *   { actualModel?, actualDepth?, actualModes? }
   */
  function reconcileTurnCtxCapsule(snap, fact) {
    if (!snap || typeof snap !== 'object' || !fact || typeof fact !== 'object') return false;
    let modes = Array.isArray(snap.modes) ? snap.modes.slice() : [];
    let changed = false;
    if (typeof fact.actualModel === 'string' && fact.actualModel
        && snap.model !== fact.actualModel) {
      snap.model = fact.actualModel;
      changed = true;
    }
    if (Object.prototype.hasOwnProperty.call(fact, 'actualDepth')) {
      /* The server echoes the depth the turn ran with. Composer turns submit
       * the painted rung, so a 'default' echo means the turn really ran on
       * the destination's default and is shown as such, not as a guess. */
      const _newDepth = typeof fact.actualDepth === 'string' ? fact.actualDepth : '';
      if ((snap.depth || '') !== _newDepth) {
        snap.depth = _newDepth;
        changed = true;
      }
    }
    if (Array.isArray(fact.actualModes)) {
      // Full replacement so a mode that was live at send-time but not
      // actually on the run (or vice versa) reflects truth. Preserve the
      // {label, tone:'mode'} shape the renderer expects, and humanize any
      // legacy raw "Autopilot" label into the active localized product term.
      const autoLabel = (typeof t === 'function') ? t('toolbar.autopilot') : 'Autonomous';
      const localizedAuto = autoLabel && autoLabel !== 'toolbar.autopilot' ? autoLabel : 'Autonomous';
      const _newModes = fact.actualModes
        .filter((m) => m && typeof m.label === 'string' && m.label)
        .map((m) => {
          const raw = m.label.trim();
          const label = /^(?:autopilot|builtin:autopilot)$/i.test(raw) ? localizedAuto : raw;
          return { label, tone: 'mode' };
        });
      const _sameLen = _newModes.length === modes.length;
      const _sameLabels = _sameLen && _newModes.every(
        (m, i) => modes[i] && modes[i].label === m.label);
      if (!_sameLabels) {
        snap.modes = _newModes;
        changed = true;
      }
    }
    return changed;
  }
  reconcileTurnCtxCapsule._FACT_FIELDS = _CTX_FACT_FIELDS;

  /* ═══════════════ Live branch + checklist state ═══════════════
   * The two rows that must move DURING a turn: the workspace git branch
   * (the agent can `git checkout` mid-run) and the checklist (every
   * todo_write rewrites it). Everything else on the card is a frozen
   * send-time snapshot.
   *
   * CONVERSATION SCOPING (2026-09-21 cross-chat leak fix): the live state
   * below belongs to the ACTIVE conversation's IN-FLIGHT turn ONLY. It used
   * to be applied to EVERY `.turn-ctx` on the page and NEVER reset on a
   * conversation switch, so one chat's running checklist/branch bled into
   * every other open conversation — and even overwrote settled turns' own
   * frozen rows. Now each settled rail keeps the rows frozen into its OWN
   * snapshot (rendered by renderTurnCtxNote), and the live patch only
   * rewrites the active conversation's in-flight rail. Switching
   * conversations clears the live state (see activateTurnCtxConversation)
   * so nothing carries across chats. */
  let _liveGit = null;           // { branch, branches:[{path,short,branch}] } | null
  let _liveTodos = [];           // [{content,status},…] from the latest todo_write
  let _liveConvId = null;        // active conversation these live rows belong to
  let _patchScheduled = false;

  function _snapshotLiveState() {
    return { git: _liveGit, todos: _liveTodos.slice() };
  }

  /* Reset / re-bind the live rows to a newly-active conversation. Called on
   * every conversation open / new-chat so a previous chat's running
   * checklist or branch never leaks into this one. The freshly-rendered
   * rails show their own per-turn frozen snapshots; live updates resume on
   * the next git / todo_write event for THIS conversation. */
  function activateTurnCtxConversation(convId) {
    const next = (convId == null) ? null : String(convId);
    if (next === _liveConvId) return;
    _liveConvId = next;
    _liveGit = null;
    _liveTodos = [];
    _scheduleCtxPatch();
    runtimeScope.syncConversationDock?.();
  }

  /* Ingest a project status payload's git fields into the live branch
   * state. Detects a real branch SWITCH and surfaces it (debug toast) so
   * a mid-run `git checkout` is visible even off the rail. Returns true
   * when the primary branch changed. */
  function applyProjectGitState(data) {
    if (!data || typeof data !== 'object') return false;
    const ps = (typeof projectState !== 'undefined') ? projectState : null;
    if (ps) {
      if (typeof data.gitBranch === 'string') ps.gitBranch = data.gitBranch;
      else if (Array.isArray(data.gitBranches) && data.gitBranches.length) {
        ps.gitBranch = data.gitBranches[0].branch || '';
      } else if (Object.prototype.hasOwnProperty.call(data, 'gitBranch')) {
        ps.gitBranch = data.gitBranch;
      }
      if (Array.isArray(data.gitBranches)) ps.gitBranches = data.gitBranches;
    }
    const next = _collectGit();
    const prevBranch = _liveGit && _liveGit.branch;
    const nextBranch = next && next.branch;
    const changed = prevBranch !== nextBranch;
    const sameShape = JSON.stringify(_liveGit) === JSON.stringify(next);
    _liveGit = next;
    if (!sameShape) {
      _scheduleCtxPatch();
      _repaintRailsMissingBranch();
    }
    if (changed && nextBranch) {
      /* A real switch mid-turn: the rail re-renders via the patch above;
       * this log line is the off-rail signal so the change isn't silent
       * when the rail track is folded away. */
      if (typeof debugLog === 'function') {
        debugLog(
          (typeof t === 'function'
            ? t('turnCtx.branchSwitched', { branch: nextBranch })
            : 'Branch → ' + nextBranch),
          'info',
        );
      }
    }
    return changed;
  }

  /* Turns sent BEFORE the workspace's branch was known froze a snapshot with
   * no `git` — an engine restart clears the scoped root registry, so the branch
   * only arrives with the enrichment fetch that follows the saved project
   * path. Their rails were already painted from those snapshots, so ask the
   * authoritative surface to repaint; the render path then falls back to the
   * live branch (`renderTurnCtxNote`) without writing into the frozen record.
   * Only a conversation that actually has a branch-less human turn with
   * workspace roots (a root-less turn shows no branch) triggers the repaint,
   * so this cannot loop. */
  function _repaintRailsMissingBranch() {
    const conv = (typeof getActiveConv === 'function') ? getActiveConv() : null;
    if (!conv || !conv.id) return;
    const read = runtimeScope.ConversationTurnRead;
    if (!read || typeof read.ordered !== 'function') return;
    const missing = (read.ordered(conv) || []).some((turn) => {
      if (!turn || turn.actor !== 'human') return false;
      const snap = _turnCtxSnapshot(turn);
      return !!snap && !snap.git && Array.isArray(snap.roots) && snap.roots.length > 0;
    });
    if (!missing) return;
    if (typeof runtimeScope.requestAuthoritativeConversationRender === 'function') {
      runtimeScope.requestAuthoritativeConversationRender(conv.id);
    }
  }

  /* Ingest a checklist state — from a live todo_write round (results[0]
   * .todos / round.todos), the done frame's todoState, or a persisted
   * turn's todoState. Normalizes to the renderer's {content,status}
   * shape. Re-renders the live rails on change. */
  function updateTurnCtxTodos(raw, opts) {
    const list = Array.isArray(raw) ? raw
      : (raw && Array.isArray(raw.todos) ? raw.todos : null);
    if (!list) return false;
    const next = [];
    for (const item of list) {
      if (!item || typeof item !== 'object') continue;
      const content = String(item.content || '').trim();
      if (!content) continue;
      next.push({
        content: content.slice(0, 240),
        status: (item.status === 'completed' || item.status === 'in_progress'
          || item.status === 'blocked') ? item.status : 'pending',
      });
    }
    const same = next.length === _liveTodos.length
      && next.every((x, i) => _liveTodos[i]
        && _liveTodos[i].content === x.content && _liveTodos[i].status === x.status);
    if (same) return false;
    _liveTodos = next;
    _scheduleCtxPatch();
    return true;
  }

  /* Resolve the turn's context snapshot object. The single wire/projection
   * representation is `projection.contextSnapshot.snapshot` (nested); the
   * legacy flat `projection._ctx` is deleted on rebind and never present on
   * an authoritative turn. Returns the nested snapshot so reads AND writes
   * land where renderTurnCtxNote actually looks (block.value.snapshot). */
  function _turnCtxSnapshot(turn) {
    const proj = turn && turn.projection;
    if (!proj || typeof proj !== 'object') return null;
    const cs = proj.contextSnapshot;
    if (cs && typeof cs === 'object' && cs.snapshot && typeof cs.snapshot === 'object') {
      return cs.snapshot;
    }
    return (proj._ctx && typeof proj._ctx === 'object') ? proj._ctx : null;
  }

  /* Rebuild the branch + checklist rows of the ACTIVE conversation's
   * IN-FLIGHT rail, in place, from the live state — one rAF batch per
   * change burst so a rapid todo_write stream never thrashes layout.
   *
   * SCOPE: the in-flight turn is TRANSIENT (excluded from
   * ConversationTurnRead.ordered()) and renders as the LAST human-input
   * rail in the conversation, so the DOM patch targets that last rail.
   * Settled turns — in this chat and every other — keep the rows frozen
   * into their OWN snapshots, which is what kills the cross-chat leak: a
   * global live state is never broadcast to every rail on the page. The
   * running turn's authoritative contextSnapshot.snapshot is reconciled
   * too, so the authoritative re-render and a mid-turn reload keep the
   * latest branch/list. */
  function _patchLiveCtxRails() {
    _patchScheduled = false;
    if (typeof document === 'undefined'
        || typeof document.querySelectorAll !== 'function') return;
    const live = _snapshotLiveState();
    try {
      const conv = (typeof getActiveConv === 'function') ? getActiveConv() : null;
      /* Ignore live state left over from a different conversation. */
      if (!conv || (_liveConvId !== null && String(conv.id) !== _liveConvId)) return;
      /* The in-flight turn is TRANSIENT (excluded from ConversationTurnRead
       * .ordered()) and is always rendered as the LAST human-input rail in
       * the conversation. Patch that rail's rows in place. Settled turns —
       * in this chat and every other — keep the rows frozen into their OWN
       * snapshots, which is what kills the cross-chat leak.
       *
       * SCOPE the selector to HUMAN turns (.user-msg). Every turn — human
       * AND assistant — carries data-turn-id (conversation-surface.ts sets it
       * unconditionally), and a streaming assistant turn ALSO renders a rail,
       * one that has NO tctx-head / tools / workspace. Selecting the bare
       * `[data-turn-id] > .turn-ctx` last-match landed the patch on that
       * assistant rail during a stream and appended branch+checklist rows
       * into it — the head-less, rows-piled-on-each-other overlap reported
       * 2026-09-23. The live branch/checklist belong ONLY on the in-flight
       * human turn's rail, which always has the full head+tools+workspace. */
      const rails = document.querySelectorAll('.chat-container .user-msg[data-turn-id] > .turn-ctx');
      const rail = rails.length ? rails[rails.length - 1] : null;
      if (rail) {
        const facts = rail.querySelector('[data-conversation-part="turn-context-content"]') || rail;
        /* Each workspace line ends with its root's branch (`root:branch`):
         * rebuild (or remove) that suffix in place. Prefer the live branch
         * (it moves on a mid-turn `git checkout`); fall back to the branch
         * derivable from projectState so a gap in the live state never
         * blanks a branch the workspace is still on. Lines keep snapshot
         * order, so the first is the primary root. */
        const gitForRow = live.git || _collectGit();
        rail.querySelectorAll('[data-tctx-root]').forEach((line, index) => {
          const html = renderTurnContextRootBranchHtml(gitForRow, line.dataset.tctxRoot, index === 0);
          const suffix = line.querySelector('[data-tctx-git]');
          if (suffix) suffix.outerHTML = html;
          else if (html) line.querySelector('.tctx-path-text')?.insertAdjacentHTML('beforeend', html);
        });
        /* Checklist row: rebuild (or remove) in place. */
        const todoRow = rail.querySelector('[data-tctx-todo]');
        const todoHtml = renderTurnContextChecklistRowHtml(live.todos, _railHost);
        if (todoHtml) {
          if (todoRow) todoRow.outerHTML = todoHtml;
          else facts.insertAdjacentHTML('beforeend', todoHtml);
        } else if (todoRow) todoRow.remove();
      }
      /* Reconcile the in-flight turn's persisted snapshot so the authoritative
       * re-render (and a mid-turn reload) keeps the latest branch/list. Find
       * the running assistant turn's parent human turn and write into its
       * contextSnapshot.snapshot — the same object the rail renders from. */
      const read = runtimeScope.ConversationTurnRead;
      if (read && typeof read.ordered === 'function') {
        const turns = read.ordered(conv) || [];
        for (let i = turns.length - 1; i >= 0; i--) {
          const turn = turns[i];
          if (!turn || turn.actor !== 'assistant') continue;
          if (!(turn.status === 'pending' || turn.status === 'running')) break;
          for (let j = i - 1; j >= 0; j--) {
            const ut = turns[j];
            if (!ut || ut.actor !== 'human') break;
            const snap = _turnCtxSnapshot(ut);
            if (snap) {
              if (live.git) snap.git = live.git;
              snap.todos = live.todos.slice();
            }
            break;
          }
          break;
        }
      }
    } catch (_e) { /* best-effort reconcile; settled rails already correct */ }
    runtimeScope.syncConversationDock?.();
  }

  function _scheduleCtxPatch() {
    if (_patchScheduled) return;
    _patchScheduled = true;
    if (typeof requestAnimationFrame !== 'function') {
      _patchLiveCtxRails();
      return;
    }
    requestAnimationFrame(_patchLiveCtxRails);
  }

  runtimeScope.buildTurnCtxSnapshot = buildTurnCtxSnapshot;
  runtimeScope.renderTurnCtxNote = renderTurnCtxNote;
  runtimeScope.reconcileTurnCtxCapsule = reconcileTurnCtxCapsule;
  runtimeScope.applyMcpToolSummary = applyMcpToolSummary;
  runtimeScope.applyProjectGitState = applyProjectGitState;
  runtimeScope.updateTurnCtxTodos = updateTurnCtxTodos;
  runtimeScope.activateTurnCtxConversation = activateTurnCtxConversation;
  runtimeScope.readLiveTurnCtxTodos = () => _liveTodos.slice();
  runtimeScope.scheduleRailTracks = _scheduleRailTracks;

  /* Browser lifecycle: clicks (delegated), one boot pass, and the resize /
   * mutation observers (re)bound by every pass for layout changes. Scrolling
   * runs no script: the sticky card travels on its own. MCP state arrives
   * through existing responses and installs no hook. */
  if (typeof document !== 'undefined') {
    document.addEventListener('click', _onTctxClick);
    _scheduleRailTracks();
  }
})();
/* ===== migrated source: mobile_panels_proxy.js ===== */
/* Demand-loaded proxy for `mobile-panels-runtime.generated.js`.
 * Desktop sessions never download mobile sheet/portal wiring; phones load it
 * on startup or when the viewport crosses into mobile width. */
(function () {
  "use strict";

  let _mobilePanelsPromise = null;
  let _mobilePanelsLoaded = false;

  function _ensureMobilePanelsRuntime() {
    if (_mobilePanelsLoaded) return Promise.resolve();
    if (!_mobilePanelsPromise) {
      const loader = runtimeScope._loadMobilePanelsRuntime;
      if (typeof loader !== "function") {
        return Promise.reject(new Error("Mobile panels runtime loader is unavailable"));
      }
      _mobilePanelsPromise = Promise.resolve(loader()).then(function () {
        _mobilePanelsLoaded = true;
      }, function (err) {
        _mobilePanelsPromise = null;
        throw err;
      });
    }
    return _mobilePanelsPromise;
  }

  runtimeScope.openMobileTimer = function () {
    return _ensureMobilePanelsRuntime().then(function () {
      if (typeof runtimeScope.openMobileTimer === "function" && _mobilePanelsLoaded) {
        return runtimeScope.openMobileTimer();
      }
    });
  };

  runtimeScope.openMobileFlowPicker = async function () {
    await _ensureMobilePanelsRuntime();
    if (typeof runtimeScope.openMobileFlowPicker === "function" && _mobilePanelsLoaded) {
      return runtimeScope.openMobileFlowPicker();
    }
    return false;
  };

  function _isMobileNow() {
    return typeof runtimeScope.isMobileViewport === "function"
      ? runtimeScope.isMobileViewport()
      : (typeof window !== "undefined" && window.innerWidth <= 768);
  }

  if (_isMobileNow()) {
    void _ensureMobilePanelsRuntime().catch(function () {});
  } else if (typeof window !== "undefined" && typeof window.matchMedia === "function") {
    const mq = window.matchMedia("(max-width: 768px)");
    const onChange = function (e) {
      if (!e.matches) return;
      mq.removeEventListener?.("change", onChange);
      void _ensureMobilePanelsRuntime().catch(function () {});
    };
    mq.addEventListener?.("change", onChange);
  }
})();
/* ===== migrated source: core/conversation_invalidation.js ===== */
/* Cross-tab and cross-device invalidation for Conversation Sync v3.
 *
 * Notify, push, and BroadcastChannel frames are wake hints only. They may
 * dispose a deleted conversation or invalidate a coordinator; transcript
 * state is replaced exclusively by the v3 snapshot/event reducer.
 */

let _syncChannel = null;
try {
  _syncChannel = new BroadcastChannel('tofu_conversation_invalidation');
  if (typeof /** @type {any} */ (_syncChannel).unref === 'function') {
    /** @type {any} */ (_syncChannel).unref();
  }
  _syncChannel.onmessage = (event) => {
    if (event.data?.sourceTab !== TAB_ID) _handleCrossTabMsg(event.data || {});
  };
} catch (_error) { /* BroadcastChannel is an optional acceleration. */ }

function _applyRemoteConvDeleted(conversationId) {
  if (!conversationId) return;
  runtimeScope.ConversationTurnStore?.disposeConversation?.(conversationId);
  try {
    if (typeof ConvCache !== 'undefined') ConvCache.remove?.(conversationId);
  }
  catch (_error) { /* cache is best-effort */ }
  const index = conversations.findIndex((item) => item?.id === conversationId);
  if (index < 0) return;
  conversations.splice(index, 1);
  if (activeConvId === conversationId) {
    if (conversations.length > 0) {
      loadConversation(conversations[Math.min(index, conversations.length - 1)].id);
    } else {
      newChat();
    }
  } else {
    renderConversationList();
  }
}

const _BOOT_LOAD_LEASE_MS = 45000;
function _bootLoadHeld() {
  const acquiredAt = Number(runtimeScope._bootLoadInFlight || 0);
  if (!acquiredAt) return false;
  if (Date.now() - acquiredAt <= _BOOT_LOAD_LEASE_MS) return true;
  runtimeScope._bootLoadInFlight = 0;
  return false;
}
function _acquireBootLoad() {
  if (_bootLoadHeld()) return false;
  runtimeScope._bootLoadInFlight = Date.now();
  return true;
}
function _releaseBootLoad() {
  runtimeScope._bootLoadInFlight = 0;
}
runtimeScope._bootLoadInFlight = 0;
runtimeScope._acquireBootLoad = _acquireBootLoad;
runtimeScope._releaseBootLoad = _releaseBootLoad;
runtimeScope._isBootLoadHeld = _bootLoadHeld;

const _conversationCatalogRevisionGate = createConversationCatalogRevisionGate({
  readRevision(conversationId) {
    const conversation = conversations.find((item) => item?.id === conversationId);
    if (!conversation) return null;
    const stateRevision = runtimeScope.ConversationTurnRead
      ?.state?.(conversation)?.conversationRevision;
    const shellRevision = conversation._serverRev;
    return Math.max(
      Number.isSafeInteger(stateRevision) ? stateRevision : -1,
      Number.isSafeInteger(shellRevision) ? shellRevision : -1,
    );
  },
  refreshCatalog: () => loadConversationCatalog(),
  isVisible: () => !_effectiveHidden(),
  warn: (message) => debugLog(`[conversation-catalog] ${message}`, 'warn'),
});
retainedCompositionLifecycle.add(() => _conversationCatalogRevisionGate.destroy());

function _scheduleConvListRefresh(conversationId, revision) {
  _conversationCatalogRevisionGate.schedule(conversationId, revision);
}

function _onConvNotifyPush(rawFrame) {
  const frame = narrowConvCatalogFrame(rawFrame);
  if (!frame) return;
  if (!_frameIsOurs(frame.userId)) return;
  const conversationId = frame.convId;
  if (frame.type === 'conv_deleted') {
    _applyRemoteConvDeleted(conversationId);
    return;
  }
  const conversation = conversations.find((item) => item?.id === conversationId);
  if (conversation) {
    if (Number.isSafeInteger(frame.rev) && frame.rev > 0
        && _conversationCatalogRevisionGate.reached(conversationId, frame.rev)) return;
    runtimeScope.ConversationTurnStore?.invalidateConversation?.(conversationId);
  }
  _scheduleConvListRefresh(conversationId, frame.rev);
}

function _onConversationInvalidation(frame) {
  try {
    const invalidation = decodeConversationInvalidation(frame);
    if (!_frameIsOurs(invalidation.userId)) return;
    runtimeScope.ConversationTurnStore?.invalidateConversation?.(
      invalidation.conversationId,
      invalidation.cursorHint,
    );
    if (!conversations.some((item) =>
      item?.id === invalidation.conversationId)) {
      _scheduleConvListRefresh();
    }
  } catch (error) {
    debugLog(`[conversation-sync] invalid invalidation: ${error?.message || error}`,
             'warn');
  }
}
runtimeScope._onConversationInvalidation = _onConversationInvalidation;

let _foldersRefreshTimer = 0;

// The Android WebView reports visible while backgrounded; fold the shell's
// bridge state in so reconcile/probe cadence suspends in a pocket too.
function _effectiveHidden() {
  return document.visibilityState !== 'visible'
    || runtimeScope.nativeVisibility?.isHidden() === true;
}

function _scheduleFoldersRefresh() {
  clearTimeout(_foldersRefreshTimer);
  _foldersRefreshTimer = setTimeout(() => {
    if (_effectiveHidden() || typeof loadFolders !== 'function') return;
    void Promise.resolve(loadFolders()).catch((error) =>
      debugLog(`[folders] refresh failed: ${error?.message || error}`, 'warn'));
  }, 150);
}

function _onFoldersChangedPush(rawFrame) {
  const frame = narrowFoldersChangedFrame(rawFrame);
  if (!frame) return;
  if (!_frameIsOurs(frame.userId)) return;
  const deletedFolderId = frame.deletedFolderId;

  // Push is an invalidation, including when its debounce joins an older read.
  // The catalog owner refetches after that older delivery rather than admitting it.
  if (typeof invalidateFolderProjection === 'function') invalidateFolderProjection();
  if (deletedFolderId) {
    for (const conversation of conversations) {
      if (conversation?.folderId === deletedFolderId) conversation.folderId = null;
    }
    const folders = typeof getFolders === 'function' ? getFolders() : null;
    if (Array.isArray(folders)) {
      const index = folders.findIndex((folder) => folder?.id === deletedFolderId);
      if (index >= 0) folders.splice(index, 1);
    }
    renderConversationList();
  }
  _scheduleFoldersRefresh();
}
runtimeScope._onFoldersChangedPush = _onFoldersChangedPush;

function _broadcastToTabs(type, extra) {
  if (!_syncChannel) return;
  try {
    _syncChannel.postMessage({ type, sourceTab: TAB_ID, ...(extra || {}) });
  } catch (error) {
    debugLog(`[conversation-sync] broadcast failed: ${error?.message || error}`,
             'warn');
  }
}

function _handleCrossTabMsg(message) {
  if (!message) return;
  if (message.type === 'conv_deleted') {
    _applyRemoteConvDeleted(message.convId);
    return;
  }
  if (message.convId) {
    runtimeScope.ConversationTurnStore?.invalidateConversation?.(message.convId);
  }
  if (message.type === 'conv_saved' || message.type === 'conv_restored') {
    _scheduleConvListRefresh(message.convId, null);
  }
}

function _activeConversationWake() {
  if (!activeConvId) return Promise.resolve(null);
  const conversation = conversations.find((item) => item?.id === activeConvId);
  if (!conversation) return Promise.resolve(null);
  return runtimeScope.ConversationTurnStore?.wakeConversation?.(conversation)
    || Promise.resolve(null);
}

function _revalidateOnResume(trigger) {

  _modelPickerStartup.recover({
    refreshIfLoaded: trigger !== 'visibilitychange' && trigger !== 'periodic',
  });
  const refreshCatalog = _acquireBootLoad();
  const identityRefresh = typeof initCurrentUserId === 'function'
    ? initCurrentUserId() : Promise.resolve(null);
  const identityReady = Promise.resolve(identityRefresh);
  const failed = (error) => debugLog(
    `[conversation-sync] ${trigger} recovery failed: ${error?.message || error}`, 'warn');
  // Current conversation recovery owns no catalog dependency. A slow list or
  // a boot load already in flight must not hold its replay cursor asleep.
  // The coordinator coalesces snapshots and preserves stream retry backoff.
  void identityReady.then(() => _activeConversationWake()).catch(failed);
  runtimeScope.recoverProjectCoordination?.();
  if (refreshCatalog) {
    void identityReady.then(() => loadConversationCatalog())
      .catch(failed).finally(_releaseBootLoad);
  }
  return refreshCatalog;
}
runtimeScope._revalidateOnResume = _revalidateOnResume;

if (runtimeScope.PageWakeCoordinator?.onWake) {
  runtimeScope.PageWakeCoordinator.onWake((ev) => {
    if (_effectiveHidden()) return;
    _revalidateOnResume(ev.reasons.has('online') ? 'online' : 'visibilitychange');
  });
} else {
  document.addEventListener('visibilitychange', () => {
    if (_effectiveHidden()) return;
    _revalidateOnResume('visibilitychange');
  });
  window.addEventListener('online', () => {
    _revalidateOnResume('online');
  });
}

async function _recoverOfflineConversations() {
  const targets = conversations.filter((conversation) =>
    conversation?.id === activeConvId
    || (runtimeScope.ConversationTurnRead?.activeAttemptIds?.(conversation)?.length || 0) > 0
    || ['degraded', 'offline'].includes(
      conversation?._conversationSyncHealth?.state,
    ));
  const result = await runWithConcurrency(
    targets,
    (conversation) =>
      runtimeScope.ConversationTurnStore.wakeConversation(conversation),
    DEFAULT_ASYNC_POOL_CONCURRENCY,
  );
  return result.completed - result.errors.length;
}

const _RECONCILE_MS_PUSH_UP = 300000;
const _RECONCILE_MS_PUSH_DOWN = 25000;
function _reconcileIntervalMs() {
  return typeof pushIsConnected === 'function' && pushIsConnected()
    ? _RECONCILE_MS_PUSH_UP : _RECONCILE_MS_PUSH_DOWN;
}
function _crossDeviceReconcile() {
  if (_effectiveHidden()) return false;
  return _revalidateOnResume('periodic');
}

let _reconcileTimer = 0;
let _reconcileDueAt = 0;
function _scheduleNextReconcile(shortenOnly = false) {
  const base = _reconcileIntervalMs();
  const delay = Math.round(base * (0.8 + Math.random() * 0.4));
  const dueAt = Date.now() + delay;
  if (_reconcileTimer) {
    if (shortenOnly && _reconcileDueAt <= dueAt) return;
    clearTimeout(_reconcileTimer);
  }
  _reconcileDueAt = dueAt;
  _reconcileTimer = setTimeout(() => {
    _reconcileTimer = 0;
    _reconcileDueAt = 0;
    _crossDeviceReconcile();
    _scheduleNextReconcile();
  }, delay);
}
_scheduleNextReconcile();

let _convSyncPushWired = false;
function _wireConvSyncPush() {
  if (_convSyncPushWired || typeof pushSubscribe !== 'function') return;
  _convSyncPushWired = true;
  pushSubscribe('notify', '*', (frame) => {
    if (frame?.type === 'conversation.invalidated') {
      _onConversationInvalidation(frame);
    } else if (frame?.type === 'conv_changed' || frame?.type === 'conv_deleted') {
      _onConvNotifyPush(frame);
    } else if (frame?.type === 'folders_changed') {
      _onFoldersChangedPush(frame);
    }
  });
  if (typeof pushOnReconnect === 'function') {
    pushOnReconnect(() => _revalidateOnResume('push-reconnect'));
  }
  if (typeof pushOnLatency === 'function') {
    pushOnLatency((reading) => {
      if (reading?.connected === false) _scheduleNextReconcile(true);
    });
  }
}
runtimeScope._wireConvSyncPush = _wireConvSyncPush;
/* ===== migrated source: execution-interactions.js ===== */
/* Responsibility: lightweight coding-task interaction presenters.
   Entries: write approvals, subprocess stdin, and apply-code confirmation.
   Dependencies: retained conversation/project state, Api.project/chat, dialogs.
   This section stays retained so common coding actions never load Project UI. */
let _pendingWriteApprovals = new Map();

async function resolveWriteApproval(approvalId, approved) {
  try {
    const data = await Api.project.writeApproval(approvalId, approved);
    if (!data || data.error) {
      debugLog("Approval failed: " + ((data && data.error) || "Unknown"), "warn");
      return;
    }
    debugLog(
      `Write ${approved ? "approved" : "rejected"}: ${approvalId.slice(0, 16)}`,
      approved ? "success" : "warn",
    );
  } catch (e) {
    debugLog("Approval error: " + e.message, "error");
  }
}

async function rejectAndDisableTool(approvalId, toolName) {
  const cleanTool = String(toolName || '').trim();
  await resolveWriteApproval(approvalId, false);
  if (cleanTool && typeof runtimeScope.setConversationToolDisabled === 'function') {
    runtimeScope.setConversationToolDisabled(cleanTool, true);
  }
}

// ══════════════════════════════════════════════════════
//  Interactive Stdin — subprocess waiting for keyboard input
// ══════════════════════════════════════════════════════

async function submitStdinInput(stdinId, inputText) {
  if (!stdinId) return;
  try {
    const conv = (typeof getActiveConv === 'function') ? getActiveConv() : null;
    const data = await Api.chat.stdinResponse(stdinId, inputText, false,
                                              conv && conv.id);
    if (!data || data.error) {
      debugLog("Stdin submit failed: " + ((data && data.error) || "Unknown"), "warn");
      if (typeof showToast === 'function')
        showToast("", "Stdin Error", (data && data.error) || "Failed to send input", 5000);
      return;
    }
    debugLog(`Stdin input sent: ${stdinId}`, "success");
  } catch (e) {
    debugLog("Stdin error: " + e.message, "error");
    if (typeof showToast === 'function')
      showToast("", "Stdin Error", e.message, 5000);
  }
}

async function submitStdinEof(stdinId) {
  // Send EOF flag to signal stdin close
  if (!stdinId) return;
  try {
    const conv = (typeof getActiveConv === 'function') ? getActiveConv() : null;
    const data = await Api.chat.stdinResponse(stdinId, "", true,
                                              conv && conv.id);
    if (!data || data.error) {
      debugLog("Stdin EOF failed: " + ((data && data.error) || "Unknown"), "warn");
      return;
    }
    debugLog(`Stdin EOF sent: ${stdinId}`, "success");
  } catch (e) {
    debugLog("Stdin EOF error: " + e.message, "error");
  }
}

// ══════════════════════════════════════════════════════
//  Apply Code to File
// ══════════════════════════════════════════════════════

let _applyPendingCode = "";

function openApplyModal(btn) {
  if (!projectState?.active) {
    debugLog("No project set — cannot apply code", "warn");
    return;
  }
  var pre = btn && typeof btn.closest === "function" ? btn.closest("pre") : null;
  if (!pre) return;
  var code = pre.querySelector("code");
  if (!code) return;
  _applyPendingCode = code.textContent || "";

  if (typeof runtimeScope !== "undefined" && typeof runtimeScope._ensureApplyCodeDialog === "function") {
    runtimeScope._ensureApplyCodeDialog(closeApplyModal);
  }
  var detectedPath = _detectFilePath(pre, code);
  var pathInput = document.getElementById("applyFilePath");
  if (pathInput) pathInput.value = detectedPath || "";

  var lines = _applyPendingCode.split("\n");
  var preview =
    lines.length > 20
      ? lines.slice(0, 10).join("\n") +
        "\n  … (" +
        (lines.length - 20) +
        " more lines) …\n" +
        lines.slice(-10).join("\n")
      : _applyPendingCode;
  var previewEl = document.getElementById("applyPreview");
  if (previewEl) {
    previewEl.innerHTML =
      '<div style="font-size:11px;color:var(--text-tertiary);margin-bottom:4px">' +
      lines.length +
      " lines · " +
      _applyPendingCode.length.toLocaleString() +
      " chars</div>" +
      '<pre style="max-height:300px;overflow:auto;font-size:12px;padding:8px;background:var(--bg-primary);border-radius:6px;margin:0"><code>' +
      escapeHtml(preview) +
      "</code></pre>";
  }

  var statusEl = document.getElementById("applyStatus");
  if (statusEl) statusEl.innerHTML = "";
  var confirmBtn = document.getElementById("applyConfirmBtn");
  if (confirmBtn) {
    confirmBtn.disabled = false;
    confirmBtn.textContent = typeof t === "function" ? t("applyCode.writeBtn") : "Write File";
  }
  if (typeof runtimeScope !== "undefined" && typeof runtimeScope._openApplyCodeDialog === "function") {
    runtimeScope._openApplyCodeDialog(closeApplyModal);
  } else {
    var modalEl = document.getElementById("applyModal");
    if (modalEl) modalEl.classList.add("open");
  }
  setTimeout(function () {
    document.getElementById("applyFilePath")?.focus();
  }, 100);
}

function closeApplyModal() {
  if (typeof runtimeScope !== "undefined" && typeof runtimeScope._closeApplyCodeDialog === "function") {
    runtimeScope._closeApplyCodeDialog();
  } else {
    document.getElementById("applyModal")?.classList.remove("open");
  }
  _applyPendingCode = "";
}

function _detectFilePath(preEl, codeEl) {
  var firstLine = (codeEl.textContent || "").split("\n")[0] || "";
  var fileCommentMatch = firstLine.match(
    /^(?:#|\/\/|\/\*|<!--)\s*(?:file|path|filename):\s*(.+?)(?:\s*(?:\*\/|-->))?$/i,
  );
  if (fileCommentMatch) return fileCommentMatch[1].trim();
  var node = preEl.previousElementSibling;
  for (var i = 0; i < 3 && node; i++) {
    var text = node.textContent || "";
    var pathMatch = text.match(/`([^`]+\.\w{1,10})`\s*[:：]?\s*$/);
    if (
      pathMatch &&
      (pathMatch[1].indexOf("/") >= 0 || pathMatch[1].indexOf(".") >= 0)
    ) {
      return pathMatch[1];
    }
    var fileMatch = text.match(
      /(?:file|文件)[：:]\s*[`"']?([^\s`"']+\.\w{1,10})/i,
    );
    if (fileMatch) return fileMatch[1];
    node = node.previousElementSibling;
  }
  return "";
}

async function confirmApplyCode() {
  var pathEl = document.getElementById("applyFilePath");
  var statusEl = document.getElementById("applyStatus");
  var path = (pathEl && pathEl.value ? pathEl.value : "").trim();
  if (!path) {
    if (statusEl) {
      var reqMsg = typeof t === "function" ? t("applyCode.pathRequired") : "Please enter a file path";
      statusEl.innerHTML =
        '<div style="color:var(--error-text);font-size:12px;margin-top:8px">' + escapeHtml(reqMsg) + '</div>';
    }
    return;
  }
  if (!_applyPendingCode) return;

  var btn = document.getElementById("applyConfirmBtn");
  if (btn) {
    btn.disabled = true;
    btn.textContent = typeof t === "function" ? t("applyCode.writing") : "Writing…";
  }
  if (statusEl) statusEl.innerHTML = "";

  try {
    var data = await Api.project.write(path, _applyPendingCode);
    if (data && data.ok) {
      var action = data.created ? "Created" : "Updated";
      if (statusEl) {
        statusEl.innerHTML =
          '<div style="color:#34d399;font-size:12px;margin-top:8px">' +
          action +
          ": " +
          escapeHtml(data.path) +
          " (" +
          data.lines +
          " lines)</div>";
      }
      debugLog(
        "Applied code to " +
          data.path +
          " (" +
          data.lines +
          " lines, " +
          (data.created ? "created" : "updated") +
          ")",
        "success",
      );
      setTimeout(function () {
        closeApplyModal();
      }, 1200);
    } else {
      throw new Error((data && data.error) || "Write failed");
    }
  } catch (e) {
    if (statusEl) {
      statusEl.innerHTML =
        '<div style="color:var(--error-text);font-size:12px;margin-top:8px">' +
        escapeHtml(e.message) +
        "</div>";
    }
    if (btn) {
      btn.disabled = false;
      btn.textContent = typeof t === "function" ? t("applyCode.writeBtn") : "Write File";
    }
  }
}
// Lazy saved-Flow catalogue facade: instantiates the real catalog only when
// the Flow menu opens or Studio refreshes flows.
let _orchestrationFlowCatalogImpl = null;
function _ensureOrchestrationFlowCatalogImpl() {
  if (_orchestrationFlowCatalogImpl) return Promise.resolve(_orchestrationFlowCatalogImpl);
  return _ensureOrchestrationFlowPicker().then((bundle) => {
    if (!_orchestrationFlowCatalogImpl) {
      _orchestrationFlowCatalogImpl = bundle.createOrchestrationFlowCatalog({
        api: bundle.resolveOrchestrationApiClient,
        onError: (error) => {
          console.warn('[Flow catalog] list failed:', error?.message ?? error);
        },
        onChange: (items) => {
          if (typeof _reconcileActiveFlowCatalog === 'function') {
            _reconcileActiveFlowCatalog(items);
          }
          if (typeof _syncActiveFlowLabel === 'function') _syncActiveFlowLabel();
        },
        onObserverError: (error) => {
          console.error('[Flow catalog] change observer failed:', error);
        },
      });
    }
    return _orchestrationFlowCatalogImpl;
  });
}
const _orchestrationFlowCatalog = Object.freeze({
  load: () => _ensureOrchestrationFlowCatalogImpl().then((c) => c.load()),
  refresh: () => _ensureOrchestrationFlowCatalogImpl().then((c) => c.refresh()),
  snapshot: () => (_orchestrationFlowCatalogImpl ? _orchestrationFlowCatalogImpl.snapshot() : []),
  status: () => (_orchestrationFlowCatalogImpl
    ? _orchestrationFlowCatalogImpl.status()
    : Object.freeze({ state: 'idle', hasSnapshot: false, failure: null })),
  invalidate: () => (_orchestrationFlowCatalogImpl ? _orchestrationFlowCatalogImpl.invalidate() : 0),
});

function _commitFeatureFlags(nextFlags) {
  if (_featureFlags && typeof _featureFlags === 'object'
      && nextFlags && typeof nextFlags === 'object'
      && nextFlags !== _featureFlags) {
    for (const k of Object.keys(_featureFlags)) {
      if (!Object.prototype.hasOwnProperty.call(nextFlags, k)) delete _featureFlags[k];
    }
    Object.assign(_featureFlags, nextFlags);
  } else {
    _featureFlags = nextFlags;
  }
  runtimeScope._applyDebugModeVisibility?.();
  runtimeScope._applyTradingVisibility?.();
  if (typeof renderConversationList === 'function') renderConversationList();
  if (typeof getActiveConv === 'function') {
    const conversation = getActiveConv();
    if (conversation) runtimeScope.requestAuthoritativeConversationRender(
      conversation.id, { forceScroll: false },
    );
  }
}

const _featureFlagsLoader = createFeatureFlagsLoader({
  current: () => _featureFlags,
  commit: _commitFeatureFlags,
  request: () => Api.request('/api/v4/features', { parse: 'response' }),
  onError: (error) => console.warn('[features] flags unavailable', error),
});

export const loadFeatureFlags = _featureFlagsLoader.load;

// BEGIN GENERATED RUNTIME ACTIONS — scripts/update_runtime_actions.mjs
const runtimeActions = Object.freeze({
  _cmdBackgroundClick,
  _cmdBodyToggle,
  _cmdInterruptClick,
  _cmdOutputOpenToggle,
  _downloadGenImage,
  _mobileCompactNow,
  _openExternalAsset,
  _openImageFullscreen,
  _recoverOfflineConversations,
  _safeClipboardWrite,
  _swarmCopyAgentId,
  _swarmToggleClass,
  _timerInstructionToggle,
  _timerPollToggle,
  _timerWatcherToggle,
  _toggleConvGroup,
  cancelAutopilotMarker,
  clearProject,
  closeApplyModal,
  closeChatModeMenu,
  closeMobileSheet,
  closePreview,
  closeSidebarSearch,
  confirmApplyCode,
  copyCode,
  copyTableMarkdown,
  cycleSearchMode,
  handleAgentModeMenuTriggerKey,
  handleFileUpload,
  handleKeyDown,
  loadConversation,
  newChat,
  openApplyModal,
  openOrchestrationFromAgentMode,
  openVideoUrl,
  previewPendingImage,
  previewPendingPdfText,
  rejectAndDisableTool,
  removeImage,
  removePdfText,
  removeVideo,
  resolvePreference,
  resolveWriteApproval,
  scrollChatToBottom,
  selectBatchChoice,
  selectTheme,
  sendMessage,
  setAgentMode,
  setChatMode,
  submitBatchAnswers,
  submitHumanGuidanceChoice,
  submitHumanGuidanceFreeText,
  submitStdinEof,
  submitStdinInput,
  toggleAgentModeMenu,
  toggleAutoApply,
  toggleAutoTranslate,
  toggleChatModeMenu,
  toggleCodeBlock,
  toggleConversationToolDisabled,
  toggleHumanGuidance,
  toggleImageGenTool,
  toggleMobileSheet,
  togglePresetDropdown,
  toggleSidebar,
  toggleSidebarSearch,
  toggleSubmenu,
  undoContextChange,
  updateMobileSheet,
  updateSubmenuCounts,
});
// END GENERATED RUNTIME ACTIONS

// Stable mutable port for the demand-loaded image owner. The feature registry
// caches module-owned overrides, so individual mutable values must not be
// written through that proxy: this object keeps every read live against the
// retained conversation/composer authority across navigation and resets.
const ImageGenerationComposerState = Object.freeze({
  get activeConversationId() { return activeConvId; },
  set activeConversationId(value) {
    activeConvId = value == null ? null : String(value);
  },
  get conversations() { return conversations; },
  get pendingImages() { return pendingImages; },
  set pendingImages(value) {
    if (Array.isArray(value)) pendingImages.splice(0, pendingImages.length, ...value);
  },
  get imageGenMode() { return imageGenMode; },
  get planMode() { return planMode; },
  get delegateMode() { return delegateMode; },
  get autopilotEnabled() { return autopilotEnabled; },
  get activeFlow() { return activeFlow; },
  get selectedModel() { return _igSelectedModel; },
  set selectedModel(value) { _igSelectedModel = String(value || ''); },
  get selectedProviderId() { return _igSelectedProviderId; },
  set selectedProviderId(value) { _igSelectedProviderId = String(value || ''); },
  get selectedAspect() { return _igSelectedAspect; },
  set selectedAspect(value) { _igSelectedAspect = String(value || '1:1'); },
  get selectedResolution() { return _igSelectedResolution; },
  set selectedResolution(value) {
    _igSelectedResolution = String(value || '1K');
  },
  get selectedCount() { return _igSelectedCount; },
  set selectedCount(value) {
    _igSelectedCount = Math.max(1, Number(value) || 1);
  },
  get hiddenModels() { return _hiddenIgModels; },
});

// Project presentation loads long after boot but must always observe the
// current conversation and authoritative project object. A frozen live port
// avoids feature-registry override snapshots while keeping mutation funnels in
// the retained state owner.
const ProjectPresentationShellState = Object.freeze({

  beginProjectMutation() { return _conversationProjectController.beginMutation(); },
  captureProjectStatus,
  get activeConversationId() { return activeConvId; },
  set activeConversationId(value) {
    activeConvId = value == null ? null : String(value);
  },
  get conversations() { return conversations; },
  get projectState() { return projectState; },
  set projectState(value) {
    if (value && typeof value === 'object') {
      if (projectState && typeof projectState === 'object' && value !== projectState) {
        for (const k of Object.keys(projectState)) {
          if (!Object.prototype.hasOwnProperty.call(value, k)) delete projectState[k];
        }
        Object.assign(projectState, value);
      } else {
        projectState = value;
      }
    }
  },
  get sessionStorage() {
    try { return globalThis.sessionStorage || null; }
    catch (_error) { return null; }
  },
});

Object.assign(runtimeScope, {
  // Lazy retained feature runtimes declare and validate every lexical service
  // they consume. Keep this list explicit: a moved section must not fall back
  // to an accidental window binding that can disappear under ESM evaluation.
  Api: runtimeScope.Api,
  BASE_PATH,
  ConvCache,
  Icon,
  IconDot,
  CompactionHistoryState,
  ImageGenerationComposerState,
  DebugShellState,
  ProjectPresentationShellState,
  _applyProjectData,
  _buildSwarmPanelHTML,
  _callTranslateAPI,
  _isAlreadyInTarget,
  _recoverSwarmAgents,
  _registerCompositionCleanup: (fn) => retainedCompositionLifecycle.add(fn),
  _resolveInjectionMediaUrl,
  _riTaskIdForRound,
  _SW_RECONCILE_FAST_MS,
  _swDemandReconciliation,
  _swarmPresentationRoundKey,
  _tpInlineMd,
  _uiTranslateTarget,
  _wuScanSoon,
  closeMobileSheet,
  convAutoTranslate,
  convFullIdById,
  convTitleById,
  getConvById,
  getToolRoundsFromMsg,
  isBranchModeActive,
  loadLazyFeature,
  openOrchestrationFromAgentMode,
  refreshBackgroundConversationStatuses,
  updateMobileSheet,
  _applyBrowserUI,
  _applyCodeExecUI,
  _applyFetchEnabledUI,
  _applyFlowUI,
  _agentInteractionChangeBlocked,
  _applyModelUI,
  _applySearchModeUI,
  _brandSvg,
  _compareModelIds,
  _compareModelsByDisplayName,
  _detectBrand,
  _getConvProjectPath,
  _getCurrentTheme,
  _findRenderedNativeTurnNode,
  _loadServerConfigAndPopulate,
  _refreshServerConfigAfterSave,
  _adoptModelRoutingResponse,
  _modelBrand,
  _modelRoutingDropdownModels,
  _modelShortName,
  _mirrorRailGeometry,
  _providerDisplayName,
  convIsBusy,
  resolveTurnServingRoute,
  presentTurnReasoningMapping,
  presentTurnExecutionTiming,
  readProjectState: () => projectState,
  readMemoryEnabled: () => (typeof memoryEnabled !== 'undefined' && Boolean(memoryEnabled)),
  cinemaDirectorController: _cinemaDirectorController,
  _orchestrationFlowCatalog,
  _paperModelPickerState,
  _populateModelDropdown,
  selectModel,
  selectModelRoute,
  _sortModelEntriesByDisplayName,
  _sortModelsByDisplayName,
  _sortedBrandKeys,
  _saveConvProjectPath,
  _safeClipboardWrite,
  _updateProjectUI,
  _warnModelCapsMissing,
  _setHiddenIgModels: (value) => {
    if (value instanceof Set) _hiddenIgModels = value;
  },
  _setHiddenModels: (value) => {
    if (value instanceof Set) _hiddenModels = value;
  },
  _setModelPricingCache: (value) => {
    if (value && typeof value === 'object') _modelPricingCache = value;
  },
  // Native feature owners reach retained composer settings only through this
  // injected service table. The feature must not recreate settings capture or
  // call a compatibility endpoint of its own.
  _applyImageGenUI,
  _applyMemoryUI,
  _buildConvItemHTML,
  _buildConvSettings,
  _CONV_WINDOW_PAGE,
  _CONV_WINDOW_PREFETCH_PX,
  _conversationDisplayTitle,
  _convStatusFlags,
  _costCtxByTurnId,
  _CP_WARN_SVG,
  _hasProjectComposerDraft,
  _projectConversationNavigation,
  _promptRenameFolder,
  _scheduleReflow,
  _swapActiveConvItem,
  _waitForImageProcessing,
  areFoldersLoaded,
  getFolders,
  mergeConversationCatalogRows,
  openCoordinatorTaskHistory,
  openProjectCoordinationWorkspace,
  brandLogoImgAttrs,
  calcCostCny,
  captureActiveConversationSettings,
  composerTranslationStatus,
  config,
  buildTurnNav,
  debugLog,
  distillFallbackDetail,
  errorEnvelopeKind,
  errorEnvelopeMessage,
  fallbackCauseParts,
  fallbackKindLabel,
  formatCny,
  generateId,
  getActiveConv,
  getActiveFolderId,
  getCompactionHistory,
  isErrorEnvelope,
  loadProjectStatus,
  loadConversation,
  loadCompactionHistory,
  newChat,
  normalizeErrorEnvelope,
  normalizeTokenUsage,
  onProjectAttached,
  onProjectCleared,
  openImagePreview,
  openTextPreview,
  pendingImages,
  pendingPdfTexts,
  pendingVideos,
  prefersReducedMotion,
  pushOnReconnect,
  pushSubscribe,
  pushUnsubscribe,
  TRANSLATION_CLAIMS,
  reconcileConversationCatalogMetadata,
  refreshInputSendHint,
  renderConversationList,
  renderImagePreviews,
  renderMarkdown,
  renderSegmentTimelineHTML,
  renderToolRoundsHTML,
  scrollToBottom,
  setActiveFlow,
  showAlert,
  showChoice,
  showConfirm,
  showPrompt,
  apiUrl,
  showToast,
  updateSendButton,
  renderErrorEnvelope,
  // The per-message Export button (data-tofu-action=
  // "ExportImages.exportMessageWithPreview(...)") resolves its receiver
  // through runtimeScope — module-private here, so an unpublished name made
  // every export click a refused no-op.
  ExportImages,
});

// Lazy feature runtimes must observe current navigation/project authority,
// not a value captured when their chunk first evaluated. These accessors keep
// mutable shell state private while providing a live, declared read seam.
Object.defineProperties(runtimeScope, {
  activeConvId: {
    configurable: false,
    enumerable: false,
    get: () => activeConvId,
    set: (value) => { activeConvId = value == null ? null : String(value); },
  },
  activeFlow: {
    configurable: false,
    enumerable: false,
    get: () => activeFlow,
    set: (value) => { activeFlow = value == null ? '' : String(value); },
  },
  conversations: {
    configurable: false,
    enumerable: false,
    get: () => conversations,
    set: (value) => { if (Array.isArray(value)) conversations = value; },
  },
  _featureFlags: {
    configurable: false,
    enumerable: false,
    get: () => _featureFlags,
    set: (value) => {
      if (value && typeof value === 'object') {
        if (_featureFlags && typeof _featureFlags === 'object' && value !== _featureFlags) {
          for (const k of Object.keys(_featureFlags)) {
            if (!Object.prototype.hasOwnProperty.call(value, k)) delete _featureFlags[k];
          }
          Object.assign(_featureFlags, value);
        } else {
          _featureFlags = value;
        }
      }
    },
  },
  _hiddenIgModels: {
    configurable: false,
    enumerable: false,
    get: () => _hiddenIgModels,
  },
  _hiddenModels: {
    configurable: false,
    enumerable: false,
    get: () => _hiddenModels,
  },
  _modelPricingCache: {
    configurable: false,
    enumerable: false,
    get: () => _modelPricingCache,
  },
  _registeredModels: {
    configurable: false,
    enumerable: false,
    get: () => _registeredModels,
    set: (value) => { if (Array.isArray(value)) _registeredModels = value; },
  },
  projectState: {
    configurable: false,
    enumerable: false,
    get: () => projectState,
    set: (value) => {
      if (value && typeof value === 'object') {
        if (projectState && typeof projectState === 'object' && value !== projectState) {
          for (const k of Object.keys(projectState)) {
            if (!Object.prototype.hasOwnProperty.call(value, k)) delete projectState[k];
          }
          Object.assign(projectState, value);
        } else {
          projectState = value;
        }
      }
    },
  },
});

export function resolveRuntimeAction(name) {
  const candidate = runtimeActions[name] || runtimeScope[name];
  return typeof candidate === 'function' ? candidate : undefined;
}

export function getRuntimeService(name) {
  // Retained application functions live in the generated action table, while
  // typed feature owners and mutable state live in runtimeScope. Feature
  // modules need both through one private read port during the migration.
  return runtimeScope[name] ?? runtimeActions[name];
}

export function setRuntimeService(name, value) {
  runtimeScope[name] = value;
  /** @type {Record<string, unknown>} */ (globalThis)[name] = value;
}

/* Retained vanilla call sites still reach cross-module functions by bare
 * identifier (`typeof X === "function"` guards + direct calls) — names that
 * only resolved in the classic-script era, when every module wrote to
 * window. In this ESM module runtimeScope members are module-private, so an
 * unpublished name silently fails its guard: the 2026-08-14 turn-ctx
 * disappearance (rail + fold + snapshot capture + done-reconcile all dead,
 * zero console output) was exactly this seam. Publish every runtimeScope
 * member once here, after all sections have evaluated; browser/node
 * built-ins win (`in` skip). setRuntimeService() re-publishes so late
 * feature-owner registrations keep the invariant. Section-based jsdom
 * tests are structurally blind to this seam (packages/tofu-server/tests
 * rebinds runtimeScope to window in the test view) — the honest check is
 * the real-bundle suite: frontend/src. */
const _globalPublishTarget = /** @type {Record<string, unknown>} */ (globalThis);
/* Mutable state used by retained classic-script probes/tests must stay live
 * across the ESM boundary.  Publishing a getter's current value would leave
 * `window.conversations` stale after the module replaces the array, and a
 * plain `activeConvId` value would not feed assignments back into this
 * module. */
if (!("conversations" in _globalPublishTarget)) {
  try {
    Object.defineProperty(_globalPublishTarget, "conversations", {
      configurable: true,
      get: () => conversations,
      set: (value) => { if (Array.isArray(value)) conversations = value; },
    });
  } catch (_err) {
    console.warn('[runtimeState] conversations bridge skipped', _err);
  }
}
if (!("activeConvId" in _globalPublishTarget)) {
  try {
    Object.defineProperty(_globalPublishTarget, "activeConvId", {
      configurable: true,
      get: () => activeConvId,
      set: (value) => { activeConvId = value == null ? null : String(value); },
    });
  } catch (_err) {
    console.warn('[runtimeState] activeConvId bridge skipped', _err);
  }
}
for (const [_name, _fn] of [
  ["_resumePendingTranslations", _resumePendingTranslations],
]) {
  if (typeof _globalPublishTarget[_name] === "function") continue;
  try { _globalPublishTarget[_name] = _fn; }
  catch (_err) { console.warn('[runtimeState] ' + _name + ' bridge skipped', _err); }
}
for (const _name of Object.keys(runtimeScope)) {
  if (_name in _globalPublishTarget) continue;
  try {
    _globalPublishTarget[_name] = runtimeScope[_name];
  } catch (_err) {
    // A poisoned accessor on ONE key must not take down app boot —
    // warn loudly and keep publishing the rest.
    console.warn('[runtimeScope] publish skipped for ' + _name, _err);
  }
}
/* The generated action table is the public surface used by legacy inline
 * handlers and by the boot readiness probe (`typeof sendMessage`). It is not
 * part of runtimeScope, so publishing only the scope leaves those names
 * module-private under the ESM bundle. Publish actions when the global slot is
 * absent or merely an undefined placeholder, while preserving real browser
 * built-ins. */
for (const _name of Object.keys(runtimeActions)) {
  if (typeof _globalPublishTarget[_name] === 'function') continue;
  try {
    _globalPublishTarget[_name] = runtimeActions[_name];
  } catch (_err) {
    console.warn('[runtimeActions] publish skipped for ' + _name, _err);
  }
}
