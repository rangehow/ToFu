/**
 * Built-in "速读导览 (Fast-Read Guide)" rail inside Paper Mode's Overview tab.
 *
 * Works seamlessly for BOTH:
 *  - Project-bound LaTeX/PDF papers (`PaperProjectOverview` from Pillar 1):
 *    5-step interactive Reading Path, full Section Outline, Figures & Tables
 *    Gallery, Review/Citation Checklist, and inline LaTeX Source Inspector.
 *  - Standalone uploaded / arXiv library PDFs:
 *    PDF outline navigation + extracted figures gallery right beside the PDF.
 */
import { t } from '../../i18n';
import { createButton } from '../../ui';
import { featureRegistry } from '../../feature-registry';
import {
  fetchProjectPaperSourceText,
  resolvePaperAssetUrl,
  type PaperManuscriptOverview,
  type PaperProjectOverview,
  type PaperVisualAsset,
} from './project-overview-client';
import {
  closeActiveProjectSource,
  getActiveProjectManuscript,
  getActiveProjectPaper,
  openActiveProjectSource,
  refreshActiveProjectPaper,
  selectActiveProjectManuscript,
  setActiveFastReadSubTab,
  toggleFastReadStepCompleted,
  type ActiveProjectPaperState,
  type FastReadSubTab,
} from './project-bridge';
import {
  compileStatusLabel,
  localizedGuideStepTitle,
} from './project-paper-showcase';
import { getPaperPdfOutline, goToPaperDestination, goToPaperPage } from './pdf-viewer';
import type { OutlineItem } from './pdf-reader-content';

type FigureFilter = 'all' | 'figure' | 'table';

let figureFilter: FigureFilter = 'all';
let cachedOutlineUrl = '';
let cachedPdfOutline: OutlineItem[] = [];
let outlineFetchGeneration = 0;

function el<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  className: string,
  parent?: HTMLElement,
): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  node.className = className;
  parent?.append(node);
  return node;
}

function jumpToPdfPage(page: number | null | undefined): void {
  if (!page || page < 1) return;
  const shared = featureRegistry as unknown as Record<string, any>;
  shared._setPaperMobileView?.('pdf');
  goToPaperPage(page);
}

function formatCompactCount(n: number): string {
  if (n >= 1000) return `${(n / 1000).toFixed(1)}k`;
  return String(n);
}

function renderSourceInspector(
  parent: HTMLElement,
  state: ActiveProjectPaperState,
): void {
  const inspection = state.sourceInspection;
  if (!inspection) return;

  const drawer = el('section', 'pfr-source-drawer', parent);
  drawer.dataset.sourceFile = inspection.sourceFile;

  const head = el('div', 'pfr-source-head', drawer);
  const label = inspection.line
    ? `${inspection.sourceFile}:${inspection.line}`
    : inspection.sourceFile;
  el('span', 'pfr-source-file', head).textContent = label;
  head.append(
    createButton({
      label: t('paper.fastRead.closeSource'),
      size: 'sm',
      variant: 'ghost',
      onClick: () => closeActiveProjectSource(),
    }),
  );

  const codeBox = el('div', 'pfr-source-code', drawer);
  codeBox.setAttribute('role', 'region');
  codeBox.setAttribute('aria-label', label);
  const loading = el('div', 'pfr-source-line', codeBox);
  loading.textContent = t('paper.fastRead.sourceLoading');

  const projectKey = inspection.projectPath || inspection.projectId;
  const targetFile = inspection.sourceFile;
  const targetLine = inspection.line;

  void fetchProjectPaperSourceText(projectKey, targetFile).then(content => {
    if (!codeBox.isConnected) return;
    if (content == null) {
      codeBox.replaceChildren();
      const err = el('div', 'pfr-source-line', codeBox);
      err.textContent = t('paper.fastRead.sourceFailed');
      return;
    }
    const lines = content.split(/\r?\n/);
    const frag = document.createDocumentFragment();
    let highlightNode: HTMLElement | null = null;
    lines.forEach((rawLine, idx) => {
      const ln = idx + 1;
      const row = document.createElement('div');
      row.className = 'pfr-source-line';
      if (targetLine && ln === targetLine) {
        row.dataset.highlight = 'true';
        highlightNode = row;
      }
      const num = document.createElement('span');
      num.className = 'pfr-source-ln';
      num.textContent = String(ln);
      const txt = document.createElement('span');
      txt.textContent = rawLine || ' ';
      row.append(num, txt);
      frag.append(row);
    });
    codeBox.replaceChildren(frag);
    if (highlightNode && typeof (highlightNode as HTMLElement).scrollIntoView === 'function') {
      (highlightNode as HTMLElement).scrollIntoView({ block: 'center', behavior: 'auto' });
    }
  });
}

function renderProjectBanner(
  parent: HTMLElement,
  overview: PaperProjectOverview,
  ms: PaperManuscriptOverview,
  onSelectManuscript: (id: string) => void,
  onRefresh: () => void,
): void {
  const banner = el('section', 'pfr-banner', parent);
  const top = el('div', 'pfr-banner-top', banner);
  const badges = el('div', 'pfr-badges', top);
  el('span', 'pfr-project-badge', badges).textContent = `${t('paper.fastRead.projectBadge')} · ${overview.project_name}`;
  if (ms.venue_hint) {
    el('span', 'pfr-venue-pill', badges).textContent = ms.venue_hint;
  }
  const statusPill = el('span', 'pfr-status-pill', badges);
  statusPill.dataset.status = ms.compile_status;
  statusPill.textContent = compileStatusLabel(ms);
  if (ms.pdf_is_stale) {
    el('span', 'pfr-stale-pill', badges).textContent = t('paper.showcase.staleBadge');
  }

  const actions = el('div', 'pfr-banner-actions', top);
  actions.append(
    createButton({
      label: t('paper.showcase.refresh'),
      size: 'sm',
      variant: 'ghost',
      onClick: onRefresh,
    }),
  );
  if (ms.pdf_url) {
    const pdfLink = el('a', 'ui-btn ui-btn--secondary ui-btn--sm pps-cta-pdf', actions);
    pdfLink.href = resolvePaperAssetUrl(ms.pdf_url);
    pdfLink.target = '_blank';
    pdfLink.rel = 'noopener noreferrer';
    pdfLink.textContent = t('paper.showcase.openPdf');
  }

  if (overview.manuscripts.length > 1) {
    const msBar = el('div', 'pfr-ms-tabs', banner);
    msBar.setAttribute('role', 'tablist');
    for (const cand of overview.manuscripts) {
      const btn = el('button', 'pfr-ms-pill', msBar);
      btn.type = 'button';
      btn.setAttribute('role', 'tab');
      const active = cand.id === ms.id;
      btn.dataset.active = String(active);
      btn.setAttribute('aria-selected', String(active));
      btn.textContent = cand.title;
      btn.title = cand.main_tex_path || cand.title;
      btn.addEventListener('click', () => {
        if (cand.id !== ms.id) onSelectManuscript(cand.id);
      });
    }
  }

  const title = el('h1', 'paper-workbench-title', banner);
  title.textContent = ms.title;
  if (ms.authors.length) {
    el('p', 'paper-workbench-provenance', banner).textContent = ms.authors.join(', ');
  }

  const metrics = el('div', 'pfr-metrics', banner);
  const addMetric = (label: string, tone: 'neutral' | 'good' | 'warn' | 'bad' = 'neutral') => {
    const chip = el('span', 'pfr-metric', metrics);
    chip.dataset.tone = tone;
    chip.textContent = label;
  };
  if (ms.page_count > 0) addMetric(t('paper.showcase.pagesCount', { count: ms.page_count }));
  if (ms.figure_count > 0) addMetric(t('paper.showcase.figuresCount', { count: ms.figure_count }));
  if (ms.table_count > 0) addMetric(t('paper.showcase.tablesCount', { count: ms.table_count }));
  if (ms.citation_count > 0) addMetric(t('paper.showcase.citationsCount', { count: ms.citation_count }));
  if (ms.word_count > 0) addMetric(t('paper.showcase.wordsCount', { count: formatCompactCount(ms.word_count) }));
  if (ms.check_health.review_score) {
    const label = ms.check_health.review_venue
      ? `${ms.check_health.review_venue} ${ms.check_health.review_score}`
      : ms.check_health.review_score;
    addMetric(label, 'good');
  }
  if (ms.check_health.open_blocker_count > 0) {
    addMetric(t('paper.showcase.healthBlockers', { count: ms.check_health.open_blocker_count }), 'bad');
  } else if (ms.check_health.warning_count > 0) {
    addMetric(t('paper.showcase.healthWarnings', { count: ms.check_health.warning_count }), 'warn');
  } else {
    addMetric(t('paper.showcase.healthPass'), 'good');
  }

  if (ms.compile_status === 'source_only' && !ms.pdf_url) {
    const notice = el('div', 'pfr-source-only-notice', banner);
    notice.textContent = t('paper.fastRead.sourceOnlyBanner');
  }
}

function renderProjectSubTabs(
  parent: HTMLElement,
  state: ActiveProjectPaperState,
  ms: PaperManuscriptOverview,
  onRerender: () => void,
): void {
  const bar = el('div', 'pfr-subtabs', parent);
  bar.setAttribute('role', 'tablist');
  const defs: Array<{ id: FastReadSubTab; label: string; count: number }> = [
    { id: 'roadmap', label: t('paper.fastRead.subRoadmap'), count: ms.reading_guide.length },
    { id: 'outline', label: t('paper.fastRead.subOutline'), count: ms.sections.length },
    { id: 'figures', label: t('paper.fastRead.subFigures'), count: ms.figures.length },
    { id: 'checks', label: t('paper.fastRead.subChecks'), count: ms.check_health.issues.length },
  ];
  for (const def of defs) {
    const btn = el('button', 'pfr-subtab', bar);
    btn.type = 'button';
    btn.setAttribute('role', 'tab');
    btn.dataset.subtab = def.id;
    const selected = state.activeSubTab === def.id;
    btn.setAttribute('aria-selected', String(selected));
    btn.append(document.createTextNode(def.label));
    const count = el('span', 'pfr-subtab-count', btn);
    count.textContent = String(def.count);
    btn.addEventListener('click', () => {
      setActiveFastReadSubTab(def.id);
      onRerender();
    });
  }
}

function renderRoadmapView(
  parent: HTMLElement,
  state: ActiveProjectPaperState,
  ms: PaperManuscriptOverview,
  onRerender: () => void,
): void {
  const total = ms.reading_guide.length;
  const done = ms.reading_guide.filter(s => state.completedSteps.has(s.id)).length;
  const progressRow = el('div', 'pfr-progress-row', parent);
  el('span', '', progressRow).textContent = t('paper.fastRead.progress', { done, total });
  const bar = el('div', 'pfr-progress-bar', progressRow);
  const fill = el('div', 'pfr-progress-fill', bar);
  fill.style.width = `${total > 0 ? Math.round((done * 100) / total) : 0}%`;

  const list = el('ol', 'pfr-roadmap', parent);
  for (const step of ms.reading_guide) {
    const isDone = state.completedSteps.has(step.id);
    const li = el('li', 'pfr-step-card', list);
    li.dataset.stepId = step.id;
    li.dataset.status = step.status;
    li.dataset.done = String(isDone);
    if (state.highlightedStepId === step.id) li.dataset.highlighted = 'true';

    const head = el('div', 'pfr-step-head', li);
    const checkbox = document.createElement('input');
    checkbox.type = 'checkbox';
    checkbox.className = 'pfr-step-check';
    checkbox.checked = isDone;
    checkbox.setAttribute('aria-label', `${t('paper.fastRead.markStepRead')}: ${localizedGuideStepTitle(step)}`);
    checkbox.addEventListener('change', () => {
      toggleFastReadStepCompleted(step.id);
      onRerender();
    });
    head.append(checkbox);

    el('span', 'paper-workbench-number', head).textContent = String(step.step).padStart(2, '0');
    el('h3', 'pfr-step-heading', head).textContent = localizedGuideStepTitle(step);
    if (step.page_hint) {
      el('span', 'pfr-page-chip', head).textContent = t('paper.showcase.pageShort', { page: step.page_hint });
    }

    const fallbackEmpty = step.id === 'recent_iteration'
      ? t('paper.fastRead.noRecentChanges')
      : step.id === 'open_review_items'
        ? t('paper.fastRead.noIssues')
        : '';
    const summaryText = step.summary || fallbackEmpty;
    if (summaryText) {
      el('p', 'pfr-step-desc', li).textContent = summaryText;
    }

    if (step.bullets.length) {
      const ul = el('ul', 'pfr-step-bullets', li);
      for (const bullet of step.bullets.slice(0, 5)) {
        el('li', '', ul).textContent = bullet;
      }
    }

    if (step.asset_urls.length) {
      const thumbs = el('div', 'pfr-step-thumbs', li);
      for (const rawUrl of step.asset_urls) {
        const img = el('img', 'pfr-step-thumb-img', thumbs);
        img.src = resolvePaperAssetUrl(rawUrl);
        img.alt = localizedGuideStepTitle(step);
        img.loading = 'lazy';
      }
    }

    const actions = el('div', 'pfr-step-actions', li);
    if (step.page_hint && ms.pdf_url) {
      actions.append(
        createButton({
          label: t('paper.fastRead.jumpToPage', { page: step.page_hint }),
          size: 'sm',
          variant: 'secondary',
          onClick: () => jumpToPdfPage(step.page_hint),
        }),
      );
    }
    if (step.source_file && /\.(?:tex|ltx|bib|log)$/i.test(step.source_file)) {
      actions.append(
        createButton({
          label: step.line
            ? `${t('paper.fastRead.viewSource')} (${step.source_file}:${step.line})`
            : `${t('paper.fastRead.viewSource')} (${step.source_file})`,
          size: 'sm',
          variant: 'ghost',
          onClick: () => {
            openActiveProjectSource(step.source_file, step.line);
            onRerender();
          },
        }),
      );
    }
  }
}

function renderOutlineView(
  parent: HTMLElement,
  ms: PaperManuscriptOverview,
  onRerender: () => void,
): void {
  if (!ms.sections.length) {
    el('div', 'pfr-empty', parent).textContent = t('paper.fastRead.noOutline');
    return;
  }
  const list = el('ol', 'pfr-outline-list', parent);
  for (const sec of ms.sections) {
    const li = el('li', '', list);
    const btn = el('button', 'pfr-outline-btn', li);
    btn.type = 'button';
    btn.dataset.level = String(sec.level);
    btn.dataset.anchor = sec.anchor;
    const main = el('span', 'pfr-outline-main', btn);
    el('span', 'pfr-outline-title', main).textContent = `${sec.number} ${sec.title}`;
    if (sec.summary) {
      el('span', 'pfr-outline-summary', main).textContent = sec.summary;
    }
    const meta = el('span', 'pfr-outline-meta', btn);
    if (sec.word_count > 0) {
      el('span', 'pfr-metric', meta).textContent = t('paper.showcase.wordsCount', { count: formatCompactCount(sec.word_count) });
    }
    if (sec.page_hint) {
      el('span', 'pfr-page-chip', meta).textContent = t('paper.showcase.pageShort', { page: sec.page_hint });
    }
    btn.addEventListener('click', () => {
      if (sec.page_hint && ms.pdf_url) {
        jumpToPdfPage(sec.page_hint);
      } else if (sec.source_file) {
        openActiveProjectSource(sec.source_file, sec.line);
        onRerender();
      }
    });
  }
}

function renderFiguresGalleryView(
  parent: HTMLElement,
  ms: PaperManuscriptOverview,
  onRerender: () => void,
): void {
  if (!ms.figures.length) {
    el('div', 'pfr-empty', parent).textContent = t('paper.fastRead.noFigures');
    return;
  }
  const filterBar = el('div', 'pfr-filter-bar', parent);
  const filters: Array<{ id: FigureFilter; label: string }> = [
    { id: 'all', label: t('paper.fastRead.filterAll') },
    { id: 'figure', label: t('paper.fastRead.filterFigures') },
    { id: 'table', label: t('paper.fastRead.filterTables') },
  ];
  for (const item of filters) {
    const btn = el('button', 'pfr-filter-btn', filterBar);
    btn.type = 'button';
    btn.setAttribute('aria-pressed', String(figureFilter === item.id));
    btn.textContent = item.label;
    btn.addEventListener('click', () => {
      figureFilter = item.id;
      onRerender();
    });
  }

  const filtered = ms.figures.filter(f => figureFilter === 'all' || f.kind === figureFilter);
  if (!filtered.length) {
    el('div', 'pfr-empty', parent).textContent = t('paper.fastRead.noFigures');
    return;
  }

  const grid = el('div', 'pfr-gallery-grid', parent);
  for (const asset of filtered) {
    renderVisualCard(grid, asset, Boolean(ms.pdf_url), onRerender);
  }
}

function renderVisualCard(
  grid: HTMLElement,
  asset: PaperVisualAsset,
  hasPdf: boolean,
  onRerender: () => void,
): void {
  const card = el('article', 'pfr-gallery-card', grid);
  const label = asset.kind === 'table'
    ? t('paper.fastRead.tableLabel', { index: asset.index })
    : t('paper.fastRead.figureLabel', { index: asset.index });

  const mediaBtn = el('button', 'pfr-gallery-media', card);
  mediaBtn.type = 'button';
  mediaBtn.title = asset.caption || label;
  if (asset.previewable && asset.file_url) {
    const img = el('img', '', mediaBtn);
    img.src = resolvePaperAssetUrl(asset.file_url);
    img.alt = asset.caption || label;
    img.loading = 'lazy';
  } else {
    el('span', 'pfr-gallery-table-mark', mediaBtn).textContent = label;
  }
  mediaBtn.addEventListener('click', () => {
    if (asset.page_hint && hasPdf) jumpToPdfPage(asset.page_hint);
    else if (asset.source_file && /\.(?:tex|ltx)$/i.test(asset.source_file)) {
      openActiveProjectSource(asset.source_file, asset.line);
      onRerender();
    }
  });

  const body = el('div', 'pfr-gallery-body', card);
  const top = el('div', 'pfr-gallery-top', body);
  el('span', 'pfr-gallery-label', top).textContent = label;
  if (asset.page_hint) {
    el('span', 'pfr-page-chip', top).textContent = t('paper.showcase.pageShort', { page: asset.page_hint });
  }
  if (asset.caption) {
    el('p', 'pfr-gallery-caption', body).textContent = asset.caption;
  }
  const actions = el('div', 'pfr-step-actions', body);
  if (asset.page_hint && hasPdf) {
    actions.append(
      createButton({
        label: t('paper.fastRead.jumpToPage', { page: asset.page_hint }),
        size: 'sm',
        variant: 'ghost',
        onClick: () => jumpToPdfPage(asset.page_hint),
      }),
    );
  }
  if (asset.source_file && /\.(?:tex|ltx)$/i.test(asset.source_file)) {
    actions.append(
      createButton({
        label: t('paper.fastRead.viewSource'),
        size: 'sm',
        variant: 'ghost',
        onClick: () => {
          openActiveProjectSource(asset.source_file, asset.line);
          onRerender();
        },
      }),
    );
  }
}

function renderChecksView(
  parent: HTMLElement,
  ms: PaperManuscriptOverview,
  onRerender: () => void,
): void {
  const summary = el('div', 'pfr-checks-summary', parent);
  if (ms.check_health.review_score) {
    const scoreChip = el('span', 'pfr-metric', summary);
    scoreChip.dataset.tone = 'good';
    scoreChip.textContent = ms.check_health.review_venue
      ? `${ms.check_health.review_venue} · ${ms.check_health.review_score}`
      : ms.check_health.review_score;
  }
  el('span', '', summary).textContent = t('paper.fastRead.citationsHealth', {
    cited: ms.citation_count,
    bib: ms.bib_entry_count,
  });

  if (!ms.check_health.issues.length) {
    el('div', 'pfr-empty', parent).textContent = t('paper.fastRead.noIssues');
    return;
  }

  const list = el('ul', 'pfr-issue-list', parent);
  for (const issue of ms.check_health.issues) {
    const row = el('li', 'pfr-issue-row', list);
    row.dataset.severity = issue.severity;
    const textWrap = el('div', 'pfr-issue-text', row);
    el('span', 'pfr-issue-msg', textWrap).textContent = issue.message;
    const locParts = [
      issue.source,
      issue.source_file ? (issue.line ? `${issue.source_file}:${issue.line}` : issue.source_file) : '',
    ].filter(Boolean);
    if (locParts.length) {
      el('span', 'pfr-issue-loc', textWrap).textContent = locParts.join(' · ');
    }
    const actions = el('div', 'pfr-issue-actions', row);
    if (issue.page_hint && ms.pdf_url) {
      actions.append(
        createButton({
          label: t('paper.showcase.pageShort', { page: issue.page_hint }),
          size: 'sm',
          variant: 'ghost',
          onClick: () => jumpToPdfPage(issue.page_hint),
        }),
      );
    }
    if (issue.source_file && /\.(?:tex|ltx|bib|log)$/i.test(issue.source_file)) {
      actions.append(
        createButton({
          label: t('paper.fastRead.viewSource'),
          size: 'sm',
          variant: 'ghost',
          onClick: () => {
            openActiveProjectSource(issue.source_file, issue.line);
            onRerender();
          },
        }),
      );
    }
  }
}

/**
 * Render the Project-bound Fast-Read Guide rail when a project paper is active.
 * Returns `true` if a project paper was rendered, or `false` if Paper Mode is
 * showing a standalone library/arXiv PDF.
 */
export function renderProjectFastReadGuide(
  fragment: DocumentFragment,
  callbacks: {
    onRerender: () => void;
    onSwitchManuscript: (ms: PaperManuscriptOverview) => void;
    onRefreshed: (overview: PaperProjectOverview) => void;
  },
): boolean {
  const active = getActiveProjectPaper();
  const ms = getActiveProjectManuscript();
  if (!active || !ms) return false;

  const shell = el('div', 'pfr-shell');
  shell.dataset.fastReadProject = active.overview.project_id;

  renderProjectBanner(
    shell,
    active.overview,
    ms,
    id => {
      const next = selectActiveProjectManuscript(id);
      if (next) callbacks.onSwitchManuscript(next);
    },
    () => {
      void refreshActiveProjectPaper().then(fresh => {
        if (fresh && fresh.is_paper_project) callbacks.onRefreshed(fresh);
        else callbacks.onRerender();
      });
    },
  );

  renderProjectSubTabs(shell, active, ms, callbacks.onRerender);

  if (active.activeSubTab === 'roadmap') {
    renderRoadmapView(shell, active, ms, callbacks.onRerender);
  } else if (active.activeSubTab === 'outline') {
    renderOutlineView(shell, ms, callbacks.onRerender);
  } else if (active.activeSubTab === 'figures') {
    renderFiguresGalleryView(shell, ms, callbacks.onRerender);
  } else {
    renderChecksView(shell, ms, callbacks.onRerender);
  }

  renderSourceInspector(shell, active);
  fragment.append(shell);
  return true;
}

/**
 * Render interactive PDF Outline & Extracted Figures sections for standalone
 * uploaded / arXiv library PDFs so non-project papers also benefit from
 * 1-click page navigation.
 */
export function renderLibraryPdfQuickNav(
  fragment: DocumentFragment,
  onRerender: () => void,
): void {
  const shared = featureRegistry as unknown as Record<string, any>;
  const pdfUrl = String(shared._paperPdfUrl || '');
  if (pdfUrl && cachedOutlineUrl !== pdfUrl) {
    cachedOutlineUrl = pdfUrl;
    cachedPdfOutline = [];
    const token = ++outlineFetchGeneration;
    void getPaperPdfOutline().then(items => {
      if (token !== outlineFetchGeneration || cachedOutlineUrl !== pdfUrl) return;
      if (items.length) {
        cachedPdfOutline = items;
        onRerender();
      }
    });
  } else if (!pdfUrl) {
    cachedOutlineUrl = '';
    cachedPdfOutline = [];
  }

  if (cachedPdfOutline.length) {
    const section = el('section', 'paper-workbench-roadmap');
    el('h2', 'paper-workbench-section-title', section).textContent = t('paper.fastRead.subOutline');
    const list = el('ol', 'pfr-outline-list', section);
    for (const item of cachedPdfOutline.slice(0, 24)) {
      const li = el('li', '', list);
      const btn = el('button', 'pfr-outline-btn', li);
      btn.type = 'button';
      btn.dataset.level = String(Math.min(3, Math.max(1, (item.depth || 0) + 1)));
      const main = el('span', 'pfr-outline-main', btn);
      el('span', 'pfr-outline-title', main).textContent = item.title;
      btn.addEventListener('click', () => {
        const shared = featureRegistry as unknown as { _setPaperMobileView?: (view: string) => void };
        shared._setPaperMobileView?.('pdf');
        void goToPaperDestination(item.destination);
      });
    }
    fragment.append(section);
  }

  const images = Array.isArray(shared._paperImages) ? shared._paperImages : [];
  if (images.length) {
    const section = el('section', 'paper-workbench-roadmap');
    el('h2', 'paper-workbench-section-title', section).textContent = t('paper.fastRead.subFigures');
    const grid = el('div', 'pfr-gallery-grid', section);
    images.slice(0, 8).forEach((rawImg: Record<string, unknown>, idx: number) => {
      const url = typeof rawImg?.url === 'string' ? rawImg.url : '';
      const page = typeof rawImg?.page === 'number' && rawImg.page > 0 ? rawImg.page : null;
      const caption = typeof rawImg?.caption === 'string' ? rawImg.caption : '';
      if (!url) return;
      renderVisualCard(
        grid,
        {
          kind: 'figure',
          index: idx + 1,
          label: '',
          caption,
          section: '',
          asset_rel_path: null,
          file_url: url,
          previewable: true,
          source_file: '',
          line: null,
          page_hint: page,
        },
        Boolean(pdfUrl),
        onRerender,
      );
    });
    fragment.append(section);
  }
}
