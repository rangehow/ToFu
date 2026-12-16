/* ===== migrated source: core/debug_state.js ===== */
/* Post-boot diagnostics proxy; collection, bounds, and lifecycle live in
 * `core/debug-runtime-owner.ts` loaded right after first paint (or on first error). */
let _debugRuntimeOwner = null;
let _debugRuntimeLoading = null;
let _debugRuntimeDisposed = false;
const _earlyDiagRing = [];
const _pendingClientErrors = [];
const _pendingDebugSnapshots = [];
const _earlyDebugCache = Object.create(null);
const _earlyDebugRequests = Object.create(null);
runtimeScope.__tofuDiagRing = _earlyDiagRing;

function _ensureDebugRuntimeOwner() {
  if (_debugRuntimeOwner) return Promise.resolve(_debugRuntimeOwner);
  if (_debugRuntimeDisposed) return Promise.resolve(null);
  if (!_debugRuntimeLoading) {
    _debugRuntimeLoading = import('../core/debug-runtime-owner').then(({ createDebugRuntimeOwner }) => {
      if (_debugRuntimeDisposed) return null;
      const owner = createDebugRuntimeOwner({
        now: () => Date.now(),
        writeConsole: (level, message) => console.log(`[${level}]`, message),
        warnConsole: (message, error) => console.warn(message, error),
        currentUrl: () => location.href,
        userAgent: () => navigator.userAgent,
        conversationCount: () => conversations?.length || 0,
        report: (payload) => Api.clientError.report(payload),
        subscribeError: (listener) => {
          window.addEventListener('error', listener);
          return () => window.removeEventListener('error', listener);
        },
        subscribeUnhandledRejection: (listener) => {
          window.addEventListener('unhandledrejection', listener);
          return () => window.removeEventListener('unhandledrejection', listener);
        },
        resolveClipboardWrite: () => {
          const clipboard = typeof navigator !== 'undefined' ? navigator.clipboard : null;
          return clipboard?.writeText ? (text) => clipboard.writeText(text) : null;
        },
        createClipboardTextarea: () => document.createElement('textarea'),
        appendClipboardTextarea: (textarea) => document.body.appendChild(textarea),
        removeClipboardTextarea: (textarea) => textarea.remove(),
        executeClipboardCopy: () => { document.execCommand('copy'); },
        activeConversationId: () => activeConvId,
        conversations: () => conversations,
        config: () => config,
        visible: () => Boolean(debugVisible),
        setVisible: (value) => { debugVisible = value; },
        readTurnState: (conversationId) =>
          runtimeScope.ConversationTurnRead?.state?.(conversationId),
      });
      owner.start();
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
      return owner;
    }).catch((error) => {
      _debugRuntimeLoading = null;
      console.warn('[DebugRuntime] lazy load failed:', error);
      return null;
    });
  }
  return _debugRuntimeLoading;
}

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
if (typeof window !== 'undefined' && typeof window.addEventListener === 'function') {
  window.addEventListener('error', _onEarlyWindowError);
  window.addEventListener('unhandledrejection', _onEarlyUnhandledRejection);
}
retainedCompositionLifecycle.add(() => {
  _debugRuntimeDisposed = true;
  if (typeof window !== 'undefined' && typeof window.removeEventListener === 'function') {
    window.removeEventListener('error', _onEarlyWindowError);
    window.removeEventListener('unhandledrejection', _onEarlyUnhandledRejection);
  }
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

// Post-boot passive diagnostics: load crash journal + responsiveness monitor
// right after first paint so startup pays zero bytes while keeping continuous
// crash breadcrumb and freeze telemetry active.
let _pageCrashJournal = null;
let _disposePageCrashInputs = null;
let _bootReadySeen = false;
let _pendingCrashesDispatched = false;
const _sendPendingPageCrashes = () => {
  _bootReadySeen = true;
  if (!_pageCrashJournal || _pendingCrashesDispatched) return;
  _pendingCrashesDispatched = true;
  // Another tab's record is reported only to its own owner.
  void initCurrentUserId()
    .then((ownerId) => _pageCrashJournal.noteOwner(ownerId))
    .then(() => _pageCrashJournal.sendPending((report) => Api.clientCrash.report(report).catch((error) => {
      // The server refused the report itself; resending it cannot succeed.
      if (error?.status === 400 || error?.status === 413) return null;
      throw error;
    })));
};
window.addEventListener('tofu:boot-ready', _sendPendingPageCrashes);

let _responsivenessDisposed = false;
let _responsivenessInteractions = null;
let _responsivenessMonitor = null;
const _startPostBootResponsiveness = () => {
  if (_responsivenessDisposed) return;
  void _ensureDebugRuntimeOwner();
  void Promise.all([
    import('../core/page-crash-journal'),
    import('../core/page-crash-origin'),
    import('../core/browser-interaction-context'),
    import('../core/browser-responsiveness-monitor'),
  ]).then(([
    {
      crashContext, crashEnvironment, freezeEvidenceFromReport,
      installPageCrashInputs, newPageInstanceId, startPageCrashJournal,
    },
    { browserSessionId },
    { createBrowserInteractionContext },
    { responsivenessContext, startBrowserResponsivenessMonitor },
  ]) => {
    if (_responsivenessDisposed) return;
    _pageCrashJournal = startPageCrashJournal({
      storage: window.sessionStorage,
      lifecycle: window,
      wasDiscarded: () => Boolean(document.wasDiscarded),
      hasOpener: () => Boolean(window.opener),
      navigationType: () => performance.getEntriesByType?.('navigation')?.[0]?.type || '',
      now: () => Date.now(),
      newInstanceId: () => newPageInstanceId(crypto),
      environment: () => crashEnvironment(navigator, document),
      context: () => crashContext(location.hash, activeConvId,
        runtimeScope.ConversationTurnRead?.state?.(activeConvId)),
      crashReport: window.crashReport || null,
      originStorage: resolveBrowserLocalStorage() ?? null,
      locks: navigator.locks ?? null,
      browserSession: () => browserSessionId(document, () => newPageInstanceId(crypto),
        location.protocol === 'https:'),
      visibility: document,
    });
    _disposePageCrashInputs = installPageCrashInputs(_pageCrashJournal, window, console);
    if (_bootReadySeen) _sendPendingPageCrashes();

    _responsivenessInteractions = createBrowserInteractionContext(document, () => performance.now());
    _responsivenessMonitor = startBrowserResponsivenessMonitor({
      now: () => performance.now(),
      wallNow: () => Date.now(),
      schedule: window,
      lifecycle: window,
      interactionContext: (startMs, endMs) => _responsivenessInteractions.context(startMs, endMs),
      timeOriginMs: performance.timeOrigin,
      visibility: document,
      observe: (type, receive) => {
        if (typeof PerformanceObserver === 'undefined'
            || !PerformanceObserver.supportedEntryTypes.includes(type)) return null;
        const observer = new PerformanceObserver((list) => receive(list.getEntries()));
        observer.observe({ type, buffered: false });
        return { disconnect: () => observer.disconnect(), takeRecords: () => observer.takeRecords() };
      },
      context: () => responsivenessContext(activeConvId,
        runtimeScope.ConversationTurnRead?.state?.(activeConvId)),
      memory: () => performance.memory ?? null,
      domElementCount: () => document.getElementsByTagName('*').length,
      report: (message) => {
        console.warn(message);
        const evidence = freezeEvidenceFromReport(message);
        if (evidence) _pageCrashJournal?.recordFreeze(evidence);
        runtimeScope.__clientLogRelay?.flush({ urgent: true });
      },
    });
  }).catch((error) => {
    console.warn('[ResponsivenessMonitor] lazy load failed:', error);
  });
};
if (typeof window !== 'undefined' && typeof requestAnimationFrame === 'function') {
  requestAnimationFrame(() => _startPostBootResponsiveness());
} else {
  queueMicrotask(_startPostBootResponsiveness);
}
retainedCompositionLifecycle.add(() => {
  _responsivenessDisposed = true;
  window.removeEventListener('tofu:boot-ready', _sendPendingPageCrashes);
  _disposePageCrashInputs?.();
  _responsivenessMonitor?.dispose();
  _responsivenessInteractions?.dispose();
});
