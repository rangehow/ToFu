/**
 * Typed owner for Paper Report/Review generation, bounded preferences and
 * drafts, reconstructible reading state, and resumable task lifecycle.
 * Installs its retained-runtime command boundary through featureRegistry;
 * depends on the i18n and Paper API ports.
 */
import { paperSourceRetryRequired } from './source-start';
import { getActiveProjectManuscript, getActiveProjectPaper } from './project-bridge';
import { ensurePaperHeadlessSession } from './headless-session';
import { html, safeLitRender } from './lit-render';
import { makeReportStreamState } from './report-events';
import { mountReportReader, renderReportReady } from './report-reader';
import {
  PAPER_REPORT_SOURCE_MAX_CHARS,
  REBUTTAL_TEXT_MAX_CHARS,
  activePaperHash,
  activeReportLanguage,
  activeReviewLanguage,
  beginReportStart,
  bumpReportLoadGeneration,
  captureReadingAnchor,
  clearReportRegenIntent,
  errorText,
  getPaperRebuttalInputText,
  getReportRegenIntent,
  getReportSnapshot,
  globals,
  hasReportRegenIntent,
  loadReadingPosition,
  nextReportLoadGeneration,
  onRebuttalInputChange,
  paperApi,
  persistReadingPosition,
  persistReportLanguage,
  rememberReportSnapshot,
  reportLoadIsCurrent,
  reportSnapshotKey,
  reportStartIsCurrent,
  reportView,
  resetReportSnapshots,
  restorePaperRebuttalInputText,
  restoreReadingAnchor,
  setActivePaperHash,
  setPaperRebuttalInputText,
  setReportRegenIntent,
  syncReportLanguageToggle,
  type LooseObject,
} from './report-preferences';
import {
  restoreReviewReadingLanguage,
  setReviewLanguage,
  syncReviewTranslationButton,
} from './report-review-translation';
import {
  attachReportPush,
  destroyReportRuntime,
  pollReportTask,
  reportNeedsObservation,
  resetAllReportViews,
  resetReportLocalState,
  stopPaperRebuttal,
  stopPaperReport,
  stopPaperReview,
} from './report-task-transport';

export { makeReportStreamState } from './report-events';
export {
  setReportRegenIntent,
  getReportRegenIntent,
  clearReportRegenIntent,
  hasReportRegenIntent,
  activeReportLanguage,
  persistReportLanguage,
  activeReviewLanguage,
  reportSnapshotKey,
  rememberReportSnapshot,
  getReportSnapshot,
  resetReportSnapshots,
  syncReportLanguageToggle,
  onRebuttalInputChange,
  restorePaperRebuttalInputText,
  persistReadingPosition,
  loadReadingPosition,
  captureReadingAnchor,
  restoreReadingAnchor,
} from './report-preferences';
export {
  restoreReviewReadingLanguage,
  setReviewLanguage,
} from './report-review-translation';
export {
  resetReportLocalState,
  resetAllReportViews,
  attachReportPush,
  pollReportTask,
  stopPaperReport,
  stopPaperReview,
  stopPaperRebuttal,
  destroyReportRuntime,
} from './report-task-transport';

export function setReportLanguage(lang: string, kind = 'report'): void {
  if (lang !== 'en' && lang !== 'zh') return;
  const target = globals();
  const view = reportView(kind);
  if (!view) return;
  if (view.kind === 'review') {
    void setReviewLanguage(lang);
    syncReportLanguageToggle(view);
    return;
  }
  if (activeReportLanguage() === lang) return;
  if (view.cache) rememberReportSnapshot(view, view.cache, view.meta);
  const paperId = String(target._activePaperId || '');
  if (paperId) persistReportLanguage(paperId, lang);
  syncReportLanguageToggle(view);
  target._resetReportLocalState?.(view);
  view.cache = '';
  const snapshot = getReportSnapshot(view);
  if (snapshot) {
    view.cache = snapshot.report;
    view.meta = snapshot.meta || null;
    if (target._paperActiveTab === 'report') {
      const container = document.getElementById(String(view.containerId || ''));
      if (container) target._renderFinalReport?.(
        container, snapshot.report, undefined, view,
      );
    }
    return;
  }
  if (target._paperActiveTab === 'report') {
    void loadOrGenerateReport(view);
  }
}

function translatePaper(key: string, fallback: string, params?: Record<string, unknown>): string {
  const fn = globals().t as ((k: string, p?: Record<string, unknown>) => string) | undefined;
  if (typeof fn === 'function') {
    const out = String(fn(key, params));
    if (out && out !== key) return out;
  }
  return params
    ? fallback.replace(/\{([A-Za-z0-9_]+)\}/g, (token, name: string) => (
      name in params ? String(params[name]) : token))
    : fallback;
}

function applyResolvedReport(
  view: LooseObject,
  container: HTMLElement,
  data: LooseObject,
  startPaperId: string,
  requestedLang: string,
): void {
  const target = globals();
  const resolvedLang = String(data.lang || requestedLang);
  if (
    view.kind === 'report'
    && (resolvedLang === 'en' || resolvedLang === 'zh')
    && resolvedLang !== requestedLang
  ) {
    persistReportLanguage(startPaperId, resolvedLang);
    syncReportLanguageToggle(view);
  }
  view.cache = String(data.report || '');
  view.meta = data.meta || null;
  if (typeof target._paperXpSet === 'function') {
    target._paperXpSet(view, '_xpInsight', data.insight || null);
    target._paperXpSet(view, '_xpCheckpoints', data.checkpoints || null);
  } else {
    view._xpInsight = data.insight || null;
    view._xpCheckpoints = data.checkpoints || null;
  }
  if (data.paper_hash) setActivePaperHash(data.paper_hash);
  rememberReportSnapshot(view, view.cache, view.meta);
  target._persistGeneratedReviewVenue?.(
    view, String(view.langKey?.() || resolvedLang), startPaperId,
  );
  // The server owns report publication. Adopting it must not replay unrelated
  // library fields from this browser's potentially older entry.
  if (data.resolvedTitle) {
    target._applyResolvedTitle?.(data.resolvedTitle, startPaperId);
  }
  if (typeof target._renderFinalReport !== 'function') {
    throw new Error('Paper report renderer is unavailable');
  }
  target._renderFinalReport(container, view.cache, undefined, view);
}

export function renderReportStartPrompt(viewArg?: LooseObject | null): void {
  const view = viewArg || reportView('report');
  if (!view) return;
  const container = document.getElementById(String(view.containerId || ''));
  if (!container) return;
  const target = globals();
  target._syncReportToolbar?.(false, view);
  const isReview = view.kind === 'review';
  const translate = (key: string, fallback: string): string => (
    typeof target.t === 'function' ? String(target.t(key)) : fallback
  );
  const title = isReview
    ? translate('paper.reviewEmptyTitle', 'Generate peer review')
    : translate('paper.reportEmptyTitle', 'Generate report');
  const hint = isReview
    ? translate('paper.reviewEmptyHint', 'Choose a model and venue, then generate.')
    : translate('paper.reportEmptyHint', 'Choose a model and language, then generate.');
  const buttonLabel = isReview
    ? translate('paper.reviewGenerate', 'Generate review')
    : translate('paper.reportGenerate', 'Generate report');
  renderReportReady(container, view, title, hint, buttonLabel);
}

/** Resolve live work or persisted output without auto-starting paid work. */
export async function loadOrGenerateReport(
  viewArg?: LooseObject | null,
  options: { readOnly?: boolean } = {},
): Promise<void> {
  const view = viewArg || reportView('report');
  if (!view) return;
  const target = globals();
  const generation = nextReportLoadGeneration();
  const reportLang = String(view.uiLang?.() || 'en');
  const langKey = String(view.langKey?.() || reportLang);
  const startPaperId = String(target._activePaperId || '');

  if (view.stream?.paperId === startPaperId) {
    target._paintReportFromState?.(view);
    if (reportNeedsObservation(view.stream) && !view.stream.pollTimer) {
      attachReportPush(view, view.stream);
      void pollReportTask(view);
    }
    if (view.stream.status === 'done') {
      restoreReviewReadingLanguage(view);
    }
    return;
  }

  if (!options.readOnly && hasReportRegenIntent(
    activePaperHash(), reportLang, view.regenIntentKey,
  )) {
    console.warn(
      '[Paper:Report] pending regenerate intent for hash='
      + activePaperHash()
      + ` lang=${reportLang} kind=${String(view.kind || '')}`
      + ' — resuming force-start (priority over lookup-reconnect)',
    );
    void generatePaperReport(true, view);
    return;
  }

  if (view.cache) {
    const container = document.getElementById(String(view.containerId || ''));
    if (container) {
      target._renderFinalReport?.(container, view.cache, undefined, view);
    }
    restoreReviewReadingLanguage(view);
    return;
  }

  const container = document.getElementById(String(view.containerId || ''));
  if (container) {
    const loading = translatePaper('paper.loadingReport', 'Loading…');
    safeLitRender(
      html`<div class="paper-loading">
        <div class="paper-loading-spinner"></div>
        <div>${loading}</div>
      </div>`,
      container,
    );
  }

  let resolved: LooseObject | null = null;
  try {
    const manuscript = view.kind === 'review' ? getActiveProjectManuscript() : null;
    if (manuscript && (!manuscript.check_health.paper_hash || manuscript.pdf_is_stale)) {
      if (container) safeLitRender(html`<p class="paper-report-empty">${translatePaper(
        'paper.assess.rebuild', 'Compile a current PDF with readable text and refresh.',
      )}</p>`, container);
      return;
    }
    resolved = await paperApi()?.reportResolve(
      manuscript ? manuscript.check_health.paper_hash || '' : activePaperHash(),
      langKey,
      manuscript ? '' : String(target._paperParsedText || ''),
    ) ?? null;
  } catch (error: unknown) {
    console.warn('[Paper:Report] fused lookup failed:', error);
    if (options.readOnly) throw error;
  }
  if (!reportLoadIsCurrent(generation, startPaperId)) return;

  if (options.readOnly && !resolved?.ok) {
    throw new Error('Saved paper report lookup unavailable');
  }

  if (
    resolved?.ok
    && resolved.task_id
    && (resolved.status === 'running' || resolved.status === 'pending')
  ) {
    if (container) target._renderReportSkeleton?.(container, reportLang, view);
    view.stream = makeReportStreamState(
      startPaperId, reportLang, String(resolved.task_id), String(view.kind || 'report'),
    );
    target._syncReportToolbar?.(true, view);
    attachReportPush(view, view.stream);
    void pollReportTask(view);
    return;
  }
  if (resolved?.ok && resolved.report && container) {
    applyResolvedReport(view, container, resolved, startPaperId, langKey);
    return;
  }
  renderReportStartPrompt(view);
}

function reportGenerateAction(view: LooseObject): string {
  if (view.kind === 'review') return '_generatePaperReview()';
  if (view.kind === 'rebuttal') return '_generatePaperRebuttal()';
  return '_generatePaperReport()';
}

function renderMissingPaperText(container: HTMLElement): void {
  const title = translatePaper('paper.reportNoText', 'No paper text available.');
  const hint = translatePaper(
    'paper.reportNoTextHint',
    'The PDF may be scanned or image-only, or parsing failed. Try re-uploading.',
  );
  safeLitRender(
    html`<div class="paper-report-empty">
      <p>${title}</p>
      <p style="opacity:0.6;font-size:12px;margin-top:6px">${hint}</p>
    </div>`,
    container,
  );
}

/** Start or join one report-family task with same-paper generation fencing. */
export async function generatePaperReport(
  force = false,
  viewArg?: LooseObject | null,
): Promise<void> {
  const view = viewArg || reportView('report');
  if (!view) return;
  const container = document.getElementById(String(view.containerId || ''));
  if (!container) return;
  const target = globals();
  const startPaperId = String(target._activePaperId || '');
  let generation = beginReportStart(view);
  bumpReportLoadGeneration();

  if (view.kind === 'review') {
    try {
      await target._resolveReviewVenue?.();
    } catch (error: unknown) {
      console.warn('[Paper:Review] venue resolve before generate failed:', error);
    }
    if (!reportStartIsCurrent(view, generation, startPaperId)) return;
  }

  const langKey = String(view.langKey?.() || 'en');
  const retryAction = reportGenerateAction(view);

  if (
    !force
    && view.stream?.paperId === startPaperId
    && view.stream?.status === 'running'
  ) {
    target._paintReportFromState?.(view);
    return;
  }
  if (view.cache && !force) {
    target._renderFinalReport?.(container, view.cache, undefined, view);
    restoreReviewReadingLanguage(view);
    return;
  }

  if (!target._paperParsedText) {
    safeLitRender(
      html`<div class="paper-loading">
        <div class="paper-loading-spinner"></div>
        <div>${translatePaper('paper.recoveringText', 'Recovering paper text…')}</div>
      </div>`,
      container,
    );
    let available = false;
    try {
      available = typeof target._ensurePaperText === 'function'
        ? Boolean(await target._ensurePaperText())
        : false;
    } catch (error: unknown) {
      console.warn('[Paper:Report] paper text recovery failed:', error);
    }
    if (!reportStartIsCurrent(view, generation, startPaperId)) return;
    if (!available) {
      renderMissingPaperText(container);
      return;
    }
  }

  const reportLang = String(view.uiLang?.() || 'en');
  if (!view.model) target._populatePaperReportModelDropdown?.(view);
  const reportModel = view.model || null;
  if (force || (view.stream && view.stream.paperId !== startPaperId)) {
    resetReportLocalState(view);
    generation = beginReportStart(view);
  }
  if (!reportStartIsCurrent(view, generation, startPaperId)) return;

  target._renderReportSkeleton?.(container, reportLang, view);
  const provisionalStream = makeReportStreamState(
    startPaperId, reportLang, '', String(view.kind || 'report'),
  );
  view.stream = provisionalStream;
  target._syncReportToolbar?.(true, view);

  try {
    const entry = target._getActivePaperEntry?.() as LooseObject | null | undefined;
    let clientTitle = String(
      entry?.title
      || target._paperFileName
      || String(target._paperPdfFilename || '').replace(/^\d+_/, ''),
    );
    if (clientTitle) clientTitle = clientTitle.replace(/\.pdf$/i, '').trim();
    const project = view.kind === 'review' ? getActiveProjectPaper()?.overview : null;
    const ms = project ? getActiveProjectManuscript() : null;
    const paperText = project ? '' : String(target._paperParsedText || '');
    const offeredPaperHash = project ? ms?.check_health.paper_hash || '' : activePaperHash();
    const paperHash = /^[a-f0-9]{8,64}$/.test(offeredPaperHash)
      ? offeredPaperHash
      : '';
    if (project && (!ms || ms.pdf_is_stale || !paperHash)) {
      throw new Error(translatePaper('paper.assess.rebuild', 'Compile a current PDF with readable text and refresh.'));
    }
    const conversationId = ensurePaperHeadlessSession(paperHash || startPaperId);
    const startBody: LooseObject = {
      lang: langKey,
      model: reportModel,
      force: Boolean(force),
      title: clientTitle,
      filename: String(target._paperPdfFilename || ''),
      ...(project ? { project_id: project.project_id, project_path: project.project_path, manuscript_id: ms?.id } : {}),
      ...(conversationId ? { conversation_id: conversationId } : {}),
    };
    if (paperHash) startBody.paper_hash = paperHash;
    else startBody.paper_text = paperText;
    if (view.kind === 'rebuttal') {
      startBody.author_rebuttal = getPaperRebuttalInputText().slice(
        0, REBUTTAL_TEXT_MAX_CHARS,
      );
    }
    const api = paperApi();
    if (typeof api?.reportStart !== 'function') {
      throw new Error('Paper report start API is unavailable');
    }
    let data: LooseObject;
    try {
      data = await api.reportStart(startBody) as LooseObject;
    } catch (error: unknown) {
      if (!reportStartIsCurrent(
        view, generation, startPaperId, provisionalStream,
      )) return;
      if (!paperHash || !paperText || !paperSourceRetryRequired(error)) throw error;
      console.warn(
        '[Paper:Report] Stored source unavailable — retrying start with paper text',
      );
      data = await api.reportStart({
        ...startBody,
        paper_text: view.kind === 'review' ? paperText : paperText.slice(0, PAPER_REPORT_SOURCE_MAX_CHARS),
      }) as LooseObject;
    }
    if (!reportStartIsCurrent(
      view, generation, startPaperId, provisionalStream,
    )) return;
    if (!data?.ok) throw new Error(errorText(data?.error, 'Start failed'));

    const stopWasPending = Boolean(provisionalStream.pendingStop);
    if (data.cached && data.report) {
      view.stream = null;
      applyResolvedReport(view, container, data, startPaperId, langKey);
      return;
    }

    const taskId = String(data.task_id || '');
    if (!taskId) throw new Error('Report start response did not include a task id');
    if (data.paper_hash) setActivePaperHash(data.paper_hash);
    clearReportRegenIntent(view.regenIntentKey);
    const stream = makeReportStreamState(
      startPaperId, reportLang, taskId, String(view.kind || 'report'),
    );
    view.stream = stream;
    target._syncReportToolbar?.(true, view);
    attachReportPush(view, stream);
    void pollReportTask(view);
    if (stopWasPending) {
      console.warn(
        '[Paper:Report] Stop was pending during start — aborting task ' + taskId,
      );
      stopPaperReport(view);
    }
  } catch (error: unknown) {
    if (!reportStartIsCurrent(
      view, generation, startPaperId, provisionalStream,
    )) return;
    console.warn('[Paper:Report] start failed:', error);
    view.stream = null;
    target._syncReportToolbar?.(false, view);
    safeLitRender(
      html`<div class="paper-error">
        ${translatePaper('paper.reportStartFailed', 'Failed: {error}', {
          error: errorText(error, 'Start failed'),
        })}<br />
        <button type="button" data-tofu-action=${retryAction} class="paper-retry-btn">
          ${translatePaper('paper.retry', 'Retry')}
        </button>
      </div>`,
      container,
    );
  }
}

export async function generatePaperReview(force = false): Promise<void> {
  await generatePaperReport(force, reportView('review'));
}

export async function generatePaperRebuttal(force = false): Promise<void> {
  const target = globals();
  if (!getPaperRebuttalInputText().trim()) {
    target.showToast?.(
      typeof target.t === 'function'
        ? target.t('paper.rebuttalNeedText')
        : 'Paste the author rebuttal first',
    );
    return;
  }
  const reviewView = reportView('review');
  if (!reviewView?.cache && !reviewView?.stream?.fullText) {
    target.showToast?.(
      typeof target.t === 'function'
        ? target.t('paper.rebuttalNeedReview')
        : 'Generate the review first',
    );
    return;
  }
  await generatePaperReport(force, reportView('rebuttal'));
}

export async function regeneratePaperReport(
  viewArg?: LooseObject | null,
): Promise<void> {
  const view = viewArg || reportView('report');
  if (!view) return;
  setReportRegenIntent(
    activePaperHash(),
    String(view.uiLang?.() || 'en'),
    view.regenIntentKey,
  );
  resetReportLocalState(view);
  view.cache = '';
  await generatePaperReport(true, view);
}

export async function regeneratePaperReview(): Promise<void> {
  await regeneratePaperReport(reportView('review'));
}

export async function regeneratePaperRebuttal(): Promise<void> {
  await regeneratePaperReport(reportView('rebuttal'));
}

export function installReportRuntime(): void {
  const target = globals();
  target._mountReportReader = mountReportReader;
  Object.defineProperty(target, '_paperRebuttalInputText', {
    configurable: true,
    get: () => getPaperRebuttalInputText(),
    set: (value: unknown) => {
      setPaperRebuttalInputText(value);
    },
  });
  target._paperReviewShowTranslation ??= false;
  target._paperReviewTranslatedText ??= '';
  target._paperReviewTranslating ??= false;
  target._setReportRegenIntent = setReportRegenIntent;
  target._getReportRegenIntent = getReportRegenIntent;
  target._clearReportRegenIntent = clearReportRegenIntent;
  target._hasReportRegenIntent = hasReportRegenIntent;
  target._activeReportLang = activeReportLanguage;
  target._activeReviewLang = activeReviewLanguage;
  target._captureReadingAnchor = captureReadingAnchor;
  target._getReportSnapshot = getReportSnapshot;
  target._loadReadingPosition = loadReadingPosition;
  target._loadOrGenerateReport = loadOrGenerateReport;
  target._generatePaperReport = generatePaperReport;
  target._generatePaperReview = generatePaperReview;
  target._generatePaperRebuttal = generatePaperRebuttal;
  target._regeneratePaperReport = regeneratePaperReport;
  target._regeneratePaperReview = regeneratePaperReview;
  target._regeneratePaperRebuttal = regeneratePaperRebuttal;
  target._onRebuttalInputChange = onRebuttalInputChange;
  target._restorePaperRebuttalInputText = restorePaperRebuttalInputText;
  target._persistReadingPosition = persistReadingPosition;
  target._persistReportLang = persistReportLanguage;
  target._rememberReportSnapshot = rememberReportSnapshot;
  target._reportSnapshotKey = reportSnapshotKey;
  target._resetReportSnapshots = resetReportSnapshots;
  target._renderReportStartPrompt = renderReportStartPrompt;
  target._restoreReadingAnchor = restoreReadingAnchor;
  target._restoreReviewReadingLang = restoreReviewReadingLanguage;
  target._setReportLang = setReportLanguage;
  target._setReviewLang = setReviewLanguage;
  target._syncReportLangToggle = syncReportLanguageToggle;
  target._syncReviewTranslateBtn = syncReviewTranslationButton;
  target._resetReportLocalState = resetReportLocalState;
  target._resetAllReportViews = resetAllReportViews;
  target._makeReportStreamState = makeReportStreamState;
  target._pollReportTask = pollReportTask;
  target._stopPaperReport = stopPaperReport;
  target._stopPaperReview = stopPaperReview;
  target._stopPaperRebuttal = stopPaperRebuttal;
  target._destroyReportRuntime = destroyReportRuntime;
}

installReportRuntime();
