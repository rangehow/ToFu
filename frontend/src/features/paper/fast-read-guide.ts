/**
 * Built-in "速读导览 (Fast-Read Guide)" rail inside Paper Mode's Overview tab.
 *
 * Works seamlessly for BOTH:
 *  - Project-bound LaTeX/PDF papers (`PaperProjectOverview`):
 *    Unified multi-paper picker (real papers, grouped revisions, collapsed
 *    auxiliary `.tex`), 5-step interactive Reading Path, searchable Section
 *    Outline, split Figures Gallery (lazy PDF/raster thumbnails) & compact
 *    Tables Index, deduplicated Review/Checks panel, and abort-safe inline
 *    LaTeX Source Inspector.
 *  - Standalone uploaded / arXiv library PDFs:
 *    PDF outline navigation + extracted figures gallery right beside the PDF.
 */
import { t } from '../../i18n';
import { guideProse, mountGuideLanguage } from './guide-prose';
import { iconHtml } from '../../icons';
import { createButton, createDisclosureSummary } from '../../ui';
import { featureRegistry } from '../../feature-registry';
import {
  fetchProjectPaperSourceText,
  resolvePaperAssetUrl,
  type PaperManuscriptOverview,
  type PaperProjectOverview,
  type PaperVisualAsset,
  type ReviewAxis,
} from './project-overview-client';
import { manuscriptRevisionKey } from './revision-cache';
import {
  closeActiveProjectSource,
  getActiveProjectManuscript,
  getActiveProjectPaper,
  openActiveProjectSource,
  pinnedReviews,
  refreshActiveProjectPaper,
  selectActiveProjectManuscript,
  setActiveFastReadSubTab,
  toggleFastReadStepCompleted,
  type ActiveProjectPaperState,
  type FastReadSubTab,
} from './project-bridge';
import {
  classifyProjectManuscripts,
  compileStatusLabel,
  createLazyVisibilityTrigger,
  createManuscriptPicker,
  findPaperGroupForManuscript,
  formatCompactCount,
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
} from './project-paper-presenter';
import { getPaperPdfOutline, goToPaperDestination, goToPaperPage } from './pdf-viewer';
import type { OutlineItem } from './pdf-reader-content';

type FigureFilter = 'all' | 'figure' | 'table';

let figureFilter: FigureFilter = 'all';
let outlineQuery = '';
let displayedManuscript = '';
let cachedOutlineUrl = '';
let cachedPdfOutline: OutlineItem[] = [];
let outlineFetchGeneration = 0;
let renderController: AbortController | null = null;
let refreshing = false;

/** Dispose active observers, picker listeners, and in-flight source fetches. */
export function disposeProjectFastReadGuide(): void {
  renderController?.abort();
  renderController = null;
}

function nextRenderSignal(): AbortSignal {
  disposeProjectFastReadGuide();
  renderController = new AbortController();
  return renderController.signal;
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

function jumpToPdfPage(page: number | null | undefined): void {
  if (!page || page < 1) return;
  const shared = featureRegistry as unknown as Record<string, any>;
  shared._setPaperMobileView?.('pdf');
  goToPaperPage(page);
}

interface GuideLocation {
  source_file: string;
  line: number | null;
  page_hint?: number | null;
}

function locationActions(
  parent: HTMLElement, loc: GuideLocation, hasPdf: boolean, compact = false,
): HTMLButtonElement | null {
  const actions = el('div', compact ? 'pfr-issue-actions' : 'pfr-step-actions', parent);
  const page = hasPdf && loc.page_hint;
  if (page && page > 0) {
    actions.append(createButton({
      label: t('paper.fastRead.jumpToPage', { page }), size: 'sm',
      variant: compact ? 'ghost' : 'secondary', onClick: () => jumpToPdfPage(page),
    }));
  }
  if (!isInspectableSourceFile(loc.source_file)) {
    if (!actions.childElementCount) actions.remove();
    return null;
  }
  const label = formatShortSourceLoc(loc.source_file, loc.line);
  const button = createButton({
    label: t('paper.fastRead.viewSource') + ' · ' + label, wrap: true,
    size: 'sm', variant: 'ghost', title: loc.line ? loc.source_file + ':' + loc.line : loc.source_file,
  });
  button.dataset.sourceFile = loc.source_file;
  if (loc.line) button.dataset.line = String(loc.line);
  button.setAttribute('aria-expanded', 'false');
  actions.append(button);
  return button;
}

/** One source disclosure, attached to its exact trigger. Opening or closing
 * leaves the guide, filters, reading position and translation request intact. */
function mountSourceInspector(shell: HTMLElement, state: ActiveProjectPaperState, signal: AbortSignal): void {
  let owner: HTMLButtonElement | undefined;
  let drawer: HTMLElement | undefined;
  let request: AbortController | undefined;
  let scrollFrame: number | null = null;
  const dismiss = (restoreFocus: boolean) => {
    request?.abort();
    if (scrollFrame !== null) {
      if (typeof cancelAnimationFrame === 'function') cancelAnimationFrame(scrollFrame);
      scrollFrame = null;
    }
    drawer?.remove();
    owner?.setAttribute('aria-expanded', 'false');
    if (restoreFocus) owner?.focus();
    owner = undefined;
  };
  signal.addEventListener('abort', () => dismiss(false), { once: true });
  const close = () => {
    closeActiveProjectSource();
    dismiss(true);
  };
  const show = (trigger?: HTMLButtonElement) => {
    const inspection = state.sourceInspection;
    if (!inspection || signal.aborted) return;
    dismiss(false);
    owner = trigger;
    owner?.setAttribute('aria-expanded', 'true');
    request = new AbortController();
    const current = request.signal;
    const { sourceFile, line } = inspection;
    const label = line ? sourceFile + ':' + line : sourceFile;
    const panel = el('section', 'pfr-source-drawer');
    drawer = panel;
    const actions = trigger?.parentElement;
    if (actions) actions.after(panel);
    else shell.querySelector('.pfr-subtabs')?.after(panel);
    panel.dataset.sourceFile = sourceFile;
    panel.setAttribute('aria-label', label);
    const head = el('div', 'pfr-source-head', panel);
    el('span', 'pfr-source-file', head).textContent = label;
    const cancel = createButton({ label: t('paper.fastRead.closeSource'), size: 'sm', variant: 'ghost', onClick: close });
    head.append(cancel);
    panel.addEventListener('keydown', event => {
      if (event.key === 'Escape') { event.stopPropagation(); close(); }
    });
    const box = el('div', 'pfr-source-code', panel);
    box.tabIndex = 0;
    box.setAttribute('role', 'region');
    box.setAttribute('aria-label', label);
    const notice = el('div', 'pfr-source-notice', box);
    notice.setAttribute('role', 'status');
    notice.textContent = t('paper.fastRead.sourceLoading');
    let scrolledPanel = false;
    queueMicrotask(() => {
      if (current.aborted || !panel.isConnected) return;
      cancel.focus({ preventScroll: true });
      if (typeof panel.scrollIntoView === 'function') {
        panel.scrollIntoView({ block: 'nearest' });
        scrolledPanel = true;
      }
    });
    void fetchProjectPaperSourceText(inspection.projectPath || inspection.projectId, sourceFile, current).then(content => {
      if (current.aborted || !box.isConnected) return;
      if (content == null) {
        notice.textContent = t('paper.fastRead.sourceFailed');
        notice.append(createButton({ label: t('paper.retry'), size: 'sm', onClick: () => show(trigger) }));
        return;
      }
      const lines = content.split(/\r?\n/);
      if (lines.at(-1) === '') lines.pop();
      if (line && line > lines.length) notice.textContent = t('paper.fastRead.lineMissing', { line });
      else notice.remove();
      let selected: HTMLElement | null = null;
      const frag = document.createDocumentFragment();
      for (const [index, raw] of lines.entries()) {
        const item = el('div', 'pfr-source-line');
        if (line === index + 1) {
          item.dataset.highlight = 'true';
          selected = item;
        }
        el('span', 'pfr-source-ln', item).textContent = String(index + 1);
        el('span', '', item).textContent = raw || ' ';
        frag.append(item);
      }
      box.append(frag);
      const needsPanelScroll = () => !scrolledPanel
        && panel.contains(document.activeElement)
        && typeof panel.scrollIntoView === 'function';
      const scrollToHighlight = () => {
        if (current.aborted || !box.isConnected) return;
        scrollFrame = null;
        if (selected) {
          box.scrollTop = selected.offsetTop - (box.clientHeight - selected.offsetHeight) / 2;
        }
        if (needsPanelScroll()) {
          panel.scrollIntoView({ block: 'nearest' });
          scrolledPanel = true;
        }
      };
      if (selected || needsPanelScroll()) {
        if (typeof requestAnimationFrame === 'function') {
          scrollFrame = requestAnimationFrame(scrollToHighlight);
        } else {
          scrollToHighlight();
        }
      }
    }).catch(() => {
      if (current.aborted || !box.isConnected) return;
      notice.textContent = t('paper.fastRead.sourceFailed');
      notice.append(createButton({ label: t('paper.retry'), size: 'sm', onClick: () => show(trigger) }));
    });
  };
  const buttons = [...shell.querySelectorAll<HTMLButtonElement>('button[data-source-file]')];
  for (const button of buttons) {
    button.addEventListener('click', () => {
      if (signal.aborted) return;
      if (button === owner) { close(); return; }
      openActiveProjectSource(button.dataset.sourceFile!, Number(button.dataset.line) || null);
      show(button);
    });
  }
  const inspection = state.sourceInspection;
  if (inspection) show(buttons.find(button => button.dataset.sourceFile === inspection.sourceFile
    && (Number(button.dataset.line) || null) === inspection.line));
}

function renderProjectBanner(
  parent: HTMLElement,
  overview: PaperProjectOverview,
  ms: PaperManuscriptOverview,
  signal: AbortSignal,
  onSelectManuscript: (id: string) => void,
  onRefresh: () => void,
): void {
  const classified = classifyProjectManuscripts(overview);
  const display = formatManuscriptDisplay(ms, overview.project_name);
  const activeGroup = findPaperGroupForManuscript(classified, ms.id);

  const banner = el('section', 'pfr-banner', parent);
  const top = el('div', 'pfr-banner-top', banner);
  const badges = el('div', 'pfr-badges', top);
  el('span', 'pfr-project-badge', badges).textContent = `${t('paper.fastRead.projectBadge')} · ${overview.project_name}`;

  if (classified.totalCount > 1) {
    badges.append(
      createManuscriptPicker({
        overview,
        classified,
        activeId: ms.id,
        onSelect: onSelectManuscript,
        signal,
        compact: true,
        showTitle: false,
      }),
    );
  }

  const actions = el('div', 'pfr-banner-actions', top);
  const refreshBtn = el('button', `pfr-icon-btn${refreshing ? ' is-spinning' : ''}`, actions);
  refreshBtn.type = 'button';
  refreshBtn.disabled = refreshing;
  refreshBtn.title = t('paper.showcase.refresh');
  refreshBtn.setAttribute('aria-label', t('paper.showcase.refresh'));
  refreshBtn.innerHTML = iconHtml('refresh', 14);
  refreshBtn.addEventListener('click', onRefresh);

  if (ms.pdf_url) {
    const pdfLink = el('a', 'ui-btn ui-btn--secondary ui-btn--sm pps-cta-pdf', actions);
    pdfLink.href = resolvePaperAssetUrl(ms.pdf_url);
    pdfLink.target = '_blank';
    pdfLink.rel = 'noopener noreferrer';
    pdfLink.textContent = t('paper.showcase.openPdf');
  }

  const title = el('h1', 'pfr-title', banner);
  guideProse(title, display.title, !display.isGenericTitle);
  title.title = display.pathHint ? `${display.title} — ${display.pathHint}` : display.title;

  const provParts = el('div', 'pfr-provenance', banner);
  if (display.pathHint) {
    el('span', 'pfr-path-hint', provParts).textContent = display.pathHint;
  }
  if (ms.authors.length) {
    el('span', 'pfr-authors', provParts).textContent = ms.authors.join(', ');
  }
  if (!provParts.childElementCount) provParts.remove();

  // Inline revision/variant selector when this paper has sibling build copies
  if (activeGroup && activeGroup.variants.length > 0) {
    const verRow = el('label', 'pfr-version-row', banner);
    el('span', 'pfr-version-label', verRow).textContent = t('paper.showcase.versionLabel');
    const select = el('select', 'pfr-version-select', verRow);
    select.setAttribute('aria-label', t('paper.showcase.versionLabel'));
    for (const variant of [activeGroup.primary, ...activeGroup.variants]) {
      const opt = document.createElement('option');
      const vd = formatManuscriptDisplay(variant, overview.project_name);
      opt.value = variant.id;
      opt.selected = variant.id === ms.id;
      opt.textContent = `${vd.variantLabel} · ${compileStatusLabel(variant)}`;
      select.append(opt);
    }
    select.addEventListener('change', () => onSelectManuscript(select.value));
  }

  // Calm single status & stats line (semantic pills only for status/venue/health)
  const metrics = el('div', 'pfr-metrics', banner);
  const statusPill = el('span', 'pfr-status-pill', metrics);
  statusPill.dataset.status = ms.compile_status;
  statusPill.textContent = compileStatusLabel(ms);
  if (ms.venue_hint) {
    el('span', 'pfr-venue-pill', metrics).textContent = ms.venue_hint;
  }
  if (ms.pdf_is_stale) {
    el('span', 'pfr-stale-pill', metrics).textContent = t('paper.showcase.staleBadge');
  }
  if (!ms.pdf_is_stale && !ms.check_health.simulated_review && ms.check_health.review_score) {
    const chip = el('span', 'pfr-metric', metrics);
    chip.textContent = ms.check_health.review_venue
      ? `${ms.check_health.review_venue} ${ms.check_health.review_score}`
      : ms.check_health.review_score;
  }
  const health = paperCheckStatus(ms);
  const healthChip = el('span', 'pfr-metric', metrics);
  healthChip.dataset.tone = health.tone;
  healthChip.textContent = health.label;
  const quiet = formatQuietStats(ms);
  if (quiet.length) {
    el('span', 'pfr-stats-text', metrics).textContent = quiet.join(' · ');
  }

  if (ms.compile_status === 'source_only' && !ms.pdf_url) {
    el('div', 'pfr-source-only-notice', banner).textContent = t('paper.fastRead.sourceOnlyBanner');
  }
}

function renderAssessment(
  shell: HTMLElement, project: string, ms: PaperManuscriptOverview, rerender: () => void,
): void {
  const panel = el('section', 'pfr-assessment', shell);
  const top = el('div', 'pfr-assessment-row', panel);
  const hash = !ms.pdf_is_stale && ms.check_health.paper_hash;
  const review = hash ? ms.check_health.simulated_review : undefined;
  const venue = review?.venue || ms.venue_hint;
  const heading = el('strong', 'pfr-assessment-heading', top);
  heading.textContent = [venue, review ? t('paper.assess.simulated') : t('paper.assess.pending')].filter(Boolean).join(' · ');
  if (!hash) {
    el('span', 'pfr-assessment-note', panel).textContent = t('paper.assess.rebuild');
    return;
  }
  const open = createButton({
    label: review ? t('paper.tabReview') : t('paper.assess.start'), size: 'sm', variant: 'secondary',
    onClick: () => {
      const target = featureRegistry as { _switchPaperTab?: (tab: string) => void };
      target._switchPaperTab?.('review');
    },
  });
  top.append(open);
  if (!review) {
    el('span', 'pfr-assessment-note', panel).textContent = t('paper.assess.source');
    return;
  }
  const labels: Record<ReviewAxis, string> = {
    oa: 'OA', soundness: t('paper.assess.soundness'), excitement: t('paper.assess.excitement'),
    novelty: t('paper.assess.novelty'), reproducibility: t('paper.assess.reproducibility'),
    confidence: t('paper.assess.confidence'),
  };
  const key = JSON.stringify([project, ms.main_tex_path || ms.pdf_rel_path || ms.id, review.venue]);
  const baseline = pinnedReviews.get(key);
  const current: Record<string, number> = {};
  const grid = el('div', 'pfr-assessment-grid', panel);
  const detail = el('details', 'pfr-assessment-detail', panel);
  detail.append(createDisclosureSummary(detail.ownerDocument, t('paper.assess.reason')));
  for (const axis of Object.keys(labels) as ReviewAxis[]) {
    const row = review.axes[axis];
    if (!row) continue;
    current[axis] = row.score;
    const cell = el('div', 'pfr-assessment-cell', grid);
    el('span', '', cell).textContent = labels[axis];
    el('strong', '', cell).textContent = row.score + ' / 5';
    if (baseline && baseline.hash !== hash && axis in baseline.scores) {
      const delta = row.score - baseline.scores[axis];
      el('small', '', cell).textContent = (delta > 0 ? '+' : '') + delta;
    }
    if (row.reason) {
      const line = el('p', '', detail);
      el('strong', '', line).textContent = labels[axis] + ' · ';
      guideProse(el('span', '', line), row.reason);
    }
  }
  const oa = current.oa;
  const band = oa === 3.5 ? t('paper.assess.borderline') : oa === 3 ? 'Findings'
    : oa === 4 ? t('paper.assess.conference') : '';
  if (band) heading.append(' · ' + band);
  const plan = review.revision_plan.trim();
  if (plan) {
    const next = el('p', 'pfr-assessment-next', panel);
    el('strong', '', next).textContent = t('paper.assess.next') + ' · ';
    guideProse(el('span', '', next), plan.split('\n')[0].replace(/^(?:[-*]|\d+[.)])\s*/, '').replaceAll('**', ''));
    if (plan.includes('\n')) guideProse(el('p', 'pfr-assessment-plan', detail), plan);
    panel.insertBefore(next, detail);
  }
  detail.hidden = !detail.querySelector('p');
  if (!grid.childElementCount) {
    grid.remove();
    if (!plan) el('span', 'pfr-assessment-note', panel).textContent = t('paper.assess.unrated');
    return;
  }
  const foot = el('div', 'pfr-assessment-row', panel);
  el('span', 'pfr-assessment-note', foot).textContent = baseline
    ? baseline.hash === hash ? t('paper.assess.same') : t('paper.assess.delta')
    : t('paper.assess.note');
  const pin = createButton({
    label: baseline ? t('paper.assess.clear') : t('paper.assess.pin'), size: 'sm', variant: 'ghost',
    onClick: () => {
      if (baseline) pinnedReviews.delete(key);
      else pinnedReviews.set(key, { hash, scores: current });
      rerender();
    },
  });
  pin.dataset.pinReview = '';
  foot.append(pin);
}

function renderProjectSubTabs(
  parent: HTMLElement,
  state: ActiveProjectPaperState,
  ms: PaperManuscriptOverview,
  issueCount: number,
  onRerender: () => void,
): void {
  const bar = el('div', 'pfr-subtabs', parent);
  bar.setAttribute('role', 'tablist');
  const defs: Array<{ id: FastReadSubTab; label: string; count: number }> = [
    { id: 'roadmap', label: t('paper.fastRead.subRoadmap'), count: ms.reading_guide.length },
    { id: 'outline', label: t('paper.fastRead.subOutline'), count: ms.sections.length },
    { id: 'figures', label: t('paper.fastRead.subFigures'), count: ms.figures.length },
    { id: 'checks', label: t('paper.fastRead.subChecks'), count: issueCount },
  ];
  for (const def of defs) {
    const btn = el('button', 'pfr-subtab', bar);
    btn.type = 'button';
    btn.setAttribute('role', 'tab');
    btn.dataset.subtab = def.id;
    btn.setAttribute('aria-selected', String(state.activeSubTab === def.id));
    btn.append(document.createTextNode(def.label));
    if (def.count > 0) {
      el('span', 'pfr-subtab-count', btn).textContent = String(def.count);
    }
    btn.addEventListener('click', () => {
      if (state.activeSubTab === def.id) return;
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
  const progressRow = el('div', 'pfr-progress-row', parent);
  el('h2', 'pfr-group-heading', progressRow).textContent = t('paper.fastRead.reading');
  const bar = el('div', 'pfr-progress-bar', progressRow);
  const fill = el('div', 'pfr-progress-fill', bar);
  const label = el('span', 'pfr-progress-label', progressRow);
  const updateProgress = () => {
    const done = ms.reading_guide.filter(s => state.completedSteps.has(s.id)).length;
    label.textContent = t('paper.fastRead.progress', { done, total });
    fill.style.width = (total ? Math.round((done * 100) / total) : 0) + '%';
  };
  if (total) updateProgress();
  else progressRow.remove();

  let list = el('ol', 'pfr-roadmap', parent);
  let highlightedEl: HTMLElement | null = null;
  for (const step of ms.reading_guide) {
    if (step.id === 'recent_iteration') {
      el('h2', 'pfr-group-heading', parent).textContent = t('paper.fastRead.revision');
      list = el('ol', 'pfr-roadmap', parent);
      list.start = step.step;
    }
    const presented = presentGuideStep(step, ms);
    const li = el('li', 'pfr-step-card', list);
    li.dataset.stepId = step.id;
    li.dataset.status = step.status;
    li.dataset.done = String(state.completedSteps.has(step.id));
    if (state.highlightedStepId === step.id) {
      li.dataset.highlighted = 'true';
      highlightedEl = li;
    }

    const head = el('div', 'pfr-step-head', li);
    el('span', 'paper-workbench-number', head).textContent = String(step.step).padStart(2, '0');
    el('h3', 'pfr-step-heading', head).textContent = localizedGuideStepTitle(step);
    const checkbox = el('input', 'pfr-step-check', head);
    checkbox.type = 'checkbox';
    checkbox.checked = state.completedSteps.has(step.id);
    checkbox.setAttribute('aria-label', t('paper.fastRead.markStepRead') + ' · ' + localizedGuideStepTitle(step));
    checkbox.addEventListener('change', () => {
      toggleFastReadStepCompleted(step.id);
      li.dataset.done = String(checkbox.checked);
      updateProgress();
    });
    if (presented.summary) guideProse(el('p', 'pfr-step-desc', li), presented.summary);
    if (step.id === 'recent_iteration') {
      for (const file of ms.recent_changes.changed_files) {
        if (file.status !== 'deleted' && isInspectableSourceFile(file.path)) {
          const action = locationActions(li, { source_file: file.path, line: null }, false);
          if (action) action.textContent = t('paper.fastRead.viewSource') + ' · ' + file.path;
        } else {
          el('span', 'pfr-path-hint', li).textContent = file.path;
        }
      }
    }
    if (step.id === 'open_review_items') {
      el('div', 'pfr-step-actions', li).append(createButton({
        label: t('paper.fastRead.subChecks'), variant: 'secondary', size: 'sm',
        onClick: () => { setActiveFastReadSubTab('checks'); onRerender(); },
      }));
      continue;
    }
    if (presented.bullets.length) {
      const details = el('details', 'pfr-step-details', li);
      details.append(createDisclosureSummary(document, t('paper.fastRead.details', { count: presented.bullets.length })));
      const ul = el('ul', 'pfr-step-bullets', details);
      for (const bullet of presented.bullets) guideProse(el('li', '', ul), bullet);
    }
    if (step.asset_urls.length) {
      const thumbs = el('div', 'pfr-step-thumbs', li);
      for (const rawUrl of step.asset_urls) {
        const img = el('img', 'pfr-step-thumb-img', thumbs);
        img.src = resolvePaperAssetUrl(rawUrl);
        img.alt = localizedGuideStepTitle(step);
        img.loading = 'lazy';
        img.addEventListener('error', () => img.remove(), { once: true });
      }
      if (!thumbs.childElementCount) thumbs.remove();
    }
    if (step.status !== 'empty' && step.id !== 'recent_iteration') {
      locationActions(li, step, Boolean(ms.pdf_url));
    }
  }
  if (highlightedEl && !state.sourceInspection) {
    queueMicrotask(() => {
      if (highlightedEl?.isConnected && typeof highlightedEl.scrollIntoView === 'function') {
        highlightedEl.scrollIntoView({ block: 'nearest', behavior: 'auto' });
      }
    });
  }
}

function renderOutlineView(parent: HTMLElement, ms: PaperManuscriptOverview): (() => void) | undefined {
  if (!ms.sections.length) {
    el('div', 'pfr-empty', parent).textContent = t('paper.fastRead.noOutline');
    return;
  }

  const search = el('input', 'pfr-search-input', parent);
  search.type = 'search';
  search.placeholder = t('paper.fastRead.searchOutline');
  search.value = outlineQuery;
  search.setAttribute('aria-label', search.placeholder);
  const list = el('ol', 'pfr-outline-list', parent);
  const rows = ms.sections.map(sec => {
    const li = el('li', 'pfr-outline-item', list);
    const btn = el('div', 'pfr-outline-btn', li);
    btn.dataset.level = String(Math.min(3, Math.max(1, sec.level || 1)));
    btn.dataset.anchor = sec.anchor;
    const main = el('span', 'pfr-outline-main', btn);
    const title = el('span', 'pfr-outline-title', main);
    title.append(sec.number + ' ');
    guideProse(el('span', '', title), sec.title);
    if (sec.summary) guideProse(el('span', 'pfr-outline-summary', main), sec.summary);
    if (sec.word_count > 0) {
      el('span', 'pfr-outline-words', btn).textContent = t('paper.showcase.wordsCount', {
        count: formatCompactCount(sec.word_count),
      });
    }
    locationActions(li, sec, Boolean(ms.pdf_url));
    return { li, main, original: [sec.number, sec.title, sec.summary].join(' ') };
  });
  const empty = el('div', 'pfr-empty', parent);
  empty.textContent = t('paper.fastRead.noMatches');
  const filter = () => {
    outlineQuery = search.value;
    const q = outlineQuery.trim().toLowerCase();
    for (const { li, main, original } of rows) {
      li.hidden = ![original, main.textContent || ''].some(value => value.toLowerCase().includes(q));
    }
    empty.hidden = rows.some(({ li }) => !li.hidden);
  };
  search.addEventListener('input', filter);
  filter();
  return filter;
}

function renderFiguresGalleryView(
  parent: HTMLElement,
  ms: PaperManuscriptOverview,
  signal: AbortSignal,
  onRerender: () => void,
): void {
  if (!ms.figures.length) {
    el('div', 'pfr-empty', parent).textContent = t('paper.fastRead.noFigures');
    return;
  }

  const figureAssets = ms.figures.filter(f => f.kind !== 'table');
  const tableAssets = ms.figures.filter(f => f.kind === 'table');

  const filterBar = el('div', 'pfr-filter-bar', parent);
  const filters: Array<{ id: FigureFilter; label: string; count: number }> = [
    { id: 'all', label: t('paper.fastRead.filterAll'), count: ms.figures.length },
    { id: 'figure', label: t('paper.fastRead.filterFigures'), count: figureAssets.length },
    { id: 'table', label: t('paper.fastRead.filterTables'), count: tableAssets.length },
  ];
  for (const item of filters) {
    if (item.id !== 'all' && item.count === 0) continue;
    const btn = el('button', 'pfr-filter-btn', filterBar);
    btn.type = 'button';
    btn.dataset.filter = item.id;
    btn.setAttribute('aria-pressed', String(figureFilter === item.id));
    btn.textContent = `${item.label} (${item.count})`;
    btn.addEventListener('click', () => {
      if (figureFilter === item.id) return;
      closeActiveProjectSource();
      figureFilter = item.id;
      onRerender();
    });
  }

  const showFigures = figureFilter === 'all' || figureFilter === 'figure';
  const showTables = figureFilter === 'all' || figureFilter === 'table';
  const lazy = createLazyVisibilityTrigger(signal);
  const hasPdf = Boolean(ms.pdf_url);
  const revision = manuscriptRevisionKey(ms);
  let renderedAny = false;

  if (showFigures && figureAssets.length) {
    renderedAny = true;
    if (figureFilter === 'all' && tableAssets.length) {
      el('h3', 'pfr-group-heading', parent).textContent = `${t('paper.fastRead.filterFigures')} (${figureAssets.length})`;
    }
    const grid = el('div', 'pfr-gallery-grid', parent);
    for (const asset of figureAssets) {
      renderVisualCard(grid, asset, hasPdf, signal, (node, start) => lazy.observe(node, start), revision);
    }
  }

  if (showTables && tableAssets.length) {
    renderedAny = true;
    if (figureFilter === 'all' && figureAssets.length) {
      el('h3', 'pfr-group-heading', parent).textContent = `${t('paper.fastRead.filterTables')} (${tableAssets.length})`;
    }
    const list = el('ol', 'pfr-table-list', parent);
    for (const asset of tableAssets) {
      renderTableIndexRow(list, asset, hasPdf);
    }
  }

  if (!renderedAny) {
    el('div', 'pfr-empty', parent).textContent = t('paper.fastRead.noFigures');
  }
}

function renderVisualCard(
  grid: HTMLElement,
  asset: PaperVisualAsset,
  hasPdf: boolean,
  signal: AbortSignal | undefined,
  onObserve: ((el: HTMLElement, start: () => void) => void) | undefined,
  revision?: string | number | null,
): void {
  const card = el('article', 'pfr-gallery-card', grid);
  card.dataset.assetKind = 'figure';
  const label = t('paper.fastRead.figureLabel', { index: asset.index });
  const cleanCaption = formatPaperProse(asset.caption);

  const mediaBtn = el('button', 'pfr-gallery-media', card);
  mediaBtn.type = 'button';
  mediaBtn.title = cleanCaption || label;
  mountVisualAssetPreview(mediaBtn, asset, {
    label,
    widthPx: 320,
    signal,
    revision,
    onObserve,
  });
  const body = el('div', 'pfr-gallery-body', card);
  el('span', 'pfr-gallery-label', body).textContent = label;
  if (cleanCaption) guideProse(el('p', 'pfr-gallery-caption', body), asset.caption);
  const source = locationActions(body, asset, hasPdf);
  if (hasPdf && asset.page_hint) mediaBtn.addEventListener('click', () => jumpToPdfPage(asset.page_hint));
  else if (source) mediaBtn.addEventListener('click', () => source.click());
  else mediaBtn.disabled = true;
}

function renderTableIndexRow(
  list: HTMLElement,
  asset: PaperVisualAsset,
  hasPdf: boolean,
): void {
  const row = el('li', 'pfr-table-row', list);
  row.dataset.assetKind = 'table';
  const label = t('paper.fastRead.tableLabel', { index: asset.index });
  el('span', 'pfr-table-badge', row).textContent = label;
  const body = el('div', 'pfr-table-body', row);
  if (asset.caption) guideProse(el('p', 'pfr-table-caption', body), asset.caption);
  if (asset.section) guideProse(el('span', 'pfr-table-section', body), asset.section);
  locationActions(row, asset, hasPdf, true);
}

function renderChecksView(
  parent: HTMLElement,
  ms: PaperManuscriptOverview,
  issues: PaperManuscriptOverview['check_health']['issues'],
): void {
  const summary = el('div', 'pfr-checks-summary', parent);
  if (!ms.pdf_is_stale && ms.check_health.review_score) {
    const scoreChip = el('span', 'pfr-metric', summary);
    scoreChip.textContent = ms.check_health.review_venue
      ? `${ms.check_health.review_venue} · ${ms.check_health.review_score}`
      : ms.check_health.review_score;
  }
  const errCount = issues.filter(i => i.severity === 'error').length;
  const warnCount = issues.filter(i => i.severity === 'warning').length;
  const infoCount = issues.length - errCount - warnCount;
  if (errCount > 0) {
    const chip = el('span', 'pfr-metric', summary);
    chip.dataset.tone = 'bad';
    chip.textContent = t('paper.showcase.healthBlockers', { count: errCount });
  }
  if (warnCount > 0) {
    const chip = el('span', 'pfr-metric', summary);
    chip.dataset.tone = 'warn';
    chip.textContent = t('paper.showcase.healthWarnings', { count: warnCount });
  }
  if (infoCount > 0) {
    const chip = el('span', 'pfr-metric', summary);
    chip.textContent = t('paper.fastRead.infoCount', { count: infoCount });
  }
  el('span', 'pfr-checks-cite', summary).textContent = t('paper.fastRead.citationsHealth', {
    cited: ms.citation_count,
    bib: ms.bib_entry_count,
  });

  if (ms.check_health.review_summary) {
    guideProse(el('p', 'pfr-review-summary', parent), ms.check_health.review_summary);
  }

  if (!issues.length) {
    el('div', 'pfr-empty', parent).textContent = emptyChecksLabel(ms);
    return;
  }

  const list = el('ul', 'pfr-issue-list', parent);
  for (const issue of issues) {
    const row = el('li', 'pfr-issue-row', list);
    row.dataset.severity = issue.severity;
    const textWrap = el('div', 'pfr-issue-text', row);
    guideProse(el('span', 'pfr-issue-msg', textWrap), issue.message);
    if (issue.code) el('span', 'pfr-issue-loc', textWrap).textContent = issue.code;
    locationActions(row, issue, Boolean(ms.pdf_url), true);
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
  if (!active || !ms) {
    disposeProjectFastReadGuide();
    return false;
  }

  const manuscriptKey = JSON.stringify([active.overview.project_id, ms.id, active.overview.scanned_at_ms]);
  if (displayedManuscript !== manuscriptKey) {
    displayedManuscript = manuscriptKey;
    outlineQuery = '';
    figureFilter = 'all';
  }
  const signal = nextRenderSignal();
  const issues = normalizeCheckIssues(ms.check_health.issues);
  const shell = el('div', 'pfr-shell');
  shell.dataset.fastReadProject = active.overview.project_id;
  shell.dataset.fastReadManuscript = ms.id;

  renderProjectBanner(
    shell,
    active.overview,
    ms,
    signal,
    id => {
      const next = selectActiveProjectManuscript(id);
      if (next) callbacks.onSwitchManuscript(next);
    },
    () => {
      if (refreshing) return;
      refreshing = true;
      callbacks.onRerender();
      void refreshActiveProjectPaper().then(fresh => {
        refreshing = false;
        if (fresh && fresh.is_paper_project) callbacks.onRefreshed(fresh);
        else callbacks.onRerender();
      }).catch(() => {
        refreshing = false;
        callbacks.onRerender();
      });
    },
  );

  renderProjectSubTabs(shell, active, ms, issues.length, callbacks.onRerender);
  const toolbar = el('div', 'pfr-language', shell);
  let filter: (() => void) | undefined;

  if (active.activeSubTab === 'roadmap') {
    renderRoadmapView(shell, active, ms, callbacks.onRerender);
    renderAssessment(shell, active.overview.project_id, ms, callbacks.onRerender);
  } else if (active.activeSubTab === 'outline') {
    filter = renderOutlineView(shell, ms);
  } else if (active.activeSubTab === 'figures') {
    renderFiguresGalleryView(shell, ms, signal, callbacks.onRerender);
  } else {
    renderChecksView(shell, ms, issues);
  }

  mountGuideLanguage(shell, toolbar, ms, signal, true, filter);
  mountSourceInspector(shell, active, signal);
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
    }).catch(() => {
      if (token === outlineFetchGeneration && cachedOutlineUrl === pdfUrl) {
        cachedOutlineUrl = '';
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
      const li = el('li', 'pfr-outline-item', list);
      const btn = el('button', 'pfr-outline-btn', li);
      btn.type = 'button';
      btn.dataset.level = String(Math.min(3, Math.max(1, (item.depth || 0) + 1)));
      const main = el('span', 'pfr-outline-main', btn);
      el('span', 'pfr-outline-title', main).textContent = item.title;
      btn.addEventListener('click', () => {
        const reg = featureRegistry as unknown as { _setPaperMobileView?: (view: string) => void };
        reg._setPaperMobileView?.('pdf');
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
        undefined,
        undefined,
      );
    });
    fragment.append(section);
  }
}
