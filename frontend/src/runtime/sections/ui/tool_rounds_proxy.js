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
