// @vitest-environment jsdom
/**
 * Unit and DOM behavior specs for the DDL Smart Submission Hub (`submission-hub`):
 * - AoE / UTC / Asia/Shanghai deadline parsing & countdowns
 * - `#/world` HUD badge selection (active campaign, smart venue group, empty)
 * - Smart auto-grouped ACL 2027 rendering with Lead jump links
 * - Creating a DDL campaign, toggling OpenReview paste card, updating status,
 *   downloading a submission ZIP, and exporting to a local folder with receipt.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import {
  formatDeadlineCountdown,
  formatDeadlineInputValue,
  parseDeadlineInput,
  selectWorldHudDeadlineBadge,
} from './model';
import { mountSubmissionHub } from './index';
import {
  resetSubmissionHubStoreForTests,
  type SubmissionHubData,
} from '../../features/paper/submission-hub-client';

const tMock = (key: string, vars?: Record<string, string | number>) => {
  if (!vars) return key;
  return `${key}:${JSON.stringify(vars)}`;
};

const sampleHubData: SubmissionHubData = {
  campaigns: [],
  smart_venue_groups: [
    {
      key: 'acl-2027',
      venue: 'ACL 2027',
      family: 'acl',
      year: 2027,
      paper_count: 2,
      ready_count: 1,
      attention_count: 1,
      blocker_count: 0,
      policy: {
        venue_id: 'acl-arr',
        display_name: 'ACL Rolling Review',
        edition: 'acl-sustainable-reviewing-2026',
        source_url: 'https://aclrollingreview.org/sustainable-reviewing-2026',
        quote: 'capped at 20 total submissions and 5 first-author submissions per cycle',
        rules: [
          { rule_id: 'first_author_submission_limit', label: 'First-author cap', limit: 5, status: 'verified' },
          { rule_id: 'author_submission_limit', label: 'Total cap', limit: 20, status: 'verified' },
        ],
      },
      items: [
        {
          key: 'proj-p:ms-1',
          project_id: 'proj-p',
          project_path: '/ws/parallel-restored',
          project_name: 'parallel-restored',
          lead_conversation_id: 'coord-parallel',
          lead_name: 'Parallel Lead',
          manuscript_id: 'ms-1',
          title: 'Para-A ACL Paper',
          authors: ['Anonymous Authors'],
          abstract_text: 'We present Para-A for ACL 2027.',
          venue_hint: 'ACL',
          target_venue: 'ACL 2027',
          normalized_venue: { family: 'acl', year: 2027, display: 'ACL 2027', canonical_key: 'acl-2027' },
          main_tex_path: 'paper/acl2027/main.tex',
          pdf_rel_path: 'paper/acl2027/main.pdf',
          pdf_url: '/api/v4/paper/project-asset?project=proj-p&file=paper/acl2027/main.pdf',
          compile_status: 'compiled',
          compiled_at_ms: 1_700_000_000_000,
          pdf_is_stale: false,
          page_count: 8,
          figure_count: 4,
          table_count: 3,
          citation_count: 42,
          verdict: 'green',
          open_blocker_count: 0,
          warning_count: 0,
          force_submit: false,
          force_submit_reason: null,
          panel_score: 3.85,
          panel_scale_max: 5,
          panel_decision: 'Accept',
          panel_accepted_ccfa: true,
          review_score: '3.85',
          blocking_gaps: [],
          next_actions: [],
          source_origin: 'auto',
          submission_status: 'ready',
          submission_id: null,
          submission_note: null,
          has_audit_receipts: true,
        },
        {
          key: 'proj-acl:ms-3',
          project_id: 'proj-acl',
          project_path: '/ws/acl2027-papers',
          project_name: 'acl2027-papers',
          lead_conversation_id: null,
          lead_name: null,
          manuscript_id: 'ms-3',
          title: 'ACL-3 Tool Disclosure',
          authors: ['Anonymous Authors'],
          abstract_text: 'Progressive tool disclosure study.',
          venue_hint: 'ACL',
          target_venue: 'ACL 2027',
          normalized_venue: { family: 'acl', year: 2027, display: 'ACL 2027', canonical_key: 'acl-2027' },
          main_tex_path: 'acl3_tool_disclosure/main.tex',
          pdf_rel_path: 'acl3_tool_disclosure/main.pdf',
          pdf_url: '/api/v4/paper/project-asset?project=proj-acl&file=acl3_tool_disclosure/main.pdf',
          compile_status: 'compiled',
          compiled_at_ms: 1_700_000_000_000,
          pdf_is_stale: false,
          page_count: 8,
          figure_count: 3,
          table_count: 2,
          citation_count: 35,
          verdict: 'amber',
          open_blocker_count: 0,
          warning_count: 1,
          force_submit: false,
          force_submit_reason: null,
          panel_score: 3.5,
          panel_scale_max: 5,
          panel_decision: 'Borderline',
          panel_accepted_ccfa: false,
          review_score: null,
          blocking_gaps: [],
          next_actions: [],
          source_origin: 'auto',
          submission_status: 'auditing',
          submission_id: null,
          submission_note: null,
          has_audit_receipts: true,
        },
      ],
    },
  ],
  all_papers: [],
  venue_presets: [
    { id: 'acl-2027', label: 'ACL 2027', venue: 'acl', year: 2027 },
  ],
  scanned_at_ms: 1_700_000_000_000,
};
sampleHubData.all_papers = [...sampleHubData.smart_venue_groups[0].items];

describe('submission-hub model', () => {
  it('round-trips AoE and UTC deadline timestamps accurately', () => {
    const aoeMs = parseDeadlineInput('2027-01-15T23:59', 'AoE');
    expect(aoeMs).toBe(Date.UTC(2027, 0, 16, 11, 59, 0, 0));
    expect(formatDeadlineInputValue(aoeMs, 'AoE')).toBe('2027-01-15T23:59');

    const utcMs = parseDeadlineInput('2027-01-15T23:59', 'UTC');
    expect(utcMs).toBe(Date.UTC(2027, 0, 15, 23, 59, 0, 0));

    const shanghaiMs = parseDeadlineInput('2027-01-15T08:00', 'Asia/Shanghai');
    expect(shanghaiMs).toBe(Date.UTC(2027, 0, 15, 0, 0, 0, 0));
  });

  it('computes urgency tones and HUD deadline badge', () => {
    const now = Date.UTC(2027, 0, 14, 0, 0, 0);
    const urgent = formatDeadlineCountdown(now + 24 * 3_600_000, now, tMock);
    expect(urgent?.tone).toBe('urgent');
    const overdue = formatDeadlineCountdown(now - 3 * 3_600_000, now, tMock);
    expect(overdue?.overdue).toBe(true);
    expect(overdue?.tone).toBe('overdue');

    expect(selectWorldHudDeadlineBadge(null, now, tMock)).toBeNull();
    const smartBadge = selectWorldHudDeadlineBadge(sampleHubData, now, tMock);
    expect(smartBadge).not.toBeNull();
    expect(smartBadge?.count).toBe(2);
  });
});

describe('submission-hub surface', () => {
  const fetchSpy = vi.fn();

  beforeEach(() => {
    resetSubmissionHubStoreForTests();
    fetchSpy.mockReset();
    vi.stubGlobal('fetch', fetchSpy);
    vi.spyOn(HTMLAnchorElement.prototype, 'click').mockImplementation(() => {});
    if (!URL.createObjectURL) {
      Object.defineProperty(URL, 'createObjectURL', { value: vi.fn(() => 'blob:mock'), configurable: true });
      Object.defineProperty(URL, 'revokeObjectURL', { value: vi.fn(), configurable: true });
    }
  });

  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    document.body.replaceChildren();
  });

  it('renders smart ACL 2027 group, triggers lead jump, opens OpenReview card, and exports bundle', async () => {
    fetchSpy.mockImplementation(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === 'string' ? input : input.toString();
      if (url.includes('/api/v4/paper/campaigns') && (!init?.method || init.method === 'GET')) {
        return new Response(JSON.stringify({ data: sampleHubData, meta: { requestId: 'req-1', apiVersion: 'v4' } }), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        });
      }
      if (url.includes('/api/v4/paper/submissions/export')) {
        return new Response(JSON.stringify({
          data: {
            receipt: {
              schema: 'paper.submission_bundle.v1',
              bundle_name: 'acl-2027-submission-bundle',
              export_path: '/home/user/submissions/acl-2027/acl-2027-submission-bundle',
              campaign_id: null,
              campaign_title: 'ACL 2027',
              venue: 'ACL 2027',
              cycle: null,
              generated_at_ms: 1_700_000_000_000,
              paper_count: 2,
              ready_count: 1,
              warning_count: 1,
              missing_pdf_count: 0,
              total_bytes: 1_234_567,
              papers: [],
            },
          },
          meta: { requestId: 'req-2', apiVersion: 'v4' },
        }), { status: 200, headers: { 'Content-Type': 'application/json' } });
      }
      return new Response(JSON.stringify({ ok: false }), { status: 404 });
    });

    const host = document.createElement('div');
    document.body.append(host);
    const onLocateLead = vi.fn();
    const onOpenPaper = vi.fn();
    const ctrl = mountSubmissionHub(host, {
      variant: 'embedded',
      translate: tMock,
      onLocateLead,
      onOpenPaper,
    });

    await vi.waitFor(() => {
      expect(host.querySelectorAll('.sh-paper-card').length).toBe(2);
    });

    // Lead link locates the owning Project Lead in #/world
    const leadBtn = host.querySelector<HTMLButtonElement>('.sh-lead-link');
    expect(leadBtn?.textContent).toBe('Parallel Lead');
    leadBtn?.click();
    expect(onLocateLead).toHaveBeenCalledWith('coord-parallel');

    // Policy strip shows ACL ARR limits
    expect(host.querySelector('.sh-policy-strip')?.textContent).toContain('ACL Rolling Review');

    // Toggle OpenReview copy-paste card
    const orBtn = Array.from(host.querySelectorAll<HTMLButtonElement>('button')).find(
      b => b.textContent?.includes('paper.ddl.openReviewCard'),
    );
    orBtn?.click();
    expect(host.querySelector('[data-part="openreview-card"]')?.textContent).toContain('We present Para-A for ACL 2027.');

    // Export to local folder and verify receipt banner
    const exportToggle = host.querySelector<HTMLButtonElement>('[data-action="collect-dir-toggle"]');
    exportToggle?.click();
    const confirmBtn = Array.from(host.querySelectorAll<HTMLButtonElement>('[data-part="export-box"] button')).find(
      b => b.textContent?.includes('paper.ddl.confirmExport'),
    );
    confirmBtn?.click();
    await vi.waitFor(() => {
      expect(host.querySelector('[data-part="export-receipt"]')?.textContent)
        .toContain('/home/user/submissions/acl-2027/acl-2027-submission-bundle');
    });

    ctrl.dispose();
  });

  it('creates a DDL campaign and downloads a submission bundle ZIP', async () => {
    let created = false;
    fetchSpy.mockImplementation(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === 'string' ? input : input.toString();
      const method = (init?.method || 'GET').toUpperCase();
      if (url.includes('/api/v4/paper/campaigns') && method === 'GET') {
        const payload: SubmissionHubData = created
          ? {
              ...sampleHubData,
              campaigns: [
                {
                  id: 'camp-acl-2027',
                  title: 'ACL 2027 May ARR (5 papers)',
                  venue: 'ACL 2027',
                  normalized_venue: { family: 'acl', year: 2027, display: 'ACL 2027', canonical_key: 'acl-2027' },
                  venue_aliases: [],
                  cycle: null,
                  target_count: 5,
                  abstract_deadline_ms: null,
                  submission_deadline_ms: Date.UTC(2027, 0, 16, 11, 59, 0),
                  deadline_timezone: 'AoE',
                  auto_collect: true,
                  pinned_manuscripts: [],
                  excluded_manuscripts: [],
                  export_dir: '~/submissions/acl-2027',
                  archived: false,
                  created_at_ms: 1_700_000_000_000,
                  updated_at_ms: 1_700_000_000_000,
                  collected_count: 2,
                  ready_count: 1,
                  attention_count: 1,
                  blocker_count: 0,
                  submitted_count: 0,
                  packaged_count: 0,
                  missing_pdf_count: 0,
                  policy: sampleHubData.smart_venue_groups[0].policy,
                  items: sampleHubData.smart_venue_groups[0].items,
                },
              ],
            }
          : sampleHubData;
        return new Response(JSON.stringify({ data: payload, meta: { requestId: 'req-get', apiVersion: 'v4' } }), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        });
      }
      if (url.endsWith('/api/v4/paper/campaigns') && method === 'POST') {
        created = true;
        return new Response(JSON.stringify({
          data: {
            campaign: {
              id: 'camp-acl-2027',
              title: 'ACL 2027 May ARR (5 papers)',
              venue: 'ACL 2027',
              normalized_venue: { family: 'acl', year: 2027, display: 'ACL 2027', canonical_key: 'acl-2027' },
              venue_aliases: [],
              cycle: null,
              target_count: 5,
              abstract_deadline_ms: null,
              submission_deadline_ms: Date.UTC(2027, 0, 16, 11, 59, 0),
              deadline_timezone: 'AoE',
              auto_collect: true,
              pinned_manuscripts: [],
              excluded_manuscripts: [],
              export_dir: '~/submissions/acl-2027',
              archived: false,
              created_at_ms: 1_700_000_000_000,
              updated_at_ms: 1_700_000_000_000,
              collected_count: 2,
              ready_count: 1,
              attention_count: 1,
              blocker_count: 0,
              submitted_count: 0,
              packaged_count: 0,
              missing_pdf_count: 0,
              policy: sampleHubData.smart_venue_groups[0].policy,
              items: sampleHubData.smart_venue_groups[0].items,
            },
          },
          meta: { requestId: 'req-post', apiVersion: 'v4' },
        }), { status: 201, headers: { 'Content-Type': 'application/json' } });
      }
      if (url.includes('/api/v4/paper/campaigns/camp-acl-2027/bundle.zip') && method === 'POST') {
        return new Response(new Uint8Array([0x50, 0x4b, 0x05, 0x06]), {
          status: 200,
          headers: {
            'Content-Type': 'application/zip',
            'Content-Disposition': 'attachment; filename="acl-2027-submission-bundle.zip"',
          },
        });
      }
      return new Response(JSON.stringify({ ok: false }), { status: 404 });
    });

    const host = document.createElement('div');
    document.body.append(host);
    const ctrl = mountSubmissionHub(host, { variant: 'modal', translate: tMock });

    await vi.waitFor(() => {
      expect(host.querySelector('[data-action="save-smart-as-ddl"]')).not.toBeNull();
    });

    // Promote smart ACL 2027 group into a tracked DDL campaign
    host.querySelector<HTMLButtonElement>('[data-action="save-smart-as-ddl"]')?.click();
    expect(host.querySelector('[data-part="campaign-form"]')).not.toBeNull();

    const submitBtn = host.querySelector<HTMLButtonElement>('[data-part="campaign-form"] button[type="submit"]');
    submitBtn?.click();

    await vi.waitFor(() => {
      expect(host.querySelector('[data-part="campaign-hero"]')).not.toBeNull();
    });

    // Click 1-click ZIP collection
    const zipBtn = host.querySelector<HTMLButtonElement>('[data-action="collect-zip"]');
    zipBtn?.click();

    await vi.waitFor(() => {
      expect(host.querySelector('.sh-notice')?.textContent).toContain('acl-2027-submission-bundle.zip');
    });

    ctrl.dispose();
  });
});
