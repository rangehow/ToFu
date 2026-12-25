// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { featureRegistry } from '../../feature-registry';
import { resetProjectPaperBridgeMemory, setActiveProjectPaper } from './project-bridge';
import { clearPaperProjectOverviewCaches, type PaperManuscriptOverview, type PaperProjectOverview } from './project-overview-client';
import { destroyPaperQA, sendPaperQuestion } from './qa';
import { resetAllReportViews } from './report-task-transport';
import { generatePaperReport } from './report-runtime';
import { bindProjectManuscript } from './library';
import {
  leavePaperWorkbench,
  mountPaperWorkbench,
  openPaperWorkbench,
  renderPaperWorkbench,
} from './workbench';

const state = featureRegistry as Record<string, unknown>;
const savedState = { ...state };
function manuscript(id: string): PaperManuscriptOverview {
  return {
    id, title: 'Results of ' + id, authors: [], venue_hint: null, abstract_text: 'Abstract of ' + id,
    main_tex_path: id + '/main.tex', source_files: [], pdf_rel_path: id + '/main.pdf',
    pdf_url: '/' + id + '/main.pdf', compile_status: 'compiled', compiled_at_ms: null,
    pdf_is_stale: false, page_count: 10, word_count: 1010, figure_count: 0, table_count: 0,
    citation_count: 0, bib_entry_count: 0, sections: [], figures: [], reading_guide: [],
    check_health: { review_score: null, review_venue: null, review_summary: null,
      open_blocker_count: 0, warning_count: 0, passed_checks: true, issues: [] },
    recent_changes: { is_git_repo: false, summary: '', changed_files: [], recent_commits: [] },
  };
}
const project: PaperProjectOverview = {
  project_id: 'paper-project', project_path: '/papers', project_name: 'Research', is_paper_project: true,
  primary_manuscript_id: 'first', scanned_at_ms: 1, manuscripts: [manuscript('first'), manuscript('second')],
};
const switchManuscript = () => {
  document.querySelector<HTMLButtonElement>('.paper-ms-picker-trigger')!.click();
  document.querySelector<HTMLButtonElement>('[data-manuscript-id="second"]')!.click();
};
const views = ['report', 'review', 'rebuttal'].map(kind => ({
  kind, cache: '', stream: {} as object | null, containerId: kind + '-content',
}));

describe('project manuscript isolation', () => {
  beforeEach(() => {
    document.body.innerHTML = '<section id="paperModeContainer"><div class="paper-tabs"></div></section>'
      + '<textarea id="paperQAInput"></textarea>'
      + views.map(view => '<div id="' + view.containerId + '">Old report</div>').join('');
    for (const view of views) Object.assign(view, { cache: 'Old report', stream: { paperId: '' } });
    Object.assign(state, {
      paperMode: true, _activePaperId: '', _paperActiveTab: 'overview', _paperParsedText: 'Old manuscript',
      _paperHash: 'deadbeef00001111', _paperQAHistory: [{ role: 'user', content: 'Old question' }],
      _paperReportCache: 'Old report', _paperReviewCache: 'Old review', _paperReviewVenue: 'old',
      _paperImages: ['old.png'], _paperQAStreaming: false, _paperQAAbort: new AbortController(),
      _reportView: (kind: string) => views.find(view => view.kind === kind),
      _resetAllReportViews: resetAllReportViews, _resetReportSnapshots: vi.fn(),
      _destroyPaperQA: destroyPaperQA, _loadPaperPdf: vi.fn(), _destroyPaperPdfViewer: vi.fn(),
      _renderPaperLibrary: vi.fn(),
    });
    setActiveProjectPaper(project);
    mountPaperWorkbench();
    renderPaperWorkbench();
  });
  afterEach(() => {
    leavePaperWorkbench();
    resetProjectPaperBridgeMemory();
    destroyPaperQA();
    clearPaperProjectOverviewCaches();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
    document.body.replaceChildren();
    for (const key of Object.keys(state)) if (!(key in savedState)) delete state[key];
    Object.assign(state, savedState);
  });

  it('requests a review by authorized manuscript and hash, never retrying with the project synopsis', async () => {
    const ms = manuscript('first');
    ms.venue_hint = 'ACL';
    ms.check_health.paper_hash = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa';
    setActiveProjectPaper({ ...project, manuscripts: [ms] });
    bindProjectManuscript(ms);
    expect(state._paperReviewVenue).toBe('acl');
    const reportStart = vi.fn().mockRejectedValue({ status: 400, code: 'paper_source_required' });
    state.Api = { paper: { reportStart } };
    vi.spyOn(console, 'warn').mockImplementation(() => {});
    const view = { kind: 'review', containerId: 'review-content', langKey: () => 'review:acl:en', model: 'muse-ember-1.1' };
    await generatePaperReport(false, view);
    expect(reportStart).toHaveBeenCalledOnce();
    expect(reportStart.mock.calls[0][0]).toMatchObject({
      lang: 'review:acl:en', model: 'muse-ember-1.1', project_id: project.project_id,
      manuscript_id: ms.id, paper_hash: ms.check_health.paper_hash,
    });
    expect(reportStart.mock.calls[0][0]).not.toHaveProperty('paper_text');
    ms.pdf_is_stale = true;
    await generatePaperReport(false, view);
    expect(reportStart).toHaveBeenCalledOnce();
  });

  it('compares only explicit ratings from two versions of the same manuscript and venue', () => {
    const ms = manuscript('first');
    ms.venue_hint = 'ACL';
    ms.check_health.paper_hash = '1111111111111111';
    const review = {
      venue: 'ACL', revision_plan: 'Test a matched control <img src=x>',
      axes: { oa: { score: 3.5, reason: 'See Table 1' }, novelty: { score: 3, reason: 'Shared baseline' } },
    };
    ms.check_health.simulated_review = review;
    setActiveProjectPaper({ ...project, manuscripts: [ms] });
    renderPaperWorkbench();
    const panel = () => document.querySelector<HTMLElement>('.pfr-assessment')!;
    expect(panel().textContent).toContain('3.5');
    expect(panel().textContent).toContain('See Table 1');
    expect(panel().querySelector('img')).toBeNull();
    panel().querySelector<HTMLButtonElement>('[data-pin-review]')!.click();
    review.axes.oa.score = 4;
    renderPaperWorkbench();
    expect(panel().textContent).not.toContain('+0.5');
    ms.check_health.paper_hash = '2222222222222222';
    renderPaperWorkbench();
    expect(panel().textContent).toContain('+0.5');
    review.venue = 'EMNLP';
    renderPaperWorkbench();
    expect(panel().textContent).not.toContain('+0.5');
    ms.pdf_is_stale = true;
    renderPaperWorkbench();
    expect(panel().textContent).not.toContain('See Table 1');
  });

  it('retires all source-specific state when the guide selects a different paper', () => {
    const controller = state._paperQAAbort as AbortController;
    switchManuscript();
    expect(state._paperFileName).toBe('Results of second');
    expect(state._paperParsedText).toContain('Abstract of second');
    expect(state._loadPaperPdf).toHaveBeenCalledWith('/second/main.pdf');
    expect(controller.signal.aborted).toBe(true);
    expect(state._paperHash).toBe('');
    expect(state._paperQAHistory).toEqual([]);
    expect(state._paperImages).toEqual([]);
    expect(state._paperReportCache).toBe('');
    expect(state._paperReviewCache).toBe('');
    expect(state._paperReviewVenue).toBe('');
    expect(state._resetReportSnapshots).toHaveBeenCalledOnce();
    for (const view of views) {
      expect(view.stream).toBeNull();
      expect(view.cache).toBe('');
      expect(document.getElementById(view.containerId)?.textContent).toBe('');
    }
  });

  it('reloads a revised PDF at the same URL and retires the previous source hash', async () => {
    const revision = { ...project.manuscripts[0], abstract_text: 'Updated experiment', compiled_at_ms: 2 };
    const overview = { ...project, manuscripts: [revision] };
    vi.stubGlobal('fetch', vi.fn(async () => Response.json(overview)));
    document.querySelector<HTMLButtonElement>('.pfr-banner-actions button')!.click();
    await vi.waitFor(() => expect(state._paperParsedText).toContain('Updated experiment'));
    expect(state._destroyPaperPdfViewer).toHaveBeenCalledOnce();
    expect(state._loadPaperPdf).toHaveBeenCalledWith('/first/main.pdf');
    expect(state._paperHash).toBe('');
    expect(state._paperQAHistory).toEqual([]);
  });

  it('reloads a same-name project PDF when reopening the overview refreshes the revision', async () => {
    const revision = { ...project.manuscripts[0], compiled_at_ms: 2 };
    const overview = { ...project, manuscripts: [revision] };
    vi.stubGlobal('fetch', vi.fn(async () => Response.json(overview)));
    const views = state._reportView as (kind: string) => unknown;
    state._reportView = (kind: string) => kind === 'review' ? { stream: { status: 'done' } } : views(kind);
    await openPaperWorkbench(async () => {});
    expect(state._destroyPaperPdfViewer).toHaveBeenCalledOnce();
    expect(state._loadPaperPdf).toHaveBeenCalledWith('/first/main.pdf');
    expect(state._paperHash).toBe('');
  });

  it('destroys the old PDF viewer and shows the source-only landing when a refresh removes pdf_url', async () => {
    const sourceOnly = {
      ...project.manuscripts[0],
      pdf_url: null,
      pdf_rel_path: null,
      compile_status: 'source_only',
      compiled_at_ms: 2,
      page_count: 0,
    };
    const overview = { ...project, manuscripts: [sourceOnly] };
    vi.stubGlobal('fetch', vi.fn(async () => Response.json(overview)));
    const landing = vi.fn();
    state._showProjectSourceOnlyLanding = landing;
    const views = state._reportView as (kind: string) => unknown;
    state._reportView = (kind: string) => kind === 'review' ? { stream: { status: 'done' } } : views(kind);
    await openPaperWorkbench(async () => {});
    expect(state._destroyPaperPdfViewer).toHaveBeenCalledOnce();
    expect(landing).toHaveBeenCalledWith(sourceOnly);
    expect(state._loadPaperPdf).not.toHaveBeenCalled();
    expect(state._paperPdfUrl).toBe('');
  });

  it('cancels an overview refresh on leaving the guide', async () => {
    const fetcher = vi.fn((_url: string, options: RequestInit) =>
      new Promise<Response>((_, reject) => options.signal?.addEventListener('abort', () => reject(options.signal?.reason))));
    vi.stubGlobal('fetch', fetcher);
    document.querySelector<HTMLButtonElement>('.pfr-banner-actions button')!.click();
    await vi.waitFor(() => expect(fetcher).toHaveBeenCalledOnce());
    leavePaperWorkbench();
    expect(fetcher.mock.calls[0][1].signal?.aborted).toBe(true);
  });

  it('applies a refresh to the current manuscript if the selection changed during the request', async () => {
    let finish!: (response: Response) => void;
    vi.stubGlobal('fetch', vi.fn(() => new Promise<Response>(resolve => { finish = resolve; })));
    document.querySelector<HTMLButtonElement>('.pfr-banner-actions button')!.click();
    switchManuscript();
    const revision = { ...project.manuscripts[1], abstract_text: 'Updated second' };
    finish(Response.json({ ...project, manuscripts: [project.manuscripts[0], revision] }));
    await new Promise(resolve => setTimeout(resolve, 0));
    expect(state._paperParsedText).toContain('Updated second');
    expect(document.querySelector<HTMLButtonElement>('.pfr-banner-actions button')!.disabled).toBe(false);
  });

  it('asks against the new text, then shares the resolved hash with the workbench', async () => {
    const hash = 'bbbbbbbb00002222';
    const qaStart = vi.fn().mockResolvedValue({ ok: true, task_id: 'second-task', paper_hash: hash });
    const qaPoll = vi.fn().mockResolvedValue(Response.json({ ok: true, status: 'done', answer: 'Done' }));
    state.Api = { paper: { qaStart, qaPoll } };
    switchManuscript();
    document.querySelector<HTMLTextAreaElement>('#paperQAInput')!.value = 'Question for second';
    await sendPaperQuestion();
    expect(qaStart).toHaveBeenCalledWith(expect.objectContaining({
      paper_text: expect.stringContaining('Abstract of second'), history: [],
    }));
    expect(qaStart.mock.calls[0][0]).not.toHaveProperty('paper_hash');
    expect(state._paperHash).toBe(hash);
    expect(state._paperQAStreaming).toBe(false);
  });

  it('retires a late start without letting it publish a hash or release the next question', async () => {
    let settle!: (value: object) => void;
    const oldStart = new Promise<object>(resolve => { settle = resolve; });
    const qaAbort = vi.fn().mockResolvedValue({});
    state.Api = { paper: { qaStart: () => oldStart, qaAbort } };
    document.querySelector<HTMLTextAreaElement>('#paperQAInput')!.value = 'Question for first';
    const sent = sendPaperQuestion();
    switchManuscript();
    expect(state._paperQAStreaming).toBe(false);
    state._paperQAStreaming = true;
    settle({ ok: true, task_id: 'old-task', paper_hash: 'deadbeef00001111' });
    await sent;
    expect(qaAbort).toHaveBeenCalledWith('old-task');
    expect(state._paperQAStreaming).toBe(true);
    expect(state._paperQAHistory).toEqual([]);
    expect(state._paperHash).toBe('');
  });
});
