/* ===== migrated source: presence_proxy.js ===== */
/* Thin startup proxy for the lazy `presence` runtime bundle (`presence.js` +
 * project-coordination-surface, global-router, router-watchdog,
 * coordinator-conversation-group). Keeps ~114 KiB of coordination/router UI
 * out of the critical startup bundle while hydrating immediately on first
 * presence refresh or coordination interaction. */
let _presenceRuntimePromise = null;
let _presenceProxyDeferred = false;
let _presenceProxyRecoverDeferred = false;
const _presenceProxyPendingProgress = new Map();
let _presenceProxyObserve = null;
let _presenceProxyRecover = null;

function _presenceProxyHidesClassicChrome() {
  return typeof _worldHidesClassicChrome === 'function' && _worldHidesClassicChrome();
}

function _presenceProxyProgressKey(progress) {
  if (!progress || typeof progress !== 'object') return '__latest__';
  const project = typeof progress.projectPath === 'string'
    ? progress.projectPath.replace(/[/\\]+$/, '')
    : '';
  const conv = typeof progress.conversationId === 'string' ? progress.conversationId : '';
  const binding = Number.isInteger(progress.bindingRevision) ? String(progress.bindingRevision) : '';
  return (project || conv || binding) ? `${project}\0${conv}\0${binding}` : '__latest__';
}

function _recordPresenceProxyProgress(progress) {
  if (!progress) return;
  const key = _presenceProxyProgressKey(progress);
  const existing = _presenceProxyPendingProgress.get(key);
  if (existing && Number.isInteger(existing.revision) && Number.isInteger(progress.revision)
      && progress.revision < existing.revision) {
    return;
  }
  _presenceProxyPendingProgress.set(key, progress);
}

function _drainPresenceProxy() {
  const pendingProgress = _presenceProxyPendingProgress.size > 0
    ? Array.from(_presenceProxyPendingProgress.values())
    : [];
  const shouldRecover = _presenceProxyRecoverDeferred;
  _presenceProxyDeferred = false;
  _presenceProxyRecoverDeferred = false;
  _presenceProxyPendingProgress.clear();
  const observe = runtimeScope.observeCoordinatorProgress;
  if (typeof observe === 'function' && observe !== _presenceProxyObserve) {
    for (let i = 0; i < pendingProgress.length; i += 1) {
      observe(pendingProgress[i]);
    }
  }
  const recover = runtimeScope.recoverProjectCoordination;
  if (shouldRecover && typeof recover === 'function' && recover !== _presenceProxyRecover) {
    recover();
  }
}

function _ensurePresenceRuntime() {
  if (runtimeScope.__presenceWired) {
    _drainPresenceProxy();
    return Promise.resolve();
  }
  if (!_presenceRuntimePromise) {
    const loader = runtimeScope._loadPresenceRuntime;
    if (typeof loader !== 'function') return Promise.resolve();
    _presenceRuntimePromise = Promise.resolve()
      .then(() => loader())
      .then(
        () => {
          if (runtimeScope.__presenceWired) _drainPresenceProxy();
        },
        (error) => {
          _presenceRuntimePromise = null;
          if (_presenceProxyRecoverDeferred || _presenceProxyPendingProgress.size > 0) {
            _presenceProxyDeferred = true;
          }
          console.warn('[presence] lazy runtime load failed:', error);
        },
      );
  }
  return _presenceRuntimePromise;
}

if (!runtimeScope.__presenceWired) {
  runtimeScope.isCoordinatorConversation = () => false;
  runtimeScope.coordinatorRoleForConversation = (id) => (
    typeof id === 'string' && id.startsWith('coordinator-') ? 'lead' : null
  );
  runtimeScope.routerConversationIds = () => [];
  runtimeScope.presenceRefresh = () => {
    // Keep the ~114 KiB presence bundle and its eager /router, /watchdog, and
    // paginated /coordination/conversations reads idle while `#/world` hides
    // classic chat chrome. Leaving `#/world` or opening docked chat flushes it.
    if (_presenceProxyHidesClassicChrome()) {
      _presenceProxyDeferred = true;
      return;
    }
    void _ensurePresenceRuntime();
  };
  runtimeScope.flushDeferredPresence = () => {
    if (_presenceProxyHidesClassicChrome()) return;
    runtimeScope.flushDeferredVoice?.();
    runtimeScope.flushDeferredBusyWakes?.();
    if (typeof runtimeScope.ensureBackgroundActivityRuntime === 'function') {
      void runtimeScope.ensureBackgroundActivityRuntime();
    }
    if (_presenceProxyDeferred || _presenceProxyRecoverDeferred || _presenceProxyPendingProgress.size > 0) {
      void _ensurePresenceRuntime();
    }
  };
  _presenceProxyObserve = (progress) => {
    if (runtimeScope.__presenceWired) {
      if (typeof runtimeScope.observeCoordinatorProgress === 'function'
          && runtimeScope.observeCoordinatorProgress !== _presenceProxyObserve) {
        runtimeScope.observeCoordinatorProgress(progress);
      }
      return;
    }
    if (!progress) return;
    _recordPresenceProxyProgress(progress);
    if (_presenceProxyHidesClassicChrome()) {
      _presenceProxyDeferred = true;
      return;
    }
    void _ensurePresenceRuntime();
  };
  _presenceProxyRecover = () => {
    if (runtimeScope.__presenceWired) {
      if (typeof runtimeScope.recoverProjectCoordination === 'function'
          && runtimeScope.recoverProjectCoordination !== _presenceProxyRecover) {
        runtimeScope.recoverProjectCoordination();
      }
      return;
    }
    _presenceProxyRecoverDeferred = true;
    if (_presenceProxyHidesClassicChrome()) {
      _presenceProxyDeferred = true;
      return;
    }
    void _ensurePresenceRuntime();
  };
  runtimeScope.observeCoordinatorProgress = _presenceProxyObserve;
  runtimeScope.recoverProjectCoordination = _presenceProxyRecover;
  runtimeScope.ensureRouterWatchdogConversation = () => (
    _ensurePresenceRuntime().then(() => (
      runtimeScope.__presenceWired ? runtimeScope.ensureRouterWatchdogConversation?.() : undefined
    ))
  );
}
