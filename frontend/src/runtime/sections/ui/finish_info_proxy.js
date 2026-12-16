/* ===== migrated source: ui/finish_info_proxy.js ===== */
/* Demand-loaded proxy for `finish-info-runtime.generated.js` (~39 KiB raw).
 * Retains the tiny `_costCtxByTurnId` map and `clearFinishInfoPresentation`
 * synchronously for `cost-popover` and turn teardown while deferring the full
 * finish-bar/quota/waiting-on renderer until a conversation actually has turns. */
const _CP_WARN_SVG = '<svg class="cp-ico" width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M10.29 3.86 1.82 18a2 2 0 0 0 1.71 3h16.94a2 2 0 0 0 1.71-3L13.71 3.86a2 2 0 0 0-3.42 0z"/><line x1="12" y1="9" x2="12" y2="13"/><line x1="12" y1="17" x2="12.01" y2="17"/></svg>';
var _costCtxByTurnId = new Map();

function clearFinishInfoPresentation(turnIds) {
  for (const turnId of turnIds || []) _costCtxByTurnId.delete(turnId);
}

let _finishInfoLoaded = false;
let _finishInfoLoading = null;
const _finishInfoPendingConvs = new Set();

function _ensureFinishInfoRuntime() {
  if (_finishInfoLoaded) return Promise.resolve();
  if (!_finishInfoLoading) {
    const loader = runtimeScope._loadFinishInfoRuntime;
    if (typeof loader !== 'function') return Promise.resolve();
    const pending = Promise.resolve(loader()).then(() => {
      _finishInfoLoaded = true;
      const toRender = [..._finishInfoPendingConvs];
      _finishInfoPendingConvs.clear();
      const activeId = runtimeScope.activeConvId;
      if (activeId && toRender.includes(activeId)
          && typeof runtimeScope.requestAuthoritativeConversationRender === 'function') {
        runtimeScope.requestAuthoritativeConversationRender(activeId, { force: true, forceScroll: false });
      }
    }).catch((error) => {
      if (_finishInfoLoading === pending) _finishInfoLoading = null;
      console.warn('[FinishInfo] lazy load failed:', error);
    });
    _finishInfoLoading = pending;
  }
  return _finishInfoLoading;
}

runtimeScope._ensureFinishInfoRuntime = _ensureFinishInfoRuntime;

function renderFinishInfo(msg, turnId) {
  if (_finishInfoLoaded && typeof runtimeScope.renderFinishInfo === 'function') {
    return runtimeScope.renderFinishInfo(msg, turnId);
  }
  const cid = (msg && msg._conversationId) || runtimeScope.activeConvId;
  if (cid) _finishInfoPendingConvs.add(cid);
  void _ensureFinishInfoRuntime();
  return '';
}
