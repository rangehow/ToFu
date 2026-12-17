/* ===== migrated source: core/client_log_relay.js ===== */
/* Responsibility: relay the full browser console to logs/frontend.log.
   Entry: the installed runtimeScope.__clientLogRelay.flush port.
   Dependencies: native console/storage, typed demand clock, and late-bound
   apiUrl/push health.
   Contract: original console calls always win; 400 queued/200 per flush/800
   chars per line; outage batches fail soft without retry or recursive logs.
   Disable client-side with localStorage.tofu_client_log_relay='0'. */
(function () {
  'use strict';
  if (typeof window === 'undefined' || runtimeScope.__clientLogRelay) return;

  var MAX_BUF = 400;
  var MAX_FLUSH = 200;
  var MAX_MSG = 800;
  // The typed resolver preserves the 15/60-second direct/proxy profiles.
  var FLUSH_MS = clientLogFlushBaseDelayMs(document, location);
  var buf = [];
  var flushing = false;
  var urgentPending = false;
  var dropped = 0;
  var _flushScheduler = null;
  var sid = Date.now().toString(36) + Math.random().toString(36).slice(2, 8);

  function _enabled() {
    try { return localStorage.getItem('tofu_client_log_relay') !== '0'; }
    catch (e) { return true; }
  }

  function _formatArg(a) {
    if (typeof a === 'string') return a;
    if (a && typeof a === 'object' && typeof a.message === 'string') {
      return String(a.stack || ((a.name || 'Error') + ': ' + a.message));
    }
    try {
      var encoded = JSON.stringify(a);
      return encoded === undefined ? String(a) : encoded;
    } catch (e) {
      return String(a);
    }
  }

  function _formatArgs(args) {
    if (!args.length) return '';
    var parts = [];
    var start = 0;
    if (typeof args[0] === 'string' && args.length > 1) {
      var idx = 1;
      parts.push(args[0].replace(/%([%sdifoOc])/g, function (match, spec) {
        if (spec === '%') return '%';
        if (idx >= args.length) return match;
        var val = args[idx++];
        if (spec === 'c') return '';
        if (spec === 'd' || spec === 'i') {
          if (typeof val === 'bigint') return String(val);
          return typeof val === 'symbol' ? 'NaN' : String(parseInt(String(val), 10));
        }
        if (spec === 'f') {
          return typeof val === 'symbol' ? 'NaN' : String(parseFloat(String(val)));
        }
        return _formatArg(val);
      }));
      start = idx;
    }
    for (var i = start; i < args.length; i++) {
      parts.push(_formatArg(args[i]));
    }
    return parts.join(' ');
  }

  function _push(lv, args) {
    var msg = _formatArgs(args);
    if (!msg) return;
    // Recursion guard: transport.ts logs onError:'null' failures without the URL,
    // so filter both the endpoint path and the server's relay failure message.
    if (msg.indexOf('/api/v4/logs/client') >= 0
        || msg.indexOf('browser log batch could not be durably stored') >= 0) return;
    if (msg.length > MAX_MSG) msg = msg.slice(0, MAX_MSG) + '…';
    var last = buf[buf.length - 1];
    if (last && last.lv === lv && last.msg === msg) {      // spam fold
      last.n = (last.n || 1) + 1;
    } else {
      buf.push({ t: Date.now(), lv: lv, msg: msg });
      if (buf.length > MAX_BUF) {
        buf.splice(0, buf.length - MAX_BUF);
        dropped++;
      }
    }
    if (_flushScheduler) _flushScheduler.demand();
  }

  ['log', 'info', 'warn', 'error'].forEach(function (fn) {
    var orig = console[fn];
    if (typeof orig !== 'function') return;
    console[fn] = function () {
      try { _push(fn === 'log' ? 'info' : fn, Array.prototype.slice.call(arguments)); }
      catch (e) { /* the relay never throws into app code */ }
      return orig.apply(console, arguments);
    };
  });

  function _relayUrl() {
    return (typeof apiUrl === 'function')
      ? apiUrl('/api/v4/logs/client') : '/api/v4/logs/client';
  }

  function flush(useBeacon) {
    if (!buf.length || flushing) return;
    if (typeof navigator !== 'undefined' && navigator.onLine === false) return;
    if (!useBeacon && !urgentPending && typeof pushGetLatency === 'function') {
      try {
        var network = pushGetLatency();
        if (network && (network.connected === false ||
            network.state === 'offline' || network.state === 'timeout')) return;
      } catch (e) { /* latency owner is optional during early boot */ }
    }
    if (!_enabled()) { buf.length = 0; return; }
    // Reserve one slot for the drop summary so the wire batch itself never
    // exceeds MAX_FLUSH (the remaining log line stays buffered for next time).
    urgentPending = false;
    var batch = buf.splice(0, Math.max(1, MAX_FLUSH - (dropped > 0 ? 1 : 0)));
    if (dropped > 0) {
      batch.unshift({ t: Date.now(), lv: 'warn',
        msg: '[client-log-relay] dropped ' + dropped + ' older line(s) — buffer cap' });
      dropped = 0;
    }
    var payload;
    try {
      payload = JSON.stringify({ session: sid, url: String(location.href), entries: batch });
    } catch (e) { return; }
    if (useBeacon && typeof navigator !== 'undefined' && navigator.sendBeacon) {
      try {
        navigator.sendBeacon(_relayUrl(), new Blob([payload], { type: 'application/json' }));
        if (_flushScheduler) _flushScheduler.demand();
        return;
      } catch (e) { /* fall through to fetch */ }
    }
    flushing = true;
    // Route through the ONE frontend→backend seam (the api.js isolation rule,
    // frontend/src): Api.logs.clientRelay carries
    // keepalive + silent-drop itself. Api absent = the bundle has not finished
    // evaluating (early pagehide) — drop the batch rather than hand-roll a
    // second channel (the never-amplify doctrine).
    var api = (typeof Api !== 'undefined' && Api.logs) || null;
    if (!api || typeof api.clientRelay !== 'function') { flushing = false; return; }
    var request;
    try { request = api.clientRelay(payload); }
    catch (e) { flushing = false; return; }
    return Promise.resolve(request).catch(function () {
      /* drop the batch — a down server must not be amplified by its own
       * telemetry; the next flush carries whatever is new. */
    }).then(function () { flushing = false; });
  }

  _flushScheduler = createClientLogFlushScheduler({
    baseDelayMs: FLUSH_MS,
    schedule: window,
    visibility: document,
    hasPending: function () { return buf.length > 0; },
    random: Math.random,
    flush: function () { return flush(false); },
  });
  if (typeof retainedCompositionLifecycle !== 'undefined') {
    retainedCompositionLifecycle.add(function () { _flushScheduler.destroy(); });
  }
  if (typeof window.addEventListener === 'function') {
    window.addEventListener('pagehide', function () { flush(true); });
  }

  runtimeScope.__clientLogRelay = {
    flush: function (options) {
      if (options && options.urgent === true) urgentPending = true;
      _flushScheduler.flushNow();
    },
    _buf: buf,
    _session: sid,
  };
})();
