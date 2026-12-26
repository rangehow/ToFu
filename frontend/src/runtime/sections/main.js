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
    /* Only purge purely client-local unsaved drafts. Server-backed shells are
     *   marked `_localOnly = false` when adopted from catalog/coordination
     *   endpoints; endpoints whose contract omits `rev` (such as
     *   `CoordinatorConversationPage` in presence.js for `worker-*` rows, and
     *   `createEmptyChat` in main_toolbar_ui.js) yield 0-turn shells without
     *   `_serverRev`. Dropping them here caused coordinator groups to re-fetch
     *   and re-adopt the exact same rows on every conversation switch. */
    const turnCount = runtimeScope.ConversationTurnRead?.ordered?.(c)?.length || 0;
    const keep = turnCount > 0 || c.id === activeConvId || (c._serverTurnCount || 0) > 0 || c._turnSnapshotRequired
      || !!c.projectPath || Number.isInteger(c._serverRev) || c._localOnly === false;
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
  const depthIntent = config.thinkingDepth === 'persistent'
    ? _routeThinkingDepth(config.thinkingDepth) : _composerDepthIntent(config.thinkingDepth);
  const effectiveDepth = _routeThinkingDepth(config.thinkingDepth);
  const badgeDepth = effectiveDepth && effectiveDepth !== 'default' ? effectiveDepth : depthIntent;
  const _modelPaintKey = `${modelId}|${_extRuntime?.subscription || ''}|${shortName}`;
  const paintBadge = () => {
    const modelBadge = document.getElementById("modelBadge");
    if (modelBadge) {
      if (isThinking && badgeDepth !== 'off') {
        modelBadge.innerHTML = `${shortName} &middot; ${_DEPTH_ICONS[badgeDepth] || _DEPTH_ICON_FALLBACK} ${THINKING_DEPTH_LABELS[badgeDepth] || badgeDepth}`;
      } else modelBadge.textContent = shortName;
    }
    const effortBadge = document.getElementById("presetEffortBadge");
    if (effortBadge) {
      if (isThinking && badgeDepth && badgeDepth !== 'off') {
        effortBadge.textContent = THINKING_DEPTH_LABELS[badgeDepth] || badgeDepth;
        effortBadge.hidden = false;
      } else {
        effortBadge.textContent = '';
        effortBadge.hidden = true;
      }
    }
  };
  if (_lastAppliedModelId === _modelPaintKey && _lastAppliedIsThinking === isThinking) {
    _updateDepthButtons(depthIntent);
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
        iconEl.innerHTML = _DEPTH_ICONS[badgeDepth] || _DEPTH_ICON_FALLBACK;
      } else {
        iconEl.textContent = '';
      }
    }
  }

  if (typeof _refreshModelPickerSelection === 'function') _refreshModelPickerSelection();
  _updateDepthButtons(depthIntent);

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
/** Zero-layout visibility check for the composer so hidden workspaces and
 *  paper reading mode never force synchronous layout via `offsetParent` or
 *  `getComputedStyle`. */
function _isComposerHidden() {
  if (typeof document === 'undefined') return true;
  if (typeof _worldHidesClassicChrome === 'function' && _worldHidesClassicChrome()) return true;
  const ws = document.body?.dataset?.workspace;
  if (ws === 'devices' || ws === 'knowledge' || ws === 'paper') return true;
  const area = document.querySelector('.input-area');
  if (area) {
    if (area.hidden || area.style.display === 'none') return true;
    const wrapper = area.closest('.chat-wrapper');
    if (wrapper && (wrapper.hidden || wrapper.style.display === 'none')) return true;
    if (area.closest('.paper-preview-open[data-paper-preview-reading="true"]')) return true;
  } else if (document.querySelector('.paper-preview-open[data-paper-preview-reading="true"]')) {
    return true;
  }
  return false;
}

/* _scheduleReflow: coalesce multiple _reflowToolbar requests into a single
 * rAF callback.  Without this, rapid UI changes (e.g. _resetToolsToDefaults
 * calling _applyModelUI + _applyImageGenUI) would each schedule their own
 * _reflowToolbar, causing 2-3× redundant forced-layout cycles per frame. */
let _reflowPending = false;
let _reflowDeferredWhileHidden = false;
function _scheduleReflow() {
  if (_isComposerHidden()) {
    _reflowDeferredWhileHidden = true;
    return;
  }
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
let _lastToolbarReflowAtFloor = false;
let _cachedToolbarViewportWidth = 0;
/* Matches the widest `@container composer-box (max-width:880px)` rule in
 * frontend/src/styles/application/05-paper-report-media.css; above this
 * content-box width, blowing `--toolbar-w` out to 9999px cannot alter
 * container-query visibility, gap, or padding. */
const _COMPOSER_BOX_CQ_MAX_WIDTH = 880;
if (typeof window !== 'undefined' && typeof window.addEventListener === 'function') {
  window.addEventListener('resize', () => {
    _cachedToolbarViewportWidth = 0;
  }, { passive: true });
}

function _hasInlineHiddenAncestor(el) {
  for (let node = el; node; node = node.parentElement) {
    if (node.hidden || (node.style && node.style.display === 'none')) return true;
  }
  return false;
}

function _measureToolbarContentWidth(bar, barStyle) {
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
  const style = barStyle || getComputedStyle(bar);
  const gap = parseFloat(style.gap) || parseFloat(style.columnGap) || 0;
  const padL = parseFloat(style.paddingLeft) || 0;
  const padR = parseFloat(style.paddingRight) || 0;
  return w + gap * Math.max(0, visibleKids - 1) + padL + padR;
}

function _writeToolbarWidth(inputInner, nextToolbarW, currentToolbarW) {
  if (nextToolbarW === currentToolbarW) return;
  inputInner.style.transition = 'none';
  inputInner.style.setProperty('--toolbar-w', nextToolbarW);
  /* Re-enable transition after a frame so the initial set is instant */
  requestAnimationFrame(() => {
    inputInner.style.transition = '';
  });
}

function _reflowToolbar() {
  if (_isComposerHidden()) {
    _reflowDeferredWhileHidden = true;
    return;
  }
  const inputBox = document.querySelector('.input-box');
  const isIgMode = inputBox && inputBox.classList.contains('ig-active');
  const bar = document.querySelector(isIgMode ? '.ig-toolbar' : '.input-actions');
  if (!bar) return;
  const inputInner = document.querySelector('.input-inner');
  if (!inputInner) return;

  /* Zero-layout visibility guard for detached or inline-hidden nodes so
   * hidden states never trigger offsetParent layout before the signature check. */
  if (inputInner.isConnected === false || bar.isConnected === false
      || _hasInlineHiddenAncestor(inputInner) || _hasInlineHiddenAncestor(bar)) {
    _reflowDeferredWhileHidden = true;
    return;
  }

  /* Check the pure-DOM/state signature BEFORE any layout read (offsetParent,
   * documentElement.clientWidth, scrollWidth, getComputedStyle, or
   * getBoundingClientRect) so repeated calls when neither the toolbar nor the
   * viewport changed perform 0 layout reads and 0 style writes. */
  const theme = document.documentElement.getAttribute('data-theme') || '';
  const fontStatus = (document.fonts && document.fonts.status) || '';
  let domSig = (isIgMode ? '1' : '0') + '|' + theme + '|' + fontStatus;
  for (const ch of bar.children) {
    if (ch.classList.contains('ig-flex')) continue;
    domSig += '|' + ch.className + ':' + (ch.hidden ? 'h' : '') + ':'
      + (ch.style && ch.style.display || '') + ':' + (ch.textContent || '').trim();
  }
  const existingToolbarW = inputInner.style.getPropertyValue('--toolbar-w').trim();
  if (_cachedToolbarViewportWidth > 0) {
    const cachedSig = _cachedToolbarViewportWidth + '|' + domSig;
    if (cachedSig === _lastToolbarReflowSig && (existingToolbarW || _lastToolbarReflowAtFloor)) {
      _reflowDeferredWhileHidden = false;
      return;
    }
  }

  /* Bail if the input area is still hidden by CSS (e.g. narrow-viewport
   * media queries). Checked only on signature miss / after resize so unchanged
   * repeated calls never force synchronous layout. While hidden, every child's
   * getBoundingClientRect() returns width 0, so the measured sum collapses
   * and we'd write the floor → a scrunched toolbar that persists after
   * returning to chat. Skip entirely; becoming visible again re-runs the
   * reflow via _mirrorRailGeometry() / exitPaperMode(). */
  if (inputInner.offsetParent === null) {
    _reflowDeferredWhileHidden = true;
    return;
  }
  _reflowDeferredWhileHidden = false;

  const vw = _cachedToolbarViewportWidth > 0
    ? _cachedToolbarViewportWidth
    : document.documentElement.clientWidth;
  if (vw > 0) _cachedToolbarViewportWidth = vw;
  const sig = vw + '|' + domSig;
  if (sig === _lastToolbarReflowSig && (existingToolbarW || _lastToolbarReflowAtFloor)) return;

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
  /* Add border width of .input-box (varies by theme: 1.5px default, 2.5px tofu) */
  const boxCs = inputBox ? getComputedStyle(inputBox) : null;
  const boxBorder = boxCs
    ? (parseFloat(boxCs.borderLeftWidth) || 0)
      + (parseFloat(boxCs.borderRightWidth) || 0)
    : 3;
  const clampedFloor = (Math.min(readingFloor, maxW) + boxBorder) + 'px';
  const barClientW = bar.clientWidth;
  const barScrollW = bar.scrollWidth;
  /* Fast path: when the toolbar already fits at the reading floor (either
   * using CSS's default fallback or already pinned to `clampedFloor`), skip
   * the 9999px write-read-write blow-out completely. An existing oversized
   * `--toolbar-w` (`existingToolbarW !== '' && existingToolbarW !== clampedFloor`)
   * still runs measurement so removing or shrinking a button can collapse it. */
  if (barClientW > 0 && barScrollW <= barClientW
      && (!existingToolbarW || existingToolbarW === clampedFloor)) {
    _lastToolbarReflowSig = sig;
    _lastToolbarReflowAtFloor = !existingToolbarW;
    return;
  }
  /* When the viewport cap is already at or below the reading floor, the final
   * clamped width is unconditionally `clampedFloor` regardless of child width. */
  if (readingFloor >= maxW) {
    _lastToolbarReflowSig = sig;
    _lastToolbarReflowAtFloor = false;
    _writeToolbarWidth(inputInner, clampedFloor, existingToolbarW);
    return;
  }
  /* When an expanded single-row toolbar already fits without overflow above the
   * widest composer-box container query breakpoint, measure in place inside the
   * same read phase (0 writes). If slack remains (no flex-shrink compression),
   * skip the 9999px blow-out and skip writing `--toolbar-w` when unchanged. */
  if (!isIgMode && inputBox && boxCs && barClientW > 0 && barScrollW <= barClientW) {
    const boxContentW = inputBox.clientWidth
      - (parseFloat(boxCs.paddingLeft) || 0)
      - (parseFloat(boxCs.paddingRight) || 0);
    if (boxContentW > _COMPOSER_BOX_CQ_MAX_WIDTH) {
      const barStyle = getComputedStyle(bar);
      const isSingleRow = (barStyle.flexDirection === 'row' || barStyle.flexDirection === 'row-reverse')
        && barStyle.flexWrap === 'nowrap';
      if (isSingleRow) {
        const barBorderX = (parseFloat(barStyle.borderLeftWidth) || 0)
          + (parseFloat(barStyle.borderRightWidth) || 0);
        const barInnerW = bar.getBoundingClientRect().width - barBorderX;
        const naturalInPlace = Math.ceil(_measureToolbarContentWidth(bar, barStyle)) + 1;
        if (naturalInPlace <= barInnerW) {
          const nextToolbarW = (Math.min(Math.max(naturalInPlace, readingFloor), maxW) + boxBorder) + 'px';
          _lastToolbarReflowSig = sig;
          _lastToolbarReflowAtFloor = false;
          _writeToolbarWidth(inputInner, nextToolbarW, existingToolbarW);
          return;
        }
      }
    }
  }

  /* 1. Blow out max-width so a constrained, overflowing, wrapped, or IG-mode
   *    toolbar lays out naturally */
  inputInner.style.transition = 'none';
  inputInner.style.setProperty('--toolbar-w', '9999px');

  /* 2. Measure children's natural width using getBoundingClientRect for
   *    sub-pixel accuracy (offsetWidth rounds to integer, losing ~0.5px
   *    per child — with 10+ children this can undercount by 5-8px,
   *    causing the model name to be truncated).
   *    Skip .ig-flex spacer — it has flex:1 so at 9999px it expands
   *    to fill all available space, inflating the sum enormously.
   *    Include horizontal margins — they sit outside the border box
   *    but consume space in flex layout on top of gap. */
  const measured = _measureToolbarContentWidth(bar);

  /* 3. Clamp to viewport and apply.
   *    Round up (ceil) so sub-pixel fractions don't cause compression.
   *    Add 1px safety margin to absorb any remaining rounding in
   *    browser's gap/margin computation that getBoundingClientRect
   *    might not perfectly capture.
   *    Always restore the resolved value unless it is literally `9999px`,
   *    because step 1 temporarily overwrote `--toolbar-w` with `9999px`. */
  const w = Math.min(Math.max(Math.ceil(measured) + 1, readingFloor), maxW) + boxBorder;
  const nextToolbarW = w + 'px';

  _lastToolbarReflowSig = sig;
  _lastToolbarReflowAtFloor = false;
  if (nextToolbarW !== '9999px') {
    inputInner.style.setProperty('--toolbar-w', nextToolbarW);
  }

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
    if (_isComposerHidden()) {
      _reflowDeferredWhileHidden = true;
      return;
    }
    /* Route through _scheduleReflow() so hidden boots never mutate
     * .input-inner transition or force layout synchronously; _reflowToolbar()
     * suppresses and restores the transition whenever it re-measures. */
    _scheduleReflow();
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

let _lastRailPaneWidth = 0;
let _railMirrorRaf = null;
let _railMirrorToken = 0;
function _cancelRailMirrorFrame() {
  _railMirrorToken += 1;
  if (_railMirrorRaf !== null) {
    const id = _railMirrorRaf;
    _railMirrorRaf = null;
    if (typeof cancelAnimationFrame === 'function') cancelAnimationFrame(id);
  }
}
function _mirrorRailGeometry(entries) {
  const hasEntry = Array.isArray(entries) && entries.length > 0;
  /* Cancel any pending coalesced RO write before proceeding so a newer RO
   * update or a synchronous call (e.g. syncConvDockLayout) cannot be
   * overwritten by a stale frame. */
  _cancelRailMirrorFrame();
  if (!hasEntry && _isComposerHidden()) {
    _lastRailPaneWidth = 0;
    return;
  }
  const chatInner = document.querySelector('.chat-inner');
  const inputInner = document.querySelector('.input-inner');
  if (!chatInner || !inputInner) return;
  /* Skip the write when unchanged — a no-op setProperty still invalidates
   * style, and the RO fires per frame during the drawer/sidebar animation.
   * 02-composer-geometry.css already defaults .input-inner's --rail-w and
   * --rail-gap to 0px, so remove inline properties when granted === 0 instead
   * of writing '0px' onto .input-inner right before sibling ROs run. */
  const syncVar = (el, name, value) => {
    if (el.style.getPropertyValue(name) === value) return;
    if (value) el.style.setProperty(name, value);
    else el.style.removeProperty(name);
  };
  const applyVars = (rw, rg) => {
    syncVar(chatInner, '--rail-w', rw);
    syncVar(chatInner, '--rail-gap', rg);
    syncVar(inputInner, '--rail-w', rw);
    syncVar(inputInner, '--rail-gap', rg);
  };
  const dockOpen = Boolean(document.body?.classList.contains('conv-dock-open'));
  if (!hasEntry && dockOpen) {
    applyVars('', '');
    return;
  }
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
  const entryWidth = hasEntry ? entries[0]?.contentRect?.width : undefined;
  const cont = Number.isFinite(entryWidth) ? null : document.querySelector('.chat-container');
  const paneW = Number.isFinite(entryWidth) ? entryWidth : (cont ? cont.clientWidth : 0);
  if (paneW <= 0) {
    _lastRailPaneWidth = 0;
    return;
  }
  const wasHidden = _lastRailPaneWidth === 0;
  _lastRailPaneWidth = paneW;
  let granted = 0;
  if (!dockOpen && paneW >= _RAIL_MIN_PANE) {
    const msgMeasure = parseFloat(
      getComputedStyle(chatInner).getPropertyValue('--msg-measure')) || 820;
    granted = _adaptiveRailWidth(paneW, msgMeasure);
  }
  const rw = granted > 0 ? granted + 'px' : '';
  const rg = granted > 0 ? _RAIL_GAP + 'px' : '';
  const changed = chatInner.style.getPropertyValue('--rail-w') !== rw
    || chatInner.style.getPropertyValue('--rail-gap') !== rg
    || inputInner.style.getPropertyValue('--rail-w') !== rw
    || inputInner.style.getPropertyValue('--rail-gap') !== rg;
  if (changed) {
    if (hasEntry && typeof requestAnimationFrame === 'function') {
      /* Defer RO custom-property writes into a single rAF so sibling
       * ResizeObserver callbacks (e.g. paneResize) read clean post-layout
       * geometry without write-before-read style invalidation. */
      const token = ++_railMirrorToken;
      const id = requestAnimationFrame(() => {
        if (token !== _railMirrorToken) return;
        _railMirrorRaf = null;
        _railMirrorToken += 1;
        applyVars(rw, rg);
      });
      if (token === _railMirrorToken) _railMirrorRaf = id;
    } else {
      applyVars(rw, rg);
    }
  }
  if (wasHidden && _reflowDeferredWhileHidden) {
    _reflowDeferredWhileHidden = false;
    _scheduleReflow();
  }
}
function _installRailGeometryMirror() {
  const hidden = _isComposerHidden();
  if (hidden) {
    _lastRailPaneWidth = 0;
    _reflowDeferredWhileHidden = true;
  }
  const cont = document.querySelector('.chat-container');
  if (cont && typeof ResizeObserver === 'function') {
    /* Rely on ResizeObserver's initial delivery instead of forcing a
     * synchronous clientWidth layout flush during boot. */
    let observer = null;
    try {
      observer = new ResizeObserver(_mirrorRailGeometry);
      observer.observe(cont);
      if (typeof retainedCompositionLifecycle !== 'undefined') {
        retainedCompositionLifecycle.add(() => {
          observer?.disconnect();
          observer = null;
          _cancelRailMirrorFrame();
        });
      }
    } catch (err) {
      observer?.disconnect();
      observer = null;
      console.warn('rail-geometry mirror ResizeObserver failed:', err);
      if (!hidden) _mirrorRailGeometry();
    }
  } else if (!hidden && typeof ResizeObserver !== 'function') {
    _mirrorRailGeometry();
  }
}

/* ── Thinking Depth Selection ── */
function selectThinkingDepth(depth) {

  const controls = _composerReasoningOptions();
  if (depth === 'persistent' ? !controls?.persistent : controls && !controls.levels.includes(depth)) return;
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
let toolProfile = 'full';
function _normalizeToolProfile(raw) {
  const clean = typeof raw === 'string' ? raw.trim().toLowerCase() : '';
  if (clean === 'minimal' || clean === 'minimal_coding' || clean === 'minimal-coding') return 'minimal';
  if (clean === 'coding' || clean === 'coding_with_search' || clean === 'coding-with-search') return 'coding';
  return 'full';
}
function _applyToolProfileUI(profile) {
  toolProfile = _normalizeToolProfile(profile);
  document.getElementById('convToolsTrigger')?.classList.toggle(
    'has-active',
    disabledTools.length > 0 || toolProfile !== 'full',
  );
  runtimeScope._onConversationToolProfileChanged?.(toolProfile);
}
function getConversationToolProfile() { return toolProfile; }
function setConversationToolProfile(nextProfile) {
  const clean = _normalizeToolProfile(nextProfile);
  if (clean === toolProfile) return false;
  _applyToolProfileUI(clean);
  const conv = getActiveConv();
  if (conv) {
    conv.toolProfile = clean;
    reconcileConversationCatalogMetadata(null);
    scheduleConversationSettingsPersist(conv, 150);
  }
  return true;
}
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
  document.getElementById('convToolsTrigger')?.classList.toggle(
    'has-active',
    count > 0 || (typeof toolProfile !== 'undefined' && toolProfile !== 'full'),
  );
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
    _applyToolProfileUI,
    _getActiveConvId: () => getActiveConv()?.id || '',
    getConversationDisabledTools,
    setConversationToolDisabled,
    toggleConversationToolDisabled,
    restoreAllConversationTools,
    getConversationToolProfile,
    setConversationToolProfile,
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
  // desktopEnabled is written only by explicit consent in the desktop control.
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
  conv.toolProfile = typeof _normalizeToolProfile === 'function'
    ? _normalizeToolProfile(typeof toolProfile !== 'undefined' ? toolProfile : 'full')
    : 'full';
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
  if (typeof _applyToolProfileUI === 'function') _applyToolProfileUI(conv.toolProfile || 'full');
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
  /* Human Guidance was never reset here, so a new chat silently inherited it
   * from whatever conversation came before — and since entering Plan mode
   * force-enables it (setAgentMode('plan') → _applyHumanGuidanceUI(true)),
   * any single Plan use left it ON for every subsequent new chat. Same
   * class of bug as the Desktop flag above: reset it to the default OFF. */
  _applyHumanGuidanceUI(false);
  if (typeof _applyDisabledToolsUI === 'function') _applyDisabledToolsUI([]);
  if (typeof _applyToolProfileUI === 'function') _applyToolProfileUI('full');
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
    isMobileViewport: () => (typeof isDrawerViewport === 'function' ? isDrawerViewport() : isMobileViewport()),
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
  /* Composer left-edge lock: mirror the rail grant onto .input-inner via
   * ResizeObserver's initial delivery (or synchronously when unavailable) and
   * on every .chat-container resize (sidebar/drawer/window), avoiding a forced
   * synchronous layout flush at boot. */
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
      openFilePicker: () => runtimeScope.openWorkspaceExplorer?.({ initialTab: 'files' }),
      openWorkspaceSearch: () => runtimeScope.openWorkspaceExplorer?.({ initialTab: 'search' }),
      toggleTerminal: () => runtimeScope.toggleWorkspaceTerminal?.(),
      toggleLivePreview: () => runtimeScope.toggleLivePreview?.(),
      openSettings: () => runtimeScope.openSettings?.(),
      toggleSidebar: () => toggleSidebar(),
      toggleConversationDock: () => runtimeScope.toggleConversationDock?.(),
      toggleAttentionCenter: () => runtimeScope.toggleAttentionCenter?.(),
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
