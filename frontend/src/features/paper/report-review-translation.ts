/**
 * Review reading-language translation lifecycle, button synchronization,
 * and generation-fenced polling/abort control.
 */
import {
  observePaperTask,
  paperIngestEvent,
  taskReplayIngestPage,
  type PaperPushEvent,
  type PaperPushState,
} from './push-transport';
import {
  activePaperHash,
  activeReviewLanguage,
  errorText,
  globals,
  paperApi,
  persistReviewLanguage,
  reportView,
  setActivePaperHash,
  type LooseObject,
} from './report-preferences';

let reviewTranslationGeneration = 0;
let reviewTranslationTaskId = '';
let reviewAbortRequest: Promise<void> | null = null;

export function syncReviewTranslationButton(): void {
  const target = globals();
  const wrap = document.getElementById('reviewLangToggle');
  const view = reportView('review');
  if (!wrap || !view) return;
  const hasReview = Boolean(view.cache);
  const current = activeReviewLanguage();
  wrap.style.opacity = hasReview ? '' : '0.5';
  wrap.querySelectorAll<HTMLButtonElement>('.paper-report-lang-opt').forEach((button) => {
    const isChinese = button.dataset.lang === 'zh';
    button.classList.toggle('active', button.dataset.lang === current);
    button.disabled = !hasReview || (isChinese && Boolean(target._paperReviewTranslating));
    if (!isChinese) return;
    button.classList.toggle('loading', Boolean(target._paperReviewTranslating));
    button.title = target._paperReviewTranslating
      ? (target.t?.('paper.reviewTranslating') || 'Translating…')
      : (target.t?.('paper.reviewTranslateTitle') || 'Read in Chinese');
  });
}

function reviewTranslationIsCurrent(generation: number, paperId: string): boolean {
  return reviewTranslationGeneration === generation
    && String(globals()._activePaperId || '') === paperId;
}

function renderReviewTranslation(
  text: unknown,
  generation: number,
  paperId: string,
  container: HTMLElement,
  view: LooseObject,
): boolean {
  if (!reviewTranslationIsCurrent(generation, paperId)) return false;
  const complete = typeof text === 'string' ? text : '';
  if (!complete) throw new Error('translation completed without text');
  const target = globals();
  if (typeof target._renderFinalReport !== 'function') {
    throw new Error('Paper review renderer is unavailable');
  }
  target._paperReviewTranslatedText = complete;
  target._paperReviewShowTranslation = true;
  target._renderFinalReport(container, complete, view.meta, view);
  return true;
}

export function abortReviewTranslation(): void {
  reviewTranslationGeneration += 1;
  const taskId = reviewTranslationTaskId;
  reviewTranslationTaskId = '';
  globals()._paperReviewTranslating = false;
  if (!taskId) return;
  const request = Promise.resolve(paperApi()?.translateAbort(taskId))
    .then(() => undefined)
    .catch((error: unknown) => {
      console.debug('[Paper:Review] translation abort failed:', error);
    });
  reviewAbortRequest = request;
  void request.finally(() => {
    if (reviewAbortRequest === request) reviewAbortRequest = null;
  });
}

/** Restore the persisted reading language without regenerating the review. */
export function restoreReviewReadingLanguage(viewArg?: LooseObject | null): void {
  const view = viewArg || reportView('review');
  if (view?.kind === 'review' && view.cache && activeReviewLanguage() === 'zh') {
    void setReviewLanguage('zh');
  }
}

/** Translate only the canonical English review and generation-fence stale UI. */
export async function setReviewLanguage(lang: string): Promise<void> {
  if (lang !== 'en' && lang !== 'zh') return;
  const target = globals();
  const view = reportView('review');
  const container = view
    ? document.getElementById(String(view.containerId || ''))
    : null;
  if (!view || !container) return;
  const paperId = String(target._activePaperId || '');
  if (paperId) persistReviewLanguage(paperId, lang);

  if (lang === 'en') {
    abortReviewTranslation();
    target._paperReviewShowTranslation = false;
    if (view.cache && typeof target._renderFinalReport === 'function') {
      target._renderFinalReport(container, view.cache, view.meta, view);
    }
    syncReviewTranslationButton();
    return;
  }
  if (!view.cache) {
    syncReviewTranslationButton();
    return;
  }
  if (target._paperReviewTranslatedText) {
    target._paperReviewShowTranslation = true;
    target._renderFinalReport?.(
      container, target._paperReviewTranslatedText, view.meta, view,
    );
    syncReviewTranslationButton();
    return;
  }
  if (target._paperReviewTranslating) return;

  const generation = ++reviewTranslationGeneration;
  target._paperReviewTranslating = true;
  syncReviewTranslationButton();
  const translationKey = `review:${target._paperReviewVenue || 'generic'}:zh`;
  const api = paperApi();

  try {
    if (!api) throw new Error('Paper translation API unavailable');
    const paperHash = activePaperHash();
    if (paperHash) {
      try {
        const cached = await api.translateCache(paperHash, translationKey);
        if (cached?.ok && cached.text) {
          renderReviewTranslation(cached.text, generation, paperId, container, view);
          return;
        }
      } catch (error: unknown) {
        console.warn('[Paper:Review] translate cache lookup failed:', error);
      }
    }
    if (!reviewTranslationIsCurrent(generation, paperId)) return;
    if (reviewAbortRequest) await reviewAbortRequest;
    if (!reviewTranslationIsCurrent(generation, paperId)) return;

    const started = await api.translateStart({
      paper_text: view.cache,
      lang: translationKey,
      paper_hash: paperHash,
    });
    if (!started?.ok) throw new Error(errorText(started?.error, 'translate start failed'));
    if (started.cached && started.text) {
      renderReviewTranslation(started.text, generation, paperId, container, view);
      return;
    }
    if (started.paper_hash) setActivePaperHash(started.paper_hash);
    const taskId = String(started.task_id || '');
    if (!taskId) throw new Error('translate task returned no task_id');
    if (!reviewTranslationIsCurrent(generation, paperId)) {
      await api.translateAbort(taskId);
      return;
    }
    reviewTranslationTaskId = taskId;

    const taskState: PaperPushState = {};
    const parts: string[] = [];
    let settledText: string | null = null;
    const applyTranslateEvent = (event: PaperPushEvent): boolean => {
      if (event.type === 'chunk') {
        parts.push(typeof event.text === 'string' ? event.text : '');
        return true;
      }
      if (event.type === 'done') {
        const resultObj = event.result && typeof event.result === 'object'
          ? event.result as LooseObject : null;
        settledText = String(event.text || resultObj?.text || resultObj?.content || parts.join('\n\n'));
        return true;
      }
      if (event.type === 'error') {
        throw new Error(errorText(event.error, 'translation failed'));
      }
      return false;
    };

    await observePaperTask<PaperPushState, LooseObject>({
      channel: 'paper',
      taskId,
      state: taskState,
      fallbackIntervalMs: 700,
      isCurrent: () => reviewTranslationIsCurrent(generation, paperId),
      readPage: (id, cursor) => api.translatePoll(id, cursor),
      onPushEvent(event) {
        // Error frames are surfaced via the authoritative terminal page read
        // triggered by observePaperTask; live chunk/done frames ingest immediately.
        if (event.type === 'error') return;
        paperIngestEvent(taskState, event, (_s, ev) => applyTranslateEvent(ev));
      },
      onPage(data, cursor) {
        if (!data.ok) throw new Error(errorText(data.error, 'poll failed'));
        const replay = taskReplayIngestPage(
          taskState,
          data,
          (_s, ev) => applyTranslateEvent(ev),
          cursor,
        );
        if (settledText !== null) {
          renderReviewTranslation(settledText, generation, paperId, container, view);
          return { nextCursor: replay.nextCursor, settled: true };
        }
        if (data.status === 'error') {
          throw new Error(errorText(data.error, 'translation failed'));
        }
        if (data.status === 'aborted') throw new Error('translation aborted');
        if (data.status === 'done') {
          const resultObj = data.result && typeof data.result === 'object'
            ? data.result as LooseObject : null;
          renderReviewTranslation(
            String(data.text || resultObj?.text || resultObj?.content || parts.join('\n\n')),
            generation,
            paperId,
            container,
            view,
          );
          return { nextCursor: replay.nextCursor, settled: true };
        }
        return { nextCursor: replay.nextCursor, settled: false };
      },
    });
    if (!reviewTranslationIsCurrent(generation, paperId)) {
      try { await api.translateAbort(taskId); }
      catch (error: unknown) {
        console.debug('[Paper:Review] stale translation abort failed:', error);
      }
    }
  } catch (error: unknown) {
    if (!reviewTranslationIsCurrent(generation, paperId)) return;
    console.warn('[Paper:Review] translate failed:', error);
    target.showToast?.(
      target.t?.('paper.reviewTranslateFailed') || 'Translation failed',
      'error',
    );
  } finally {
    if (reviewTranslationGeneration === generation) {
      reviewTranslationTaskId = '';
      target._paperReviewTranslating = false;
      syncReviewTranslationButton();
    }
  }
}
