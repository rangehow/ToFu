// @ts-check
/* Generated lazy retained runtime: chat-popups-nav. Do not edit directly. */
import { featureRegistry as runtimeScope } from '../feature-registry';
import { t } from '../i18n/index';
import { findQuestionFocus } from '../conversation/application/question-focus';

const _getChatContainer = runtimeScope._getChatContainer;
if (typeof _getChatContainer !== 'function') throw new Error('chat-popups-nav runtime dependency is unavailable: _getChatContainer');
const getActiveConv = runtimeScope.getActiveConv;
if (typeof getActiveConv !== 'function') throw new Error('chat-popups-nav runtime dependency is unavailable: getActiveConv');
const loadConversation = runtimeScope.loadConversation;
if (typeof loadConversation !== 'function') throw new Error('chat-popups-nav runtime dependency is unavailable: loadConversation');
const loadLazyFeature = runtimeScope.loadLazyFeature;
if (typeof loadLazyFeature !== 'function') throw new Error('chat-popups-nav runtime dependency is unavailable: loadLazyFeature');
const promptNewBranch = runtimeScope.promptNewBranch;
if (typeof promptNewBranch !== 'function') throw new Error('chat-popups-nav runtime dependency is unavailable: promptNewBranch');
const showToast = runtimeScope.showToast;
if (typeof showToast !== 'function') throw new Error('chat-popups-nav runtime dependency is unavailable: showToast');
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
    runtimeScope._registerCompositionCleanup?.(_selectionPopup.destroy);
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
  runtimeScope._registerCompositionCleanup?.(() => {
    document.removeEventListener('mouseup', onSelectCandidate);
    document.removeEventListener('touchend', onSelectCandidate);
    document.removeEventListener('keyup', onSelectCandidate);
    _selectionPopupTriggerAttached = false;
  });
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
    const convs = Array.isArray(runtimeScope.conversations) ? runtimeScope.conversations : [];
    const localConv = convs.find(c => c.id === ref.id);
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

runtimeScope._initSelectionPopupImpl = _initSelectionPopup;
runtimeScope._addReplyQuoteImpl = _addReplyQuote;
runtimeScope._clearReplyQuoteImpl = clearReplyQuote;
runtimeScope._consumePendingReplyQuotesImpl = consumePendingReplyQuotes;
runtimeScope._getPendingReplyQuotesImpl = getPendingReplyQuotes;
runtimeScope._restorePendingReplyQuotesImpl = restorePendingReplyQuotes;
runtimeScope._addConvRefImpl = addConvRef;
runtimeScope._consumePendingConvRefsImpl = consumePendingConvRefs;
runtimeScope._getPendingConvRefsImpl = getPendingConvRefs;
runtimeScope._restorePendingConvRefsImpl = restorePendingConvRefs;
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

runtimeScope._scrollToTurnImpl = scrollToTurn;
runtimeScope._buildTurnNavImpl = buildTurnNav;
runtimeScope._updateActiveTurnImpl = updateActiveTurn;

// BEGIN GENERATED LAZY RUNTIME PORTS — chat-popups-nav
// END GENERATED LAZY RUNTIME PORTS
// BEGIN GENERATED LAZY RUNTIME ACTIONS — chat-popups-nav
// END GENERATED LAZY RUNTIME ACTIONS
