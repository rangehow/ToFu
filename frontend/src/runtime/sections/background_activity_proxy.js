/* ===== migrated source: background_activity_proxy.js ===== */
/* Demand-loaded proxy for `background-activity-runtime.generated.js` (~37 KiB raw).
 * Loaded post-boot in `preloadIdleFeatures()` or immediately on demand when
 * background agents/commands or swarm activity appear. */
let _bgActivityLoaded = false;
let _bgActivityLoadPromise = null;

function _ensureBackgroundActivityLoaded() {
  if (_bgActivityLoaded) return Promise.resolve();
  if (!_bgActivityLoadPromise) {
    const loader = runtimeScope._loadBackgroundActivityRuntime;
    if (typeof loader !== 'function') return Promise.resolve();
    const pending = Promise.resolve(loader()).then(() => {
      _bgActivityLoaded = true;
    }).catch((error) => {
      if (_bgActivityLoadPromise === pending) _bgActivityLoadPromise = null;
      console.warn('[BackgroundActivity] lazy load failed:', error);
    });
    _bgActivityLoadPromise = pending;
  }
  return _bgActivityLoadPromise;
}

runtimeScope.ensureBackgroundActivityRuntime = _ensureBackgroundActivityLoaded;
runtimeScope.updateBackgroundActivity = (options) => {
  if (_bgActivityLoaded) return;
  if (options && options.refresh === false) return;
  void _ensureBackgroundActivityLoaded().then(() => {
    if (_bgActivityLoaded && runtimeScope._updateBackgroundActivityImpl) {
      runtimeScope._updateBackgroundActivityImpl(options);
    }
  });
};
runtimeScope.backgroundActivitySwarms = () => [];
runtimeScope.readDockAgentItems = () => [];
runtimeScope.readDockBackgroundCommands = () => [];
runtimeScope.renderBackgroundAgents = () => {};
runtimeScope.mountBackgroundAgents = () => {};
runtimeScope.sidebarBackgroundActivityFor = () => null;
