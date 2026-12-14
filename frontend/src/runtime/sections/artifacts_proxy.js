/* ===== migrated source: artifacts_proxy.js ===== */
/* Demand-loaded proxy for the Artifacts side panel (`artifacts-runtime.generated.js`).
 * Keeps conversations with `hasArtifacts === false` from fetching the ~50 KiB
 * artifact viewer + review/delivery presenters on first screen while preserving
 * the exact `runtimeScope.Artifacts` contract and hydration epoch fencing. */
(function () {
  "use strict";

  const _hints = new WeakMap();
  const _epochs = new WeakMap();
  let _loading = null;
  let _loaded = null;

  function _hideFilesButton() {
    const button = document.getElementById("convFilesBtn");
    if (button) button.style.display = "none";
  }

  function _load() {
    if (_loaded) return Promise.resolve(_loaded);
    if (!_loading) {
      const loader = runtimeScope._loadArtifactsRuntime;
      if (typeof loader !== "function") {
        return Promise.reject(new Error("Artifacts runtime loader is unavailable"));
      }
      _loading = Promise.resolve(loader()).then(function () {
        _loaded = runtimeScope.Artifacts;
        return _loaded;
      }, function (err) {
        _loading = null;
        throw err;
      });
    }
    return _loading;
  }

  runtimeScope.Artifacts = {
    open: function (id) {
      return _load().then(function (artifacts) { return artifacts.open(id); });
    },
    closePanel: function () {
      if (_loaded) _loaded.closePanel();
      else if (_loading) void _loading.then(function (artifacts) { artifacts.closePanel(); });
    },
    showLibrary: function () {
      return _load().then(function (artifacts) { return artifacts.showLibrary(); });
    },
    hydrateConversation: async function (conv, hasArtifacts) {
      if (!conv || !conv.id) return;
      const epoch = (_epochs.get(conv) || 0) + 1;
      _epochs.set(conv, epoch);
      _hints.set(conv, hasArtifacts);
      if (!runtimeScope.ConversationSurfacePresentation?.isMounted?.(conv.id)) return;
      if (hasArtifacts === false) {
        _hideFilesButton();
        return;
      }
      const artifacts = await _load();
      if (_epochs.get(conv) !== epoch) return;
      return artifacts.hydrateConversation(conv, _hints.get(conv));
    },
    activateConversation: function (conv) {
      _hideFilesButton();
      if (!conv || !_hints.has(conv) || _hints.get(conv) === false) return;
      const epoch = (_epochs.get(conv) || 0) + 1;
      _epochs.set(conv, epoch);
      void _load().then(function (artifacts) {
        if (_epochs.get(conv) !== epoch) return;
        return artifacts.hydrateConversation(conv, _hints.get(conv));
      });
    },
    refreshConversationFiles: function () {
      _hideFilesButton();
    },
    getConversationFiles: function () {
      return _loaded && typeof _loaded.getConversationFiles === "function"
        ? _loaded.getConversationFiles() : [];
    },
  };
})();
