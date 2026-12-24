/* ===== migrated source: core/debug_state.js ===== */
/* Lean cold-boot diagnostics proxy; owner + crash journal + responsiveness
 * monitor wiring live in lazy `diag-boot-runtime.generated.js` (`core/debug_boot.js`)
 * loaded post-boot or on first client error. */
let _debugRuntimeOwner = null;
let _debugBootPromise = null;
let _debugRuntimeDisposed = false;
let _bootReadySeen = false;
const _earlyDiagRing = [];
const _pendingClientErrors = [];
const _pendingDebugSnapshots = [];
const _earlyDebugCache = Object.create(null);
const _earlyDebugRequests = Object.create(null);
runtimeScope.__tofuDiagRing = _earlyDiagRing;

const _onEarlyWindowError = (event) => {
  if (_debugRuntimeOwner) return;
  _reportClientError(`[uncaught] ${String(event?.message ?? '')}`, {
    source: event?.filename,
    line: event?.lineno,
    col: event?.colno,
    stack: String(event?.error?.stack ?? '').slice(0, 1000),
  });
};
const _onEarlyUnhandledRejection = (event) => {
  if (_debugRuntimeOwner) return;
  const reason = event?.reason;
  _reportClientError(`[unhandledRejection] ${String(reason?.message ?? reason ?? 'unknown')}`, {
    stack: String(reason?.stack ?? '').slice(0, 1000),
  });
};

const _debugBootBridge = {
  attached: false,
  getOwner: () => _debugRuntimeOwner,
  isDisposed: () => _debugRuntimeDisposed,
  bootReadySeen: () => _bootReadySeen,
  getVisible: () => Boolean(debugVisible),
  setVisible: (value) => { debugVisible = Boolean(value); },
  ensureDebugRuntimeOwner: null,
  startResponsiveness: null,
  onBootReady: null,
  noteContext: null,
  disposeResponsiveness: null,
  installOwner(owner) {
    if (typeof window !== 'undefined' && typeof window.removeEventListener === 'function') {
      window.removeEventListener('error', _onEarlyWindowError);
      window.removeEventListener('unhandledrejection', _onEarlyUnhandledRejection);
    }
    if (_earlyDiagRing.length) {
      owner.diagnosticRing.push(..._earlyDiagRing);
      if (owner.diagnosticRing.length > 80) {
        owner.diagnosticRing.splice(0, owner.diagnosticRing.length - 80);
      }
    }
    runtimeScope.__tofuDiagRing = owner.diagnosticRing;
    Object.assign(owner.shellState.cache, _earlyDebugCache);
    Object.assign(owner.shellState.requests, _earlyDebugRequests);
    _debugRuntimeOwner = owner;
    while (_pendingDebugSnapshots.length) {
      const [taskId, snapshot] = _pendingDebugSnapshots.shift();
      owner.shellState.recordSnapshot(taskId, snapshot);
    }
    while (_pendingClientErrors.length) {
      const [msg, extra] = _pendingClientErrors.shift();
      owner.reportClientError(msg, extra);
    }
  },
};
runtimeScope._debugBootBridge = _debugBootBridge;

function _ensureDiagBoot() {
  if (_debugRuntimeDisposed) return Promise.resolve(null);
  if (_debugBootBridge.attached) return Promise.resolve(_debugBootBridge);
  if (!_debugBootPromise) {
    const loader = runtimeScope._loadDiagBootRuntime;
    if (typeof loader !== 'function') return Promise.resolve(null);
    const pending = Promise.resolve(loader()).then(() => _debugBootBridge).catch((error) => {
      if (_debugBootPromise === pending) _debugBootPromise = null;
      console.warn('[DebugBoot] lazy load failed:', error);
      return null;
    });
    _debugBootPromise = pending;
  }
  return _debugBootPromise;
}

function _ensureDebugRuntimeOwner() {
  if (_debugRuntimeOwner) return Promise.resolve(_debugRuntimeOwner);
  return _ensureDiagBoot().then((bridge) => (
    bridge && typeof bridge.ensureDebugRuntimeOwner === 'function'
      ? bridge.ensureDebugRuntimeOwner()
      : null
  ));
}

if (typeof window !== 'undefined' && typeof window.addEventListener === 'function') {
  window.addEventListener('error', _onEarlyWindowError);
  window.addEventListener('unhandledrejection', _onEarlyUnhandledRejection);
}

const _onBootReadyForCrashes = () => {
  _bootReadySeen = true;
  _debugBootBridge.onBootReady?.();
};
window.addEventListener('tofu:boot-ready', _onBootReadyForCrashes);

retainedCompositionLifecycle.add(() => {
  _debugRuntimeDisposed = true;
  window.removeEventListener('tofu:boot-ready', _onBootReadyForCrashes);
  if (typeof window !== 'undefined' && typeof window.removeEventListener === 'function') {
    window.removeEventListener('error', _onEarlyWindowError);
    window.removeEventListener('unhandledrejection', _onEarlyUnhandledRejection);
  }
  _debugBootBridge.disposeResponsiveness?.();
  _debugRuntimeOwner?.dispose();
  _debugRuntimeOwner = null;
});

function debugLog(message, level = 'INFO') {
  if (_debugRuntimeOwner) {
    _debugRuntimeOwner.debugLog(message, level);
    return;
  }
  console.log(`[${level}]`, message);
  const line = `[${new Date().toISOString()}] [${level}] ${String(message ?? '').slice(0, 4000)}`;
  _earlyDiagRing.push(line);
  if (_earlyDiagRing.length > 80) _earlyDiagRing.shift();
}

function _reportClientError(message, extra) {
  if (_debugRuntimeOwner) {
    _debugRuntimeOwner.reportClientError(message, extra);
    return;
  }
  _pendingClientErrors.push([message, extra]);
  void _ensureDebugRuntimeOwner();
}

function _safeClipboardWrite(text) {
  if (_debugRuntimeOwner) return _debugRuntimeOwner.safeClipboardWrite(text);
  const value = String(text ?? '');
  const clipboard = typeof navigator !== 'undefined' ? navigator.clipboard : null;
  if (clipboard?.writeText) {
    return clipboard.writeText(value).catch(() =>
      _ensureDebugRuntimeOwner().then((owner) => owner?.safeClipboardWrite(value)));
  }
  return _ensureDebugRuntimeOwner().then((owner) => owner?.safeClipboardWrite(value));
}

function _riTaskIdForRound(round) {
  if (_debugRuntimeOwner) return _debugRuntimeOwner.taskIdForRound(round);
  if (round && typeof round === 'object') {
    const direct = round.taskId ?? round._taskId;
    if (direct) return String(direct);
  }
  return '';
}

const DebugShellState = Object.freeze({
  get activeConversationId() {
    return _debugRuntimeOwner ? _debugRuntimeOwner.shellState.activeConversationId : activeConvId;
  },
  get conversations() {
    return _debugRuntimeOwner ? _debugRuntimeOwner.shellState.conversations : conversations;
  },
  get config() {
    return _debugRuntimeOwner ? _debugRuntimeOwner.shellState.config : config;
  },
  get visible() {
    return _debugRuntimeOwner ? _debugRuntimeOwner.shellState.visible : Boolean(debugVisible);
  },
  set visible(value) {
    if (_debugRuntimeOwner) _debugRuntimeOwner.shellState.visible = Boolean(value);
    else debugVisible = Boolean(value);
  },
  get cache() {
    return _debugRuntimeOwner ? _debugRuntimeOwner.shellState.cache : _earlyDebugCache;
  },
  get requests() {
    return _debugRuntimeOwner ? _debugRuntimeOwner.shellState.requests : _earlyDebugRequests;
  },
  recordSnapshot(taskId, snapshot) {
    if (_debugRuntimeOwner) {
      _debugRuntimeOwner.shellState.recordSnapshot(taskId, snapshot);
      return;
    }
    _pendingDebugSnapshots.push([taskId, snapshot]);
    void _ensureDebugRuntimeOwner();
  },
  reportError: _reportClientError,
});

const _schedulePostBootDiag = () => {
  if (_debugRuntimeDisposed) return;
  void _ensureDiagBoot().then((bridge) => {
    if (!_debugRuntimeDisposed) bridge?.startResponsiveness?.();
  });
};
if (typeof window !== 'undefined' && typeof requestAnimationFrame === 'function') {
  requestAnimationFrame(_schedulePostBootDiag);
} else {
  queueMicrotask(_schedulePostBootDiag);
}
