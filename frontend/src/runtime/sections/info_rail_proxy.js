/* ===== migrated source: info_rail_proxy.js ===== */
/* Demand-loaded proxy for `info-rail-runtime.generated.js` (~68 KiB raw with
 * `turn-context-rail`). Keeps `#/world` and empty welcome boots from paying
 * for per-turn context-rail layout/markup until a conversation renders turns
 * or the user focuses the composer. */
(function () {
  'use strict';

  let _loaded = false;
  let _loading = null;
  let _pendingMcp = null;
  let _hasPendingMcp = false;
  let _pendingConvId = undefined;
  let _pendingGit = null;
  let _pendingTodos = null;
  let _pendingTodosOpts = null;
  let _pendingReconciles = [];
  let _needsRerender = false;
  let _needsTrackSchedule = false;

  const _EXPORTED_NAMES = [
    'buildTurnCtxSnapshot',
    'renderTurnCtxNote',
    'reconcileTurnCtxCapsule',
    'applyMcpToolSummary',
    'applyProjectGitState',
    'updateTurnCtxTodos',
    'activateTurnCtxConversation',
    'readLiveTurnCtxTodos',
    'scheduleRailTracks',
  ];

  function _publishGlobals() {
    const target = /** @type {Record<string, unknown>} */ (globalThis);
    for (const name of _EXPORTED_NAMES) {
      if (typeof runtimeScope[name] === 'function') target[name] = runtimeScope[name];
    }
  }

  function _ensureInfoRail() {
    if (_loaded) return Promise.resolve();
    if (!_loading) {
      const loader = runtimeScope._loadInfoRailRuntime;
      if (typeof loader !== 'function') return Promise.resolve();
      const pending = Promise.resolve(loader()).then(() => {
        _loaded = true;
        _publishGlobals();
        if (_hasPendingMcp && typeof runtimeScope.applyMcpToolSummary === 'function') {
          const mcp = _pendingMcp;
          _pendingMcp = null;
          _hasPendingMcp = false;
          runtimeScope.applyMcpToolSummary(mcp);
        }
        if (_pendingConvId !== undefined && typeof runtimeScope.activateTurnCtxConversation === 'function') {
          const cid = _pendingConvId;
          _pendingConvId = undefined;
          runtimeScope.activateTurnCtxConversation(cid);
        }
        if (_pendingGit && typeof runtimeScope.applyProjectGitState === 'function') {
          const git = _pendingGit;
          _pendingGit = null;
          runtimeScope.applyProjectGitState(git);
        }
        if (_pendingTodos && typeof runtimeScope.updateTurnCtxTodos === 'function') {
          const todos = _pendingTodos;
          const opts = _pendingTodosOpts;
          _pendingTodos = null;
          _pendingTodosOpts = null;
          runtimeScope.updateTurnCtxTodos(todos, opts);
        }
        if (_pendingReconciles.length && typeof runtimeScope.reconcileTurnCtxCapsule === 'function') {
          const items = _pendingReconciles.splice(0);
          for (const [snap, fact] of items) runtimeScope.reconcileTurnCtxCapsule(snap, fact);
        }
        if (_needsRerender) {
          _needsRerender = false;
          const cid = runtimeScope.activeConvId;
          if (cid && typeof runtimeScope.requestAuthoritativeConversationRender === 'function') {
            runtimeScope.requestAuthoritativeConversationRender(cid, { force: true, forceScroll: false });
          }
        }
        if (_needsTrackSchedule && typeof runtimeScope.scheduleRailTracks === 'function') {
          _needsTrackSchedule = false;
          runtimeScope.scheduleRailTracks();
        }
      }).catch((error) => {
        if (_loading === pending) _loading = null;
        console.warn('[InfoRail] lazy load failed:', error);
      });
      _loading = pending;
    }
    return _loading;
  }

  runtimeScope._ensureInfoRailRuntime = _ensureInfoRail;

  runtimeScope.buildTurnCtxSnapshot = function () {
    void _ensureInfoRail();
    return null;
  };
  runtimeScope.renderTurnCtxNote = function (snap) {
    if (!snap) return '';
    _needsRerender = true;
    void _ensureInfoRail();
    return { fold: '', rail: '' };
  };
  runtimeScope.reconcileTurnCtxCapsule = function (snap, fact) {
    if (snap && fact) _pendingReconciles.push([snap, fact]);
    void _ensureInfoRail();
    return false;
  };
  runtimeScope.applyMcpToolSummary = function (summary) {
    _pendingMcp = summary;
    _hasPendingMcp = true;
  };
  runtimeScope.applyProjectGitState = function (data) {
    _pendingGit = data;
    if (data && (data.gitBranch || (Array.isArray(data.gitBranches) && data.gitBranches.length))) {
      void _ensureInfoRail();
    }
  };
  runtimeScope.updateTurnCtxTodos = function (raw, opts) {
    _pendingTodos = raw;
    _pendingTodosOpts = opts;
    if (raw && ((Array.isArray(raw) && raw.length) || (Array.isArray(raw.todos) && raw.todos.length))) {
      void _ensureInfoRail();
    }
    return false;
  };
  runtimeScope.activateTurnCtxConversation = function (convId) {
    _pendingConvId = convId;
    _pendingTodos = null;
    _pendingTodosOpts = null;
    if (convId) void _ensureInfoRail();
  };
  runtimeScope.readLiveTurnCtxTodos = function () {
    return [];
  };
  runtimeScope.scheduleRailTracks = function () {
    if (typeof document !== 'undefined' && document.querySelector('.turn-ctx')) {
      _needsTrackSchedule = true;
      void _ensureInfoRail();
    }
  };

  // Warm the context-rail chunk when the user focuses the composer so the
  // very first send captures a full send-time context snapshot synchronously.
  if (typeof document !== 'undefined') {
    const warmOnFocus = (ev) => {
      if (ev.target && ev.target.id === 'userInput') {
        document.removeEventListener('focusin', warmOnFocus, true);
        void _ensureInfoRail();
      }
    };
    document.addEventListener('focusin', warmOnFocus, true);
    if (typeof retainedCompositionLifecycle !== 'undefined') {
      retainedCompositionLifecycle.add(() => document.removeEventListener('focusin', warmOnFocus, true));
    }
  }
})();
