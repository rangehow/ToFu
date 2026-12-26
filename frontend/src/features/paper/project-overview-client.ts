/**
 * Typed client, in-memory cache, and bounded Page-1 PDF thumbnail renderer for
 * paper-centric project overviews (`GET /api/v4/projects/{project_id}/paper-overview`,
 * `GET /api/v4/paper/projects`, `GET /api/v4/paper/project-asset`).
 */
import { request as transportRequest } from '../../api/transport';
import { ensurePdfJs } from './pdf-loader';
import { resolvePaperPdfUrl } from './pdf-viewer';

export interface PaperSourceFileInfo {
  path: string;
  role: string;
  line_count: number;
  word_count: number;
  modified_at_ms: number | null;
}

export interface PaperSectionItem {
  index: number;
  level: number;
  number: string;
  title: string;
  summary: string;
  anchor: string;
  source_file: string;
  line: number;
  page_hint: number | null;
  word_count: number;
}

export interface PaperVisualAsset {
  kind: 'figure' | 'table' | string;
  index: number;
  label: string;
  caption: string;
  section: string;
  asset_rel_path: string | null;
  file_url: string | null;
  previewable: boolean;
  source_file: string;
  line: number | null;
  page_hint: number | null;
}

export interface PaperCheckIssue {
  severity: 'error' | 'warning' | 'info' | string;
  code: string;
  message: string;
  source_file: string;
  line: number | null;
  page_hint: number | null;
  source: string;
}

export type ReviewAxis = 'oa' | 'soundness' | 'excitement' | 'novelty' | 'reproducibility' | 'confidence';

export interface PaperCheckHealth {
  paper_hash?: string;
  simulated_review?: {
    venue: string;
    axes: Partial<Record<ReviewAxis, { score: number; reason: string }>>;
    revision_plan: string;
  };
  review_score: string | null;
  review_venue: string | null;
  review_summary: string | null;
  open_blocker_count: number;
  warning_count: number;
  passed_checks: boolean;
  issues: PaperCheckIssue[];
}

export interface PaperChangedFile {
  path: string;
  status: string;
  section_hints: string[];
  modified_at_ms: number | null;
}

export interface PaperRecentCommit {
  sha: string;
  summary: string;
  timestamp_ms: number | null;
  files: string[];
}

export interface PaperRecentChanges {
  is_git_repo: boolean;
  summary: string;
  changed_files: PaperChangedFile[];
  recent_commits: PaperRecentCommit[];
}

export interface VenueGateSummary {
  venue: string | null;
  stage: string | null;
  paper_type: string | null;
  passed: boolean | null;
  page_limit: number | null;
  errors: string[];
  warnings: string[];
}

export interface SimulatedReviewSummary {
  simulated: boolean;
  source: string;
  venue?: string | null;
  overall_score?: string | null;
  decision?: string | null;
  summary?: string | null;
  axes: Partial<Record<ReviewAxis, { score: number; reason: string }>> | Record<string, unknown>;
  revision_plan: string;
  weaknesses: string[];
}

export interface SubmissionOverride {
  force_submit: boolean;
  reason: string;
  updated_at_ms?: number | null;
}

export interface SubmissionGateSummary {
  blockers: number;
  warnings: number;
  passed_checks: boolean;
  compile_status: string;
  has_source_checks: boolean;
  review_decision?: string | null;
}

export interface MultiModelPanelSummary {
  schema?: string;
  venue?: string;
  consensus_decision?: string;
  accepted_ccfa?: boolean;
  unbiased_multi_model?: boolean;
  independent_model_count?: number;
  distinct_creator_families?: string[];
  mean_venue_overall?: number;
  ac_venue_overall?: number;
  scale_max?: number;
  pdf_sha256?: string;
  fatal_flaws?: string[];
  blocking_gaps?: string[];
}

/** Backend-derived submission verdict; the browser never computes it. */
export interface SubmissionReadiness {
  venue?: string | null;
  year?: number | null;
  verdict: 'green' | 'amber' | 'red' | 'unknown' | string;
  reasons: string[];
  blocking_gaps: string[];
  next_actions: string[];
  gate_summary: SubmissionGateSummary;
  venue_policy?: VenueGateSummary | null;
  simulated_review?: SimulatedReviewSummary | null;
  multi_model_panel?: MultiModelPanelSummary | null;
  user_override?: SubmissionOverride | null;
}

export interface ReadingGuideStep {
  step: number;
  id: string;
  title: string;
  summary: string;
  bullets: string[];
  section_anchor: string;
  section_title: string;
  source_file: string;
  line: number | null;
  page_hint: number | null;
  asset_urls: string[];
  status: 'ready' | 'attention' | 'clean' | 'empty' | string;
}

export interface PaperManuscriptOverview {
  id: string;
  title: string;
  authors: string[];
  venue_hint: string | null;
  abstract_text: string;
  main_tex_path: string | null;
  source_files: PaperSourceFileInfo[];
  pdf_rel_path: string | null;
  pdf_url: string | null;
  compile_status: 'compiled' | 'building' | 'error' | 'source_only' | string;
  compiled_at_ms: number | null;
  pdf_is_stale: boolean;
  page_count: number;
  word_count: number;
  figure_count: number;
  table_count: number;
  citation_count: number;
  bib_entry_count: number;
  sections: PaperSectionItem[];
  figures: PaperVisualAsset[];
  check_health: PaperCheckHealth;
  /** Backend-derived honest submission readiness. Absent on older payloads. */
  submission_readiness?: SubmissionReadiness;
  recent_changes: PaperRecentChanges;
  reading_guide: ReadingGuideStep[];
  /** Optional classification emitted by newer backend versions. */
  kind?: string;
  role?: string;
  category?: string;
  is_auxiliary?: boolean;
}

export interface PaperProjectOverview {
  project_id: string;
  project_path: string;
  project_name: string;
  is_paper_project: boolean;
  primary_manuscript_id: string | null;
  manuscripts: PaperManuscriptOverview[];
  scanned_at_ms: number;
}

export interface PaperBriefSummary {
  id: string;
  title: string;
  venue_hint: string | null;
  target_venue?: string | null;
  compile_status: 'compiled' | 'building' | 'error' | 'source_only' | string;
  compiled_at_ms?: number | null;
  pdf_is_stale?: boolean;
  page_count: number;
  main_tex_path: string | null;
  pdf_url: string | null;
  verdict?: string;
  open_blocker_count?: number;
  panel_score?: number | null;
  panel_scale_max?: number | null;
  panel_decision?: string | null;
  panel_accepted_ccfa?: boolean | null;
  force_submit?: boolean;
}

export interface PaperProjectSummary {
  project_id: string;
  project_path: string;
  project_name: string;
  manuscript_id: string;
  title: string;
  venue_hint: string | null;
  compile_status: 'compiled' | 'building' | 'error' | 'source_only' | string;
  compiled_at_ms: number | null;
  pdf_is_stale: boolean;
  pdf_url: string | null;
  page_count: number;
  figure_count: number;
  table_count: number;
  citation_count: number;
  review_score: string | null;
  open_blocker_count: number;
  verdict?: string;
  manuscript_count: number;
  excluded_aux_count?: number;
  papers?: PaperBriefSummary[];
}

export type PaperOverviewFetchResult =
  | { status: 'ok'; data: PaperProjectOverview }
  | { status: 'aborted' }
  | { status: 'error'; message: string };

interface SharedFlight<T> {
  promise: Promise<T>;
  controller: AbortController;
  waiters: number;
  settled: boolean;
}

const overviewCache = new Map<string, PaperProjectOverview>();
const overviewInflight = new Map<string, SharedFlight<PaperOverviewFetchResult>>();
const sourceTextInflight = new Map<string, SharedFlight<string | null>>();
const thumbnailCache = new Map<string, string>();
const thumbnailInflight = new Map<string, SharedFlight<string | null>>();
let cachedProjectList: PaperProjectSummary[] | null = null;
let inflightProjectList: SharedFlight<PaperProjectSummary[]> | null = null;

function awaitSharedFlight<T>(
  flight: SharedFlight<T>,
  signal: AbortSignal | undefined,
  onAbortValue: T,
  onLastAbort?: () => void,
): Promise<T> {
  if (signal?.aborted) return Promise.resolve(onAbortValue);
  flight.waiters += 1;
  return new Promise<T>((resolve) => {
    let done = false;
    const finish = (value: T, aborted: boolean) => {
      if (done) return;
      done = true;
      signal?.removeEventListener('abort', onAbort);
      flight.waiters = Math.max(0, flight.waiters - 1);
      if (aborted && !flight.settled && flight.waiters === 0) {
        flight.controller.abort();
        onLastAbort?.();
      }
      resolve(value);
    };
    const onAbort = () => finish(onAbortValue, true);
    signal?.addEventListener('abort', onAbort, { once: true });
    flight.promise.then(
      (value) => finish(value, false),
      () => finish(onAbortValue, false),
    );
  });
}

function normalizeKey(projectPath: string): string {
  return projectPath.trim().replace(/[/\\]+$/, '');
}

const BASE64URL_ALPHABET = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_';

function bytesToBase64Url(bytes: Uint8Array): string {
  let out = '';
  let i = 0;
  for (; i + 2 < bytes.length; i += 3) {
    const n = (bytes[i]! << 16) | (bytes[i + 1]! << 8) | bytes[i + 2]!;
    out += BASE64URL_ALPHABET[(n >>> 18) & 63]!
      + BASE64URL_ALPHABET[(n >>> 12) & 63]!
      + BASE64URL_ALPHABET[(n >>> 6) & 63]!
      + BASE64URL_ALPHABET[n & 63]!;
  }
  const rem = bytes.length - i;
  if (rem === 1) {
    const n = bytes[i]!;
    out += BASE64URL_ALPHABET[n >>> 2]! + BASE64URL_ALPHABET[(n & 3) << 4]!;
  } else if (rem === 2) {
    const n = (bytes[i]! << 8) | bytes[i + 1]!;
    out += BASE64URL_ALPHABET[n >>> 10]!
      + BASE64URL_ALPHABET[(n >>> 4) & 63]!
      + BASE64URL_ALPHABET[(n & 15) << 2]!;
  }
  return out;
}

/** Encode a UTF-8 project path into URL-safe base64 without padding. */
export function encodeProjectIdSegment(projectPathOrId: string): string {
  const trimmed = projectPathOrId.trim();
  if (/^[0-9a-f]{16}$/i.test(trimmed)) return trimmed;
  return bytesToBase64Url(new TextEncoder().encode(trimmed));
}

export function getCachedProjectPaperOverview(projectPathOrId: string): PaperProjectOverview | null {
  const key = normalizeKey(projectPathOrId);
  return overviewCache.get(key) ?? null;
}

export function getCachedPaperProjects(): PaperProjectSummary[] | null {
  return cachedProjectList;
}

function pdfThumbnailCacheKey(
  pdfUrl: string,
  revision?: string | number | null,
): string {
  if (revision === null || revision === undefined || revision === '') return pdfUrl;
  return `${pdfUrl}#revision=${revision}`;
}

/** Version fingerprint for PDF-derived previews of one manuscript revision. */
export function manuscriptPdfRevision(
  ms: PaperManuscriptOverview | null | undefined,
): string {
  if (!ms) return '';
  return [
    ms.compile_status,
    ms.compiled_at_ms ?? '',
    ms.page_count,
    ms.check_health?.paper_hash ?? '',
    ms.pdf_rel_path ?? '',
    ms.pdf_is_stale ? 'stale' : 'fresh',
  ].join(':');
}

export function getCachedPdfThumbnail(
  pdfUrl: string,
  revision?: string | number | null,
): string | null {
  return thumbnailCache.get(pdfThumbnailCacheKey(pdfUrl, revision)) ?? null;
}

/** Record or clear one manuscript's submission override through the backend owner. */
export async function recordPaperSubmissionOverride(
  project: { project_id: string; project_path: string },
  manuscriptId: string,
  forceSubmit: boolean,
  reason: string,
  signal?: AbortSignal,
): Promise<{ user_override: SubmissionOverride | null } | null> {
  try {
    const data = await transportRequest<{ manuscript_id: string; user_override: SubmissionOverride | null } | null>(
      `/api/v4/projects/${encodeURIComponent(project.project_id)}/paper-submission-override`,
      {
        method: 'POST',
        json: { manuscript_id: manuscriptId, force_submit: forceSubmit, reason },
        signal,
        onError: 'null',
      },
    );
    if (!data || typeof data !== 'object') return null;
    const pathKey = normalizeKey(project.project_path);
    if (pathKey) overviewCache.delete(pathKey);
    overviewCache.delete(project.project_id);
    for (const [key, value] of [...overviewCache]) {
      if (value.project_id === project.project_id || value.project_path === project.project_path) {
        overviewCache.delete(key);
      }
    }
    return { user_override: data.user_override ?? null };
  } catch (error) {
    if (!signal?.aborted) {
      console.warn('[PaperOverview] recordPaperSubmissionOverride failed:', error);
    }
    return null;
  }
}

export function clearPaperProjectOverviewCaches(): void {
  for (const flight of overviewInflight.values()) {
    try { flight.controller.abort(); } catch { /* ignore */ }
  }
  for (const flight of sourceTextInflight.values()) {
    try { flight.controller.abort(); } catch { /* ignore */ }
  }
  for (const flight of thumbnailInflight.values()) {
    try { flight.controller.abort(); } catch { /* ignore */ }
  }
  try { inflightProjectList?.controller.abort(); } catch { /* ignore */ }
  overviewCache.clear();
  overviewInflight.clear();
  sourceTextInflight.clear();
  thumbnailCache.clear();
  thumbnailInflight.clear();
  cachedProjectList = null;
  inflightProjectList = null;
}

export async function fetchProjectPaperOverviewResult(
  projectPathOrId: string,
  options: { force?: boolean; signal?: AbortSignal } = {},
): Promise<PaperOverviewFetchResult> {
  const key = normalizeKey(projectPathOrId);
  if (!key) return { status: 'error', message: 'Empty project identifier' };
  if (options.signal?.aborted) return { status: 'aborted' };

  if (!options.force) {
    const cached = overviewCache.get(key);
    if (cached) return { status: 'ok', data: cached };
    const existing = overviewInflight.get(key);
    if (existing && !existing.controller.signal.aborted) {
      return awaitSharedFlight(existing, options.signal, { status: 'aborted' }, () => {
        if (overviewInflight.get(key) === existing) overviewInflight.delete(key);
      });
    }
  }

  const isHexId = /^[0-9a-f]{16}$/i.test(key);
  const segment = isHexId ? key : encodeProjectIdSegment(key);
  const query = isHexId ? undefined : { path: key };
  const controller = new AbortController();

  const flight: SharedFlight<PaperOverviewFetchResult> = {
    controller,
    waiters: 0,
    settled: false,
    promise: Promise.resolve({ status: 'aborted' }),
  };

  flight.promise = (async (): Promise<PaperOverviewFetchResult> => {
    try {
      const data = await transportRequest<PaperProjectOverview | null>(
        `/api/v4/projects/${encodeURIComponent(segment)}/paper-overview`,
        {
          method: 'GET',
          ...(query ? { query } : {}),
          signal: controller.signal,
          onError: 'null',
        },
      );
      if (controller.signal.aborted) return { status: 'aborted' };
      if (!data || typeof data !== 'object' || typeof data.is_paper_project !== 'boolean') {
        return { status: 'error', message: 'Invalid paper overview response' };
      }
      overviewCache.set(key, data);
      if (data.project_path) overviewCache.set(normalizeKey(data.project_path), data);
      if (data.project_id) overviewCache.set(data.project_id, data);
      return { status: 'ok', data };
    } catch (err) {
      if (controller.signal.aborted) return { status: 'aborted' };
      return { status: 'error', message: err instanceof Error ? err.message : String(err ?? '') };
    } finally {
      flight.settled = true;
      if (overviewInflight.get(key) === flight) overviewInflight.delete(key);
    }
  })();

  overviewInflight.set(key, flight);
  return awaitSharedFlight(flight, options.signal, { status: 'aborted' }, () => {
    if (overviewInflight.get(key) === flight) overviewInflight.delete(key);
  });
}

export async function fetchProjectPaperOverview(
  projectPathOrId: string,
  options: { force?: boolean; signal?: AbortSignal } = {},
): Promise<PaperProjectOverview | null> {
  const result = await fetchProjectPaperOverviewResult(projectPathOrId, options);
  return result.status === 'ok' ? result.data : null;
}

export async function fetchPaperProjectsList(
  options: { force?: boolean; signal?: AbortSignal } = {},
): Promise<PaperProjectSummary[]> {
  if (options.signal?.aborted) return cachedProjectList ?? [];
  if (!options.force) {
    if (cachedProjectList) return cachedProjectList;
    if (inflightProjectList && !inflightProjectList.controller.signal.aborted) {
      const shared = inflightProjectList;
      return awaitSharedFlight(shared, options.signal, cachedProjectList ?? [], () => {
        if (inflightProjectList === shared) inflightProjectList = null;
      });
    }
  }

  const controller = new AbortController();
  const flight: SharedFlight<PaperProjectSummary[]> = {
    controller,
    waiters: 0,
    settled: false,
    promise: Promise.resolve([]),
  };

  flight.promise = (async (): Promise<PaperProjectSummary[]> => {
    try {
      const data = await transportRequest<{ projects?: PaperProjectSummary[] } | null>(
        '/api/v4/paper/projects',
        {
          method: 'GET',
          signal: controller.signal,
          onError: 'null',
        },
      );
      if (controller.signal.aborted) return cachedProjectList ?? [];
      if (!data || !Array.isArray(data.projects)) {
        // Do not poison cache with an empty list on transient transport failures.
        return cachedProjectList ?? [];
      }
      cachedProjectList = data.projects;
      return data.projects;
    } catch {
      return cachedProjectList ?? [];
    } finally {
      flight.settled = true;
      if (inflightProjectList === flight) inflightProjectList = null;
    }
  })();

  inflightProjectList = flight;
  return awaitSharedFlight(flight, options.signal, cachedProjectList ?? [], () => {
    if (inflightProjectList === flight) inflightProjectList = null;
  });
}

export async function fetchProjectPaperSourceText(
  projectPathOrId: string,
  relFile: string,
  signal?: AbortSignal,
): Promise<string | null> {
  const key = normalizeKey(projectPathOrId);
  const trimmedFile = relFile.trim();
  if (!key || !trimmedFile || signal?.aborted) return null;
  const flightKey = JSON.stringify([key, trimmedFile]);
  const existing = sourceTextInflight.get(flightKey);
  if (existing && !existing.controller.signal.aborted) {
    return awaitSharedFlight(existing, signal, null, () => {
      if (sourceTextInflight.get(flightKey) === existing) sourceTextInflight.delete(flightKey);
    });
  }

  const isHexId = /^[0-9a-f]{16}$/i.test(key);
  const query: Record<string, string> = isHexId
    ? { project: key, file: trimmedFile }
    : { project: encodeProjectIdSegment(key), path: key, file: trimmedFile };
  const controller = new AbortController();
  const flight: SharedFlight<string | null> = {
    controller,
    waiters: 0,
    settled: false,
    promise: Promise.resolve(null),
  };

  flight.promise = (async (): Promise<string | null> => {
    try {
      const resp = await transportRequest<Response | null>(
        '/api/v4/paper/project-asset',
        {
          method: 'GET',
          query,
          parse: 'response',
          signal: controller.signal,
          onError: 'null',
        },
      );
      if (controller.signal.aborted || !resp || !resp.ok) return null;
      const text = await resp.text();
      return controller.signal.aborted ? null : text;
    } catch (error) {
      if (!controller.signal.aborted) {
        console.warn('[PaperOverview] fetchPaperSourceText failed:', error);
      }
      return null;
    } finally {
      flight.settled = true;
      if (sourceTextInflight.get(flightKey) === flight) sourceTextInflight.delete(flightKey);
    }
  })();

  sourceTextInflight.set(flightKey, flight);
  return awaitSharedFlight(flight, signal, null, () => {
    if (sourceTextInflight.get(flightKey) === flight) sourceTextInflight.delete(flightKey);
  });
}

export function resolvePaperAssetUrl(url: string | null | undefined): string {
  if (!url) return '';
  const trimmed = url.trim();
  if (!trimmed || trimmed.startsWith('//')) return '';
  if (/^(?:blob:|https?:)/i.test(trimmed)) return trimmed;
  if (/^data:(?:image\/(?:png|jpe?g|webp|gif|avif|bmp)|application\/pdf);base64,/i.test(trimmed)) {
    return trimmed;
  }
  if (/^[a-z][a-z0-9+.-]*:/i.test(trimmed)) return '';
  return resolvePaperPdfUrl(trimmed);
}

/**
 * Render Page 1 of an authenticated PDF into a cached data URL thumbnail via
 * `pdfjs-dist` (`ensurePdfJs`). Always destroys the loading task and temporary
 * PDF document so zero worker/canvas memory leaks across project switches.
 */
export async function renderPdfCoverThumbnail(
  rawPdfUrl: string,
  targetWidthPx = 220,
  signal?: AbortSignal,
  revision?: string | number | null,
): Promise<string | null> {
  if (!rawPdfUrl || signal?.aborted) return null;
  const url = resolvePaperAssetUrl(rawPdfUrl);
  const cacheKey = pdfThumbnailCacheKey(url, revision);
  const cached = thumbnailCache.get(cacheKey);
  if (cached) return cached;
  const existing = thumbnailInflight.get(cacheKey);
  if (existing && !existing.controller.signal.aborted) {
    return awaitSharedFlight(existing, signal, null, () => {
      if (thumbnailInflight.get(cacheKey) === existing) thumbnailInflight.delete(cacheKey);
    });
  }

  const controller = new AbortController();
  const flight: SharedFlight<string | null> = {
    controller,
    waiters: 0,
    settled: false,
    promise: Promise.resolve(null),
  };

  flight.promise = (async (): Promise<string | null> => {
    let loadingTask: { promise: Promise<any>; destroy?: () => Promise<void> | void } | null = null;
    let doc: { getPage(n: number): Promise<any>; destroy(): Promise<void> } | null = null;
    const onAbort = () => {
      try { void loadingTask?.destroy?.(); } catch { /* best effort */ }
    };
    controller.signal.addEventListener('abort', onAbort, { once: true });
    try {
      const pdfjs = await ensurePdfJs();
      if (controller.signal.aborted) return null;
      loadingTask = pdfjs.getDocument({
        url,
        withCredentials: true,
        isEvalSupported: false,
      });
      doc = await loadingTask.promise;
      if (!doc || controller.signal.aborted) return null;
      const page = await doc.getPage(1);
      if (controller.signal.aborted) return null;
      const baseViewport = page.getViewport({ scale: 1 });
      const dpr = Math.min(window.devicePixelRatio || 1, 2);
      const scale = Math.max(0.25, Math.min(2, (targetWidthPx * dpr) / Math.max(baseViewport.width, 1)));
      const viewport = page.getViewport({ scale });

      const canvas = document.createElement('canvas');
      canvas.width = Math.max(1, Math.round(viewport.width));
      canvas.height = Math.max(1, Math.round(viewport.height));
      const ctx = canvas.getContext('2d');
      if (!ctx) return null;
      await page.render({ canvasContext: ctx, viewport }).promise;
      if (controller.signal.aborted) return null;
      const dataUrl = canvas.toDataURL('image/png');
      if (dataUrl && dataUrl.startsWith('data:image/')) {
        thumbnailCache.set(cacheKey, dataUrl);
        return dataUrl;
      }
      return null;
    } catch (error) {
      if (!controller.signal.aborted) {
        console.warn('[PaperOverview] renderPdfCoverThumbnail failed:', error);
      }
      return null;
    } finally {
      controller.signal.removeEventListener('abort', onAbort);
      flight.settled = true;
      if (thumbnailInflight.get(cacheKey) === flight) thumbnailInflight.delete(cacheKey);
      if (doc) {
        try { await doc.destroy(); } catch { /* best effort cleanup */ }
      } else if (loadingTask?.destroy) {
        try { await loadingTask.destroy(); } catch { /* best effort cleanup */ }
      }
    }
  })();

  thumbnailInflight.set(cacheKey, flight);
  return awaitSharedFlight(flight, signal, null, () => {
    if (thumbnailInflight.get(cacheKey) === flight) thumbnailInflight.delete(cacheKey);
  });
}

/** Synthesize clean plain-text context from a structured manuscript overview so
 * Paper Mode Q&A / Report / Review tabs have immediate grounded paper context. */
export function buildManuscriptContextText(ms: PaperManuscriptOverview): string {
  const parts: string[] = [];
  if (ms.title) parts.push(`# ${ms.title}`);
  if (ms.authors.length) parts.push(`Authors: ${ms.authors.join(', ')}`);
  if (ms.venue_hint) parts.push(`Venue: ${ms.venue_hint}`);
  if (ms.abstract_text) parts.push(`\n## Abstract\n${ms.abstract_text}`);
  if (ms.sections.length) {
    parts.push('\n## Sections');
    for (const sec of ms.sections) {
      const pageTag = sec.page_hint ? ` (p.${sec.page_hint})` : '';
      parts.push(`### ${sec.number} ${sec.title}${pageTag}`);
      if (sec.summary) parts.push(sec.summary);
    }
  }
  if (ms.figures.length) {
    parts.push('\n## Figures & Tables');
    for (const fig of ms.figures) {
      const label = fig.kind === 'table' ? `Table ${fig.index}` : `Figure ${fig.index}`;
      if (fig.caption) parts.push(`- ${label}: ${fig.caption}`);
    }
  }
  return parts.join('\n');
}
