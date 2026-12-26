import { safeDate } from '../../core/format';
import { destroyPodcastRuntime } from './podcast-runtime';
import { destroyVideoRuntime } from './video-runtime';
import { featureRegistry } from '../../feature-registry';
import { escapeHtml as escape } from '../../html-safety';
import { clearLitContainer, html, nothing, repeat, safeLitRender, type TemplateResult } from './lit-render';
import {
  clearActiveProjectPaper,
  getActiveProjectPaper,
  openProjectInPaperMode,
} from './project-bridge';
import {
  buildManuscriptContextText,
  type PaperManuscriptOverview,
  fetchPaperProjectsList,
  fetchProjectPaperOverview,
  getCachedPaperProjects,
  getCachedProjectPaperOverview,
  type PaperProjectSummary,
} from './project-overview-client';
import { teardownStalePaperPdfViewer } from './revision-cache';
import {
  classifyProjectManuscripts,
  formatManuscriptDisplay,
  formatProjectSummaryTitle,
} from './project-paper-presenter';
import {
  getSubmissionHubState,
  loadSubmissionHub,
  subscribeSubmissionHub,
  type SubmissionPaperItem,
} from './submission-hub-client';

import {
  readBrowserStorage,
  removeBrowserStorage,
  writeBrowserStorage,
} from '../../core/browser-storage';
import type { I18nKey } from '../../i18n';
type JsonObject = Record<string, unknown>;
export type PaperSaveScope = 'all' | 'metadata' | 'qa';

interface PaperFolder extends JsonObject {
  id: string;
  name: string;
  color?: string;
  collapsed?: boolean;
  order?: number;
  createdAt?: number;
}

interface PaperEntry extends JsonObject {
  id: string;
  title: string;
  pdfUrl?: string;
  pdfFilename?: string;
  arxivId?: string;
  parsedText?: string;
  qaHistory?: JsonObject[];
  paperHash?: string;
  images?: unknown[];
  createdAt?: number;
  pageCount?: number;
  recommendWhy?: string;
  folderId?: string;
  hasReport?: boolean;
  _persisted?: boolean;
  _detailLoaded?: boolean;
  _detailAccess?: number;
}

interface PendingPaperSave {
  paperId: string;
  entry: PaperEntry;
  fields: number;
  first: boolean;
  promise: Promise<unknown>;
}

interface RecommendCard extends JsonObject {
  arxiv_id?: string;
  title?: string;
  why?: string;
}

interface PaperLibraryApi {
  libraryUpsert(id: string, body: JsonObject): Promise<JsonObject | null>;
  libraryList(): Promise<JsonObject | null>;
  libraryGet(id: string): Promise<JsonObject | null>;
  libraryDelete(id: string): Promise<unknown>;
}

interface PaperFolderApi {
  list(): Promise<PaperFolder[]>;
  create(name: string, color: string): Promise<PaperFolder | null>;
  update(id: string, updates: JsonObject): Promise<PaperFolder | null>;
  remove(id: string): Promise<boolean>;
}

type PaperLibraryWindow = Window & {
  Api?: { paper?: PaperLibraryApi; paperFolders?: PaperFolderApi };
  t?: (key: string, params?: Record<string, unknown>) => string;
  debugLog?: (message: string, level?: string) => void;
  paperMode?: boolean;
  _paperLibrary?: PaperEntry[];
  _paperLibraryLoading?: boolean;
  _activePaperId?: string;
  _paperFolders?: PaperFolder[];
  _paperFoldersLoaded?: boolean;
  _activePaperFolderId?: string | null;
  _paperPdfUrl?: string;
  _paperPdfFilename?: string;
  _paperFileName?: string;
  _paperParsedText?: string;
  _paperArxivId?: string;
  _paperQAHistory?: JsonObject[];
  _destroyPaperQA?: () => void;
  _destroyPaperPdfViewer?: () => void;
  _paperReportCache?: string;
  _paperReportMeta?: unknown;
  _paperReviewCache?: string;
  _paperReviewMeta?: unknown;
  _paperReviewVenue?: string;
  _paperHash?: string;
  _paperImages?: unknown[];
  _paperTotalPages?: number;
  _paperActiveTab?: string;
  _resetAllReportViews?: () => void;
  _showPaperLanding?: () => void;
  _updatePaperTitles?: () => void;
  _loadPaperPdf?: (url: string) => Promise<unknown>;
  _destroyFulltextRuntime?: () => void;
  _cancelPaperDeepenJobs?: () => void;
  _cancelPaperNotes?: () => void;
  _setPaperMobileView?: (view: string) => void;
  _cancelProjectPaperHandoff?: () => void;
  _switchPaperTab?: (tab: string) => void;
  _fetchArxivPaper?: (arxivId: string, entryId?: string) => Promise<unknown>;
  _loadPaperFolders?: typeof loadPaperFolders;
  _createPaperFolder?: typeof createPaperFolder;
  _updatePaperFolder?: typeof updatePaperFolder;
  _deletePaperFolder?: typeof deletePaperFolder;
  _assignPaperFolder?: typeof assignPaperFolder;
  _getPaperFolderById?: typeof getPaperFolderById;
  _readPaperFolderCollapse?: typeof readPaperFolderCollapse;
  _isPaperFolderCollapsed?: typeof isPaperFolderCollapsed;
  _togglePaperFolderCollapse?: typeof togglePaperFolderCollapse;
  _promptNewPaperFolder?: typeof promptNewPaperFolder;
  _renamePaperFolder?: typeof renamePaperFolder;
  _confirmDeletePaperFolder?: typeof confirmDeletePaperFolder;
  _setActivePaperFolder?: typeof setActivePaperFolder;
  _persistPaperEntry?: typeof persistPaperEntry;
  _migrateLegacyLibrary?: typeof migrateLegacyLibrary;
  _loadPaperLibrary?: typeof loadPaperLibrary;
  _setActivePaperId?: typeof setActivePaperId;
  _newPaperEntryId?: typeof newPaperEntryId;
  _normArxivId?: typeof normalizeArxivId;
  _isRecommendedEntry?: typeof isRecommendedEntry;
  _findLibraryEntryByArxiv?: typeof findLibraryEntryByArxiv;
  _persistRecommendedCard?: typeof persistRecommendedCard;
  _createPaperEntry?: typeof createPaperEntry;
  _getActivePaperEntry?: typeof getActivePaperEntry;
  _saveActivePaperState?: typeof saveActivePaperState;
  _deletePaperEntry?: typeof deletePaperEntry;
  _openPaperEntry?: typeof openPaperEntry;
  _renderPaperLibrary?: typeof renderPaperLibrary;
  _paperFolderBarHTML?: typeof paperFolderBarHTML;
  _paperLibItemHTML?: typeof paperLibItemHTML;
  _onPaperLibClick?: typeof onPaperLibClick;
  _formatPaperDate?: typeof formatPaperDate;
};

const ACTIVE_KEY = 'paper_active_id';
const LEGACY_LIBRARY_KEY = 'paper_library';
const MIGRATED_KEY = 'paper_library_migrated_v1';
const FOLDER_COLLAPSE_KEY = 'paper_folder_collapsed';
const DETAIL_CACHE_MAX_ENTRIES = 2;
const SAVE_METADATA = 1;
const SAVE_QA = 2;
const SAVE_ALL = SAVE_METADATA | SAVE_QA;
const pendingPaperSaves = new Map<string, PendingPaperSave>();
let openGeneration = 0;

function globals(): PaperLibraryWindow {
  return featureRegistry as unknown as PaperLibraryWindow;
}

function state(): PaperLibraryWindow {
  const target = globals();
  target._paperLibrary ??= [];
  target._paperLibraryLoading ??= false;
  target._activePaperId ??= '';
  target._paperFolders ??= [];
  target._paperFoldersLoaded ??= false;
  target._activePaperFolderId ??= null;
  return target;
}

function paperApi(): PaperLibraryApi {
  const api = globals().Api?.paper;
  if (!api) throw new Error('Paper library API unavailable');
  return api;
}

function folderApi(): PaperFolderApi {
  const api = globals().Api?.paperFolders;
  if (!api) throw new Error('Paper folder API unavailable');
  return api;
}

function translate(
  key: I18nKey,
  fallback: string = key,
  params?: Record<string, unknown>,
): string {
  const helper = globals().t;
  return typeof helper === 'function' ? helper(key, params) : fallback;
}

function message(error: unknown): string {
  return error instanceof Error ? error.message : String(error ?? '');
}

function releasePaperDetail(entry: PaperEntry): void {
  delete entry.parsedText;
  delete entry.qaHistory;
  delete entry.images;
  delete entry._detailAccess;
  entry._detailLoaded = false;
}

function trimPaperDetailCache(): void {
  const loaded = (state()._paperLibrary ?? [])
    .filter((entry) => entry._detailLoaded && !isRecommendedEntry(entry))
    .sort((left, right) => (right._detailAccess || 0) - (left._detailAccess || 0));
  loaded.slice(DETAIL_CACHE_MAX_ENTRIES).forEach(releasePaperDetail);
}

async function hydratePaperEntry(entry: PaperEntry): Promise<PaperEntry | null> {
  if (entry._detailLoaded || isRecommendedEntry(entry)) {
    entry._detailLoaded = true;
    entry._detailAccess = Date.now();
    return entry;
  }
  try {
    const data = await paperApi().libraryGet(entry.id);
    const detail = data?.paper;
    if (
      !data?.ok
      || !detail
      || typeof detail !== 'object'
      || Array.isArray(detail)
      || String((detail as JsonObject).id || '') !== entry.id
    ) {
      console.warn('[Paper:Library] Detail response rejected:', data);
      return null;
    }
    Object.assign(entry, detail, {
      _persisted: true,
      _detailLoaded: true,
      _detailAccess: Date.now(),
    });
    return entry;
  } catch (error: unknown) {
    console.warn('[Paper:Library] Detail load failed:', message(error));
    return null;
  }
}

export async function loadPaperFolders(): Promise<PaperFolder[]> {
  const shared = state();
  try {
    const folders = await folderApi().list();
    if (Array.isArray(folders)) {
      shared._paperFolders = folders;
      shared._paperFoldersLoaded = true;
    }
  } catch (error: unknown) {
    console.warn('[Paper:Folders] load failed:', message(error));
  }
  return shared._paperFolders ?? [];
}

export async function createPaperFolder(
  name: string,
  color = '',
): Promise<PaperFolder | null> {
  const folder = await folderApi().create(name, color);
  if (folder?.id) state()._paperFolders?.push(folder);
  return folder;
}

export async function updatePaperFolder(
  folderId: string,
  updates: JsonObject,
): Promise<PaperFolder | null> {
  const updated = await folderApi().update(folderId, updates);
  if (updated?.id) {
    const current = state()._paperFolders?.find((folder) => folder.id === folderId);
    if (current) Object.assign(current, updated);
  }
  return updated;
}

export async function deletePaperFolder(folderId: string): Promise<boolean> {
  if (!await folderApi().remove(folderId)) return false;
  const shared = state();
  shared._paperFolders = (shared._paperFolders ?? []).filter(
    (folder) => folder.id !== folderId,
  );
  (shared._paperLibrary ?? []).forEach((entry) => {
    if (entry.folderId === folderId) {
      entry.folderId = '';
      void persistPaperEntry(entry);
    }
  });
  if (shared._activePaperFolderId === folderId) shared._activePaperFolderId = null;
  renderPaperLibrary();
  return true;
}

export function assignPaperFolder(paperId: string, folderId: string): void {
  const entry = state()._paperLibrary?.find((paper) => paper.id === paperId);
  if (!entry) return;
  entry.folderId = folderId || '';
  void persistPaperEntry(entry);
  renderPaperLibrary();
}

export function getPaperFolderById(id: string): PaperFolder | null {
  return state()._paperFolders?.find((folder) => folder.id === id) ?? null;
}

export function readPaperFolderCollapse(): Record<string, boolean> {
  try {
    const raw = readBrowserStorage(FOLDER_COLLAPSE_KEY);
    const value = raw ? JSON.parse(raw) : {};
    return value && typeof value === 'object'
      ? value as Record<string, boolean> : {};
  } catch {
    return {};
  }
}

export function isPaperFolderCollapsed(folderId: string): boolean {
  const local = readPaperFolderCollapse();
  if (folderId in local) return Boolean(local[folderId]);
  return Boolean(getPaperFolderById(folderId)?.collapsed);
}

export function togglePaperFolderCollapse(folderId: string): void {
  const collapsed = !isPaperFolderCollapsed(folderId);
  try {
    const local = readPaperFolderCollapse();
    local[folderId] = collapsed;
    writeBrowserStorage(FOLDER_COLLAPSE_KEY, JSON.stringify(local));
  } catch { /* server state remains the fallback */ }
  void updatePaperFolder(folderId, { collapsed });
  renderPaperLibrary();
}

export async function promptNewPaperFolder(): Promise<void> {
  const answer = typeof window.prompt === 'function'
    ? window.prompt(translate('paper.folderNamePrompt', 'Folder name')) : '';
  const name = answer == null ? '' : String(answer).trim();
  if (!name) return;
  await createPaperFolder(name);
  renderPaperLibrary();
}

export async function renamePaperFolder(folderId: string): Promise<void> {
  const folder = getPaperFolderById(folderId);
  if (!folder) return;
  const answer = typeof window.prompt === 'function'
    ? window.prompt(
      translate('paper.folderRenamePrompt', 'Rename folder'),
      folder.name,
    ) : '';
  const name = answer == null ? '' : String(answer).trim();
  if (!name || name === folder.name) return;
  await updatePaperFolder(folderId, { name });
  renderPaperLibrary();
}

export async function confirmDeletePaperFolder(folderId: string): Promise<void> {
  const folder = getPaperFolderById(folderId);
  if (!folder) return;
  const prompt = translate(
    'paper.folderDeleteConfirm',
    `Delete folder "${folder.name}"? Papers inside are moved out, not deleted.`,
    { name: folder.name },
  );
  if (typeof window.confirm === 'function' && !window.confirm(prompt)) return;
  await deletePaperFolder(folderId);
}

export function setActivePaperFolder(folderId?: string | null): void {
  state()._activePaperFolderId = folderId || null;
  renderPaperLibrary();
}

function paperSaveFields(scope: PaperSaveScope): number {
  if (scope === 'metadata') return SAVE_METADATA;
  if (scope === 'qa') return SAVE_QA;
  return SAVE_ALL;
}

function paperSaveBody(
  entry: PaperEntry,
  options: { fields: number; first: boolean },
): JsonObject {
  const { fields, first } = options;
  const body: JsonObject = {};
  if (first || (fields & SAVE_METADATA)) {
    Object.assign(body, {
      title: entry.title || '',
      pageCount: entry.pageCount || 0,
      createdAt: entry.createdAt || Date.now(),
      folderId: entry.folderId || '',
    });
  }
  if (first || (fields & SAVE_QA)) {
    body.qaHistory = (entry.qaHistory || []).slice(-50);
  }
  if (first) {
    Object.assign(body, {
      pdfUrl: entry.pdfUrl || '',
      pdfFilename: entry.pdfFilename || '',
      arxivId: entry.arxivId || '',
      paperHash: entry.paperHash || '',
      parsedText: (entry.parsedText || '').slice(0, 200000),
      images: Array.isArray(entry.images) ? entry.images.slice(0, 60) : [],
    });
  }
  return body;
}

async function drainPaperSave(pending: PendingPaperSave): Promise<unknown> {
  let lastResult: unknown;
  try {
    while (pending.first || pending.fields) {
      const entry = pending.entry;
      const first = pending.first;
      const fields = pending.fields;
      pending.first = false;
      pending.fields = 0;
      try {
        const data = await paperApi().libraryUpsert(
          entry.id,
          paperSaveBody(entry, { fields, first }),
        );
        lastResult = data;
        if (!data?.ok) {
          console.warn('[Paper:Library] Upsert rejected:', data?.error);
        } else if (first) {
          entry._persisted = true;
          pending.entry._persisted = true;
          pending.first = false;
        }
      } catch (error: unknown) {
        console.warn('[Paper:Library] Upsert failed:', error);
        lastResult = undefined;
      }
    }
  } finally {
    if (pendingPaperSaves.get(pending.paperId) === pending) {
      pendingPaperSaves.delete(pending.paperId);
    }
  }
  return lastResult;
}

/** Queue one partial save; server-derived content is sent only until first ack. */
export function persistPaperEntry(
  entry: PaperEntry | null | undefined,
  first = false,
  scope: PaperSaveScope = 'metadata',
): Promise<unknown> {
  if (!entry?.id) return Promise.resolve();
  const fields = paperSaveFields(scope);
  if (!first && fields === 0) return Promise.resolve();
  const existing = pendingPaperSaves.get(entry.id);
  if (existing) {
    existing.entry = entry;
    existing.fields |= fields;
    existing.first ||= first;
    return existing.promise;
  }
  const pending: PendingPaperSave = {
    paperId: entry.id,
    entry,
    fields,
    first,
    promise: Promise.resolve(),
  };
  pendingPaperSaves.set(entry.id, pending);
  pending.promise = Promise.resolve()
    .then(() => drainPaperSave(pending));
  return pending.promise;
}

export async function migrateLegacyLibrary(): Promise<void> {
  if (readBrowserStorage(MIGRATED_KEY)) return;
  const raw = readBrowserStorage(LEGACY_LIBRARY_KEY);
  if (!raw) {
    writeBrowserStorage(MIGRATED_KEY, '1');
    return;
  }
  let legacy: unknown;
  try {
    legacy = JSON.parse(raw);
  } catch (error: unknown) {
    console.warn('[Paper:Library] Legacy bookshelf parse failed, discarding:', error);
    removeBrowserStorage(LEGACY_LIBRARY_KEY);
    writeBrowserStorage(MIGRATED_KEY, '1');
    return;
  }
  if (!Array.isArray(legacy) || legacy.length === 0) {
    removeBrowserStorage(LEGACY_LIBRARY_KEY);
    writeBrowserStorage(MIGRATED_KEY, '1');
    return;
  }
  globals().debugLog?.(
    `[Paper] Migrating ${legacy.length} bookshelf entries to server…`,
    'info',
  );
  for (const row of legacy) {
    try { await persistPaperEntry(row as PaperEntry, true); } catch (error: unknown) {
      console.warn('[Paper:Library] Migrate entry failed:', error);
    }
  }
  removeBrowserStorage(LEGACY_LIBRARY_KEY);
  writeBrowserStorage(MIGRATED_KEY, '1');
  globals().debugLog?.('[Paper] Migration complete.', 'success');
}

let libraryLoadGeneration = 0;
let paperSelectionRevision = 0;
export function getPaperSelectionRevision(): number { return paperSelectionRevision; }

export async function loadPaperLibrary(): Promise<void> {
  const shared = state();
  const generation = ++libraryLoadGeneration;
  const selectionRevision = paperSelectionRevision;
  const initialIds = new Set((shared._paperLibrary || []).map(entry => entry.id));
  shared._activePaperId = shared._activePaperId || readBrowserStorage(ACTIVE_KEY) || '';
  const folders = loadPaperFolders().catch((error: unknown) => {
    console.warn('[Paper:Folders] load (parallel) failed:', message(error));
  });
  try {
    await migrateLegacyLibrary();
    const data = await paperApi().libraryList();
    if (generation !== libraryLoadGeneration) { await folders; return; }
    if (data?.ok && Array.isArray(data.papers)) {
      const remote = (data.papers as PaperEntry[]).map((entry) => ({
        ...entry, _persisted: true,
        _detailLoaded: Object.prototype.hasOwnProperty.call(entry, 'parsedText'),
        _detailAccess: 0,
      }));
      // A newer upload/selection owns its optimistic row and hydrated detail.
      const local = (shared._paperLibrary || []).filter(entry => !initialIds.has(entry.id)
        || (paperSelectionRevision !== selectionRevision && entry.id === shared._activePaperId));
      const retainedIds = new Set(local.map(entry => entry.id));
      shared._paperLibrary = local.concat(remote.filter(entry => !retainedIds.has(entry.id)));
    } else {
      if (paperSelectionRevision === selectionRevision) shared._paperLibrary = [];
      console.warn('[Paper:Library] Unexpected server response:', data);
    }
  } catch (error: unknown) {
    console.warn('[Paper:Library] Load failed:', error);
    if (generation === libraryLoadGeneration && paperSelectionRevision === selectionRevision) shared._paperLibrary = [];
  }
  if (generation !== libraryLoadGeneration || paperSelectionRevision !== selectionRevision) { await folders; return; }
  const active = (shared._paperLibrary || []).find(entry => entry.id === shared._activePaperId);
  if (shared._activePaperId && !active) {
    shared._activePaperId = ''; removeBrowserStorage(ACTIVE_KEY);
  } else if (active && !await hydratePaperEntry(active)
      && generation === libraryLoadGeneration && paperSelectionRevision === selectionRevision) {
    shared._activePaperId = ''; removeBrowserStorage(ACTIVE_KEY);
  }
  trimPaperDetailCache();
  await folders;
}

export function setActivePaperId(id?: string | null): void {
  const value = id || '';
  paperSelectionRevision += 1;
  const shared = state();
  // An empty library ID can also mean a different project manuscript.
  if (!value || String(shared._activePaperId || '') !== value) {
    shared._destroyPaperQA?.();
    destroyPodcastRuntime();
    destroyVideoRuntime();
    shared._destroyFulltextRuntime?.();
    shared._cancelPaperDeepenJobs?.();
    shared._cancelPaperNotes?.();
  }
  shared._activePaperId = value;
  if (value) writeBrowserStorage(ACTIVE_KEY, value);
  else removeBrowserStorage(ACTIVE_KEY);
}

/** Project manuscripts share the empty library ID. A handoff, selection or
 * refresh replaces the source, even if its ID or PDF path is unchanged. */
export function bindProjectManuscript(ms: PaperManuscriptOverview | null): void {
  openGeneration += 1;
  const shared = state();
  // Any binding replaces the displayed bytes: revisions may reuse the same
  // URL, and a refresh can remove the compiled PDF entirely.
  teardownStalePaperPdfViewer({ destroyViewer: shared._destroyPaperPdfViewer }, null, ms);
  shared._resetAllReportViews?.();
  setActivePaperId('');
  shared._paperQAHistory = [];
  shared._paperReportCache = '';
  shared._paperReviewCache = '';
  const preset = (ms?.venue_hint || ms?.check_health.simulated_review?.venue || '').toLowerCase();
  shared._paperReviewVenue = ['acl', 'emnlp', 'neurips', 'icml', 'iclr', 'cvpr', 'iccv', 'eccv', 'nlpcc', 'generic'].includes(preset)
    ? preset : preset ? 'generic' : '';
  shared._paperImages = [];
  shared._paperArxivId = '';
  shared._paperHash = '';
  shared._paperFileName = ms
    ? formatManuscriptDisplay(ms, getActiveProjectPaper()?.overview.project_name).title : '';
  shared._paperPdfUrl = ms?.pdf_url || '';
  shared._paperPdfFilename = ms?.pdf_rel_path || '';
  shared._paperTotalPages = ms?.page_count || 0;
  shared._paperParsedText = ms ? buildManuscriptContextText(ms) : '';
  const qa = document.getElementById('paperQAMessages');
  if (qa) clearLitContainer(qa);
  shared._updatePaperTitles?.();
  shared._renderPaperLibrary?.();
}

export function newPaperEntryId(): string {
  return `paper_${Date.now()}_${Math.random().toString(36).slice(2, 8)}`;
}

export function normalizeArxivId(value: unknown): string {
  const normalized = String(value ?? '').trim().toLowerCase();
  return normalized ? normalized.split('v')[0].trim() : '';
}

export function isRecommendedEntry(
  entry: PaperEntry | null | undefined,
): boolean {
  return Boolean(entry?.arxivId && !entry.pdfUrl && !entry.parsedText);
}

export function findLibraryEntryByArxiv(value: unknown): PaperEntry | null {
  const key = normalizeArxivId(value);
  if (!key) return null;
  return state()._paperLibrary?.find(
    (entry) => normalizeArxivId(entry.arxivId) === key,
  ) ?? null;
}

export function persistRecommendedCard(
  card: RecommendCard | null | undefined,
): PaperEntry | null {
  if (!card?.arxiv_id || findLibraryEntryByArxiv(card.arxiv_id)) return null;
  const entry: PaperEntry = {
    id: newPaperEntryId(),
    title: card.title || `arXiv:${card.arxiv_id}`,
    pdfUrl: '',
    pdfFilename: '',
    arxivId: card.arxiv_id,
    parsedText: '',
    qaHistory: [],
    paperHash: '',
    images: [],
    createdAt: Date.now(),
    pageCount: 0,
    recommendWhy: card.why || '',
    folderId: state()._activePaperFolderId || '',
    _persisted: false,
    _detailLoaded: true,
    _detailAccess: Date.now(),
  };
  state()._paperLibrary?.unshift(entry);
  renderPaperLibrary();
  void persistPaperEntry(entry, true);
  return entry;
}

export function createPaperEntry(
  title?: string,
  pdfUrl?: string,
  parsedText?: string,
  arxivId?: string,
  explicitId?: string,
): PaperEntry {
  const shared = state();
  if (explicitId) {
    const existing = shared._paperLibrary?.find((entry) => entry.id === explicitId);
    if (existing) {
      existing.title = title || existing.title || translate('paper.untitled', 'Untitled Paper');
      existing.pdfUrl = pdfUrl || '';
      existing.parsedText = parsedText || '';
      if (arxivId) existing.arxivId = arxivId;
      existing._persisted = false;
      existing._detailLoaded = true;
      existing._detailAccess = Date.now();
      setActivePaperId(existing.id);
      return existing;
    }
  }
  const entry: PaperEntry = {
    id: explicitId || newPaperEntryId(),
    title: title || translate('paper.untitled', 'Untitled Paper'),
    pdfUrl: pdfUrl || '',
    pdfFilename: '',
    arxivId: arxivId || '',
    parsedText: parsedText || '',
    qaHistory: [],
    paperHash: '',
    images: [],
    createdAt: Date.now(),
    pageCount: 0,
    folderId: shared._activePaperFolderId || '',
    _persisted: false,
    _detailLoaded: true,
    _detailAccess: Date.now(),
  };
  shared._paperLibrary?.unshift(entry);
  setActivePaperId(entry.id);
  return entry;
}

export function getActivePaperEntry(): PaperEntry | null {
  const shared = state();
  if (!shared._activePaperId) return null;
  return shared._paperLibrary?.find(
    (entry) => entry.id === shared._activePaperId,
  ) ?? null;
}

export function saveActivePaperState(
  scope: PaperSaveScope = 'all',
): Promise<unknown> {
  const entry = getActivePaperEntry();
  if (!entry?._detailLoaded) return Promise.resolve();
  const shared = state();
  entry.pdfUrl = shared._paperPdfUrl || '';
  entry.pdfFilename = shared._paperPdfFilename || entry.pdfFilename || '';
  entry.title = shared._paperFileName || entry.title;
  entry.parsedText = shared._paperParsedText || '';
  entry.arxivId = shared._paperArxivId || '';
  entry.qaHistory = shared._paperQAHistory || [];
  entry.paperHash = shared._paperHash || '';
  entry.images = Array.isArray(shared._paperImages) ? shared._paperImages : [];
  entry.pageCount = shared._paperTotalPages || 0;
  entry._detailAccess = Date.now();
  const first = !entry._persisted;
  return persistPaperEntry(entry, first, scope);
}

export function deletePaperEntry(id: string): void {
  openGeneration += 1;
  const shared = state();
  const deletingActive = shared._activePaperId === id;
  shared._paperLibrary = (shared._paperLibrary ?? []).filter(
    (entry) => entry.id !== id,
  );
  if (deletingActive) setActivePaperId('');
  void paperApi().libraryDelete(id).catch((error: unknown) => {
    console.warn('[Paper:Library] Delete failed:', error);
  });
  renderPaperLibrary();
  if (!shared.paperMode || !deletingActive) return;
  const next = shared._paperLibrary[0];
  if (next) {
    void openPaperEntry(next);
    return;
  }
  shared._resetAllReportViews?.();
  shared._paperPdfUrl = '';
  shared._paperPdfFilename = '';
  shared._paperFileName = '';
  shared._paperParsedText = '';
  shared._paperQAHistory = [];
  shared._paperReportCache = '';
  shared._paperReviewCache = '';
  shared._paperReviewVenue = '';
  shared._paperHash = '';
  shared._paperImages = [];
  shared._showPaperLanding?.();
  shared._updatePaperTitles?.();
}

const expandedProjects = new Set<string>();
let paperProjectsRefreshing = false;
let projectSwitcherMode: 'ddl' | 'projects' = 'ddl';
let submissionHubSubBound = false;

function ensureSubmissionHubSubscribed(): void {
  if (submissionHubSubBound) return;
  submissionHubSubBound = true;
  subscribeSubmissionHub(() => {
    renderPaperLibrary();
  });
}

function openDdlHubModal(initialSelection?: { kind: 'campaign'; id: string } | { kind: 'venue'; key: string } | { kind: 'all' }): void {
  void import('../../surfaces/submission-hub').then(({ openSubmissionHubModal }) => {
    openSubmissionHubModal({
      initialSelection,
      onOpenPaper: (paper: SubmissionPaperItem) => {
        openProjectInPaperMode({
          projectPath: paper.project_path,
          projectId: paper.project_id,
          manuscriptId: paper.manuscript_id,
          page: paper.page_count > 0 ? 1 : null,
          tab: 'overview',
        });
      },
    });
  }).catch((error: unknown) => {
    console.warn('[Paper:Library] failed to open DDL hub:', error);
  });
}

export async function loadPaperProjects(force = false): Promise<PaperProjectSummary[]> {
  ensureSubmissionHubSubscribed();
  if (force) {
    paperProjectsRefreshing = true;
    renderPaperLibrary();
  }
  try {
    const [list] = await Promise.all([
      fetchPaperProjectsList({ force }),
      loadSubmissionHub(force),
    ]);
    return list;
  } finally {
    paperProjectsRefreshing = false;
    renderPaperLibrary();
  }
}

function toggleProjectPapersExpanded(proj: PaperProjectSummary): void {
  if (expandedProjects.has(proj.project_id)) {
    expandedProjects.delete(proj.project_id);
    renderPaperLibrary();
    return;
  }
  expandedProjects.add(proj.project_id);
  renderPaperLibrary();
  const cached = getCachedProjectPaperOverview(proj.project_path)
    ?? getCachedProjectPaperOverview(proj.project_id);
  if (!cached) {
    void fetchProjectPaperOverview(proj.project_path || proj.project_id).then(() => {
      if (expandedProjects.has(proj.project_id)) renderPaperLibrary();
    }).catch((error: unknown) => {
      console.warn('[Paper:Library] project overview load failed:', error);
    });
  }
}

function ddlGroupsTemplate(activeProjId: string, activeMsId: string): TemplateResult | typeof nothing {
  const hub = getSubmissionHubState().data;
  if (!hub) return nothing;
  const campaigns = hub.campaigns.filter(c => !c.archived);
  const groups = hub.smart_venue_groups;
  if (!campaigns.length && !groups.length) return nothing;

  const renderPaperButton = (paper: SubmissionPaperItem) => {
    const selected = paper.project_id === activeProjId && paper.manuscript_id === activeMsId;
    const subMeta = [
      paper.project_name,
      paper.page_count > 0 ? translate('paper.showcase.pagesCount', `${paper.page_count}p`, { count: paper.page_count }) : '',
      paper.panel_score !== null ? `Panel ${paper.panel_score.toFixed(1)}` : '',
    ].filter(Boolean).join(' · ');
    return html`<button
      type="button"
      class=${`paper-proj-child${selected ? ' active' : ''}`}
      data-manuscript-id=${paper.manuscript_id}
      title=${`${paper.title} · ${paper.project_name}`}
      @click=${() => openProjectInPaperMode({
        projectPath: paper.project_path,
        projectId: paper.project_id,
        manuscriptId: paper.manuscript_id,
        page: paper.page_count > 0 ? 1 : null,
        tab: 'overview',
      })}
    >
      <span class="paper-proj-dot" data-status=${paper.compile_status} data-verdict=${paper.verdict} aria-hidden="true"></span>
      <span class="paper-proj-child-title">${paper.title}</span>
      ${subMeta ? html`<span class="paper-proj-child-meta">${subMeta}</span>` : nothing}
    </button>`;
  };

  return html`<div class="paper-ddl-list" data-paper-ddl-switcher="true">
    ${campaigns.map(c => {
      const progress = c.target_count ? `${c.collected_count}/${c.target_count}` : String(c.collected_count);
      return html`<div class="paper-ddl-group">
        <div class="paper-ddl-group-head">
          <button
            type="button"
            class="paper-ddl-group-title-btn"
            @click=${() => openDdlHubModal({ kind: 'campaign', id: c.id })}
          >
            <span class="paper-ddl-group-name">${c.title}</span>
            <span class="paper-proj-switcher-count">${progress}</span>
          </button>
        </div>
        <div class="paper-proj-children">
          ${c.items.map(renderPaperButton)}
        </div>
      </div>`;
    })}
    ${groups.map(g => html`<div class="paper-ddl-group">
      <div class="paper-ddl-group-head">
        <button
          type="button"
          class="paper-ddl-group-title-btn"
          @click=${() => openDdlHubModal({ kind: 'venue', key: g.key })}
        >
          <span class="paper-ddl-group-name">${g.key === 'unassigned' ? translate('paper.ddl.unassignedVenue', 'Unassigned Venue') : g.venue}</span>
          <span class="paper-proj-switcher-count">${g.paper_count}</span>
        </button>
      </div>
      <div class="paper-proj-children">
        ${g.items.map(renderPaperButton)}
      </div>
    </div>`)}
  </div>`;
}

function projectPapersSwitcherTemplate(): TemplateResult | typeof nothing {
  ensureSubmissionHubSubscribed();
  const projects = getCachedPaperProjects() ?? [];
  const hub = getSubmissionHubState().data;
  const hasHubItems = Boolean(hub && (hub.campaigns.length > 0 || hub.all_papers.length > 0));
  if (!projects.length && !hasHubItems) return nothing;
  const activeState = getActiveProjectPaper();
  const activeProjId = activeState?.overview.project_id ?? '';
  const activeMsId = activeState?.manuscriptId ?? '';
  const effectiveMode = projectSwitcherMode === 'ddl' && hasHubItems ? 'ddl' : 'projects';
  const totalBadge = effectiveMode === 'ddl' && hub ? hub.all_papers.length : projects.length;
  return html`<div class="paper-proj-switcher" data-paper-project-switcher="true">
    <div class="paper-proj-switcher-head">
      <span class="paper-proj-switcher-label">${translate('paper.projectSwitcher.title', 'Project Papers')}</span>
      <span class="paper-proj-switcher-tools">
        <span class="paper-proj-switcher-count">${totalBadge}</span>
        <button
          type="button"
          class="paper-ddl-open-btn"
          title=${translate('paper.ddl.hubTitle', 'DDL Submission Hub')}
          @click=${() => openDdlHubModal()}
        >${translate('paper.ddl.sidebarOpenHub', 'DDL Hub')}</button>
        <button
          type="button"
          class=${`paper-proj-refresh-btn${paperProjectsRefreshing ? ' is-spinning' : ''}`}
          title=${translate('paper.showcase.refresh', 'Refresh paper status')}
          aria-label=${translate('paper.showcase.refresh', 'Refresh paper status')}
          ?disabled=${paperProjectsRefreshing}
          @click=${() => void loadPaperProjects(true)}
        >
          <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
            <path d="M3 12a9 9 0 0 1 9-9 9.75 9.75 0 0 1 6.74 2.74L21 8"></path>
            <path d="M21 3v5h-5"></path>
            <path d="M21 12a9 9 0 0 1-9 9 9.75 9.75 0 0 1-6.74-2.74L3 16"></path>
            <path d="M3 21v-5h5"></path>
          </svg>
        </button>
      </span>
    </div>
    ${hasHubItems
      ? html`<div class="paper-ddl-seg" role="tablist">
          <button
            type="button"
            role="tab"
            class="paper-ddl-seg-btn"
            data-active=${String(effectiveMode === 'ddl')}
            aria-selected=${String(effectiveMode === 'ddl')}
            @click=${() => {
              projectSwitcherMode = 'ddl';
              renderPaperLibrary();
            }}
          >${translate('paper.ddl.modeByDdl', 'By DDL / Venue')}</button>
          <button
            type="button"
            role="tab"
            class="paper-ddl-seg-btn"
            data-active=${String(effectiveMode === 'projects')}
            aria-selected=${String(effectiveMode === 'projects')}
            @click=${() => {
              projectSwitcherMode = 'projects';
              renderPaperLibrary();
            }}
          >${translate('paper.ddl.modeByProject', 'By Project')}</button>
        </div>`
      : nothing}
    ${effectiveMode === 'ddl'
      ? ddlGroupsTemplate(activeProjId, activeMsId)
      : repeat(
      projects,
      (proj) => proj.project_id,
      (proj) => {
        const isActiveProj = proj.project_id === activeProjId;
        const cachedOv = getCachedProjectPaperOverview(proj.project_path)
          ?? getCachedProjectPaperOverview(proj.project_id);
        const classified = cachedOv?.is_paper_project ? classifyProjectManuscripts(cachedOv) : null;
        const summaryPapers = proj.papers ?? [];
        const realCount = classified ? classified.papers.length : Math.max(summaryPapers.length, proj.manuscript_count);
        const canExpand = realCount > 1 || proj.manuscript_count > 1;
        const isExpanded = canExpand && (isActiveProj || expandedProjects.has(proj.project_id));
        const isMultiPaper = realCount > 1;
        const heading = isMultiPaper
          ? { primary: proj.project_name || formatProjectSummaryTitle(proj).primary, secondary: '' }
          : formatProjectSummaryTitle(proj);
        const metaParts = [
          heading.secondary,
          (classified && classified.papers.length > 1) || summaryPapers.length > 1
            ? translate('paper.showcase.papersCount', `${realCount} papers`, { count: realCount })
            : !classified && proj.manuscript_count > 1
              ? translate('paper.projectSwitcher.manuscriptsCount', `${proj.manuscript_count} manuscripts`, { count: proj.manuscript_count })
              : '',
          proj.venue_hint || '',
          proj.page_count > 0 ? translate('paper.showcase.pagesCount', `${proj.page_count}p`, { count: proj.page_count }) : '',
        ].filter(Boolean);
        return html`<div class=${`paper-proj-group${isActiveProj ? ' active' : ''}${isExpanded ? ' is-expanded' : ''}`}>
          <div class="paper-proj-row">
            ${canExpand
              ? html`<button
                  type="button"
                  class="paper-proj-caret-btn"
                  aria-expanded=${String(isExpanded)}
                  aria-label=${translate('paper.showcase.switchPaper', 'Switch paper')}
                  @click=${(event: Event) => {
                    event.stopPropagation();
                    toggleProjectPapersExpanded(proj);
                  }}
                >
                  <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                    <polyline points="9 6 15 12 9 18"></polyline>
                  </svg>
                </button>`
              : nothing}
            <button
              type="button"
              class=${`paper-proj-item${isActiveProj ? ' active' : ''}`}
              data-project-id=${proj.project_id}
              title=${`${heading.primary}${heading.secondary ? ` · ${heading.secondary}` : ''}`}
              @click=${() => openProjectInPaperMode({
                projectPath: proj.project_path,
                projectId: proj.project_id,
                manuscriptId: proj.manuscript_id,
                page: proj.page_count > 0 ? 1 : null,
                tab: 'overview',
              })}
            >
              <span class="paper-proj-dot" data-status=${proj.compile_status} aria-hidden="true"></span>
              <span class="paper-proj-info">
                <span class="paper-proj-title">${heading.primary}</span>
                ${metaParts.length ? html`<span class="paper-proj-meta">${metaParts.join(' · ')}</span>` : nothing}
              </span>
              ${proj.open_blocker_count > 0
                ? html`<span class="paper-proj-blocker">${proj.open_blocker_count}</span>`
                : nothing}
            </button>
          </div>
          ${isExpanded && classified && classified.papers.length > 1
            ? html`<div class="paper-proj-children">
                ${repeat(
                  classified.papers,
                  (group) => group.primary.id,
                  (group) => {
                    const cand = group.primary;
                    const display = formatManuscriptDisplay(cand, proj.project_name);
                    const selected = isActiveProj && (cand.id === activeMsId || group.variants.some(v => v.id === activeMsId));
                    const subMeta = [
                      cand.submission_readiness?.venue || cand.venue_hint || '',
                      cand.page_count > 0 ? translate('paper.showcase.pagesCount', `${cand.page_count}p`, { count: cand.page_count }) : '',
                    ].filter(Boolean).join(' · ');
                    return html`<button
                      type="button"
                      class=${`paper-proj-child${selected ? ' active' : ''}`}
                      data-manuscript-id=${cand.id}
                      title=${display.pathHint ? `${display.title} — ${display.pathHint}` : display.title}
                      @click=${() => openProjectInPaperMode({
                        projectPath: proj.project_path,
                        projectId: proj.project_id,
                        manuscriptId: cand.id,
                        overview: cachedOv ?? undefined,
                        page: cand.page_count > 0 ? 1 : null,
                        tab: 'overview',
                      })}
                    >
                      <span class="paper-proj-dot" data-status=${cand.compile_status} aria-hidden="true"></span>
                      <span class="paper-proj-child-title">${display.title}</span>
                      ${subMeta ? html`<span class="paper-proj-child-meta">${subMeta}</span>` : nothing}
                    </button>`;
                  },
                )}
              </div>`
            : isExpanded && summaryPapers.length > 1
              ? html`<div class="paper-proj-children">
                  ${repeat(
                    summaryPapers,
                    (paper) => paper.id,
                    (paper) => {
                      const selected = isActiveProj && paper.id === activeMsId;
                      const subMeta = [
                        paper.target_venue || paper.venue_hint || '',
                        paper.page_count > 0 ? translate('paper.showcase.pagesCount', `${paper.page_count}p`, { count: paper.page_count }) : '',
                      ].filter(Boolean).join(' · ');
                      return html`<button
                        type="button"
                        class=${`paper-proj-child${selected ? ' active' : ''}`}
                        data-manuscript-id=${paper.id}
                        title=${paper.title}
                        @click=${() => openProjectInPaperMode({
                          projectPath: proj.project_path,
                          projectId: proj.project_id,
                          manuscriptId: paper.id,
                          page: paper.page_count > 0 ? 1 : null,
                          tab: 'overview',
                        })}
                      >
                        <span class="paper-proj-dot" data-status=${paper.compile_status} aria-hidden="true"></span>
                        <span class="paper-proj-child-title">${paper.title}</span>
                        ${subMeta ? html`<span class="paper-proj-child-meta">${subMeta}</span>` : nothing}
                      </button>`;
                    },
                  )}
                </div>`
              : isExpanded && !classified
                ? html`<div class="paper-proj-children"><span class="paper-proj-child-loading">${translate('common.loading', 'Loading…')}</span></div>`
                : nothing}
        </div>`;
      },
    )}
  </div>`;
}

export async function openPaperEntry(entry: PaperEntry): Promise<void> {
  globals()._cancelProjectPaperHandoff?.();
  clearActiveProjectPaper();
  const generation = ++openGeneration;
  const previousActive = getActivePaperEntry();
  const hydrated = await hydratePaperEntry(entry);
  if (!hydrated || generation !== openGeneration || !state().paperMode) {
    trimPaperDetailCache();
    return;
  }
  const shared = state();
  if (previousActive?.id !== entry.id) void saveActivePaperState();
  shared._resetAllReportViews?.();
  setActivePaperId(entry.id);
  shared._paperPdfUrl = entry.pdfUrl || '';
  shared._paperPdfFilename = entry.pdfFilename || '';
  shared._paperFileName = entry.title || translate('paper.untitled', 'Untitled Paper');
  shared._paperParsedText = entry.parsedText || '';
  shared._paperArxivId = entry.arxivId || '';
  shared._paperQAHistory = entry.qaHistory || [];
  shared._paperReportCache = '';
  shared._paperReportMeta = null;
  shared._paperReviewCache = '';
  shared._paperReviewMeta = null;
  shared._paperReviewVenue = '';
  shared._paperHash = entry.paperHash || '';
  shared._paperImages = Array.isArray(entry.images) ? entry.images : [];
  shared._paperTotalPages = entry.pageCount || 0;
  const report = document.getElementById('paperReportContent');
  if (report) {
    safeLitRender(
      html`<div class="paper-loading">
        <div class="paper-loading-spinner"></div>
        <div>${translate('paper.loadingReport', 'Loading…')}</div>
      </div>`,
      report,
    );
  }
  const qa = document.getElementById('paperQAMessages');
  if (qa) clearLitContainer(qa);
  shared._updatePaperTitles?.();
  renderPaperLibrary();
  if (shared._paperPdfUrl) void shared._loadPaperPdf?.(shared._paperPdfUrl);
  else shared._showPaperLanding?.();
  shared._switchPaperTab?.(shared._paperActiveTab || 'qa');
  trimPaperDetailCache();
}

function paperFolderBarTemplate(): TemplateResult {
  const label = translate('paper.newFolder', 'New folder');
  return html`<div class="paper-folder-bar">
    <button
      type="button"
      class="paper-folder-new-btn"
      data-tofu-action="_promptNewPaperFolder()"
      title=${label}
    >
      <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true">
        <path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"></path>
        <line x1="12" y1="10" x2="12" y2="16"></line>
        <line x1="9" y1="13" x2="15" y2="13"></line>
      </svg>
      <span>${label}</span>
    </button>
  </div>`;
}

function paperLibItemTemplate(entry: PaperEntry): TemplateResult {
  const active = entry.id === state()._activePaperId;
  const recommended = isRecommendedEntry(entry);
  const date = formatPaperDate(entry.createdAt);
  const page = entry.pageCount ? `${entry.pageCount}p` : '';
  const folderId = entry.folderId || '';
  const folders = state()._paperFolders ?? [];
  const reportSuffix = entry.hasReport ? ` · ${translate('paper.libraryReportBadge', 'report')}` : '';
  return html`<div
    class=${`paper-lib-item${active ? ' active' : ''}${recommended ? ' paper-lib-item-rec' : ''}`}
    data-id=${entry.id}
    @click=${() => onPaperLibClick(entry.id)}
  >
    <div class="paper-lib-item-icon">
      <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true">
        <path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"></path>
        <polyline points="14 2 14 8 20 8"></polyline>
      </svg>
    </div>
    <div class="paper-lib-item-info">
      <span class="paper-lib-item-title" title=${entry.title}>${entry.title}</span>
      <span class="paper-lib-item-meta">
        ${recommended
          ? html`<span class="paper-lib-rec-badge">${translate('paper.recommended')}</span>${date}`
          : `${date}${page ? ` · ${page}` : ''}${reportSuffix}`}
      </span>
    </div>
    <select
      class="paper-lib-item-folder"
      title=${translate('paper.folderMoveTo', 'Move to folder')}
      @click=${(event: Event) => event.stopPropagation()}
      @change=${(event: Event) => {
        event.stopPropagation();
        assignPaperFolder(entry.id, (event.target as HTMLSelectElement).value);
      }}
    >
      <option value="" ?selected=${!folderId}>${translate('paper.folderNone', 'No folder')}</option>
      ${repeat(
        folders,
        (folder) => folder.id,
        (folder) => html`<option value=${folder.id} ?selected=${folder.id === folderId}>${folder.name}</option>`,
      )}
    </select>
    <button
      type="button"
      class="paper-lib-item-del"
      title=${translate('paper.delete', 'Delete')}
      @click=${(event: Event) => {
        event.stopPropagation();
        deletePaperEntry(entry.id);
      }}
    >
      <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" aria-hidden="true">
        <line x1="18" y1="6" x2="6" y2="18"></line>
        <line x1="6" y1="6" x2="18" y2="18"></line>
      </svg>
    </button>
  </div>`;
}

export function renderPaperLibrary(): void {
  const list = document.getElementById('paperLibraryList');
  if (!list) return;
  const shared = state();
  const papers = shared._paperLibrary ?? [];
  const count = document.getElementById('paperLibCount');
  if (count) count.textContent = String(papers.length || '');
  if (shared._paperLibraryLoading && papers.length === 0) {
    safeLitRender(
      html`<div class="paper-lib-loading">
        <span class="paper-lib-loading-spinner"></span>
        <span>${translate('paper.loadingLibrary')}</span>
      </div>`,
      list,
    );
    return;
  }
  if (papers.length === 0) {
    safeLitRender(
      html`${projectPapersSwitcherTemplate()}
        ${paperFolderBarTemplate()}
        <div class="paper-lib-empty">
          <svg width="32" height="32" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" opacity="0.3" aria-hidden="true">
            <path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"></path>
            <polyline points="14 2 14 8 20 8"></polyline>
          </svg>
          <span>${translate('paper.noPapersYet')}</span>
          <span class="paper-lib-empty-hint">${translate('paper.noPapersHint')}</span>
        </div>`,
      list,
    );
    return;
  }
  if (shared._activePaperFolderId) {
    const folder = getPaperFolderById(shared._activePaperFolderId);
    const members = papers.filter(
      (entry) => (entry.folderId || '') === shared._activePaperFolderId,
    );
    safeLitRender(
      html`<div class="paper-folder-crumb" @click=${() => setActivePaperFolder(null)}>
          <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true">
            <polyline points="15 18 9 12 15 6"></polyline>
          </svg>
          <span>${translate('paper.folderBackAll', '← All papers')}</span>
          <span class="paper-folder-crumb-name">${folder?.name || ''}</span>
        </div>
        ${members.length
          ? repeat(members, (entry) => entry.id, (entry) => paperLibItemTemplate(entry))
          : html`<div class="paper-lib-empty">
              <span>${translate('paper.folderEmpty', 'No papers in this folder yet')}</span>
            </div>`}`,
      list,
    );
    return;
  }
  const folders = [...(shared._paperFolders ?? [])].sort((left, right) => (
    (left.order || 0) - (right.order || 0)
    || (left.createdAt || 0) - (right.createdAt || 0)
  ));
  const byFolder: Record<string, PaperEntry[] | undefined> = Object.create(null) as Record<
    string,
    PaperEntry[]
  >;
  const unfiled: PaperEntry[] = [];
  papers.forEach((entry) => {
    const folderId = entry.folderId || '';
    if (folderId && getPaperFolderById(folderId)) {
      (byFolder[folderId] ??= []).push(entry);
    } else {
      unfiled.push(entry);
    }
  });
  safeLitRender(
    html`${projectPapersSwitcherTemplate()}
      ${paperFolderBarTemplate()}
      ${repeat(
        folders,
        (folder) => folder.id,
        (folder) => {
          const members = byFolder[folder.id] ?? [];
          const collapsed = isPaperFolderCollapsed(folder.id);
          return html`<div
            class=${`paper-folder-group${collapsed ? ' collapsed' : ''}`}
            data-folder=${folder.id}
          >
            <div class="paper-folder-head" @click=${() => togglePaperFolderCollapse(folder.id)}>
              <svg class="paper-folder-caret" width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" aria-hidden="true">
                <polyline points="9 6 15 12 9 18"></polyline>
              </svg>
              <svg class="paper-folder-ic" width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" aria-hidden="true">
                <path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"></path>
              </svg>
              <span class="paper-folder-name" title=${folder.name}>${folder.name}</span>
              <span class="paper-folder-count">${members.length}</span>
              <span
                class="paper-folder-open"
                title=${translate('paper.folderOpen', 'Open folder')}
                @click=${(event: Event) => {
                  event.stopPropagation();
                  setActivePaperFolder(folder.id);
                }}
              >
                <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true">
                  <path d="M5 12h14"></path>
                  <polyline points="12 5 19 12 12 19"></polyline>
                </svg>
              </span>
              <span
                class="paper-folder-rename"
                title=${translate('paper.folderRename', 'Rename')}
                @click=${(event: Event) => {
                  event.stopPropagation();
                  renamePaperFolder(folder.id);
                }}
              >
                <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true">
                  <path d="M12 20h9"></path>
                  <path d="M16.5 3.5a2.12 2.12 0 0 1 3 3L7 19l-4 1 1-4z"></path>
                </svg>
              </span>
              <span
                class="paper-folder-del"
                title=${translate('paper.delete', 'Delete')}
                @click=${(event: Event) => {
                  event.stopPropagation();
                  confirmDeletePaperFolder(folder.id);
                }}
              >
                <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" aria-hidden="true">
                  <line x1="18" y1="6" x2="6" y2="18"></line>
                  <line x1="6" y1="6" x2="18" y2="18"></line>
                </svg>
              </span>
            </div>
            <div class="paper-folder-body">
              ${repeat(members, (entry) => entry.id, (entry) => paperLibItemTemplate(entry))}
            </div>
          </div>`;
        },
      )}
      ${repeat(unfiled, (entry) => entry.id, (entry) => paperLibItemTemplate(entry))}`,
    list,
  );
}

export function paperFolderBarHTML(): string {
  const label = translate('paper.newFolder', 'New folder');
  return '<div class="paper-folder-bar">'
    + `<button class="paper-folder-new-btn" data-tofu-action="_promptNewPaperFolder()" title="${escape(label)}">`
    + '<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/><line x1="12" y1="10" x2="12" y2="16"/><line x1="9" y1="13" x2="15" y2="13"/></svg>'
    + `<span>${escape(label)}</span></button></div>`;
}

export function paperLibItemHTML(entry: PaperEntry): string {
  const active = entry.id === state()._activePaperId;
  const recommended = isRecommendedEntry(entry);
  const date = formatPaperDate(entry.createdAt);
  const page = entry.pageCount ? `${entry.pageCount}p` : '';
  const meta = recommended
    ? `<span class="paper-lib-rec-badge">${escape(translate('paper.recommended'))}</span>${date}`
    : `${date}${page ? ` · ${page}` : ''}${entry.hasReport ? ` · ${escape(translate('paper.libraryReportBadge', 'report'))}` : ''}`;
  const folderId = entry.folderId || '';
  let options = `<option value=""${folderId ? '' : ' selected'}>`
    + `${escape(translate('paper.folderNone', 'No folder'))}</option>`;
  (state()._paperFolders ?? []).forEach((folder) => {
    options += `<option value="${escape(folder.id)}"`
      + `${folder.id === folderId ? ' selected' : ''}>${escape(folder.name)}</option>`;
  });
  return `<div class="paper-lib-item${active ? ' active' : ''}`
    + `${recommended ? ' paper-lib-item-rec' : ''}" data-id="${entry.id}"`
    + ` data-tofu-action="_onPaperLibClick('${entry.id}')">`
    + '<div class="paper-lib-item-icon"><svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><polyline points="14 2 14 8 20 8"/></svg></div>'
    + '<div class="paper-lib-item-info">'
    + `<span class="paper-lib-item-title" title="${escape(entry.title)}">${escape(entry.title)}</span>`
    + `<span class="paper-lib-item-meta">${meta}</span></div>`
    + `<select class="paper-lib-item-folder" title="${escape(translate('paper.folderMoveTo', 'Move to folder'))}" data-tofu-action="event.stopPropagation()" data-tofu-action-change="event.stopPropagation();_assignPaperFolder('${entry.id}', this.value)">${options}</select>`
    + `<button class="paper-lib-item-del" data-tofu-action="event.stopPropagation();_deletePaperEntry('${entry.id}')" title="${escape(translate('paper.delete', 'Delete'))}">`
    + '<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg></button></div>';
}

export function onPaperLibClick(id: string): void {
  const entry = state()._paperLibrary?.find((paper) => paper.id === id);
  if (!entry) return;
  if (isRecommendedEntry(entry)) {
    openGeneration += 1;
    setActivePaperId(entry.id);
    void globals()._fetchArxivPaper?.(entry.arxivId || '', entry.id);
  } else {
    void openPaperEntry(entry);
  }
}

export function formatPaperDate(timestamp?: number): string {
  if (!timestamp) return '';
  const date = safeDate(timestamp);
  if (!date) return '';
  const difference = Date.now() - date.getTime();
  if (difference >= 0 && difference < 86400000) {
    return `${date.getHours().toString().padStart(2, '0')}:`
      + date.getMinutes().toString().padStart(2, '0');
  }
  if (difference >= 0 && difference < 86400000 * 7) {
    const days = Math.floor(difference / 86400000);
    return translate('paper.daysAgo', `${days}d ago`, { count: days });
  }
  return `${date.getMonth() + 1}/${date.getDate()}`;
}

export function installPaperLibraryGlobals(): void {
  const target = state();
  target._loadPaperFolders = loadPaperFolders;
  target._createPaperFolder = createPaperFolder;
  target._updatePaperFolder = updatePaperFolder;
  target._deletePaperFolder = deletePaperFolder;
  target._assignPaperFolder = assignPaperFolder;
  target._getPaperFolderById = getPaperFolderById;
  target._readPaperFolderCollapse = readPaperFolderCollapse;
  target._isPaperFolderCollapsed = isPaperFolderCollapsed;
  target._togglePaperFolderCollapse = togglePaperFolderCollapse;
  target._promptNewPaperFolder = promptNewPaperFolder;
  target._renamePaperFolder = renamePaperFolder;
  target._confirmDeletePaperFolder = confirmDeletePaperFolder;
  target._setActivePaperFolder = setActivePaperFolder;
  target._persistPaperEntry = persistPaperEntry;
  target._migrateLegacyLibrary = migrateLegacyLibrary;
  target._loadPaperLibrary = loadPaperLibrary;
  (target as ReturnType<typeof state> & { _getPaperSelectionRevision: typeof getPaperSelectionRevision })._getPaperSelectionRevision = getPaperSelectionRevision;
  target._setActivePaperId = setActivePaperId;
  target._newPaperEntryId = newPaperEntryId;
  target._normArxivId = normalizeArxivId;
  target._isRecommendedEntry = isRecommendedEntry;
  target._findLibraryEntryByArxiv = findLibraryEntryByArxiv;
  target._persistRecommendedCard = persistRecommendedCard;
  target._createPaperEntry = createPaperEntry;
  target._getActivePaperEntry = getActivePaperEntry;
  target._saveActivePaperState = saveActivePaperState;
  target._deletePaperEntry = deletePaperEntry;
  target._openPaperEntry = openPaperEntry;
  target._renderPaperLibrary = renderPaperLibrary;
  target._paperFolderBarHTML = paperFolderBarHTML;
  target._paperLibItemHTML = paperLibItemHTML;
  target._onPaperLibClick = onPaperLibClick;
  target._formatPaperDate = formatPaperDate;
}

installPaperLibraryGlobals();
