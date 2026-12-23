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
  _modelPickerUi = createLazyModelPicker({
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
    restartRuntime: () => { runtimeScope.restartServer?.(); },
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
  return (doc ? projectModelPickerCatalog(doc, _reasoningControls, _modelPickerHealth) : [])
    .concat(projectExternalRuntimeCatalog(_extRuntimes, covered));
}
let _modelPickerHealth = null;
let _modelPickerHealthDigest = '';
let _modelPickerHealthInFlight = null;
function _refreshModelPickerHealth() {
  if (_modelPickerHealthInFlight || !Api?.dispatch?.modelHealth) return;
  _modelPickerHealthInFlight = Promise.resolve(Api.dispatch.modelHealth())
    .then(resp => {
      if (!resp || typeof resp !== 'object') return;
      const digest = JSON.stringify(resp);
      if (digest === _modelPickerHealthDigest) return;
      _modelPickerHealthDigest = digest;
      _modelPickerHealth = resp;
      if (_modelPickerLastRouting) {
        _populateModelDropdown(_modelRoutingDropdownModels(_modelPickerLastRouting), true);
      }
    })
    .catch(() => {})
    .finally(() => { _modelPickerHealthInFlight = null; });
}
function _routingDeferredByWorld() {
  if (typeof _worldHidesClassicChrome !== 'function' || !_worldHidesClassicChrome()) return false;
  return !(typeof location === 'object' && typeof location.search === 'string'
    && new URLSearchParams(location.search).get('setup') === '1');
}
function _refreshExtRouting() {
  if (_routingDeferredByWorld() && !_modelPickerLastRouting) return;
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
  loadRouting: signal => {
    const pending = Api.modelRouting.get({ signal, timeout: 15000 });
    if (!_modelPickerLastRouting) {
      runtimeScope._initialModelRoutingPromise = Promise.resolve(pending).catch(() => {});
    }
    return pending;
  },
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
  isRoutingActive: () => !_routingDeferredByWorld(),
  onRoutingActivityChange: callback => {
    if (typeof window === 'undefined' || typeof document === 'undefined') return () => {};
    let lastActive = !_routingDeferredByWorld();
    const notify = () => {
      const nextActive = !_routingDeferredByWorld();
      if (nextActive === lastActive) return;
      lastActive = nextActive;
      callback();
    };
    window.addEventListener('hashchange', notify);
    window.addEventListener('popstate', notify);
    let observer = null;
    if (typeof MutationObserver === 'function') {
      observer = new MutationObserver(notify);
      if (document.body) {
        observer.observe(document.body, {
          attributes: true,
          attributeFilter: ['data-workspace', 'data-conversation-dock'],
        });
      }
      if (document.documentElement) {
        observer.observe(document.documentElement, {
          attributes: true,
          attributeFilter: ['data-landing'],
        });
      }
    }
    return () => {
      window.removeEventListener('hashchange', notify);
      window.removeEventListener('popstate', notify);
      if (observer) {
        try { observer.disconnect(); } catch (_) { /* ignore */ }
        observer = null;
      }
    };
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
        _refreshModelPickerHealth();
  },
  showFailure: error => {
    console.warn('[model picker] owner catalog load failed:', error?.message || error);
    /* Never turn a transport failure into a fake one-model authority. */
    const dropdown = document.getElementById('presetDropdownList');
    if (dropdown) {
      const keepCatalog = Boolean(_modelPickerLastRouting && ![401, 403].includes(error?.status));
      if (keepCatalog) {
        _populateModelDropdown(_modelRoutingDropdownModels(_modelPickerLastRouting));
      } else {
        _modelPickerLastRouting = null;
        _registeredModels = [];
      }
      _getModelPickerUi(dropdown).showFailure({
        keepCatalog,
        label: t('toolbar.retryLoadingModels'),
        onRetry: () => {
          if (!_modelPickerLastRouting) _populateModelDropdown([], false);
          void (_routingDeferredByWorld()
            ? _modelPickerStartup.ensureRouting()
            : _modelPickerStartup.load());
        },
      });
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

function togglePresetDropdown(event) {
  void _modelPickerStartup.ensureRouting();
  _refreshModelPickerHealth();
  _getModelPickerUi().toggle(event);
}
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

// Remove this adapter with retained composer actions. The typed control owns
// consent and the settings PATCH, while the catalog owns the selected shell.
const desktopControl = createDesktopControl({
  document, current: () => getActiveConv(), t: (key) => t(key),
  checkpoint: () => _projectConversationNavigation.checkpoint(),
  eligible: () => !isBootSendBlocked() && !imageGenMode && !activeFlow
    && resolveAgentMode(planMode, autopilotEnabled, delegateMode) === 'standard'
    && !runtimeScope.isCoordinatorConversation?.(activeConvId)
    && !(_agentInteractionChangeBlocked() || (activeConvId && !getActiveConv()))
    && !_composerSubmissionGate.isPending(activeConvId || _NEW_CONVERSATION_SUBMISSION_LANE),
  confirm: () => showConfirm(t('toolbar.desktopConfirm'), { okText: t('toolbar.desktopAllow') }),
  create: () => Api.conversations.createEmptyChat(),
  adopt: (id) => {
    const conv = getConvById(id) || _newCatalogShell({ id, title: 'New Chat' });
    Object.assign(conv, _conversationProjectController.captureDraftIdentity());
    if (!getConvById(id)) conversations.unshift(conv);
    activeConvId = id;
    try { sessionStorage.setItem('tofu_activeConvId', id); } catch (_) {}
    captureActiveConversationSettings();
    renderConversationList();
    return conv;
  },
  patch: (id, updates) => Api.conversations.patchSettings(id, updates),
  warn: () => showToast(t('toolbar.desktopFailed'), 'error'),
  changed: () => updateSubmenuCounts(),
});
function toggleDesktopControl() {
  _closeToolbarSubmenus();
  closeMobileSheet();
  return desktopControl.toggle();
}

function updateSubmenuCounts() {
  desktopControl.paint();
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
    + (imageGenEnabled ? 1 : 0) + (desktopControl.granted(getActiveConv()) ? 1 : 0);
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
  /* The Studio stylesheet lives in the lazy features/orchestration chunk;
   * route through the feature-bridge stub on runtimeScope so it loads styled. */
  const routed = typeof runtimeScope !== 'undefined'
    && typeof runtimeScope.openOrchestration === 'function'
    ? runtimeScope.openOrchestration
    : null;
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
