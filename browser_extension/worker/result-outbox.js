/**
 * Transient browser results, partitioned by server/device/profile.
 * Entry: BrowserResultOutbox. Batch receipts own acknowledgement or rollback;
 * queue limits bound each transport frame and never refuse command execution.
 * Loaded synchronously by the worker; no Chrome, network or timer dependency.
 */

// Protocol ceiling matching `tofu_browser::bridge::MAX_POLL_BODY_BYTES` (4 MiB)
// enforced on both POST /api/browser/poll and WebSocketConfig in routes/browser/ws.rs.
const BRIDGE_MAX_POLL_BODY_BYTES = 4 * 1024 * 1024;
const BRIDGE_POLL_ENVELOPE_RESERVE_BYTES = 256 * 1024;
const BRIDGE_OUTBOX_MAX_BYTES = BRIDGE_MAX_POLL_BODY_BYTES - BRIDGE_POLL_ENVELOPE_RESERVE_BYTES;

class BrowserResultOutbox {
  constructor({
    maxResults = 32,
    maxBytes = BRIDGE_OUTBOX_MAX_BYTES,
    sessionStorage = null,
    storageKey = 'tofuBridgeResultOutbox',
  } = {}) {
    this.maxResults = maxResults;
    this.maxBytes = Math.min(maxBytes, BRIDGE_OUTBOX_MAX_BYTES);
    const mib = this.maxBytes / (1024 * 1024);
    const mibLabel = Number.isInteger(mib) ? String(mib) : mib.toFixed(2);
    this.oversizeError = `Browser command result exceeded the ${mibLabel} MiB poll transport limit`;
    this.scopes = new Map();
    this.activeScope = null;
    this.encoder = new TextEncoder();
    this.sessionStorage = sessionStorage;
    this.storageKey = storageKey;
    // Never overwrite chrome.storage.session before startup restore finishes,
    // or an empty cold-wake poll would wipe pre-crash unacknowledged receipts.
    this._restored = !sessionStorage || typeof sessionStorage.get !== 'function';
    this._dirtyBeforeRestore = false;
    this._restorePromise = null;
  }

  _createScope() {
    return { pending: [], leased: 0, leasedReceipts: new Set(), batchMax: this.maxResults };
  }

  persist() {
    if (!this.sessionStorage || typeof this.sessionStorage.set !== 'function') return;
    if (!this._restored) {
      this._dirtyBeforeRestore = true;
      return;
    }
    try {
      const snapshot = {};
      for (const [key, scope] of this.scopes) {
        const combined = [];
        const seenIds = new Set();
        for (const receiptItems of scope.leasedReceipts) {
          for (const item of receiptItems) {
            if (!item || !item.id || seenIds.has(item.id)) continue;
            seenIds.add(item.id);
            combined.push(item);
            if (combined.length >= this.maxResults) break;
          }
          if (combined.length >= this.maxResults) break;
        }
        for (const item of scope.pending) {
          if (combined.length >= this.maxResults) break;
          if (!item || !item.id || seenIds.has(item.id)) continue;
          seenIds.add(item.id);
          combined.push(item);
        }
        if (combined.length > 0) {
          // Bound persisted replay payload to stay well under chrome.storage.session 10 MiB cap.
          snapshot[key] = combined;
        }
      }
      void Promise.resolve(this.sessionStorage.set({[this.storageKey]: snapshot})).catch(() => {});
    } catch (_) {}
  }

  restore() {
    if (this._restorePromise) return this._restorePromise;
    if (!this.sessionStorage || typeof this.sessionStorage.get !== 'function') {
      this._restored = true;
      return Promise.resolve(0);
    }
    this._restorePromise = (async () => {
      let restored = 0;
      try {
        const data = await this.sessionStorage.get(this.storageKey);
        const snapshot = data && data[this.storageKey];
        if (snapshot && typeof snapshot === 'object') {
          for (const [key, items] of Object.entries(snapshot)) {
            if (!Array.isArray(items) || !items.length) continue;
            if (!this.scopes.has(key)) {
              this.scopes.set(key, this._createScope());
            }
            const scope = this.scopes.get(key);
            const existingIds = new Set(scope.pending.map(item => item && item.id));
            for (const receiptItems of scope.leasedReceipts) {
              for (const item of receiptItems) {
                if (item && item.id) existingIds.add(item.id);
              }
            }
            for (const item of items) {
              if (item && item.id && !existingIds.has(item.id)) {
                scope.pending.push(item);
                existingIds.add(item.id);
                restored += 1;
              }
            }
          }
        }
      } catch (_) {
        // Storage read failure must not block future persistence.
      } finally {
        this._restored = true;
        if (this._dirtyBeforeRestore) {
          this._dirtyBeforeRestore = false;
          this.persist();
        }
      }
      return restored;
    })();
    return this._restorePromise;
  }

  scopeKey(connection) {
    return JSON.stringify([connection.serverUrl, connection.clientId, connection.profile || '']);
  }

  select(connection) {
    this.activeScope = connection ? this.scopeKey(connection) : null;
    this.prune();
  }

  prune() {
    for (const [key, scope] of this.scopes) {
      if (key !== this.activeScope && !scope.pending.length && !scope.leased) this.scopes.delete(key);
    }
  }

  scope(connection) {
    const key = this.scopeKey(connection);
    if (!this.scopes.has(key)) {
      this.scopes.set(key, this._createScope());
    }
    return this.scopes.get(key);
  }

  enqueue(connection, result) {
    this.scope(connection).pending.push(result);
    this.persist();
  }

  get size() {
    let count = 0;
    for (const scope of this.scopes.values()) count += scope.pending.length + scope.leased;
    return count;
  }

  pendingCount(connection) {
    const key = this.scopeKey(connection);
    const scope = this.scopes.get(key);
    return scope ? scope.pending.length : 0;
  }

  compact(candidate) {
    return {id: candidate && candidate.id, result: null, error: this.oversizeError};
  }

  take(scope) {
    const candidates = scope.pending.splice(0, Math.min(scope.batchMax, scope.pending.length));
    const batch = [];
    let encodedBytes = 0;
    for (let index = 0; index < candidates.length; index += 1) {
      let candidate = candidates[index];
      let serialized;
      try { serialized = JSON.stringify(candidate); }
      catch (_) { candidate = this.compact(candidate); serialized = JSON.stringify(candidate); }
      let bytes = this.encoder.encode(serialized).byteLength;
      if (bytes > this.maxBytes) {
        candidate = this.compact(candidate);
        bytes = this.encoder.encode(JSON.stringify(candidate)).byteLength;
      }
      if (batch.length && encodedBytes + bytes > this.maxBytes) {
        scope.pending.unshift(...candidates.slice(index));
        break;
      }
      batch.push(candidate);
      encodedBytes += bytes;
    }
    return batch;
  }

  begin(connection) {
    const scope = this.scope(connection);
    const items = this.take(scope);
    scope.leased += items.length;
    if (items.length > 0) scope.leasedReceipts.add(items);
    let open = true;
    const settle = replay => {
      if (!open) return false;
      open = false;
      scope.leased -= items.length;
      scope.leasedReceipts.delete(items);
      if (replay) scope.pending.unshift(...replay);
      this.prune();
      this.persist();
      return true;
    };
    return Object.freeze({
      items,
      acknowledge: () => settle(null),
      rollback: () => settle(items),
      rejectPayload: () => {
        if (!open) return false;
        if (items.length > 1) {
          scope.batchMax = Math.max(1, Math.floor(items.length / 2));
          settle(items);
          return false;
        }
        if (items.length === 1 && items[0].error !== this.oversizeError) {
          settle(items.map(item => this.compact(item)));
          return false;
        }
        settle(items);
        return true;
      },
    });
  }
}

if (typeof module !== 'undefined' && module.exports) {
  module.exports = {
    BrowserResultOutbox,
    BRIDGE_MAX_POLL_BODY_BYTES,
    BRIDGE_POLL_ENVELOPE_RESERVE_BYTES,
    BRIDGE_OUTBOX_MAX_BYTES,
  };
}
