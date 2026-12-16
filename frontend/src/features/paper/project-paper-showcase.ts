/**
 * Visual-first Paper-Centric Project Showcase widget.
 *
 * Mounted at the top of Project views (`#/world` office panel and Project
 * Coordinator canvas) ONLY when `overview.is_paper_project === true`. Non-paper
 * projects render zero visible DOM (`el.hidden = true`).
 */
import '../../styles/application/03-paper-project-showcase.css';
import { t } from '../../i18n';
import { iconHtml } from '../../icons';
import { createButton } from '../../ui';
import {
  fetchProjectPaperOverview,
  getCachedPdfThumbnail,
  getCachedProjectPaperOverview,
  renderPdfCoverThumbnail,
  resolvePaperAssetUrl,
  type PaperManuscriptOverview,
  type PaperProjectOverview,
  type ReadingGuideStep,
} from './project-overview-client';
import { openProjectInPaperMode, type ProjectPaperHandoff } from './project-bridge';

export interface ProjectPaperShowcaseOptions {
  projectPath: string;
  variant: 'world' | 'coordinator';
  /** When supplied, the showcase attaches itself to the top of this host ONLY
   * when `overview.is_paper_project === true` and detaches cleanly otherwise so
   * non-paper projects carry zero extra DOM nodes. */
  attachTo?: HTMLElement;
  onOpenPaperMode?: (handoff: ProjectPaperHandoff) => void;
}

export interface ProjectPaperShowcaseHandle {
  readonly el: HTMLElement;
  setProjectPath(projectPath: string): void;
  refresh(force?: boolean): void;
  destroy(): void;
}

const STEP_TITLE_KEYS = {
  problem_and_claims: 'paper.fastRead.stepProblem',
  method_and_figures: 'paper.fastRead.stepMethod',
  results_and_tables: 'paper.fastRead.stepResults',
  recent_iteration: 'paper.fastRead.stepChanges',
  open_review_items: 'paper.fastRead.stepReview',
} as const;

type StepTitleKey = (typeof STEP_TITLE_KEYS)[keyof typeof STEP_TITLE_KEYS];

export function localizedGuideStepTitle(step: ReadingGuideStep): string {
  const key = STEP_TITLE_KEYS[step.id as keyof typeof STEP_TITLE_KEYS] as StepTitleKey | undefined;
  return key ? t(key) : step.title;
}

export function compileStatusLabel(ms: PaperManuscriptOverview): string {
  switch (ms.compile_status) {
    case 'compiled':
      return ms.page_count > 0
        ? t('paper.showcase.statusCompiled', { pages: ms.page_count })
        : t('paper.showcase.statusCompiledNoPages');
    case 'building':
      return t('paper.showcase.statusBuilding');
    case 'error':
      return t('paper.showcase.statusError');
    default:
      return t('paper.showcase.statusSourceOnly');
  }
}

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

function formatCompactCount(n: number): string {
  if (n >= 1000) return `${(n / 1000).toFixed(1)}k`;
  return String(n);
}

export function createProjectPaperShowcase(
  options: ProjectPaperShowcaseOptions,
): ProjectPaperShowcaseHandle {
  const root = document.createElement('section');
  root.className = `paper-project-showcase paper-project-showcase--${options.variant}`;
  root.dataset.paperShowcase = 'true';
  root.dataset.variant = options.variant;
  root.hidden = true;

  let alive = true;
  let currentPath = '';
  let selectedManuscriptId = '';
  let currentOverview: PaperProjectOverview | null = null;
  let fetchGeneration = 0;
  let controller: AbortController | null = null;

  const dispatchOpen = (handoff: ProjectPaperHandoff): void => {
    if (options.onOpenPaperMode) options.onOpenPaperMode(handoff);
    else openProjectInPaperMode(handoff);
  };

  const activeManuscript = (overview: PaperProjectOverview): PaperManuscriptOverview | null => {
    if (!overview.manuscripts.length) return null;
    return overview.manuscripts.find(m => m.id === selectedManuscriptId)
      ?? overview.manuscripts.find(m => m.id === overview.primary_manuscript_id)
      ?? overview.manuscripts[0];
  };

  function paint(): void {
    if (!alive) return;
    const overview = currentOverview;
    if (!overview || !overview.is_paper_project || !overview.manuscripts.length) {
      root.hidden = true;
      root.replaceChildren();
      if (options.attachTo && root.parentNode === options.attachTo) root.remove();
      return;
    }

    const ms = activeManuscript(overview);
    if (!ms) {
      root.hidden = true;
      root.replaceChildren();
      if (options.attachTo && root.parentNode === options.attachTo) root.remove();
      return;
    }

    selectedManuscriptId = ms.id;
    root.hidden = false;
    if (options.attachTo && root.parentNode !== options.attachTo) {
      options.attachTo.prepend(root);
    }
    root.setAttribute('aria-label', `${t('paper.showcase.eyebrow')}: ${ms.title}`);
    root.replaceChildren();

    // Top bar: eyebrow + multi-manuscript switcher + refresh button
    const topBar = el('header', 'pps-topbar', root);
    const topLeft = el('div', 'pps-topbar-left', topBar);
    const eyebrow = el('span', 'pps-eyebrow', topLeft);
    eyebrow.textContent = t('paper.showcase.eyebrow');
    if (ms.venue_hint) {
      const venue = el('span', 'pps-venue-pill', topLeft);
      venue.textContent = ms.venue_hint;
    }

    if (overview.manuscripts.length > 1) {
      const switcher = el('div', 'pps-manuscript-switcher', topLeft);
      switcher.setAttribute('role', 'tablist');
      for (const cand of overview.manuscripts) {
        const btn = el('button', 'pps-ms-pill', switcher);
        btn.type = 'button';
        btn.setAttribute('role', 'tab');
        const active = cand.id === ms.id;
        btn.dataset.active = String(active);
        btn.setAttribute('aria-selected', String(active));
        btn.textContent = cand.title;
        btn.title = cand.main_tex_path || cand.title;
        btn.addEventListener('click', () => {
          if (selectedManuscriptId === cand.id) return;
          selectedManuscriptId = cand.id;
          paint();
        });
      }
    }

    const refreshBtn = el('button', 'pps-refresh-btn', topBar);
    refreshBtn.type = 'button';
    refreshBtn.title = t('paper.showcase.refresh');
    refreshBtn.setAttribute('aria-label', t('paper.showcase.refresh'));
    refreshBtn.innerHTML = iconHtml('refresh');
    refreshBtn.addEventListener('click', () => load(true));

    // Main visual-first 2-column grid
    const grid = el('div', 'pps-grid', root);

    // ── Left: Live Page-1 visual cover + status pill + quick figure strip ──
    const visualCol = el('div', 'pps-visual-col', grid);
    const coverBtn = el('button', 'pps-cover-card', visualCol);
    coverBtn.type = 'button';
    coverBtn.dataset.status = ms.compile_status;
    coverBtn.title = t('paper.showcase.openInPaperMode');
    coverBtn.addEventListener('click', () => {
      dispatchOpen({
        projectPath: overview.project_path,
        projectId: overview.project_id,
        manuscriptId: ms.id,
        overview,
        page: ms.page_count > 0 ? 1 : null,
        tab: 'overview',
      });
    });

    const coverStage = el('div', 'pps-cover-stage', coverBtn);
    const resolvedPdf = resolvePaperAssetUrl(ms.pdf_url);
    const cachedThumb = resolvedPdf ? getCachedPdfThumbnail(resolvedPdf) : null;

    if (cachedThumb) {
      const img = el('img', 'pps-cover-img', coverStage);
      img.src = cachedThumb;
      img.alt = t('paper.showcase.coverAlt');
    } else {
      // Stylized paper page-1 preview while pdf.js renders (or for source-only manuscripts)
      const sheet = el('div', 'pps-cover-sheet', coverStage);
      el('span', 'pps-cover-sheet-badge', sheet).textContent = ms.venue_hint || t('paper.showcase.sourcePreviewBadge');
      el('strong', 'pps-cover-sheet-title', sheet).textContent = ms.title;
      if (ms.authors.length) {
        el('span', 'pps-cover-sheet-authors', sheet).textContent = ms.authors.slice(0, 3).join(', ');
      }
      if (ms.abstract_text) {
        el('p', 'pps-cover-sheet-abstract', sheet).textContent = ms.abstract_text.slice(0, 190);
      }
      if (resolvedPdf && ms.compile_status !== 'error') {
        const token = fetchGeneration;
        void renderPdfCoverThumbnail(resolvedPdf, 240).then(dataUrl => {
          if (!alive || token !== fetchGeneration || !dataUrl || !coverStage.isConnected) return;
          coverStage.replaceChildren();
          const img = el('img', 'pps-cover-img', coverStage);
          img.src = dataUrl;
          img.alt = t('paper.showcase.coverAlt');
        });
      }
    }

    const statusBar = el('div', 'pps-cover-status-bar', coverBtn);
    const statusPill = el('span', 'pps-status-pill', statusBar);
    statusPill.dataset.status = ms.compile_status;
    statusPill.textContent = compileStatusLabel(ms);
    if (ms.pdf_is_stale) {
      const stalePill = el('span', 'pps-stale-pill', statusBar);
      stalePill.textContent = t('paper.showcase.staleBadge');
    }

    // Quick figure strip (clickable thumbnails jumping directly to that figure's page!)
    const stripFigures = ms.figures.filter(f => f.kind === 'figure').slice(0, 4);
    if (stripFigures.length) {
      const strip = el('div', 'pps-figure-strip', visualCol);
      strip.setAttribute('role', 'group');
      strip.setAttribute('aria-label', t('paper.showcase.figureStripLabel'));
      for (const fig of stripFigures) {
        const thumbBtn = el('button', 'pps-fig-thumb', strip);
        thumbBtn.type = 'button';
        thumbBtn.title = fig.caption || t('paper.fastRead.figureLabel', { index: fig.index });
        if (fig.previewable && fig.file_url) {
          const img = el('img', 'pps-fig-thumb-img', thumbBtn);
          img.src = resolvePaperAssetUrl(fig.file_url);
          img.alt = fig.caption || t('paper.fastRead.figureLabel', { index: fig.index });
          img.loading = 'lazy';
        } else {
          el('span', 'pps-fig-thumb-fallback', thumbBtn).textContent = `F${fig.index}`;
        }
        el('span', 'pps-fig-thumb-tag', thumbBtn).textContent = fig.page_hint
          ? `F${fig.index} · P.${fig.page_hint}`
          : `F${fig.index}`;
        thumbBtn.addEventListener('click', () => {
          dispatchOpen({
            projectPath: overview.project_path,
            projectId: overview.project_id,
            manuscriptId: ms.id,
            overview,
            page: fig.page_hint,
            sourceFile: fig.source_file,
            line: fig.line,
            guideView: 'figures',
            tab: 'overview',
          });
        });
      }
    }

    // ── Right: Vitality header + 5-Step Fastest Path to Read + Primary CTAs ──
    const infoCol = el('div', 'pps-info-col', grid);

    const headBlock = el('div', 'pps-vitality-head', infoCol);
    const titleEl = el('h3', 'pps-title', headBlock);
    titleEl.textContent = ms.title;
    titleEl.title = ms.title;
    if (ms.authors.length) {
      const authorsEl = el('p', 'pps-authors', headBlock);
      authorsEl.textContent = ms.authors.join(', ');
    }

    const pills = el('div', 'pps-vitality-pills', headBlock);
    const addPill = (text: string, tone: 'neutral' | 'good' | 'warn' | 'bad' = 'neutral') => {
      const pill = el('span', 'pps-metric-pill', pills);
      pill.dataset.tone = tone;
      pill.textContent = text;
    };
    if (ms.page_count > 0) addPill(t('paper.showcase.pagesCount', { count: ms.page_count }));
    if (ms.figure_count > 0) addPill(t('paper.showcase.figuresCount', { count: ms.figure_count }));
    if (ms.table_count > 0) addPill(t('paper.showcase.tablesCount', { count: ms.table_count }));
    if (ms.citation_count > 0) addPill(t('paper.showcase.citationsCount', { count: ms.citation_count }));
    if (ms.word_count > 0) addPill(t('paper.showcase.wordsCount', { count: formatCompactCount(ms.word_count) }));

    if (ms.check_health.review_score) {
      const scoreText = ms.check_health.review_venue
        ? `${ms.check_health.review_venue} ${ms.check_health.review_score}`
        : ms.check_health.review_score;
      addPill(scoreText, 'good');
    }
    if (ms.check_health.open_blocker_count > 0) {
      addPill(t('paper.showcase.healthBlockers', { count: ms.check_health.open_blocker_count }), 'bad');
    } else if (ms.check_health.warning_count > 0) {
      addPill(t('paper.showcase.healthWarnings', { count: ms.check_health.warning_count }), 'warn');
    } else {
      addPill(t('paper.showcase.healthPass'), 'good');
    }

    // 5-Step "Fastest Path to Read" interactive cards
    const guideBox = el('div', 'pps-guide', infoCol);
    el('div', 'pps-guide-heading', guideBox).textContent = t('paper.showcase.guideTitle');
    const stepList = el('ol', 'pps-guide-list', guideBox);
    for (const step of ms.reading_guide) {
      const li = el('li', 'pps-guide-item', stepList);
      const stepBtn = el('button', 'pps-guide-step', li);
      stepBtn.type = 'button';
      stepBtn.dataset.stepId = step.id;
      stepBtn.dataset.status = step.status;

      const num = el('span', 'pps-step-num', stepBtn);
      num.textContent = String(step.step).padStart(2, '0');

      const stepBody = el('span', 'pps-step-body', stepBtn);
      const stepTop = el('span', 'pps-step-top', stepBody);
      el('span', 'pps-step-title', stepTop).textContent = localizedGuideStepTitle(step);
      if (step.page_hint) {
        const pageChip = el('span', 'pps-step-jump', stepTop);
        pageChip.textContent = t('paper.showcase.pageShort', { page: step.page_hint });
      } else if (step.source_file) {
        const srcChip = el('span', 'pps-step-jump', stepTop);
        srcChip.textContent = step.line ? `${step.source_file}:${step.line}` : step.source_file;
      }

      const snippet = step.summary || step.bullets[0] || '';
      if (snippet) {
        el('span', 'pps-step-summary', stepBody).textContent = snippet;
      }

      stepBtn.addEventListener('click', () => {
        const guideView = step.id === 'open_review_items' ? 'checks' : 'roadmap';
        dispatchOpen({
          projectPath: overview.project_path,
          projectId: overview.project_id,
          manuscriptId: ms.id,
          overview,
          page: step.page_hint,
          sectionAnchor: step.section_anchor,
          sourceFile: step.source_file || undefined,
          line: step.line,
          stepId: step.id,
          guideView,
          tab: 'overview',
        });
      });
    }

    // Primary & secondary CTAs
    const actions = el('div', 'pps-actions', infoCol);
    const primaryCta = createButton({
      label: t('paper.showcase.openInPaperMode'),
      size: 'sm',
      variant: 'primary',
      onClick: () => {
        dispatchOpen({
          projectPath: overview.project_path,
          projectId: overview.project_id,
          manuscriptId: ms.id,
          overview,
          page: ms.page_count > 0 ? 1 : null,
          tab: 'overview',
        });
      },
    });
    primaryCta.classList.add('pps-cta-primary');
    primaryCta.dataset.action = 'open-in-paper-mode';
    actions.append(primaryCta);

    if (resolvedPdf) {
      const pdfLink = el('a', 'ui-btn ui-btn--secondary ui-btn--sm pps-cta-pdf', actions);
      pdfLink.href = resolvedPdf;
      pdfLink.target = '_blank';
      pdfLink.rel = 'noopener noreferrer';
      pdfLink.textContent = t('paper.showcase.openPdf');
      pdfLink.dataset.action = 'open-paper-pdf';
    }
  }

  function load(force = false): void {
    const targetPath = currentPath.trim();
    if (!alive || !targetPath) {
      currentOverview = null;
      paint();
      return;
    }

    if (!force) {
      const cached = getCachedProjectPaperOverview(targetPath);
      if (cached) {
        currentOverview = cached;
        paint();
        return;
      }
    }

    controller?.abort();
    controller = new AbortController();
    const token = ++fetchGeneration;
    void fetchProjectPaperOverview(targetPath, { force, signal: controller.signal }).then(ov => {
      if (!alive || token !== fetchGeneration) return;
      currentOverview = ov;
      paint();
    });
  }

  const onLanguageChange = () => {
    if (alive && currentOverview?.is_paper_project) paint();
  };
  window.addEventListener('tofu:language-change', onLanguageChange);

  function setProjectPath(projectPath: string): void {
    const clean = projectPath.trim();
    if (clean === currentPath) return;
    currentPath = clean;
    selectedManuscriptId = '';
    currentOverview = clean ? getCachedProjectPaperOverview(clean) : null;
    paint();
    if (clean) load(false);
  }

  setProjectPath(options.projectPath);

  return {
    el: root,
    setProjectPath,
    refresh: (force = true) => load(force),
    destroy() {
      alive = false;
      fetchGeneration++;
      controller?.abort();
      controller = null;
      window.removeEventListener('tofu:language-change', onLanguageChange);
      root.remove();
    },
  };
}
