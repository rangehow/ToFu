/**
 * Single canonical owner for Paper project overview, PDF/figure thumbnail
 * revision caching, revision-change predicates, and stale PDF viewer teardown.
 *
 * Centralizing revision keying and invalidation here prevents stale-PDF and
 * stale-figure regressions when a rebuild replaces bytes at the same URL or
 * removes `pdf_url` entirely.
 */
import type {
  PaperManuscriptOverview,
  PaperProjectOverview,
  PaperProjectSummary,
} from './project-overview-client';

export interface PaperPdfViewerSyncPorts {
  destroyViewer?: () => void;
  loadPdf?: (pdfUrl: string, options?: { initialPage?: number | null }) => unknown;
  showSourceOnlyLanding?: (ms: PaperManuscriptOverview) => void;
  showPaperLanding?: () => void;
}

export interface SyncPaperPdfViewerOptions {
  /** Prior manuscript displayed in the viewer, when known. */
  previous?: PaperManuscriptOverview | null;
  /** Force tearing down the viewer even if `previous` matches `next`. */
  forceTeardown?: boolean;
  /** Initial 1-based page requested when opening a PDF. */
  initialPage?: number | null;
}

export function normalizePaperProjectKey(projectPathOrId: string): string {
  return projectPathOrId.trim().replace(/[/\\]+$/, '');
}

/**
 * Canonical version fingerprint for PDF-derived previews (cover + figure PDFs)
 * and viewer freshness of one manuscript revision.
 */
export function manuscriptRevisionKey(
  ms: PaperManuscriptOverview | null | undefined,
): string {
  if (!ms) return '';
  return [
    ms.compile_status,
    ms.compiled_at_ms ?? '',
    ms.page_count,
    ms.check_health?.paper_hash ?? '',
    ms.pdf_rel_path ?? '',
    ms.pdf_url ?? '',
    ms.pdf_is_stale ? 'stale' : 'fresh',
  ].join(':');
}

/**
 * Return `true` when switching or refreshing from `before` to `after` requires
 * retiring the currently mounted PDF bytes (new manuscript, different URL,
 * removed PDF, or changed byte revision at the same URL).
 */
export function hasManuscriptPdfRevisionChanged(
  before: PaperManuscriptOverview | null | undefined,
  after: PaperManuscriptOverview | null | undefined,
): boolean {
  if (!before && !after) return false;
  if (!before || !after) return true;
  if (before.id !== after.id) return true;
  if ((before.pdf_url || '') !== (after.pdf_url || '')) return true;
  return manuscriptRevisionKey(before) !== manuscriptRevisionKey(after);
}

/** Canonical cache key for a PDF cover or figure thumbnail at one revision. */
export function pdfThumbnailCacheKey(
  pdfUrl: string,
  revision?: string | number | null,
): string {
  if (revision === null || revision === undefined || revision === '') return pdfUrl;
  return `${pdfUrl}#revision=${revision}`;
}

function collectOverviewAssetUrls(overview: PaperProjectOverview): Set<string> {
  const urls = new Set<string>();
  for (const ms of overview.manuscripts) {
    if (ms.pdf_url) urls.add(ms.pdf_url);
    for (const fig of ms.figures) {
      if (fig.file_url) urls.add(fig.file_url);
    }
  }
  return urls;
}

function thumbnailKeyMatchesAssetUrl(cacheKey: string, assetUrl: string): boolean {
  if (!assetUrl) return false;
  const revSep = cacheKey.indexOf('#revision=');
  const baseUrl = revSep >= 0 ? cacheKey.slice(0, revSep) : cacheKey;
  return baseUrl === assetUrl || baseUrl.endsWith(assetUrl);
}

/**
 * Coherent, exact-invalidation revision cache for Paper project overviews,
 * revision-keyed PDF/figure thumbnails, and the project summary list.
 */
export class PaperRevisionCache {
  private readonly overviews = new Map<string, PaperProjectOverview>();
  private readonly thumbnails = new Map<string, string>();
  private readonly thumbnailProjects = new Map<string, string>();
  private projectList: PaperProjectSummary[] | null = null;

  getOverview(projectPathOrId: string): PaperProjectOverview | null {
    const key = normalizePaperProjectKey(projectPathOrId);
    return key ? this.overviews.get(key) ?? null : null;
  }

  setOverview(requestKey: string, overview: PaperProjectOverview): void {
    const normalizedRequest = normalizePaperProjectKey(requestKey);
    const normalizedPath = overview.project_path
      ? normalizePaperProjectKey(overview.project_path)
      : '';
    const existing = (overview.project_id ? this.overviews.get(overview.project_id) : undefined)
      ?? (normalizedPath ? this.overviews.get(normalizedPath) : undefined)
      ?? (normalizedRequest ? this.overviews.get(normalizedRequest) : undefined)
      ?? null;

    if (existing) {
      this.evictSupersededThumbnails(existing, overview);
    }

    if (normalizedRequest) this.overviews.set(normalizedRequest, overview);
    if (normalizedPath) this.overviews.set(normalizedPath, overview);
    if (overview.project_id) this.overviews.set(overview.project_id, overview);
  }

  getProjectList(): PaperProjectSummary[] | null {
    return this.projectList;
  }

  setProjectList(projects: PaperProjectSummary[]): void {
    this.projectList = projects;
  }

  getThumbnail(
    pdfUrl: string,
    revision?: string | number | null,
  ): string | null {
    return this.thumbnails.get(pdfThumbnailCacheKey(pdfUrl, revision)) ?? null;
  }

  setThumbnail(
    pdfUrl: string,
    dataUrl: string,
    revision?: string | number | null,
    projectId?: string | null,
  ): void {
    const cacheKey = pdfThumbnailCacheKey(pdfUrl, revision);
    this.thumbnails.set(cacheKey, dataUrl);
    if (projectId) {
      this.thumbnailProjects.set(cacheKey, normalizePaperProjectKey(projectId));
    }
  }

  /**
   * Evict every overview alias, associated PDF/figure thumbnail, and cached
   * project summary list entry for one project without disturbing siblings.
   */
  invalidateProject(projectIdOrPath: string): void {
    const target = normalizePaperProjectKey(projectIdOrPath);
    if (!target) return;

    const evictedOverviews = new Set<PaperProjectOverview>();
    const direct = this.overviews.get(target);
    if (direct) evictedOverviews.add(direct);

    const matchIds = new Set<string>([target]);
    if (direct?.project_id) matchIds.add(normalizePaperProjectKey(direct.project_id));
    if (direct?.project_path) matchIds.add(normalizePaperProjectKey(direct.project_path));

    for (const [key, value] of [...this.overviews]) {
      const valueId = value.project_id ? normalizePaperProjectKey(value.project_id) : '';
      const valuePath = value.project_path ? normalizePaperProjectKey(value.project_path) : '';
      if (matchIds.has(key) || (valueId && matchIds.has(valueId)) || (valuePath && matchIds.has(valuePath))) {
        evictedOverviews.add(value);
        if (valueId) matchIds.add(valueId);
        if (valuePath) matchIds.add(valuePath);
        this.overviews.delete(key);
      }
    }

    const evictedAssetUrls = new Set<string>();
    for (const overview of evictedOverviews) {
      for (const url of collectOverviewAssetUrls(overview)) {
        evictedAssetUrls.add(url);
      }
    }

    for (const cacheKey of [...this.thumbnails.keys()]) {
      const ownerProject = this.thumbnailProjects.get(cacheKey);
      let shouldEvict = Boolean(ownerProject && matchIds.has(ownerProject));
      if (!shouldEvict && evictedAssetUrls.size > 0) {
        for (const assetUrl of evictedAssetUrls) {
          if (thumbnailKeyMatchesAssetUrl(cacheKey, assetUrl)) {
            shouldEvict = true;
            break;
          }
        }
      }
      if (shouldEvict) {
        this.thumbnails.delete(cacheKey);
        this.thumbnailProjects.delete(cacheKey);
      }
    }

    this.projectList = null;
  }

  invalidateAll(): void {
    this.overviews.clear();
    this.thumbnails.clear();
    this.thumbnailProjects.clear();
    this.projectList = null;
  }

  private evictSupersededThumbnails(
    previous: PaperProjectOverview,
    next: PaperProjectOverview,
  ): void {
    const nextById = new Map<string, PaperManuscriptOverview>(
      next.manuscripts.map((ms) => [ms.id, ms]),
    );
    const staleRevisions: Array<{ url: string; revision: string }> = [];

    for (const oldMs of previous.manuscripts) {
      const nextMs = nextById.get(oldMs.id);
      if (nextMs && !hasManuscriptPdfRevisionChanged(oldMs, nextMs)) continue;
      const oldRevision = manuscriptRevisionKey(oldMs);
      if (oldMs.pdf_url) staleRevisions.push({ url: oldMs.pdf_url, revision: oldRevision });
      for (const fig of oldMs.figures) {
        if (fig.file_url) staleRevisions.push({ url: fig.file_url, revision: oldRevision });
      }
    }

    if (staleRevisions.length === 0) return;

    for (const cacheKey of [...this.thumbnails.keys()]) {
      for (const stale of staleRevisions) {
        if (!thumbnailKeyMatchesAssetUrl(cacheKey, stale.url)) continue;
        const expectedSuffix = stale.revision ? `#revision=${stale.revision}` : '';
        if (!expectedSuffix || cacheKey.endsWith(expectedSuffix) || !cacheKey.includes('#revision=')) {
          this.thumbnails.delete(cacheKey);
          this.thumbnailProjects.delete(cacheKey);
          break;
        }
      }
    }
  }
}

export const paperRevisionCache = new PaperRevisionCache();

/**
 * Tear down the currently mounted PDF viewer whenever the target manuscript
 * is cleared, loses its `pdf_url`, is forcibly rebound (`previous == null`),
 * or changed revision/URL. Returns `true` when teardown ran.
 */
export function teardownStalePaperPdfViewer(
  ports: Pick<PaperPdfViewerSyncPorts, 'destroyViewer'>,
  previous: PaperManuscriptOverview | null | undefined,
  next: PaperManuscriptOverview | null | undefined,
): boolean {
  const needsTeardown = !next
    || !next.pdf_url
    || !previous
    || hasManuscriptPdfRevisionChanged(previous, next);
  if (!needsTeardown) return false;
  ports.destroyViewer?.();
  return true;
}

/**
 * Safely reconcile the mounted Paper PDF viewer for a manuscript selection,
 * handoff, or refresh: tears down any stale bytes first, then either loads
 * the new PDF URL, switches to the source-only landing, or returns to the
 * generic Paper landing.
 */
export function syncPaperPdfViewer(
  ports: PaperPdfViewerSyncPorts,
  next: PaperManuscriptOverview | null | undefined,
  options: SyncPaperPdfViewerOptions = {},
): boolean {
  const toreDown = teardownStalePaperPdfViewer(
    ports,
    options.forceTeardown ? null : options.previous,
    next,
  );
  if (!toreDown) return false;
  if (next?.pdf_url) {
    if (options.initialPage !== undefined) {
      void ports.loadPdf?.(next.pdf_url, { initialPage: options.initialPage });
    } else {
      void ports.loadPdf?.(next.pdf_url);
    }
  } else if (next) {
    ports.showSourceOnlyLanding?.(next);
  } else {
    ports.showPaperLanding?.();
  }
  return true;
}
