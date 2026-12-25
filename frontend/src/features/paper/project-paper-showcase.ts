/**
 * Paper-Centric Project Showcase widget.
 *
 * Mounted at the top of Project Coordinator (`variant: 'coordinator'`) and
 * `#/world` office brief (`variant: 'world'`) ONLY when
 * `overview.is_paper_project === true`. Non-paper projects stay completely
 * hidden and detached (`el.hidden = true`).
 *
 * Layout contract:
 *  - In `coordinator`, defaults to a calm, single-row collapsible executive
 *    strip (~48px) aligned with its sibling `.coordinator-progress` bar so chat
 *    and composer stay unobstructed even at 1280x720. Users can switch papers,
 *    open the 5-step guide, or launch Paper Mode directly from the strip.
 *  - When expanded (and by default in `#/world`'s scrollable dossier), renders
 *    a disciplined multi-paper showcase: distinct real papers as first-class
 *    peers, grouped same-paper revisions/variants, collapsed auxiliary `.tex`
 *    files, a compact hero with Page-1 cover preview, and tabbed panels
 *    (Reading Path / Figures / Checks & Review / Papers).
 */
import '../../styles/application/03-paper-project-showcase.css';
import { ensureI18nDomains, isI18nDomainLoaded, t } from '../../i18n';
import { guideProse, mountGuideLanguage } from './guide-prose';
import { iconHtml } from '../../icons';
import { createButton, createDisclosureSummary } from '../../ui';
import {
  fetchProjectPaperOverviewResult,
  getCachedPaperProjects,
  getCachedPdfThumbnail,
  getCachedProjectPaperOverview,
  recordPaperSubmissionOverride,
  renderPdfCoverThumbnail,
  resolvePaperAssetUrl,
  type PaperManuscriptOverview,
  type PaperProjectOverview,
} from './project-overview-client';
import { manuscriptRevisionKey } from './revision-cache';
import {
  getRememberedProjectManuscript,
  openProjectInPaperMode,
  setRememberedProjectManuscript,
  subscribeProjectPaperBridge,
  type ProjectPaperHandoff,
} from './project-bridge';
import {
  classifyProjectManuscripts,
  compileStatusLabel,
  createLazyVisibilityTrigger,
  createManuscriptPicker,
  findPaperGroupForManuscript,
  formatManuscriptDisplay,
  formatPaperProse,
  formatQuietStats,
  formatShortSourceLoc,
  isInspectableSourceFile,
  localizedGuideStepTitle,
  mountVisualAssetPreview,
  normalizeCheckIssues,
  emptyChecksLabel,
  paperCheckStatus,
  presentGuideStep,
  submissionOverrideActive,
  submissionVerdictState,
  type ClassifiedProjectManuscripts,
} from './project-paper-presenter';

export { compileStatusLabel, localizedGuideStepTitle };

export type ShowcaseTab = 'guide' | 'figures' | 'checks' | 'papers';

export interface ProjectPaperShowcaseOptions {
  projectPath: string;
  variant: 'world' | 'coordinator';
  /** When supplied, the showcase attaches itself to the top of this host ONLY
   * when `overview.is_paper_project === true` (or while refreshing/reporting an
   * error for a known paper project) and detaches cleanly otherwise. */
  attachTo?: HTMLElement;
  /** Override initial expansion state (defaults to `true` in `world`, `false` in `coordinator`). */
  defaultExpanded?: boolean;
  onOpenPaperMode?: (handoff: ProjectPaperHandoff) => void;
}

export interface ProjectPaperShowcaseHandle {
  readonly el: HTMLElement;
  setProjectPath(projectPath: string): void;
  setExpanded(expanded: boolean): void;
  refresh(force?: boolean): void;
  destroy(): void;
}

const expandedByProject = new Map<string, boolean>();
const MAX_INLINE_PAPER_CARDS = 6;
const MAX_INLINE_ISSUES = 6;

function normalizePathKey(raw: string): string {
  return raw.trim().replace(/[/\\]+$/, '');
}

function isKnownPaperProject(pathKey: string): boolean {
  const list = getCachedPaperProjects();
  if (!list) return false;
  return list.some(p => normalizePathKey(p.project_path) === pathKey || p.project_id === pathKey);
}

function el<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  className: string,
  parent?: HTMLElement,
): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  if (className) node.className = className;
  parent?.append(node);
  return node;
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
  let activeTab: ShowcaseTab = 'guide';
  let papersFilter = '';
  let currentOverview: PaperProjectOverview | null = null;
  let isLoading = false;
  let loadError = false;
  let requestedGuide = false;
  let expanded = options.defaultExpanded ?? (options.variant === 'world');
  let fetchGeneration = 0;
  let fetchController: AbortController | null = null;
  let paintController: AbortController | null = null;

  const dispatchOpen = (handoff: ProjectPaperHandoff): void => {
    if (options.onOpenPaperMode) options.onOpenPaperMode(handoff);
    else openProjectInPaperMode(handoff);
  };

  const resetPaintScope = (): AbortSignal => {
    paintController?.abort();
    paintController = new AbortController();
    return paintController.signal;
  };

  const detach = (): void => {
    resetPaintScope();
    root.hidden = true;
    root.dataset.expanded = 'false';
    root.replaceChildren();
    if (options.attachTo && root.parentNode === options.attachTo) root.remove();
  };

  const attach = (): void => {
    root.hidden = false;
    if (options.attachTo && root.parentNode !== options.attachTo) {
      options.attachTo.prepend(root);
    }
  };

  const resolveActiveManuscript = (
    overview: PaperProjectOverview,
    classified: ClassifiedProjectManuscripts,
  ): PaperManuscriptOverview | null => {
    if (!overview.manuscripts.length) return null;
    if (selectedManuscriptId) {
      const explicit = overview.manuscripts.find(m => m.id === selectedManuscriptId);
      if (explicit) return explicit;
    }
    const remembered = getRememberedProjectManuscript(overview.project_id)
      || getRememberedProjectManuscript(overview.project_path);
    if (remembered) {
      const match = overview.manuscripts.find(m => m.id === remembered);
      if (match) return match;
    }
    return classified.defaultManuscript ?? overview.manuscripts[0];
  };

  const selectManuscript = (overview: PaperProjectOverview, manuscriptId: string): void => {
    if (selectedManuscriptId === manuscriptId) return;
    selectedManuscriptId = manuscriptId;
    setRememberedProjectManuscript(overview, manuscriptId);
    paint();
  };

  const setExpanded = (next: boolean): void => {
    if (expanded === next) return;
    expanded = next;
    requestedGuide = next;
    const key = normalizePathKey(currentPath);
    if (key && options.defaultExpanded === undefined) {
      expandedByProject.set(`${options.variant}::${key}`, next);
    }
    paint();
  };

  function makeToggleBtn(isOpen: boolean): HTMLButtonElement {
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = 'pps-icon-btn pps-toggle-btn';
    btn.dataset.action = 'toggle-showcase';
    btn.setAttribute('aria-expanded', String(isOpen));
    const label = isOpen ? t('paper.showcase.collapse') : t('paper.showcase.expand');
    btn.title = label;
    btn.setAttribute('aria-label', label);
    btn.innerHTML = iconHtml('chevronDown', 14);
    btn.addEventListener('click', () => setExpanded(!expanded));
    return btn;
  }

  function makeRefreshBtn(): HTMLButtonElement {
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = `pps-icon-btn pps-refresh-btn${isLoading ? ' is-spinning' : ''}`;
    btn.disabled = isLoading;
    btn.title = t('paper.showcase.refresh');
    btn.setAttribute('aria-label', t('paper.showcase.refresh'));
    btn.innerHTML = iconHtml('refresh', 14);
    btn.addEventListener('click', () => load(true));
    return btn;
  }

  function makeHealthPill(ms: PaperManuscriptOverview, showPass: boolean): HTMLElement | null {
    const status = paperCheckStatus(ms);
    if (!showPass && status.tone === 'good') return null;
    const pill = document.createElement('span');
    pill.className = 'pps-metric-pill';
    pill.dataset.tone = status.tone;
    pill.textContent = status.label;
    return pill;
  }

  function makeReadinessPill(ms: PaperManuscriptOverview): HTMLElement {
    const state = submissionVerdictState(ms);
    const pill = document.createElement('span');
    pill.className = 'pps-readiness-pill';
    pill.dataset.verdict = state.verdict;
    pill.dataset.tone = state.tone;
    pill.textContent = state.label;
    pill.title = state.label;
    if (submissionOverrideActive(ms)) {
      const badge = document.createElement('span');
      badge.className = 'pps-readiness-override';
      badge.textContent = t('paper.submission.overrideBadge');
      pill.append(badge);
    }
    return pill;
  }

  function renderErrorBanner(parent: HTMLElement): void {
    const catalogReady = isI18nDomainLoaded('paper');
    const bar = el('div', 'pps-error-bar', parent);
    bar.setAttribute('role', 'status');
    const msg = el('span', 'pps-error-text', bar);
    msg.textContent = catalogReady ? t('paper.showcase.loadError') : t('context.loadFailed');
    bar.append(
      createButton({
        label: catalogReady ? t('paper.showcase.retry') : t('boot.retry'),
        size: 'sm',
        variant: 'ghost',
        onClick: catalogReady ? () => load(true) : paint,
      }),
    );
  }

  function showError(): void {
    attach();
    root.dataset.expanded = 'false';
    root.replaceChildren();
    renderErrorBanner(root);
  }

  function renderLoadingStrip(): void {
    attach();
    root.dataset.expanded = 'false';
    root.replaceChildren();
    const strip = el('div', 'pps-strip pps-strip--skeleton', root);
    const left = el('div', 'pps-strip-left', strip);
    const glyph = el('span', 'pps-eyebrow-icon', left);
    glyph.setAttribute('aria-hidden', 'true');
    glyph.innerHTML = iconHtml('file', 14);
    el('span', 'pps-eyebrow', left).textContent = t('paper.showcase.eyebrow');
    el('span', 'pps-skeleton-bar', left).setAttribute('aria-hidden', 'true');
    const sr = el('span', 'pps-strip-meta', strip);
    sr.textContent = t('common.loading');
  }

  function renderCompactStrip(
    overview: PaperProjectOverview,
    classified: ClassifiedProjectManuscripts,
    ms: PaperManuscriptOverview,
    signal: AbortSignal,
  ): void {
    const display = formatManuscriptDisplay(ms, overview.project_name);
    const strip = el('div', 'pps-strip', root);

    const left = el('div', 'pps-strip-left', strip);
    const brandBtn = el('button', 'pps-strip-brand', left);
    brandBtn.type = 'button';
    brandBtn.title = t('paper.showcase.expand');
    brandBtn.setAttribute('aria-label', brandBtn.title);
    brandBtn.addEventListener('click', () => setExpanded(true));
    const glyph = el('span', 'pps-eyebrow-icon', brandBtn);
    glyph.setAttribute('aria-hidden', 'true');
    glyph.innerHTML = iconHtml('file', 14);
    el('span', 'pps-eyebrow', brandBtn).textContent = t('paper.showcase.eyebrow');

    if (classified.totalCount > 1) {
      left.append(
        createManuscriptPicker({
          overview,
          classified,
          activeId: ms.id,
          onSelect: id => selectManuscript(overview, id),
          signal,
          compact: true,
          showTitle: true,
        }),
      );
    } else {
      const titleBtn = el('button', 'pps-strip-title-btn', left);
      titleBtn.type = 'button';
      titleBtn.title = display.pathHint ? `${display.title} · ${display.pathHint}` : display.title;
      titleBtn.addEventListener('click', () => setExpanded(true));
      const dot = el('span', 'paper-status-dot', titleBtn);
      dot.dataset.status = ms.compile_status;
      dot.setAttribute('aria-hidden', 'true');
      guideProse(el('span', 'pps-strip-title', titleBtn), display.title, false);
    }

    if (ms.venue_hint) {
      const venue = el('span', 'pps-venue-pill', left);
      venue.textContent = venue.title = ms.venue_hint;
    }
    const meta = el('div', 'pps-strip-meta-group', left);
    if (ms.compile_status === 'compiled' && ms.page_count > 0) {
      el('span', 'pps-strip-meta', meta).textContent = t('paper.showcase.pagesCount', { count: ms.page_count });
    } else if (ms.compile_status !== 'compiled') {
      el('span', 'pps-strip-meta', meta).textContent = compileStatusLabel(ms);
    }
    if (ms.pdf_is_stale) {
      el('span', 'pps-stale-pill', meta).textContent = t('paper.showcase.staleBadge');
    }
    const health = makeHealthPill(ms, false);
    if (health) meta.append(health);
    meta.append(makeReadinessPill(ms));

    const actions = el('div', 'pps-strip-actions', strip);
    const guideBtn = createButton({
      label: t('paper.showcase.fastReadCta'),
      size: 'sm',
      variant: 'ghost',
      onClick: () => {
        activeTab = 'guide';
        setExpanded(true);
      },
    });
    guideBtn.classList.add('pps-strip-guide-btn');
    actions.append(guideBtn);

    const openBtn = createButton({
      label: t('paper.showcase.openReader'),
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
    openBtn.classList.add('pps-cta-primary');
    openBtn.dataset.action = 'open-in-paper-mode';
    actions.append(openBtn, makeToggleBtn(false));
  }

  function renderExpandedBody(
    overview: PaperProjectOverview,
    classified: ClassifiedProjectManuscripts,
    ms: PaperManuscriptOverview,
    signal: AbortSignal,
  ): void {
    const display = formatManuscriptDisplay(ms, overview.project_name);
    const activeGroup = findPaperGroupForManuscript(classified, ms.id);
    const resolvedPdf = resolvePaperAssetUrl(ms.pdf_url);
    const figureItems = ms.figures.filter(f => f.kind === 'figure');
    const issues = normalizeCheckIssues(ms.check_health.issues);
    const hasCatalog = classified.papers.length > 1
      || classified.orphanRevisions.length > 0
      || classified.auxiliary.length > 0;

    // Keep activeTab valid if switching to a manuscript without figures
    if (activeTab === 'figures' && figureItems.length === 0) activeTab = 'guide';
    if (activeTab === 'papers' && !hasCatalog) activeTab = 'guide';

    // Top bar
    const topBar = el('header', 'pps-topbar', root);
    const topLeft = el('div', 'pps-topbar-left', topBar);
    const glyph = el('span', 'pps-eyebrow-icon', topLeft);
    glyph.setAttribute('aria-hidden', 'true');
    glyph.innerHTML = iconHtml('file', 14);
    el('span', 'pps-eyebrow', topLeft).textContent = t('paper.showcase.eyebrow');
    if (classified.papers.length > 1) {
      el('span', 'pps-count-pill', topLeft).textContent = t('paper.showcase.papersCount', {
        count: classified.papers.length,
      });
    }
    const topRight = el('div', 'pps-topbar-actions', topBar);
    topRight.append(makeRefreshBtn(), makeToggleBtn(true));

    // Multi-paper selector rail (distinct real papers only — never 18 squished dots!)
    if (classified.papers.length > 1 && classified.papers.length <= MAX_INLINE_PAPER_CARDS) {
      const rail = el('div', 'pps-papers-rail', root);
      rail.setAttribute('role', 'tablist');
      rail.setAttribute('aria-label', t('paper.showcase.tabPapers'));
      for (const group of classified.papers) {
        const cand = group.primary;
        const candDisplay = formatManuscriptDisplay(cand, overview.project_name);
        const isSelected = activeGroup?.primary.id === cand.id;
        const btn = el('button', 'pps-ms-pill', rail);
        btn.type = 'button';
        btn.setAttribute('role', 'tab');
        btn.dataset.active = String(isSelected);
        btn.dataset.manuscriptId = cand.id;
        btn.setAttribute('aria-selected', String(isSelected));
        btn.title = candDisplay.pathHint ? `${candDisplay.title} — ${candDisplay.pathHint}` : candDisplay.title;

        const rowTop = el('span', 'pps-ms-pill-top', btn);
        const dot = el('span', 'paper-status-dot', rowTop);
        dot.dataset.status = cand.compile_status;
        dot.setAttribute('aria-hidden', 'true');
        el('span', 'pps-ms-pill-title', rowTop).textContent = candDisplay.title;

        const metaBits = [
          cand.venue_hint || '',
          cand.page_count > 0 ? t('paper.showcase.pagesCount', { count: cand.page_count }) : compileStatusLabel(cand),
          group.variants.length > 0 ? `+${group.variants.length}` : '',
        ].filter(Boolean);
        el('span', 'pps-ms-pill-meta', btn).textContent = metaBits.join(' · ');

        btn.addEventListener('click', () => selectManuscript(overview, cand.id));
      }
    } else if (classified.papers.length > MAX_INLINE_PAPER_CARDS) {
      const pickerRow = el('div', 'pps-picker-row', root);
      pickerRow.append(
        createManuscriptPicker({
          overview,
          classified,
          activeId: ms.id,
          onSelect: id => selectManuscript(overview, id),
          signal,
          showTitle: true,
        }),
      );
    }

    // Two-column body on wide Coordinator panes (Hero left | Tabs+Panel right)
    // so even expanded, the showcase stays ~320px tall and leaves chat visible.
    const body = el('div', 'pps-expanded-body', root);

    // Compact Hero: Page-1 thumbnail + editorial header + primary CTAs
    const hero = el('div', 'pps-hero', body);

    const coverBtn = el('button', 'pps-cover-card', hero);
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
    const coverRevision = manuscriptRevisionKey(ms);
    const cachedThumb = resolvedPdf ? getCachedPdfThumbnail(resolvedPdf, coverRevision) : null;
    if (cachedThumb) {
      const img = el('img', 'pps-cover-img', coverStage);
      img.src = cachedThumb;
      img.alt = t('paper.showcase.coverAlt');
    } else {
      const sheet = el('div', 'pps-cover-sheet', coverStage);
      el('span', 'pps-cover-sheet-badge', sheet).textContent = ms.venue_hint || (!ms.main_tex_path && ms.pdf_rel_path ? 'PDF' : t('paper.showcase.sourcePreviewBadge'));
      guideProse(el('strong', 'pps-cover-sheet-title', sheet), display.title, false);
      if (ms.authors.length) {
        el('span', 'pps-cover-sheet-authors', sheet).textContent = ms.authors.slice(0, 3).join(', ');
      }
      if (resolvedPdf && ms.compile_status !== 'error') {
        void renderPdfCoverThumbnail(resolvedPdf, 240, signal, coverRevision).then(dataUrl => {
          if (signal.aborted || !dataUrl || !coverStage.isConnected) return;
          coverStage.replaceChildren();
          const img = el('img', 'pps-cover-img', coverStage);
          img.src = dataUrl;
          img.alt = t('paper.showcase.coverAlt');
        });
      }
    }

    const heroBody = el('div', 'pps-hero-body', hero);
    const titleEl = el('h3', 'pps-title', heroBody);
    guideProse(titleEl, display.title, !display.isGenericTitle);
    titleEl.title = display.pathHint ? `${display.title} — ${display.pathHint}` : display.title;

    const subBits = el('div', 'pps-subtitle', heroBody);
    const statusPill = el('span', 'pps-status-pill', subBits);
    statusPill.dataset.status = ms.compile_status;
    statusPill.textContent = compileStatusLabel(ms);
    if (ms.venue_hint) {
      const venue = el('span', 'pps-venue-pill', subBits);
      venue.textContent = venue.title = ms.venue_hint;
    }
    if (ms.pdf_is_stale) {
      el('span', 'pps-stale-pill', subBits).textContent = t('paper.showcase.staleBadge');
    }
    subBits.append(makeReadinessPill(ms));
    if (display.pathHint) {
      el('span', 'pps-path-hint', subBits).textContent = display.pathHint;
    }

    if (ms.authors.length) {
      el('p', 'pps-authors', heroBody).textContent = ms.authors.join(', ');
    }

    // Inline version picker when this paper has sibling revisions/build copies
    if (activeGroup && activeGroup.variants.length > 0) {
      const verRow = el('label', 'pps-version-row', heroBody);
      el('span', 'pps-version-label', verRow).textContent = t('paper.showcase.versionLabel');
      const select = el('select', 'pps-version-select', verRow);
      select.setAttribute('aria-label', t('paper.showcase.versionLabel'));
      for (const variant of [activeGroup.primary, ...activeGroup.variants]) {
        const opt = document.createElement('option');
        const vd = formatManuscriptDisplay(variant, overview.project_name);
        opt.value = variant.id;
        opt.selected = variant.id === ms.id;
        opt.textContent = `${vd.variantLabel} · ${compileStatusLabel(variant)}`;
        select.append(opt);
      }
      select.addEventListener('change', () => selectManuscript(overview, select.value));
    }

    const statsLine = el('div', 'pps-vitality-line', heroBody);
    const statParts = formatQuietStats(ms);
    if (statParts.length) {
      el('span', 'pps-vitality-text', statsLine).textContent = statParts.join(' · ');
    }
    if (!ms.pdf_is_stale && ms.check_health.review_score) {
      const scorePill = el('span', 'pps-metric-pill', statsLine);
      scorePill.textContent = ms.check_health.review_venue
        ? `${ms.check_health.review_venue} ${ms.check_health.review_score}`
        : ms.check_health.review_score;
    }
    const healthPill = makeHealthPill(ms, true);
    if (healthPill) statsLine.append(healthPill);

    const actions = el('div', 'pps-actions', heroBody);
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

    // Tabbed detail body (never dumps guide + figures + 18 files + checks vertically at once)
    const tabDefs: Array<{ id: ShowcaseTab; label: string; count?: number; tone?: 'warn' | 'bad' }> = [
      { id: 'guide', label: t('paper.fastRead.subRoadmap'), count: ms.reading_guide.length || undefined },
    ];
    if (figureItems.length > 0) {
      tabDefs.push({ id: 'figures', label: t('paper.fastRead.filterFigures'), count: figureItems.length });
    }
    tabDefs.push({
      id: 'checks',
      label: t('paper.fastRead.subChecks'),
      count: issues.length > 0 ? issues.length : undefined,
      tone: ms.check_health.open_blocker_count > 0 ? 'bad' : ms.check_health.warning_count > 0 ? 'warn' : undefined,
    });
    if (hasCatalog) {
      tabDefs.push({
        id: 'papers',
        label: t('paper.showcase.tabPapers'),
        count: classified.papers.length || undefined,
      });
    }

    const detailCol = el('div', 'pps-detail-col', body);
    const tabBar = el('div', 'pps-tabs', detailCol);
    tabBar.setAttribute('role', 'tablist');
    for (const def of tabDefs) {
      const btn = el('button', 'pps-tab', tabBar);
      btn.type = 'button';
      btn.setAttribute('role', 'tab');
      btn.dataset.showcaseTab = def.id;
      btn.setAttribute('aria-selected', String(activeTab === def.id));
      btn.append(document.createTextNode(def.label));
      if (def.count !== undefined) {
        const badge = el('span', 'pps-tab-count', btn);
        if (def.tone) badge.dataset.tone = def.tone;
        badge.textContent = String(def.count);
      }
      btn.addEventListener('click', () => {
        if (activeTab === def.id) return;
        requestedGuide = true;
        activeTab = def.id;
        paint();
      });
    }

    const toolbar = el('div', 'pps-language', detailCol);
    const panel = el('div', 'pps-panel', detailCol);
    panel.setAttribute('role', 'tabpanel');

    if (activeTab === 'guide') {
      renderGuidePanel(panel, overview, ms);
    } else if (activeTab === 'figures') {
      renderFiguresPanel(panel, overview, ms, figureItems, signal);
    } else if (activeTab === 'checks') {
      renderChecksPanel(panel, overview, ms, issues);
    } else {
      renderPapersCatalogPanel(panel, overview, classified, ms);
    }
    mountGuideLanguage(body, toolbar, ms, signal, requestedGuide);
  }

  function renderGuidePanel(
    panel: HTMLElement,
    overview: PaperProjectOverview,
    ms: PaperManuscriptOverview,
  ): void {
    let list = el('ol', 'pps-guide-list pps-guide-reading', panel);
    list.setAttribute('aria-label', t('paper.showcase.guideTitle'));
    for (const step of ms.reading_guide) {
      if (step.id === 'recent_iteration') {
        el('h4', 'pps-guide-heading', panel).textContent = t('paper.fastRead.revision');
        list = el('ol', 'pps-guide-list pps-guide-revision', panel);
        list.start = step.step;
      }
      const presented = presentGuideStep(step, ms);
      const li = el('li', 'pps-guide-item', list);
      const btn = el('button', 'pps-guide-step', li);
      btn.type = 'button';
      btn.dataset.stepId = step.id;
      btn.dataset.status = step.status;

      el('span', 'pps-step-num', btn).textContent = String(step.step).padStart(2, '0');
      const body = el('span', 'pps-step-body', btn);
      el('span', 'pps-step-title', body).textContent = localizedGuideStepTitle(step);
      const snippet = presented.summary || presented.bullets[0] || '';
      if (snippet) {
        guideProse(el('span', 'pps-step-summary', body), snippet);
      }

      const check = step.id === 'open_review_items';
      if (step.status === 'empty' && !check) {
        btn.disabled = true;
        continue;
      }
      const page = ms.pdf_url && step.id !== 'recent_iteration' ? step.page_hint : null;
      const chip = el('span', 'pps-step-jump', btn);
      chip.textContent = check ? t('paper.fastRead.subChecks')
        : page ? t('paper.fastRead.jumpToPage', { page }) : t('paper.fastRead.readStep');

      btn.addEventListener('click', () => {
        const guideView = check ? 'checks' : 'roadmap';
        dispatchOpen({
          projectPath: overview.project_path,
          projectId: overview.project_id,
          manuscriptId: ms.id,
          overview,
          page,
          sectionAnchor: step.section_anchor,
          stepId: step.id,
          guideView,
          tab: 'overview',
        });
      });
    }
  }

  function renderFiguresPanel(
    panel: HTMLElement,
    overview: PaperProjectOverview,
    ms: PaperManuscriptOverview,
    figures: PaperManuscriptOverview['figures'],
    signal: AbortSignal,
  ): void {
    const strip = el('div', 'pps-figure-strip', panel);
    strip.setAttribute('role', 'group');
    strip.setAttribute('aria-label', t('paper.showcase.figureStripLabel'));
    const lazy = createLazyVisibilityTrigger(signal);
    const revision = manuscriptRevisionKey(ms);

    for (const fig of figures) {
      const label = t('paper.fastRead.figureLabel', { index: fig.index });
      const cleanCaption = formatPaperProse(fig.caption);
      const thumbBtn = el('button', 'pps-fig-thumb', strip);
      thumbBtn.type = 'button';
      thumbBtn.title = cleanCaption || label;

      const stage = el('span', 'pps-fig-thumb-stage', thumbBtn);
      mountVisualAssetPreview(stage, fig, {
        label,
        widthPx: 200,
        compact: true,
        signal,
        revision,
        imageClassName: 'pps-fig-thumb-img',
        onObserve: (node, start) => lazy.observe(node, start),
      });

      if (fig.caption) guideProse(el('span', 'pps-step-summary', thumbBtn), fig.caption);
      const foot = el('span', 'pps-fig-thumb-tag', thumbBtn);
      foot.textContent = ms.pdf_url && fig.page_hint
        ? `${label} · ${t('paper.showcase.pageShort', { page: fig.page_hint })}`
        : label;

      thumbBtn.addEventListener('click', () => {
        dispatchOpen({
          projectPath: overview.project_path,
          projectId: overview.project_id,
          manuscriptId: ms.id,
          overview,
          page: ms.pdf_url ? fig.page_hint : null,
          sourceFile: !(ms.pdf_url && fig.page_hint) && isInspectableSourceFile(fig.source_file) ? fig.source_file : undefined,
          line: ms.pdf_url && fig.page_hint ? undefined : fig.line,
          guideView: 'figures',
          tab: 'overview',
        });
      });
    }
  }

  function renderReadinessSection(
    panel: HTMLElement,
    overview: PaperProjectOverview,
    ms: PaperManuscriptOverview,
  ): void {
    const readiness = ms.submission_readiness;
    const verdictState = submissionVerdictState(ms);
    const section = el('section', 'pps-readiness', panel);
    section.dataset.verdict = verdictState.verdict;
    const head = el('div', 'pps-readiness-head', section);
    el('h5', 'pps-readiness-title', head).textContent = t('paper.submission.sectionTitle');
    head.append(makeReadinessPill(ms));
    if (!readiness) {
      el('p', 'pps-readiness-note', section).textContent = t('paper.submission.notEvaluated');
      return;
    }
    const venueBits = [
      readiness.venue || ms.venue_hint || t('paper.submission.noVenue'),
      readiness.year ? String(readiness.year) : '',
    ].filter(Boolean);
    el('span', 'pps-readiness-venue', head).textContent = venueBits.join(' · ');

    const addList = (parent: HTMLElement, title: string, items: string[] | undefined, cls: string): void => {
      const clean = (items || []).map(item => item.trim()).filter(Boolean);
      if (!clean.length) return;
      el('strong', 'pps-readiness-subhead', parent).textContent = title;
      const list = el('ul', 'pps-readiness-list', parent);
      list.classList.add(cls);
      for (const item of clean.slice(0, 8)) {
        guideProse(el('li', 'pps-readiness-item', list), item);
      }
    };
    addList(section, t('paper.submission.reasons'), readiness.reasons, 'pps-readiness-reasons');
    addList(section, t('paper.submission.blockingGaps'), readiness.blocking_gaps, 'pps-readiness-gaps');
    addList(section, t('paper.submission.nextActions'), readiness.next_actions, 'pps-readiness-actions');

    const review = readiness.simulated_review;
    if (review) {
      const box = el('div', 'pps-readiness-review', section);
      const reviewHead = el('div', 'pps-readiness-review-head', box);
      el('strong', '', reviewHead).textContent = t('paper.submission.simulatedBadge');
      if (review.overall_score) {
        el('span', 'pps-metric-pill', reviewHead).textContent =
          t('paper.submission.simulatedScore', { score: review.overall_score });
      }
      if (review.decision) {
        el('span', 'pps-metric-pill', reviewHead).textContent =
          t('paper.submission.simulatedDecision', { decision: review.decision });
      }
      if (review.summary) guideProse(el('p', 'pps-review-summary', box), review.summary);
      addList(box, t('paper.submission.weaknesses'), review.weaknesses, 'pps-readiness-weaknesses');
    }

    const override = readiness.user_override;
    if (override?.force_submit) {
      const box = el('div', 'pps-readiness-override-box', section);
      el('strong', '', box).textContent = t('paper.submission.overrideRecorded');
      el('p', '', box).textContent = t('paper.submission.overrideReason', { reason: override.reason });
      el('p', 'pps-readiness-note', box).textContent =
        t('paper.submission.verdictKept', { verdict: verdictState.label });
    }

    const ops = el('div', 'pps-readiness-ops', section);
    const errorLine = el('p', 'pps-readiness-error', section);
    errorLine.hidden = true;
    const forceActive = Boolean(override?.force_submit);
    const forceBtn = createButton({
      label: forceActive ? t('paper.submission.overrideCleared') : t('paper.submission.forceSubmit'),
      size: 'sm',
      variant: forceActive ? 'secondary' : 'ghost',
      onClick: () => {
        void (async () => {
          if (!forceActive) {
            if (typeof window.confirm === 'function' && !window.confirm(t('paper.submission.forceSubmitConfirm'))) {
              return;
            }
            const reason = typeof window.prompt === 'function'
              ? window.prompt(t('paper.submission.forceSubmitReasonPrompt'))
              : '';
            if (!reason || !reason.trim()) {
              errorLine.hidden = false;
              errorLine.textContent = t('paper.submission.forceSubmitReasonRequired');
              return;
            }
            const result = await recordPaperSubmissionOverride(overview, ms.id, true, reason.trim());
            if (!result) {
              errorLine.hidden = false;
              errorLine.textContent = t('paper.submission.forceSubmitFailed');
              return;
            }
          } else {
            const result = await recordPaperSubmissionOverride(overview, ms.id, false, '');
            if (!result) {
              errorLine.hidden = false;
              errorLine.textContent = t('paper.submission.forceSubmitFailed');
              return;
            }
          }
          load(true);
        })();
      },
    });
    forceBtn.dataset.action = 'paper-submission-override';
    ops.append(forceBtn);
  }

  function renderChecksPanel(
    panel: HTMLElement,
    overview: PaperProjectOverview,
    ms: PaperManuscriptOverview,
    issues: PaperManuscriptOverview['check_health']['issues'],
  ): void {
    renderReadinessSection(panel, overview, ms);
    if (ms.check_health.review_summary) {
      guideProse(el('p', 'pps-review-summary', panel), ms.check_health.review_summary);
    }
    if (!issues.length) {
      el('div', 'pps-empty-inline', panel).textContent = emptyChecksLabel(ms);
      return;
    }
    const list = el('ul', 'pps-issue-list', panel);
    for (const issue of issues.slice(0, MAX_INLINE_ISSUES)) {
      const li = el('li', 'pps-issue-item', list);
      const btn = el('button', 'pps-issue-btn', li);
      btn.type = 'button';
      btn.dataset.severity = issue.severity;
      const dot = el('span', 'pps-severity-dot', btn);
      dot.dataset.severity = issue.severity;
      dot.setAttribute('aria-hidden', 'true');
      guideProse(el('span', 'pps-issue-msg', btn), issue.message);
      const loc = ms.pdf_url && issue.page_hint
        ? t('paper.showcase.pageShort', { page: issue.page_hint })
        : isInspectableSourceFile(issue.source_file)
          ? formatShortSourceLoc(issue.source_file, issue.line)
          : '';
      if (loc) el('span', 'pps-step-jump', btn).textContent = loc;
      btn.addEventListener('click', () => {
        dispatchOpen({
          projectPath: overview.project_path,
          projectId: overview.project_id,
          manuscriptId: ms.id,
          overview,
          page: ms.pdf_url ? issue.page_hint : null,
          sourceFile: !(ms.pdf_url && issue.page_hint) && isInspectableSourceFile(issue.source_file) ? issue.source_file : undefined,
          line: ms.pdf_url && issue.page_hint ? undefined : issue.line,
          guideView: 'checks',
          tab: 'overview',
        });
      });
    }
    if (issues.length > MAX_INLINE_ISSUES) {
      const more = el('button', 'pps-more-link', panel);
      more.type = 'button';
      more.textContent = `${t('paper.fastRead.moreItems', { count: issues.length - MAX_INLINE_ISSUES })} · ${t('paper.showcase.openInPaperMode')}`;
      more.addEventListener('click', () => {
        dispatchOpen({
          projectPath: overview.project_path,
          projectId: overview.project_id,
          manuscriptId: ms.id,
          overview,
          guideView: 'checks',
          tab: 'overview',
        });
      });
    }
  }

  function renderPapersCatalogPanel(
    panel: HTMLElement,
    overview: PaperProjectOverview,
    classified: ClassifiedProjectManuscripts,
    activeMs: PaperManuscriptOverview,
  ): void {
    const activeGroup = findPaperGroupForManuscript(classified, activeMs.id);
    if (classified.papers.length > MAX_INLINE_PAPER_CARDS) {
      const input = el('input', 'pps-catalog-search', panel);
      input.type = 'search';
      input.placeholder = t('paper.showcase.searchPapers');
      input.value = papersFilter;
      input.addEventListener('input', () => {
        papersFilter = input.value;
        paintRows();
      });
    }
    const body = el('div', 'pps-catalog-body', panel);

    const makeRow = (cand: PaperManuscriptOverview, isSub = false, variantCount = 0): HTMLButtonElement => {
      const d = formatManuscriptDisplay(cand, overview.project_name);
      const selected = cand.id === activeMs.id;
      const btn = document.createElement('button');
      btn.type = 'button';
      btn.className = `pps-catalog-row${isSub ? ' is-sub' : ''}`;
      btn.dataset.active = String(selected);
      btn.dataset.manuscriptId = cand.id;
      const dot = el('span', 'paper-status-dot', btn);
      dot.dataset.status = cand.compile_status;
      dot.setAttribute('aria-hidden', 'true');
      const text = el('span', 'pps-catalog-text', btn);
      el('span', 'pps-catalog-title', text).textContent = isSub ? d.variantLabel : d.title;
      const meta = [
        cand.venue_hint || '',
        compileStatusLabel(cand),
        d.pathHint || '',
        variantCount > 0 ? `+${variantCount}` : '',
      ].filter(Boolean).join(' · ');
      el('span', 'pps-catalog-meta', text).textContent = meta;
      if (selected) {
        const check = el('span', 'paper-ms-option-check', btn);
        check.setAttribute('aria-hidden', 'true');
        check.innerHTML = iconHtml('check', 14);
      }
      btn.addEventListener('click', () => selectManuscript(overview, cand.id));
      return btn;
    };

    const paintRows = () => {
      body.replaceChildren();
      const q = papersFilter.trim().toLowerCase();
      const matches = (cand: PaperManuscriptOverview) => {
        if (!q) return true;
        const d = formatManuscriptDisplay(cand, overview.project_name);
        return d.title.toLowerCase().includes(q)
          || d.pathHint.toLowerCase().includes(q)
          || (cand.venue_hint || '').toLowerCase().includes(q);
      };

      const groups = classified.papers.filter(g => matches(g.primary) || g.variants.some(matches));
      if (groups.length) {
        const list = el('div', 'pps-catalog-list', body);
        for (const group of groups) {
          list.append(makeRow(group.primary, false, group.variants.length));
          const showVariants = Boolean(q) || (activeGroup?.primary.id === group.primary.id && group.variants.length > 0);
          if (showVariants) {
            for (const v of group.variants) {
              if (!q || matches(v)) list.append(makeRow(v, true));
            }
          }
        }
      }

      const orphans = classified.orphanRevisions.filter(matches);
      if (orphans.length) {
        const details = el('details', 'pps-catalog-disclosure', body);
        details.open = Boolean(q) || orphans.some(r => r.id === activeMs.id);
        details.append(createDisclosureSummary(details.ownerDocument, `${t('paper.showcase.revisions')} (${orphans.length})`));
        const list = el('div', 'pps-catalog-list', details);
        for (const rev of orphans) list.append(makeRow(rev, true));
      }

      const aux = classified.auxiliary.filter(matches);
      if (aux.length) {
        const details = el('details', 'pps-catalog-disclosure', body);
        details.open = Boolean(q) || aux.some(a => a.id === activeMs.id);
        details.append(createDisclosureSummary(details.ownerDocument, `${t('paper.showcase.otherFiles')} (${aux.length})`));
        const list = el('div', 'pps-catalog-list', details);
        for (const item of aux) list.append(makeRow(item, true));
      }

      if (!groups.length && !orphans.length && !aux.length) {
        el('div', 'pps-empty-inline', body).textContent = t('paper.fastRead.noMatches');
      }
    };
    paintRows();
  }

  function paint(): void {
    if (!alive) return;
    const key = normalizePathKey(currentPath);
    const overview = currentOverview;

    const hasPaper = overview?.is_paper_project && overview.manuscripts.length > 0;
    const showPending = (isLoading || loadError) && key && isKnownPaperProject(key);
    if (!hasPaper && !showPending) {
      detach();
      return;
    }

    // Coordinator and World can mount before Paper Mode. Even the skeleton
    // needs the lazy catalog; don't translate until this paint owns it.
    if (!isI18nDomainLoaded('paper')) {
      const signal = resetPaintScope();
      void ensureI18nDomains('paper').then(() => {
        if (!signal.aborted) paint();
      }, () => {
        if (!signal.aborted) showError();
      });
      return;
    }

    if (!hasPaper) {
      resetPaintScope();
      if (isLoading) renderLoadingStrip();
      else showError();
      return;
    }

    const classified = classifyProjectManuscripts(overview);
    const ms = resolveActiveManuscript(overview, classified);
    if (!ms) {
      detach();
      return;
    }

    const signal = resetPaintScope();
    selectedManuscriptId = ms.id;
    const display = formatManuscriptDisplay(ms, overview.project_name);

    attach();
    root.dataset.expanded = String(expanded);
    root.setAttribute('aria-label', `${t('paper.showcase.eyebrow')}: ${display.title}`);
    root.replaceChildren();

    if (loadError) renderErrorBanner(root);

    if (expanded) {
      renderExpandedBody(overview, classified, ms, signal);
    } else {
      renderCompactStrip(overview, classified, ms, signal);
    }
  }

  function cancelFetch(): void {
    fetchGeneration += 1;
    fetchController?.abort();
    fetchController = null;
  }

  function load(force = false): void {
    const targetPath = normalizePathKey(currentPath);
    cancelFetch();
    if (!alive || !targetPath) {
      currentOverview = null;
      isLoading = false;
      loadError = false;
      paint();
      return;
    }

    if (!force) {
      const cached = getCachedProjectPaperOverview(targetPath);
      if (cached) {
        currentOverview = cached;
        isLoading = false;
        loadError = false;
        paint();
        return;
      }
    }

    const controller = new AbortController();
    fetchController = controller;
    const token = fetchGeneration;
    isLoading = true;
    loadError = false;
    paint();

    void fetchProjectPaperOverviewResult(targetPath, { force, signal: controller.signal }).then(result => {
      if (!alive || token !== fetchGeneration || controller.signal.aborted) return;
      fetchController = null;
      isLoading = false;
      if (result.status === 'ok') {
        currentOverview = result.data;
        loadError = false;
      } else if (result.status === 'error') {
        loadError = true;
      }
      paint();
    }).catch(() => {
      if (!alive || token !== fetchGeneration || controller.signal.aborted) return;
      fetchController = null;
      isLoading = false;
      loadError = true;
      paint();
    });
  }

  window.addEventListener('tofu:language-change', paint);

  const unsubscribeBridge = subscribeProjectPaperBridge(() => {
    if (!alive || !currentOverview?.is_paper_project) return;
    const remembered = getRememberedProjectManuscript(currentOverview.project_id)
      || getRememberedProjectManuscript(currentOverview.project_path);
    if (remembered && remembered !== selectedManuscriptId && currentOverview.manuscripts.some(m => m.id === remembered)) {
      selectedManuscriptId = remembered;
      paint();
    }
  });

  function setProjectPath(projectPath: string): void {
    const clean = normalizePathKey(projectPath);
    if (clean === currentPath) return;
    requestedGuide = false;
    cancelFetch();
    currentPath = clean;
    selectedManuscriptId = '';
    activeTab = 'guide';
    papersFilter = '';
    loadError = false;
    isLoading = false;
    expanded = options.defaultExpanded !== undefined
      ? options.defaultExpanded
      : (clean && expandedByProject.has(`${options.variant}::${clean}`)
          ? Boolean(expandedByProject.get(`${options.variant}::${clean}`))
          : options.variant === 'world');
    currentOverview = clean ? getCachedProjectPaperOverview(clean) : null;
    paint();
    if (clean && !currentOverview) load(false);
  }

  setProjectPath(options.projectPath);

  return {
    el: root,
    setProjectPath,
    setExpanded,
    refresh: (force = true) => load(force),
    destroy() {
      alive = false;
      cancelFetch();
      resetPaintScope();
      window.removeEventListener('tofu:language-change', paint);
      unsubscribeBridge();
      root.remove();
    },
  };
}
