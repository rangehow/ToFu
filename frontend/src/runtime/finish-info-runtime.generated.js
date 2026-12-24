// @ts-check
/* Generated lazy retained runtime: finish-info. Do not edit directly. */
import { featureRegistry as runtimeScope } from '../feature-registry';
import { t } from '../i18n/index';
import { escapeHtml } from '../html-safety';
import { normalizeTokenUsage } from '../token-usage';
import { resolveTurnServingRoute, presentTurnReasoningMapping } from '../conversation/presentation/turn-serving-route';
import { presentTurnExecutionTiming } from '../conversation/presentation/turn-finish';

const Api = runtimeScope.Api;
if (!Api || typeof Api !== 'object') throw new Error('finish-info runtime dependency is unavailable: Api');
const Icon = runtimeScope.Icon;
if (typeof Icon !== 'function') throw new Error('finish-info runtime dependency is unavailable: Icon');
const _brandSvg = runtimeScope._brandSvg;
if (typeof _brandSvg !== 'function') throw new Error('finish-info runtime dependency is unavailable: _brandSvg');
const _detectBrand = runtimeScope._detectBrand;
if (typeof _detectBrand !== 'function') throw new Error('finish-info runtime dependency is unavailable: _detectBrand');
const _featureFlags = runtimeScope._featureFlags;
if (!_featureFlags || typeof _featureFlags !== 'object') throw new Error('finish-info runtime dependency is unavailable: _featureFlags');
const _modelBrand = runtimeScope._modelBrand;
if (typeof _modelBrand !== 'function') throw new Error('finish-info runtime dependency is unavailable: _modelBrand');
const _providerDisplayName = runtimeScope._providerDisplayName;
if (typeof _providerDisplayName !== 'function') throw new Error('finish-info runtime dependency is unavailable: _providerDisplayName');
const calcCostCny = runtimeScope.calcCostCny;
if (typeof calcCostCny !== 'function') throw new Error('finish-info runtime dependency is unavailable: calcCostCny');
const errorEnvelopeKindLabel = runtimeScope.errorEnvelopeKindLabel;
if (typeof errorEnvelopeKindLabel !== 'function') throw new Error('finish-info runtime dependency is unavailable: errorEnvelopeKindLabel');
const errorEnvelopeMessage = runtimeScope.errorEnvelopeMessage;
if (typeof errorEnvelopeMessage !== 'function') throw new Error('finish-info runtime dependency is unavailable: errorEnvelopeMessage');
const fallbackCauseParts = runtimeScope.fallbackCauseParts;
if (typeof fallbackCauseParts !== 'function') throw new Error('finish-info runtime dependency is unavailable: fallbackCauseParts');
const formatCny = runtimeScope.formatCny;
if (typeof formatCny !== 'function') throw new Error('finish-info runtime dependency is unavailable: formatCny');
const normalizeErrorEnvelope = runtimeScope.normalizeErrorEnvelope;
if (typeof normalizeErrorEnvelope !== 'function') throw new Error('finish-info runtime dependency is unavailable: normalizeErrorEnvelope');
const pushOnReconnect = runtimeScope.pushOnReconnect;
if (typeof pushOnReconnect !== 'function') throw new Error('finish-info runtime dependency is unavailable: pushOnReconnect');
const pushSubscribe = runtimeScope.pushSubscribe;
if (typeof pushSubscribe !== 'function') throw new Error('finish-info runtime dependency is unavailable: pushSubscribe');
const pushUnsubscribe = runtimeScope.pushUnsubscribe;
if (typeof pushUnsubscribe !== 'function') throw new Error('finish-info runtime dependency is unavailable: pushUnsubscribe');
/* ===== migrated source: ui/finish_info.js ===== */
/* ═══════════════════════════════════════════════════════════════════
   finish info — extracted from ui.js (split 2026-05-28)

   renderFinishInfo (usage/cost) + file-changes bar.

   This file is concatenated by Vite's module graph — symbols share
   the same window scope as every other frontend/src/runtime/*.js file. No
   exports / imports needed.
   ═══════════════════════════════════════════════════════════════════ */

// ═══════════════════════════════════════════════════════════════════
// Cost popover — a styled, click-to-open breakdown panel that replaces
//   the old raw `title=""` browser tooltip. Shows per-round token/cost,
//   the API key that served each round, and the cache-invalidation reason.
// ═══════════════════════════════════════════════════════════════════

// Warning triangle glyph for the collapsed cache-invalidation badge.
// The full cache-break translation table and popover breakdown live in the
// lazy `cost-popover` bundle (ui/finish_info_rich.js).
const _CP_WARN_SVG = '<svg class="cp-ico" width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M10.29 3.86 1.82 18a2 2 0 0 0 1.71 3h16.94a2 2 0 0 0 1.71-3L13.71 3.86a2 2 0 0 0-3.42 0z"/><line x1="12" y1="9" x2="12" y2="13"/><line x1="12" y1="17" x2="12.01" y2="17"/></svg>';

/**
 * Build the inner HTML of the cost popover for one assistant message.
 * Returns an HTML string (already escaped where needed).
 */

/* ── cost-popover family MOVED to ui/finish_info_rich.js (the migrated lazy-module graph, Epic-E  sub-8, 2026-08-01) — the popover builds lazily on first open from the _costCtxByMsg stash; _toggleCostPopover is a feature-bridge entry point. ── */


// ── Scroll branch panel to bottom ──
/* Lazily built cost-popover input keyed by stable Turn identity. Shares the
 * eager Map published on runtimeScope when running in the lazy ESM bundle,
 * while creating a local Map when evaluated standalone in node:vm tests. */
var _costCtxByTurnId = (typeof runtimeScope !== 'undefined'
  && runtimeScope._costCtxByTurnId instanceof Map)
  ? runtimeScope._costCtxByTurnId
  : new Map();
const _COST_CONTEXT_LIMIT = 500;

function _rememberCostContext(turnId, context) {
  if (!turnId) return;
  // Refresh insertion order for active Turns and keep this presentation cache
  // bounded even when the tab visits thousands of historical conversations.
  _costCtxByTurnId.delete(turnId);
  _costCtxByTurnId.set(turnId, context);
  while (_costCtxByTurnId.size > _COST_CONTEXT_LIMIT) {
    const oldestTurnId = _costCtxByTurnId.keys().next().value;
    if (!oldestTurnId) break;
    _costCtxByTurnId.delete(oldestTurnId);
  }
}

function _quotaPct(value) {
  const n = Number(value);
  if (!Number.isFinite(n)) return '';
  return (Math.round(n * 10) / 10).toFixed(1).replace(/\.0$/, '');
}

function _quotaWindowLabel(minutes) {
  const n = Number(minutes || 0);
  if (n === 300) return t('quota.window5h');
  if (n === 10080) return t('quota.window7d');
  if (n > 0 && n % 1440 === 0) return t('quota.windowDays', { n: n / 1440 });
  if (n > 0 && n % 60 === 0) return t('quota.windowHours', { n: n / 60 });
  if (n > 0) return t('quota.windowMinutes', { n });
  return t('quota.windowUnknown');
}

function _quotaUsageTokens(usage) {
  if (!usage || typeof usage !== 'object') return 0;
  const total = Number(usage.total_tokens ?? usage.totalTokens);
  if (Number.isFinite(total) && total >= 0) return total;
  const input = Number(usage.prompt_tokens ?? usage.input_tokens ?? usage.inputTokens ?? 0);
  const output = Number(usage.completion_tokens ?? usage.output_tokens ?? usage.outputTokens ?? 0);
  return (Number.isFinite(input) && input > 0 ? input : 0)
    + (Number.isFinite(output) && output > 0 ? output : 0);
}

/** Latest account-wide Codex quota snapshot + observed deltas for this turn.
 *
 * Only calls whose upstream returned quota headers carry a snapshot, and one
 * turn can mix routes: a metered API-key main model plus an internal
 * compaction call on a ChatGPT subscription. Tokens are therefore summed over
 * snapshot-bearing calls only; when other token-bearing calls exist the turn
 * is mixed and `sources` names the calls behind the readings. A snapshot kept
 * only on the turn usage cannot be split by call, so it keeps the whole-turn
 * total. Summed adjacent-snapshot differences remain account-wide (concurrent
 * conversations may move the same counter), so the UI calls them "observed"
 * rather than exact cost.
 */
function _subscriptionQuotaForMessage(msg) {
  const rounds = msg.apiRounds || [];
  const snapshots = [];
  const sources = [];
  let turnTokens = 0;
  let otherCalls = 0;
  for (const rd of rounds) {
    const tokens = _quotaUsageTokens(rd && rd.usage);
    const q = rd && rd.usage && rd.usage._subscription_quota;
    if (!q) {
      if (tokens > 0) otherCalls += 1;
      continue;
    }
    snapshots.push(q);
    turnTokens += tokens;
    const model = String(rd.usage._dispatch?.model || rd.model || '').trim()
      || t('finishInfo.unknownValue');
    const source = rd.kind === 'compaction'
      ? t('finishInfo.quotaSourceCompaction', { model }) : model;
    if (!sources.includes(source)) sources.push(source);
  }
  const quotaCalls = snapshots.length;
  if (!quotaCalls) {
    if (!(msg.usage && msg.usage._subscription_quota)) return null;
    snapshots.push(msg.usage._subscription_quota);
    turnTokens = rounds.reduce(
      (sum, rd) => sum + _quotaUsageTokens(rd && rd.usage), 0,
    ) || _quotaUsageTokens(msg.usage);
    otherCalls = 0;
  }
  const latest = snapshots[snapshots.length - 1];
  const deltas = { primary: 0, secondary: 0 };
  const baselines = { primary: false, secondary: false };
  for (const snap of snapshots) {
    for (const name of ['primary', 'secondary']) {
      const win = snap && snap[name];
      if (!win || !win.has_previous_snapshot) continue;
      baselines[name] = true;
      const delta = Number(win.observed_delta_percent);
      if (Number.isFinite(delta) && delta > 0) deltas[name] += delta;
    }
  }
  return {
    latest, deltas, baselines, turnTokens, quotaCalls, otherCalls, sources,
  };
}

/** Wall-clock turn duration: 8.4s → "8.4s", 65s → "1m05s", 75m → "1h15m". */
function _formatTurnDuration(ms) {
  const totalSeconds = Math.max(0, Number(ms) || 0) / 1000;
  if (totalSeconds < 10) {
    return `${(Math.round(totalSeconds * 10) / 10).toFixed(1)}s`;
  }
  const seconds = Math.round(totalSeconds);
  if (seconds < 60) return `${seconds}s`;
  const minutes = Math.floor(seconds / 60);
  const remSeconds = seconds % 60;
  if (minutes < 60) return `${minutes}m${String(remSeconds).padStart(2, '0')}s`;
  const hours = Math.floor(minutes / 60);
  return `${hours}h${String(minutes % 60).padStart(2, '0')}m`;
}




/* WeakMap keyed on the details node: a node removed while closed is collected
 * instead of pinning its poll entry forever. The toggle handler is the only
 * writer, and _stopWaitingBlockPoll still runs on toggle/terminal/disconnect,
 * so no poll outlives an open, mounted block. */
const _waitingBlockPolls = new WeakMap();
function _waitText(key, fallback, values) {
  const value = typeof t === 'function' ? t(key, values) : '';
  return value && value !== key ? value : fallback;
}
function _waitingAgentChips(agents) {
  return (Array.isArray(agents) ? agents : []).map((agent) =>
    `<span class="wait-block-agent-chip"><b>${escapeHtml(String(agent?.role || '?'))}</b> ${escapeHtml(String(agent?.status || '?'))}</span>`).join('');
}
function renderWaitingOnBlock(waitingOn, context) {
  if (!waitingOn || waitingOn.kind !== 'swarm' || !waitingOn.swarmKey) return '';
  const note = waitingOn.autoResume
    ? _waitText('waitBlock.autoResume', 'Will continue automatically when the blocker settles.')
    : _waitText('waitBlock.manualResume', 'Resume manually when the blocker settles.');
  const key = String(waitingOn.swarmKey);
  return `<details class="wait-block" data-wait-swarm-key="${escapeHtml(key)}" data-wait-conv-id="${escapeHtml(context?.conversationId || '')}"><summary><span class="wait-block-icon">${Icon('hourglass', 14)}</span><span class="wait-block-title">${escapeHtml(_waitText('waitBlock.title', 'Waiting on background work'))}</span><span class="wait-block-note">${escapeHtml(note)}</span><span class="wait-block-snapshot">${_waitingAgentChips(waitingOn.agents)}</span></summary><div class="wait-block-body"><div class="wait-block-live">${escapeHtml(_waitText('waitBlock.viewStatus', 'View live status'))}</div></div></details>`;
}
function _stopWaitingBlockObservation(details) {
  const cleanup = _waitingBlockPolls.get(details);
  if (typeof cleanup === 'function') {
    try { cleanup(); } catch (_ignored) {}
  }
  _waitingBlockPolls.delete(details);
  if (typeof _activeWaitingBlocks !== 'undefined') _activeWaitingBlocks.delete(details);
  if (typeof _waitingBlockIO !== 'undefined' && _waitingBlockIO) {
    try { _waitingBlockIO.unobserve(details); } catch (_ignored) {}
  }
  if (details) details._waitPausedOffscreen = false;
}
function _renderWaitingBlockStatus(details, status) {
  const body = details.querySelector('.wait-block-body');
  if (!body) return;
  const rows = (Array.isArray(status?.agents) ? status.agents : []).map((agent) => `<div class="wait-block-agent-row"><code>${escapeHtml(String(agent?.id || '?'))}</code><span>${escapeHtml(String(agent?.role || '?'))}</span><span>${escapeHtml(String(agent?.status || '?'))}${agent?.rounds != null ? ` · ${escapeHtml(String(agent.rounds))} rounds` : ''}</span></div>`).join('');
  body.innerHTML = rows || `<div class="wait-block-live">${escapeHtml(_waitText('waitBlock.agentStatus', 'No live agent status yet.'))}</div>`;
}
function _readHydratedWaitBlockSnapshot(details) {
  const convId = details.getAttribute('data-wait-conv-id') || '';
  const swarmKey = details.getAttribute('data-wait-swarm-key') || '';
  if (!convId || !swarmKey || typeof runtimeScope === 'undefined') return null;
  const state = runtimeScope.ConversationTurnStore?.readRuntimeState?.(convId);
  if (!state || !state.turnsById) return null;
  const turns = Object.values(state.turnsById)
    .filter(Boolean)
    .sort((a, b) => Number(a.ordinal || 0) - Number(b.ordinal || 0));
  for (let i = turns.length - 1; i >= 0; i -= 1) {
    const turn = turns[i];
    const rounds = Array.isArray(turn?.projection?.toolRounds) ? turn.projection.toolRounds : [];
    for (let r = rounds.length - 1; r >= 0; r -= 1) {
      const snap = rounds[r]?._swarmSnapshot;
      if (!snap || !Array.isArray(snap.agents) || !snap.agents.length) continue;
      if (snap.swarm_key === swarmKey || snap.swarm_id === swarmKey || rounds[r]?.taskId === swarmKey) {
        return { agents: snap.agents, active: snap.settled !== true, known: true, terminated: snap.settled === true };
      }
    }
  }
  return null;
}
async function _refreshWaitingBlockOnce(details) {
  if (!details.isConnected || !details.open) {
    _stopWaitingBlockObservation(details);
    return false;
  }
  if (typeof Api === 'undefined' || !Api.swarm?.status) return false;
  try {
    const status = await Api.swarm.status(details.getAttribute('data-wait-swarm-key'));
    if (!details.isConnected || !details.open) return false;
    _renderWaitingBlockStatus(details, status);
    if (status?.terminated || (status?.known === true && status?.active === false)) {
      const body = details.querySelector('.wait-block-body');
      if (body && !body.querySelector('.wait-block-resolved')) {
        body.insertAdjacentHTML('afterbegin', `<div class="wait-block-resolved">${escapeHtml(_waitText('waitBlock.resolved', 'Background work resolved.'))}</div>`);
      }
      _stopWaitingBlockObservation(details);
      return true;
    }
  } catch (_ignored) {}
  return false;
}
const _activeWaitingBlocks = new Set();
let _waitingBlockIO = null;

function _ensureWaitingBlockIO() {
  if (_waitingBlockIO || typeof IntersectionObserver !== 'function') return _waitingBlockIO;
  _waitingBlockIO = new IntersectionObserver((entries) => {
    for (let i = 0; i < entries.length; i += 1) {
      const details = entries[i].target;
      if (!details.isConnected || !details.open) {
        _stopWaitingBlockObservation(details);
        continue;
      }
      if (!entries[i].isIntersecting) {
        // Pause push subscription while scrolled off-screen; resume cleanly on re-entry.
        const stop = _waitingBlockPolls.get(details);
        if (stop) {
          stop();
          _waitingBlockPolls.delete(details);
          details._waitPausedOffscreen = true;
        }
      } else if (details._waitPausedOffscreen) {
        details._waitPausedOffscreen = false;
        _startWaitingBlockObservation(details);
      }
    }
  }, { rootMargin: '400px 0px' });
  return _waitingBlockIO;
}

function _cleanupDetachedWaitBlocks() {
  for (const details of _activeWaitingBlocks) {
    if (!details.isConnected || !details.open) {
      _stopWaitingBlockObservation(details);
    }
  }
}
runtimeScope.cleanupDetachedWaitBlocks = _cleanupDetachedWaitBlocks;

function _startWaitingBlockObservation(details) {
  _cleanupDetachedWaitBlocks();
  _stopWaitingBlockObservation(details);
  details._waitPausedOffscreen = false;
  const swarmKey = details.getAttribute('data-wait-swarm-key') || '';
  const convId = details.getAttribute('data-wait-conv-id') || '';
  const hydrated = _readHydratedWaitBlockSnapshot(details);
  if (hydrated) {
    _renderWaitingBlockStatus(details, hydrated);
    if (hydrated.terminated) {
      const body = details.querySelector('.wait-block-body');
      if (body && !body.querySelector('.wait-block-resolved')) {
        body.insertAdjacentHTML('afterbegin', `<div class="wait-block-resolved">${escapeHtml(_waitText('waitBlock.resolved', 'Background work resolved.'))}</div>`);
      }
      return;
    }
  }
  // Event-driven observation over PushHub `swarm` channel (zero setInterval).
  const cleanups = [];
  const onSwarmFrame = (frame) => {
    if (!details.isConnected || !details.open) {
      _stopWaitingBlockObservation(details);
      return;
    }
    const frameKey = String(frame?.swarm_key || frame?.taskId || frame?.swarm_id || '');
    const frameConv = String(frame?.conv_id || frame?.convId || '');
    if (swarmKey && frameKey && frameKey !== swarmKey && (!convId || frameConv !== convId)) return;
    if (Array.isArray(frame?.agents)) {
      _renderWaitingBlockStatus(details, frame);
      if (frame.settled === true || frame.active === false || frame.type === 'swarm_done') {
        const body = details.querySelector('.wait-block-body');
        if (body && !body.querySelector('.wait-block-resolved')) {
          body.insertAdjacentHTML('afterbegin', `<div class="wait-block-resolved">${escapeHtml(_waitText('waitBlock.resolved', 'Background work resolved.'))}</div>`);
        }
        _stopWaitingBlockObservation(details);
      }
    } else {
      void _refreshWaitingBlockOnce(details);
    }
  };
  if (typeof pushSubscribe === 'function' && swarmKey) {
    pushSubscribe('swarm', swarmKey, onSwarmFrame);
    cleanups.push(() => {
      if (typeof pushUnsubscribe === 'function') pushUnsubscribe('swarm', swarmKey, onSwarmFrame);
    });
  }
  if (typeof pushOnReconnect === 'function') {
    const unsubReconnect = pushOnReconnect(() => { void _refreshWaitingBlockOnce(details); });
    if (typeof unsubReconnect === 'function') cleanups.push(unsubReconnect);
  }
  _activeWaitingBlocks.add(details);
  _ensureWaitingBlockIO()?.observe(details);
  _waitingBlockPolls.set(details, () => {
    for (const fn of cleanups) { try { fn(); } catch (_ignored) {} }
  });
  void _refreshWaitingBlockOnce(details);
}
/* Feature-detect, not existence-detect (the push.js pattern): bare-node
 * harnesses stub `document = {}` without addEventListener, and an existence
 * check alone crashes module evaluation there. */
if (typeof document !== 'undefined' && document.addEventListener) document.addEventListener('toggle', (event) => {
  const details = event.target;
  if (!details?.classList?.contains('wait-block')) return;
  if (details.open) _startWaitingBlockObservation(details);
  else _stopWaitingBlockObservation(details);
}, true);

function _isSubscriptionRouteProvider(providerId, subProvider) {
  if (typeof subProvider === 'string' && subProvider.trim()) return true;
  const pid = String(providerId || '').trim().toLowerCase();
  if (!pid) return false;
  if (pid.startsWith('oauth_') || pid.startsWith('local_cli:')) return true;
  return [
    'ark_coding_plan', 'bailian_coding_plan', 'bailian_token_plan',
    'baidu_token_plan', 'glm_coding_plan', 'tencent_coding_plan',
    'minimax_mplan', 'opencode_go', 'command_code', 'opendesign', 'kimi_code',
  ].includes(pid);
}

function _turnSubscriptionMeta(msg, providerId) {
  const rounds = Array.isArray(msg?.apiRounds) ? msg.apiRounds : [];
  let subProvider = '';
  let accountLabel = '';
  let subRounds = 0;
  let totalRounds = 0;
  for (const rd of rounds) {
    if (!rd || typeof rd !== 'object') continue;
    totalRounds += 1;
    const disp = (rd.usage && typeof rd.usage === 'object' && rd.usage._dispatch) || {};
    const rdSub = String(rd.subscriptionProvider || disp.subscription_provider || '').trim();
    const rdPid = String(rd.providerId || rd.provider_id || disp.provider_id || providerId || '').trim();
    if (_isSubscriptionRouteProvider(rdPid, rdSub)) {
      subRounds += 1;
      if (rdSub) subProvider = rdSub;
    }
    const acct = String(disp.account_label || rd.accountId || disp.account_id || '').trim();
    if (acct) accountLabel = acct;
  }
  const uDisp = (msg?.usage && typeof msg.usage === 'object' && msg.usage._dispatch) || {};
  if (!subProvider) subProvider = String(uDisp.subscription_provider || '').trim();
  if (!accountLabel) accountLabel = String(uDisp.account_label || uDisp.account_id || '').trim();
  const isSubscription = totalRounds > 0
    ? subRounds === totalRounds
    : _isSubscriptionRouteProvider(providerId, subProvider);
  const shortAccount = accountLabel.length > 18
    ? `${accountLabel.slice(0, 8)}…${accountLabel.slice(-6)}`
    : accountLabel;
  return { subProvider, accountLabel: shortAccount, fullAccount: accountLabel, isSubscription };
}

function renderFinishInfo(msg, turnId) {
  // A recovery command is pending locally but the authoritative ACK has not
  // arrived yet. Keep the same bubble visibly active and never flash its old
  // terminal settlement during that window.
  if (msg._commandPending) return "";
  const _turnStatus = msg._turnStatus || '';
  const _turnTerminal = ['completed', 'interrupted', 'truncated', 'failed']
    .includes(_turnStatus);
  if (!_turnTerminal) return "";
  const parts = [];
  const _mid = msg.model || msg.preset || msg.effort || "";
  const _pid = msg.provider_id || msg.providerId || "";
  const u = msg.usage || {};
  const _settledCost = msg.cost || null;
  const _tokens = normalizeTokenUsage(u, _settledCost);
  const fmt = (n) => {
    const v = Number(n);
    if (!Number.isFinite(v)) return '0';
    return v >= 1000000 ? (v / 1000000).toFixed(1) + "m" : v >= 1000 ? (v / 1000).toFixed(1) + "k" : v.toString();
  };
  const thk = _tokens.thinkingTokens ?? 0;

  // Model tag — auto-detect brand from model_id
  // The typed owner reads the canonical response-authoring round. It may use
  // a bounded main-round compatibility scan for old projections, but internal
  // compaction and discarded billing rows can never become the finish route.
  const _stripTransportPrefix = (value) => {
    const trimmed = String(value || '').trim();
    return /^models\/(?=.+)/i.test(trimmed) ? trimmed.slice(7) : trimmed;
  };
  const _route = typeof resolveTurnServingRoute === 'function'
    ? resolveTurnServingRoute(msg)
    : { model: _stripTransportPrefix(_mid), wireModel: _mid, providerId: _pid, keyName: '', keyTail: '' };
  const _realModel = _route.model || _stripTransportPrefix(_mid);
  const _wireModel = _route.wireModel || _realModel;
  const _realProvider = _route.providerId || _pid;
  const _subMeta = typeof _turnSubscriptionMeta === 'function'
    ? _turnSubscriptionMeta(msg, _realProvider)
    : { subProvider: '', accountLabel: '', fullAccount: '', isSubscription: false };
  // Friendly key display: prefer the last 4 chars of the real API key
  //   (rendered as ••1234), else account identifier for OAuth, else raw slot name.
  const _keyTail = _route.keyTail;
  const _keyDisplay = _keyTail ? ('••' + _keyTail) : (_subMeta.accountLabel || _route.keyName || "");

  if (_realModel) {
    const _brandModel = _route.brandModel || _realModel;
    const _brand = typeof _modelBrand === 'function'
      ? _modelBrand(_brandModel, _route.brandCreatorId)
      : (typeof _detectBrand === 'function' ? _detectBrand(_brandModel) : 'generic');
    const icon = (typeof _brandSvg === 'function') ? _brandSvg(_brand, 12) : Icon('star', 12);
    // Show the actual model id (e.g. "aws.claude-opus-4.8"), not the
    // friendly short name — the user wants the real upstream model here.
    const displayName = _realModel;
    // Runtime mapping is evidence-only; model metadata cannot supply an actual rung.
    const depth = typeof presentTurnReasoningMapping === 'function'
      ? presentTurnReasoningMapping(msg) : '';
    const depthStr = depth ? ` ${escapeHtml(depth)}` : '';
    parts.push(
      `<span class="finish-tag preset" data-preset="${_brand}" title="Model: ${escapeHtml(_realModel)}${depth ? ' · Depth: ' + escapeHtml(depth) : ''}">${icon} ${escapeHtml(displayName)}${depthStr}</span>`,
    );
  }

  const _ver = msg._verification;
  if (_ver && (_ver.status === 'verified' || _ver.status === 'unverified' || _ver.status === 'failed')) {
    const _verCmds = Array.isArray(_ver.verificationCommands)
      ? _ver.verificationCommands.map(c => `${c.label}${c.exitCode != null ? ` (exit ${c.exitCode})` : ''}`).join(' · ')
      : '';
    const _verLabel = _ver.status === 'verified'
      ? t('verification.verified')
      : _ver.status === 'failed'
        ? t('verification.failed')
        : t('verification.unverified');
    const _verTip = _ver.status === 'verified'
      ? (_verCmds || _verLabel)
      : _ver.status === 'failed'
        ? (_verCmds || t('verification.failedTip'))
        : t('verification.unverifiedTip', { n: _ver.editCount || 1, s: (_ver.editCount || 1) === 1 ? '' : 's' });
    const _verIcon = _ver.status === 'verified'
      ? Icon('check', 11)
      : _ver.status === 'failed'
        ? Icon('x', 11)
        : Icon('alertTriangle', 11);
    parts.push(
      `<span class="finish-tag verify-${escapeHtml(_ver.status)}" title="${escapeHtml(_verTip)}">${_verIcon} ${escapeHtml(_verLabel)}</span>`,
    );
  }

  const _modelRoute = msg.orchestration?.modelRoute;
  if (_modelRoute?.selectedModel && _modelRoute.resolvedModel
      && _modelRoute.selectedModel !== _modelRoute.resolvedModel) {
    const _modelRouteLabel = t('finishInfo.modelRouteTag', {
      from: _modelRoute.selectedModel,
      to: _modelRoute.resolvedModel,
    });
    const _modelRouteTip = t('finishInfo.modelRouteTip', {
      from: _modelRoute.selectedModel,
      to: _modelRoute.resolvedModel,
      role: _modelRoute.role || '?',
      tier: _modelRoute.tier || '?',
    });
    parts.push(
      `<span class="finish-tag warn model-route" title="${escapeHtml(_modelRouteTip)}">${escapeHtml(_modelRouteLabel)}</span>`,
    );
  }

  // Route tag — the actual provider + API-key slot that served this turn.
  if (_realProvider || _keyDisplay) {
    const _provName = (typeof _providerDisplayName === 'function')
      ? _providerDisplayName(_realProvider) : (_realProvider || "");
    const _routeBits = [];
    if (_provName) _routeBits.push(escapeHtml(_provName));
    if (_keyDisplay) _routeBits.push(escapeHtml(_keyDisplay));
    if (_routeBits.length) {
      const _routeTip = [
        _realProvider ? `Provider: ${escapeHtml(_realProvider)}` : "",
        _keyDisplay ? `Key: ${escapeHtml(_keyDisplay)}` : "",
        _wireModel ? `Actual model: ${escapeHtml(_wireModel)}` : "",
      ].filter(Boolean).join("\n");
      parts.push(`<span class="finish-tag route" title="${_routeTip}">${_routeBits.join(" · ")}</span>`);
    }
  }

  // Sticky experiment arm — persisted with the real usage/cost snapshot so
  // live completion and reload show the same assignment.
  const _costExperiment = msg.costExperiment;
  if (_costExperiment && _costExperiment.status === 'assigned' && _costExperiment.arm) {
    const _arm = _costExperiment.arm;
    const _armLabel = _arm === 'optimized'
      ? t('settings.costExperimentArmOptimized')
      : t('settings.costExperimentArmControl');
    const _expTip = `${t('settings.costExperiment')}: ${_costExperiment.experiment_id || ''}`;
    parts.push(`<span class="finish-tag cost-experiment ${escapeHtml(_arm)}" title="${escapeHtml(_expTip)}">A/B · ${escapeHtml(_armLabel)}</span>`);
  }

  const _presentation = (typeof runtimeScope.ConversationTurnStore !== 'undefined')
    ? runtimeScope.ConversationTurnStore.finishPresentation({
        status: _turnStatus, settlement: msg._turnSettlement || {},
      }) : null;
  const _terminalError = (msg._turnSettlement || {}).error || msg.error;
  const _terminalEnv = (typeof normalizeErrorEnvelope === 'function')
    ? normalizeErrorEnvelope(_terminalError) : null;
  const _kindLabel = (typeof errorEnvelopeKindLabel === 'function')
    ? errorEnvelopeKindLabel(_terminalError) : '';
  const _detail = _presentation?.detail;
  const _presentationDetail = (typeof _detail === 'string')
    ? _detail : (_detail ? JSON.stringify(_detail) : '');
  const _detailText = _terminalEnv && typeof errorEnvelopeMessage === 'function'
    ? errorEnvelopeMessage(_terminalEnv)
    : (_presentationDetail
       || (typeof _terminalError === 'string' ? _terminalError : ''));
  /* A goal-mode/flow worker step can fail inside a turn that later
   * completes: its durable message carries msg.error. Render the error tag
   * on THAT message instead of a ✓ over the failure text. */
  if (_turnStatus === 'completed' && !_terminalError) {
    const _completedLabel = _presentation?.label || 'Completed';
    parts.push(`<span class="finish-tag ok" title="${escapeHtml(_completedLabel)}" aria-label="${escapeHtml(_completedLabel)}">${Icon('check', 12)}</span>`);
  } else if (_turnStatus === 'failed' || _terminalError) {
    const _failedTone = (_terminalEnv?.severity === 'warning'
      || _presentation?.tone === 'warning') ? 'warn' : 'err';
    const _failedLabel = (_presentation?.label === 'Refused' ? t('finishInfo.reasonRefused') : '')
      || _kindLabel || t('finishInfo.reasonFailed');
    const _failedTip = _detailText || t('finishInfo.reasonFailedTip');
    const _failedIcon = _failedTone === 'warn'
      ? Icon('alertTriangle', 12) : Icon('x', 12);
    const _kindAttr = _terminalEnv?.kind
      ? ` data-error-kind="${escapeHtml(_terminalEnv.kind)}"` : '';
    parts.push(`<span class="finish-tag ${_failedTone} terminal-failure"${_kindAttr} title="${escapeHtml(_failedTip)}">${_failedIcon}${escapeHtml(_failedLabel)}</span>`);
  } else {
    const _warnLabel = _presentation?.label === 'Refused'
      ? t('finishInfo.reasonRefused') : (_presentation?.label || _turnStatus);
    parts.push(`<span class="finish-tag warn" title="${escapeHtml(_detailText)}">${escapeHtml(_warnLabel)}</span>`);
  }
  /* The typed presenter selects the server's proven execution duration. */
  const _timing = typeof presentTurnExecutionTiming === 'function'
    ? presentTurnExecutionTiming(
      msg.timingTrace, Number(msg._turnUpdatedAt) || 0, msg._taskId || undefined,
    ) : { settledAtMs: Number(msg._turnUpdatedAt) || 0, durationMs: null };
  const _tSettled = _timing.settledAtMs;
  if (_tSettled > 0) {
    const _settledDate = new Date(_tSettled);
    if (!Number.isNaN(_settledDate.getTime())) {
      const _clockText = _settledDate.toLocaleTimeString([], {
        hour: '2-digit', minute: '2-digit', second: '2-digit',
      });
      const _hasDuration = _timing.durationMs !== null
        && (typeof _formatTurnDuration === 'function');
      const _durationText = _hasDuration
        ? _formatTurnDuration(_timing.durationMs) : '';
      const _fullStamp = _settledDate.toLocaleString([], {
        year: 'numeric', month: '2-digit', day: '2-digit',
        hour: '2-digit', minute: '2-digit', second: '2-digit',
      });
      const _timingTip = _hasDuration
        ? t('finishInfo.timingTip', { time: _fullStamp, duration: _durationText })
        : t('finishInfo.timingTipNoDuration', { time: _fullStamp });
      const _timingLabel = _durationText
        ? `${_clockText} · ${_durationText}` : _clockText;
      parts.push(
        `<span class="finish-tag timing" title="${escapeHtml(_timingTip)}">` +
        `${Icon('clock', 12)} ${escapeHtml(_timingLabel)}</span>`,
      );
    }
  }
  if (u) {
    const inp = _tokens.totalInputTokens ?? 0;
    const out = _tokens.outputTokens ?? 0;
    // API rounds info
    const rounds = msg.apiRounds || [];
    const numRounds = rounds.length;
    const _tokenText = value => value === null ? t('finishInfo.unknownValue') : fmt(value);
    const _emptyZeroRoundPlaceholder = u.rounds === 0
      && !('prompt_tokens' in u)
      && !_settledCost
      && (_tokens.totalInputTokens ?? 0) === 0
      && (_tokens.outputTokens ?? 0) === 0
      && (_tokens.cacheReadTokens ?? 0) === 0
      && (_tokens.cacheWriteTokens ?? 0) === 0
      && thk === 0;
    if (!_emptyZeroRoundPlaceholder
        && Object.values(_tokens).some(value => value !== null)) {
      // Equal total input/output can have radically different prices when one
      // request reuses a warm prefix and another re-bills it uncached. Keep
      // the collapsed footer honest by showing the backend's convention-safe
      // split at a glance; the rich popover remains the per-round drill-down.
      const _estPrefix = (u.estimated === true || msg.usageComplete === false) ? '~' : '';
      let tokText = _estPrefix + escapeHtml(t('finishInfo.inputSplit', {
        total: _tokenText(_tokens.totalInputTokens),
        uncached: _tokenText(_tokens.inputTokens),
        cache: _tokenText(_tokens.cacheReadTokens),
        output: _tokenText(_tokens.outputTokens),
      }));
      if (thk > 0)
        tokText += ` <span style="color:#a78bfa;opacity:0.8">(${fmt(thk)}${t('msg.thinking')})</span>`;
      parts.push(`<span class="token-tag">${tokText}</span>`);
    }
    // typeof-guarded for the repository's isolated-function harnesses and
    // script-tag degraded mode, which can load renderFinishInfo without the
    // helper prefix.  The production bundle always provides the helper.
    const _quota = (typeof _subscriptionQuotaForMessage === 'function')
      ? _subscriptionQuotaForMessage(msg) : null;
    if (_quota) {
      const _labels = [];
      const _tips = [];
      let _delta = 0;
      let _hasBaseline = false;
      for (const name of ['primary', 'secondary']) {
        const win = _quota.latest && _quota.latest[name];
        if (!win || !Number.isFinite(Number(win.remaining_percent))) continue;
        const wl = _quotaWindowLabel(win.window_minutes);
        const remain = _quotaPct(win.remaining_percent);
        const used = _quotaPct(win.used_percent);
        _labels.push(t('finishInfo.quotaRemainingShort', { window: wl, remaining: remain }));
        _tips.push(t('finishInfo.quotaWindowDetail', {
          window: wl, used, remaining: remain,
        }));
        _delta = Math.max(_delta, Number(_quota.deltas[name]) || 0);
        _hasBaseline = _hasBaseline || _quota.baselines[name];
      }
      if (_labels.length) {
        let observed = '';
        if (_delta > 0) {
          observed = t('finishInfo.quotaObservedDelta', { delta: _quotaPct(_delta) });
          _tips.push(observed);
        } else if (_hasBaseline) {
          observed = t('finishInfo.quotaObservedNoTick');
          _tips.push(observed);
        }
        const _mixedTurn = _quota.otherCalls > 0;
        const _sources = _quota.sources.join(t('finishInfo.listSepDot'));
        let exactTokens = '';
        if (_quota.turnTokens > 0) {
          exactTokens = _mixedTurn
            ? t('finishInfo.quotaSubscriptionTokens', { tokens: fmt(_quota.turnTokens) })
            : t('finishInfo.quotaTurnTokens', { tokens: fmt(_quota.turnTokens) });
        }
        if (_mixedTurn) {
          _tips.unshift(t('finishInfo.quotaMixedTurnDetail', {
            calls: _quota.quotaCalls, other: _quota.otherCalls, source: _sources,
          }));
        } else if (exactTokens) {
          _tips.push(t('finishInfo.quotaTurnTokensDetail', {
            tokens: fmt(_quota.turnTokens),
          }));
        }
        _tips.push(t('finishInfo.quotaCaveat'));
        /* One flex item per fact, never one monolithic joined blob: the
         * finish row's flex-wrap can only break BETWEEN items, and every
         * tag is white-space:nowrap, so a single joined quota string
         * (~half the row wide) dropped whole to the next line whenever it
         * missed the remaining space by a pixel — stranding half of line 1
         * empty. Split facts pack greedily and wrap one by one. The group
         * prefix rides on the first fact; every fact keeps the full detail
         * tooltip so hover anywhere in the group shows the same breakdown. */
        const _facts = _labels.slice();
        if (exactTokens) _facts.push(exactTokens);
        if (observed) _facts.push(observed);
        const _prefix = _mixedTurn
          ? t('finishInfo.quotaPrefixWithSource', { source: _sources })
          : t('finishInfo.quotaPrefix');
        _facts[0] = `${_prefix} · ${_facts[0]}`;
        const _quotaTip = escapeHtml(_tips.join('\n'));
        for (const _fact of _facts) {
          parts.push(`<span class="subscription-quota-tag" title="${_quotaTip}">${escapeHtml(_fact)}</span>`);
        }
      }
    }
    const cw = _tokens.cacheWriteTokens ?? 0;
    const cr = _tokens.cacheReadTokens ?? 0;
    // Enhanced cost display with per-round breakdown.
    // Prefer cost from the authoritative settled-turn projection. Fall back
    // to lazy calculation while the live terminal projection is arriving or
    // for historical turns persisted without `projection.cost`.
    const _costModel = _realModel || _mid || msg._conversationModel || "";
    const _costProvider = _realProvider || _pid || msg._conversationProviderId || "";
    const costInfo = _settledCost || calcCostCny(u, _costModel, _costProvider);
    if (costInfo && Number.isFinite(Number(costInfo.costCny)) && costInfo.costCny > 0) {
      /* Epic-E sub-8: the popover builds LAZILY on first open — the
       * builder lives in ui/finish_info_rich.js and the feature bridge
       * prepares its lazy ESM domain before dispatching _toggleCostPopover.
       * Stash the build context by stable Turn identity; embed nothing. */
      if (turnId) _rememberCostContext(turnId, {
        costInfo, rounds, numRounds, u, inp, out, cw, cr, thk,
        mid: _costModel, pid: _costProvider, taskId: msg._taskId || '',
        toolRounds: msg.toolRounds || [],
        isSubscription: _subMeta.isSubscription,
        subscriptionProvider: _subMeta.subProvider,
        accountLabel: _subMeta.accountLabel,
      });
      let savingsHtml = "";
      if (Number.isFinite(Number(costInfo.cacheSavingsCny)) && costInfo.cacheSavingsCny > 0)
        savingsHtml = ` <span class="cost-savings">↓${(costInfo.cacheSavingsCny >= 0.01 ? "¥" + costInfo.cacheSavingsCny.toFixed(3) : "¥" + costInfo.cacheSavingsCny.toFixed(4))}</span>`;
      // At-a-glance cache-miss marker: if any round had a cache break,
      //   surface a small warning glyph on the COLLAPSED tag so the user
      //   notices without opening the popover. The full reason is inside.
      let breakHtml = "";
      const _brokenRounds = rounds.filter(rd => rd.cacheBreak);
      if (_brokenRounds.length) {
        const _fmtReason = typeof runtimeScope._cacheBreakReason === 'function'
          ? runtimeScope._cacheBreakReason : null;
        const _reasons = _fmtReason
          ? _brokenRounds.map(rd => _fmtReason(rd.cacheBreak)).filter(Boolean)
          : [];
        // Only assert a cause when the backend actually supplied one (and the
        // lazy cost-popover breakdown dictionary is already loaded). Otherwise
        // state the round count plainly and show full detail on click.
        const _tip = _reasons.length
          ? t('finishInfo.cacheBreakSummary', { n: _brokenRounds.length, reasons: _reasons.join(t('finishInfo.listSepSemi')) })
          : t('finishInfo.cacheBreakSummaryPlain', { n: _brokenRounds.length });
        breakHtml = ` <span class="cost-cache-warn" title="${escapeHtml(_tip)}">${_CP_WARN_SVG}</span>`;
      }
      const _subPrefixHtml = _subMeta.isSubscription
        ? `<span class="cost-sub-badge">${escapeHtml(t('finishInfo.quotaPrefix'))} · ≈</span>`
        : '';
      parts.push(
        `<span class="cost-tag cost-tag-detail${_brokenRounds.length ? ' cost-tag-warn' : ''}${_subMeta.isSubscription ? ' cost-tag-subscription' : ''}" tabindex="0" role="button" ` +
        `data-tofu-action="_toggleCostPopover(event,this)">` +
        `${_subPrefixHtml}${formatCny(costInfo.costCny)}${savingsHtml}${breakHtml}` +
        `<span class="cost-popover-data" hidden></span>` +
        `</span>`,
      );
    }
  }
  // Clickable trace tag — click to copy full trace_id (debug mode only)
  if (typeof _featureFlags !== 'undefined' && _featureFlags.debug_mode) {
    const _allTraces = (msg.apiRounds || []).map(rd => (rd.usage || {}).trace_id).filter(Boolean);
    const _lastTrace = _allTraces.length ? _allTraces[_allTraces.length - 1] : ((msg.usage || {}).trace_id || '');
    if (_lastTrace) {
      const _allStr = _allTraces.length > 1 ? _allTraces.join('\n') : _lastTrace;
      // Escape for safe embedding inside inline onclick JS string literal (single-quoted)
      const _jsSafe = _allStr.replace(/\\/g, '\\\\').replace(/'/g, "\\'").replace(/\n/g, '\\n');
      parts.push(
        `<span class="finish-tag" style="cursor:pointer;opacity:0.6;font-size:0.8em" title="${escapeHtml(t('finishInfo.traceCopyTip', { ids: _allStr }))}" data-tofu-action="_safeClipboardWrite('${_jsSafe}');this.textContent='copied'">${escapeHtml(_lastTrace.slice(0,8))}</span>`
      );
    }
  }
  if (msg.fallbackModel) {
    /* The cause is rendered as VISIBLE text, not only in the hover title.
     *   A tooltip is unreachable on touch and easy to miss on desktop, so a
     *   settled fallback used to read as "回退 → kimi-k3" with no cause at
     *   all — the reason (often an entire upstream HTML error page) was
     *   locked inside `title`. Formatting comes from the shared
     *   typed error-presentation owner so this tag and the live streaming
     *   banner can never name the same failure differently. */
    const _fb = (typeof fallbackCauseParts === 'function')
      ? fallbackCauseParts(msg)
      /* The composition prelude binds the typed presentation owner before this
       * retained adapter. The guard is for isolated JSDOM harnesses that load
       * finish_info.js alone; degrade to the verbatim cause rather than
       * throwing and killing the whole finish bar. */
      : { kindLabel: '', detail: String(msg.fallbackReason || msg.fallbackKind || ''),
          shown: '', hasCause: false };
    const _reasonLine = _fb.detail || _fb.kindLabel
      ? t('finishInfo.fallbackReason', { reason: _fb.detail || _fb.kindLabel })
      : "";
    const _tip = t('finishInfo.fallbackTip', { from: msg.fallbackFrom || "?", to: msg.fallbackModel, reason: _reasonLine });
    parts.push(
      `<span class="finish-tag warn" title="${escapeHtml(_tip)}">${escapeHtml(t('finishInfo.fallbackTag'))} → ${escapeHtml(msg.fallbackModel)}</span>`,
    );
    if (_fb.hasCause) {
      parts.push(
        `<span class="finish-tag warn fb-cause" title="${escapeHtml(_fb.detail || _fb.kindLabel)}">` +
        (_fb.kindLabel ? `<span class="fb-cause-kind">${escapeHtml(_fb.kindLabel)}</span>` : '') +
        (_fb.shown ? `<span class="fb-cause-detail">${escapeHtml(_fb.shown)}</span>` : '') +
        `</span>`,
      );
    }
  }
  const waitingBlock = renderWaitingOnBlock(msg.waitingOn, {
    conversationId: msg._conversationId,
  });
  if (waitingBlock) parts.push(waitingBlock);
  if (parts.length === 0) return "";
  return `<div class="message-finish">${parts.join("")}</div>`;
}

// BEGIN GENERATED LAZY RUNTIME PORTS — finish-info
runtimeScope.renderFinishInfo = renderFinishInfo;
// END GENERATED LAZY RUNTIME PORTS
// BEGIN GENERATED LAZY RUNTIME ACTIONS — finish-info
// END GENERATED LAZY RUNTIME ACTIONS
