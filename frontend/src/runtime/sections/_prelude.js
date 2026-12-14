// @ts-check

// Temporary selection/composer port; remove with retained popup composition.
import { createSelectionPopup, renderReplyQuotePreviews } from '../selection-popup';
import { createSelectionBranch } from '../selection-branch';



// Temporary toolbar seam; delete with retained model action composition.
import { createModelPicker, projectExternalRuntimeCatalog, projectModelPickerCatalog } from '../application-shell/model-picker';

// Temporary boot seam; remove when retained application initialization migrates.
import { installApplicationInteractions, installViewportHeightGuard } from '../application-shell/interactions';

// Lazy-loaded receipt/card presenters (zero first-paint cost until such a tool round renders).
const loadChecklistCardModule = () => loadLazyFeature(
  'checklistCard', () => import('../conversation/ui/checklist-card'));
const loadTimerCardModule = () => loadLazyFeature(
  'timerCard', () => Promise.all([
    import('../conversation/ui/timer-card'),
    import('../conversation/ui/timer-card/interactions'),
  ]).then(([card, interactions]) => ({ ...card, ...interactions })));
const loadProjectReceiptModule = () => loadLazyFeature(
  'projectReceipt', () => import('../conversation/ui/project-receipt'));
const loadMotionCardModule = () => loadLazyFeature(
  'motionCard', () => import('../conversation/ui/motion-card'));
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

import { inspectorReference } from '../features/inspector-evidence';

import { isContextInjectionNote, contextNoteDisplayKind, sameContextNoteScope } from '../conversation/presentation/context-note-grouping';
import { contextNoteFacet, contextNoteTextRuns } from '../conversation/presentation/context-note-presentation';

// Temporary lexical port; remove with the retained finish-info renderer.
import { normalizeTokenUsage } from '../token-usage';
import { createPaperPreviewChanges } from '../features/paper/preview-changes';
import { featureRegistry } from '../feature-registry';
/* Generated once during the classic-to-ESM migration. Vite owns this module. */
import { _applyI18n, _i18nLang, _onLanguageChange, setLanguage, t } from '../i18n';
import { iconHtml, statusDotIconHtml } from '../icons';
import { escapeHtml, raw, safeHtml } from '../html-safety';
import { createDialogServices } from '../lazy-dialog-controller';
import { offerFeatureLoadRecovery } from '../core/feature-load-recovery';
import { createComposerOptionsSheet } from '../composer-options-sheet';

// Temporary lexical bridge; remove when the sidebar presentation migrates to TypeScript.
import { createBackgroundActivityController } from '../background-activity-controller';

import { createAgentSidebarDock, backgroundAgentContextHost } from '../agent-sidebar-dock';

import { agentDockProjection } from '../agent-sidebar-dock-projection';

import { swarmMessagesProjection } from '../conversation/presentation/swarm-messages-projection';
import { createBackgroundActivityEvidenceObserver } from '../conversation/presentation/background-command-completion';
import { createSidebarSearchController } from '../sidebar-search-controller';
import { createBackendAvailabilityMonitor } from '../backend-availability-monitor';
import { createNetworkIndicator } from '../network-indicator';
import { createAvailabilityHealthProbeCoordinator } from '../availability-health-probe';
import { createFeatureFlagsLoader } from '../core/feature-flags-loader';
import { createModelPickerStartup } from '../features/model-catalog/model-picker-startup';
// Temporary voice boot/action ports; remove with retained application composition.
import { initVoiceInput, toggleVoiceInput, destroyVoiceInput } from '../features/voice-input';
import { audioCapabilities } from '../features/voice/audio-capabilities';
import { createImageViewerActionsController } from '../image-viewer-actions';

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
import { createCompactionHistoryState } from '../core/compaction-history-state';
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
import { createCookieCaptureConsentController } from '../core/cookie-capture-consent';
import { createBuildWatchController } from '../core/build-watch-controller';
import { toast as showUiToast } from '../ui';
import {
  NATIVE_BRIDGE_POLICY,
  createNativeVisibility,
} from '../core/native-bridge';
import { clientLogFlushBaseDelayMs, createClientLogFlushScheduler } from '../core/client-log-flush-scheduler';
import { responsivenessContext, startBrowserResponsivenessMonitor } from '../core/browser-responsiveness-monitor';
import {
  crashContext, crashEnvironment, freezeEvidenceFromReport, installPageCrashInputs,
  newPageInstanceId, startPageCrashJournal,
} from '../core/page-crash-journal';
import { browserSessionId } from '../core/page-crash-origin';
import { createBrowserInteractionContext } from '../core/browser-interaction-context';
import { createDebugRuntimeOwner } from '../core/debug-runtime-owner';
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
import { createExplicitFallbackRecovery } from '../conversation/application/explicit-fallback-recovery';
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
import { createAutomationManagementClient } from '../api/automations';
import { holdComposerModelNotice, renderComposerModelNotice } from '../conversation/ui/composer-model-notice';

// Temporary shell badge port; remove with the retained new-chat presentation.
import { paintNewChatFolderBadges } from '../conversation/ui/new-chat-folder-badges';
import { paintOptionalProjectAttachment } from '../conversation/ui/optional-project-attachment';
import { createTurnReviewPresentation } from '../features/turn-review/presentation';
import { createConversationSurfaceController } from '../conversation/application/conversation-surface-controller';
import { createAnimationFrameScheduler, createCoalescedRender } from '../conversation/ui/animation-frame-scheduler';
import { entityRecordValues, entityRecordKeys, isPublishedEntityRecord } from '../core/entity-record';
import { createConversationStartup } from '../conversation/application/conversation-startup';
import {
  createPendingResumePrompter,
  pickPendingResumeTurn,
} from '../conversation/application/pending-resume';
import {
  laterTurnsDiscardCommandId,
  laterTurnsRefusal,
  reviewLaterTurnsDiscard,
} from '../conversation/application/later-turns-discard';
import { createConversationProjectController, captureConversationProject, captureProjectStatus, projectStatusMatchesWorkspace, noteConversationProjectChoice, protectHydratingProjectSettings, withProjectHydration } from '../conversation/application/conversation-project';
import { createThinkingDepthSlider, effectiveThinkingDepth, projectReasoningControl, THINKING_DEPTH_LABELS } from '../features/thinking-depth-slider';

import { createProjectContext } from '../features/conversation-bar/project-context';
import { createContextMeter } from '../features/conversation-bar/context-meter';
import {
  cancelledCompactionNotice, createScheduledCompactions, readCancelledCompaction, scheduledCompactionNotice,
} from '../features/conversation-bar/scheduled-compaction';
import { createTurnNavigation } from '../features/conversation-bar/turn-navigation';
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
import { createSwarmPushRuntime } from '../conversation/application/swarm-presentation-overlay';

import {
  backgroundActivityByConversation, backgroundActivityLabel, backgroundActivitySummary,
  changedBackgroundActivityConversations, renderBackgroundActivityAgent,
  sidebarBackgroundActivity, summarizeBackgroundActivity,
} from '../background-activity-presentation';
import {
  swarmRoundNeedsRecovery,
} from '../conversation/presentation/swarm-agent-presentation';
import {
  SWARM_RECONCILIATION_POLICY,
} from '../conversation/application/swarm-reconciliation-scheduler';
import {
  createDemandScopedPresentationTicker,
} from '../conversation/application/demand-scoped-presentation-ticker';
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
  createClassicConversationRenderers,
} from '../conversation/ui/classic-conversation-renderers';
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
import {
  computeExecutionBatches,
  computeToolBatches,
  isActiveToolStatus,
  presentToolExecutionPanel,
  siblingTitleDiscriminators,
  shouldCollapseToolBatch,
  summarizeToolAttention,
  toolGroupRoundDisplay,
  toolGroupRoundNumber,
  toolGroupRoundTitle,
  toolExecutionLlmRound,
} from '../conversation/presentation/tool-execution-groups';
import { isBatchExecutionGateway } from '../conversation/presentation/execution-gateway';
import { projectChecklistHistory, isSupersededToolOrphan, renderToolSegmentTimeline } from '../conversation/ui/segment-timeline/index';
import { createToolGroupPresentation } from '../conversation/ui/tool-groups/index';
import {
  handleToolExecutionDisclosureClick,
} from '../conversation/ui/tool-execution-disclosure';
import {
  EXPLICIT_TOOL_ROUND_DISPLAY_NAMES,
  explicitToolRoundDisplay,
  imageGenerationMode,
  isBrowserToolRound,
  isCodeExecutionToolRound,
  isConversationMetadataToolRound,
  isFetchToolRound,
  isMotionToolRound,
  isProgramToolRound,
  isProjectToolRound,
  isSearchToolRound,
  isSwarmToolRound,
  isToolSearchRound,
  programDisplayValue,
  toolRoundDisplay,
  toolRoundIconKey,
} from '../conversation/presentation/tool-round-presentation';
import {
  programExecutionCardHtml,
} from '../conversation/ui/program-execution-card';
import {
  TOOL_ROUND_CHEVRON_RIGHT_SVG,
  toolRoundSvg,
} from '../conversation/presentation/tool-round-icons';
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

import { renderMcpResourceLinks } from '../conversation/presentation/mcp-resource-links';
import {
  createToolHeaderPresentation,
} from '../conversation/presentation/tool-header-presentation';
import {
  createToolResultPresentation,
} from '../conversation/presentation/tool-result-presentation';
// Temporary tool-card port; remove with retained tool dispatch.
import { createLazyToolCardPresentation as createToolCardPresentation, handleToolCardClick } from '../conversation/ui/tool-cards/lazy';
import { paperDocumentsApi } from '../api/paper-documents';
import { installPaperProposalObserver } from '../features/paper/proposal-card';
import { nudgePreviewRebuild } from '../features/paper/preview-rebuild';
import {
  createToolSearchPresentation,
} from '../conversation/presentation/tool-search-presentation';
import {
  createToolImagePresentation,
} from '../conversation/presentation/tool-image-presentation';
import {
  createToolBrowserExecutionPresentation,
} from '../conversation/presentation/tool-browser-execution-presentation';
import {
  createToolCommandExecutionPresentation,
  commandExecutionTiming,
} from '../conversation/presentation/tool-command-execution-presentation';
import {
  createToolApprovalPresentation,
} from '../conversation/presentation/tool-approval-presentation';
import {
  createToolInjectionPresentation,
} from '../conversation/presentation/tool-injection-presentation';
import {
  createToolHumanGuidancePresentation,
} from '../conversation/presentation/tool-human-guidance-presentation';
import {
  createWriteGateRefusalPresentation,
} from '../conversation/presentation/write-gate-refusal';
import {
  conversationDisplayTitle,
  conversationTimestampLabels,
  stripNoTranslateTags,
} from '../conversation/presentation/shell-localization';
import { mountFolderConfigControls, installFolderConfigInteractions, makeFolderContextMenuAccessible } from '../conversation/ui/folder-config-control';
import { createPlanDecisionBar } from '../conversation/ui/plan-decision-bar';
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
const writeGateRefusalPresentation = createWriteGateRefusalPresentation({
  translate: t,
  iconHtml,
});
const {
  queryText: toolHeaderQueryText,
  artifactHeaderHtml: renderToolArtifactHeaderHtml,
  repoMapHeaderHtml: renderRepoMapHeaderHtml,
  renderBadgeHtml: renderToolHeaderBadgeHtml,
} = createToolHeaderPresentation({ translate: t, writeGateRefusal: writeGateRefusalPresentation });
const toolResultPresentation = createToolResultPresentation({
  renderMarkdown: source => renderMarkdown(source),
  translate: t,
  writeGateRefusal: writeGateRefusalPresentation,
});
const toolCardPresentation = createToolCardPresentation({
  translate: t,
  markdown: source => renderMarkdown(source),
  // '' (not the untitled label) when the catalog does not name it, so the card can look further.
  conversationTitle: conversationId => queryConversationTitleById(conversations, conversationId, ''),
  debugEnabled: () => typeof _featureFlags !== 'undefined' && !!_featureFlags.debug_mode,
  /* A review/cancel receipt older than its conversation_id field names only the
   * assignment; its durable record names the Worker conversation. */
  async assignmentConversation(assignmentId) {
    const conv = conversations.find(item => item?.id === activeConvId);
    const projectPath = String(conv?.projectPath || '').trim();
    if (!projectPath) return '';
    const page = await Api.project.coordinationAssignments(projectPath, undefined, { assignmentId });
    const row = (page?.assignments || []).find(item => item?.assignmentId === assignmentId);
    return String(row?.request?.recipientId || '');
  },
  // The catalog holds only loaded pages of Worker conversations.
  async lookupConversationTitle(conversationId) {
    const preview = await Api.conversations.preview(conversationId);
    return String(preview?.title || '');
  },
  // Model-authored card text follows the conversation's translation setting, like its messages.
  translationTarget: () => {
    const conv = conversations.find(item => item?.id === activeConvId);
    return conv && convAutoTranslate(conv) && typeof _uiTranslateTarget === 'function'
      ? _uiTranslateTarget() : '';
  },
  async translateText(source, target) {
    if (await _isAlreadyInTarget(source, target)) return source;
    return _callTranslateAPI(source, target);
  },
});
// Settings (a lazy bundle) repaints tool cards when debug mode changes.
runtimeScope.refreshToolCards = () => toolCardPresentation.refresh();
const {
  renderCompactionLabelHtml: renderToolResultCompactionLabelHtml,
  renderWriteResultHtml: renderWriteToolResultHtml,
  renderGenericResultHtml: renderGenericToolResultHtml,
} = toolResultPresentation;
/* Track B: hydrate `paper_propose_edits` review cards as their skeletons
 * mount in the chat timeline. The observer owns no conversation state; the
 * card updates itself through the typed proposals API, and a successful
 * accept nudges the preview rebuild through the panel's registered hook. */
installPaperProposalObserver({
  api: paperDocumentsApi,
  tr: t,
  onApplied: () => nudgePreviewRebuild(),
});
const toolSearchPresentation = createToolSearchPresentation({
  translate: t,
  iconHtml,
});
const { renderSearchHtml: renderToolSearchHtml } = toolSearchPresentation;
const toolImagePresentation = createToolImagePresentation({
  translate: t,
  iconHtml,
});
const { renderImageHtml: renderToolImageHtml } = toolImagePresentation;
const toolBrowserExecutionPresentation = createToolBrowserExecutionPresentation({
  translate: t,
});
const {
  renderBrowserExecutionHtml: renderToolBrowserExecutionHtml,
} = toolBrowserExecutionPresentation;
const toolCommandExecutionPresentation = createToolCommandExecutionPresentation({
  translate: t,
});
const {
  renderRunningCommandHtml: renderRunningToolCommandHtml,
  renderSettledCommandHtml: renderSettledToolCommandHtml,
} = toolCommandExecutionPresentation;
const toolApprovalPresentation = createToolApprovalPresentation({
  translate: t,
});
const { renderApprovalHtml: renderToolApprovalHtml } = toolApprovalPresentation;
const toolInjectionPresentation = createToolInjectionPresentation({
  translate: t,
  renderMarkdown: (source) => renderMarkdown(source),
  iconHtml,
  resolveConversationTitle: (conversationId) => convTitleById(conversationId),
  resolveMediaUrl: (url) => (url.startsWith('/') ? apiUrl(url) : url),
});
const { renderInjectionHtml: renderToolInjectionHtml } =
  toolInjectionPresentation;
const toolHumanGuidancePresentation = createToolHumanGuidancePresentation({
  translate: t,
  renderMarkdown: (source) => renderMarkdown(source),
});
const { renderGuidanceHtml: renderToolHumanGuidanceHtml } =
  toolHumanGuidancePresentation;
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

const imageViewerActions = createImageViewerActionsController({ document });
const retainedCompositionLifecycle = createLifecycleScope();

const composerTranslationStatus = createComposerTranslationStatus({
  document, activeConversationId: () => activeConvId,
  now: () => performance.now(), label: key => t(key),
});
retainedCompositionLifecycle.add(() => composerTranslationStatus.destroy());
const composerOptionsSheet = createComposerOptionsSheet({
  document, refresh: () => updateMobileSheet(), label: () => t('toolbar.moreOptionsTooltip'),
});
retainedCompositionLifecycle.add(() => composerOptionsSheet.destroy());
retainedCompositionLifecycle.add(() => imageViewerActions.destroy());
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
  imageViewerActions.openImageFullscreen(String(source ?? ''));
}

/** @param {Element|null} button */
function _downloadGenImage(button) {
  imageViewerActions.downloadGeneratedImage(button);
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
queueMicrotask(() => {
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
});
// The saved-Flow picker is part of the startup toolbar, but the Studio and
// Task Mode controller graphs are user-triggered. Keep only this small typed
// presentation seam eager; frontend/src/features/orchestration.ts owns the
// complete Orchestration registry and retained runtime.
import {
  createOrchestrationFlowCatalog,
} from '../features/orchestration/flow-catalog';
import {
  installOrchestrationApiClient,
  resolveOrchestrationApiClient,
} from '../features/orchestration/api-client';
import {
  orchestrationFlowPickerDisplayName,
  orchestrationFlowPickerIcon,
  projectOrchestrationFlowPickerItems,
  reconcileOrchestrationFlowSelection,
  renderOrchestrationFlowCatalogNotice,
  wireOrchestrationFlowPicker,
} from '../features/orchestration/flow-picker';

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
const swarmPushRuntime = createSwarmPushRuntime({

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
runtimeScope.ConversationSwarmPresentation = swarmPushRuntime.presentation;
window.addEventListener('pagehide', (event) => {
  if (!event.persisted) swarmPushRuntime.destroy();
});
queueMicrotask(swarmPushRuntime.start);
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
/* Restart batch-resume prompt (pending-resume.ts owns the policy; this is the
 * retained bridge): after a server stop interrupted in-flight generations,
 * offer one dialog to resume them instead of per-conversation "继续" clicks.
 * Copy resolves through literal t('…') keys so check_i18n_usage sees them. */
const pendingResumePrompter = createPendingResumePrompter({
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
});
runtimeScope.PendingResume = Object.freeze({
  maybeShow: () => pendingResumePrompter.maybeShow(),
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

let katex;
let html2canvas;
let _featureFlags = {};

let markRuntimeReady;
export const runtimeReady = new Promise((resolve) => { markRuntimeReady = resolve; });
function _markScriptsLoaded() { markRuntimeReady(); }
