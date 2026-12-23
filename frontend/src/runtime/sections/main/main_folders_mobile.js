/* ===== migrated source: main/main_folders_mobile.js ===== */
/* ═══════════════════════════════════════════════════════════════════
   main folders mobile — lean boot-critical rail/sidebar/composer shell.
   Folder picker, project settings ports, and tab context menus lazy-load via
   `folder-actions-runtime.generated.js`; touch swipe gestures live in
   `mobile-panels-runtime.generated.js`.
   ═══════════════════════════════════════════════════════════════════ */

let _folderActionsLoaded = false;
let _folderActionsLoading = null;
let _folderActionsImpl = null;

function _ensureFolderActionsRuntime() {
  if (_folderActionsLoaded) return Promise.resolve(_folderActionsImpl);
  if (!_folderActionsLoading) {
    const loader = runtimeScope._loadFolderActionsRuntime;
    if (typeof loader !== 'function') return Promise.resolve(null);
    const pending = Promise.resolve(loader()).then(() => {
      _folderActionsImpl = {
        showFolderPicker: runtimeScope._showFolderPickerImpl,
        promptCreateFolder: runtimeScope._promptCreateFolderImpl,
        promptRenameFolder: runtimeScope._promptRenameFolderImpl,
        confirmDeleteFolder: runtimeScope._confirmDeleteFolderImpl,
        showFolderTabMenu: runtimeScope._showFolderTabMenuImpl,
      };
      _folderActionsLoaded = true;
      return _folderActionsImpl;
    }).catch((error) => {
      if (_folderActionsLoading === pending) _folderActionsLoading = null;
      console.warn('[FolderActions] lazy load failed:', error);
      return null;
    });
    _folderActionsLoading = pending;
  }
  return _folderActionsLoading;
}

function _showFolderPicker(convId, anchorEl) {
  if (_folderActionsImpl?.showFolderPicker) {
    _folderActionsImpl.showFolderPicker(convId, anchorEl);
    return;
  }
  void _ensureFolderActionsRuntime().then((impl) => impl?.showFolderPicker?.(convId, anchorEl));
}

function _promptCreateFolder(assignConvId) {
  if (_folderActionsImpl?.promptCreateFolder) {
    _folderActionsImpl.promptCreateFolder(assignConvId);
    return;
  }
  void _ensureFolderActionsRuntime().then((impl) => impl?.promptCreateFolder?.(assignConvId));
}

function _promptRenameFolder(folderId) {
  if (_folderActionsImpl?.promptRenameFolder) {
    _folderActionsImpl.promptRenameFolder(folderId);
    return;
  }
  void _ensureFolderActionsRuntime().then((impl) => impl?.promptRenameFolder?.(folderId));
}

function _showFolderTabMenu(folderId, x, y) {
  if (_folderActionsImpl?.showFolderTabMenu) {
    _folderActionsImpl.showFolderTabMenu(folderId, x, y);
    return;
  }
  void _ensureFolderActionsRuntime().then((impl) => impl?.showFolderTabMenu?.(folderId, x, y));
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
  try {
    if (document.documentElement.hasAttribute('data-rail')) {
      document.documentElement.setAttribute('data-rail', collapsed ? 'collapsed' : 'full');
    }
  } catch (e) { /* non-DOM context */ }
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

  const quickAdd = document.getElementById('folderQuickAdd');
  if (quickAdd) {
    quickAdd.addEventListener('click', (e) => {
      e.stopPropagation();
      _promptCreateFolder(null);
    });
  }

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

  tabsEl.addEventListener('contextmenu', (e) => {
    if (!(e.target instanceof Element)) return;
    const tab = e.target.closest('.folder-tab');
    if (!tab || tab.classList.contains('folder-tab-add') || !tab.dataset.folderId) return;
    e.preventDefault();
    e.stopPropagation();
    _showFolderTabMenu(tab.dataset.folderId, e.clientX, e.clientY);
  });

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
    tabsEl.addEventListener('click', (e) => {
      if (_lpFired) { _lpFired = false; e.stopPropagation(); e.preventDefault(); }
    }, true);
  }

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
  if (backdrop) {
    const isDrawer = isDrawerViewport();
    const isOpen = !sidebar.classList.contains("collapsed");
    backdrop.classList.toggle("visible", isDrawer && isOpen);
  }
  setTimeout(_scheduleReflow, 250);
}

(function initMobileLayout() {
  if (isDrawerViewport()) {
    const sidebar = document.getElementById("sidebar");
    if (sidebar && !sidebar.classList.contains("collapsed")) {
      sidebar.classList.add("collapsed");
    }
  }
})();

function toggleMobileSheet() {
  composerOptionsSheet.toggle();
}

function closeMobileSheet() {
  composerOptionsSheet.close();
}

function refreshMobileSheetOnOpen() {
  updateMobileSheet();
  const debugVisible = Boolean(runtimeScope._featureFlags?.debug_mode);
  for (const id of ['mobileStudio', 'mobileWorkflowSection']) {
    const element = document.getElementById(id);
    if (element) element.style.display = debugVisible ? '' : 'none';
  }
  const locked = Boolean(document.getElementById('agentModeToggle')?.disabled);
  document.querySelectorAll('.mobile-agent-mode-item, #mobileFlow').forEach((item) => {
    if (item.disabled !== locked) item.disabled = locked;
  });
  if (typeof desktopControl !== 'undefined' && typeof desktopControl.paint === 'function') {
    desktopControl.paint();
  }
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

  const map = {
    mobileTranslate: "translateToggle",
    mobileImageGen: "imageGenToggle",
    mobileHumanGuidance: "humanGuidanceToggle",
    mobileDesktop: "desktopToggle",
  };
  let activeCount = agentMode === 'standard' && !activeFlow ? 0 : 1;
  for (const [mobileId, desktopId] of Object.entries(map)) {
    const mobileEl = document.getElementById(mobileId);
    const desktopEl = document.getElementById(desktopId);
    if (!desktopEl) continue;
    const isActive = desktopEl.classList.contains("active");
    if (mobileEl) mobileEl.classList.toggle("active", isActive);
    if (isActive) activeCount++;
  }
  const moreBtn = document.getElementById("mobileMoreBtn");
  if (moreBtn) moreBtn.classList.toggle("has-active", activeCount > 0);
  if (typeof updateSubmenuCounts === "function") updateSubmenuCounts();
  updateMobileDepth();
  updateMobileContext();
}

function updateMobileContext() {
  const section = document.getElementById("mobileContextSection");
  if (!section) return;
  const conv = (typeof getActiveConv === "function") ? getActiveConv() : null;
  const summary = (typeof runtimeScope.contextUsageSummary === "function")
    ? runtimeScope.contextUsageSummary() : null;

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
        desc.textContent = (typeof t === "function")
          ? t("mobile.compactUsage", { pct: summary.pct }) : (summary.pct + "% used");
      } else {
        desc.textContent = (typeof t === "function")
          ? t("mobile.compactDesc") : "Compact this conversation to free context";
      }
    }
  }

  const histItem = document.getElementById("mobileCompactHistory");
  if (histItem) {
    const hasHistory = !!(summary && summary.compactions > 0);
    histItem.style.display = hasHistory ? "" : "none";
  }
}
if (typeof window !== "undefined") runtimeScope.updateMobileContext = updateMobileContext;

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

function updateMobileDepth() {
  _updateDepthButtons(_composerDepthIntent(config.thinkingDepth));
}

window.addEventListener('resize', (function () {
  let tid;
  let _wasDrawer = (typeof isDrawerViewport === 'function') && isDrawerViewport();
  return function () {
    clearTimeout(tid);
    tid = setTimeout(function () {
      _scheduleReflow();
      const nowDrawer = isDrawerViewport();
      const sidebar = document.getElementById("sidebar");
      const bd = document.getElementById('sidebarBackdrop');
      if (nowDrawer && !_wasDrawer) {
        if (sidebar && !sidebar.classList.contains("collapsed")) {
          sidebar.classList.add("collapsed");
        }
        if (bd) bd.classList.remove('visible');
      } else if (!nowDrawer && _wasDrawer) {
        if (bd) bd.classList.remove('visible');
        if (sidebar) sidebar.classList.remove("collapsed");
      }
      _wasDrawer = nowDrawer;
    }, 120);
  };
})());

const _CLIP_SVG = '<svg class="input-hint-clip" width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="m16 6-8.414 8.586a2 2 0 0 0 2.829 2.829l8.414-8.586a4 4 0 1 0-5.657-5.657l-8.379 8.551a6 6 0 1 0 8.485 8.485l8.379-8.551"/></svg>';

function _renderHintHtml(tmpl) {
  return String(tmpl).split('{clip}').map(escapeHtml).join(_CLIP_SVG);
}

function _inputSendHintText() {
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
  const m = (typeof config !== 'undefined' && config && config.inputSendMode) || 'enter';
  return m === 'ctrl_enter' ? 'ctrl_enter' : 'enter';
}

function _doSendOrGenerate(sendOpts) {
  if (imageGenMode) { runtimeScope.generateImageDirect?.(); return; }
  const _inp = document.getElementById("userInput");
  const _empty = !(_inp && _inp.value.trim())
    && (typeof pendingImages === 'undefined' || pendingImages.length === 0)
    && (typeof pendingPdfTexts === 'undefined' || pendingPdfTexts.length === 0);
  if (_empty) {
    const _conv = (typeof getActiveConv === 'function') ? getActiveConv() : null;
    const _streaming = _conv && typeof convIsBusy === 'function'
      && convIsBusy(_conv);
    if (typeof autopilotEnabled !== 'undefined' && autopilotEnabled) {
      if (typeof _maybeArmAutopilot === 'function') _maybeArmAutopilot();
      if (!_streaming && typeof _kickAutopilot === 'function') _kickAutopilot();
    }
    return;
  }
  sendMessage(sendOpts);
}
