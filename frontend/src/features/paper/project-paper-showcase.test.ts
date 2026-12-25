// @vitest-environment jsdom
/**
 * Wave 6 Track 11 regressions:
 * - Paper-centric Project Showcase widget (auto-hide on non-paper projects,
 *   visual-first layout, multi-manuscript switcher, figure strip & 5-step
 *   Fast-Read Guide deep links, teardown)
 * - Project <-> Paper Mode bidirectional bridge (`project-bridge.ts`)
 * - Paper Mode built-in Fast-Read Guide rail (`fast-read-guide.ts`: 4 sub-tabs,
 *   step completion, figure/table filter, checks, inline LaTeX source inspector)
 * - Paper Mode Library "Project Papers" quick-switcher (`library.ts`)
 * - PDF toolbar page navigation controls & NaN/clamp zoom guards (`pdf-viewer.ts`)
 */
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';
import { featureRegistry } from '../../feature-registry';
import { ensureI18nDomains, t } from '../../i18n';
import zhCore from '../../i18n/generated/zh.generated.core.json';
import zhPaper from '../../i18n/generated/zh.generated.paper.json';
import * as overviewClient from './project-overview-client';
import {
  clearPaperProjectOverviewCaches,
  fetchPaperProjectsList,
  fetchProjectPaperOverview,
  fetchProjectPaperOverviewResult,
  fetchProjectPaperSourceText,
  type PaperManuscriptOverview,
  type PaperProjectOverview,
  type PaperProjectSummary,
} from './project-overview-client';
import {
  clearActiveProjectPaper,
  consumePendingProjectHandoff,
  getActiveProjectPaper,
  openActiveProjectSource,
  openProjectInPaperMode,
  refreshActiveProjectPaper,
  resetProjectPaperBridgeMemory,
  selectActiveProjectManuscript,
  setActiveProjectPaper,
  toggleFastReadStepCompleted,
  type ProjectPaperHandoff,
} from './project-bridge';
import {
  classifyProjectManuscripts,
  formatManuscriptDisplay,
  formatPaperProse,
  isInspectableSourceFile,
  normalizeCheckIssues,
  presentGuideStep,
  submissionVerdictState,
} from './project-paper-presenter';
import { createProjectPaperShowcase } from './project-paper-showcase';
import { disposeProjectFastReadGuide, renderProjectFastReadGuide } from './fast-read-guide';
import { applyProjectPaperHandoff, showProjectSourceOnlyLanding } from './session';
import { loadPaperProjects, renderPaperLibrary } from './library';
import {
  destroyPaperPdfViewer,
  paperSetScaleFromSlider,
  syncPageNavUI,
  syncZoomUI,
} from './pdf-viewer';
import { createPdfReader } from './pdf-reader';
import type { PdfJsModule } from './pdf-loader';

const registry = featureRegistry as unknown as Record<string, unknown>;

function makeManuscript(overrides: Partial<PaperManuscriptOverview> = {}): PaperManuscriptOverview {
  return {
    id: 'ms-main',
    title: 'Sparse Attention for Long-Context Reasoning',
    authors: ['Alice Zhang', 'Bob Chen'],
    venue_hint: 'NeurIPS 2026',
    abstract_text: 'We propose sparse routing blocks that cut memory by 4x without accuracy drop.',
    main_tex_path: 'paper/main.tex',
    source_files: [
      { path: 'paper/main.tex', role: 'main', line_count: 120, word_count: 450, modified_at_ms: 1_760_000_000_000 },
      { path: 'paper/sections/method.tex', role: 'section', line_count: 210, word_count: 1900, modified_at_ms: 1_760_000_000_000 },
    ],
    pdf_rel_path: 'paper/main.pdf',
    pdf_url: '/api/v4/paper/project-asset?project=deadbeef00001111&file=paper%2Fmain.pdf',
    compile_status: 'compiled',
    compiled_at_ms: 1_760_000_000_000,
    pdf_is_stale: false,
    page_count: 10,
    word_count: 6840,
    figure_count: 2,
    table_count: 1,
    citation_count: 42,
    bib_entry_count: 45,
    sections: [
      {
        index: 1,
        level: 1,
        number: '1',
        title: 'Introduction',
        summary: 'Motivates quadratic attention bottlenecks and lists core contributions.',
        anchor: 'sec:intro',
        source_file: 'paper/sections/intro.tex',
        line: 12,
        page_hint: 1,
        word_count: 850,
      },
      {
        index: 2,
        level: 1,
        number: '2',
        title: 'Method',
        summary: 'Block-sparse router with exact gradient estimator.',
        anchor: 'sec:method',
        source_file: 'paper/sections/method.tex',
        line: 18,
        page_hint: 3,
        word_count: 1900,
      },
      {
        index: 3,
        level: 1,
        number: '3',
        title: 'Experiments',
        summary: 'Main benchmark suite and ablations across 6 tasks.',
        anchor: 'sec:exp',
        source_file: 'paper/sections/exp.tex',
        line: 5,
        page_hint: 6,
        word_count: 2400,
      },
    ],
    figures: [
      {
        kind: 'figure',
        index: 1,
        label: 'fig:arch',
        caption: 'Overview of the sparse routing architecture.',
        section: '2 Method',
        asset_rel_path: 'paper/figures/arch.png',
        file_url: '/api/v4/paper/project-asset?project=deadbeef00001111&file=paper%2Ffigures%2Farch.png',
        previewable: true,
        source_file: 'paper/sections/method.tex',
        line: 42,
        page_hint: 3,
      },
      {
        kind: 'figure',
        index: 2,
        label: 'fig:scaling',
        caption: 'Latency scaling up to 128k tokens.',
        section: '3 Experiments',
        asset_rel_path: 'paper/figures/scaling.svg',
        file_url: '/api/v4/paper/project-asset?project=deadbeef00001111&file=paper%2Ffigures%2Fscaling.svg',
        previewable: true,
        source_file: 'paper/sections/exp.tex',
        line: 30,
        page_hint: 7,
      },
      {
        kind: 'table',
        index: 1,
        label: 'tab:main',
        caption: 'Main results across 6 long-context reasoning benchmarks.',
        section: '3 Experiments',
        asset_rel_path: null,
        file_url: null,
        previewable: false,
        source_file: 'paper/sections/exp.tex',
        line: 64,
        page_hint: 6,
      },
    ],
    check_health: {
      review_score: '7.5 / 10',
      review_venue: 'NeurIPS',
      review_summary: 'Solid theoretical motivation; add FlashAttention-3 wall-clock baseline.',
      open_blocker_count: 1,
      warning_count: 2,
      passed_checks: false,
      issues: [
        {
          severity: 'error',
          source: 'paper_check',
          code: 'MISSING_CITATIONS',
          message: 'Undefined citation key `vaswani2025sparse`',
          source_file: 'paper/sections/method.tex',
          line: 55,
          page_hint: 4,
        },
        {
          severity: 'warning',
          source: 'paper_review',
          code: 'ABLATION_GAP',
          message: 'Add wall-clock comparison against FlashAttention-3',
          source_file: 'paper/sections/exp.tex',
          line: 80,
          page_hint: 7,
        },
      ],
    },
    recent_changes: {
      is_git_repo: true,
      summary: 'Tighten method proofs and refresh Figure 1',
      changed_files: [
        {
          path: 'paper/sections/method.tex',
          status: 'M',
          section_hints: ['2 Method'],
          modified_at_ms: 1_760_000_000_000,
        },
      ],
      recent_commits: [
        {
          sha: 'abc1234',
          summary: 'Tighten method proofs and refresh Figure 1',
          timestamp_ms: 1_760_000_000_000,
          files: ['paper/sections/method.tex', 'paper/figures/arch.png'],
        },
      ],
    },
    reading_guide: [
      {
        step: 1,
        id: 'problem_and_claims',
        title: 'Core Problem & Contributions',
        summary: 'We propose sparse routing blocks that cut memory by 4x.',
        bullets: ['4x memory reduction at 128k context'],
        section_anchor: 'sec:intro',
        section_title: '1 Introduction',
        source_file: 'paper/sections/intro.tex',
        line: 2,
        page_hint: 1,
        asset_urls: [],
        status: 'ready',
      },
      {
        step: 2,
        id: 'method_and_figures',
        title: 'Core Method & Hero Figures',
        summary: 'Block-sparse router with exact gradient estimator.',
        bullets: ['Figure 1: Overview of the sparse routing architecture.'],
        section_anchor: 'sec:method',
        section_title: '2 Method',
        source_file: 'paper/sections/method.tex',
        line: 2,
        page_hint: 3,
        asset_urls: ['/api/v4/paper/project-asset?project=deadbeef00001111&file=paper%2Ffigures%2Farch.png'],
        status: 'ready',
      },
      {
        step: 3,
        id: 'results_and_tables',
        title: 'Main Results & Tables',
        summary: 'Outperforms dense baselines on 5/6 benchmarks.',
        bullets: ['Table 1: Main results across 6 long-context reasoning benchmarks.'],
        section_anchor: 'sec:exp',
        section_title: '3 Experiments',
        source_file: 'paper/sections/exp.tex',
        line: 64,
        page_hint: 6,
        asset_urls: [],
        status: 'ready',
      },
      {
        step: 4,
        id: 'recent_iteration',
        title: 'What Changed Recently',
        summary: 'Tighten method proofs and refresh Figure 1',
        bullets: ['paper/sections/method.tex'],
        section_anchor: '',
        section_title: '',
        source_file: 'paper/sections/method.tex',
        line: 1,
        page_hint: 3,
        asset_urls: [],
        status: 'ready',
      },
      {
        step: 5,
        id: 'open_review_items',
        title: 'Open Review & Check Items',
        summary: '1 blocker, 2 warnings remaining before submission.',
        bullets: ['Undefined citation key `vaswani2025sparse`'],
        section_anchor: '',
        section_title: '',
        source_file: 'paper/sections/method.tex',
        line: 55,
        page_hint: 4,
        asset_urls: [],
        status: 'attention',
      },
    ],
    ...overrides,
  };
}

function makePaperOverview(manuscripts: PaperManuscriptOverview[] = [makeManuscript()]): PaperProjectOverview {
  return {
    project_id: 'deadbeef00001111',
    project_name: 'sparse-attn-paper',
    project_path: '/workspace/sparse-attn-paper',
    is_paper_project: manuscripts.length > 0,
    primary_manuscript_id: manuscripts[0]?.id ?? null,
    manuscripts,
    scanned_at_ms: 1_760_000_000_000,
  };
}

function renderGuide(): void {
  const fragment = document.createDocumentFragment();
  renderProjectFastReadGuide(fragment, { onRerender: renderGuide, onSwitchManuscript() {}, onRefreshed() {} });
  document.body.replaceChildren(fragment);
}

function mockProjectFetch(handler: (url: string, init?: RequestInit) => Promise<Response>) {
  const spy = vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
    const url = typeof input === 'string' ? input : input instanceof URL ? input.toString() : input.url;
    // These fixtures have PDF metadata but no binary assets. Never feed PDF.js
    // overview JSON or leave its request in a deferred overview queue.
    const asset = new URL(url, document.baseURI);
    if (asset.pathname === '/api/v4/paper/project-asset' && asset.searchParams.get('file')?.endsWith('.pdf')) {
      return Promise.resolve(new Response(null, { status: 404 }));
    }
    return handler(url, init);
  });
  vi.stubGlobal('fetch', spy);
  return spy;
}

function mockFetchJson(handler: (url: string) => { status?: number; body: unknown; contentType?: string }) {
  return mockProjectFetch(async url => {
    const res = handler(url);
    const status = res.status ?? 200;
    const contentType = res.contentType ?? 'application/json';
    const bodyText = typeof res.body === 'string' ? res.body : JSON.stringify(res.body);
    return new Response(bodyText, {
      status,
      headers: { 'Content-Type': contentType },
    });
  });
}

async function flushMicrotasks(): Promise<void> {
  await Promise.resolve();
  await Promise.resolve();
  await new Promise(resolve => setTimeout(resolve, 0));
}

describe('Project Showcase before opening Paper Mode', () => {
  beforeEach(() => {
    vi.resetModules();
    document.body.replaceChildren();
  });
  afterEach(() => { vi.unstubAllGlobals(); });

  it('waits for translations and only attaches live paper projects when the catalog arrives', async () => {
    const { ready, setLanguage } = await import('../../i18n');
    const { createProjectPaperShowcase } = await import('./project-paper-showcase');
    const ms = makeManuscript({ pdf_url: null });
    ms.check_health.open_blocker_count = 0;
    const overview = makePaperOverview([ms]);
    let release!: () => void;
    const pending = new Promise<void>(resolve => { release = resolve; });
    let catalogs = 0;
    const plain = { ...makePaperOverview([]), project_id: 'aaaaaaaa11111111', project_path: '/plain' };
    let current = plain;
    vi.stubGlobal('fetch', async (url: string) => {
      if (url.includes('en.generated.paper.json')) return Response.json((await import('../../i18n/generated/en.generated.paper.json')).default);
      if (url.includes('.core.json')) return Response.json(zhCore);
      if (url.includes('.paper.json')) {
        catalogs++;
        await pending;
        return Response.json(zhPaper);
      }
      return Response.json(current);
    });
    await ready();
    const strip = createProjectPaperShowcase({ projectPath: plain.project_path, variant: 'coordinator', attachTo: document.body });
    await flushMicrotasks();
    expect(catalogs).toBe(0);
    current = overview;
    strip.setProjectPath(overview.project_path);
    const retired = createProjectPaperShowcase({ projectPath: overview.project_path, variant: 'world', attachTo: document.body });
    await flushMicrotasks();
    expect(catalogs).toBe(1);
    expect(document.body.innerHTML).not.toContain('paper.showcase.');
    retired.destroy();
    release();
    await flushMicrotasks();
    expect(document.body.querySelectorAll('[data-paper-showcase]')).toHaveLength(1);
    expect(strip.el.querySelector('.pps-eyebrow')?.textContent).toBe('论文项目概览');
    expect(strip.el.querySelector('.pps-metric-pill')?.textContent).toBe('2 条提醒');
    expect(strip.el.querySelector('.pps-cta-primary')?.textContent).toBe('精读');
    expect(strip.el.querySelector('.pps-toggle-btn')?.getAttribute('aria-label')).toBe('展开概览');
    await setLanguage('en');
    expect(strip.el.querySelector('.pps-cta-primary')?.textContent).toBe('Read');
    expect(strip.el.getAttribute('aria-label')).toContain('Paper Project Showcase');
    await setLanguage('zh');
    strip.destroy();
  });

  it('offers a translated retry if the paper catalog is unavailable', async () => {
    const { ready } = await import('../../i18n');
    const { createProjectPaperShowcase } = await import('./project-paper-showcase');
    const overview = makePaperOverview([makeManuscript({ pdf_url: null })]);
    let offline = true;
    mockFetchJson(url => {
      if (url.includes('.core.json')) return { body: zhCore };
      if (url.includes('.paper.json')) return offline ? { status: 503, body: {} } : { body: zhPaper };
      return { body: overview };
    });
    await ready();
    const card = createProjectPaperShowcase({ projectPath: overview.project_path, variant: 'world' });
    await flushMicrotasks();
    const retry = card.el.querySelector<HTMLButtonElement>('.pps-error-bar button');
    expect(retry?.textContent).toBe('重试');
    offline = false;
    retry!.click();
    await flushMicrotasks();
    expect(card.el.querySelector('.pps-eyebrow')?.textContent).toBe('论文项目概览');
    expect(card.el.innerHTML).not.toContain('paper.showcase.');
    card.destroy();
  });
});

describe('Paper-Centric Project Showcase, Bridge, Fast-Read Guide & Paper Mode polish', () => {
  beforeAll(async () => {
    mockFetchJson(url => ({ body: url.includes('.paper.json') ? zhPaper : zhCore }));
    await ensureI18nDomains('paper');
    vi.unstubAllGlobals();
  });

  beforeEach(async () => {
    // Use PDF.js's Node worker in jsdom through the existing reader service.
    registry.pdfjsLib = await import('pdfjs-dist/legacy/build/pdf.mjs');
    document.body.replaceChildren();
    clearPaperProjectOverviewCaches();
    resetProjectPaperBridgeMemory();
    disposeProjectFastReadGuide();
    destroyPaperPdfViewer();
  });

  afterEach(() => {
    delete registry.pdfjsLib;
    delete registry.Api;
    vi.unstubAllGlobals();
    clearPaperProjectOverviewCaches();
    resetProjectPaperBridgeMemory();
    disposeProjectFastReadGuide();
    destroyPaperPdfViewer();
    delete registry.paperMode;
    delete registry._applyProjectPaperHandoff;
    delete registry._paperLibrary;
    delete registry._paperFolders;
    delete registry._activePaperId;
    delete registry._activePaperFolderId;
    delete registry._paperLibraryLoading;
    delete registry._paperScale;
    delete registry._paperTotalPages;
    delete registry._paperCurrentPage;
    delete registry._setPaperMobileView;
  });

  it('stays completely detached and hidden for non-paper projects (zero visual noise)', async () => {
    const nonPaper: PaperProjectOverview = {
      project_id: 'aaaa1111bbbb2222',
      project_name: 'plain-rust-cli',
      project_path: '/workspace/plain-rust-cli',
      is_paper_project: false,
      primary_manuscript_id: null,
      manuscripts: [],
      scanned_at_ms: 0,
    };
    mockFetchJson(() => ({ body: nonPaper }));

    const host = document.createElement('div');
    const existingBoard = document.createElement('details');
    existingBoard.className = 'coordinator-progress';
    host.append(existingBoard);
    document.body.append(host);

    const showcase = createProjectPaperShowcase({
      projectPath: '/workspace/plain-rust-cli',
      variant: 'coordinator',
      attachTo: host,
    });
    await flushMicrotasks();

    expect(showcase.el.hidden).toBe(true);
    expect(host.firstElementChild).toBe(existingBoard);
    expect(host.querySelector('[data-paper-showcase]')).toBeNull();
    showcase.destroy();
  });

  it('does not turn a PDF, a review rating or missing issue details into a passed check', async () => {
    const ms = makeManuscript({ venue_hint: null, main_tex_path: null, source_files: [] });
    ms.check_health = {
      ...ms.check_health, review_score: 'Reject', review_summary: null,
      open_blocker_count: 0, warning_count: 0, passed_checks: false, issues: [],
    };
    ms.reading_guide[4] = { ...ms.reading_guide[4]!, status: 'empty', summary: '', bullets: [] };
    const overview = makePaperOverview([ms]);
    mockFetchJson(() => ({ body: overview }));
    const host = document.createElement('div');
    document.body.append(host);
    const showcase = createProjectPaperShowcase({ projectPath: overview.project_path, variant: 'world', attachTo: host });
    await flushMicrotasks();
    const unknown = t('toolCard.check.unknown');
    expect(showcase.el.querySelector('.pps-cover-sheet-badge')?.textContent).toBe('PDF');
    expect(showcase.el.querySelector('[data-step-id="open_review_items"]')?.textContent).toContain(unknown);
    expect(showcase.el.querySelector('.pps-metric-pill[data-tone="good"]')).toBeNull();
    showcase.el.querySelector<HTMLButtonElement>('[data-showcase-tab="checks"]')!.click();
    expect(showcase.el.querySelector('.pps-empty-inline')?.textContent).toBe(unknown);
    showcase.destroy();

    setActiveProjectPaper(overview, { manuscriptId: ms.id, guideView: 'checks' });
    const fragment = document.createDocumentFragment();
    renderProjectFastReadGuide(fragment, { onRerender() {}, onSwitchManuscript() {}, onRefreshed() {} });
    expect(fragment.querySelector('.pfr-metric[data-tone="good"]')).toBeNull();
    expect(fragment.querySelector('.pfr-empty')?.textContent).toBe(unknown);
  });

  it('renders compact coordinator strip by default, expands into tabbed showcase, switches manuscripts, and dispatches exact deep-link handoffs', async () => {
    const ms1 = makeManuscript();
    const ms2 = makeManuscript({
      id: 'ms-appendix',
      title: 'Supplementary Proofs & Ablation Appendix',
      venue_hint: 'NeurIPS Workshop',
      main_tex_path: 'appendix/main.tex',
      page_count: 14,
      compile_status: 'source_only',
      pdf_url: null,
      pdf_rel_path: null,
    });
    const overview = makePaperOverview([ms1, ms2]);
    mockFetchJson(() => ({ body: overview }));

    const dispatches: ProjectPaperHandoff[] = [];
    const host = document.createElement('div');
    const existingBoard = document.createElement('details');
    host.append(existingBoard);
    document.body.append(host);

    const showcase = createProjectPaperShowcase({
      projectPath: overview.project_path,
      variant: 'coordinator',
      attachTo: host,
      onOpenPaperMode: h => dispatches.push(h),
    });
    await flushMicrotasks();

    // Coordinator starts as a calm collapsed strip so chat stays unobstructed
    expect(showcase.el.hidden).toBe(false);
    expect(showcase.el.dataset.expanded).toBe('false');
    expect(host.firstElementChild).toBe(showcase.el);
    expect(showcase.el.querySelector('.pps-strip')).not.toBeNull();
    expect(showcase.el.querySelector('.paper-ms-picker-title')?.textContent).toBe(ms1.title);

    // Expand the showcase to inspect hero, 5-step guide, figures, and paper rail
    showcase.el.querySelector<HTMLButtonElement>('[data-action="toggle-showcase"]')?.click();
    expect(showcase.el.dataset.expanded).toBe('true');
    expect(showcase.el.querySelector('.pps-title')?.textContent).toBe(ms1.title);
    expect(showcase.el.querySelector('.pps-venue-pill')?.textContent).toBe('NeurIPS 2026');
    expect(showcase.el.querySelectorAll('.pps-guide-step').length).toBe(5);
    expect(showcase.el.querySelector<HTMLAnchorElement>('[data-action="open-paper-pdf"]')?.href)
      .toContain('/api/v4/paper/project-asset');

    // A reading handoff must not unexpectedly open a source file.
    expect(showcase.el.querySelectorAll('.pps-guide-reading .pps-guide-step')).toHaveLength(3);
    expect(showcase.el.querySelectorAll('.pps-guide-revision .pps-guide-step')).toHaveLength(2);
    const step5 = showcase.el.querySelector<HTMLButtonElement>('.pps-guide-step[data-step-id="open_review_items"]');
    step5?.click();
    expect(dispatches).toHaveLength(1);
    expect(dispatches[0]).toMatchObject({
      projectPath: overview.project_path,
      manuscriptId: 'ms-main',
      page: 4,
      stepId: 'open_review_items',
      guideView: 'checks',
      tab: 'overview',
    });

    expect(dispatches[0]?.sourceFile).toBeUndefined();

    // Switch to Figures tab -> click first figure thumbnail -> routes to 'figures' sub-tab at page 3
    showcase.el.querySelector<HTMLButtonElement>('.pps-tab[data-showcase-tab="figures"]')?.click();
    expect(showcase.el.querySelectorAll('.pps-fig-thumb').length).toBe(2);
    showcase.el.querySelector<HTMLButtonElement>('.pps-fig-thumb')?.click();
    expect(dispatches).toHaveLength(2);
    expect(dispatches[1]).toMatchObject({
      manuscriptId: 'ms-main',
      page: 3,
      guideView: 'figures',
      sourceFile: undefined,
    });

    // Multi-paper switcher rail switches cleanly to ms2 (source_only -> hides PDF link)
    const msTabs = showcase.el.querySelectorAll<HTMLButtonElement>('.pps-ms-pill');
    expect(msTabs.length).toBe(2);
    msTabs[1].click();
    expect(showcase.el.querySelector('.pps-title')?.textContent).toBe(ms2.title);
    expect(showcase.el.querySelector('[data-action="open-paper-pdf"]')).toBeNull();

    // Primary CTA dispatches for ms2
    showcase.el.querySelector<HTMLButtonElement>('[data-action="open-in-paper-mode"]')?.click();
    expect(dispatches[2]).toMatchObject({ manuscriptId: 'ms-appendix', tab: 'overview' });

    // Opening picker and destroying showcase cleans up document listeners cleanly
    showcase.el.querySelector<HTMLButtonElement>('[data-action="toggle-showcase"]')?.click();
    showcase.el.querySelector<HTMLButtonElement>('.paper-ms-picker-trigger')?.click();
    expect(showcase.el.querySelector('.paper-ms-picker-popover')?.hasAttribute('hidden')).toBe(false);
    showcase.destroy();
    expect(showcase.el.isConnected).toBe(false);
    expect(() => document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' }))).not.toThrow();
  });

  it('translates guide prose without losing math or sending code, and restores the original', async () => {
    const ms = makeManuscript();
    ms.reading_guide[0]!.summary = 'We compare $\\frac{x}{y}$ and \\(x^2\\).';
    ms.reading_guide[1]!.summary = 'We test $$a+b$$ and \\[x_i\\].';
    ms.reading_guide[2] = { ...ms.reading_guide[2]!, status: 'empty', summary: '', bullets: [], line: null };
    const run = vi.fn(async ({ text }: { text: string }) => ({
      _ok: true, translated: text.replaceAll(/<\/?nt>/g, '').replace('We compare', '我们比较').replace('We test', '测试'),
    }));
    registry.Api = { translate: { run } };
    setActiveProjectPaper(makePaperOverview([ms]));
    renderGuide();
    await vi.waitFor(() => expect(document.querySelector('.pfr-step-desc')?.textContent).toContain('我们比较'));
    expect(run).toHaveBeenCalledTimes(1);
    const request = run.mock.calls[0]![0];
    expect(request).toMatchObject({ targetLang: 'zh', sourceLang: 'auto' });
    expect(request.text).toContain('Overview of the sparse routing architecture');
    expect(request.text).not.toContain('method.tex');
    expect(request.text).not.toContain('frac');
    await vi.waitFor(() => expect(document.querySelectorAll('.pfr-step-desc .katex')).toHaveLength(4));
    expect(document.querySelectorAll('.pfr-step-desc .katex-display')).toHaveLength(2);
    expect(document.querySelector('[data-step-id="results_and_tables"] button')).toBeNull();
    document.querySelector<HTMLButtonElement>('[data-guide-language="original"]')!.click();
    expect(document.querySelector('.pfr-step-desc')?.textContent).toContain('We compare');
    document.querySelector<HTMLButtonElement>('[data-guide-language="translation"]')!.click();
    expect(document.querySelector('.pfr-step-desc')?.textContent).toContain('我们比较');
    expect(run).toHaveBeenCalledTimes(1);
  });

  it('keeps the source on invalid translation and isolates late results from a replacement manuscript', async () => {
    const old = makeManuscript();
    const next = makeManuscript({ id: 'second', title: 'Second manuscript' });
    let finish!: () => void;
    const run = vi.fn()
      .mockResolvedValueOnce({ _ok: true, translated: '⟦2⟧顺序⟦1⟧错误' })
      .mockImplementationOnce(({ text }: {text: string}) => new Promise(resolve => {
        finish = () => resolve({ _ok: true, translated: text.replaceAll(/<\/?nt>/g, '').replace(old.title, '旧稿') });
      }))
      .mockImplementation(async ({ text }: {text: string}) => ({
        _ok: true, translated: text.replaceAll(/<\/?nt>/g, '').replace(next.title, '第二篇论文')
          .replace('Introduction', '引言').replace('Overview of the sparse routing architecture', '路由概览'),
      }));
    registry.Api = { translate: { run } };
    setActiveProjectPaper(makePaperOverview([old, next]));
    renderGuide();
    await flushMicrotasks();
    expect(document.querySelector('.pfr-title')?.textContent).toBe(old.title);
    expect(document.querySelector('[role="status"]')?.textContent).toBe(t('paper.fastRead.translationFailed'));
    document.querySelector<HTMLButtonElement>('.paper-guide-language button:last-child')!.click();
    await Promise.resolve();
    selectActiveProjectManuscript(next.id);
    renderGuide();
    expect(run.mock.calls[1]![1].signal.aborted).toBe(true);
    finish();
    await flushMicrotasks();
    expect(document.querySelector('.pfr-title')?.textContent).toBe('第二篇论文');
    document.querySelector<HTMLButtonElement>('[data-subtab="outline"]')!.click();
    await flushMicrotasks();
    expect(document.querySelector('.pfr-outline-title')?.textContent).toContain('引言');
    const search = document.querySelector<HTMLInputElement>('.pfr-search-input')!;
    search.value = '引言';
    search.dispatchEvent(new Event('input'));
    expect(document.querySelectorAll('.pfr-outline-item:not([hidden])')).toHaveLength(1);
    document.querySelector<HTMLButtonElement>('[data-subtab="figures"]')!.click();
    await flushMicrotasks();
    expect(document.querySelector('.pfr-gallery-caption')?.textContent).toContain('路由概览');
  });

  it('ignores a late source response, supports retry and identifies obsolete lines', async ({ onTestFinished }) => {
    let finish!: (value: string) => void;
    const load = vi.spyOn(overviewClient, 'fetchProjectPaperSourceText')
      .mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }))
      .mockResolvedValueOnce(null)
      .mockResolvedValueOnce('Only one line.\n');
    onTestFinished(() => load.mockRestore());
    setActiveProjectPaper(makePaperOverview());
    renderGuide();
    const buttons = document.querySelectorAll<HTMLButtonElement>('button[data-source-file]');
    buttons[0]!.click();
    buttons[1]!.click();
    expect(load.mock.calls[0]![2]?.aborted).toBe(true);
    finish('Unrelated file');
    await flushMicrotasks();
    expect(document.querySelectorAll('.pfr-source-drawer')).toHaveLength(1);
    expect(document.querySelector('.pfr-source-code')?.textContent).toContain(t('paper.fastRead.sourceFailed'));
    document.querySelector<HTMLButtonElement>('.pfr-source-notice button')!.click();
    await flushMicrotasks();
    expect(document.querySelector('.pfr-source-notice')?.textContent).toBe(t('paper.fastRead.lineMissing', { line: 2 }));
    expect(document.querySelector('.pfr-source-code [data-highlight]')).toBeNull();
    document.activeElement!.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
    expect(document.querySelector('.pfr-source-drawer')).toBeNull();
    expect(document.activeElement).toBe(buttons[1]);
  });

  it('renders Paper Mode Fast-Read Guide across roadmap, outline, figures filter, checks, and inline LaTeX source inspector', async () => {
    const overview = makePaperOverview();
    mockFetchJson(url => {
      if (url.includes('/api/v4/paper/project-asset')) {
        return {
          contentType: 'text/plain; charset=utf-8',
          body: [
            '\\section{Method}',
            'We introduce a sparse block router.',
            '\\label{sec:method}',
            'Line 4 content',
          ].join('\n'),
        };
      }
      return { body: overview };
    });

    setActiveProjectPaper(overview, { manuscriptId: 'ms-main', guideView: 'roadmap' });

    const container = document.createElement('div');
    document.body.append(container);
    const rerender = () => {
      container.replaceChildren();
      const frag = document.createDocumentFragment();
      const rendered = renderProjectFastReadGuide(frag, {
        onRerender: rerender,
        onSwitchManuscript: () => {},
        onRefreshed: () => {},
      });
      expect(rendered).toBe(true);
      container.append(frag);
    };
    rerender();

    // Roadmap: 5 steps, toggling step checkbox marks completion
    expect(container.querySelectorAll('.pfr-step-card').length).toBe(5);
    const firstCheck = container.querySelector<HTMLInputElement>('.pfr-step-check');
    if (firstCheck) {
      firstCheck.checked = true;
      firstCheck.dispatchEvent(new Event('change'));
    }
    expect(getActiveProjectPaper()?.completedSteps.has('problem_and_claims')).toBe(true);

    // Click "Source" button (second action button in step 2) -> opens inline LaTeX source inspector
    const step2Card = container.querySelector<HTMLElement>('.pfr-step-card[data-step-id="method_and_figures"]');
    const step2Actions = step2Card?.querySelectorAll<HTMLButtonElement>('.pfr-step-actions button');
    expect(step2Actions?.length).toBe(2);
    step2Actions?.[1]?.click();
    await flushMicrotasks();

    const sourceDrawer = container.querySelector<HTMLElement>('.pfr-source-drawer');
    expect(sourceDrawer?.dataset.sourceFile).toBe('paper/sections/method.tex');
    const sourceLines = container.querySelectorAll<HTMLElement>('.pfr-source-line');
    expect(sourceLines.length).toBe(4);
    expect(sourceLines[1]?.dataset.highlight).toBe('true');
    expect(container.querySelector('.pfr-source-code')?.textContent).toContain('sparse block router');

    expect(sourceDrawer?.closest('.pfr-step-card')?.getAttribute('data-step-id')).toBe('method_and_figures');
    sourceDrawer?.querySelector('button')?.click();
    expect(container.querySelector('.pfr-source-drawer')).toBeNull();
    expect(document.activeElement?.textContent).toContain('method.tex:2');
    // Switch to Outline sub-tab
    container.querySelector<HTMLButtonElement>('.pfr-subtab[data-subtab="outline"]')?.click();
    expect(container.querySelectorAll('.pfr-outline-btn').length).toBe(3);
    container.querySelector<HTMLButtonElement>('.pfr-outline-item [data-source-file]')?.click();
    expect(container.querySelector('.pfr-outline-item .pfr-source-drawer')).not.toBeNull();

    // Switch to Figures & Tables sub-tab: figures render as gallery cards, tables render as compact rows
    container.querySelector<HTMLButtonElement>('.pfr-subtab[data-subtab="figures"]')?.click();
    expect(container.querySelector('.pfr-source-drawer')).toBeNull();
    expect(container.querySelectorAll('.pfr-gallery-card').length).toBe(2);
    expect(container.querySelectorAll('.pfr-table-row').length).toBe(1);
    const tablesBtn = container.querySelector<HTMLButtonElement>('.pfr-filter-btn[data-filter="table"]');
    tablesBtn?.click(); // Tables only
    expect(container.querySelectorAll('.pfr-gallery-card').length).toBe(0);
    expect(container.querySelectorAll('.pfr-table-row').length).toBe(1);
    expect(container.querySelector('.pfr-table-caption')?.textContent).toContain('6 long-context');

    // Switch to Checks & Review sub-tab
    container.querySelector<HTMLButtonElement>('.pfr-subtab[data-subtab="checks"]')?.click();
    expect(container.querySelectorAll('.pfr-issue-row').length).toBe(2);
    expect(container.querySelector('.pfr-issue-list')?.textContent).toContain('vaswani2025sparse');
  });

  it('re-renders same-URL figure PDF thumbnails when the manuscript revision changes', async ({ onTestFinished }) => {
    const originalGetContext = HTMLCanvasElement.prototype.getContext;
    const originalToDataURL = HTMLCanvasElement.prototype.toDataURL;
    let renderSerial = 0;
    const renderedUrls: string[] = [];
    const getDocument = vi.fn(({ url }: { url: string }) => {
      renderedUrls.push(url);
      const serial = ++renderSerial;
      const page = {
        getViewport: ({ scale = 1 }: { scale?: number }) => ({ width: 100 * scale, height: 140 * scale }),
        render: () => ({ promise: Promise.resolve(serial) }),
      };
      return {
        promise: Promise.resolve({ getPage: vi.fn(async () => page), destroy: vi.fn(async () => {}) }),
        destroy: vi.fn(async () => {}),
      };
    });
    registry.pdfjsLib = { getDocument, GlobalWorkerOptions: { workerSrc: '' } };
    HTMLCanvasElement.prototype.getContext = vi.fn(() => ({})) as unknown as typeof originalGetContext;
    HTMLCanvasElement.prototype.toDataURL = function toDataURL() {
      return `data:image/png;base64,render-${renderSerial}`;
    } as typeof originalToDataURL;
    class StubIntersectionObserver {
      constructor(
        private readonly callback: (entries: Array<{ isIntersecting: boolean; target: Element }>) => void,
      ) {}
      observe(target: Element): void {
        queueMicrotask(() => this.callback([{ isIntersecting: true, target }]));
      }
      unobserve(): void {}
      disconnect(): void {}
    }
    vi.stubGlobal('IntersectionObserver', StubIntersectionObserver);
    onTestFinished(() => {
      HTMLCanvasElement.prototype.getContext = originalGetContext;
      HTMLCanvasElement.prototype.toDataURL = originalToDataURL;
    });

    const figurePdf = '/api/v4/paper/project-asset?project=deadbeef00001111&file=paper%2Ffigures%2Fplot.pdf';
    const figure = {
      kind: 'figure',
      index: 1,
      label: 'fig:plot',
      caption: 'Plot of same-URL vector figure.',
      section: '2 Method',
      asset_rel_path: 'paper/figures/plot.pdf',
      file_url: figurePdf,
      previewable: false,
      source_file: 'paper/sections/method.tex',
      line: 4,
      page_hint: 3,
    };
    const manuscript = makeManuscript({
      id: 'ms-figure',
      figures: [figure],
      figure_count: 1,
      compiled_at_ms: 1_000,
    });
    const overview = makePaperOverview([manuscript]);
    let current = overview;
    mockFetchJson(() => ({ body: current }));

    const host = document.createElement('div');
    document.body.append(host);
    const showcase = createProjectPaperShowcase({
      projectPath: overview.project_path,
      variant: 'world',
      attachTo: host,
    });
    onTestFinished(() => showcase.destroy());
    await vi.waitFor(() => expect(showcase.el.querySelector('.pps-title')?.textContent).toBe(manuscript.title));
    showcase.el.querySelector<HTMLButtonElement>('[data-showcase-tab="figures"]')!.click();
    await vi.waitFor(() => expect(showcase.el.querySelector('.pps-fig-thumb-img')).not.toBeNull());
    const firstShowcaseSrc = showcase.el.querySelector<HTMLImageElement>('.pps-fig-thumb-img')!.src;
    expect(renderedUrls.filter(url => url.includes('plot.pdf'))).toHaveLength(1);

    current = makePaperOverview([{ ...manuscript, compiled_at_ms: 2_000 }]);
    showcase.refresh(true);
    await vi.waitFor(() => expect(renderedUrls.filter(url => url.includes('plot.pdf'))).toHaveLength(2));
    await vi.waitFor(() => {
      expect(showcase.el.querySelector<HTMLImageElement>('.pps-fig-thumb-img')?.src).not.toBe(firstShowcaseSrc);
    });

    clearPaperProjectOverviewCaches();
    const guideFigure = {
      ...figure,
      file_url: '/api/v4/paper/project-asset?project=deadbeef00001111&file=paper%2Ffigures%2Fplot-guide.pdf',
      asset_rel_path: 'paper/figures/plot-guide.pdf',
    };
    const guideManuscript = makeManuscript({
      id: 'ms-guide-figure',
      figures: [guideFigure],
      figure_count: 1,
      compiled_at_ms: 3_000,
    });
    const guideOverview = makePaperOverview([guideManuscript]);
    setActiveProjectPaper(guideOverview, { manuscriptId: guideManuscript.id, guideView: 'figures' });
    const renderGuideToBody = () => {
      document.body.replaceChildren();
      const fragment = document.createDocumentFragment();
      renderProjectFastReadGuide(fragment, { onRerender() {}, onSwitchManuscript() {}, onRefreshed() {} });
      document.body.append(fragment);
    };
    renderGuideToBody();
    await vi.waitFor(() => expect(document.querySelector('.pfr-gallery-media img')).not.toBeNull());
    const firstGuideSrc = document.querySelector<HTMLImageElement>('.pfr-gallery-media img')!.src;
    expect(renderedUrls.filter(url => url.includes('plot-guide.pdf'))).toHaveLength(1);

    setActiveProjectPaper(
      makePaperOverview([{ ...guideManuscript, compiled_at_ms: 4_000 }]),
      { manuscriptId: guideManuscript.id, guideView: 'figures' },
    );
    renderGuideToBody();
    await vi.waitFor(() => expect(renderedUrls.filter(url => url.includes('plot-guide.pdf'))).toHaveLength(2));
    await vi.waitFor(() => {
      expect(document.querySelector<HTMLImageElement>('.pfr-gallery-media img')?.src).not.toBe(firstGuideSrc);
    });
  });

  it('renders Project Papers quick-switcher in Paper Mode library and bridges directly into active session', async () => {
    const projectSummary: PaperProjectSummary = {
      project_id: 'deadbeef00001111',
      project_name: 'sparse-attn-paper',
      project_path: '/workspace/sparse-attn-paper',
      manuscript_id: 'ms-main',
      title: 'Sparse Attention for Long-Context Reasoning',
      venue_hint: 'NeurIPS 2026',
      compile_status: 'compiled',
      compiled_at_ms: 1_760_000_000_000,
      pdf_is_stale: false,
      pdf_url: '/api/v4/paper/project-asset?project=deadbeef00001111&file=paper%2Fmain.pdf',
      page_count: 10,
      figure_count: 2,
      table_count: 1,
      citation_count: 42,
      review_score: '7.5 / 10',
      open_blocker_count: 1,
      manuscript_count: 1,
    };
    mockFetchJson(url => {
      if (url.includes('/api/v4/paper/projects')) {
        return { body: { projects: [projectSummary] } };
      }
      return { body: {} };
    });

    const listEl = document.createElement('div');
    listEl.id = 'paperLibraryList';
    document.body.append(listEl);

    registry._paperLibrary = [];
    registry._paperFolders = [];
    registry._paperLibraryLoading = false;

    const handoffCalls: ProjectPaperHandoff[] = [];
    registry.paperMode = true;
    registry._applyProjectPaperHandoff = (h: ProjectPaperHandoff) => {
      handoffCalls.push(h);
    };

    await loadPaperProjects(true);
    renderPaperLibrary();

    const projectBtn = listEl.querySelector<HTMLButtonElement>('.paper-proj-item');
    expect(projectBtn).not.toBeNull();
    expect(projectBtn?.textContent).toContain('Sparse Attention for Long-Context Reasoning');
    expect(projectBtn?.querySelector('.paper-proj-blocker')?.textContent).toBe('1');

    projectBtn?.click();
    expect(handoffCalls).toHaveLength(1);
    expect(handoffCalls[0]).toMatchObject({
      projectPath: '/workspace/sparse-attn-paper',
      projectId: 'deadbeef00001111',
      manuscriptId: 'ms-main',
      tab: 'overview',
    });

    // When NOT in Paper Mode, openProjectInPaperMode queues pending handoff cleanly
    registry.paperMode = false;
    openProjectInPaperMode({ projectPath: '/workspace/sparse-attn-paper', page: 5 });
    expect(consumePendingProjectHandoff()).toMatchObject({
      projectPath: '/workspace/sparse-attn-paper',
      page: 5,
    });
  });

  it('mounts PDF page navigation controls and guards zoom slider against NaN/invalid inputs', () => {
    document.body.innerHTML = `
      <div id="paperModeContainer">
        <div class="paper-pdf-toolbar">
          <input id="paperZoomSlider" type="range" value="100" />
          <input id="paperZoomLevel" type="text" value="100%" />
        </div>
      </div>
    `;

    registry._paperScale = 1.25;
    registry._paperTotalPages = 12;

    syncPageNavUI();
    const nav = document.querySelector('.paper-pdf-page-nav');
    expect(nav).not.toBeNull();
    expect(nav?.querySelector('.paper-pdf-page-total')?.textContent).toBe('/ 12');
    expect(nav?.querySelector<HTMLButtonElement>('[data-paper-page-action="prev"]')?.disabled).toBe(true);
    expect(nav?.querySelector<HTMLButtonElement>('[data-paper-page-action="next"]')?.disabled).toBe(false);

    // NaN or <= 0 zoom input restores valid UI without corrupting scale
    paperSetScaleFromSlider('not-a-number');
    expect((document.getElementById('paperZoomLevel') as HTMLInputElement).value).toBe('125%');

    // Out-of-bounds scale clamps cleanly on UI sync
    registry._paperScale = 99;
    syncZoomUI();
    expect((document.getElementById('paperZoomLevel') as HTMLInputElement).value).toBe('400%');
    registry._paperScale = 0.01;
    syncZoomUI();
    expect((document.getElementById('paperZoomLevel') as HTMLInputElement).value).toBe('25%');
  });

  it('classifies multi-paper projects into distinct real papers, grouped revisions, and auxiliary figures/templates', () => {
    const sharedC4lAbs = 'A sufficiently long unique abstract about counterfactually verified delegation credit in reinforcement learning for tool-using agents across multiple benchmarks.';
    const sharedMainAbs = 'A sufficiently long unique abstract about dependency structure and information sufficiency in multi-round tool-using agents across closed and open families.';
    const overview: PaperProjectOverview = {
      project_id: '0db6ad439c8afc90',
      project_name: 'parallel-restored',
      project_path: '/mnt/rangehow/parallel-restored',
      is_paper_project: true,
      primary_manuscript_id: 'p-acl',
      scanned_at_ms: 1,
      manuscripts: [
        makeManuscript({ id: 'p-acl', title: 'Parallel Width Is a Symptom', main_tex_path: 'paper/acl2027/main.tex', venue_hint: 'ACL', page_count: 17 }),
        makeManuscript({ id: 'fig-1', title: 'figures', main_tex_path: 'paper/acl2027/figures/fig1_paradigm.tex', page_count: 1, sections: [], figure_count: 0, table_count: 0, citation_count: 0, abstract_text: '' }),
        makeManuscript({ id: 'p3-acl', title: 'Delegation Is a System Decision', main_tex_path: 'paper3/acl2027/main.tex', venue_hint: 'ACL', page_count: 14, abstract_text: 'Different abstract about orchestrator-only roots and runtime-gated verification in agent systems.' }),
        makeManuscript({ id: 'p-icml', title: 'paper', main_tex_path: 'paper/main.tex', venue_hint: 'ICML', page_count: 40, abstract_text: sharedMainAbs }),
        makeManuscript({ id: 'p-anon', title: 'anonymous_submission', main_tex_path: 'paper/anonymous_submission/main.tex', venue_hint: 'ICML', compile_status: 'source_only', pdf_url: null, page_count: 0, abstract_text: sharedMainAbs }),
        makeManuscript({ id: 'c4l-main', title: 'Paying for Delegation', main_tex_path: 'c4l/paper/main.tex', venue_hint: 'ICML', page_count: 12, abstract_text: sharedC4lAbs }),
        makeManuscript({ id: 'c4l-icml', title: 'paper', main_tex_path: 'c4l/paper/main_icml.tex', venue_hint: 'ICML', page_count: 1, abstract_text: sharedC4lAbs }),
        makeManuscript({ id: 'tpl-1', title: 'icml2027', main_tex_path: 'docs/vendor/icml2027/example_paper.tex', page_count: 1 }),
        makeManuscript({ id: 'supp-dup', title: 'paper', main_tex_path: 'supplementary/out/analysis/paper/main.tex', compile_status: 'source_only', pdf_url: null, page_count: 0, abstract_text: sharedMainAbs }),
      ],
    };

    const classified = classifyProjectManuscripts(overview);
    // 4 distinct real papers remain equal first-class peers (none demoted to draft)
    expect(classified.papers.map(g => g.primary.id)).toEqual(['p-acl', 'p3-acl', 'p-icml', 'c4l-main']);
    // Same-paper copies attach cleanly as variants under their parent paper
    expect(classified.papers.find(g => g.primary.id === 'p-icml')?.variants.map(v => v.id).sort()).toEqual(['p-anon', 'supp-dup']);
    expect(classified.papers.find(g => g.primary.id === 'c4l-main')?.variants.map(v => v.id)).toEqual(['c4l-icml']);
    // Standalone figure + vendor template go into collapsed auxiliary bucket
    expect(classified.auxiliary.map(a => a.id).sort()).toEqual(['fig-1', 'tpl-1']);
    expect(classified.orphanRevisions).toHaveLength(0);

    // Display titles stay honest and never leak absolute paths
    const genericDisplay = formatManuscriptDisplay(overview.manuscripts[3], 'parallel-restored');
    expect(genericDisplay.title).toBe('parallel-restored (ICML)');
    expect(genericDisplay.pathHint).toBe('paper/main.tex');
    const figDisplay = formatManuscriptDisplay(overview.manuscripts[1], 'parallel-restored');
    expect(figDisplay.title).toBe('fig1_paradigm');
    expect(formatManuscriptDisplay(overview.manuscripts[0], 'parallel-restored').title).toBe('Parallel Width Is a Symptom');
  });

  it('sanitizes broken LaTeX prose, deduplicates guide bullets, skips directory source paths, and dedups/sorts issues', () => {
    expect(formatPaperProse('A train$ $eval control ($0.7334$ vs.\\ $0.7797$, $q=0.5$).')).toBe(
      'A train · eval control (0.7334 vs. 0.7797, q=0.5).',
    );
    expect(formatPaperProse('table[t] Hit rate with q \\{0.1, 0.5\\} and t=7\\, \\(x\\).')).toBe(
      'Hit rate with q {0.1, 0.5} and t=7 x.',
    );
    for (const file of ['paper3/acl2027/', 'paper/review.md', '../main.tex', 'paper/local.sty', '/main.tex']) {
      expect(isInspectableSourceFile(file)).toBe(false);
    }
    expect(isInspectableSourceFile('paper/sections/intro.tex')).toBe(true);

    const step = presentGuideStep({
      step: 1,
      id: 'problem_and_claims',
      title: 'Core Problem',
      summary: 'We report a negative result ($1.000$).',
      bullets: ['We report a negative result ($1.000$).', 'Distinct second claim.'],
      section_anchor: '',
      section_title: '',
      source_file: 'paper/sections/intro.tex',
      line: 1,
      page_hint: 1,
      asset_urls: [],
      status: 'ready',
    });
    expect(step.summary).toBe('We report a negative result ($1.000$).');
    expect(step.bullets).toEqual(['Distinct second claim.']);

    const infoOnlyReview = presentGuideStep({
      step: 5,
      id: 'open_review_items',
      title: 'Review',
      summary: '',
      bullets: ['Add tie before ref.'],
      section_anchor: '',
      section_title: '',
      source_file: '',
      line: null,
      page_hint: null,
      asset_urls: [],
      status: 'clean',
    });
    expect(infoOnlyReview.summary).toBe('');
    expect(infoOnlyReview.bullets).toEqual(['Add tie before ref.']);

    const sorted = normalizeCheckIssues([
      { severity: 'info', code: 'I1', message: 'Minor note', source_file: 'a.tex', line: 10, page_hint: 2, source: 'check' },
      { severity: 'warning', code: 'W1', message: 'Warn msg', source_file: 'a.tex', line: 5, page_hint: 1, source: 'check' },
      { severity: 'warning', code: 'W1', message: 'Warn msg', source_file: 'a.tex', line: 5, page_hint: 1, source: 'check' },
      { severity: 'error', code: 'E1', message: 'Blocker!', source_file: 'b.tex', line: 1, page_hint: 4, source: 'check' },
    ]);
    expect(sorted.map(i => i.code)).toEqual(['E1', 'W1', 'I1']);
  });

  it('prevents stale slow fetch from overwriting a cached project switch in showcase', async ({ onTestFinished }) => {
    const cover = vi.spyOn(overviewClient, 'renderPdfCoverThumbnail');
    onTestFinished(() => cover.mockRestore());
    const resolvers = new Map<string, (res: Response) => void>();
    const abortedSignals: string[] = [];
    const requests = mockProjectFetch((url, init) => {
      init?.signal?.addEventListener('abort', () => abortedSignals.push(url));
      return new Promise<Response>(resolve => {
        resolvers.set(url, resolve);
      });
    });

    const ovA = { ...makePaperOverview([makeManuscript({ id: 'a', title: 'Paper A' })]), project_id: 'aaaa000000000001', project_path: '/proj/a' };
    const pdfB = '/api/v4/paper/project-asset?project=bbbb000000000002&file=paper%2Fmain.pdf';
    const ovB = {
      ...makePaperOverview([makeManuscript({ id: 'b', title: 'Paper B', pdf_url: pdfB })]),
      project_id: 'bbbb000000000002',
      project_path: '/proj/b',
    };

    // Warm cache for B
    const warmB = fetchProjectPaperOverview('/proj/b');
    const keyB = [...resolvers.keys()].find(k => k.includes('proj%2Fb') || k.includes('L3Byb2ovYg'))!;
    resolvers.get(keyB)!(new Response(JSON.stringify(ovB), { status: 200, headers: { 'Content-Type': 'application/json' } }));
    await warmB;

    // Start slow fetch for A, then immediately switch to cached B
    const showcase = createProjectPaperShowcase({ projectPath: '/proj/a', variant: 'world' });
    onTestFinished(() => showcase.destroy());
    const keyA = [...resolvers.keys()].find(k => k !== keyB)!;
    showcase.setProjectPath('/proj/b');
    expect(abortedSignals).toContain(keyA);
    expect(showcase.el.querySelector('.pps-title')?.textContent).toBe('Paper B');

    // Late resolution of A must NOT overwrite B
    resolvers.get(keyA)!(new Response(JSON.stringify(ovA), { status: 200, headers: { 'Content-Type': 'application/json' } }));
    expect(cover).toHaveBeenCalledTimes(1);
    await expect(cover.mock.results[0].value).resolves.toBeNull();
    expect(requests).toHaveBeenCalledWith(expect.stringContaining(pdfB), expect.anything());
    expect([...resolvers.keys()]).toEqual([keyB, keyA]);
    expect(showcase.el.querySelector('.pps-title')?.textContent).toBe('Paper B');
    expect(showcase.el.querySelector('.pps-cover-sheet-title')?.textContent).toBe('Paper B');
  });

  it('isolates shared in-flight abort signals and avoids caching empty list on failure', async () => {
    let resolveReq!: (res: Response) => void;
    let callCount = 0;
    vi.stubGlobal('fetch', vi.fn((input: RequestInfo | URL) => {
      const url = typeof input === 'string' ? input : input instanceof URL ? input.toString() : input.url;
      callCount += 1;
      if (url.includes('/api/v4/paper/projects')) {
        if (callCount === 1) return Promise.resolve(new Response('err', { status: 500 }));
        return Promise.resolve(new Response(JSON.stringify({ projects: [{ project_id: '1', project_name: 'p', project_path: '/p', manuscript_id: 'm', title: 'T', venue_hint: null, compile_status: 'compiled', compiled_at_ms: null, pdf_is_stale: false, pdf_url: null, page_count: 5, figure_count: 0, table_count: 0, citation_count: 0, review_score: null, open_blocker_count: 0, manuscript_count: 1 }] }), { status: 200, headers: { 'Content-Type': 'application/json' } }));
      }
      return new Promise<Response>(r => { resolveReq = r; });
    }));

    // Failed list fetch does not poison cache with []
    expect(await fetchPaperProjectsList()).toEqual([]);
    expect((await fetchPaperProjectsList()).length).toBe(1);

    // Two waiters join the same overview fetch; aborting waiter A must not cancel waiter B
    const ctrlA = new AbortController();
    const ctrlB = new AbortController();
    const pA = fetchProjectPaperOverviewResult('/proj/shared', { signal: ctrlA.signal });
    const pB = fetchProjectPaperOverviewResult('/proj/shared', { signal: ctrlB.signal });
    ctrlA.abort();
    expect((await pA).status).toBe('aborted');
    resolveReq(new Response(JSON.stringify(makePaperOverview()), { status: 200, headers: { 'Content-Type': 'application/json' } }));
    const resB = await pB;
    expect(resB.status).toBe('ok');
  });

  it('scopes reading-guide progress per manuscript and fences refresh & rapid handoffs against project switches', async () => {
    const ms1 = makeManuscript({ id: 'm1', title: 'First Paper' });
    const ms2 = makeManuscript({ id: 'm2', title: 'Second Paper' });
    const ov1 = { ...makePaperOverview([ms1, ms2]), project_id: '1111000000000001', project_path: '/proj/1' };
    const ov2 = { ...makePaperOverview([makeManuscript({ id: 'm9', title: 'Other Project Paper' })]), project_id: '2222000000000002', project_path: '/proj/2' };

    setActiveProjectPaper(ov1, { manuscriptId: 'm1' });
    toggleFastReadStepCompleted('problem_and_claims');
    expect(getActiveProjectPaper()?.completedSteps.has('problem_and_claims')).toBe(true);

    selectActiveProjectManuscript('m2');
    expect(getActiveProjectPaper()?.completedSteps.has('problem_and_claims')).toBe(false);
    selectActiveProjectManuscript('m1');
    expect(getActiveProjectPaper()?.completedSteps.has('problem_and_claims')).toBe(true);

    // Refresh for ov1 aborted/ignored after switching to ov2
    const pending: Array<{ url: string; resolve: (r: Response) => void }> = [];
    mockProjectFetch(url => {
      return new Promise<Response>(resolve => pending.push({ url, resolve }));
    });

    const refreshP = refreshActiveProjectPaper();
    setActiveProjectPaper(ov2, { manuscriptId: 'm9' });
    pending[0].resolve(new Response(JSON.stringify(ov1), { status: 200, headers: { 'Content-Type': 'application/json' } }));
    expect(await refreshP).toBeNull();
    expect(getActiveProjectPaper()?.overview.project_id).toBe('2222000000000002');

    // Rapid applyProjectPaperHandoff: A resolves after B -> B stays active
    clearPaperProjectOverviewCaches();
    resetProjectPaperBridgeMemory();
    pending.length = 0;
    registry.paperMode = true;
    document.body.innerHTML = '<div id="paperPdfViewer"></div><div id="paperModeContainer"><div class="paper-pdf-toolbar"></div></div>';
    const hA = applyProjectPaperHandoff({ projectPath: '/proj/1' });
    const hB = applyProjectPaperHandoff({ projectPath: '/proj/2' });
    pending[1].resolve(new Response(JSON.stringify(ov2), { status: 200, headers: { 'Content-Type': 'application/json' } }));
    await hB;
    pending[0].resolve(new Response(JSON.stringify(ov1), { status: 200, headers: { 'Content-Type': 'application/json' } }));
    await hA;
    expect(getActiveProjectPaper()?.overview.project_id).toBe('2222000000000002');

    // showProjectSourceOnlyLanding clears stale page count & renders landing
    registry._paperTotalPages = 48;
    showProjectSourceOnlyLanding(makeManuscript({ compile_status: 'source_only', pdf_url: null, page_count: 0 }));
    expect(registry._paperTotalPages).toBe(0);
    expect(document.querySelector('[data-project-source-only="true"]')).not.toBeNull();
  });

  it('deduplicates concurrent fetchProjectPaperSourceText calls with isolated caller aborts and clears settled/aborted entries', async ({ onTestFinished }) => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    onTestFinished(() => warn.mockRestore());

    const pending: Array<{
      url: string;
      signal: AbortSignal | null | undefined;
      resolve: (res: Response) => void;
    }> = [];
    const fetchMock = vi.fn((input: RequestInfo | URL, init?: RequestInit) => new Promise<Response>((resolve, reject) => {
      const url = typeof input === 'string' ? input : input instanceof URL ? input.toString() : input.url;
      pending.push({ url, signal: init?.signal, resolve });
      const rejectAbort = () => reject(new DOMException('signal is aborted without reason', 'AbortError'));
      if (init?.signal?.aborted) {
        rejectAbort();
        return;
      }
      init?.signal?.addEventListener('abort', rejectAbort, { once: true });
    }));
    vi.stubGlobal('fetch', fetchMock);

    // Pre-aborted caller returns null without firing fetch
    const preAborted = new AbortController();
    preAborted.abort();
    await expect(fetchProjectPaperSourceText('/proj/paper', 'sections/a.tex', preAborted.signal)).resolves.toBeNull();
    expect(fetchMock).toHaveBeenCalledTimes(0);

    // Two concurrent normalized callers share one network fetch; aborting A leaves B resolving cleanly
    const ctrlA = new AbortController();
    const ctrlB = new AbortController();
    const pA = fetchProjectPaperSourceText('/proj/paper/', ' sections/a.tex ', ctrlA.signal);
    const pB = fetchProjectPaperSourceText('/proj/paper', 'sections/a.tex', ctrlB.signal);
    expect(fetchMock).toHaveBeenCalledTimes(1);
    ctrlA.abort();
    await expect(pA).resolves.toBeNull();
    expect(pending[0]!.signal?.aborted).toBe(false);
    pending[0]!.resolve(new Response('hello tex', { status: 200 }));
    await expect(pB).resolves.toBe('hello tex');

    // After completion, inflight entry is cleared so a follow-up issues a fresh fetch
    const pNext = fetchProjectPaperSourceText('/proj/paper', 'sections/a.tex');
    expect(fetchMock).toHaveBeenCalledTimes(2);
    pending[1]!.resolve(new Response('updated tex', { status: 200 }));
    await expect(pNext).resolves.toBe('updated tex');

    // Aborting ALL waiters aborts the underlying fetch and releases the inflight entry immediately
    const ctrlC = new AbortController();
    const ctrlD = new AbortController();
    const pC = fetchProjectPaperSourceText('/proj/paper', 'sections/b.tex', ctrlC.signal);
    const pD = fetchProjectPaperSourceText('/proj/paper', 'sections/b.tex', ctrlD.signal);
    expect(fetchMock).toHaveBeenCalledTimes(3);
    ctrlC.abort();
    expect(pending[2]!.signal?.aborted).toBe(false);
    ctrlD.abort();
    expect(pending[2]!.signal?.aborted).toBe(true);
    const pAfterAbort = fetchProjectPaperSourceText('/proj/paper', 'sections/b.tex');
    expect(fetchMock).toHaveBeenCalledTimes(4);
    await expect(pC).resolves.toBeNull();
    await expect(pD).resolves.toBeNull();
    pending[3]!.resolve(new Response('fresh b', { status: 200 }));
    await expect(pAfterAbort).resolves.toBe('fresh b');

    // After failure, inflight entry is cleared so retry issues a fresh fetch
    const pFail = fetchProjectPaperSourceText('/proj/paper', 'sections/c.tex');
    expect(fetchMock).toHaveBeenCalledTimes(5);
    pending[4]!.resolve(new Response('missing', { status: 404 }));
    await expect(pFail).resolves.toBeNull();
    const pRetry = fetchProjectPaperSourceText('/proj/paper', 'sections/c.tex');
    expect(fetchMock).toHaveBeenCalledTimes(6);
    pending[5]!.resolve(new Response('recovered c', { status: 200 }));
    await expect(pRetry).resolves.toBe('recovered c');
  });

  it('reads all layout geometry before writing scrollTop and scrollLeft in PdfReader.restore', async ({ onTestFinished }) => {
    const getCtx = vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockReturnValue({} as CanvasRenderingContext2D);
    onTestFinished(() => getCtx.mockRestore());
    vi.stubGlobal('requestAnimationFrame', vi.fn(() => 1));
    vi.stubGlobal('cancelAnimationFrame', vi.fn());

    const fakePage = {
      getViewport: ({ scale }: { scale: number }) => ({ width: 600 * scale, height: 800 * scale }),
      render: () => ({ promise: Promise.resolve(), cancel: vi.fn() }),
      getTextContent: async () => ({ items: [], styles: {} }),
      getAnnotations: async () => [],
      cleanup: vi.fn(),
    };
    const fakePdfJs = {
      getDocument: () => ({
        promise: Promise.resolve({
          numPages: 2,
          getPage: async () => fakePage,
          destroy: async () => {},
        }),
        destroy: async () => {},
      }),
      TextLayer: class {
        render() { return Promise.resolve(); }
        cancel() {}
      },
    } as unknown as PdfJsModule;

    const container = document.createElement('div');
    document.body.append(container);
    Object.defineProperty(container, 'clientWidth', { configurable: true, value: 500 });
    Object.defineProperty(container, 'clientHeight', { configurable: true, value: 700 });

    const reader = createPdfReader(container, { loadPdfJs: async () => fakePdfJs });
    onTestFinished(() => reader.destroy());
    await reader.load({
      id: 'doc-1',
      url: '/doc.pdf',
      initialView: { page: 1, fraction: 0, horizontal: 0.5, scale: 1, fit: false },
    });

    const ops: string[] = [];
    let scrollTop = 0;
    let scrollLeft = 20;
    Object.defineProperty(container, 'clientWidth', {
      configurable: true,
      get: () => { ops.push('read:container.clientWidth'); return 500; },
    });
    Object.defineProperty(container, 'clientHeight', {
      configurable: true,
      get: () => { ops.push('read:container.clientHeight'); return 700; },
    });
    Object.defineProperty(container, 'scrollTop', {
      configurable: true,
      get: () => { ops.push('read:container.scrollTop'); return scrollTop; },
      set: (value: number) => { ops.push('write:container.scrollTop'); scrollTop = value; },
    });
    Object.defineProperty(container, 'scrollLeft', {
      configurable: true,
      get: () => { ops.push('read:container.scrollLeft'); return scrollLeft; },
      set: (value: number) => { ops.push('write:container.scrollLeft'); scrollLeft = value; },
    });
    vi.spyOn(container, 'getBoundingClientRect').mockImplementation(() => {
      ops.push('read:container.rect');
      return { left: 100, width: 500, top: 0, height: 700, right: 600, bottom: 700, x: 100, y: 0, toJSON() { return {}; } } as DOMRect;
    });

    const tree = container.querySelector<HTMLElement>('.paper-reader-pages')!;
    const page2 = container.querySelector<HTMLElement>('.paper-reader-page[data-page="2"]')!;
    Object.defineProperty(tree, 'offsetTop', {
      configurable: true,
      get: () => { ops.push('read:tree.offsetTop'); return 16; },
    });
    Object.defineProperty(page2, 'offsetTop', {
      configurable: true,
      get: () => { ops.push('read:page.offsetTop'); return 820; },
    });
    vi.spyOn(page2, 'getBoundingClientRect').mockImplementation(() => {
      ops.push('read:page.rect');
      return { left: 40, width: 600, top: 0, height: 800, right: 640, bottom: 800, x: 40, y: 0, toJSON() { return {}; } } as DOMRect;
    });

    reader.goToPage(2, 0.25);

    const firstWrite = ops.findIndex(op => op.startsWith('write:'));
    expect(firstWrite).toBeGreaterThan(0);
    for (let i = firstWrite; i < ops.length; i++) {
      expect(ops[i]!.startsWith('read:')).toBe(false);
    }
    expect(scrollTop).toBe(1036);
    expect(scrollLeft).toBe(10);
  });

  it('defers Fast-Read Guide highlight scroll to one requestAnimationFrame, guards abort, avoids duplicate scrollIntoView, and falls back synchronously without rAF', async ({ onTestFinished }) => {
    const frames = new Map<number, FrameRequestCallback>();
    let nextFrameId = 1;
    vi.stubGlobal('requestAnimationFrame', vi.fn((cb: FrameRequestCallback) => {
      const id = nextFrameId++;
      frames.set(id, cb);
      return id;
    }));
    const cancelRaf = vi.fn((id: number) => { frames.delete(id); });
    vi.stubGlobal('cancelAnimationFrame', cancelRaf);

    const origScrollIntoView = HTMLElement.prototype.scrollIntoView;
    const scrollIntoView = vi.fn();
    HTMLElement.prototype.scrollIntoView = scrollIntoView;
    onTestFinished(() => { HTMLElement.prototype.scrollIntoView = origScrollIntoView; });

    let resolveSource!: (value: string) => void;
    const load = vi.spyOn(overviewClient, 'fetchProjectPaperSourceText')
      .mockImplementation(() => new Promise<string>(resolve => { resolveSource = resolve; }));
    onTestFinished(() => load.mockRestore());

    setActiveProjectPaper(makePaperOverview());
    renderGuide();
    const button = document.querySelector<HTMLButtonElement>('button[data-source-file]')!;
    button.click();
    await Promise.resolve();
    expect(scrollIntoView).toHaveBeenCalledTimes(1);

    const box = document.querySelector<HTMLElement>('.pfr-source-code')!;
    let clientHeightReads = 0;
    let scrollTopWrites = 0;
    let boxScrollTop = 0;
    Object.defineProperty(box, 'clientHeight', {
      configurable: true,
      get: () => { clientHeightReads++; return 100; },
    });
    Object.defineProperty(box, 'scrollTop', {
      configurable: true,
      get: () => boxScrollTop,
      set: (value: number) => { scrollTopWrites++; boxScrollTop = value; },
    });

    resolveSource('line 1\nline 2\nline 3\n');
    await Promise.resolve();
    await Promise.resolve();

    const highlighted = box.querySelector<HTMLElement>('[data-highlight]')!;
    expect(highlighted).not.toBeNull();
    expect(clientHeightReads).toBe(0);
    expect(scrollTopWrites).toBe(0);
    expect(frames.size).toBe(1);
    expect(scrollIntoView).toHaveBeenCalledTimes(1);

    Object.defineProperty(highlighted, 'offsetTop', { configurable: true, value: 200 });
    Object.defineProperty(highlighted, 'offsetHeight', { configurable: true, value: 20 });
    const [frameId, runFrame] = [...frames.entries()][0]!;
    frames.delete(frameId);
    runFrame(16);

    expect(boxScrollTop).toBe(160);
    expect(scrollTopWrites).toBe(1);
    expect(scrollIntoView).toHaveBeenCalledTimes(1);

    // Disposing/aborting before the rAF runs cancels it and keeps invoking the callback a no-op
    button.click(); // close
    button.click(); // reopen
    await Promise.resolve();
    const box2 = document.querySelector<HTMLElement>('.pfr-source-code')!;
    let box2Writes = 0;
    Object.defineProperty(box2, 'scrollTop', {
      configurable: true,
      get: () => 0,
      set: () => { box2Writes++; },
    });
    resolveSource('line 1\nline 2\n');
    await Promise.resolve();
    await Promise.resolve();
    expect(frames.size).toBe(1);
    const [abortedId, abortedCb] = [...frames.entries()][0]!;
    disposeProjectFastReadGuide();
    expect(cancelRaf).toHaveBeenCalledWith(abortedId);
    abortedCb(32);
    expect(box2Writes).toBe(0);

    // When panel was detached during initial microtask, scrollIntoView still runs once after attaching & focusing
    scrollIntoView.mockClear();
    setActiveProjectPaper(makePaperOverview());
    openActiveProjectSource('paper/sections/intro.tex', 2);
    const detachedFrag = document.createDocumentFragment();
    renderProjectFastReadGuide(detachedFrag, { onRerender() {}, onSwitchManuscript() {}, onRefreshed() {} });
    await Promise.resolve();
    expect(scrollIntoView).toHaveBeenCalledTimes(0);
    document.body.replaceChildren(detachedFrag);
    document.querySelector<HTMLButtonElement>('.pfr-source-drawer button')!.focus();
    resolveSource('line 1\nline 2\n');
    await Promise.resolve();
    await Promise.resolve();
    for (const cb of [...frames.values()]) cb(48);
    frames.clear();
    expect(scrollIntoView).toHaveBeenCalledTimes(1);

    // Falls back synchronously when requestAnimationFrame is unavailable
    vi.stubGlobal('requestAnimationFrame', undefined);
    setActiveProjectPaper(makePaperOverview());
    renderGuide();
    document.querySelector<HTMLButtonElement>('button[data-source-file]')!.click();
    await Promise.resolve();
    const syncBox = document.querySelector<HTMLElement>('.pfr-source-code')!;
    let syncWrites = 0;
    Object.defineProperty(syncBox, 'scrollTop', {
      configurable: true,
      get: () => 0,
      set: () => { syncWrites++; },
    });
    resolveSource('line 1\nline 2\n');
    await Promise.resolve();
    await Promise.resolve();
    expect(syncWrites).toBe(1);
  });
  it('renders backend submission readiness (red/green/unknown), simulated review and next actions without computing verdicts in the browser', async () => {
    const baseReadiness = {
      venue: 'ICML 2026',
      year: 2026,
      verdict: 'red',
      reasons: [
        '2 blocking error(s), 0 warning(s) from source/LaTeX/review checks',
        'venue policy failed for ICML 2026: 1 error(s), 0 warning(s)',
      ],
      blocking_gaps: ['venue.layout: ICML requires two-column layout'],
      next_actions: ['Resolve 2 blocking check error(s)', 'Fix venue conformance for ICML 2026'],
      gate_summary: {
        blockers: 2,
        warnings: 0,
        passed_checks: false,
        compile_status: 'compiled',
        has_source_checks: true,
      },
      venue_policy: {
        venue: 'ICML 2026',
        stage: 'submission',
        paper_type: 'long',
        passed: false,
        page_limit: 8,
        errors: ['venue.layout: ICML requires two-column layout'],
        warnings: [],
      },
      simulated_review: {
        simulated: true,
        source: 'paper_review_receipt',
        venue: 'NeurIPS',
        overall_score: '3/10',
        decision: 'reject',
        summary: 'The core claim is unsupported by the ablation.',
        axes: {},
        revision_plan: '',
        weaknesses: ['Main ablation table is missing.'],
      },
      user_override: null,
    };
    const redMs = makeManuscript({ id: 'ms-red', venue_hint: 'ICML 2026', pdf_url: null, pdf_rel_path: null, compile_status: 'source_only' });
    redMs.submission_readiness = baseReadiness;
    const greenMs = makeManuscript({ id: 'ms-green', pdf_url: null, pdf_rel_path: null, compile_status: 'source_only' });
    greenMs.submission_readiness = {
      ...baseReadiness,
      verdict: 'green',
      reasons: ['0 blocking error(s), 0 warning(s)', 'venue policy passed'],
      blocking_gaps: [],
      next_actions: ['Ready for ICML 2026'],
      gate_summary: { ...baseReadiness.gate_summary, blockers: 0, passed_checks: true },
      simulated_review: null,
    };
    const unknownMs = makeManuscript({ id: 'ms-unknown', pdf_url: null, pdf_rel_path: null, compile_status: 'source_only' });
    // Missing readiness must render unknown, never green.
    expect(submissionVerdictState(unknownMs).verdict).toBe('unknown');
    expect(submissionVerdictState(greenMs).verdict).toBe('green');
    expect(submissionVerdictState(redMs).verdict).toBe('red');

    const overview = makePaperOverview([redMs, greenMs, unknownMs]);
    mockFetchJson(() => ({ body: overview }));
    const host = document.createElement('div');
    document.body.append(host);
    const showcase = createProjectPaperShowcase({ projectPath: overview.project_path, variant: 'world', attachTo: host });
    await flushMicrotasks();

    // Red verdict + simulated review + honest gaps render from backend fields.
    expect(showcase.el.querySelector('.pps-readiness-pill[data-verdict="red"]')?.textContent)
      .toContain(t('paper.submission.verdictRed'));
    showcase.el.querySelector<HTMLButtonElement>('[data-showcase-tab="checks"]')!.click();
    const panel = showcase.el.querySelector('.pps-readiness')!;
    expect(panel.getAttribute('data-verdict')).toBe('red');
    expect(panel.textContent).toContain(t('paper.submission.simulatedBadge'));
    expect(panel.textContent).toContain('3/10');
    expect(panel.textContent).toContain('reject');
    expect(panel.textContent).toContain('The core claim is unsupported by the ablation.');
    expect(panel.textContent).toContain('Main ablation table is missing.');
    expect(panel.textContent).toContain('venue.layout: ICML requires two-column layout');
    expect(panel.textContent).toContain('Resolve 2 blocking check error(s)');
    showcase.destroy();

    // Unknown manuscript (no backend readiness) never renders green.
    clearPaperProjectOverviewCaches();
    const unknownOverview = makePaperOverview([unknownMs]);
    mockFetchJson(() => ({ body: unknownOverview }));
    const host2 = document.createElement('div');
    document.body.append(host2);
    const showcase2 = createProjectPaperShowcase({ projectPath: unknownOverview.project_path, variant: 'world', attachTo: host2 });
    await flushMicrotasks();
    const pill = showcase2.el.querySelector('.pps-readiness-pill')!;
    expect(pill.getAttribute('data-verdict')).toBe('unknown');
    expect(pill.textContent).toContain(t('paper.submission.verdictUnknown'));
    expect(showcase2.el.querySelector('.pps-readiness-pill[data-verdict="green"]')).toBeNull();
    showcase2.destroy();
  });

  it('confirms force submit with a reason, posts the backend override, and keeps the honest red verdict', async () => {
    const redMs = makeManuscript({ id: 'ms-red', venue_hint: 'ICML 2026', pdf_url: null, pdf_rel_path: null, compile_status: 'source_only' });
    redMs.submission_readiness = {
      venue: 'ICML 2026',
      year: 2026,
      verdict: 'red',
      reasons: ['venue policy failed for ICML 2026: 1 error(s), 0 warning(s)'],
      blocking_gaps: ['venue.layout: ICML requires two-column layout'],
      next_actions: ['Fix venue conformance for ICML 2026'],
      gate_summary: { blockers: 1, warnings: 0, passed_checks: false, compile_status: 'compiled', has_source_checks: true },
      venue_policy: null,
      simulated_review: null,
      user_override: null,
    };
    const overview = makePaperOverview([redMs]);
    const posts: Array<{ url: string; method: string; body: Record<string, unknown> }> = [];
    mockProjectFetch(async (url, init) => {
      const method = (init?.method || 'GET').toUpperCase();
      if (url.includes('/paper-submission-override')) {
        const body = JSON.parse(String(init?.body ?? '{}')) as Record<string, unknown>;
        posts.push({ url, method, body });
        if (body.force_submit === true) {
          redMs.submission_readiness = {
            ...redMs.submission_readiness!,
            user_override: { force_submit: true, reason: String(body.reason ?? ''), updated_at_ms: 1 },
          };
        } else {
          redMs.submission_readiness = { ...redMs.submission_readiness!, user_override: null };
        }
        return new Response(JSON.stringify({
          manuscript_id: body.manuscript_id,
          user_override: redMs.submission_readiness.user_override,
        }), { status: 200, headers: { 'Content-Type': 'application/json' } });
      }
      return new Response(JSON.stringify(overview), { status: 200, headers: { 'Content-Type': 'application/json' } });
    });
    const confirm = vi.fn(() => true);
    const prompt = vi.fn(() => '紧急截止，先投出去（投炸弹）');
    vi.stubGlobal('confirm', confirm);
    vi.stubGlobal('prompt', prompt);

    const host = document.createElement('div');
    document.body.append(host);
    const showcase = createProjectPaperShowcase({ projectPath: overview.project_path, variant: 'world', attachTo: host });
    await flushMicrotasks();
    showcase.el.querySelector<HTMLButtonElement>('[data-showcase-tab="checks"]')!.click();
    const forceBtn = showcase.el.querySelector<HTMLButtonElement>('[data-action="paper-submission-override"]')!;
    expect(forceBtn.textContent).toContain(t('paper.submission.forceSubmit'));
    forceBtn.click();
    await flushMicrotasks();
    await flushMicrotasks();

    expect(confirm).toHaveBeenCalledWith(t('paper.submission.forceSubmitConfirm'));
    expect(prompt).toHaveBeenCalledWith(t('paper.submission.forceSubmitReasonPrompt'));
    expect(posts).toHaveLength(1);
    expect(posts[0]!.method).toBe('POST');
    expect(posts[0]!.url).toContain('/api/v4/projects/deadbeef00001111/paper-submission-override');
    expect(posts[0]!.body).toMatchObject({
      manuscript_id: 'ms-red',
      force_submit: true,
      reason: '紧急截止，先投出去（投炸弹）',
    });

    // After the refresh the override is shown while the honest red verdict stays.
    const refreshed = showcase.el.querySelector('.pps-readiness')!;
    expect(refreshed.getAttribute('data-verdict')).toBe('red');
    expect(refreshed.textContent).toContain(t('paper.submission.overrideRecorded'));
    expect(refreshed.textContent).toContain('紧急截止，先投出去（投炸弹）');
    expect(refreshed.textContent).toContain(t('paper.submission.verdictKept', { verdict: t('paper.submission.verdictRed') }));
    expect(showcase.el.querySelector('.pps-readiness-pill[data-verdict="red"]')?.textContent)
      .toContain(t('paper.submission.overrideBadge'));
    showcase.destroy();
  });

  it('cancelling the force-submit confirmation or leaving the reason empty posts nothing', async () => {
    const redMs = makeManuscript({ id: 'ms-red', pdf_url: null, pdf_rel_path: null, compile_status: 'source_only' });
    redMs.submission_readiness = {
      venue: 'ICML 2026',
      year: 2026,
      verdict: 'red',
      reasons: ['venue policy failed'],
      blocking_gaps: ['venue.layout: requires two-column layout'],
      next_actions: ['Fix venue conformance'],
      gate_summary: { blockers: 1, warnings: 0, passed_checks: false, compile_status: 'compiled', has_source_checks: true },
      venue_policy: null,
      simulated_review: null,
      user_override: null,
    };
    const overview = makePaperOverview([redMs]);
    let postCount = 0;
    mockProjectFetch(async (url, init) => {
      if (url.includes('/paper-submission-override') && (init?.method || '').toUpperCase() === 'POST') {
        postCount += 1;
        return new Response(JSON.stringify({ manuscript_id: 'ms-red', user_override: null }), {
          status: 500,
          headers: { 'Content-Type': 'application/json' },
        });
      }
      return new Response(JSON.stringify(overview), { status: 200, headers: { 'Content-Type': 'application/json' } });
    });
    vi.stubGlobal('confirm', vi.fn(() => false));
    vi.stubGlobal('prompt', vi.fn(() => 'should not be used'));
    const host = document.createElement('div');
    document.body.append(host);
    const showcase = createProjectPaperShowcase({ projectPath: overview.project_path, variant: 'world', attachTo: host });
    await flushMicrotasks();
    showcase.el.querySelector<HTMLButtonElement>('[data-showcase-tab="checks"]')!.click();
    const forceBtn = showcase.el.querySelector<HTMLButtonElement>('[data-action="paper-submission-override"]')!;
    forceBtn.click();
    await flushMicrotasks();
    expect(postCount).toBe(0);

    vi.stubGlobal('confirm', vi.fn(() => true));
    vi.stubGlobal('prompt', vi.fn(() => '   '));
    forceBtn.click();
    await flushMicrotasks();
    expect(postCount).toBe(0);
    expect(showcase.el.querySelector('.pps-readiness-error')?.textContent)
      .toBe(t('paper.submission.forceSubmitReasonRequired'));
    showcase.destroy();
  });

  it('prefers green accepted venue variant over compiled red main.tex in the same directory', () => {
    const sharedAbs = 'A sufficiently long unique abstract about frozen-referee counterfactual delegation credit in reinforcement learning for tool-using agents.';
    const redMain = makeManuscript({
      id: 'c4l-red-main',
      title: 'Paying for Delegation',
      main_tex_path: 'c4l/paper/main.tex',
      pdf_rel_path: 'c4l/paper/main.pdf',
      compile_status: 'compiled',
      page_count: 21,
      abstract_text: sharedAbs,
    });
    redMain.submission_readiness = {
      venue: 'ICML',
      year: 2027,
      verdict: 'red',
      reasons: ['venue policy failed'],
      blocking_gaps: ['venue.layout'],
      next_actions: [],
      gate_summary: { blockers: 1, warnings: 0, passed_checks: false, compile_status: 'compiled', has_source_checks: true },
      venue_policy: null,
      simulated_review: null,
      user_override: null,
    };
    const greenIcml = makeManuscript({
      id: 'c4l-green-icml',
      title: 'When Does Delegation Credit Work?',
      main_tex_path: 'c4l/paper/main_icml.tex',
      pdf_rel_path: 'c4l/paper/main_icml.pdf',
      compile_status: 'compiled',
      page_count: 10,
      abstract_text: sharedAbs,
    });
    greenIcml.submission_readiness = {
      venue: 'ICML 2027',
      year: 2027,
      verdict: 'green',
      reasons: ['multi-model CCF-A panel accepted'],
      blocking_gaps: [],
      next_actions: [],
      gate_summary: { blockers: 0, warnings: 0, passed_checks: true, compile_status: 'compiled', has_source_checks: true },
      venue_policy: null,
      simulated_review: null,
      multi_model_panel: {
        schema: 'tofu.paper.panel-review/v1',
        venue: 'icml',
        consensus_decision: 'accept',
        accepted_ccfa: true,
        unbiased_multi_model: true,
        independent_model_count: 2,
        distinct_creator_families: ['google', 'opencode'],
        mean_venue_overall: 7.0,
        ac_venue_overall: 7.0,
        scale_max: 10.0,
        pdf_sha256: '4dbabe3066fa',
        fatal_flaws: [],
        blocking_gaps: [],
      },
      user_override: null,
    };

    const overview = makePaperOverview([redMain, greenIcml]);
    overview.primary_manuscript_id = null;
    const classified = classifyProjectManuscripts(overview);
    expect(classified.papers).toHaveLength(1);
    expect(classified.papers[0]!.primary.id).toBe('c4l-green-icml');
    expect(classified.papers[0]!.variants.map(v => v.id)).toEqual(['c4l-red-main']);
  });

});
