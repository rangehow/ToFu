/* ===== migrated source: ui/workunit_tracker.js ===== */
/* Explicit composition ports only. Work-unit tracker loads on demand when a
 * `.ptool-work-card` actually mounts in the conversation. */
let _workUnitCards = null;
let _workUnitTrackerPromise = null;
function _wuScanSoon() {
  if (_workUnitCards) {
    _workUnitCards.demand();
    return;
  }
  if (!_workUnitTrackerPromise) {
    const pending = Promise.resolve(loadWorkUnitTrackerModule()).then(({ createWorkUnitTracker }) => {
      if (!_workUnitCards) {
        _workUnitCards = createWorkUnitTracker({
          document,
          text: (key, fallback) => t(key, fallback),
          ownerId: () => runtimeScope._currentUserId,
          getSnapshot: id => Api.tasks.workUnitSnapshot(id),
          humanResponse: (id, response) => Api.chat.humanResponse(id, response),
          abort: id => Api.tasks.abort(id),
          scenes: id => Api.motion.scenes(id),
          regenerate: (id, scene) => Api.motion.regenScene(id, scene),
          resolveUrl: path => resolveWorkUnitResourceUrl(path),
          sceneFileUrl: (id, scene) => Api.motion.sceneFileUrl(id, scene),
          openSlides: (id, page, total) => runtimeScope.openSlidesEditor?.(id, page, total),
          prefill: message => _wuFillComposer(message),
          notify: (title, body) => { if (typeof showToast === 'function') showToast('', title, body, 2600); },
        });
        retainedCompositionLifecycle.add(() => _workUnitCards?.dispose());
      }
      _workUnitCards.demand();
    }).catch((error) => {
      if (_workUnitTrackerPromise === pending) _workUnitTrackerPromise = null;
      throw error;
    });
    _workUnitTrackerPromise = pending;
  }
}
function _wuFillComposer(message) {
  prefillWorkUnitComposer(document, message, () => updateSendButton());
}
runtimeScope.TofuComposerPrefill = _wuFillComposer;
