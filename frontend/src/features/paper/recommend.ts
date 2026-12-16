import { featureRegistry } from '../../feature-registry';
import { escapeHtml as escape } from '../../html-safety';
import type { I18nKey } from '../../i18n';

import { scheduleAnimationFrame } from '../../conversation/ui/animation-frame-scheduler';
import { reconcileRichCardHtml } from '../../conversation/ui/rich-card-reconciliation';
import { createButton, createDisclosureSummary } from '../../ui';
import { html, nothing, safeLitRender, unsafeHTML, type TemplateResult } from './lit-render';
import {
  observePaperTask,
  paperDetachPush,
  paperIngestEvent,
  taskReplayIngestPage,
  type PaperPushEvent,
  type PaperPushState,
} from './push-transport';
import {
  applyPaperBatchProgress, findPaperToolOccurrence, finishPaperBatchProgress,
  isPaperBatchProgress, settlePaperToolRound, type PaperToolOccurrence,
} from './tool-batch-progress';

type JsonObject = Record<string, unknown>;
type RecommendStatus = 'pending' | 'running' | 'done' | 'error';

interface RecommendCard extends JsonObject {
  arxiv_id?: string;
  title?: string;
  authors?: unknown[];
  summary?: string;
  venue?: string;
  primary_category?: string;
  published?: string;
  why?: string;
}

interface RecommendCorrection extends JsonObject {
  note?: string;
  paper?: RecommendCard;
}

interface RecommendToolRound extends JsonObject, PaperToolOccurrence {
  roundNum?: unknown;
  toolName?: unknown;
  query?: unknown;
  toolCallId?: unknown;
  status?: string;
  _elapsed?: string;
}

export interface RecommendStream extends PaperPushState {
  description: string;
  taskId: string | null;
  cursor: number;
  status: RecommendStatus;
  candidateCount: number;
  interpreted: boolean;
  researchCount: number;
  researchLabel: string;
  researchSeconds: number;
  toolRounds: RecommendToolRound[];
  results: Array<RecommendCard | undefined>;
  correction: RecommendCorrection | null;
  llmError: boolean;
  aborted: boolean;
}

interface RecommendPollResponse {
  ok: boolean;
  status: number;
  json(): Promise<JsonObject>;
}

interface RecommendApi {
  recommendStart(description: string, limit: number): Promise<JsonObject>;
  recommendPoll(taskId: string, cursor: number): Promise<RecommendPollResponse | null>;
  recommendAbort(taskId: string): Promise<unknown>;
}

type RecElement = HTMLElement & { _recSig?: string; _recToolHtml?: string };
type RecResearchElement = HTMLDetailsElement & { _recPhase?: 'research' | 'settled' };

type RecommendWindow = Window & {
  Api?: { paper?: RecommendApi };
  t?: (key: string) => string;
  debugLog?: (message: string, level?: string) => void;
  renderToolRoundsHTML?: (rounds: RecommendToolRound[], running: boolean) => string;
  _escWithInlineMath?: (value: unknown) => string;
  _persistRecommendedCard?: (card: RecommendCard | undefined) => unknown;
  _findLibraryEntryByArxiv?: (arxivId: string) => JsonObject | null;
  _fetchArxivPaper?: (reference: string, reuseId?: string) => unknown;
  _showPaperLanding?: () => void;
  _paperRecommendResults?: Array<RecommendCard | undefined>;
  _paperRecommendCorrection?: RecommendCard | null;
  _recStream?: RecommendStream | null;
  _recPaintScheduled?: boolean;
  _newRecStream?: typeof newRecStream;
  _submitPaperDescribe?: typeof submitPaperDescribe;
  _recommendPapers?: typeof recommendPapers;
  _pollRecommendTask?: typeof pollRecommendTask;
  _applyRecommendEvent?: typeof applyRecommendEvent;
  _renderRecommendError?: typeof renderRecommendError;
  _recCardInnerHtml?: typeof recCardInnerHtml;
  _recSkeletonInnerHtml?: typeof recSkeletonInnerHtml;
  _recCorrectionHtml?: typeof recCorrectionHtml;
  _paintRecommendFromState?: typeof paintRecommendFromState;
  _paintRecommendNow?: typeof paintRecommendNow;
  _openRecommendResult?: typeof openRecommendResult;
  _openRecommendCorrection?: typeof openRecommendCorrection;
  _stopRecommend?: typeof stopRecommend;
  _destroyPaperRecommend?: typeof destroyPaperRecommend;
};

function globals(): RecommendWindow {
  return featureRegistry as unknown as RecommendWindow;
}

function state(): RecommendWindow {
  const target = globals();
  target._paperRecommendResults ??= [];
  target._paperRecommendCorrection ??= null;
  target._recStream ??= null;
  target._recPaintScheduled ??= false;
  return target;
}

function api(): RecommendApi {
  const paper = globals().Api?.paper;
  if (!paper) throw new Error('Paper recommendation API unavailable');
  return paper;
}

function translate(key: I18nKey): string {
  return globals().t?.(key) ?? key;
}

function inlineMath(value: unknown): string {
  return globals()._escWithInlineMath?.(value) ?? escape(value);
}

function persist(card: RecommendCard | undefined): void {
  if (card) void globals()._persistRecommendedCard?.(card);
}

function errorMessage(value: unknown, fallback: string): string {
  if (value && typeof value === 'object') {
    const row = value as JsonObject;
    if (typeof row.message === 'string') return row.message;
  }
  return typeof value === 'string' && value ? value : fallback;
}

export function newRecStream(description: string): RecommendStream {
  return {
    description,
    taskId: null,
    cursor: 0,
    status: 'pending',
    candidateCount: 0,
    interpreted: false,
    researchCount: 0,
    researchLabel: '',
    researchSeconds: 0,
    toolRounds: [],
    results: [],
    correction: null,
    llmError: false,
    aborted: false,
    _seqSeen: -1,
    _replayCursor: 0,
  };
}

export function submitPaperDescribe(): void {
  const input = document.getElementById('paperDescribeInput') as HTMLTextAreaElement | null;
  const description = input?.value?.trim() ?? '';
  if (!description) {
    globals().debugLog?.('Describe the paper you are looking for', 'warning');
    return;
  }
  void recommendPapers(description);
}

export async function recommendPapers(description: string): Promise<void> {
  const shared = state();
  const previous = shared._recStream;
  if (previous?.taskId && previous.status === 'running') {
    previous.aborted = true;
    paperDetachPush(previous);
    void api().recommendAbort(previous.taskId).catch(() => undefined);
  }
  const stream = newRecStream(description);
  shared._recStream = stream;
  shared._paperRecommendResults = stream.results;
  shared._paperRecommendCorrection = null;
  paintRecommendFromState();

  try {
    const start = await api().recommendStart(description, 6);
    const taskId = typeof start.task_id === 'string' ? start.task_id : '';
    if (start.ok !== true || !taskId) {
      throw new Error(errorMessage(start.error, 'recommend start failed'));
    }
    if (state()._recStream !== stream) return;
    if (stream.aborted) {
      // Stop was pressed while the start request was in flight.
      void api().recommendAbort(taskId).catch(() => undefined);
      return;
    }
    stream.taskId = taskId;
    stream.status = 'running';
    await pollRecommendTask(stream);
  } catch (error: unknown) {
    console.error('[Paper] recommend failed:', error);
    if (state()._recStream === stream && !stream.aborted) {
      stream.status = 'error';
      renderRecommendError();
    }
  }
}

const RECOMMEND_POLL_MS = 600;

export async function pollRecommendTask(stream: RecommendStream): Promise<void> {
  if (!stream.taskId) return;
  await observePaperTask<RecommendStream, Record<string, unknown>>({
    channel: 'paper',
    taskId: stream.taskId,
    state: stream,
    fallbackIntervalMs: RECOMMEND_POLL_MS,
    isCurrent: () => state()._recStream === stream && !stream.aborted,
    readPage: (id, cursor) => api().recommendPoll(id, cursor),
    onPushEvent(event) {
      const dirty = paperIngestEvent(stream, event, applyRecommendEvent);
      if (dirty) paintRecommendFromState();
    },
    onNotFound() {
      stream.status = 'error';
      paintRecommendFromState();
    },
    onPage(page, cursor) {
      if (page.ok !== true) {
        throw new Error(errorMessage(page.error, 'Poll failed'));
      }
      const replay = taskReplayIngestPage(
        stream, page, applyRecommendEvent, cursor,
      );
      stream.cursor = replay.nextCursor;

      if (page.status === 'done') {
        stream.status = 'done';
        stream.toolRounds.forEach(finishPaperBatchProgress);
        if (Array.isArray(page.results) && page.results.length >= stream.results.length) {
          stream.results = page.results.filter((row): row is RecommendCard => Boolean(
            row && typeof row === 'object'));
          state()._paperRecommendResults = stream.results;
        }
        stream.interpreted = true;
        stream.candidateCount = Math.max(stream.candidateCount, stream.results.length);
        if (page.correction && typeof page.correction === 'object') {
          stream.correction = page.correction as RecommendCorrection;
        }
        stream.llmError = Boolean(page.llmError);
        stream.results.forEach(persist);
        persist(stream.correction?.paper);
        paintRecommendFromState();
        return { nextCursor: replay.nextCursor, settled: true };
      }
      if (page.status === 'error') {
        stream.status = 'error';
        stream.toolRounds.forEach(finishPaperBatchProgress);
        stream.llmError = Boolean(page.llmError);
        renderRecommendError();
        return { nextCursor: replay.nextCursor, settled: true };
      }
      paintRecommendFromState();
      return { nextCursor: replay.nextCursor, settled: false };
    },
  });
}

export function applyRecommendEvent(
  stream: RecommendStream,
  event: PaperPushEvent,
): boolean {
  switch (event.type) {
    case 'tool_start':
      if (stream.aborted || stream.status === 'done' || stream.status === 'error') return false;
      stream.researchCount += 1;
      stream.researchLabel = typeof event.query === 'string'
        ? event.query.slice(0, 80) : '';
      stream.toolRounds.push({
        roundNum: event.roundNum,
        toolName: event.toolName,
        query: event.query || event.toolName,
        toolCallId: event.toolCallId || '',
        toolArgs: event.toolArgs || '',
        attentionKind: event.attentionKind,
        parentToolCallId: event.parentToolCallId,
        status: 'searching',
        results: null,
      });
      return true;
    case 'tool_done': {
      if (stream.aborted || stream.status === 'done' || stream.status === 'error') return false;
      const round = findPaperToolOccurrence(stream.toolRounds, event);
      if (round && round.status === 'searching') {
        settlePaperToolRound(round, event);
        if (typeof event.elapsed === 'number') {
          round._elapsed = `${event.elapsed.toFixed(1)}s`;
          stream.researchSeconds += event.elapsed;
        }
        for (const field of [
          'toolContent', 'results', 'searchDiag', 'engineBreakdown', 'verticals',
        ]) {
          if (event[field]) round[field] = event[field];
        }
      }
      return true;
    }
    case 'tool_progress': {
      if (stream.aborted || stream.status === 'done' || stream.status === 'error'
          || !isPaperBatchProgress(event)) return false;
      const round = findPaperToolOccurrence(stream.toolRounds, event);
      return round ? applyPaperBatchProgress(round, event) : false;
    }
    case 'interpret_done':
      stream.interpreted = true;
      stream.candidateCount = typeof event.candidateCount === 'number'
        ? event.candidateCount : 0;
      return true;
    case 'candidate': {
      const index = typeof event.index === 'number' ? event.index : stream.results.length;
      const card = event.card && typeof event.card === 'object'
        ? event.card as RecommendCard : undefined;
      stream.results[index] = card;
      state()._paperRecommendResults = stream.results;
      persist(card);
      return true;
    }
    case 'correction': {
      stream.correction = event.correction && typeof event.correction === 'object'
        ? event.correction as RecommendCorrection : null;
      const paper = stream.correction?.paper ?? null;
      state()._paperRecommendCorrection = paper;
      persist(paper ?? undefined);
      return true;
    }
    case 'error':
      stream.llmError = Boolean(event.llmError);
      return true;
    default:
      return false;
  }
}

export function renderRecommendError(): void {
  const viewer = document.getElementById('paperPdfViewer');
  if (!viewer) return;
  safeLitRender(
    html`<div class="paper-error">
      ${translate('paper.recommendFailed')}<br />
      <button type="button" data-tofu-action="_showPaperLanding()" class="paper-retry-btn">
        ${translate('paper.searchBack')}
      </button>
    </div>`,
    viewer,
  );
}

function recCardInnerTemplate(card: RecommendCard, index: number): TemplateResult {
  const authors = Array.isArray(card.authors) ? card.authors.map(String) : [];
  const authorText = authors.slice(0, 4).join(', ')
    + (authors.length > 4 ? ' et al.' : '');
  return html`<div class="paper-result-num">${index + 1}</div>
    <div class="paper-result-body">
      <div class="paper-result-title">${unsafeHTML(inlineMath(card.title || card.arxiv_id))}</div>
      ${card.why
        ? html`<div class="paper-result-why">
            <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
              <polyline points="20 6 9 17 4 12"></polyline>
            </svg>
            <span>${card.why}</span>
          </div>`
        : nothing}
      ${authorText ? html`<div class="paper-result-authors">${authorText}</div>` : nothing}
      ${card.summary
        ? html`<div class="paper-result-summary">${unsafeHTML(inlineMath(card.summary))}</div>`
        : nothing}
      <div class="paper-result-meta">
        ${card.venue ? html`<span class="paper-card-venue">${card.venue}</span>` : nothing}
        ${card.primary_category
          ? html`<span class="paper-card-cat">${card.primary_category}</span>`
          : nothing}
        ${card.published ? html`<span class="paper-card-date">${card.published}</span>` : nothing}
        <span class="paper-card-id">arXiv:${card.arxiv_id || ''}</span>
      </div>
    </div>
    <div class="paper-result-arrow">
      <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
        <polyline points="9 18 15 12 9 6"></polyline>
      </svg>
    </div>`;
}

function recSkeletonInnerTemplate(): TemplateResult {
  return html`<div class="paper-result-num ui-skeleton paper-rec-sk-num"></div>
    <div class="paper-result-body">
      <div class="ui-skeleton ui-skeleton--text paper-rec-sk-title"></div>
      <div class="ui-skeleton ui-skeleton--text paper-rec-sk-why"></div>
      <div class="ui-skeleton ui-skeleton--text paper-rec-sk-meta"></div>
    </div>`;
}

function recCorrectionTemplate(
  correction: RecommendCorrection | null,
  t = translate,
): TemplateResult | typeof nothing {
  if (!correction?.note) return nothing;
  const paper = correction.paper;
  return html`<div class="paper-correction" role="note">
    <div class="paper-correction-icon">
      <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
        <circle cx="12" cy="12" r="10"></circle>
        <line x1="12" y1="8" x2="12" y2="12"></line>
        <line x1="12" y1="16" x2="12.01" y2="16"></line>
      </svg>
    </div>
    <div class="paper-correction-body">
      <div class="paper-correction-title">${t('paper.correctionTitle')}</div>
      <div class="paper-correction-note">${correction.note}</div>
      ${paper?.arxiv_id
        ? html`<div
            class="paper-correction-offer paper-result-card"
            role="button"
            tabindex="0"
            @click=${() => openRecommendCorrection()}
            @keydown=${(event: KeyboardEvent) => {
              if (event.key === 'Enter' || event.key === ' ') {
                event.preventDefault();
                openRecommendCorrection();
              }
            }}
          >
            <div class="paper-result-body">
              <div class="paper-correction-offer-label">${t('paper.correctionActual')}</div>
              <div class="paper-result-title">${unsafeHTML(inlineMath(paper.title || paper.arxiv_id))}</div>
              <div class="paper-result-meta">
                <span class="paper-card-id">arXiv:${paper.arxiv_id}</span>
              </div>
            </div>
            <div class="paper-result-arrow">
              <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                <polyline points="9 18 15 12 9 6"></polyline>
              </svg>
            </div>
          </div>`
        : nothing}
    </div>
  </div>`;
}

export function recCardInnerHtml(card: RecommendCard, index: number): string {
  const authors = Array.isArray(card.authors) ? card.authors.map(String) : [];
  const authorText = authors.slice(0, 4).join(', ')
    + (authors.length > 4 ? ' et al.' : '');
  const meta: string[] = [];
  if (card.venue) meta.push('<span class="paper-card-venue">' + escape(card.venue) + '</span>');
  if (card.primary_category) {
    meta.push('<span class="paper-card-cat">' + escape(card.primary_category) + '</span>');
  }
  if (card.published) {
    meta.push('<span class="paper-card-date">' + escape(card.published) + '</span>');
  }
  meta.push('<span class="paper-card-id">arXiv:' + escape(card.arxiv_id) + '</span>');
  return '<div class="paper-result-num">' + (index + 1) + '</div>'
    + '<div class="paper-result-body"><div class="paper-result-title">'
    + inlineMath(card.title || card.arxiv_id) + '</div>'
    + (card.why
      ? '<div class="paper-result-why"><svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="20 6 9 17 4 12"/></svg><span>'
        + escape(card.why) + '</span></div>' : '')
    + (authorText
      ? '<div class="paper-result-authors">' + escape(authorText) + '</div>' : '')
    + (card.summary
      ? '<div class="paper-result-summary">' + inlineMath(card.summary) + '</div>' : '')
    + '<div class="paper-result-meta">' + meta.join('') + '</div></div>'
    + '<div class="paper-result-arrow"><svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="9 18 15 12 9 6"/></svg></div>';
}

export function recSkeletonInnerHtml(): string {
  return '<div class="paper-result-num ui-skeleton paper-rec-sk-num"></div>'
    + '<div class="paper-result-body">'
    + '<div class="ui-skeleton ui-skeleton--text paper-rec-sk-title"></div>'
    + '<div class="ui-skeleton ui-skeleton--text paper-rec-sk-why"></div>'
    + '<div class="ui-skeleton ui-skeleton--text paper-rec-sk-meta"></div></div>';
}

export function recCorrectionHtml(
  correction: RecommendCorrection | null,
  t = translate,
): string {
  if (!correction?.note) return '';
  const paper = correction.paper;
  const offer = paper?.arxiv_id
    ? '<div class="paper-correction-offer paper-result-card" role="button" tabindex="0"'
      + ' data-tofu-action="_openRecommendCorrection()"'
      + ' data-tofu-action-keydown="if(event.key===\'Enter\'||event.key===\' \'){event.preventDefault();_openRecommendCorrection()}">'
      + '<div class="paper-result-body"><div class="paper-correction-offer-label">'
      + escape(t('paper.correctionActual')) + '</div>'
      + '<div class="paper-result-title">' + inlineMath(paper.title || paper.arxiv_id)
      + '</div><div class="paper-result-meta"><span class="paper-card-id">arXiv:'
      + escape(paper.arxiv_id) + '</span></div></div>'
      + '<div class="paper-result-arrow"><svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="9 18 15 12 9 6"/></svg></div></div>'
    : '';
  return '<div class="paper-correction" role="note">'
    + '<div class="paper-correction-icon"><svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="10"/><line x1="12" y1="8" x2="12" y2="12"/><line x1="12" y1="16" x2="12.01" y2="16"/></svg></div>'
    + '<div class="paper-correction-body"><div class="paper-correction-title">'
    + escape(t('paper.correctionTitle')) + '</div>'
    + '<div class="paper-correction-note">' + escape(correction.note) + '</div>'
    + offer + '</div></div>';
}

export function paintRecommendFromState(): void {
  const shared = state();
  if (shared._recPaintScheduled) return;
  shared._recPaintScheduled = true;
  scheduleAnimationFrame(window, () => {
    state()._recPaintScheduled = false;
    try { paintRecommendNow(); } catch (error: unknown) {
      console.warn('[Paper:Recommend] paint failed:', error);
    }
  });
}

export function paintRecommendNow(): void {
  const stream = state()._recStream;
  if (!stream) return;
  const viewer = document.getElementById('paperPdfViewer');
  if (!viewer) return;
  const grounded = stream.results.filter(Boolean).length;
  const stopped = stream.aborted && stream.status !== 'done' && stream.status !== 'error';
  const running = !stopped && (stream.status === 'pending' || stream.status === 'running');
  const slots = stream.interpreted
    ? Math.max(grounded, running ? stream.candidateCount : grounded)
    : 0;
  let shell = viewer.querySelector<HTMLElement>('.paper-search[data-rec-shell]');
  if (!shell) {
    // Results lead; the research timeline follows as a disclosure so a long
    // search log never pushes the cards below the fold.
    safeLitRender(
      html`<div class="paper-search" data-rec-shell="1">
        <div class="paper-search-head">
          <button
            type="button"
            class="paper-search-back"
            data-tofu-action="_showPaperLanding()"
            title=${translate('paper.searchBack')}
          >
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
              <line x1="19" y1="12" x2="5" y2="12"></line>
              <polyline points="12 19 5 12 12 5"></polyline>
            </svg>
          </button>
          <div class="paper-search-head-text">
            <div class="paper-search-head-title">${translate('paper.recommendTitle')}</div>
            <div class="paper-search-head-q">“${stream.description}”</div>
          </div>
        </div>
        <div class="paper-rec-status" data-rec-status>
          <span
            class="paper-rec-status-text"
            data-rec-status-text
            tabindex="-1"
            role="status"
            aria-live="polite"
          ></span>
        </div>
        <div class="paper-rec-banner" data-rec-banner></div>
        <div class="paper-search-hint" data-rec-hint hidden>${translate('paper.recommendHint')}</div>
        <div class="paper-result-list" data-rec-list aria-live="polite" aria-relevant="additions"></div>
        <details class="paper-rec-research" data-rec-research hidden>
          <div class="paper-report-tools paper-rec-tools" data-rec-tools></div>
        </details>
      </div>`,
      viewer,
    );
    shell = viewer.querySelector<HTMLElement>('.paper-search[data-rec-shell]');
    const stop = createButton({
      label: translate('paper.recommendStop'),
      variant: 'secondary',
      size: 'sm',
      onClick: stopRecommend,
    }, viewer.ownerDocument);
    stop.classList.add('paper-rec-stop');
    stop.setAttribute('data-rec-stop', '');
    stop.hidden = true;
    shell?.querySelector('[data-rec-status]')?.appendChild(stop);
    const summary = createDisclosureSummary(viewer.ownerDocument);
    summary.classList.add('paper-rec-research-summary');
    summary.setAttribute('data-rec-research-summary', '');
    shell?.querySelector('[data-rec-research]')?.prepend(summary);
  }
  if (!shell) return;
  const statusElement = shell.querySelector<RecElement>('[data-rec-status]');
  const statusTextElement = shell.querySelector<RecElement>('[data-rec-status-text]');
  const stopElement = shell.querySelector<HTMLButtonElement>('[data-rec-stop]');
  const researchElement = shell.querySelector<RecResearchElement>('[data-rec-research]');
  const researchSummaryElement = shell.querySelector<RecElement>('[data-rec-research-summary]');
  const toolsElement = shell.querySelector<RecElement>('[data-rec-tools]');
  const bannerElement = shell.querySelector<RecElement>('[data-rec-banner]');
  const hintElement = shell.querySelector<HTMLElement>('[data-rec-hint]');
  const listElement = shell.querySelector<HTMLElement>('[data-rec-list]');
  if (!statusElement || !statusTextElement || !bannerElement || !listElement) return;

  let statusSig = '';
  let statusSpin = false;
  let statusLabel = '';
  if (stopped) {
    statusLabel = translate('paper.recommendStopped');
    statusSig = `stopped:${statusLabel}`;
  } else if (!stream.interpreted && stream.status !== 'error') {
    statusSpin = true;
    statusLabel = stream.researchCount > 0
      ? translate('paper.recommendResearching').replace('{n}', String(stream.researchCount))
      : translate('paper.recommendInterpreting');
    statusSig = `spin:${statusLabel}`;
  } else if (stream.status === 'running' && grounded < slots) {
    statusSpin = true;
    statusLabel = translate('paper.recommendGrounding')
      .replace('{n}', String(grounded)).replace('{total}', String(slots));
    statusSig = `spin:${statusLabel}`;
  }
  if (statusTextElement._recSig !== statusSig) {
    safeLitRender(
      statusLabel
        ? html`${statusSpin ? html`<span class="paper-rec-spin"></span>` : nothing}${statusLabel}`
        : nothing,
      statusTextElement,
    );
    statusTextElement._recSig = statusSig;
  }
  if (stopElement) {
    const showStop = running && (!stream.interpreted || grounded < slots);
    if (!showStop && stopElement.hidden === false
        && stopElement.ownerDocument.activeElement === stopElement) {
      statusTextElement.focus();
    }
    stopElement.hidden = !showStop;
  }
  statusElement.hidden = !statusLabel;

  if (toolsElement && researchElement) {
    const render = globals().renderToolRoundsHTML;
    const html = stream.toolRounds.length && render
      ? render(stream.toolRounds, running) : '';
    if (toolsElement._recToolHtml !== html) {
      // Patch in place: replacing innerHTML restarted every row's entry
      // animation and collapsed rows the reader had expanded on each event.
      reconcileRichCardHtml(toolsElement, html);
      toolsElement._recToolHtml = html;
    }
    researchElement.hidden = !html;
    // Open while researching so progress is visible, fold once on settling;
    // between phase changes the reader's own open/closed choice stands.
    const phase = running && !stream.interpreted ? 'research' : 'settled';
    if (researchElement._recPhase !== phase) {
      researchElement.open = phase === 'research';
      researchElement._recPhase = phase;
    }
    if (researchSummaryElement) {
      const seconds = stream.researchSeconds > 0
        ? ` · ${stream.researchSeconds.toFixed(1)}s` : '';
      const summary = translate('paper.recommendResearchSummary')
        .replace('{n}', String(stream.toolRounds.length)) + seconds;
      if (researchSummaryElement.textContent !== summary) {
        researchSummaryElement.textContent = summary;
      }
    }
  }

  const bannerSig = stream.correction?.note
    ? `${stream.correction.note}::${stream.correction.paper?.arxiv_id ?? ''}`
    : '';
  if (bannerElement._recSig !== bannerSig) {
    safeLitRender(recCorrectionTemplate(stream.correction), bannerElement);
    bannerElement._recSig = bannerSig;
  }
  if (hintElement) hintElement.hidden = grounded === 0;
  while (listElement.children.length > slots) listElement.lastElementChild?.remove();
  for (let index = 0; index < slots; index += 1) {
    const card = stream.results[index];
    let node = listElement.children[index] as RecElement | undefined;
    if (!node) {
      node = document.createElement('div') as RecElement;
      node.style.setProperty('--i', String(index));
      listElement.appendChild(node);
    }
    const status = card ? 'grounded' : 'searching';
    const signature = card ? `g:${card.arxiv_id || index}` : 'sk';
    if (node._recSig === signature) continue;
    if (card) {
      node.className = 'paper-result-card paper-rec-card';
      node.setAttribute('role', 'button');
      node.setAttribute('tabindex', '0');
      node.setAttribute('data-idx', String(index));
      node.setAttribute('data-status', status);
      node.removeAttribute('aria-hidden');
      node.onclick = () => openRecommendResult(index);
      node.onkeydown = (event: KeyboardEvent) => {
        if (event.key === 'Enter' || event.key === ' ') {
          event.preventDefault();
          openRecommendResult(index);
        }
      };
      safeLitRender(recCardInnerTemplate(card, index), node);
    } else {
      node.className = 'paper-result-card paper-rec-card paper-rec-skeleton';
      node.removeAttribute('role');
      node.removeAttribute('tabindex');
      node.setAttribute('data-status', status);
      node.setAttribute('aria-hidden', 'true');
      node.onclick = null;
      node.onkeydown = null;
      safeLitRender(recSkeletonInnerTemplate(), node);
    }
    node._recSig = signature;
  }
  const existingEmpty = shell.querySelector('.paper-search-empty');
  const showEmpty = stream.status === 'done' && grounded === 0 && !bannerSig;
  if (showEmpty && !existingEmpty) {
    const emptyEl = viewer.ownerDocument.createElement('div');
    emptyEl.className = 'paper-search-empty';
    emptyEl.textContent = translate('paper.recommendNoResults');
    listElement.insertAdjacentElement('afterend', emptyEl);
  } else if (!showEmpty) existingEmpty?.remove();
}

export function openRecommendResult(index: number): void {
  const card = state()._paperRecommendResults?.[index];
  if (!card?.arxiv_id) return;
  const saved = globals()._findLibraryEntryByArxiv?.(card.arxiv_id);
  void globals()._fetchArxivPaper?.(
    card.arxiv_id, typeof saved?.id === 'string' ? saved.id : undefined,
  );
}

export function openRecommendCorrection(): void {
  const card = state()._paperRecommendCorrection;
  if (!card?.arxiv_id) return;
  const saved = globals()._findLibraryEntryByArxiv?.(card.arxiv_id);
  void globals()._fetchArxivPaper?.(
    card.arxiv_id, typeof saved?.id === 'string' ? saved.id : undefined,
  );
}

export function stopRecommend(): void {
  const stream = state()._recStream;
  if (!stream || stream.aborted) return;
  if (stream.status !== 'pending' && stream.status !== 'running') return;
  stream.aborted = true;
  stream.toolRounds.forEach(finishPaperBatchProgress);
  paperDetachPush(stream);
  if (stream.taskId) void api().recommendAbort(stream.taskId).catch(() => undefined);
  paintRecommendNow();
}

export function destroyPaperRecommend(): void {
  const stream = state()._recStream;
  if (!stream) return;
  stream.aborted = true;
  stream.toolRounds.forEach(finishPaperBatchProgress);
  paperDetachPush(stream);
  if (stream.taskId && stream.status === 'running') {
    const recommendApi = globals().Api?.paper;
    if (recommendApi) {
      void recommendApi.recommendAbort(stream.taskId).catch(() => undefined);
    }
  }
}

export function installPaperRecommendGlobals(): void {
  const target = state();
  target._newRecStream = newRecStream;
  target._submitPaperDescribe = submitPaperDescribe;
  target._recommendPapers = recommendPapers;
  target._pollRecommendTask = pollRecommendTask;
  target._applyRecommendEvent = applyRecommendEvent;
  target._renderRecommendError = renderRecommendError;
  target._recCardInnerHtml = recCardInnerHtml;
  target._recSkeletonInnerHtml = recSkeletonInnerHtml;
  target._recCorrectionHtml = recCorrectionHtml;
  target._paintRecommendFromState = paintRecommendFromState;
  target._paintRecommendNow = paintRecommendNow;
  target._openRecommendResult = openRecommendResult;
  target._openRecommendCorrection = openRecommendCorrection;
  target._stopRecommend = stopRecommend;
  target._destroyPaperRecommend = destroyPaperRecommend;
}

installPaperRecommendGlobals();
