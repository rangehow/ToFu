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
  _setSidebarMissionFilter,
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
  toggleDesktopControl,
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

// Live toolbar/project snapshot port for the demand-loaded info-rail runtime.
const InfoRailShellState = Object.freeze({
  get searchMode() { return searchMode; },
  get fetchEnabled() { return fetchEnabled; },
  get codeExecEnabled() { return codeExecEnabled; },
  get memoryEnabled() { return memoryEnabled; },
  get imageGenEnabled() { return imageGenEnabled; },
  get humanGuidanceEnabled() { return humanGuidanceEnabled; },
  get autoTranslate() { return autoTranslate; },
  get activeFlow() { return activeFlow; },
  get autopilotEnabled() { return autopilotEnabled; },
  get serverModel() { return serverModel; },
  get config() { return config; },
  get projectState() { return projectState; },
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
  InfoRailShellState,
  DebugShellState,
  ProjectPresentationShellState,
  _flowDisplayName,
  _getChatContainer,
  _isThinkingCapable,
  _routeThinkingDepth,
  createFolder,
  deleteFolder,
  errorEnvelopeKindLabel,
  getFolderById,
  hydrateConversationRuntime,
  initCurrentUserId,
  isDrawerViewport,
  isMobileViewport,
  loadFolders,
  promptNewBranch,
  resolveBrowserLocalStorage,
  setActiveFolderId,
  setConversationFolder,
  toggleSidebar,
  updateFolder,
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
  serverModel: {
    configurable: false,
    enumerable: false,
    get: () => serverModel,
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
