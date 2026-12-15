/* ===== migrated source: presence_proxy.js ===== */
/* Thin startup proxy for the lazy `presence` runtime bundle (`presence.js` +
 * project-coordination-surface, global-router, router-watchdog,
 * coordinator-conversation-group). Keeps ~114 KiB of coordination/router UI
 * out of the critical startup bundle while hydrating immediately on first
 * presence refresh or coordination interaction. */
let _presenceRuntimePromise = null;

function _ensurePresenceRuntime() {
  if (runtimeScope.__presenceWired) return Promise.resolve();
  if (!_presenceRuntimePromise) {
    const loader = runtimeScope._loadPresenceRuntime;
    if (typeof loader !== 'function') return Promise.resolve();
    _presenceRuntimePromise = Promise.resolve()
      .then(() => loader())
      .catch((error) => {
        _presenceRuntimePromise = null;
        console.warn('[presence] lazy runtime load failed:', error);
      });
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
    void _ensurePresenceRuntime();
  };
  runtimeScope.observeCoordinatorProgress = (progress) => {
    void _ensurePresenceRuntime().then(() => {
      if (runtimeScope.__presenceWired) runtimeScope.observeCoordinatorProgress?.(progress);
    });
  };
  runtimeScope.recoverProjectCoordination = () => {
    void _ensurePresenceRuntime().then(() => {
      if (runtimeScope.__presenceWired) runtimeScope.recoverProjectCoordination?.();
    });
  };
  runtimeScope.ensureRouterWatchdogConversation = () => (
    _ensurePresenceRuntime().then(() => (
      runtimeScope.__presenceWired ? runtimeScope.ensureRouterWatchdogConversation?.() : undefined
    ))
  );
}
