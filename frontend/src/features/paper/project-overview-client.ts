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

export interface PaperCheckHealth {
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
  recent_changes: PaperRecentChanges;
  reading_guide: ReadingGuideStep[];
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
  manuscript_count: number;
}

const overviewCache = new Map<string, PaperProjectOverview>();
const overviewInflight = new Map<string, Promise<PaperProjectOverview | null>>();
const thumbnailCache = new Map<string, string>();
const thumbnailInflight = new Map<string, Promise<string | null>>();
let cachedProjectList: PaperProjectSummary[] | null = null;
let inflightProjectList: Promise<PaperProjectSummary[]> | null = null;

function normalizeKey(projectPath: string): string {
  return projectPath.trim().replace(/[/\\]+$/, '');
}

/** Encode a UTF-8 project path into URL-safe base64 without padding. */
export function encodeProjectIdSegment(projectPathOrId: string): string {
  const trimmed = projectPathOrId.trim();
  if (/^[0-9a-f]{16}$/i.test(trimmed)) return trimmed;
  try {
    const bytes = new TextEncoder().encode(trimmed);
    let binary = '';
    for (const byte of bytes) binary += String.fromCharCode(byte);
    return btoa(binary).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/g, '');
  } catch {
    return 'by-path';
  }
}

export function getCachedProjectPaperOverview(projectPathOrId: string): PaperProjectOverview | null {
  const key = normalizeKey(projectPathOrId);
  return overviewCache.get(key) ?? null;
}

export function getCachedPaperProjects(): PaperProjectSummary[] | null {
  return cachedProjectList;
}

export function getCachedPdfThumbnail(pdfUrl: string): string | null {
  return thumbnailCache.get(pdfUrl) ?? null;
}

export function clearPaperProjectOverviewCaches(): void {
  overviewCache.clear();
  overviewInflight.clear();
  thumbnailCache.clear();
  thumbnailInflight.clear();
  cachedProjectList = null;
  inflightProjectList = null;
}

export async function fetchProjectPaperOverview(
  projectPathOrId: string,
  options: { force?: boolean; signal?: AbortSignal } = {},
): Promise<PaperProjectOverview | null> {
  const key = normalizeKey(projectPathOrId);
  if (!key) return null;
  if (!options.force) {
    const cached = overviewCache.get(key);
    if (cached) return cached;
    const active = overviewInflight.get(key);
    if (active) return active;
  }

  const isHexId = /^[0-9a-f]{16}$/i.test(key);
  const segment = isHexId ? key : encodeProjectIdSegment(key);
  const query = isHexId ? undefined : { path: key };

  const task = (async (): Promise<PaperProjectOverview | null> => {
    try {
      const data = await transportRequest<PaperProjectOverview | null>(
        `/api/v4/projects/${encodeURIComponent(segment)}/paper-overview`,
        {
          method: 'GET',
          ...(query ? { query } : {}),
          signal: options.signal,
          onError: 'null',
        },
      );
      if (!data || typeof data !== 'object' || typeof data.is_paper_project !== 'boolean') {
        return null;
      }
      overviewCache.set(key, data);
      if (data.project_path) overviewCache.set(normalizeKey(data.project_path), data);
      if (data.project_id) overviewCache.set(data.project_id, data);
      return data;
    } catch {
      return null;
    } finally {
      overviewInflight.delete(key);
    }
  })();

  overviewInflight.set(key, task);
  return task;
}

export async function fetchPaperProjectsList(
  options: { force?: boolean; signal?: AbortSignal } = {},
): Promise<PaperProjectSummary[]> {
  if (!options.force) {
    if (cachedProjectList) return cachedProjectList;
    if (inflightProjectList) return inflightProjectList;
  }

  const task = (async (): Promise<PaperProjectSummary[]> => {
    try {
      const data = await transportRequest<{ projects?: PaperProjectSummary[] } | null>(
        '/api/v4/paper/projects',
        {
          method: 'GET',
          signal: options.signal,
          onError: 'null',
        },
      );
      const list = Array.isArray(data?.projects) ? data.projects : [];
      cachedProjectList = list;
      return list;
    } catch {
      return cachedProjectList ?? [];
    } finally {
      inflightProjectList = null;
    }
  })();

  inflightProjectList = task;
  return task;
}

export async function fetchProjectPaperSourceText(
  projectPathOrId: string,
  relFile: string,
  signal?: AbortSignal,
): Promise<string | null> {
  const key = normalizeKey(projectPathOrId);
  if (!key || !relFile.trim()) return null;
  const isHexId = /^[0-9a-f]{16}$/i.test(key);
  const query: Record<string, string> = isHexId
    ? { project: key, file: relFile.trim() }
    : { project: encodeProjectIdSegment(key), path: key, file: relFile.trim() };
  try {
    const resp = await transportRequest<Response | null>(
      '/api/v4/paper/project-asset',
      {
        method: 'GET',
        query,
        parse: 'response',
        signal,
        onError: 'null',
      },
    );
    if (!resp || !resp.ok) return null;
    return await resp.text();
  } catch {
    return null;
  }
}

export function resolvePaperAssetUrl(url: string | null | undefined): string {
  if (!url) return '';
  if (/^(?:blob:|data:|https?:)/i.test(url)) return url;
  return resolvePaperPdfUrl(url);
}

/**
 * Render Page 1 of an authenticated PDF into a cached data URL thumbnail via
 * `pdfjs-dist` (`ensurePdfJs`). Always destroys the temporary PDF document so
 * zero worker/canvas memory leaks across project switches.
 */
export async function renderPdfCoverThumbnail(
  rawPdfUrl: string,
  targetWidthPx = 220,
): Promise<string | null> {
  if (!rawPdfUrl) return null;
  const url = resolvePaperAssetUrl(rawPdfUrl);
  const cached = thumbnailCache.get(url);
  if (cached) return cached;
  const active = thumbnailInflight.get(url);
  if (active) return active;

  const task = (async (): Promise<string | null> => {
    let doc: { getPage(n: number): Promise<any>; destroy(): Promise<void> } | null = null;
    try {
      const pdfjs = await ensurePdfJs();
      const loadingTask = pdfjs.getDocument({
        url,
        withCredentials: true,
        isEvalSupported: false,
      });
      doc = await loadingTask.promise;
      if (!doc) return null;
      const page = await doc.getPage(1);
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
      const dataUrl = canvas.toDataURL('image/png');
      if (dataUrl && dataUrl.startsWith('data:image/')) {
        thumbnailCache.set(url, dataUrl);
        return dataUrl;
      }
      return null;
    } catch {
      return null;
    } finally {
      thumbnailInflight.delete(url);
      if (doc) {
        try { await doc.destroy(); } catch { /* best effort cleanup */ }
      }
    }
  })();

  thumbnailInflight.set(url, task);
  return task;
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
