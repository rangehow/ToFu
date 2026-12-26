import { describe, expect, expectTypeOf, it, vi } from 'vitest';
import type { ApiTransport, RequestOptions } from '../transport';
import type { JsonObject } from './contracts';
import { createEndpointPorts } from './ports';
import {
  createPaperEndpoints,
  type PaperArxivSearchResponse,
  type PaperCampaignMutationResponse,
  type PaperLibraryGetResponse,
  type PaperLibraryListResponse,
  type PaperNotesListResponse,
  type PaperOpenReviewAutofillResponse,
  type PaperPdfTranslateStatusResponse,
  type PaperPodcastLookupResponse,
  type PaperReportLookupResponse,
  type PaperReviewVenuesResponse,
  type PaperSubmissionExportResponse,
  type PaperTaskStartResponse,
  type PaperUploadResponse,
  type PaperVideoLookupResponse,
  type SubmissionHubData,
} from './paper';

function makePaperFacade(nextResponse: unknown = { ok: true }) {
  const calls: Array<{ path: string; options: RequestOptions }> = [];
  let response = nextResponse;
  const transport = {
    request: vi.fn(async <T = JsonObject | null>(path: string, options: RequestOptions = {}) => {
      calls.push({ path, options });
      return response as T;
    }),
    resolvePath: vi.fn((path: string) => `/base${path}`),
    pageRequestId: 'req-paper',
    ApiError: Error,
    newIdempotencyKey: vi.fn(() => 'idem-paper'),
    observeHttpFailure: vi.fn(),
    taskStartAffinityOptions: vi.fn((_body: unknown, opts?: RequestOptions) => opts ?? {}),
    bindTaskAffinity: vi.fn(() => 'aff'),
  } as unknown as ApiTransport;

  return {
    paper: createPaperEndpoints(createEndpointPorts(transport, () => 'en')),
    calls,
    setResponse(value: unknown) { response = value; },
  };
}

describe('typed paper endpoint facade', () => {
  it('exposes explicit DTO return types for high-churn paper endpoints', () => {
    const { paper } = makePaperFacade();
    expectTypeOf(paper.libraryList()).resolves.toEqualTypeOf<PaperLibraryListResponse | null>();
    expectTypeOf(paper.libraryGet('p1')).resolves.toEqualTypeOf<PaperLibraryGetResponse | null>();
    expectTypeOf(paper.upload(new FormData())).resolves.toEqualTypeOf<PaperUploadResponse | null>();
    expectTypeOf(paper.searchArxiv('attention', 10)).resolves.toEqualTypeOf<PaperArxivSearchResponse | null>();
    expectTypeOf(paper.reportStart({ paper_hash: 'h1' })).resolves.toEqualTypeOf<PaperTaskStartResponse | null>();
    expectTypeOf(paper.reportLookup('h1', 'en')).resolves.toEqualTypeOf<PaperReportLookupResponse | null>();
    expectTypeOf(paper.reportResolve('h1', 'en', '')).resolves.toEqualTypeOf<PaperReportLookupResponse | null>();
    expectTypeOf(paper.reviewVenues()).resolves.toEqualTypeOf<PaperReviewVenuesResponse | null>();
    expectTypeOf(paper.openreviewAutofill({ paper_hash: 'h1' })).resolves.toEqualTypeOf<PaperOpenReviewAutofillResponse | null>();
    expectTypeOf(paper.notesList('h1', 'en')).resolves.toEqualTypeOf<PaperNotesListResponse | null>();
    expectTypeOf(paper.pdfTranslateStatus()).resolves.toEqualTypeOf<PaperPdfTranslateStatusResponse | null>();
    expectTypeOf(paper.podcastLookup({ paper_hash: 'h1' })).resolves.toEqualTypeOf<PaperPodcastLookupResponse | null>();
    expectTypeOf(paper.videoLookup({ paper_hash: 'h1' })).resolves.toEqualTypeOf<PaperVideoLookupResponse | null>();
    expectTypeOf(paper.campaignsList()).resolves.toEqualTypeOf<SubmissionHubData | null>();
    expectTypeOf(paper.campaignsCreate({ title: 'ACL', venue: 'ACL' })).resolves.toEqualTypeOf<PaperCampaignMutationResponse | null>();
    expectTypeOf(paper.campaignsExport('c1', { export_dir: '/tmp' })).resolves.toEqualTypeOf<PaperSubmissionExportResponse | null>();
  });

  it('dispatches canonical wire paths and options for library, report, review, and campaign endpoints', async () => {
    const { paper, calls, setResponse } = makePaperFacade();

    setResponse({ ok: true, venues: [{ key: 'acl', label: 'ACL' }] });
    const venues = await paper.reviewVenues();
    expect(venues?.venues?.[0]?.key).toBe('acl');
    expect(calls.at(-1)?.path).toBe('/api/v4/paper/review/venues');

    setResponse({ ok: true, task_id: 'task-1', paper_hash: 'abc' });
    const started = await paper.reportStart({ paper_hash: 'abc', lang: 'en' });
    expect(started?.task_id).toBe('task-1');
    expect(calls.at(-1)?.path).toBe('/api/v4/paper/report/start');
    expect(calls.at(-1)?.options.timeout).toBe(0);

    setResponse({ ok: true, found: true, report: '# Report', paper_hash: 'abc' });
    const resolved = await paper.reportResolve('abc', 'en', '');
    expect(resolved?.report).toBe('# Report');
    expect(calls.at(-1)?.options.json).toEqual({
      lang: 'en',
      include_cache: true,
      paper_hash: 'abc',
    });

    setResponse({ campaigns: [], smart_venue_groups: [], all_papers: [], venue_presets: [], scanned_at_ms: 1 });
    const hub = await paper.campaignsList();
    expect(hub?.campaigns).toEqual([]);
    expect(calls.at(-1)?.path).toBe('/api/v4/paper/campaigns');

    expect(paper.exportUrl('hash 1', 'zh', 'pdf')).toBe(
      '/base/api/v4/paper/report/export?paper_hash=hash%201&lang=zh&format=pdf',
    );
  });
});
