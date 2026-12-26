// @ts-check
/* Generated lazy retained runtime: diag-boot. Do not edit directly. */
import { featureRegistry as runtimeScope } from '../feature-registry';

const Api = runtimeScope.Api;
if (!Api || typeof Api !== 'object') throw new Error('diag-boot runtime dependency is unavailable: Api');
const config = runtimeScope.config;
if (!config || typeof config !== 'object') throw new Error('diag-boot runtime dependency is unavailable: config');
const initCurrentUserId = runtimeScope.initCurrentUserId;
if (typeof initCurrentUserId !== 'function') throw new Error('diag-boot runtime dependency is unavailable: initCurrentUserId');
const resolveBrowserLocalStorage = runtimeScope.resolveBrowserLocalStorage;
if (typeof resolveBrowserLocalStorage !== 'function') throw new Error('diag-boot runtime dependency is unavailable: resolveBrowserLocalStorage');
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
/* ===== migrated source: diag_collect.js ===== */
/* ═══════════════════════════════════════════════════════════════════
   diag_collect.js — one-click diagnostics collector

   Exposes runtimeScope.__tofuCollectDiagnostics(): a Promise<string> resolving to a
   JSON blob describing the client's current state. The Android WebView shell's
   "Copy diagnostics" FAB (tofu-android WebScreen.kt) calls this via
   evaluateJavascript() and writes the result to the NATIVE clipboard, so a user
   can hand the maintainer exactly the evidence needed when the SPA is wedged.

   HARD RULE: this must NEVER throw and NEVER depend on app state being healthy.
   Every field is guarded; a partial blob is more useful than an exception. It
   is strictly read-only and never creates a second transcript request.
   ═══════════════════════════════════════════════════════════════════ */

(function () {
  'use strict';

  function _safe(fn, dflt) {
    try { return fn(); } catch (_) { return dflt; }
  }

  /* Snapshot the catalog shell and its authoritative TurnState read model. */
  function _activeConvSnapshot() {
    return _safe(function () {
      var id = runtimeScope.activeConvId ?? null;
      var convs = runtimeScope.conversations;
      if (!id || !Array.isArray(convs)) return { activeConvId: id };
      var c = convs.find(function (x) { return x && x.id === id; });
      if (!c) return { activeConvId: id, found: false };
      var state = runtimeScope.ConversationTurnRead?.state?.(c);
      return {
        activeConvId: id,
        found: true,
        turnSnapshotRequired: !!c._turnSnapshotRequired,
        inMemoryTurnCount: runtimeScope.ConversationTurnRead?.ordered?.(c)?.length || 0,
        serverTurnCount: c._serverTurnCount || 0,
        revision: state?.conversationRevision || 0,
        transport: state?.transport || 'unavailable',
        activeAttemptCount:
          runtimeScope.ConversationTurnRead?.activeAttemptIds?.(c)?.length || 0,
        livePhase: state?.livePhase || null,
      };
    }, { error: 'activeConv snapshot failed' });
  }

  function _surfaceSnapshot() {
    return _safe(function () {
      var surface = document.querySelector(
        '[data-conversation-surface="turn-store"]',
      );
      if (!surface) return null;
      return {
        conversationId: surface.dataset.conversationId || null,
        revision: Number(surface.dataset.conversationRevision || 0),
        transport: surface.dataset.transport || null,
        turnNodeCount: surface.querySelectorAll('[data-turn-id]').length,
      };
    }, null);
  }

  function _conversationSyncConfig() {
    return {
      protocol: 'conversation-sync-v3',
      authority: 'sidecar-turn-store',
      browserTranscriptCache: 'none',
    };
  }

  function _liveStateProbe() {
    return _safe(function () {
      var id = runtimeScope.activeConvId ?? null;
      if (!id) return { skipped: 'no active conversation' };
      var state = runtimeScope.ConversationTurnRead?.state?.(id);
      if (!state) return {
        protocol: 'conversation-sync-v3',
        conversationId: id,
        skipped: 'TurnStore state unavailable',
      };
      return {
        protocol: 'conversation-sync-v3',
        conversationId: id,
        revision: state.conversationRevision || 0,
        transport: state.transport || 'unavailable',
        turnCount: runtimeScope.ConversationTurnRead?.ordered?.(id)?.length || 0,
        activeAttemptCount:
          runtimeScope.ConversationTurnRead?.activeAttemptIds?.(id)?.length || 0,
        livePhase: state.livePhase || null,
      };
    }, { error: 'live TurnStore probe failed' });
  }

  function _collectDiagnosticsLegacy() {
    var blob = {
      collectedAt: new Date().toISOString(),
      note: 'Tofu client diagnostics — paste this to the maintainer.',
      location: _safe(function () { return location.href; }, null),
      userAgent: _safe(function () { return navigator.userAgent; }, null),
      viewport: _safe(function () {
        return {
          innerWidth: window.innerWidth,
          innerHeight: window.innerHeight,
          dpr: window.devicePixelRatio,
          vh100: document.documentElement.style.getPropertyValue('--vh100') || '(unset)',
        };
      }, null),
      bundle: _safe(function () {
        var s = document.querySelector('script[src*="bundle-"]');
        return s ? (s.getAttribute('src') || '').replace(/^.*\//, '') : '(dev, unbundled)';
      }, null),
      conversationCount: _safe(function () {
        return Array.isArray(runtimeScope.conversations) ? runtimeScope.conversations.length : null;
      }, null),
      conversationSync: _conversationSyncConfig(),
      surface: _surfaceSnapshot(),
      activeConv: _activeConvSnapshot(),
      recentLog: _safe(function () { return (runtimeScope.__tofuDiagRing || []).slice(-60); }, []),
    };
    blob.liveStateProbe = _liveStateProbe();
    return Promise.resolve(JSON.stringify(blob, null, 2));
  }

  /* Prefer the typed, independently cached Vite chunk when it is available.
   * Keep the full collector above as rollback authority: stale manifests,
   * blocked module requests, and older Android WebViews must still produce the
   * diagnostic blob precisely when the rest of the SPA is unhealthy. */
  runtimeScope._collectDiagnosticsLegacyImpl = _collectDiagnosticsLegacy;
  runtimeScope.__tofuCollectDiagnostics = function () {
    var modern = _safe(function () {
      return window.TofuModules && window.TofuModules.collectDiagnostics;
    }, null);
    if (typeof modern === 'function') {
      try {
        return Promise.resolve(modern.call(window.TofuModules)).then(
          function (value) { return value; },
          function () { return _collectDiagnosticsLegacy(); }
        );
      } catch (_) {
        return _collectDiagnosticsLegacy();
      }
    }
    return _collectDiagnosticsLegacy();
  };
})();

// BEGIN GENERATED LAZY RUNTIME PORTS — diag-boot
// END GENERATED LAZY RUNTIME PORTS
// BEGIN GENERATED LAZY RUNTIME ACTIONS — diag-boot
// END GENERATED LAZY RUNTIME ACTIONS
