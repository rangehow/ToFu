/* ===== migrated source: export-images.js ===== */
/* Lazy adapter for phone-screen image export (frontend/src/features/export-images.ts). */
const ExportImages = (() => {
  function _ports() {
    return {
      getActiveConv: () => (typeof getActiveConv === 'function' ? getActiveConv() : null),
      getTurn: (convId, turnId) => runtimeScope.ConversationTurnStore
        ?.ensureRuntimeStore?.(convId)?.getState?.().turnsById?.[turnId],
      icon: (name, size) => (typeof Icon === 'function' ? Icon(name, size) : ''),
      showToast: (iconOrMsg, title, detail) => {
        if (typeof showToast === 'function') showToast(iconOrMsg, title, detail);
      },
    };
  }
  function _load() {
    return loadLazyFeature('exportImages', () => import('../features/export-images'));
  }
  return {
    exportMessage: (turnId) => _load().then((mod) => mod.exportMessage(turnId, _ports())),
    exportMessageWithPreview: (turnId) => _load().then((mod) => mod.exportMessageWithPreview(turnId, _ports())),
  };
})();
