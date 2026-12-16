/* ===== migrated source: ui/popups_turn_nav_proxy.js ===== */
/* Demand-loaded proxy for `chat-popups-nav-runtime.generated.js` (`ui/popups.js`
 * + `ui/turn_nav.js`, ~20 KiB raw with `question-focus.ts`). Keeps selection
 * popups, reply quotes, @-mention chips, and turn navigation off cold boot
 * until a conversation has turns or the user interacts with quotes/refs. */
let _chatPopupsNavLoaded = false;
let _chatPopupsNavLoading = null;
let _turnNavLatestConv = null;

function _ensureChatPopupsNav() {
  if (_chatPopupsNavLoaded) return Promise.resolve();
  if (!_chatPopupsNavLoading) {
    const loader = runtimeScope._loadChatPopupsNavRuntime;
    if (typeof loader !== 'function') return Promise.resolve();
    const pending = Promise.resolve(loader()).then(() => {
      _chatPopupsNavLoaded = true;
    }).catch((error) => {
      if (_chatPopupsNavLoading === pending) _chatPopupsNavLoading = null;
      console.warn('[ChatPopupsNav] lazy load failed:', error);
    });
    _chatPopupsNavLoading = pending;
  }
  return _chatPopupsNavLoading;
}

function _initSelectionPopup() {
  if (typeof document === 'undefined') return;
  const onSelectCandidate = () => {
    if (_chatPopupsNavLoaded) return;
    const sel = window.getSelection?.();
    if (!sel || sel.isCollapsed || !sel.toString().trim()) return;
    const anchor = sel.anchorNode;
    const host = anchor?.nodeType === 1 ? anchor : anchor?.parentElement;
    if (!host?.closest?.('.chat-container')) return;
    document.removeEventListener('mouseup', onSelectCandidate);
    document.removeEventListener('touchend', onSelectCandidate);
    document.removeEventListener('keyup', onSelectCandidate);
    void _ensureChatPopupsNav().then(() => {
      runtimeScope._initSelectionPopupImpl?.();
      document.dispatchEvent(new Event('selectionchange'));
    });
  };
  document.addEventListener('mouseup', onSelectCandidate, { passive: true });
  document.addEventListener('touchend', onSelectCandidate, { passive: true });
  document.addEventListener('keyup', onSelectCandidate, { passive: true });
  retainedCompositionLifecycle.add(() => {
    document.removeEventListener('mouseup', onSelectCandidate);
    document.removeEventListener('touchend', onSelectCandidate);
    document.removeEventListener('keyup', onSelectCandidate);
  });
}

function _addReplyQuote(text) {
  if (_chatPopupsNavLoaded) { runtimeScope._addReplyQuoteImpl?.(text); return; }
  void _ensureChatPopupsNav().then(() => runtimeScope._addReplyQuoteImpl?.(text));
}

function clearReplyQuote() {
  if (_chatPopupsNavLoaded) runtimeScope._clearReplyQuoteImpl?.();
}

function consumePendingReplyQuotes(consumedQuotes) {
  if (_chatPopupsNavLoaded) runtimeScope._consumePendingReplyQuotesImpl?.(consumedQuotes);
}

function getPendingReplyQuotes() {
  return _chatPopupsNavLoaded ? (runtimeScope._getPendingReplyQuotesImpl?.() ?? null) : null;
}

function restorePendingReplyQuotes(quotes) {
  if (!quotes || !quotes.length) return;
  if (_chatPopupsNavLoaded) { runtimeScope._restorePendingReplyQuotesImpl?.(quotes); return; }
  void _ensureChatPopupsNav().then(() => runtimeScope._restorePendingReplyQuotesImpl?.(quotes));
}

function addConvRef(convId, convTitle) {
  if (_chatPopupsNavLoaded) { runtimeScope._addConvRefImpl?.(convId, convTitle); return; }
  void _ensureChatPopupsNav().then(() => runtimeScope._addConvRefImpl?.(convId, convTitle));
}

function consumePendingConvRefs(consumedRefs) {
  if (_chatPopupsNavLoaded) runtimeScope._consumePendingConvRefsImpl?.(consumedRefs);
}

function getPendingConvRefs() {
  return _chatPopupsNavLoaded ? (runtimeScope._getPendingConvRefsImpl?.() ?? null) : null;
}

function restorePendingConvRefs(refs) {
  if (!refs || !refs.length) return;
  if (_chatPopupsNavLoaded) { runtimeScope._restorePendingConvRefsImpl?.(refs); return; }
  void _ensureChatPopupsNav().then(() => runtimeScope._restorePendingConvRefsImpl?.(refs));
}

async function openConversationAtTurn(conversationId, turn) {
  await _ensureChatPopupsNav();
  return runtimeScope.openConversationAtTurn?.(conversationId, turn);
}
runtimeScope.openConversationAtTurn = openConversationAtTurn;

async function openConversationAtQuestion(conversationId, question) {
  await _ensureChatPopupsNav();
  return runtimeScope.openConversationAtQuestion?.(conversationId, question);
}
runtimeScope.openConversationAtQuestion = openConversationAtQuestion;

function buildTurnNav(conv) {
  _turnNavLatestConv = conv;
  if (_chatPopupsNavLoaded) { runtimeScope._buildTurnNavImpl?.(conv); return; }
  const nav = typeof document !== 'undefined' ? document.getElementById('turnNav') : null;
  if (!nav) return;
  const conversationId = conv?._localOnly ? '' : conv?.id || '';
  const state = conversationId
    ? runtimeScope.ConversationTurnStore?.readRuntimeState?.(conversationId)
    : null;
  const hasTurns = Boolean(
    conversationId && ((state?.laneOrder?.main?.length || 0) > 0 || (conv?._serverTurnCount || 0) > 0),
  );
  if (!hasTurns) {
    nav.dataset.empty = 'true';
    return;
  }
  void _ensureChatPopupsNav().then(() => {
    runtimeScope._buildTurnNavImpl?.(_turnNavLatestConv);
  });
}

function updateActiveTurn() {
  if (_chatPopupsNavLoaded) runtimeScope._updateActiveTurnImpl?.();
}
