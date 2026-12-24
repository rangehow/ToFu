/**
 * Shared client & store for DDL Smart Submission Campaigns and Submission
 * Artifact Collection (`/api/v4/paper/campaigns`, `/api/v4/paper/submissions/*`).
 *
 * Single owner consumed by both `#/world` (HUD countdown pill + Owner Command
 * Desk `submissions` tab) and Paper Mode (`按 DDL / 按项目` switcher + modal)
 * so every surface reflects campaign/status mutations immediately.
 */
import { apiTransport } from '../../api/transport';
import { createEndpointPorts } from '../../api/endpoint-registry/ports';
import { createPaperEndpoints } from '../../api/endpoint-registry/paper';
import type { JsonObject } from '../../api/endpoint-registry/contracts';

export type SubmissionStage =
  | 'drafting'
  | 'auditing'
  | 'ready'
  | 'packaged'
  | 'submitted'
  | 'withdrawn';

export interface NormalizedVenueInfo {
  family: string;
  year: number | null;
  display: string;
  canonical_key: string;
}

export interface CampaignManuscriptRef {
  project_id: string;
  project_path: string;
  manuscript_id: string;
}

export interface VenuePolicyRuleBrief {
  rule_id: string;
  label: string | null;
  limit: number | null;
  status: string;
}

export interface VenuePolicySummary {
  venue_id: string;
  display_name: string;
  edition: string | null;
  source_url: string | null;
  quote: string | null;
  rules: VenuePolicyRuleBrief[];
}

export interface SubmissionPaperItem {
  key: string;
  project_id: string;
  project_path: string;
  project_name: string;
  lead_conversation_id: string | null;
  lead_name: string | null;
  manuscript_id: string;
  title: string;
  authors: string[];
  abstract_text: string;
  venue_hint: string | null;
  target_venue: string | null;
  normalized_venue: NormalizedVenueInfo | null;
  main_tex_path: string | null;
  pdf_rel_path: string | null;
  pdf_url: string | null;
  compile_status: string;
  compiled_at_ms: number | null;
  pdf_is_stale: boolean;
  page_count: number;
  figure_count: number;
  table_count: number;
  citation_count: number;
  verdict: 'green' | 'amber' | 'red' | 'unknown' | string;
  open_blocker_count: number;
  warning_count: number;
  force_submit: boolean;
  force_submit_reason: string | null;
  panel_score: number | null;
  panel_scale_max: number | null;
  panel_decision: string | null;
  panel_accepted_ccfa: boolean | null;
  review_score: string | null;
  blocking_gaps: string[];
  next_actions: string[];
  source_origin: 'auto' | 'pinned' | string;
  submission_status: SubmissionStage;
  submission_id: string | null;
  submission_note: string | null;
  has_audit_receipts: boolean;
}

export interface SubmissionCampaign {
  id: string;
  title: string;
  venue: string;
  normalized_venue: NormalizedVenueInfo | null;
  venue_aliases: string[];
  cycle: string | null;
  target_count: number | null;
  abstract_deadline_ms: number | null;
  submission_deadline_ms: number | null;
  deadline_timezone: string | null;
  auto_collect: boolean;
  pinned_manuscripts: CampaignManuscriptRef[];
  excluded_manuscripts: CampaignManuscriptRef[];
  export_dir: string | null;
  archived: boolean;
  created_at_ms: number;
  updated_at_ms: number;
  collected_count: number;
  ready_count: number;
  attention_count: number;
  blocker_count: number;
  submitted_count: number;
  packaged_count: number;
  missing_pdf_count: number;
  policy: VenuePolicySummary | null;
  items: SubmissionPaperItem[];
}

export interface SmartVenueGroup {
  key: string;
  venue: string;
  family: string;
  year: number | null;
  paper_count: number;
  ready_count: number;
  attention_count: number;
  blocker_count: number;
  policy: VenuePolicySummary | null;
  items: SubmissionPaperItem[];
}

export interface VenuePresetItem {
  id: string;
  label: string;
  venue: string;
  year: number | null;
}

export interface SubmissionHubData {
  campaigns: SubmissionCampaign[];
  smart_venue_groups: SmartVenueGroup[];
  all_papers: SubmissionPaperItem[];
  venue_presets: VenuePresetItem[];
  scanned_at_ms: number;
}

export interface BundledPaperReceipt {
  order: number;
  slot_dir: string;
  project_id: string;
  project_name: string;
  project_path: string;
  lead_name: string | null;
  lead_conversation_id: string | null;
  manuscript_id: string;
  title: string;
  page_count: number;
  pdf_included: boolean;
  pdf_is_stale: boolean;
  pdf_sha256: string | null;
  latex_source_included: boolean;
  latex_source_file_count: number;
  audit_receipt_files: string[];
  verdict: string;
  preflight_warnings: string[];
}

export interface SubmissionBundleReceipt {
  schema: string;
  bundle_name: string;
  export_path: string | null;
  campaign_id: string | null;
  campaign_title: string | null;
  venue: string | null;
  cycle: string | null;
  generated_at_ms: number;
  paper_count: number;
  ready_count: number;
  warning_count: number;
  missing_pdf_count: number;
  total_bytes: number;
  papers: BundledPaperReceipt[];
}

export interface SubmissionHubStoreState {
  status: 'idle' | 'loading' | 'ready' | 'error';
  refreshing: boolean;
  data: SubmissionHubData | null;
  error: string | null;
}

export interface CreateCampaignInput {
  title: string;
  venue: string;
  venue_aliases?: string[];
  cycle?: string | null;
  target_count?: number | null;
  abstract_deadline_ms?: number | null;
  submission_deadline_ms?: number | null;
  deadline_timezone?: string | null;
  auto_collect?: boolean;
  pinned_manuscripts?: CampaignManuscriptRef[];
  export_dir?: string | null;
}

export interface UpdateCampaignInput {
  title?: string;
  venue?: string;
  venue_aliases?: string[];
  cycle?: string | null;
  target_count?: number | null;
  abstract_deadline_ms?: number | null;
  submission_deadline_ms?: number | null;
  deadline_timezone?: string | null;
  auto_collect?: boolean;
  pin_manuscript?: CampaignManuscriptRef;
  unpin_manuscript?: CampaignManuscriptRef;
  exclude_manuscript?: CampaignManuscriptRef;
  include_manuscript?: CampaignManuscriptRef;
  manuscript_status?: {
    key?: string;
    project_id?: string;
    manuscript_id?: string;
    status: SubmissionStage;
    submission_id?: string | null;
    note?: string | null;
  };
  export_dir?: string | null;
  archived?: boolean;
}

const paperEndpoints = () =>
  createPaperEndpoints(createEndpointPorts(apiTransport, () => document.documentElement.lang || 'zh'));

type Listener = (state: SubmissionHubStoreState) => void;

let state: SubmissionHubStoreState = {
  status: 'idle',
  refreshing: false,
  data: null,
  error: null,
};
let inflight: Promise<SubmissionHubData | null> | null = null;
const listeners = new Set<Listener>();

function emit(): void {
  for (const listener of [...listeners]) {
    try {
      listener(state);
    } catch {
      /* isolate subscriber failures */
    }
  }
}

export function getSubmissionHubState(): SubmissionHubStoreState {
  return state;
}

export function subscribeSubmissionHub(listener: Listener): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function resetSubmissionHubStoreForTests(): void {
  inflight = null;
  state = { status: 'idle', refreshing: false, data: null, error: null };
  listeners.clear();
}

function isHubData(value: unknown): value is SubmissionHubData {
  if (!value || typeof value !== 'object') return false;
  const obj = value as Record<string, unknown>;
  return Array.isArray(obj.campaigns)
    && Array.isArray(obj.smart_venue_groups)
    && Array.isArray(obj.all_papers);
}

export async function loadSubmissionHub(force = false): Promise<SubmissionHubData | null> {
  if (!force && state.status === 'ready' && state.data) {
    return state.data;
  }
  if (!force && inflight) {
    return inflight;
  }

  state = {
    ...state,
    status: state.data ? state.status : 'loading',
    refreshing: true,
    error: null,
  };
  emit();

  let promise: Promise<SubmissionHubData | null> | null = null;
  promise = (async (): Promise<SubmissionHubData | null> => {
    try {
      const data = await paperEndpoints().campaignsList();
      if (!isHubData(data)) {
        state = {
          ...state,
          status: state.data ? 'ready' : 'error',
          refreshing: false,
          error: state.data ? null : 'Failed to load submission hub',
        };
        emit();
        return state.data;
      }
      state = {
        status: 'ready',
        refreshing: false,
        data,
        error: null,
      };
      emit();
      return data;
    } catch (err) {
      state = {
        ...state,
        status: state.data ? 'ready' : 'error',
        refreshing: false,
        error: err instanceof Error ? err.message : String(err ?? 'Request failed'),
      };
      emit();
      return state.data;
    } finally {
      if (inflight === promise) inflight = null;
    }
  })();

  inflight = promise;
  return promise;
}

export async function createSubmissionCampaign(
  input: CreateCampaignInput,
): Promise<SubmissionCampaign> {
  const res = (await paperEndpoints().campaignsCreate(input as unknown as JsonObject)) as {
    campaign?: SubmissionCampaign;
  };
  if (!res?.campaign) {
    throw new Error('Invalid campaign creation response');
  }
  await loadSubmissionHub(true);
  return res.campaign;
}

export async function updateSubmissionCampaign(
  campaignId: string,
  patch: UpdateCampaignInput,
): Promise<SubmissionCampaign> {
  const res = (await paperEndpoints().campaignsUpdate(
    campaignId,
    patch as unknown as JsonObject,
  )) as { campaign?: SubmissionCampaign };
  if (!res?.campaign) {
    throw new Error('Invalid campaign update response');
  }
  await loadSubmissionHub(true);
  return res.campaign;
}

export async function deleteSubmissionCampaign(campaignId: string): Promise<void> {
  await paperEndpoints().campaignsDelete(campaignId);
  await loadSubmissionHub(true);
}

function triggerBlobDownload(blob: Blob, filename: string): void {
  const url = URL.createObjectURL(blob);
  const a = document.createElement('a');
  a.href = url;
  a.download = filename;
  a.rel = 'noopener';
  document.body.append(a);
  a.click();
  a.remove();
  window.setTimeout(() => URL.revokeObjectURL(url), 5000);
}

function filenameFromDisposition(header: string | null, fallback: string): string {
  if (!header) return fallback;
  const match = /filename="([^"]+)"/i.exec(header);
  return match?.[1] || fallback;
}

export async function downloadCampaignBundleZip(
  campaignId: string,
  opts: { manuscriptKeys?: string[]; bundleName?: string } = {},
): Promise<{ filename: string; bytes: number }> {
  const body: JsonObject = {};
  if (opts.manuscriptKeys?.length) body.manuscript_keys = opts.manuscriptKeys;
  if (opts.bundleName) body.bundle_name = opts.bundleName;
  const resp = await paperEndpoints().campaignsBundleZip(campaignId, body);
  if (!resp || !resp.ok) {
    throw new Error(`Bundle download failed (${resp?.status ?? 0})`);
  }
  const blob = await resp.blob();
  const filename = filenameFromDisposition(
    resp.headers.get('content-disposition'),
    `${opts.bundleName || campaignId}-submission-bundle.zip`,
  );
  triggerBlobDownload(blob, filename);
  return { filename, bytes: blob.size };
}

export async function exportCampaignBundleDir(
  campaignId: string,
  opts: {
    exportDir: string;
    bundleName?: string;
    manuscriptKeys?: string[];
    markPackaged?: boolean;
  },
): Promise<SubmissionBundleReceipt> {
  const body: JsonObject = {
    export_dir: opts.exportDir,
    ...(opts.bundleName ? { bundle_name: opts.bundleName } : {}),
    ...(opts.manuscriptKeys?.length ? { manuscript_keys: opts.manuscriptKeys } : {}),
    ...(typeof opts.markPackaged === 'boolean' ? { mark_packaged: opts.markPackaged } : {}),
  };
  const res = (await paperEndpoints().campaignsExport(campaignId, body)) as {
    receipt?: SubmissionBundleReceipt;
  };
  if (!res?.receipt) {
    throw new Error('Invalid export receipt response');
  }
  if (opts.markPackaged) {
    await loadSubmissionHub(true);
  }
  return res.receipt;
}

export async function downloadAdhocBundleZip(opts: {
  venueKey?: string;
  venue?: string;
  manuscriptKeys?: string[];
  bundleName?: string;
}): Promise<{ filename: string; bytes: number }> {
  const body: JsonObject = {
    ...(opts.venueKey ? { venue_key: opts.venueKey } : {}),
    ...(opts.venue ? { venue: opts.venue } : {}),
    ...(opts.manuscriptKeys?.length ? { manuscript_keys: opts.manuscriptKeys } : {}),
    ...(opts.bundleName ? { bundle_name: opts.bundleName } : {}),
  };
  const resp = await paperEndpoints().submissionsBundleZip(body);
  if (!resp || !resp.ok) {
    throw new Error(`Bundle download failed (${resp?.status ?? 0})`);
  }
  const blob = await resp.blob();
  const filename = filenameFromDisposition(
    resp.headers.get('content-disposition'),
    `${opts.bundleName || opts.venueKey || 'paper'}-submission-bundle.zip`,
  );
  triggerBlobDownload(blob, filename);
  return { filename, bytes: blob.size };
}

export async function exportAdhocBundleDir(opts: {
  exportDir: string;
  venueKey?: string;
  venue?: string;
  manuscriptKeys?: string[];
  bundleName?: string;
}): Promise<SubmissionBundleReceipt> {
  const body: JsonObject = {
    export_dir: opts.exportDir,
    ...(opts.venueKey ? { venue_key: opts.venueKey } : {}),
    ...(opts.venue ? { venue: opts.venue } : {}),
    ...(opts.manuscriptKeys?.length ? { manuscript_keys: opts.manuscriptKeys } : {}),
    ...(opts.bundleName ? { bundle_name: opts.bundleName } : {}),
  };
  const res = (await paperEndpoints().submissionsExport(body)) as {
    receipt?: SubmissionBundleReceipt;
  };
  if (!res?.receipt) {
    throw new Error('Invalid export receipt response');
  }
  return res.receipt;
}
