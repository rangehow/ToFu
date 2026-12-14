/* ===== migrated source: ui/swarm_proxy.js ===== */
/* Demand-loaded proxy for `swarm-runtime.generated.js` (`streaming_swarm_panel.js`
 * + `swarm_live_projection.js`, ~88 KiB raw). Non-swarm conversations pay zero
 * download cost on startup; the first swarm tool round, dock launch, or swarm
 * SSE frame loads the bundle once and replays/hydrates seamlessly in place. */
const _SW_RECONCILE_FAST_MS = SWARM_RECONCILIATION_POLICY.fastMs;
let _swarmLoaded = false;
let _swarmLoadPromise = null;
let _swarmPendingSeq = 0;
const _swarmPendingPanels = new Map();
const _swarmPendingFrames = [];

function _swarmPresentationRoundKey(round, index) {
  return String(
    round?.toolCallId || round?._swarmKey || round?._swarmRunId || round?.taskId
    || (round?.roundNum != null ? `rn:${round.roundNum}` : `idx:${index}`),
  );
}

function _hydratePendingSwarmPanels() {
  if (typeof document === 'undefined') {
    _swarmPendingPanels.clear();
    return;
  }
  const nodes = document.querySelectorAll('[data-swarm-pending]');
  for (const el of nodes) {
    const id = el.getAttribute('data-swarm-pending');
    const entry = id ? _swarmPendingPanels.get(id) : null;
    if (!entry) continue;
    _swarmPendingPanels.delete(id);
    const html = runtimeScope._buildSwarmPanelHTML?.(entry.round, entry.allRounds, entry.inspectorAnchorHtml);
    if (!html) continue;
    const blockHost = el.closest('.conversation-block');
    const tpl = document.createElement('template');
    tpl.innerHTML = html;
    el.replaceWith(tpl.content);
    if (blockHost && '_tofuRenderedHtml' in blockHost) {
      delete blockHost._tofuRenderedHtml;
    }
  }
  _swarmPendingPanels.clear();
}

function _ensureSwarmRuntime() {
  if (_swarmLoaded) return Promise.resolve();
  if (!_swarmLoadPromise) {
    const loader = runtimeScope._loadSwarmRuntime;
    if (typeof loader !== 'function') {
      return Promise.reject(new Error('Swarm runtime loader is unavailable'));
    }
    _swarmLoadPromise = Promise.resolve(loader()).then(() => {
      _swarmLoaded = true;
      const queued = _swarmPendingFrames.splice(0, _swarmPendingFrames.length);
      for (const frame of queued) {
        if (frame.kind === 'phase') runtimeScope._handleSwarmPhase?.(frame.ev, frame.c);
        else runtimeScope._handleSwarmAgent?.(frame.ev, frame.c);
      }
      _hydratePendingSwarmPanels();
      runtimeScope._refreshSwarmDock?.();
    }, (error) => {
      _swarmLoadPromise = null;
      throw error;
    });
  }
  return _swarmLoadPromise;
}

function _buildSwarmPanelHTML(round, allRounds, inspectorAnchorHtml) {
  if (_swarmLoaded && typeof runtimeScope._buildSwarmPanelHTML === 'function') {
    return runtimeScope._buildSwarmPanelHTML(round, allRounds, inspectorAnchorHtml);
  }
  const id = String(++_swarmPendingSeq);
  _swarmPendingPanels.set(id, { round, allRounds, inspectorAnchorHtml });
  void _ensureSwarmRuntime().catch(() => undefined);
  return `<div class="sw-panel sw-panel-pending" data-swarm-pending="${id}"></div>`;
}

function _recoverSwarmAgents(round, allRounds) {
  if (_swarmLoaded && typeof runtimeScope._recoverSwarmAgents === 'function') {
    return runtimeScope._recoverSwarmAgents(round, allRounds);
  }
  void _ensureSwarmRuntime().catch(() => undefined);
  return [];
}

function _handleSwarmPhase(ev, c) {
  if (_swarmLoaded && typeof runtimeScope._handleSwarmPhase === 'function') {
    return runtimeScope._handleSwarmPhase(ev, c);
  }
  _swarmPendingFrames.push({ kind: 'phase', ev, c });
  void _ensureSwarmRuntime().catch(() => undefined);
}

function _handleSwarmAgent(ev, c) {
  if (_swarmLoaded && typeof runtimeScope._handleSwarmAgent === 'function') {
    return runtimeScope._handleSwarmAgent(ev, c);
  }
  _swarmPendingFrames.push({ kind: 'agent', ev, c });
  void _ensureSwarmRuntime().catch(() => undefined);
}

function _swDemandReconciliation(delayMs) {
  if (_swarmLoaded && typeof runtimeScope._swDemandReconciliation === 'function') {
    return runtimeScope._swDemandReconciliation(delayMs);
  }
  void _ensureSwarmRuntime().then(() => {
    runtimeScope._swDemandReconciliation?.(delayMs);
  }).catch(() => undefined);
}

function _swarmToggleClass(el, selector, cls) {
  if (_swarmLoaded && typeof runtimeScope._swarmToggleClass === 'function') {
    return runtimeScope._swarmToggleClass(el, selector, cls);
  }
  void _ensureSwarmRuntime().then(() => {
    runtimeScope._swarmToggleClass?.(el, selector, cls);
  }).catch(() => undefined);
}

async function _swarmCopyAgentId(el, evt) {
  await _ensureSwarmRuntime();
  return runtimeScope._swarmCopyAgentId?.(el, evt);
}
