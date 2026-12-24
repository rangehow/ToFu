// @ts-check
/* Generated lazy retained runtime: compaction-viewer-presenters. Do not edit directly. */
import { featureRegistry as runtimeScope } from '../feature-registry';
import { compactionMessageKinds, compactionPostExport, jumpToCompactionSummary } from '../features/compaction-snapshot';
import { _applyI18n, t } from '../i18n/index';
import { escapeHtml } from '../html-safety';

const Api = runtimeScope.Api;
if (!Api || typeof Api !== 'object') throw new Error('compaction-viewer-presenters runtime dependency is unavailable: Api');
const CompactionHistoryState = runtimeScope.CompactionHistoryState;
if (!CompactionHistoryState || typeof CompactionHistoryState !== 'object') throw new Error('compaction-viewer-presenters runtime dependency is unavailable: CompactionHistoryState');
const showToast = runtimeScope.showToast;
if (typeof showToast !== 'function') throw new Error('compaction-viewer-presenters runtime dependency is unavailable: showToast');
/* ===== migrated source: compaction-viewer.js ===== */
/* ══════════════════════════════════════════════════════════════════════════
 * compaction-viewer.js — Right-side drawer for inspecting Context Snapshots
 * and Compaction History persisted in transcript_archive.
 *
 * Public API:
 *   openCompactionViewer(convId, archiveId?) — demand-loaded drawer entry
 *   closeCompactionViewer()                  — close and release open state
 *
 * Design architecture:
 *   - Single canonical localization & presentation authority via
 *     `runtimeScope.compactionPresentation` (`features/compaction-snapshot.ts`):
 *     zero raw English snake_case reason codes or jargon in primary UI.
 *   - Context Snapshot tab: proportional stacked token composition bar,
 *     active continuity summary card, preserved facts & anchors card,
 *     searchable/filterable snapshot messages with per-item copy and
 *     collapsible structured payloads.
 *   - Summary & Why tab: hero impact strip, plain-language "why & what"
 *     narrative, clean summary prose, and a collapsed <details> technical
 *     receipt preserving 100% diagnostic fidelity for engineers.
 *   - Compaction History tab: scannable event cards (plain-language title,
 *     localized status pill, relative+exact timestamp, visual before→after
 *     impact bar, strategy chip, 1–2 sentence explanation, and collapsed
 *     technical receipt disclosure).
 * ══════════════════════════════════════════════════════════════════════════ */
'use strict';

  // Composition-injected typed escapeHtml — no local re-implementation.
  const _esc = escapeHtml;

  const _pres = () => runtimeScope.compactionPresentation;

  const _fmtTokens = (n) => {
    const p = _pres();
    if (p && typeof p.formatTokenCompact === 'function') return p.formatTokenCompact(n);
    n = Number(n) || 0;
    if (n >= 1_000_000) return (n / 1_000_000).toFixed(2) + 'M';
    if (n >= 1_000) return (n / 1_000).toFixed(1) + 'K';
    return String(n);
  };

  const _fmtBytes = (n) => {
    n = Number(n) || 0;
    if (n >= 1024 * 1024) return (n / 1024 / 1024).toFixed(1) + ' MB';
    if (n >= 1024) return (n / 1024).toFixed(1) + ' KB';
    return n + ' B';
  };

  const _cvIco = (inner) => `<svg class="cd-ico" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${inner}</svg>`;

  // Defensive i18n shim — bundled with global t(), degrades safely if called in isolation.
  const _t = (key, params) => (typeof t === 'function')
    ? t(key, params)
    : (params ? key.replace(/\{(\w+)\}/g, (_m, k) => (k in params ? params[k] : '{' + k + '}')) : key);

  const _ICONS = {
    copy: _cvIco('<rect width="14" height="14" x="8" y="8" rx="2"/><path d="M4 16c-1.1 0-2-.9-2-2V4c0-1.1.9-2 2-2h10c1.1 0 2 .9 2 2"/>'),
    check: _cvIco('<path d="M20 6 9 17l-5-5"/>'),
    search: _cvIco('<circle cx="11" cy="11" r="8"/><path d="m21 21-4.3-4.3"/>'),
    image: _cvIco('<rect width="18" height="18" x="3" y="3" rx="2" ry="2"/><circle cx="9" cy="9" r="2"/><path d="m21 15-3.086-3.086a2 2 0 0 0-2.828 0L6 21"/>'),
    chevron: _cvIco('<path d="m9 18 6-6-6-6"/>'),
  };

  // ── Byte-bounded LRU: summary/raw projections ───────────────────────
  // Raw archives can be megabytes. Keep at most two projections / 8 MiB and
  // never retain a single payload that already exceeds the byte budget.
  const _PAYLOAD_CACHE_MAX_ENTRIES = 2;
  const _PAYLOAD_CACHE_MAX_BYTES = 8 * 1024 * 1024;
  const _payloadCache = new Map();
  let _payloadCacheBytes = 0;
  let _payloadCacheConv = null;

  function _cacheGet(key) {
    const record = _payloadCache.get(key);
    if (!record) return null;
    _payloadCache.delete(key);
    _payloadCache.set(key, record);
    return record.payload;
  }

  function _cachePut(key, payload, includeMessages) {
    const declared = Number(payload?.archive?.payloadSize) || 0;
    const estimatedBytes = includeMessages && declared > 0
      ? declared
      : JSON.stringify(payload || {}).length * 2;
    if (estimatedBytes > _PAYLOAD_CACHE_MAX_BYTES) return;
    const prior = _payloadCache.get(key);
    if (prior) {
      _payloadCacheBytes -= prior.bytes;
      _payloadCache.delete(key);
    }
    while (_payloadCache.size >= _PAYLOAD_CACHE_MAX_ENTRIES
           || _payloadCacheBytes + estimatedBytes > _PAYLOAD_CACHE_MAX_BYTES) {
      const oldestKey = _payloadCache.keys().next().value;
      if (oldestKey === undefined) break;
      const oldest = _payloadCache.get(oldestKey);
      _payloadCacheBytes -= oldest?.bytes || 0;
      _payloadCache.delete(oldestKey);
    }
    _payloadCache.set(key, { payload, bytes: estimatedBytes });
    _payloadCacheBytes += estimatedBytes;
  }

  function _copyTextWithFeedback(text, btn) {
    if (!text) return;
    if (!navigator.clipboard?.writeText) {
      if (typeof showToast === 'function') {
        showToast(_t('convLifecycle.copyFailed'), 'error');
      }
      return;
    }
    navigator.clipboard.writeText(text).then(() => {
      if (btn) {
        const prevHtml = btn.innerHTML;
        btn.classList.add('is-copied');
        btn.innerHTML = `${_ICONS.check}<span>${_esc(_t('compaction.snapshot.copiedText'))}</span>`;
        setTimeout(() => {
          if (btn.isConnected) {
            btn.classList.remove('is-copied');
            btn.innerHTML = prevHtml;
          }
        }, 1400);
      }
    }).catch((err) => {
      console.error('[compaction-viewer] text copy failed:', err);
      if (typeof showToast === 'function') {
        showToast(_t('compactionViewer.copyFailed', { err: err?.message || String(err || '') }), 'error');
      }
    });
  }

  // ────────────────────────────────────────────────────────────────────
  //  DOM: ensure the drawer exists exactly once
  // ────────────────────────────────────────────────────────────────────
  function _ensureDrawer() {
    let el = document.getElementById('compactionViewerDrawer');
    if (el) return el;

    el = document.createElement('div');
    el.id = 'compactionViewerDrawer';
    el.className = 'compaction-drawer';
    el.setAttribute('role', 'dialog');
    el.setAttribute('aria-labelledby', 'compactionViewerTitle');
    el.setAttribute('aria-hidden', 'true');
    el.innerHTML = `
      <div class="compaction-drawer-backdrop" data-close></div>
      <aside class="compaction-drawer-panel">
        <header class="compaction-drawer-header">
          <div class="compaction-drawer-title-row">
            <h3 id="compactionViewerTitle" data-i18n="compactionViewer.title">当前上下文快照</h3>
            <button type="button" class="compaction-drawer-close" data-close
                    aria-label="${_esc(_t('common.close'))}"
                    data-i18n-aria-label="common.close">
              <svg width="16" height="16" viewBox="0 0 24 24" fill="none"
                   stroke="currentColor" stroke-width="2"
                   stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                <path d="M18 6 6 18M6 6l12 12"/></svg>
            </button>
          </div>
          <p class="compaction-drawer-subtitle" data-i18n-html="compactionViewer.subtitle">
            这里展示的是已存储的<strong>压缩结果阶段</strong>消息，尚不包含后续运行时重组和供应商适配；不是首次 API 请求或最终传输内容。
          </p>
          <div class="compaction-drawer-meta"></div>
          <div class="compaction-drawer-tabs" role="tablist">
            <button type="button" class="compaction-tab is-active"
                    data-tab="messages" role="tab" aria-selected="true" data-i18n="compactionViewer.tabMessages">上下文快照</button>
            <button type="button" class="compaction-tab"
                    data-tab="summary"  role="tab" aria-selected="false" data-i18n="compactionViewer.tabSummary">整理说明与摘要</button>
            <button type="button" class="compaction-tab"
                    data-tab="history"  role="tab" aria-selected="false" data-i18n="compactionViewer.tabHistory">压缩历史</button>
          </div>
        </header>
        <div class="compaction-drawer-body">
          <div class="compaction-drawer-loading" data-i18n="compactionViewer.loading">加载中…</div>
          <div class="compaction-drawer-content"></div>
        </div>
        <footer class="compaction-drawer-footer">
          <button type="button" class="compaction-drawer-btn" data-action="copy-json" data-i18n="compactionViewer.copyJson">
            复制原始 JSON
          </button>
          <button type="button" class="compaction-drawer-btn" data-action="download" data-i18n="compactionViewer.download">
            下载完整快照
          </button>
        </footer>
      </aside>
    `;
    document.body.appendChild(el);
    if (typeof _applyI18n === 'function') _applyI18n();

    // Close handlers
    el.addEventListener('click', (e) => {
      const target = e.target;
      if (target && (target.dataset && target.dataset.close !== undefined
                || target.closest && target.closest('[data-close]'))) {
        closeCompactionViewer();
      }
    });
    // Tab switching
    el.querySelectorAll('.compaction-tab').forEach(btn => {
      btn.addEventListener('click', async () => {
        _setActiveTabButton(el, btn.dataset.tab || 'messages');
        await _renderActiveTab();
      });
    });
    // Escape key
    document.addEventListener('keydown', (e) => {
      if (e.key === 'Escape' && el.classList.contains('is-open')) {
        closeCompactionViewer();
      }
    });
    // Footer actions
    el.querySelector('[data-action="copy-json"]').addEventListener('click', _copyJson);
    el.querySelector('[data-action="download"]').addEventListener('click', _downloadSnapshot);
    return el;
  }

  function _setActiveTabButton(el, tabName) {
    el.querySelectorAll('.compaction-tab').forEach(b => {
      const active = b.dataset.tab === tabName;
      b.classList.toggle('is-active', active);
      b.setAttribute('aria-selected', active ? 'true' : 'false');
    });
  }

  // ────────────────────────────────────────────────────────────────────
  //  Per-open state (drawer is single-instance so we keep it here)
  // ────────────────────────────────────────────────────────────────────
  let _state = null;  // { convId, archiveId, listData, activeArchive, activeMessages, postMissing, searchQuery, filterGroup }

  async function _fetchList(convId) {
    if (_payloadCacheConv !== convId) {
      _payloadCache.clear();
      _payloadCacheBytes = 0;
      _payloadCacheConv = convId;
    }
    return CompactionHistoryState.list(convId, { force: true });
  }

  async function _fetchPayload(convId, archiveId, view = 'summary') {
    const key = `${convId}:${archiveId}:${view}`;
    const cached = _cacheGet(key);
    if (cached) return cached;
    const j = view === 'post'
      ? await Api.compactions.getPost(convId, archiveId)
      : await Api.compactions.getSummary(convId, archiveId);
    _cachePut(key, j, false);
    return j;
  }

  async function _ensureActiveMessages() {
    const state = _state;
    if (!state || !state.convId || !state.archiveId) return null;
    if (Array.isArray(state.activeMessages) || state.postMissing) return state.activeMessages;
    const version = state.selectionVersion;
    const payload = await _fetchPayload(state.convId, state.archiveId, 'post');
    if (_state !== state || state.selectionVersion !== version) return null;
    state.activeArchive = Object.assign({}, state.activeArchive || {}, payload.archive || {});
    state.postMissing = !Array.isArray(payload.postMessages);
    state.activeMessages = state.postMissing ? null : payload.postMessages;
    state.postSnapshot = payload.postSnapshot;
    _renderMeta();
    return _state.activeMessages;
  }

  // ────────────────────────────────────────────────────────────────────
  //  Shared visual primitives (Impact Strip + Status/Strategy Pills)
  // ────────────────────────────────────────────────────────────────────
  function _renderImpactStripHtml(record, options = {}) {
    const p = _pres();
    const impact = p.computeCompactionTokenImpact(record);
    const strategy = p.describeCompactionStrategy(record, _t);
    const prefix = impact.estimated ? '≈' : '';
    const hasDelta = impact.before > 0 && impact.after > 0;
    const savingsText = (hasDelta && impact.reductionPct !== null && impact.saved > 0)
      ? _t('compaction.history.savedTokens', {
        saved: prefix + _fmtTokens(impact.saved),
        pct: impact.reductionPct,
      })
      : _t('compaction.history.noReduction');
    const tokenRange = impact.before > 0
      ? `${prefix}${_fmtTokens(impact.before)} → ${impact.after > 0 ? prefix + _fmtTokens(impact.after) : '—'}`
      : (impact.after > 0 ? `${prefix}${_fmtTokens(impact.after)}` : '—');
    const msgsBefore = Number(record?.msgsBefore) || 0;
    const msgsAfter = Number(record?.msgsAfter) || 0;
    const msgDeltaHtml = (msgsBefore > 0 || msgsAfter > 0)
      ? `<span class="cd-impact-msgs">${_esc(_t('compaction.history.msgDelta', {
        before: msgsBefore || '?',
        after: msgsAfter || '?',
      }))}</span>`
      : '';
    const compactClass = options.compact ? ' is-compact' : '';
    return `
      <div class="cd-impact-strip${compactClass}">
        <div class="cd-impact-main">
          <div class="cd-impact-numbers">
            <span class="cd-impact-range">${_esc(tokenRange)}</span>
            <span class="cd-impact-saved${impact.saved > 0 ? ' is-positive' : ''}">${_esc(savingsText)}</span>
            ${msgDeltaHtml}
          </div>
          ${hasDelta ? `
            <div class="cd-impact-bar" aria-hidden="true">
              <span class="cd-impact-bar-before"></span>
              <span class="cd-impact-bar-after" style="width:${impact.afterBarPct}%"></span>
            </div>` : ''}
        </div>
        <span class="cd-strategy-chip cd-strategy-${_esc(strategy.kind)}">${_esc(strategy.label)}</span>
      </div>`;
  }

  function _renderMeta() {
    if (!_state || !_state.activeArchive) return;
    const a = _state.activeArchive;
    const el = _ensureDrawer().querySelector('.compaction-drawer-meta');
    const p = _pres();
    const reason = p.describeCompactionReason(a, _t);
    const status = p.describeCompactionStatus(a, _t);
    const time = p.formatCompactionTimestamp(a.createdAt, _t);
    const modelName = a.taskModel || a.model || '';
    const roundNum = Number(a.roundNum) || 0;

    el.innerHTML = `
      <div class="cd-header-summary">
        <div class="cd-header-summary-top">
          <span class="cd-reason-title">${_esc(reason.title)}</span>
          <span class="cd-status-pill cd-status-${_esc(status.tone)}">${_esc(status.label)}</span>
          ${time.combined ? `<span class="cd-timestamp" title="${_esc(time.exact)}">${_esc(time.combined)}</span>` : ''}
        </div>
        ${_renderImpactStripHtml(a, { compact: true })}
        <div class="cd-header-meta-chips">
          ${modelName ? `<span class="cd-meta-chip"><span class="cd-meta-chip-k">${_esc(_t('compactionViewer.metaModel'))}</span><code>${_esc(modelName)}</code></span>` : ''}
          ${roundNum > 0 ? `<span class="cd-meta-chip"><span class="cd-meta-chip-k">${_esc(_t('compactionViewer.metaRound'))}</span><span>#${roundNum}</span></span>` : ''}
        </div>
      </div>
    `;
  }

  // ────────────────────────────────────────────────────────────────────
  //  Tab 1: Context Snapshot ("当前上下文快照")
  // ────────────────────────────────────────────────────────────────────
  function _renderCompositionCard(messages, archive) {
    const p = _pres();
    const comp = p.computeSnapshotTokenComposition(messages, archive, _t);
    if (!comp.segments.length && comp.totalTokens <= 0) return '';
    const prefix = comp.estimated ? '≈' : '';
    const headline = comp.windowTokens
      ? _t('compaction.snapshot.windowUsage', {
        pct: comp.windowUsagePct != null ? comp.windowUsagePct : 0,
        total: prefix + _fmtTokens(comp.totalTokens),
        window: _fmtTokens(comp.windowTokens),
      })
      : _t('compaction.snapshot.snapshotTotal', {
        total: prefix + _fmtTokens(comp.totalTokens),
      });

    const barSegments = comp.segments.map((seg) => {
      const widthPct = comp.windowTokens
        ? (seg.pctOfWindow ?? 0)
        : seg.pctOfSnapshot;
      const pctDisplay = comp.windowTokens ? seg.pctOfWindow : seg.pctOfSnapshot;
      return `<span class="cd-comp-seg cd-comp-seg-${_esc(seg.key)}" style="width:${Math.max(0.6, widthPct)}%" title="${_esc(seg.label)}: ${_esc(prefix + _fmtTokens(seg.tokens))} (${pctDisplay}%)"></span>`;
    }).join('');

    const headroomSeg = (comp.windowTokens && comp.headroomPctOfWindow && comp.headroomPctOfWindow > 0)
      ? `<span class="cd-comp-seg cd-comp-seg-headroom" style="width:${comp.headroomPctOfWindow}%" title="${_esc(p.segmentHeadroomLabel(_t))}: ${_esc(_fmtTokens(comp.headroomTokens))} (${comp.headroomPctOfWindow}%)"></span>`
      : '';

    const legendItems = comp.segments.map((seg) => {
      const pctDisplay = comp.windowTokens ? seg.pctOfWindow : seg.pctOfSnapshot;
      return `
        <div class="cd-comp-legend-item">
          <span class="cd-comp-dot cd-comp-seg-${_esc(seg.key)}" aria-hidden="true"></span>
          <span class="cd-comp-legend-label">${_esc(seg.label)}</span>
          <span class="cd-comp-legend-val">${_esc(prefix + _fmtTokens(seg.tokens))}</span>
          <span class="cd-comp-legend-pct">${pctDisplay}%</span>
        </div>`;
    }).join('');

    const headroomLegend = (comp.windowTokens && comp.headroomTokens != null && comp.headroomTokens > 0)
      ? `
        <div class="cd-comp-legend-item is-headroom">
          <span class="cd-comp-dot cd-comp-seg-headroom" aria-hidden="true"></span>
          <span class="cd-comp-legend-label">${_esc(p.segmentHeadroomLabel(_t))}</span>
          <span class="cd-comp-legend-val">${_esc(_fmtTokens(comp.headroomTokens))}</span>
          <span class="cd-comp-legend-pct">${comp.headroomPctOfWindow}%</span>
        </div>`
      : '';

    return `
      <section class="cd-card cd-composition-card">
        <div class="cd-card-head">
          <h4 class="cd-card-title">${_esc(_t('compaction.snapshot.compositionTitle'))}</h4>
          <span class="cd-card-meta">${_esc(headline)}</span>
        </div>
        <div class="cd-comp-bar" role="img" aria-label="${_esc(headline)}">
          ${barSegments}${headroomSeg}
        </div>
        <div class="cd-comp-legend">
          ${legendItems}${headroomLegend}
        </div>
      </section>`;
  }

  function _renderContinuityCard(continuitySummary) {
    if (!continuitySummary) return '';
    return `
      <section class="cd-card cd-continuity-card" data-compaction-summary-card="1">
        <div class="cd-card-head">
          <h4 class="cd-card-title">${_esc(_t('compaction.snapshot.summaryCardTitle'))}</h4>
          <button type="button" class="cd-inline-btn" data-copy-summary>
            ${_ICONS.copy}<span>${_esc(_t('compaction.snapshot.copyText'))}</span>
          </button>
        </div>
        <div class="cd-prose-block">${_esc(continuitySummary)}</div>
      </section>`;
  }

  function _renderPreservedFactsCard(facts) {
    if (!facts || !facts.hasAny) return '';
    const groups = [];
    if (facts.decisions.length) {
      groups.push(`
        <div class="cd-facts-group">
          <div class="cd-facts-label">${_esc(_t('compaction.snapshot.decisionsLabel'))}</div>
          <ul class="cd-facts-list">${facts.decisions.map(d => `<li>${_esc(d)}</li>`).join('')}</ul>
        </div>`);
    }
    if (facts.rejectedAlternatives.length) {
      groups.push(`
        <div class="cd-facts-group">
          <div class="cd-facts-label">${_esc(_t('compaction.snapshot.rejectedLabel'))}</div>
          <ul class="cd-facts-list">${facts.rejectedAlternatives.map(d => `<li>${_esc(d)}</li>`).join('')}</ul>
        </div>`);
    }
    if (facts.unresolvedThreads.length) {
      groups.push(`
        <div class="cd-facts-group">
          <div class="cd-facts-label">${_esc(_t('compaction.snapshot.unresolvedLabel'))}</div>
          <ul class="cd-facts-list">${facts.unresolvedThreads.map(d => `<li>${_esc(d)}</li>`).join('')}</ul>
        </div>`);
    }
    if (facts.touchedFiles.length) {
      groups.push(`
        <div class="cd-facts-group">
          <div class="cd-facts-label">${_esc(_t('compaction.snapshot.filesLabel'))}</div>
          <div class="cd-file-chips">${facts.touchedFiles.map(f => `<code class="cd-file-chip" title="${_esc(f)}">${_esc(f)}</code>`).join('')}</div>
        </div>`);
    }
    return `
      <section class="cd-card cd-facts-card">
        <div class="cd-card-head">
          <h4 class="cd-card-title">${_esc(_t('compaction.snapshot.factsCardTitle'))}</h4>
          ${facts.objectiveAnchored ? `<span class="cd-anchor-badge">${_esc(_t('compaction.snapshot.objectiveAnchored'))}</span>` : ''}
        </div>
        ${groups.length ? `<div class="cd-facts-grid">${groups.join('')}</div>` : ''}
      </section>`;
  }

  function _renderMessagesTab() {
    const el = _ensureDrawer().querySelector('.compaction-drawer-content');
    const messages = (_state && _state.activeMessages) || [];
    const archive = (_state && _state.activeArchive) || {};
    if (_state && _state.postMissing) {
      el.innerHTML = `<div class="cd-empty">${_esc(_t('compactionViewer.postMissing'))}</div>`;
      return;
    }
    if (!messages.length) {
      el.innerHTML = `<div class="cd-empty">${_esc(_t('compactionViewer.emptySnapshot'))}</div>`;
      return;
    }

    const p = _pres();
    const sections = p.extractSnapshotSections(messages, archive);
    const activeFilter = (_state && _state.filterGroup) || 'all';
    const searchQuery = (_state && _state.searchQuery) || '';

    const compositionHtml = _renderCompositionCard(messages, archive);
    const summaryCardHtml = _renderContinuityCard(sections.continuitySummary);
    const factsCardHtml = _renderPreservedFactsCard(sections.preservedFacts);

    const filterButtons = [
      ['all', _t('compaction.snapshot.filterAll')],
      ['summary', _t('compaction.snapshot.filterSummary')],
      ['conversation', _t('compaction.snapshot.filterConversation')],
      ['tools', _t('compaction.snapshot.filterTools')],
      ['system', _t('compaction.snapshot.filterSystem')],
    ].map(([id, label]) => `
      <button type="button" class="cd-filter-chip${activeFilter === id ? ' is-active' : ''}"
              data-filter-group="${_esc(id)}" aria-pressed="${activeFilter === id ? 'true' : 'false'}">
        ${_esc(label)}
      </button>`).join('');

    const parts = sections.items.map((item) => _renderMessage(item));

    el.innerHTML = `
      <div class="cd-snapshot-stack">
        ${compositionHtml}
        ${summaryCardHtml}
        ${factsCardHtml}
        <section class="cd-card cd-turns-card">
          <div class="cd-card-head">
            <h4 class="cd-card-title">${_esc(_t('compaction.snapshot.recentTurnsTitle'))}</h4>
            <div class="cd-turns-head-actions">
              <span class="cd-card-meta" data-msg-count>${_esc(_t('compaction.snapshot.msgCount', {
                shown: sections.items.length,
                total: sections.items.length,
              }))}</span>
              <button type="button" class="cd-inline-btn" data-jump-summary>${_esc(_t('compactionViewer.jumpSummary'))}</button>
            </div>
          </div>
          <p class="cd-stage-caption">${_esc(_t('compactionViewer.stageCaption'))}</p>
          <div class="cd-snapshot-toolbar">
            <label class="cd-search-box">
              ${_ICONS.search}
              <input type="search" class="cd-search-input" data-snapshot-search
                     value="${_esc(searchQuery)}"
                     placeholder="${_esc(_t('compaction.snapshot.searchPlaceholder'))}" />
            </label>
            <div class="cd-filter-bar" role="group">
              ${filterButtons}
            </div>
          </div>
          <div class="cd-empty cd-filter-empty" data-filter-empty hidden>${_esc(_t('compaction.snapshot.noFilterMatches'))}</div>
          <ol class="compaction-msg-list">${parts.join('')}</ol>
        </section>
      </div>`;

    const jump = el.querySelector('[data-jump-summary]');
    if (jump) {
      jump.disabled = !el.querySelector('[data-compaction-summary-card], [data-compaction-kind="summary"], [data-compaction-kind="recovery"]');
      jump.addEventListener('click', () => jumpToCompactionSummary(el));
    }

    const copySummaryBtn = el.querySelector('[data-copy-summary]');
    if (copySummaryBtn) {
      copySummaryBtn.addEventListener('click', () => _copyTextWithFeedback(sections.continuitySummary, copySummaryBtn));
    }

    // Bind O(n) in-place search & category filtering without rebuilding DOM.
    const msgNodes = [...el.querySelectorAll('.compaction-msg-list > .cd-msg')];
    const countNode = el.querySelector('[data-msg-count]');
    const emptyFilterNode = el.querySelector('[data-filter-empty]');
    const applyFilter = () => {
      const group = (_state && _state.filterGroup) || 'all';
      const query = String((_state && _state.searchQuery) || '').trim().toLowerCase();
      let shown = 0;
      for (let i = 0; i < msgNodes.length; i += 1) {
        const node = msgNodes[i];
        const item = sections.items[i];
        const groupOk = group === 'all' || item.filterGroup === group;
        const queryOk = !query || item.searchableText.includes(query);
        const visible = groupOk && queryOk;
        node.hidden = !visible;
        if (visible) shown += 1;
      }
      if (countNode) {
        countNode.textContent = _t('compaction.snapshot.msgCount', {
          shown,
          total: sections.items.length,
        });
      }
      if (emptyFilterNode) emptyFilterNode.hidden = shown > 0;
    };

    const searchInput = el.querySelector('[data-snapshot-search]');
    if (searchInput) {
      searchInput.addEventListener('input', () => {
        if (_state) _state.searchQuery = searchInput.value;
        applyFilter();
      });
    }
    el.querySelectorAll('[data-filter-group]').forEach((chip) => {
      chip.addEventListener('click', () => {
        const nextGroup = chip.dataset.filterGroup || 'all';
        if (_state) _state.filterGroup = nextGroup;
        el.querySelectorAll('[data-filter-group]').forEach((other) => {
          const active = other.dataset.filterGroup === nextGroup;
          other.classList.toggle('is-active', active);
          other.setAttribute('aria-pressed', active ? 'true' : 'false');
        });
        applyFilter();
      });
    });
    applyFilter();

    // Per-message copy buttons
    el.querySelectorAll('[data-copy-msg]').forEach((btn) => {
      btn.addEventListener('click', () => {
        const idx = Number(btn.dataset.copyMsg);
        const item = sections.items[idx];
        if (item) _copyTextWithFeedback(item.copyText, btn);
      });
    });

    // Wire up expandable images
    el.querySelectorAll('[data-reveal-image]').forEach(btn => {
      btn.addEventListener('click', () => {
        const imgUrl = btn.dataset.imgUrl;
        const ph = btn.parentElement;
        ph.innerHTML = `<img src="${_esc(imgUrl)}" alt="" />`;
      });
    });

    // Wire up large-text reveal
    el.querySelectorAll('[data-reveal-content]').forEach(btn => {
      btn.addEventListener('click', () => {
        const index = Number(btn.dataset.messageIndex);
        const message = _state?.activeMessages?.[index];
        const code = btn.parentElement?.querySelector('code');
        if (!code || typeof message?.content !== 'string') return;
        code.textContent = message.content;
        btn.remove();
      });
    });
  }

  function _renderMessage(item) {
    const p = _pres();
    const m = item.message;
    const idx = item.index;
    const kind = item.producerKind;
    const role = item.role;
    const roleLabel = p.describeCompactionMessageRole(role, _t);
    let inner = '';

    // Tool calls: scannable key-value summary chips in primary view + collapsible raw JSON.
    if (Array.isArray(m.tool_calls) && m.tool_calls.length) {
      const tcs = m.tool_calls.map(tc => {
        const fn = (tc && tc.function) || {};
        const parsed = p.summarizeToolArguments(fn.arguments);
        const pairsHtml = parsed.summaryPairs.length
          ? `<div class="cd-toolcall-kv">${parsed.summaryPairs.map(pair => `
              <span class="cd-kv-chip"><span class="cd-kv-k">${_esc(pair.key)}</span><span class="cd-kv-v">${_esc(pair.value)}</span></span>`).join('')}</div>`
          : '';
        const rawPreview = parsed.rawText.length > 2000
          ? parsed.rawText.slice(0, 2000) + `\n${_t('compaction.snapshot.truncatedHint', { chars: parsed.rawText.length.toLocaleString() })}`
          : parsed.rawText;
        const rawDisclosure = rawPreview
          ? `<details class="cd-raw-payload"><summary class="ui-disclosure">${_esc(_t('compaction.snapshot.rawPayloadToggle'))}</summary><pre class="cd-toolcall-args"><code>${_esc(rawPreview)}</code></pre></details>`
          : '';
        return `<div class="cd-toolcall">
          <div class="cd-toolcall-name">
            <span class="cd-toolcall-badge">${_esc(_t('compaction.snapshot.toolCallLabel'))}</span>
            <strong>${_esc(fn.name || '?')}</strong>
          </div>
          ${pairsHtml}
          ${rawDisclosure}
        </div>`;
      }).join('');
      inner += tcs;
    }

    // Message content: clean readable text without raw XML handoff clutter
    if (typeof m.content === 'string') {
      const displayContent = (kind === 'summary' || kind === 'recovery')
        ? p.stripHandoffEnvelope(m.content)
        : m.content;
      const previewLimit = 16_000;
      if (displayContent.length > previewLimit) {
        const preview = displayContent.slice(0, 12_000)
          + `\n\n${_t('compaction.snapshot.truncatedHint', { chars: displayContent.length.toLocaleString() })}\n\n`
          + displayContent.slice(-2_000);
        inner += `<div class="cd-large-content"><pre class="cd-content"><code>${_esc(preview)}</code></pre>
          <button type="button" class="compaction-drawer-btn" data-reveal-content
                  data-message-index="${idx}">${_esc(_t('compaction.snapshot.revealFull', { chars: displayContent.length.toLocaleString() }))}</button></div>`;
      } else if (displayContent) {
        inner += `<pre class="cd-content"><code>${_esc(displayContent)}</code></pre>`;
      }
    } else if (Array.isArray(m.content)) {
      const blocks = m.content.map(blk => _renderContentBlock(blk)).join('');
      inner += `<div class="cd-content-blocks">${blocks}</div>`;
    } else if (m.content != null) {
      inner += `<details class="cd-raw-payload"><summary class="ui-disclosure">${_esc(_t('compaction.snapshot.rawPayloadToggle'))}</summary><pre class="cd-content"><code>${_esc(JSON.stringify(m.content, null, 2))}</code></pre></details>`;
    }

    if (m.thinking) {
      inner += `<details class="cd-thinking"><summary class="ui-disclosure">${_esc(_t('compaction.snapshot.reasoningToggle', { chars: m.thinking.length.toLocaleString() }))}</summary><pre><code>${_esc(m.thinking)}</code></pre></details>`;
    }

    const toolNameBadge = m.name ? `<span class="cd-msg-pill">${_esc(m.name)}</span>` : '';
    const sourceBadge = kind !== 'unknown'
      ? `<span class="cd-msg-source cd-msg-source-${_esc(kind)}" title="${_esc(_t('compactionViewer.source'))}">${_esc(_t('compactionViewer.source.' + kind))}</span>`
      : '';

    return `<li class="cd-msg cd-msg-${_esc(role)}" data-compaction-kind="${_esc(kind)}">
      <div class="cd-msg-head">
        <span class="cd-msg-idx">#${idx + 1}</span>
        <span class="cd-msg-role" title="${_esc(_t('compactionViewer.role'))}">${_esc(roleLabel)}</span>
        ${sourceBadge}
        ${toolNameBadge}
        <span class="cd-msg-tokens">≈${_esc(_fmtTokens(item.estimatedTokens))}</span>
        ${item.copyText ? `<button type="button" class="cd-msg-copy" data-copy-msg="${idx}" title="${_esc(_t('compaction.snapshot.copyText'))}">${_ICONS.copy}<span>${_esc(_t('compaction.snapshot.copyText'))}</span></button>` : ''}
      </div>
      <div class="cd-msg-body">${inner || `<em class="cd-empty-body">${_esc(_t('compaction.snapshot.emptyMessage'))}</em>`}</div>
    </li>`;
  }

  function _renderContentBlock(blk) {
    if (!blk || typeof blk !== 'object') {
      return `<details class="cd-raw-payload"><summary class="ui-disclosure">${_esc(_t('compaction.snapshot.rawPayloadToggle'))}</summary><pre class="cd-content"><code>${_esc(JSON.stringify(blk))}</code></pre></details>`;
    }
    const type = blk.type;
    if (type === 'text') {
      return `<pre class="cd-content"><code>${_esc(blk.text || '')}</code></pre>`;
    }
    if (type === 'image_url') {
      const url = (blk.image_url && blk.image_url.url) || '';
      const sizeLabel = _fmtBytes(url.length);
      return `<div class="cd-image-block">
        <div class="cd-image-head">${_ICONS.image}<span>${_esc(_t('compaction.snapshot.imageAttachment', { size: sizeLabel }))}</span></div>
        <div class="cd-image-placeholder">
          <button type="button" data-reveal-image
                  data-img-url="${_esc(url)}">${_esc(_t('compactionViewer.revealImage'))}</button>
        </div>
      </div>`;
    }
    return `<details class="cd-raw-payload"><summary class="ui-disclosure">${_esc(_t('compaction.snapshot.rawPayloadToggle'))}</summary><pre class="cd-content"><code>${_esc(JSON.stringify(blk, null, 2))}</code></pre></details>`;
  }

  // ────────────────────────────────────────────────────────────────────
  //  Tab 2: Summary & Why ("整理说明与摘要") + Collapsible Technical Receipt
  // ────────────────────────────────────────────────────────────────────
  const _receiptMetric = (label, value) => `
    <div class="cd-receipt-metric">
      <span>${_esc(label)}</span><strong>${_esc(String(value))}</strong>
    </div>`;

  function _renderTechnicalReceipt(archive) {
    const receipt = archive?.receipt && typeof archive.receipt === 'object' ? archive.receipt : null;
    const p = _pres();
    const reason = p.describeCompactionReason(archive, _t);
    const strategy = p.describeCompactionStrategy(archive, _t);
    const phase = p.describeCompactionPhase(archive, _t);
    const time = p.formatCompactionTimestamp(archive?.createdAt, _t);
    const unknown = _t('compactionViewer.receiptUnknown');
    const finite = value => typeof value === 'number' && Number.isFinite(value) && value >= 0;
    const tokens = value => finite(value) ? _fmtTokens(value) : unknown;
    const count = value => finite(value) ? value.toLocaleString() : unknown;
    const boolean = value => typeof value === 'boolean'
      ? _t(value ? 'compactionViewer.yes' : 'compactionViewer.no') : unknown;
    const usd = (value, known) => known === true && finite(value)
      ? (value > 0 && value < 0.000001 ? '< $0.000001' : `$${value.toFixed(6)}`) : unknown;

    const retention = receipt?.retention || {};
    const summary = receipt?.summary || {};
    const usage = summary.usage || {};
    const route = summary.route || {};
    const cost = summary.cost || {};
    const budget = receipt?.contextBudget || null;
    const economics = receipt?.economics || null;
    const evidence = receipt?.evidence || null;
    const recovery = receipt?.recovery || null;

    const decisionLabels = {
      safety: 'compactionViewer.decision.safety',
      economic: 'compactionViewer.decision.economic',
      manual: 'compactionViewer.decision.manual',
    };
    const decisionLabel = Object.prototype.hasOwnProperty.call(decisionLabels, budget?.decisionKind)
      ? _t(decisionLabels[budget.decisionKind]) : unknown;
    const policyLabels = {
      main: 'compactionViewer.policy.main',
      'qualified-cheapest': 'compactionViewer.policy.qualifiedCheapest',
    };
    const policyLabel = Object.prototype.hasOwnProperty.call(policyLabels, route.policy)
      ? _t(policyLabels[route.policy]) : (route.policy || unknown);

    const routeReasonLabel = route.reason ? p.describeCompactionRouteReason(route.reason, _t) : unknown;

    const identityRows = [
      _receiptMetric(_t('compaction.tech.reasonCode'), reason.rawCode || reason.code),
      _receiptMetric(_t('compaction.tech.trigger'), archive?.trigger || receipt?.trigger || unknown),
      _receiptMetric(_t('compaction.tech.layerPhase'), `${strategy.layerLabel} · ${phase.label}`),
      _receiptMetric(_t('compaction.tech.strategy'), strategy.rawStrategy || strategy.label),
      _receiptMetric(_t('compaction.tech.implementation'), strategy.rawImplementation || unknown),
      _receiptMetric(_t('compaction.tech.continuation'), receipt?.continuation?.format || unknown),
      _receiptMetric(_t('compaction.tech.archiveId'), archive?.id || unknown),
      archive?.taskId ? _receiptMetric(_t('compaction.tech.taskId'), String(archive.taskId).slice(0, 12)) : '',
      _receiptMetric(_t('compactionViewer.metaType'), _t('compactionViewer.trigger.' + (archive?.trigger || 'force'))),
      _receiptMetric(_t('compactionViewer.metaTime'), time.exact || unknown),
      _receiptMetric(_t('compactionViewer.metaMsgs'), `${archive?.msgsBefore || '?'} → ${archive?.msgsAfter || '?'}`),
      _receiptMetric(_t('compactionViewer.metaReason'), reason.title),
      _receiptMetric(_t('compaction.tech.payloadSize'), archive?.payloadSize ? _fmtBytes(archive.payloadSize) : unknown),
    ].join('');

    const recentFiles = Array.isArray(retention.recentFiles) ? retention.recentFiles.slice(0, 8) : [];
    const recentFilesBlock = recentFiles.length ? `
      <div class="cd-receipt-files">
        <span>${_esc(_t('compactionViewer.receiptRecentFiles'))}</span>
        <ul>${recentFiles.map((path) => `<li><code>${_esc(path)}</code></li>`).join('')}</ul>
      </div>` : '';

    const retentionBlock = receipt ? `
      <section class="cd-receipt-group">
        <h4>${_esc(_t('compactionViewer.receiptRetention'))}</h4>
        <div class="cd-receipt-metrics">
          ${_receiptMetric(_t('compactionViewer.receiptSummarized'), retention.summarizedMessages || 0)}
          ${_receiptMetric(_t('compactionViewer.receiptPreservedTurns'), retention.preservedTurns || 0)}
          ${_receiptMetric(_t('compactionViewer.receiptFoldedRounds'), retention.foldedToolRounds || 0)}
          ${_receiptMetric(_t('compactionViewer.receiptVerbatimUsers'), retention.retainedUserMessages || 0)}
        </div>
        <div class="cd-receipt-flags">
          <span class="${retention.objectiveAnchored ? 'is-on' : ''}">${_esc(_t('compactionViewer.receiptObjectiveAnchor'))}</span>
          <span class="${retention.turnDiffIncluded ? 'is-on' : ''}">${_esc(_t('compactionViewer.receiptTurnDiff'))}</span>
        </div>
        ${recentFilesBlock}
      </section>` : '';

    const calls = Array.isArray(cost.calls) ? cost.calls.slice(0, 16).filter(call => call && typeof call === 'object') : [];
    const callsBlock = calls.length ? `<details class="cd-receipt-files">
      <summary class="ui-disclosure">${_esc(_t('compactionViewer.receiptAttempts'))}</summary>
      <ul>${calls.map(call => `<li><code>${_esc(call.model || unknown)}</code> · <code>${_esc(call.providerId || unknown)}</code> · ${_esc(usd(call.costUsd, call.known))}${call.reason ? ` · ${_esc(call.reason)}` : ''}</li>`).join('')}</ul>
    </details>` : '';

    const summaryRunBlock = receipt?.summary ? `
      <section class="cd-receipt-group">
        <h4>${_esc(_t('compactionViewer.receiptSummaryRun'))}</h4>
        <div class="cd-receipt-metrics">
          ${_receiptMetric(_t('compactionViewer.receiptModel'), route.modelId || unknown)}
          ${_receiptMetric(_t('compactionViewer.receiptProvider'), route.providerId || unknown)}
          ${_receiptMetric(_t('compactionViewer.receiptRoutePolicy'), policyLabel)}
          ${_receiptMetric(_t('compactionViewer.receiptRouteReason'), routeReasonLabel)}
          ${_receiptMetric(_t('compactionViewer.receiptComplete'), boolean(summary.complete))}
          ${_receiptMetric(_t('compactionViewer.receiptAccepted'), boolean(summary.accepted))}
          ${_receiptMetric(_t('compactionViewer.receiptPricingKnown'), boolean(cost.known))}
          ${_receiptMetric(_t('compactionViewer.receiptUsd'), usd(cost.costUsd, cost.known))}
          ${cost.known === false && finite(cost.knownCostUsd)
            ? _receiptMetric(_t('compactionViewer.receiptKnownSubtotal'), usd(cost.knownCostUsd, true)) : ''}
          ${_receiptMetric(_t('compactionViewer.receiptDuration'), finite(summary.durationMs) ? `${count(summary.durationMs)} ms` : unknown)}
          ${_receiptMetric(_t('compactionViewer.receiptUsage'), `${tokens(usage.inputTokens)} + ${tokens(usage.outputTokens)}`)}
          ${_receiptMetric(_t('compactionViewer.receiptProjectedUsage'), tokens(summary.projectedUsageTokens))}
          ${_receiptMetric(_t('compactionViewer.receiptSummaryChars'), count(summary.chars))}
        </div>
        ${callsBlock}
      </section>` : '';

    const budgetBlock = budget ? `
      <section class="cd-receipt-group">
        <h4>${_esc(_t('compactionViewer.receiptBudget'))}</h4>
        <div class="cd-receipt-metrics">
          ${_receiptMetric(_t('compactionViewer.receiptDecision'), decisionLabel)}
          ${_receiptMetric(_t('compactionViewer.receiptWindow'), tokens(budget.routeWindowTokens))}
          ${_receiptMetric(_t('compactionViewer.receiptCeiling'), tokens(budget.hardCeilingTokens))}
          ${_receiptMetric(_t('compactionViewer.receiptRendered'), tokens(budget.renderedPromptTokens))}
          ${_receiptMetric(_t('compactionViewer.receiptReserve'), tokens(budget.reserveTokens))}
          ${_receiptMetric(_t('compactionViewer.receiptEconomicTarget'), tokens(budget.economicTargetTokens))}
        </div>
        <p class="cd-receipt-caveat">${_esc(_t('compactionViewer.receiptBudgetCaveat'))}</p>
      </section>` : '';

    const economicsBlock = economics ? `
      <section class="cd-receipt-group">
        <h4>${_esc(_t('compactionViewer.receiptEconomics'))}</h4>
        <div class="cd-receipt-metrics">
          ${_receiptMetric(_t('compactionViewer.receiptDroppedTokens'), tokens(economics.droppedTokens))}
          ${_receiptMetric(_t('compactionViewer.receiptCacheRewrite'), tokens(economics.cacheRewriteTokens))}
          ${_receiptMetric(_t('compactionViewer.receiptPricingKnown'), boolean(economics.pricingKnown))}
          ${_receiptMetric(_t('compactionViewer.receiptSummaryCost'), usd(economics.summaryCostUsd, economics.pricingKnown))}
          ${_receiptMetric(_t('compactionViewer.receiptCacheRewriteUsd'), usd(economics.cacheRewriteCostUsd, economics.pricingKnown))}
          ${_receiptMetric(_t('compactionViewer.receiptPayback'), economics.pricingKnown === true
            ? (finite(economics.paybackRounds) ? _t('compactionViewer.receiptRounds', { n: economics.paybackRounds })
              : (economics.paybackRounds === null ? _t('compactionViewer.receiptNoFinitePayback') : unknown))
            : unknown)}
        </div>
      </section>` : '';

    const evidenceBlock = evidence ? `
      <section class="cd-receipt-group">
        <h4>${_esc(_t('compactionViewer.receiptEvidence'))}</h4>
        <div class="cd-receipt-metrics">
          ${_receiptMetric(_t('compactionViewer.receiptEvidenceRetained'), evidence.retainedCount || 0)}
          ${_receiptMetric(_t('compactionViewer.receiptEvidenceLost'), evidence.lostCount || 0)}
        </div>
      </section>` : '';

    const recoveryBlock = recovery ? `
      <section class="cd-receipt-group">
        <h4>${_esc(_t('compactionViewer.receiptRecovery'))}</h4>
        <div class="cd-receipt-metrics">
          ${_receiptMetric(_t('compactionViewer.receiptStrippedImages'), recovery.strippedImages || 0)}
          ${_receiptMetric(_t('compactionViewer.receiptTruncatedChars'), Number(recovery.truncatedChars || 0).toLocaleString())}
          ${_receiptMetric(_t('compactionViewer.receiptDroppedMessages'), recovery.droppedMessages || 0)}
          ${_receiptMetric(_t('compactionViewer.receiptWireBytes'), `${_fmtBytes(recovery.wireBytesBefore)} → ${_fmtBytes(recovery.wireBytesAfter)}`)}
        </div>
      </section>` : '';

    const rawDetailRow = reason.rawDetail
      ? `<div class="cd-tech-raw"><span>${_esc(_t('compaction.tech.rawDetail'))}</span><code>${_esc(reason.rawDetail)}</code></div>`
      : '';

    return `
      <details class="cd-tech-details">
        <summary class="ui-disclosure cd-tech-summary">
          ${_ICONS.chevron}
          <span>${_esc(_t('compaction.tech.toggle'))}</span>
          <span class="cd-tech-summary-code">${_esc(reason.code)}</span>
        </summary>
        <div class="cd-tech-body">
          <div class="cd-receipt-groups">
            <section class="cd-receipt-group">
              <h4>${_esc(_t('compactionViewer.receiptTitle'))}</h4>
              <div class="cd-receipt-metrics">${identityRows}</div>
              ${rawDetailRow}
            </section>
            ${retentionBlock}
            ${summaryRunBlock}
            ${budgetBlock}
            ${economicsBlock}
            ${evidenceBlock}
            ${recoveryBlock}
          </div>
          ${receipt ? `<p class="cd-receipt-caveat">${_esc(_t('compactionViewer.receiptCostCaveat'))}</p>` : ''}
        </div>
      </details>`;
  }

  function _renderSummaryTab() {
    const el = _ensureDrawer().querySelector('.compaction-drawer-content');
    const a = _state && _state.activeArchive;
    if (!a) return;
    const p = _pres();
    const reason = p.describeCompactionReason(a, _t);
    const status = p.describeCompactionStatus(a, _t);
    const strategy = p.describeCompactionStrategy(a, _t);
    const phase = p.describeCompactionPhase(a, _t);
    const explain = p.buildCompactionPlainExplanation(a, _t);
    const cleanSummary = p.stripHandoffEnvelope(a.summary || '');

    const heroCard = `
      <section class="cd-card cd-hero-card">
        <div class="cd-hero-top">
          <h4 class="cd-hero-title">${_esc(reason.title)}</h4>
          <span class="cd-status-pill cd-status-${_esc(status.tone)}">${_esc(status.label)}</span>
        </div>
        <div class="cd-hero-badges">
          <span class="cd-meta-pill">${_esc(strategy.layerLabel)}</span>
          <span class="cd-meta-pill">${_esc(phase.label)}</span>
        </div>
        ${_renderImpactStripHtml(a)}
        <div class="cd-explain-box">
          <div class="cd-explain-heading">${_esc(p.explainHeadingLabel(_t))}</div>
          <p class="cd-explain-text">${_esc(explain.why)}</p>
          ${explain.what ? `<p class="cd-explain-what">${_esc(explain.what)}</p>` : ''}
        </div>
      </section>`;

    let summarySection;
    if (a.receipt?.summary?.complete === false && a.summary) {
      summarySection = `<div class="cd-empty">${_esc(_t('compactionViewer.incompleteSummaryHidden'))}</div>`;
    } else if (!cleanSummary) {
      summarySection = `<div class="cd-empty">
        <p>${_esc(_t('compactionViewer.noSummary1'))}</p>
        <p>${_esc(_t('compactionViewer.noSummary2'))}</p>
      </div>`;
    } else {
      summarySection = `
        <section class="cd-card cd-summary-card">
          <div class="cd-card-head">
            <h4 class="cd-card-title">${_esc(_t('compactionViewer.receiptSummaryText'))}</h4>
            <button type="button" class="cd-inline-btn" data-copy-summary-tab>
              ${_ICONS.copy}<span>${_esc(_t('compaction.snapshot.copyText'))}</span>
            </button>
          </div>
          <pre class="cd-summary"><code>${_esc(cleanSummary)}</code></pre>
        </section>`;
    }

    el.innerHTML = `<div class="cd-snapshot-stack">${heroCard}${summarySection}${_renderTechnicalReceipt(a)}</div>`;
    const copyBtn = el.querySelector('[data-copy-summary-tab]');
    if (copyBtn) {
      copyBtn.addEventListener('click', () => _copyTextWithFeedback(cleanSummary, copyBtn));
    }
  }

  // ────────────────────────────────────────────────────────────────────
  //  Tab 3: Compaction History ("压缩历史")
  // ────────────────────────────────────────────────────────────────────
  function _renderHistoryTab() {
    const el = _ensureDrawer().querySelector('.compaction-drawer-content');
    const rawList = (_state && _state.listData && _state.listData.compactions) || [];
    if (!rawList.length) {
      el.innerHTML = `<div class="cd-empty">${_esc(_t('compactionViewer.noHistory'))}</div>`;
      return;
    }

    const p = _pres();
    // Newest-first so the latest compaction event is immediately visible.
    const list = [...rawList].sort((left, right) => (Number(right?.createdAt) || 0) - (Number(left?.createdAt) || 0));

    const rows = list.map((c) => {
      const isActive = (_state.archiveId === c.id);
      const reason = p.describeCompactionReason(c, _t);
      const status = p.describeCompactionStatus(c, _t);
      const strategy = p.describeCompactionStrategy(c, _t);
      const phase = p.describeCompactionPhase(c, _t);
      const explain = p.buildCompactionPlainExplanation(c, _t);
      const time = p.formatCompactionTimestamp(c.createdAt, _t);
      const unknown = _t('compactionViewer.receiptUnknown');

      return `<li class="cd-history-item${isActive ? ' is-active' : ''}"
                  data-archive-id="${_esc(String(c.id))}">
        <div class="cd-history-head">
          <div class="cd-history-title-group">
            <span class="cd-history-title">${_esc(reason.title)}</span>
            <span class="cd-status-pill cd-status-${_esc(status.tone)}">${_esc(status.label)}</span>
            ${isActive ? `<span class="cd-active-badge">${_esc(_t('compaction.history.activeBadge'))}</span>` : ''}
          </div>
          ${time.combined ? `<span class="cd-history-time" title="${_esc(time.exact)}">${_esc(time.combined)}</span>` : ''}
        </div>
        ${_renderImpactStripHtml(c)}
        <div class="cd-history-explain">
          <p class="cd-history-why">${_esc(explain.why)}</p>
          ${explain.what ? `<p class="cd-history-what">${_esc(explain.what)}</p>` : ''}
        </div>
        <div class="cd-history-foot">
          <details class="cd-history-tech">
            <summary class="ui-disclosure cd-history-tech-summary">
              ${_ICONS.chevron}
              <span>${_esc(_t('compaction.tech.toggle'))}</span>
              <code>${_esc(reason.code)}</code>
            </summary>
            <div class="cd-history-tech-grid">
              ${_receiptMetric(_t('compaction.tech.reasonCode'), reason.rawCode || reason.code)}
              ${_receiptMetric(_t('compaction.tech.trigger'), c.trigger || unknown)}
              ${_receiptMetric(_t('compaction.tech.layerPhase'), `${strategy.layerLabel} · ${phase.label}`)}
              ${_receiptMetric(_t('compaction.tech.strategy'), strategy.rawStrategy || strategy.label)}
              ${_receiptMetric(_t('compactionViewer.metaModel'), c.taskModel || c.model || unknown)}
              ${_receiptMetric(_t('compactionViewer.metaRound'), c.roundNum ? `#${c.roundNum}` : unknown)}
              ${_receiptMetric(_t('compaction.tech.archiveId'), c.id || unknown)}
              ${_receiptMetric(_t('compaction.tech.payloadSize'), c.payloadSize ? _fmtBytes(c.payloadSize) : unknown)}
            </div>
            ${reason.rawDetail ? `<div class="cd-tech-raw"><span>${_esc(_t('compaction.tech.rawDetail'))}</span><code>${_esc(reason.rawDetail)}</code></div>` : ''}
          </details>
          <button type="button" class="cd-history-open-btn" data-open-archive="${_esc(String(c.id))}">
            ${_esc(_t('compaction.history.openSnapshot'))}
          </button>
        </div>
      </li>`;
    }).join('');

    el.innerHTML = `
      <div class="cd-history-wrap">
        <div class="cd-history-header">
          <span class="cd-card-meta">${_esc(_t('compaction.history.countSummary', { n: list.length }))}</span>
        </div>
        <ul class="compaction-history-list">${rows}</ul>
      </div>`;

    // Prevent toggling technical receipt details from triggering card navigation.
    el.querySelectorAll('.cd-history-tech').forEach((details) => {
      details.addEventListener('click', (e) => e.stopPropagation());
    });

    const openArchive = async (id) => {
      if (!id || !_state || !_state.convId) return;
      const drawer = _ensureDrawer();
      _setActiveTabButton(drawer, 'messages');
      await _selectArchive(_state.convId, id);
    };

    el.querySelectorAll('[data-open-archive]').forEach((btn) => {
      btn.addEventListener('click', async (e) => {
        e.stopPropagation();
        await openArchive(btn.dataset.openArchive || '');
      });
    });

    el.querySelectorAll('.cd-history-item').forEach((li) => {
      li.addEventListener('click', async (e) => {
        if (e.target && e.target.closest && e.target.closest('details, button')) return;
        await openArchive(li.dataset.archiveId || '');
      });
    });
  }

  async function _renderActiveTab() {
    const el = _ensureDrawer();
    const tab = el.querySelector('.compaction-tab.is-active');
    const which = tab ? tab.dataset.tab : 'messages';
    const state = _state;
    const version = state?.selectionVersion;
    const current = () => _state === state && state?.selectionVersion === version
      && el.querySelector('.compaction-tab.is-active') === tab;
    if (which === 'messages') {
      _showLoading(true);
      try {
        await _ensureActiveMessages();
        if (current()) _renderMessagesTab();
      } catch (e) {
        if (!current()) return;
        console.error('[compaction-viewer] post load failed:', e);
        const content = el.querySelector('.compaction-drawer-content');
        content.innerHTML = `<div class="cd-empty cd-error">${_esc(_t('compactionViewer.loadFailed', { err: (e.message || String(e)) }))}</div>`;
      } finally {
        if (current()) _showLoading(false);
      }
    } else if (which === 'summary') {
      _showLoading(false);
      _renderSummaryTab();
    } else if (which === 'history') {
      _showLoading(false);
      _renderHistoryTab();
    }
  }

  function _showLoading(on) {
    const el = _ensureDrawer();
    el.querySelector('.compaction-drawer-loading').style.display = on ? 'block' : 'none';
    el.querySelector('.compaction-drawer-content').style.display = on ? 'none' : 'block';
  }

  async function _selectArchive(convId, archiveId) {
    const selectionState = _state;
    if (!selectionState || selectionState.convId !== convId) return;
    selectionState.selectionVersion =
      Number(selectionState.selectionVersion || 0) + 1;
    const selectionVersion = selectionState.selectionVersion;
    _showLoading(true);
    try {
      const payload = await _fetchPayload(convId, archiveId, 'summary');
      if (_state !== selectionState
          || selectionState.selectionVersion !== selectionVersion) return;
      _state.archiveId = archiveId;
      _state.activeArchive = payload.archive || {};
      _state.activeMessages = null;
      _state.postMissing = false;
      _state.postSnapshot = null;
      _state.searchQuery = '';
      _state.filterGroup = 'all';
      _renderMeta();
      await _renderActiveTab();
    } catch (e) {
      if (_state !== selectionState
          || selectionState.selectionVersion !== selectionVersion) return;
      console.error('[compaction-viewer] load failed:', e);
      const el = _ensureDrawer().querySelector('.compaction-drawer-content');
      el.innerHTML = `<div class="cd-empty cd-error">${_esc(_t('compactionViewer.loadFailed', { err: (e.message || String(e)) }))}</div>`;
    } finally {
      if (_state === selectionState
          && selectionState.selectionVersion === selectionVersion) {
        _showLoading(false);
      }
    }
  }

  // ────────────────────────────────────────────────────────────────────
  //  Public API
  // ────────────────────────────────────────────────────────────────────
  async function openCompactionViewer(convId, archiveId) {
    if (!convId) {
      console.warn('[compaction-viewer] openCompactionViewer: missing convId');
      return;
    }
    const el = _ensureDrawer();
    const openingState = {
      convId, archiveId: null, listData: null,
      activeArchive: null, activeMessages: null, selectionVersion: 0,
      postMissing: false, searchQuery: '', filterGroup: 'all',
    };
    _state = openingState;
    document.body.classList.add('compaction-drawer-open');
    el.classList.add('is-open');
    el.setAttribute('aria-hidden', 'false');
    _showLoading(true);
    _setActiveTabButton(el, 'messages');

    try {
      const listData = await _fetchList(convId);
      if (_state !== openingState) return;
      _state.listData = listData;
      const archives = listData.compactions || [];

      let targetId = archiveId;
      if (!targetId && archives.length) {
        targetId = archives[archives.length - 1].id;
      }
      if (!targetId) {
        _showLoading(false);
        const bodyEl = el.querySelector('.compaction-drawer-content');
        bodyEl.innerHTML = `<div class="cd-empty">${_esc(_t('compactionViewer.noCompaction'))}</div>`;
        el.querySelector('.compaction-drawer-meta').innerHTML = '';
        return;
      }
      await _selectArchive(convId, targetId);
    } catch (e) {
      if (_state !== openingState) return;
      console.error('[compaction-viewer] list failed:', e);
      _showLoading(false);
      const bodyEl = el.querySelector('.compaction-drawer-content');
      bodyEl.innerHTML = `<div class="cd-empty cd-error">${_esc(_t('compactionViewer.historyFailed', { err: (e.message || String(e)) }))}</div>`;
    }
  }

  function closeCompactionViewer() {
    const el = document.getElementById('compactionViewerDrawer');
    if (!el) return;
    el.classList.remove('is-open');
    el.setAttribute('aria-hidden', 'true');
    document.body.classList.remove('compaction-drawer-open');
    _state = null;
  }

  function _cvOnLanguageChange() {
    const el = document.getElementById('compactionViewerDrawer');
    if (!el || !el.classList.contains('is-open') || !_state) return;
    if (_state.activeArchive) _renderMeta();
    _renderActiveTab();
  }

  async function _copyJson() {
    const state = _state;
    const version = state?.selectionVersion;
    if (!state) return;
    try {
      await _ensureActiveMessages();
    } catch (err) {
      if (typeof showToast === 'function') showToast(_t('compactionViewer.copyFailed', { err: err.message }), 'error');
      return;
    }
    if (_state !== state || state.selectionVersion !== version) return;
    const txt = JSON.stringify(compactionPostExport(
      state.activeArchive, state.activeMessages, state.postSnapshot), null, 2);
    if (!navigator.clipboard?.writeText) {
      if (typeof showToast === 'function') showToast(_t('convLifecycle.copyFailed'), 'error');
      return;
    }
    navigator.clipboard.writeText(txt).then(() => {
      if (typeof showToast === 'function') showToast(_t('compactionViewer.copied'), 'info');
    }).catch((err) => {
      console.error('[compaction-viewer] copy failed:', err);
      if (typeof showToast === 'function') showToast(_t('compactionViewer.copyFailed', { err: err?.message || String(err || '') }), 'error');
    });
  }

  async function _downloadSnapshot() {
    const state = _state;
    const version = state?.selectionVersion;
    if (!state || !state.archiveId) return;
    try {
      await _ensureActiveMessages();
      if (_state !== state || state.selectionVersion !== version) return;
      const blob = new Blob([JSON.stringify(compactionPostExport(
        state.activeArchive, state.activeMessages, state.postSnapshot), null, 2)],
        { type: 'application/json; charset=utf-8' });
      const url = URL.createObjectURL(blob);
      const a = document.createElement('a');
      a.href = url;
      a.download = `compaction-${state.convId.slice(0, 8)}-${state.archiveId}-post.json`;
      document.body.appendChild(a);
      a.click();
      a.remove();
      setTimeout(() => URL.revokeObjectURL(url), 500);
    } catch (err) {
      console.error('[compaction-viewer] download failed:', err);
      if (typeof showToast === 'function') {
        showToast(_t('compactionViewer.loadFailed', { err: err.message }), 'error');
      }
    }
  }

window.addEventListener('tofu:language-change', _cvOnLanguageChange);

// BEGIN GENERATED LAZY RUNTIME PORTS — compaction-viewer-presenters
runtimeScope.openCompactionViewer = openCompactionViewer;
runtimeScope.closeCompactionViewer = closeCompactionViewer;
// END GENERATED LAZY RUNTIME PORTS
// BEGIN GENERATED LAZY RUNTIME ACTIONS — compaction-viewer-presenters
// END GENERATED LAZY RUNTIME ACTIONS
