/* ===== migrated source: diag_collect_proxy.js ===== */
/* Demand-loaded proxy for `diag_collect.js` inside `diag-boot-runtime.generated.js`.
 * Always prefers `window.TofuModules.collectDiagnostics()` first and falls back
 * to the lazy legacy collector only when needed. */
runtimeScope.__tofuCollectDiagnostics = function () {
  const modern = window.TofuModules && window.TofuModules.collectDiagnostics;
  const fallback = () => {
    const load = runtimeScope._loadDiagBootRuntime;
    if (typeof load === 'function') {
      return Promise.resolve(load()).then(() => (
        typeof runtimeScope._collectDiagnosticsLegacyImpl === 'function'
          ? runtimeScope._collectDiagnosticsLegacyImpl()
          : JSON.stringify({ collectedAt: new Date().toISOString(), error: 'legacy collector unavailable' })
      ));
    }
    return Promise.resolve(JSON.stringify({ collectedAt: new Date().toISOString(), error: 'diagnostics loader unavailable' }));
  };
  if (typeof modern === 'function') {
    try {
      return Promise.resolve(modern.call(window.TofuModules)).catch(fallback);
    } catch (_) {
      return fallback();
    }
  }
  return fallback();
};
