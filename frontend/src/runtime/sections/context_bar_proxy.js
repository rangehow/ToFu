/* ===== migrated source: context_bar_proxy.js ===== */
/* Demand-loaded proxy for `context-bar-runtime.generated.js` (~54 KiB raw with
 * `context-meter.ts` and `scheduled-compaction.ts`). Keeps `#/world` and empty
 * welcome sessions from downloading context-gauge/compaction UI until a
 * conversation with turns activates or manual compaction is invoked. */
(function () {
  'use strict';

  let _loaded = false;
  let _loading = null;

  const _EXPORTED_NAMES = [
    'updateContextBar',
    'flashGaugeForArchive',
    '_resolveContextLimit',
    '_resolveContextProfile',
    'runManualCompaction',
    'contextUsageSummary',
  ];

  function _publishGlobals() {
    const target = /** @type {Record<string, unknown>} */ (globalThis);
    for (const name of _EXPORTED_NAMES) {
      if (typeof runtimeScope[name] === 'function') target[name] = runtimeScope[name];
    }
  }

  function _resolveContextProfile(modelId, providerId) {
    const p = runtimeScope._contextPolicy || null;
    const unknown = { window: null, source: 'unknown', exact: false };
    if (!p || !modelId || !p.per_model) return unknown;
    const key = (providerId || '') + '::' + modelId;
    const value = p.per_model[key] != null ? p.per_model[key] : p.per_model[modelId];
    if (value && typeof value === 'object') return value;
    if (Number(value) > 0) return { window: Number(value), source: 'legacy', exact: false };
    if (Number(p.default_limit) > 0) {
      return { window: Number(p.default_limit), source: 'legacy_default', exact: false };
    }
    return unknown;
  }

  function _resolveContextLimit(modelId, providerId) {
    return _resolveContextProfile(modelId, providerId).window;
  }

  function _ensureContextBar() {
    if (_loaded) return Promise.resolve();
    if (!_loading) {
      const loader = runtimeScope._loadContextBarRuntime;
      if (typeof loader !== 'function') return Promise.resolve();
      const pending = Promise.resolve(loader()).then(() => {
        _loaded = true;
        _publishGlobals();
      }).catch((error) => {
        if (_loading === pending) _loading = null;
        console.warn('[ContextBar] lazy load failed:', error);
      });
      _loading = pending;
    }
    return _loading;
  }

  function _activeConvHasActivity() {
    const cid = runtimeScope.activeConvId;
    if (!cid || typeof getConvById !== 'function') return false;
    const conv = getConvById(cid);
    if (!conv || conv._localOnly) return false;
    const ordered = runtimeScope.ConversationTurnRead?.ordered?.(conv);
    if (Array.isArray(ordered) && ordered.length > 0) return true;
    if (Number(conv._serverTurnCount || 0) > 0) return true;
    const hist = typeof getCompactionHistory === 'function' ? getCompactionHistory(cid) : null;
    return Array.isArray(hist) && hist.length > 0;
  }

  runtimeScope._resolveContextProfile = _resolveContextProfile;
  runtimeScope._resolveContextLimit = _resolveContextLimit;

  runtimeScope.updateContextBar = function () {
    if (!_activeConvHasActivity()) {
      const bar = typeof document !== 'undefined' ? document.getElementById('contextHealthBar') : null;
      if (bar) bar.hidden = true;
      return;
    }
    void _ensureContextBar().then(() => {
      if (_loaded && typeof runtimeScope.updateContextBar === 'function') {
        runtimeScope.updateContextBar();
      }
    });
  };

  runtimeScope.flashGaugeForArchive = function (archiveId) {
    if (archiveId == null) return;
    void _ensureContextBar().then(() => {
      if (_loaded && typeof runtimeScope.flashGaugeForArchive === 'function') {
        runtimeScope.flashGaugeForArchive(archiveId);
      }
    });
  };

  runtimeScope.runManualCompaction = function (convId) {
    return _ensureContextBar().then(() => {
      if (_loaded && typeof runtimeScope.runManualCompaction === 'function') {
        return runtimeScope.runManualCompaction(convId);
      }
    });
  };

  runtimeScope.contextUsageSummary = function () {
    const cid = runtimeScope.activeConvId;
    const conv = cid && typeof getConvById === 'function' ? getConvById(cid) : null;
    const model = (conv && conv.model) || (config && config.model) || serverModel || '';
    const provider = (conv && conv.provider_id) || (config && config.provider_id) || '';
    const profile = _resolveContextProfile(model, provider);
    const limit = profile.window;
    const known = Number(limit) > 0;
    if (_activeConvHasActivity()) void _ensureContextBar();
    return {
      used: 0,
      limit,
      zone: known ? 'ok' : 'unknown',
      pctRaw: 0,
      pct: known ? 0 : null,
      source: profile.source || 'unknown',
      exact: profile.exact === true,
      known,
      hasUsage: false,
      compactions: 0,
      systemTokens: null,
      cachedTokens: null,
      historyTokens: null,
      headroomTokens: null,
      tokensPerSec: null,
      sessionCostUsd: null,
    };
  };
})();
