// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import type {
  PaperManuscriptOverview,
  PaperProjectOverview,
  PaperProjectSummary,
} from './project-overview-client';
import {
  PaperRevisionCache,
  hasManuscriptPdfRevisionChanged,
  manuscriptRevisionKey,
  pdfThumbnailCacheKey,
  syncPaperPdfViewer,
  teardownStalePaperPdfViewer,
} from './revision-cache';

function makeManuscript(overrides: Partial<PaperManuscriptOverview> = {}): PaperManuscriptOverview {
  return {
    id: 'ms-main',
    title: 'Sample Paper',
    authors: ['A. Author'],
    venue_hint: 'ACL',
    abstract_text: 'Abstract',
    main_tex_path: 'main.tex',
    source_files: [],
    pdf_rel_path: 'build/main.pdf',
    pdf_url: '/api/v4/paper/project-asset?project=proj-a&file=build%2Fmain.pdf',
    compile_status: 'compiled',
    compiled_at_ms: 1_000,
    pdf_is_stale: false,
    page_count: 8,
    word_count: 5_000,
    figure_count: 1,
    table_count: 0,
    citation_count: 10,
    bib_entry_count: 10,
    sections: [],
    figures: [
      {
        kind: 'figure',
        index: 1,
        label: 'fig:arch',
        caption: 'Architecture',
        section: 'Method',
        asset_rel_path: 'figs/arch.pdf',
        file_url: '/api/v4/paper/project-asset?project=proj-a&file=figs%2Farch.pdf',
        previewable: true,
        source_file: 'main.tex',
        line: 42,
        page_hint: 2,
      },
    ],
    check_health: {
      paper_hash: 'hash-v1',
      review_score: null,
      review_venue: null,
      review_summary: null,
      open_blocker_count: 0,
      warning_count: 0,
      passed_checks: true,
      issues: [],
    },
    recent_changes: {
      is_git_repo: false,
      summary: '',
      changed_files: [],
      recent_commits: [],
    },
    reading_guide: [],
    ...overrides,
  };
}

function makeOverview(
  projectId: string,
  projectPath: string,
  manuscripts: PaperManuscriptOverview[],
): PaperProjectOverview {
  return {
    project_id: projectId,
    project_path: projectPath,
    project_name: projectId,
    is_paper_project: true,
    primary_manuscript_id: manuscripts[0]?.id ?? null,
    manuscripts,
    scanned_at_ms: Date.now(),
  };
}

describe('manuscriptRevisionKey and hasManuscriptPdfRevisionChanged', () => {
  it('changes revision key on PDF byte-revision bump, paper_hash change, stale flip, or pdf_url removal', () => {
    const base = makeManuscript();
    const keyBase = manuscriptRevisionKey(base);
    expect(keyBase).not.toBe('');

    const bumpedCompileTime = makeManuscript({ compiled_at_ms: 2_000 });
    const bumpedHash = makeManuscript({
      check_health: { ...base.check_health, paper_hash: 'hash-v2' },
    });
    const bumpedPages = makeManuscript({ page_count: 9 });
    const flippedStale = makeManuscript({ pdf_is_stale: true });
    const removedPdf = makeManuscript({ pdf_url: null, pdf_rel_path: null, compile_status: 'source_only' });

    expect(manuscriptRevisionKey(bumpedCompileTime)).not.toBe(keyBase);
    expect(manuscriptRevisionKey(bumpedHash)).not.toBe(keyBase);
    expect(manuscriptRevisionKey(bumpedPages)).not.toBe(keyBase);
    expect(manuscriptRevisionKey(flippedStale)).not.toBe(keyBase);
    expect(manuscriptRevisionKey(removedPdf)).not.toBe(keyBase);

    expect(hasManuscriptPdfRevisionChanged(base, makeManuscript())).toBe(false);
    expect(hasManuscriptPdfRevisionChanged(base, bumpedCompileTime)).toBe(true);
    expect(hasManuscriptPdfRevisionChanged(base, bumpedHash)).toBe(true);
    expect(hasManuscriptPdfRevisionChanged(base, removedPdf)).toBe(true);
  });
});

describe('PaperRevisionCache', () => {
  it('indexes overviews by path and project_id, versions figure/cover thumbnails, and evicts stale revisions on update', () => {
    const cache = new PaperRevisionCache();
    const msV1 = makeManuscript();
    const ovV1 = makeOverview('proj-a', '/work/proj-a/', [msV1]);
    const rev1 = manuscriptRevisionKey(msV1);

    cache.setOverview('/work/proj-a/', ovV1);
    expect(cache.getOverview('/work/proj-a')).toBe(ovV1);
    expect(cache.getOverview('proj-a')).toBe(ovV1);

    const coverUrl = msV1.pdf_url!;
    const figUrl = msV1.figures[0]!.file_url!;
    cache.setThumbnail(coverUrl, 'data:image/png;base64,cover-v1', rev1);
    cache.setThumbnail(figUrl, 'data:image/png;base64,fig-v1', rev1);
    expect(cache.getThumbnail(coverUrl, rev1)).toBe('data:image/png;base64,cover-v1');
    expect(cache.getThumbnail(figUrl, rev1)).toBe('data:image/png;base64,fig-v1');

    // Same URL with a bumped revision key misses the old cache entry cleanly.
    const msV2 = makeManuscript({ compiled_at_ms: 2_500, check_health: { ...msV1.check_health, paper_hash: 'hash-v2' } });
    const rev2 = manuscriptRevisionKey(msV2);
    expect(pdfThumbnailCacheKey(figUrl, rev2)).not.toBe(pdfThumbnailCacheKey(figUrl, rev1));
    expect(cache.getThumbnail(figUrl, rev2)).toBeNull();

    // Storing the updated overview automatically evicts superseded v1 thumbnails for that project.
    const ovV2 = makeOverview('proj-a', '/work/proj-a', [msV2]);
    cache.setOverview('proj-a', ovV2);
    expect(cache.getThumbnail(coverUrl, rev1)).toBeNull();
    expect(cache.getThumbnail(figUrl, rev1)).toBeNull();

    cache.setThumbnail(figUrl, 'data:image/png;base64,fig-v2', rev2);
    expect(cache.getThumbnail(figUrl, rev2)).toBe('data:image/png;base64,fig-v2');
  });

  it('invalidateProject clears target project overviews, thumbnails, and project list while keeping unrelated projects', () => {
    const cache = new PaperRevisionCache();
    const msA = makeManuscript();
    const msB = makeManuscript({
      id: 'ms-b',
      pdf_url: '/api/v4/paper/project-asset?project=proj-b&file=main.pdf',
      figures: [
        {
          ...msA.figures[0]!,
          file_url: '/api/v4/paper/project-asset?project=proj-b&file=figs%2Fplot.pdf',
        },
      ],
    });
    const ovA = makeOverview('proj-a', '/work/proj-a', [msA]);
    const ovB = makeOverview('proj-b', '/work/proj-b', [msB]);
    const revA = manuscriptRevisionKey(msA);
    const revB = manuscriptRevisionKey(msB);

    cache.setOverview('/work/proj-a', ovA);
    cache.setOverview('/work/proj-b', ovB);
    cache.setThumbnail(msA.pdf_url!, 'data:image/png;base64,a-cover', revA);
    cache.setThumbnail(msA.figures[0]!.file_url!, 'data:image/png;base64,a-fig', revA);
    cache.setThumbnail(msB.pdf_url!, 'data:image/png;base64,b-cover', revB);
    cache.setProjectList([{ project_id: 'proj-a' } as PaperProjectSummary]);

    cache.invalidateProject('proj-a');

    expect(cache.getOverview('proj-a')).toBeNull();
    expect(cache.getOverview('/work/proj-a')).toBeNull();
    expect(cache.getThumbnail(msA.pdf_url!, revA)).toBeNull();
    expect(cache.getThumbnail(msA.figures[0]!.file_url!, revA)).toBeNull();
    expect(cache.getProjectList()).toBeNull();

    // Unrelated project remains intact.
    expect(cache.getOverview('proj-b')).toBe(ovB);
    expect(cache.getThumbnail(msB.pdf_url!, revB)).toBe('data:image/png;base64,b-cover');

    cache.invalidateAll();
    expect(cache.getOverview('proj-b')).toBeNull();
    expect(cache.getThumbnail(msB.pdf_url!, revB)).toBeNull();
  });
});

describe('teardownStalePaperPdfViewer and syncPaperPdfViewer', () => {
  it('skips teardown when manuscript revision and pdf_url are unchanged', () => {
    const destroyViewer = vi.fn();
    const v1 = makeManuscript();
    const same = makeManuscript();
    expect(teardownStalePaperPdfViewer({ destroyViewer }, v1, same)).toBe(false);
    expect(destroyViewer).not.toHaveBeenCalled();
  });

  it('tears down stale PDF viewer and reloads on same-URL byte-revision bump', () => {
    const destroyViewer = vi.fn();
    const loadPdf = vi.fn();
    const showSourceOnlyLanding = vi.fn();
    const v1 = makeManuscript({ compiled_at_ms: 1_000 });
    const v2 = makeManuscript({ compiled_at_ms: 2_000 });

    const toreDown = syncPaperPdfViewer(
      { destroyViewer, loadPdf, showSourceOnlyLanding },
      v2,
      { previous: v1, initialPage: 3 },
    );
    expect(toreDown).toBe(true);
    expect(destroyViewer).toHaveBeenCalledOnce();
    expect(loadPdf).toHaveBeenCalledWith(v2.pdf_url, { initialPage: 3 });
    expect(showSourceOnlyLanding).not.toHaveBeenCalled();
  });

  it('tears down stale PDF viewer and switches to source-only landing when pdf_url is removed', () => {
    const destroyViewer = vi.fn();
    const loadPdf = vi.fn();
    const showSourceOnlyLanding = vi.fn();
    const v1 = makeManuscript();
    const sourceOnly = makeManuscript({
      pdf_url: null,
      pdf_rel_path: null,
      compile_status: 'source_only',
      page_count: 0,
    });

    const toreDown = syncPaperPdfViewer(
      { destroyViewer, loadPdf, showSourceOnlyLanding },
      sourceOnly,
      { previous: v1 },
    );
    expect(toreDown).toBe(true);
    expect(destroyViewer).toHaveBeenCalledOnce();
    expect(loadPdf).not.toHaveBeenCalled();
    expect(showSourceOnlyLanding).toHaveBeenCalledWith(sourceOnly);
  });
});
