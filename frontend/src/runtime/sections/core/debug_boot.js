/* ===== migrated source: core/debug_boot.js ===== */
/* Post-boot debug runtime & responsiveness/crash monitoring wiring
 * (loaded via `diag-boot-runtime.generated.js` after first paint or on first
 * error so startup pays zero bytes for diagnostic wiring). */
(function () {
  'use strict';

  function _attachDebugBoot() {
    const bridge = runtimeScope._debugBootBridge;
    if (!bridge || bridge.attached) return;
    bridge.attached = true;

    let _debugRuntimeLoading = null;

    bridge.ensureDebugRuntimeOwner = function () {
      if (bridge.getOwner()) return Promise.resolve(bridge.getOwner());
      if (bridge.isDisposed()) return Promise.resolve(null);
      if (!_debugRuntimeLoading) {
        _debugRuntimeLoading = import('../core/debug-runtime-owner').then(({ createDebugRuntimeOwner }) => {
          if (bridge.isDisposed()) return null;
          const owner = createDebugRuntimeOwner({
            now: () => Date.now(),
            writeConsole: (level, message) => console.log(`[${level}]`, message),
            warnConsole: (message, error) => console.warn(message, error),
            currentUrl: () => location.href,
            userAgent: () => navigator.userAgent,
            conversationCount: () => runtimeScope.conversations?.length || 0,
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
            activeConversationId: () => runtimeScope.activeConvId,
            conversations: () => runtimeScope.conversations,
            config: () => config,
            visible: () => bridge.getVisible(),
            setVisible: (value) => { bridge.setVisible(value); },
            readTurnState: (conversationId) =>
              runtimeScope.ConversationTurnRead?.state?.(conversationId),
          });
          owner.start();
          bridge.installOwner(owner);
          return owner;
        }).catch((error) => {
          _debugRuntimeLoading = null;
          console.warn('[DebugRuntime] lazy load failed:', error);
          return null;
        });
      }
      return _debugRuntimeLoading;
    };

    let _pageCrashJournal = null;
    let _disposePageCrashInputs = null;
    let _responsivenessInteractions = null;
    let _responsivenessMonitor = null;
    let _pendingCrashesDispatched = false;

    const _sendPendingPageCrashes = () => {
      if (!_pageCrashJournal || _pendingCrashesDispatched) return;
      _pendingCrashesDispatched = true;
      void initCurrentUserId()
        .then((ownerId) => _pageCrashJournal.noteOwner(ownerId))
        .then(() => _pageCrashJournal.sendPending((report) => Api.clientCrash.report(report).catch((error) => {
          if (error?.status === 400 || error?.status === 413) return null;
          throw error;
        })));
    };
    bridge.onBootReady = _sendPendingPageCrashes;
    bridge.noteContext = () => {
      _pageCrashJournal?.noteContext?.();
    };

    bridge.disposeResponsiveness = () => {
      _disposePageCrashInputs?.();
      _responsivenessMonitor?.dispose();
      _responsivenessInteractions?.dispose();
    };

    bridge.startResponsiveness = () => {
      if (bridge.isDisposed()) return;
      void bridge.ensureDebugRuntimeOwner();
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
        if (bridge.isDisposed()) return;
        const effectiveVisibility = {
          get hidden() {
            return (typeof window.__tofuEffectiveHidden === 'function' && window.__tofuEffectiveHidden() === true)
              || document.hidden === true
              || document.visibilityState === 'hidden';
          },
          get visibilityState() {
            return this.hidden ? 'hidden' : 'visible';
          },
          addEventListener: document.addEventListener.bind(document),
          removeEventListener: document.removeEventListener.bind(document),
        };
        _pageCrashJournal = startPageCrashJournal({
          storage: window.sessionStorage,
          lifecycle: window,
          wasDiscarded: () => Boolean(document.wasDiscarded),
          hasOpener: () => Boolean(window.opener),
          navigationType: () => performance.getEntriesByType?.('navigation')?.[0]?.type || '',
          now: () => Date.now(),
          newInstanceId: () => newPageInstanceId(crypto),
          environment: () => crashEnvironment(navigator, document),
          context: () => crashContext(location.hash, runtimeScope.activeConvId,
            runtimeScope.ConversationTurnRead?.state?.(runtimeScope.activeConvId)),
          crashReport: window.crashReport || null,
          originStorage: resolveBrowserLocalStorage() ?? null,
          locks: navigator.locks ?? null,
          browserSession: () => browserSessionId(document, () => newPageInstanceId(crypto),
            location.protocol === 'https:'),
          visibility: effectiveVisibility,
        });
        _disposePageCrashInputs = installPageCrashInputs(_pageCrashJournal, window, console);
        if (bridge.bootReadySeen()) _sendPendingPageCrashes();

        _responsivenessInteractions = createBrowserInteractionContext(document, () => performance.now());
        _responsivenessMonitor = startBrowserResponsivenessMonitor({
          now: () => performance.now(),
          wallNow: () => Date.now(),
          schedule: window,
          lifecycle: window,
          interactionContext: (startMs, endMs) => _responsivenessInteractions.context(startMs, endMs),
          timeOriginMs: performance.timeOrigin,
          visibility: effectiveVisibility,
          observe: (type, receive) => {
            if (typeof PerformanceObserver === 'undefined'
                || !PerformanceObserver.supportedEntryTypes.includes(type)) return null;
            const observer = new PerformanceObserver((list) => receive(list.getEntries()));
            observer.observe({ type, buffered: false });
            return { disconnect: () => observer.disconnect(), takeRecords: () => observer.takeRecords() };
          },
          context: () => responsivenessContext(runtimeScope.activeConvId,
            runtimeScope.ConversationTurnRead?.state?.(runtimeScope.activeConvId)),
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
  }

  _attachDebugBoot();
})();
