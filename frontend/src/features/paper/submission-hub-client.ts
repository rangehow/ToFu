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
import type {
  BundledPaperReceipt,
  CampaignManuscriptRef,
  CreateCampaignInput,
  NormalizedVenueInfo,
  PaperSubmissionBundleZipBody,
  PaperSubmissionExportBody,
  SmartVenueGroup,
  SubmissionBundleReceipt,
  SubmissionCampaign,
  SubmissionHubData,
  SubmissionPaperItem,
  SubmissionStage,
  UpdateCampaignInput,
  VenuePolicyRuleBrief,
  VenuePolicySummary,
  VenuePresetItem,
} from '../../api/paper-endpoint-types';

export type {
  BundledPaperReceipt,
  CampaignManuscriptRef,
  CreateCampaignInput,
  NormalizedVenueInfo,
  SmartVenueGroup,
  SubmissionBundleReceipt,
  SubmissionCampaign,
  SubmissionHubData,
  SubmissionPaperItem,
  SubmissionStage,
  UpdateCampaignInput,
  VenuePolicyRuleBrief,
  VenuePolicySummary,
  VenuePresetItem,
};

export interface SubmissionHubStoreState {
  status: 'idle' | 'loading' | 'ready' | 'error';
  refreshing: boolean;
  data: SubmissionHubData | null;
  error: string | null;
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
  const res = await paperEndpoints().campaignsCreate(input);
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
  const res = await paperEndpoints().campaignsUpdate(campaignId, patch);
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
  const body: PaperSubmissionBundleZipBody = {};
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
  const body: PaperSubmissionExportBody = {
    export_dir: opts.exportDir,
    ...(opts.bundleName ? { bundle_name: opts.bundleName } : {}),
    ...(opts.manuscriptKeys?.length ? { manuscript_keys: opts.manuscriptKeys } : {}),
    ...(typeof opts.markPackaged === 'boolean' ? { mark_packaged: opts.markPackaged } : {}),
  };
  const res = await paperEndpoints().campaignsExport(campaignId, body);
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
  const body: PaperSubmissionBundleZipBody = {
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
  const body: PaperSubmissionExportBody = {
    export_dir: opts.exportDir,
    ...(opts.venueKey ? { venue_key: opts.venueKey } : {}),
    ...(opts.venue ? { venue: opts.venue } : {}),
    ...(opts.manuscriptKeys?.length ? { manuscript_keys: opts.manuscriptKeys } : {}),
    ...(opts.bundleName ? { bundle_name: opts.bundleName } : {}),
  };
  const res = await paperEndpoints().submissionsExport(body);
  if (!res?.receipt) {
    throw new Error('Invalid export receipt response');
  }
  return res.receipt;
}
