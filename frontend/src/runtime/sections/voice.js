/* ===== migrated source: voice.js ===== */
/* Demand-loaded voice boot/action bridge. Behavior and disposal live in
 * `features/voice-input.ts` and `features/voice/audio-capabilities.ts`, kept
 * off the first-paint startup bundle and loaded post-boot / on click. */
let _voiceModule = null;
let _voiceModulePromise = null;
let _voiceDestroyed = false;
let _pendingAudioRoutingRevision = null;

function _ensureVoiceModule() {
  if (_voiceDestroyed) return Promise.resolve(null);
  if (_voiceModule) return Promise.resolve(_voiceModule);
  if (!_voiceModulePromise) {
    _voiceModulePromise = Promise.all([
      loadLazyFeature('voiceInput', () => import('../features/voice-input')),
      import('../features/voice/audio-capabilities'),
    ]).then(([voiceMod, audioMod]) => {
      if (_voiceDestroyed) return null;
      _voiceModule = { voice: voiceMod, audio: audioMod };
      if (_pendingAudioRoutingRevision !== null) {
        const rev = _pendingAudioRoutingRevision;
        _pendingAudioRoutingRevision = null;
        void audioMod.audioCapabilities.routingAccepted(rev);
      }
      return _voiceModule;
    }).catch((error) => {
      _voiceModulePromise = null;
      console.warn('[Voice] lazy load failed:', error);
      return null;
    });
  }
  return _voiceModulePromise;
}

runtimeScope.initVoiceInput = () => {
  if (_voiceDestroyed) return;
  const run = () => {
    void _ensureVoiceModule().then((bundle) => {
      if (!_voiceDestroyed) bundle?.voice?.initVoiceInput?.();
    });
  };
  if (typeof window !== 'undefined' && typeof window.requestIdleCallback === 'function') {
    window.requestIdleCallback(run, { timeout: 2500 });
  } else {
    setTimeout(run, 600);
  }
};
runtimeScope.toggleVoiceInput = () => {
  void _ensureVoiceModule().then((bundle) => {
    if (_voiceDestroyed || !bundle) return;
    bundle.voice.initVoiceInput();
    bundle.voice.toggleVoiceInput();
  });
};
runtimeScope._audioCapabilitiesRoutingAccepted = (revision) => {
  if (_voiceModule) {
    void _voiceModule.audio.audioCapabilities.routingAccepted(revision);
    return;
  }
  _pendingAudioRoutingRevision = revision;
};
retainedCompositionLifecycle.add(() => {
  _voiceDestroyed = true;
  _voiceModule?.voice?.destroyVoiceInput?.();
});
