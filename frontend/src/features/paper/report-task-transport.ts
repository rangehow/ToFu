/**
 * Paper report/review/rebuttal task transport: push attachment, replay polling,
 * abort control, local view reset, and runtime teardown.
 */
import { isTaskPushConnected } from '../../core/task-event-transport';
import { wakePaperHeadlessSession } from './headless-session';
import {
  paperAttachPush, paperDetachPush, paperIngestEvent, taskReplayIngestPage,
} from './push-transport';
import { setReportBody, type ReportStreamState } from './report-events';
import { clearLitContainer } from './lit-render';
import { destroyReportArticles } from './report-article';
import { destroyReportReaders } from './report-reader';
import {
  bumpReportLoadGeneration,
  clearReportRegenIntent,
  errorText,
  globals,
  invalidateReportStart,
  paperApi,
  reportView,
  setPaperRebuttalInputText,
  type LooseObject,
} from './report-preferences';
import { abortReviewTranslation } from './report-review-translation';

export function resetReportLocalState(viewArg?: LooseObject | null): void {
  bumpReportLoadGeneration();
  const view = viewArg || reportView('report');
  if (!view) return;
  invalidateReportStart(view);
  const stream = view.stream as LooseObject | null | undefined;
  if (stream?.pollTimer) window.clearTimeout(stream.pollTimer);
  if (stream?.abortGraceTimer) window.clearTimeout(stream.abortGraceTimer);
  if (stream) {
    stream.pollTimer = null;
    stream.abortGraceTimer = null;
    paperDetachPush(stream);
  }
  view.stream = null;
  view.meta = null;
  if (view.kind === 'review') {
    abortReviewTranslation();
    globals()._paperReviewShowTranslation = false;
    globals()._paperReviewTranslatedText = '';
    globals()._paperReviewTranslating = false;
  }
  globals()._teardownReadingTracker?.(true);
}

export function resetAllReportViews(): void {
  const resetSnapshots = globals()._resetReportSnapshots;
  if (typeof resetSnapshots !== 'function') {
    throw new Error('Paper report snapshot-reset port is unavailable');
  }
  resetSnapshots();
  destroyReportArticles();
  destroyReportReaders();
  for (const kind of ['report', 'review', 'rebuttal']) {
    const view = reportView(kind);
    if (!view) continue;
    resetReportLocalState(view);
    // The retained presenter owns these caches through its view accessors.
    view.cache = '';
    const panel = document.getElementById(view.containerId);
    if (panel) clearLitContainer(panel);
  }
  setPaperRebuttalInputText('');
}

export function reportNeedsObservation(stream: LooseObject): boolean {
  return stream.status === 'running' || stream.workerActive === true;
}

/** Primary completion renders immediately; entered postpasses keep the same
 * push/replay observer until an authoritative page observes worker exit. */
export function attachReportPush(view: LooseObject, stream: LooseObject): void {
  if (!view || !stream?.taskId) return;
  paperAttachPush(stream, stream.taskId, {
    isCurrent: () => view.stream === stream,
    isTerminal: () => !reportNeedsObservation(stream),
    onReconnect: () => {
      if (view.stream === stream && reportNeedsObservation(stream)) {
        void pollReportTask(view);
      }
    },
    onEvent(event) {
      let dirty = paperIngestEvent(stream, event, globals()._applyReportEventRaw);
      if (dirty && (event.type === 'done' || event.type === 'error' || event.type === 'aborted')) {
        stream.status = event.type;
        stream.workerActive = event.workerActive === true;
        if (event.type === 'done' && typeof event.report === 'string' && event.report) {
          setReportBody(stream as ReportStreamState, event.report);
        }
        if (event.type === 'aborted' && typeof event.partial === 'string' && event.partial) {
          stream.fullText = event.partial;
          stream.contentStarted = true;
        }
        if (!reportNeedsObservation(stream)) paperDetachPush(stream);
        void pollReportTask(view);
        dirty = true;
      }
      if (dirty && stream.paperId === globals()._activePaperId) {
        globals()._paintReportFromState?.(view);
      }
    },
  });
}

function schedulePoll(view: LooseObject, stream: LooseObject, delay: number, forceFallback = false): void {
  if (view.stream !== stream || !reportNeedsObservation(stream)) return;
  if (stream.pollTimer) window.clearTimeout(stream.pollTimer);
  stream.pollTimer = null;
  // Push-first: when PushHub is open, live push frames + onReconnect drive the
  // report stream with zero periodic polling loop.
  if (!forceFallback && isTaskPushConnected()) return;
  stream.pollTimer = window.setTimeout(() => void pollReportTask(view), delay);
}

export async function pollReportTask(viewArg?: LooseObject | null): Promise<void> {
  const view = viewArg || reportView('report');
  const stream = view?.stream as LooseObject | null | undefined;
  if (!view || !stream?.taskId || view.stream !== stream || stream.pollBusy) return;
  if (stream.pollTimer) window.clearTimeout(stream.pollTimer);
  stream.pollTimer = null;
  stream.pollBusy = true;
  try {
    const response = await paperApi()?.reportPoll(stream.taskId, stream.cursor);
    if (view.stream !== stream) return;
    if (!response?.ok) {
      if (response?.status === 404) {
        stream.status = 'error';
        stream.workerActive = false;
        paperDetachPush(stream);
        stream.error = globals().t?.('paper.reportTaskExpired')
          || 'Task no longer available on server. Please regenerate.';
        globals()._paintReportFromState?.(view);
        return;
      }
      throw new Error(`HTTP ${response?.status ?? '?'}`);
    }
    const data = await response.json() as LooseObject;
    if (view.stream !== stream) return;
    if (!data.ok) {
      stream.status = 'error';
      stream.workerActive = false;
      paperDetachPush(stream);
      stream.error = errorText(data.error, 'Poll failed');
      globals()._paintReportFromState?.(view);
      return;
    }
    const replay = taskReplayIngestPage(
      stream,
      data,
      globals()._applyReportEventRaw,
      stream.cursor,
    );
    stream.cursor = replay.nextCursor;
    // A push can advance the stream while this HTTP response is in flight.
    // Its older activity/snapshot must not retire or overwrite that evidence.
    const currentSnapshot = replay.cursorReset
      || replay.nextCursor > (stream._seqSeen ?? -1);
    if (currentSnapshot) stream.workerActive = data.workerActive === true;

    if (['done', 'aborted', 'error'].includes(String(data.status))) {
      clearReportRegenIntent(view.regenIntentKey);
    }
    if (currentSnapshot && data.status === 'done') {
      stream.status = 'done';
      if (data.report) {
        setReportBody(stream as ReportStreamState, data.report);
        if (stream.paperId === globals()._activePaperId) {
          view.cache = stream.fullText;
          if (data.meta) {
            stream.meta = data.meta;
            view.meta = data.meta;
          }
          globals()._rememberReportSnapshot?.(view, stream.fullText, data.meta);
          globals()._persistGeneratedReviewVenue?.(
            view, view.langKey?.(), stream.paperId,
          );
        }
      }
      if (data.resolvedTitle) {
        globals()._applyResolvedTitle?.(data.resolvedTitle, stream.paperId);
      }
    } else if (currentSnapshot && data.status === 'aborted') {
      stream.status = 'aborted';
      if (typeof data.partial === 'string' && data.partial) {
        stream.fullText = data.partial;
        stream.contentStarted = true;
      }
    } else if (currentSnapshot && data.status === 'error') {
      stream.status = 'error';
      stream.error = errorText(data.error, stream.error || 'Report failed');
    }

    if (stream.paperId === globals()._activePaperId) {
      globals()._paintReportFromState?.(view);
    }
    if (reportNeedsObservation(stream) && view.stream === stream) {
      schedulePoll(view, stream, Number(globals()._REPORT_POLL_MS) || 1200);
    } else {
      stream.pollTimer = null;
      paperDetachPush(stream);
      wakePaperHeadlessSession(stream.paperId);
    }
  } catch (error: unknown) {
    console.warn('[Paper:Report] Poll failed:', error);
    if (reportNeedsObservation(stream) && view.stream === stream) {
      schedulePoll(view, stream, Number(globals()._REPORT_POLL_BACKOFF_MS) || 3000, true);
    }
  } finally {
    stream.pollBusy = false;
  }
}

export function stopPaperReport(viewArg?: LooseObject | null): void {
  const view = viewArg || reportView('report');
  const stream = view?.stream as LooseObject | null | undefined;
  if (!view || !stream || stream.status !== 'running') return;
  stream.stopRequested = true;
  const stopButton = document.getElementById(String(view.stopBtnId || ''));
  if (stopButton instanceof HTMLButtonElement) {
    stopButton.disabled = true;
    const label = stopButton.querySelector('span');
    if (label) {
      label.textContent = globals().t?.('paper.reportStopping') || 'Stopping…';
    }
  }
  if (!stream.taskId) {
    stream.pendingStop = true;
    return;
  }
  void Promise.resolve(paperApi()?.reportAbort(stream.taskId)).catch((error: unknown) => {
    console.warn('[Paper:Report] stop request failed:', error);
  });
  const grace = Number(globals()._REPORT_ABORT_GRACE_MS) || 8000;
  if (stream.abortGraceTimer) window.clearTimeout(stream.abortGraceTimer);
  stream.abortGraceTimer = window.setTimeout(() => {
    stream.abortGraceTimer = null;
    if (view.stream !== stream || stream.status !== 'running' || !stream.stopRequested) return;
    console.warn('[Paper:Report] abort not confirmed by server — forcing local aborted state for task '
      + stream.taskId);
    stream.status = 'aborted';
    if (stream.pollTimer) window.clearTimeout(stream.pollTimer);
    stream.pollTimer = null;
    paperDetachPush(stream);
    if (stream.paperId === globals()._activePaperId) {
      globals()._paintReportFromState?.(view);
    }
  }, grace);
}

export function stopPaperReview(): void {
  stopPaperReport(reportView('review'));
}

export function stopPaperRebuttal(): void {
  stopPaperReport(reportView('rebuttal'));
}

export function destroyReportRuntime(): void {
  destroyReportArticles();
  destroyReportReaders();
  bumpReportLoadGeneration();
  abortReviewTranslation();
  for (const kind of ['report', 'review', 'rebuttal']) {
    const view = reportView(kind);
    if (view) invalidateReportStart(view);
    const stream = view?.stream as LooseObject | null | undefined;
    if (stream?.pollTimer) window.clearTimeout(stream.pollTimer);
    if (stream?.abortGraceTimer) window.clearTimeout(stream.abortGraceTimer);
    if (stream) {
      stream.pollTimer = null;
      stream.abortGraceTimer = null;
      paperDetachPush(stream);
    }
    if (view) view.stream = null;
  }
}
