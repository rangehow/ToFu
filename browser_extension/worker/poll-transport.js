/**
 * Owns one active browser bridge request, retry timer and connection status.
 * Entry: BrowserPollTransport. Dependencies are explicit ports: connection,
 * telemetry, fetch, timers, badge/diagnostics, repair, dispatch and result outbox.
 * Retired requests cannot acknowledge results, dispatch commands or change UI.
 */

// Chrome MV3 terminates idle Service Workers after 30s without WebSocket traffic.
// Send an application-level `{type: 'ping'}` heartbeat below that contract boundary.
const WS_MV3_KEEPALIVE_INTERVAL_MS = 20_000;

class BrowserPollTransport {
  constructor(ports, policy) {
    this.ports = ports;
    this.policy = policy;
    this.running = false;
    this.connection = null;
    this.request = null;
    this.retryTimer = null;
    this.ws = null;
    this.wsAuthed = false;
    this.wsDisabledUntil = 0;
    this.wsBatchSeq = 0;
    this.wsPendingBatches = new Map();
    this.wsKeepaliveTimer = null;
    this.state = {connected: false, lastError: '', authFailures: 0, needsRepair: false, transport: 'poll'};
  }

  status() { return {...this.state, pollActive: this.running}; }
  isRunning() { return this.running; }
  resetAuthentication() { this.state.authFailures = 0; this.state.needsRepair = false; }

  clearRetry() {
    if (this.retryTimer !== null) this.ports.clearTimeout(this.retryTimer);
    this.retryTimer = null;
  }

  stopWsKeepalive() {
    if (this.wsKeepaliveTimer !== null) this.ports.clearTimeout(this.wsKeepaliveTimer);
    this.wsKeepaliveTimer = null;
  }

  startWsKeepalive() {
    this.stopWsKeepalive();
    if (!this.running || !this.ws || !this.wsAuthed) return;
    const interval = Number(this.policy.wsKeepaliveInterval) || WS_MV3_KEEPALIVE_INTERVAL_MS;
    const ws = this.ws;
    this.wsKeepaliveTimer = this.ports.setTimeout(() => {
      this.wsKeepaliveTimer = null;
      if (!this.running || this.ws !== ws || !this.wsAuthed || ws.readyState !== 1) return;
      try {
        ws.send(JSON.stringify({type: 'ping'}));
        this.startWsKeepalive();
      } catch (_) {
        this.handleWsDisconnect(ws, true);
      }
    }, interval);
  }

  rollbackPendingWsBatches() {
    for (const pending of this.wsPendingBatches.values()) {
      pending.receipt.rollback();
    }
    this.wsPendingBatches.clear();
  }

  schedule(delay) {
    this.clearRetry();
    if (!this.running) return;
    this.retryTimer = this.ports.setTimeout(() => {
      this.retryTimer = null;
      void this.poll();
    }, delay);
  }

  finishDeadline(request) {
    if (request.timer !== null) this.ports.clearTimeout(request.timer);
    request.timer = null;
  }

  retireRequest() {
    const request = this.request;
    this.request = null;
    if (!request) return;
    this.finishDeadline(request);
    request.receipt?.rollback();
    try { request.controller.abort(); } catch (_) {}
  }

  closeWs() {
    this.stopWsKeepalive();
    this.rollbackPendingWsBatches();
    const ws = this.ws;
    this.ws = null;
    this.wsAuthed = false;
    if (!ws) return;
    try {
      ws.onopen = null;
      ws.onmessage = null;
      ws.onerror = null;
      ws.onclose = null;
      ws.close();
    } catch (_) {}
  }

  handleWsDisconnect(ws, wasAuthed) {
    if (this.ws !== ws) return;
    this.closeWs();
    this.state.connected = false;
    this.state.transport = 'poll';
    if (!this.running) return;
    if (!wasAuthed) {
      // Proxy/CDN blocked WS upgrade — fall back immediately to HTTP long-poll.
      this.wsDisabledUntil = Date.now() + 120_000;
      this.schedule(0);
    } else {
      this.state.lastError = 'WebSocket disconnected; reconnecting…';
      this.ports.badge('error');
      this.ports.warn(this.state.lastError);
      this.schedule(this.policy.retryDelay);
    }
  }

  canUseWs(connection) {
    if (!this.policy.wsEnabled) return false;
    if (Date.now() < this.wsDisabledUntil) return false;
    const WS = this.ports.WebSocket || (typeof WebSocket === 'function' ? WebSocket : null);
    if (!WS) return false;
    const secret = connection && connection.headers && (
      connection.headers['X-Bridge-Secret'] || connection.headers['x-bridge-secret']
    );
    return !!(connection && connection.serverUrl && secret);
  }

  wsUrlFor(serverUrl) {
    return String(serverUrl).replace(/^http:/i, 'ws:').replace(/^https:/i, 'wss:') + '/api/browser/ws';
  }

  flushWsOutbox({registerIfEmpty = false} = {}) {
    if (!this.running || !this.ws || !this.wsAuthed || this.ws.readyState !== 1) return false;
    const connection = this.connection;
    const receipt = this.ports.outbox.begin(connection);
    if (receipt.items.length === 0) {
      receipt.acknowledge();
      if (!registerIfEmpty) return true;
      try {
        // Pure registration frame without batchId lets ws.rs populate template_tx
        // and run its single command-push pump loop cleanly.
        this.ws.send(JSON.stringify({
          results: [],
          ...this.ports.frame(connection),
        }));
        return true;
      } catch (_) {
        this.handleWsDisconnect(this.ws, true);
        return false;
      }
    }
    // Keep receipt leased in wsPendingBatches until ws.rs replies with
    // `{ ack: true, batchId, resultsAcked }` after bridge.poll settles.
    const batchId = `ws-${++this.wsBatchSeq}`;
    this.wsPendingBatches.set(batchId, {receipt, connection});
    try {
      this.ws.send(JSON.stringify({
        batchId,
        results: receipt.items,
        ...this.ports.frame(connection),
      }));
      return true;
    } catch (_) {
      this.wsPendingBatches.delete(batchId);
      receipt.rollback();
      this.handleWsDisconnect(this.ws, true);
      return false;
    }
  }

  handleWsErrorFrame(data) {
    const batchId = data.batchId != null ? data.batchId : null;
    const pending = batchId !== null ? this.wsPendingBatches.get(batchId) : null;
    if (pending) this.wsPendingBatches.delete(batchId);
    const code = String(data.error || 'ws_bridge_error');

    if (code === 'bridge_auth_required') {
      if (pending) pending.receipt.rollback();
      this.closeWs();
      this.state.connected = false;
      this.state.transport = 'poll';
      this.wsDisabledUntil = Date.now() + 30_000;
      this.ports.badge('error');
      this.schedule(0);
      return;
    }
    if (code === 'browser_upgrade_required') {
      if (pending) pending.receipt.rollback();
      this.closeWs();
      this.resetAuthentication();
      this.state.connected = false;
      this.state.transport = 'poll';
      const required = Number(data.requiredProtocolVersion) || '?';
      this.state.lastError = `Extension upgrade required (protocol ${this.policy.protocolVersion} → ${required})`;
      this.ports.badge('repair');
      this.ports.warn(`${this.state.lastError}; parked until the next upgrade probe`);
      this.schedule(this.policy.upgradeRetryDelay);
      return;
    }
    if (code === 'browser_poll_too_large') {
      if (pending) {
        const backoff = pending.receipt.rejectPayload();
        this.ports.warn('WS poll payload too large; splitting or compacting result batch');
        if (!backoff && this.ws && this.wsAuthed && this.ws.readyState === 1) {
          this.flushWsOutbox({registerIfEmpty: false});
        }
      } else {
        this.rollbackPendingWsBatches();
      }
      return;
    }
    if (pending) pending.receipt.rollback();
    this.state.lastError = `Bridge error: ${code}`;
    this.ports.warn(`WS error frame: ${code}`);
    if (code === 'browser_bridge_unavailable') {
      this.closeWs();
      this.state.connected = false;
      this.state.transport = 'poll';
      this.ports.badge('error');
      this.schedule(this.policy.retryDelay);
    }
  }

  connectWs() {
    const connection = this.connection;
    const WS = this.ports.WebSocket || (typeof WebSocket === 'function' ? WebSocket : null);
    if (!this.running || !WS || !connection) return false;
    this.closeWs();
    let ws;
    try {
      ws = new WS(this.wsUrlFor(connection.serverUrl), ['tofu.browser.v2']);
    } catch (_) {
      this.wsDisabledUntil = Date.now() + 60_000;
      return false;
    }
    this.ws = ws;
    this.wsAuthed = false;
    const secret = connection.headers['X-Bridge-Secret'] || connection.headers['x-bridge-secret'] || '';
    ws.onopen = () => {
      if (!this.running || this.ws !== ws) return;
      try {
        ws.send(JSON.stringify({type: 'auth', secret}));
      } catch (_) {
        this.handleWsDisconnect(ws, false);
      }
    };
    ws.onmessage = event => {
      if (!this.running || this.ws !== ws) return;
      let data;
      try { data = JSON.parse(event.data); } catch (_) { return; }
      if (!data || typeof data !== 'object') return;
      if (data.type === 'pong') return;
      if (data.type === 'auth_ok' && data.ok) {
        this.wsAuthed = true;
        this.state.connected = true;
        this.state.lastError = '';
        this.state.transport = 'ws';
        this.resetAuthentication();
        this.ports.badge('on');
        this.startWsKeepalive();
        this.flushWsOutbox({registerIfEmpty: true});
        return;
      }
      if (data.ok === false) {
        this.handleWsErrorFrame(data);
        return;
      }
      if (data.ack === true && data.batchId != null) {
        const pending = this.wsPendingBatches.get(data.batchId);
        if (pending) {
          this.wsPendingBatches.delete(data.batchId);
          pending.receipt.acknowledge();
        }
        // Drain any remaining queued results over the confirmed connection.
        if (typeof this.ports.outbox.pendingCount === 'function'
            ? this.ports.outbox.pendingCount(connection) > 0
            : this.ports.outbox.size > 0) {
          this.flushWsOutbox({registerIfEmpty: false});
        }
      }
      if (Array.isArray(data.commands) && data.commands.length > 0) {
        for (const command of data.commands) {
          this.ports.dispatch(command, connection);
        }
      }
    };
    ws.onerror = () => {
      if (this.ws !== ws) return;
      if (!this.wsAuthed) {
        // Proxy/CDN blocked WS upgrade — fall back immediately to HTTP long-poll.
        this.wsDisabledUntil = Date.now() + 120_000;
      }
    };
    ws.onclose = () => {
      const wasAuthed = this.wsAuthed;
      this.handleWsDisconnect(ws, wasAuthed);
    };
    return true;
  }

  start() {
    if (this.running) return this.request?.promise || Promise.resolve();
    const connection = this.ports.connection();
    if (!connection.serverUrl) return Promise.resolve();
    this.connection = connection;
    this.ports.outbox.select(connection);
    this.running = true;
    this.ports.log('Polling started');
    if (this.canUseWs(connection) && this.connectWs()) {
      return Promise.resolve();
    }
    return this.poll();
  }

  stop() {
    this.running = false;
    this.clearRetry();
    this.closeWs();
    this.retireRequest();
    this.wsDisabledUntil = 0;
    this.ports.outbox.select(null);
    this.state.connected = false;
    this.state.transport = 'poll';
    this.ports.log('Polling stopped');
  }

  reconnect() {
    const running = this.running;
    this.stop();
    this.resetAuthentication();
    return running ? this.start() : Promise.resolve();
  }

  nudge(connection) {
    if (!this.running || this.ports.outbox.scopeKey(connection)
        !== this.ports.outbox.scopeKey(this.connection)) return;
    if (this.ws && this.wsAuthed && this.ws.readyState === 1) {
      this.flushWsOutbox({registerIfEmpty: false});
      return;
    }
    this.retireRequest();
    this.schedule(0);
  }

  owns(request) { return this.running && this.request === request; }

  poll() {
    if (!this.running) return Promise.resolve();
    if (this.ws && this.wsAuthed && this.ws.readyState === 1) return Promise.resolve();
    if (this.canUseWs(this.connection) && !this.ws && this.connectWs()) {
      return Promise.resolve();
    }
    if (this.request) return this.request.promise;
    const request = {connection: this.connection, controller: new AbortController(),
      timer: null, timedOut: false, receipt: null, promise: null};
    this.request = request;
    request.promise = this.perform(request);
    return request.promise;
  }

  async perform(request) {
    const {ports, policy} = this;
    try {
      request.receipt = ports.outbox.begin(request.connection);
      request.timer = ports.setTimeout(() => {
        request.timedOut = true;
        request.controller.abort();
      }, policy.fetchTimeout);
      const response = await ports.fetch(`${request.connection.serverUrl}/api/browser/poll`, {
        method: 'POST', signal: request.controller.signal,
        headers: {...request.connection.headers, 'X-Browser-Protocol-Version': String(policy.protocolVersion)},
        credentials: 'include', body: JSON.stringify({results: request.receipt.items,
          ...ports.frame(request.connection)}),
      });
      if (!this.owns(request)) return;
      this.finishDeadline(request);
      if (!response.ok) {
        await this.rejectResponse(request, response);
        return;
      }
      const data = await response.json();
      if (!this.owns(request)) return;
      // Access before acknowledgement: malformed JSON/null responses replay.
      const commands = data.commands;
      request.receipt.acknowledge();
      this.state.connected = true;
      this.state.lastError = '';
      this.state.transport = 'poll';
      this.resetAuthentication();
      ports.badge('on');
      if (commands && commands.length > 0) {
        // This whole batch is accepted. A synchronous command setup failure
        // may nudge the next poll; it must not discard the remaining commands.
        for (const command of commands) {
          ports.dispatch(command, request.connection);
        }
      }
      if (this.owns(request)) this.schedule(policy.interval);
    } catch (error) {
      if (!this.owns(request)) return;
      request.receipt?.rollback();
      this.state.connected = false;
      if (error?.name === 'AbortError') {
        this.state.lastError = request.timedOut
          ? 'Poll timed out waiting for server'
          : (error?.message || 'Poll request aborted');
        ports.badge('error');
        ports.warn(`Poll timeout: ${this.state.lastError}`);
        this.schedule(policy.retryDelay);
      } else {
        this.state.lastError = error?.message || 'Connection failed';
        ports.badge('error');
        ports.warn(`Poll error: ${this.state.lastError}`);
        this.schedule(policy.retryDelay);
      }
    } finally {
      this.finishDeadline(request);
      if (this.request === request) this.request = null;
    }
  }

  async rejectResponse(request, response) {
    const {ports, policy} = this;
    const {receipt} = request;
    if (response.status === 401) {
      const body = await response.json().catch(() => null);
      if (!this.owns(request)) return;
      receipt.rollback();
      this.state.authFailures += 1;
      this.state.connected = false;
      this.state.needsRepair = this.state.authFailures >= policy.authGiveUpAfter;
      this.state.lastError = this.authMessage(body);
      ports.badge(this.state.needsRepair ? 'repair' : 'error');
      ports.warn(this.state.lastError);
      void ports.repair(request.connection).catch(() => {});
      this.schedule(Math.min(policy.authRetryBase * (2 ** (this.state.authFailures - 1)), policy.authRetryMax));
      return;
    }
    if (response.status === 426) {
      const body = await response.json().catch(() => null);
      if (!this.owns(request)) return;
      receipt.rollback();
      this.resetAuthentication();
      this.state.connected = false;
      const required = Number(body && body.requiredProtocolVersion) || '?';
      this.state.lastError = `Extension upgrade required (protocol ${policy.protocolVersion} → ${required})`;
      ports.badge('repair');
      ports.warn(`${this.state.lastError}; parked until the next upgrade probe`);
      this.schedule(policy.upgradeRetryDelay);
      return;
    }
    if (response.status === 429) {
      const body = await response.json().catch(() => null);
      if (!this.owns(request)) return;
      receipt.rollback();
      const headerSeconds = Number(response.headers.get('Retry-After')) || 0;
      const bodySeconds = Number(body && body.retryAfter) || 0;
      const delay = Math.min(policy.authRetryMax, Math.max(1000, (headerSeconds || bodySeconds || 3) * 1000));
      this.state.connected = true;
      this.state.lastError = '';
      ports.badge('on');
      ports.warn(`Server admission busy; retrying in ${Math.ceil(delay / 1000)}s`);
      this.schedule(delay);
      return;
    }
    if (response.status === 413) {
      const backoff = receipt.rejectPayload();
      this.state.connected = true;
      this.state.lastError = '';
      ports.badge('on');
      this.schedule(backoff ? policy.retryDelay : 0);
      return;
    }
    if (response.status >= 500) {
      receipt.rollback();
      this.state.connected = false;
      this.state.lastError = `Server/proxy returned HTTP ${response.status}`;
      ports.badge('error');
      ports.warn(`Server/proxy returned ${response.status}, retrying...`);
      this.schedule(policy.retryDelay);
      return;
    }
    throw new Error(`HTTP ${response.status}`);
  }

  authMessage(body) {
    const {authFailures, needsRepair} = this.state;
    if (body && body.error === 'bridge_auth_required') {
      return needsRepair
        ? `Bridge auth failed (401) ×${authFailures} — re-pairing automatically; an open Tofu tab finishes it instantly`
        : 'Bridge auth failed (401) — re-pairing automatically…';
    }
    return needsRepair
      ? `Bridge blocked by a proxy/SSO edge (401 ×${authFailures}) — it clears by itself once your Tofu panel is open in a tab`
      : 'Bridge blocked by a proxy/SSO edge (401) — retrying with your browser session…';
  }
}

if (typeof module !== 'undefined' && module.exports) {
  module.exports = {BrowserPollTransport, WS_MV3_KEEPALIVE_INTERVAL_MS};
}
