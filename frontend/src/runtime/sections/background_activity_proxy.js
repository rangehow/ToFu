/* ===== migrated source: background_activity_proxy.js ===== */
/* Demand-loaded proxy for `background-activity-runtime.generated.js` (~37 KiB raw).
 * Loaded post-boot in `preloadIdleFeatures()` or immediately on demand when
 * background agents/commands or swarm activity appear. */
let _bgActivityLoaded = false;
let _bgActivityLoadPromise = null;
let _bgActivityDeferred = false;
let _bgActivityDeferredOptions;

function _bgActivityHidesClassicChrome() {
  return typeof _worldHidesClassicChrome === 'function' && _worldHidesClassicChrome();
}

function _flushDeferredBackgroundActivity() {
  if (!_bgActivityDeferred || !_bgActivityLoaded || _bgActivityHidesClassicChrome()) return;
  const options = _bgActivityDeferredOptions;
  _bgActivityDeferred = false;
  _bgActivityDeferredOptions = undefined;
  if (typeof runtimeScope._updateBackgroundActivityImpl === 'function') {
    runtimeScope._updateBackgroundActivityImpl(options);
  }
}

function _ensureBackgroundActivityLoaded() {
  if (_bgActivityLoaded) {
    _flushDeferredBackgroundActivity();
    return Promise.resolve();
  }
  if (_bgActivityHidesClassicChrome()) return Promise.resolve();
  if (!_bgActivityLoadPromise) {
    const loader = runtimeScope._loadBackgroundActivityRuntime;
    if (typeof loader !== 'function') return Promise.resolve();
    const pending = Promise.resolve(loader()).then(() => {
      _bgActivityLoaded = true;
      _flushDeferredBackgroundActivity();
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
  if (_bgActivityHidesClassicChrome()) {
    _bgActivityDeferred = true;
    _bgActivityDeferredOptions = options;
    return;
  }
  _bgActivityDeferred = false;
  _bgActivityDeferredOptions = undefined;
  void _ensureBackgroundActivityLoaded().then(() => {
    if (!_bgActivityLoaded) return;
    if (_bgActivityHidesClassicChrome()) {
      _bgActivityDeferred = true;
      _bgActivityDeferredOptions = options;
      return;
    }
    if (runtimeScope._updateBackgroundActivityImpl) {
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
