/** Context usage presentation only; accounting and compaction commands stay in the runtime adapter. */
import { createAnchoredDisclosure, positionDisclosure } from './disclosure';
import { scheduledCompactionState, type ScheduledCompactionApplies } from './scheduled-compaction';
import { createAlert, createButton } from '../../ui';
import type { WorkingFactsPorts } from '../working-facts/ports';
import { setStableAttribute, setStableHidden } from '../../conversation/ui/renderers/stable-dom';
import {
  adaptFallbackTranslator,
  computeCompactionTokenImpact,
  describeCompactionReason,
  describeCompactionStatus,
  formatTokenCompact,
} from '../compaction-snapshot-summary';

export interface ContextMeterLatestCompaction {
  readonly archiveId?: string;
  readonly trigger?: string;
  readonly reason?: string;
  readonly reasonCode?: string;
  readonly resultStatus?: string;
  readonly resultStrategy?: string;
  readonly tokensBefore?: number;
  readonly tokensAfter?: number;
  readonly tokenCountKind?: string;
  readonly ts?: number;
}

export interface ContextMeterSnapshot {
  used: number;
  limit: number | null;
  known: boolean;
  exact: boolean;
  pctRaw: number;
  pct: number | null;
  zone: string;
  /** Listed archive count; null until the history listing settles. */
  compactions: number | null;
  convId: string | null;
  busy: boolean;

  compacting?: boolean;
  compactionPending?: boolean;
  /** The server holds a working-view compaction request for this conversation. */
  compactionScheduled?: boolean;
  /** When that request applies (defaults to the next reply). */
  compactionAppliesAt?: ScheduledCompactionApplies | null;
  /** A cancellation of that request is in flight. */
  compactionCancelPending?: boolean;
  hasHistory: boolean;
  /** Optional real prompt breakdown & live telemetry fields (null/omitted when unavailable). */
  systemTokens?: number | null;
  cachedTokens?: number | null;
  historyTokens?: number | null;
  headroomTokens?: number | null;
  tokensPerSec?: number | null;
  sessionCostUsd?: number | null;
  /** Latest settled compaction archive summary for this conversation, if any. */
  latestCompaction?: ContextMeterLatestCompaction | null;
  /** Recorded working-facts count; button stays hidden when absent or zero so ordinary chats stay uncluttered. */
  workingFactsCount?: number | null;
}
export interface ContextMeterOptions {
  host: HTMLElement;
  translate: (key: string, fallback: string, vars?: Readonly<Record<string, string | number>>) => string;
  read: () => ContextMeterSnapshot;
  /** Compact now when idle; while a task runs the server schedules it instead. */
  onCompact: (convId: string) => void;
  /** Withdraw the acknowledged scheduled request. */
  onCancelScheduled?: (convId: string) => void;
  onHistory: (convId: string) => void;
  workingFacts?: WorkingFactsPorts;
}

export function createContextMeter(options: ContextMeterOptions) {
  const { host, translate: tt } = options;
  const doc = host.ownerDocument;
  const el = doc.createElement('button');
  el.type = 'button';
  el.id = 'contextHealthBar';
  el.className = 'ctx-health-bar';
  const span = (className: string, parent: HTMLElement) => {
    const node = doc.createElement('span');
    node.className = className;
    parent.append(node);
    return node;
  };
  const label = span('ctx-meter-label', el);
  const track = span('ctx-meter-track', el);
  track.setAttribute('aria-hidden', 'true');
  span('ctx-meter-fill', track);
  const segWrap = span('ctx-meter-segments', track);
  span('ctx-seg ctx-seg-system', segWrap);
  span('ctx-seg ctx-seg-cached', segWrap);
  span('ctx-seg ctx-seg-history', segWrap);
  const pct = span('ctx-bar-pct', el);
  const burn = span('ctx-burn-readout', el);
  burn.hidden = true;
  const cap = span('ctx-bar-cap', el);
  const project = host.querySelector('#projectBar');
  if (project) project.after(el);
  else host.insertBefore(el, host.querySelector('#bgActivity, #turnNav'));
  const panel = doc.createElement('div');
  panel.id = 'ctxBarPopover';
  panel.className = 'ctx-bar-popover';
  panel.setAttribute('role', 'dialog');
  panel.setAttribute('aria-modal', 'false');
  el.setAttribute('aria-haspopup', 'dialog');
  el.setAttribute('aria-controls', panel.id);
  el.setAttribute('aria-expanded', 'false');
  const heading = doc.createElement('h3');
  heading.id = 'ctxBarPopoverHeading';
  panel.setAttribute('aria-labelledby', heading.id);
  panel.append(heading);
  const details = doc.createElement('dl');
  panel.append(details);
  const rows = ['usage', 'capacity', 'compactions'].map((key) => {
    const term = doc.createElement('dt');
    const value = doc.createElement('dd');
    details.append(term, value);
    return { key, term, value };
  });
  const extraTelemetryDefs = [
    { key: 'systemTokens', fallback: 'System + tools' },
    { key: 'cachedTokens', fallback: 'Cached prefix' },
    { key: 'historyTokens', fallback: 'Conversation history' },
    { key: 'headroomTokens', fallback: 'Remaining headroom' },
    { key: 'tokensPerSec', fallback: 'Throughput' },
    { key: 'sessionCostUsd', fallback: 'Session cost' },
  ] as const;
  const extraList = doc.createElement('div');
  extraList.className = 'ctx-telemetry-rows';
  extraList.hidden = true;
  panel.append(extraList);
  const extraRows = extraTelemetryDefs.map((def) => {
    const rowEl = doc.createElement('div');
    rowEl.className = 'ctx-telemetry-row';
    rowEl.hidden = true;
    const term = doc.createElement('span');
    term.className = 'ctx-telemetry-term';
    const value = doc.createElement('span');
    value.className = 'ctx-telemetry-value';
    rowEl.append(term, value);
    extraList.append(rowEl);
    return { ...def, rowEl, term, value };
  });
  const segLegend = doc.createElement('div');
  segLegend.className = 'ctx-seg-legend';
  segLegend.hidden = true;
  panel.append(segLegend);
  const latestBox = doc.createElement('div');
  latestBox.className = 'ctx-pop-latest';
  latestBox.hidden = true;
  const latestHead = doc.createElement('div');
  latestHead.className = 'ctx-pop-latest-head';
  const latestHeading = doc.createElement('span');
  latestHeading.className = 'ctx-pop-latest-k';
  const latestStatus = doc.createElement('span');
  latestStatus.className = 'cd-status-pill';
  latestHead.append(latestHeading, latestStatus);
  const latestTitle = doc.createElement('div');
  latestTitle.className = 'ctx-pop-latest-title';
  const latestDelta = doc.createElement('div');
  latestDelta.className = 'ctx-pop-latest-delta';
  latestBox.append(latestHead, latestTitle, latestDelta);
  panel.append(latestBox);
  const button = (className: string) => {
    const node = doc.createElement('button');
    node.type = 'button';
    node.className = 'ctx-pop-item ' + className;
    panel.append(node);
    return node;
  };
  const scheduledStatus = doc.createElement('p');
  scheduledStatus.className = 'ctx-pop-status';
  scheduledStatus.setAttribute('role', 'status');
  panel.append(scheduledStatus);
  const compact = button('ctx-pop-compact');
  const facts = createButton({ label: tt('workingFacts.title', 'Current basis'), variant: 'ghost', size: 'sm',
    onClick: () => void openFacts() }, doc);
  facts.dataset.openWorkingFacts = ''; panel.append(facts);
  const factsError = doc.createElement('div'); panel.append(factsError);
  const history = button('ctx-pop-history');
  const close = button('ctx-pop-close');
  const disclosure = createAnchoredDisclosure({ anchor: el, panel, onClose: () => el.setAttribute('aria-expanded', 'false') });
  let current: ContextMeterSnapshot;
  let disposed = false;
  let factsGeneration = 0, closeFacts: (() => void) | null = null;
  function retireFacts() { factsGeneration++; closeFacts?.(); closeFacts = null; factsError.replaceChildren(); }
  async function openFacts() {
    const id = options.read().convId, ports = options.workingFacts;
    if (!id || !ports || disposed) return;
    retireFacts(); const generation = factsGeneration; facts.disabled = true;
    try {
      const feature = await import('../working-facts/dialog');
      if (disposed || generation !== factsGeneration || options.read().convId !== id) return;
      disclosure.close(true); closeFacts = feature.openWorkingFacts(id, ports, tt);
    } catch (cause) {
      if (!disposed && generation === factsGeneration) factsError.replaceChildren(createAlert({ variant: 'error',
        title: tt('workingFacts.loadError', 'Facts could not be loaded'), body: String(cause) }).el);
    } finally {
      if (!disposed && generation === factsGeneration) facts.disabled = !options.read().convId;
    }
  }
  let live: { el: HTMLElement; body: HTMLElement; text: string; convId: string } | null = null;
  const text = (node: HTMLElement, value: string) => { if (node.textContent !== value) node.textContent = value; };
  const format = (n: number) => n >= 1_000_000 ? (n / 1_000_000).toFixed(n >= 10_000_000 ? 0 : 1) + 'M'
    : n >= 1_000 ? (n / 1_000).toFixed(n >= 10_000 ? 0 : 1) + 'k' : String(n);
  const formatUsd = (usd: number) => (usd >= 0.01 ? `$${usd.toFixed(2)}` : `$${usd.toFixed(4)}`);
  const formatRate = (tps: number) => `${tps >= 100 ? Math.round(tps) : tps.toFixed(1)} tok/s`;
  const posNum = (v: number | null | undefined): number | null => (
    typeof v === 'number' && Number.isFinite(v) && v > 0 ? v : null
  );
  function update(snapshot: ContextMeterSnapshot) {

    if (disposed) return;
    const compacting = Boolean(snapshot.compacting);
    const scheduled = Boolean(snapshot.compactionScheduled) && !compacting;
    if (compacting) el.dataset.compacting = '1'; else delete el.dataset.compacting;
    if (scheduled) el.dataset.compactionScheduled = '1'; else delete el.dataset.compactionScheduled;
    const scheduledLabel = scheduledCompactionState(snapshot.compactionAppliesAt || 'next_reply', tt);
    if (current && current.convId !== snapshot.convId) { disclosure.close(false); closeLiveSummary(); retireFacts(); }
    current = snapshot;
    text(facts, tt('workingFacts.title', 'Current basis'));
    const hasWorkingFacts = typeof snapshot.workingFactsCount === 'number' && snapshot.workingFactsCount > 0;
    setStableHidden(facts, !options.workingFacts || !hasWorkingFacts);
    facts.disabled = !snapshot.convId || !hasWorkingFacts;
    const context = tt('conversationBar.context', 'Context');
    const unknown = tt('conversationBar.unknown', 'Unknown');
    const estimated = tt('conversationBar.estimated', 'Estimated');
    const percent = snapshot.known && snapshot.used > 0 ? snapshot.pct + '%' : '—';
    text(label, context);
    text(pct, percent);
    text(cap, snapshot.limit == null ? '—' : format(snapshot.limit) + (snapshot.exact ? '' : ' ≈'));
    const fill = (Math.max(0, Math.min(1, Number.isFinite(snapshot.pctRaw) ? snapshot.pctRaw : 0)) * 100).toFixed(2) + '%';
    if (el.style.getPropertyValue('--ctx-fill') !== fill) el.style.setProperty('--ctx-fill', fill);

    // Segmented context bar: only activate when real prompt breakdown exists.
    const sysTok = posNum(snapshot.systemTokens);
    const cacheTok = posNum(snapshot.cachedTokens);
    const histTok = posNum(snapshot.historyTokens);
    const headroomTok = typeof snapshot.headroomTokens === 'number' && Number.isFinite(snapshot.headroomTokens) && snapshot.headroomTokens >= 0
      ? snapshot.headroomTokens
      : (snapshot.known && snapshot.limit != null && snapshot.used > 0
        ? Math.max(0, snapshot.limit - snapshot.used)
        : null);
    const denom = snapshot.known && snapshot.limit && snapshot.limit > 0 ? snapshot.limit : snapshot.used;
    const hasSegments = denom > 0 && (sysTok !== null || cacheTok !== null);
    if (hasSegments) {
      const sysPct = Math.min(100, ((sysTok ?? 0) / denom) * 100);
      const cachePct = Math.min(100 - sysPct, ((cacheTok ?? 0) / denom) * 100);
      const residualHistory = histTok ?? Math.max(0, snapshot.used - (sysTok ?? 0) - (cacheTok ?? 0));
      const histPct = Math.min(100 - sysPct - cachePct, (residualHistory / denom) * 100);
      el.style.setProperty('--ctx-seg-sys-w', `${sysPct.toFixed(2)}%`);
      el.style.setProperty('--ctx-seg-cache-w', `${cachePct.toFixed(2)}%`);
      el.style.setProperty('--ctx-seg-hist-w', `${histPct.toFixed(2)}%`);
      track.dataset.segmented = 'true';
    } else {
      delete track.dataset.segmented;
    }

    // Quiet live burn-rate & session cost readout (strictly from real telemetry).
    const tps = posNum(snapshot.tokensPerSec);
    const costUsd = posNum(snapshot.sessionCostUsd);
    const burnParts: string[] = [];
    if (tps !== null) burnParts.push(formatRate(tps));
    if (costUsd !== null) burnParts.push(formatUsd(costUsd));
    const burnText = burnParts.join(' · ');
    setStableHidden(burn, !burnText);
    text(burn, burnText);

    if (el.dataset.zone !== snapshot.zone) el.dataset.zone = snapshot.zone;
    setStableAttribute(el, 'aria-label', context + ': ' + (snapshot.known && snapshot.used > 0 ? percent : unknown)
      + (burnText ? ' · ' + burnText : '')
      + (compacting ? ' · ' + tt('conversationBar.compacting', 'Compacting…') : '')
      + (scheduled ? ' · ' + scheduledLabel : ''));
    text(heading, tt('conversationBar.contextDetails', 'Context details'));
    const defaults = ['Usage', 'Capacity', 'Compactions'];
    const values = [snapshot.used > 0 ? String(snapshot.used) : unknown,
      snapshot.limit == null ? unknown : String(snapshot.limit) + (snapshot.exact ? '' : ' · ' + estimated),
      snapshot.compactions == null ? unknown : String(snapshot.compactions)];
    rows.forEach((row, i) => { text(row.term, tt('conversationBar.' + row.key, defaults[i])); text(row.value, values[i]); });

    const resolvedHistoryTok = histTok ?? (hasSegments ? Math.max(0, snapshot.used - (sysTok ?? 0) - (cacheTok ?? 0)) : null);
    const extraValues: Record<(typeof extraTelemetryDefs)[number]['key'], string | null> = {
      systemTokens: sysTok !== null ? format(sysTok) : null,
      cachedTokens: cacheTok !== null
        ? (snapshot.used > 0 ? `${format(cacheTok)} (${Math.min(100, Math.round((cacheTok / snapshot.used) * 100))}%)` : format(cacheTok))
        : null,
      historyTokens: resolvedHistoryTok !== null && resolvedHistoryTok > 0 ? format(resolvedHistoryTok) : null,
      headroomTokens: headroomTok !== null ? format(headroomTok) : null,
      tokensPerSec: tps !== null ? formatRate(tps) : null,
      sessionCostUsd: costUsd !== null ? formatUsd(costUsd) : null,
    };
    let anyExtra = false;
    for (const row of extraRows) {
      const val = extraValues[row.key];
      const hide = val === null;
      setStableHidden(row.rowEl, hide);
      if (val !== null) {
        anyExtra = true;
        text(row.term, tt('conversationBar.' + row.key, row.fallback));
        text(row.value, val);
      }
    }
    setStableHidden(extraList, !anyExtra);

    setStableHidden(segLegend, !hasSegments);
    if (hasSegments) {
      const legendItems: Array<[string, string]> = [];
      if (sysTok !== null) legendItems.push(['system', `${tt('conversationBar.systemTokens', 'System + tools')} ${format(sysTok)}`]);
      if (cacheTok !== null) legendItems.push(['cached', `${tt('conversationBar.cachedTokens', 'Cached')} ${format(cacheTok)}`]);
      if (resolvedHistoryTok !== null && resolvedHistoryTok > 0) {
        legendItems.push(['history', `${tt('conversationBar.historyTokens', 'History')} ${format(resolvedHistoryTok)}`]);
      }
      if (headroomTok !== null) legendItems.push(['headroom', `${tt('conversationBar.headroomTokens', 'Headroom')} ${format(headroomTok)}`]);
      segLegend.replaceChildren(...legendItems.map(([cls, caption]) => {
        const chip = doc.createElement('span');
        chip.className = 'ctx-seg-legend-item';
        const dot = doc.createElement('span');
        dot.className = `ctx-seg-dot ctx-seg-${cls}`;
        dot.setAttribute('aria-hidden', 'true');
        chip.append(dot, doc.createTextNode(caption));
        return chip;
      }));
    }
    const latest = snapshot.latestCompaction ?? null;
    setStableHidden(latestBox, !latest);
    if (latest) {
      const translate = adaptFallbackTranslator(tt);
      const reason = describeCompactionReason(latest, translate);
      const status = describeCompactionStatus(latest, translate);
      const impact = computeCompactionTokenImpact(latest);
      text(latestHeading, tt('compaction.meter.latestTitle', 'Latest compaction'));
      latestStatus.className = `cd-status-pill cd-status-${status.tone}`;
      text(latestStatus, status.label);
      text(latestTitle, reason.title);
      const prefix = impact.estimated ? '≈' : '';
      const deltaText = impact.before > 0 && impact.after > 0
        ? `${prefix}${formatTokenCompact(impact.before)} → ${prefix}${formatTokenCompact(impact.after)}${impact.reductionPct != null ? ` (-${impact.reductionPct}%)` : ''}`
        : '';
      text(latestDelta, deltaText);
      setStableHidden(latestDelta, !deltaText);
    }
    text(scheduledStatus, scheduled ? scheduledLabel : '');
    setStableHidden(scheduledStatus, !scheduled);
    const cancelling = scheduled && Boolean(snapshot.compactionCancelPending);
    text(compact, snapshot.compactionPending || compacting ? tt('conversationBar.compacting', 'Compacting…')
      : cancelling ? tt('compactNow.cancelling', 'Cancelling…')
      : scheduled ? tt('compactNow.cancelScheduled', 'Cancel scheduled compaction')
      : snapshot.busy ? tt('compactNow.schedule', 'Compact at the next model call')
      : tt('compactNow.action', 'Compact context now'));
    const ownedFocus = doc.activeElement === compact;
    compact.disabled = Boolean(snapshot.compactionPending || compacting || cancelling || !snapshot.convId
      || (scheduled && !options.onCancelScheduled));
    if (ownedFocus && compact.disabled) close.focus({ preventScroll: true });
    text(history, tt('compactNow.viewHistory', 'View compaction history'));
    setStableHidden(history, !snapshot.hasHistory);

    history.disabled = !snapshot.hasHistory;
    text(close, tt('conversationBar.close', 'Close'));
  }
  function toggle() {

    if (disposed) return;
    if (disclosure.isOpen()) { disclosure.close(true); return; }
    update(options.read());
    el.setAttribute('aria-expanded', 'true');
    disclosure.open();
  }
  el.addEventListener('click', toggle);
  compact.addEventListener('click', () => {
    const snapshot = options.read();
    disclosure.close(true);
    if (!snapshot.convId || snapshot.compacting || snapshot.compactionPending) return;
    if (snapshot.compactionScheduled) {
      if (!snapshot.compactionCancelPending) options.onCancelScheduled?.(snapshot.convId);
      return;
    }
    options.onCompact(snapshot.convId);
  });
  history.addEventListener('click', () => {
    const snapshot = options.read();
    disclosure.close(true);
    if (snapshot.convId) options.onHistory(snapshot.convId);
  });
  close.addEventListener('click', () => disclosure.close(true));
  function closeLiveSummary() { live?.el.remove(); live = null; }
  update(options.read());
  return {
    el, update,
    openLiveSummary(convId: string) {

      if (disposed || options.read().convId !== convId || !el.isConnected) return;
      closeLiveSummary();
      const card = doc.createElement('div');
      card.id = 'ctxLiveSummary';
      card.className = 'ctx-live-summary';
      const head = doc.createElement('div');
      head.className = 'ctx-live-summary-head';
      head.textContent = tt('compactNow.streaming', 'Generating compaction summary…');
      const body = doc.createElement('div');
      body.className = 'ctx-live-summary-body';
      card.append(head, body);
      doc.body.append(card);
      positionDisclosure(el, card);
      live = { el: card, body, text: '', convId };
    },
    appendLiveSummary(convId: string, chunk: string) {
      if (!live || live.convId !== convId || !chunk) return;
      // Reconstructible streaming preview, not the durable summary owner.
      live.text = (live.text + chunk).slice(-24_000);
      live.body.textContent = live.text;
      live.body.scrollTop = live.body.scrollHeight;
    },
    closeLiveSummary,
    destroy() { disposed = true; retireFacts(); disclosure.destroy(); closeLiveSummary(); el.removeEventListener('click', toggle); el.remove(); },
  };
}
