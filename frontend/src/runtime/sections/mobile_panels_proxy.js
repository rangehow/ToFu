/* ===== migrated source: mobile_panels_proxy.js ===== */
/* Demand-loaded proxy for `mobile-panels-runtime.generated.js`.
 * Desktop sessions never download mobile sheet/portal wiring; phones load it
 * on startup or when the viewport crosses into mobile width. */
(function () {
  "use strict";

  let _mobilePanelsPromise = null;
  let _mobilePanelsLoaded = false;

  function _ensureMobilePanelsRuntime() {
    if (_mobilePanelsLoaded) return Promise.resolve();
    if (!_mobilePanelsPromise) {
      const loader = runtimeScope._loadMobilePanelsRuntime;
      if (typeof loader !== "function") {
        return Promise.reject(new Error("Mobile panels runtime loader is unavailable"));
      }
      _mobilePanelsPromise = Promise.resolve(loader()).then(function () {
        _mobilePanelsLoaded = true;
      }, function (err) {
        _mobilePanelsPromise = null;
        throw err;
      });
    }
    return _mobilePanelsPromise;
  }

  runtimeScope.openMobileTimer = function () {
    return _ensureMobilePanelsRuntime().then(function () {
      if (typeof runtimeScope.openMobileTimer === "function" && _mobilePanelsLoaded) {
        return runtimeScope.openMobileTimer();
      }
    });
  };

  runtimeScope.openMobileFlowPicker = async function () {
    await _ensureMobilePanelsRuntime();
    if (typeof runtimeScope.openMobileFlowPicker === "function" && _mobilePanelsLoaded) {
      return runtimeScope.openMobileFlowPicker();
    }
    return false;
  };

  function _isMobileNow() {
    return typeof runtimeScope.isMobileViewport === "function"
      ? runtimeScope.isMobileViewport()
      : (typeof window !== "undefined" && window.innerWidth <= 768);
  }

  if (_isMobileNow()) {
    void _ensureMobilePanelsRuntime().catch(function () {});
  } else if (typeof window !== "undefined" && typeof window.matchMedia === "function") {
    const mq = window.matchMedia("(max-width: 768px)");
    const onChange = function (e) {
      if (!e.matches) return;
      mq.removeEventListener?.("change", onChange);
      void _ensureMobilePanelsRuntime().catch(function () {});
    };
    mq.addEventListener?.("change", onChange);
  }
})();
