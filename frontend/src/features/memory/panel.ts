import '../../styles/application/14-memory-shell.css';
import '../../styles/application/14-memory-panel.css';
import { errorMessage } from '../../api/errors';
import { escapeRegExp } from '../../core/value-guards';
import { featureRegistry } from '../../feature-registry';
import { escapeHtmlText as escape } from '../../html-safety';
import type { I18nKey } from '../../i18n';
import { createSkeleton, toast } from '../../ui';
import { closeMemoryDialog, openMemoryDialog } from '../../surfaces/memory-dialog';
import { attachMemorySkillDropZone } from './skill-package-install';

export type MemoryPromoteTarget = 'skill' | 'work_rule' | 'project_rule';

export interface MemoryPromotedInfo {
  target?: string;
  artifact?: Record<string, unknown>;
  promoted_at_ms?: number;
}

export interface MemoryItem {
  id: string;
  name: string;
  description?: string;
  body?: string;
  scope?: string;
  tags?: string[];
  enabled?: boolean;
  recurrence_count?: number;
  graduation_proposal?: string;
  promoted_to?: MemoryPromotedInfo;
  promoted_at_ms?: number;
  score?: number;
  bm25_score?: number;
  vector_score?: number;
  matched_terms?: string[];
  [key: string]: unknown;
}

interface MemorySearchResponse {
  query?: string;
  mode?: 'hybrid' | 'bm25' | 'vector' | 'empty' | string;
  count?: number;
  memories?: MemoryItem[];
  hits?: MemoryItem[];
}

interface ResponseLike {
  ok: boolean;
  status?: number;
  json(): Promise<Record<string, unknown>>;
}

interface MemoryApi {
  list(scope: string): Promise<{ memories?: MemoryItem[] } | null>;
  search?(
    params: { q: string; scope?: string; tag?: string; limit?: number },
    opts?: { signal?: AbortSignal },
  ): Promise<MemorySearchResponse | null>;
  get(id: string): Promise<MemoryItem | null>;
  toggle(id: string): Promise<ResponseLike | null>;
  remove(id: string): Promise<ResponseLike | null>;
  create(item: Record<string, unknown>): Promise<ResponseLike | null>;
  promote?(
    id: string,
    body: { target: MemoryPromoteTarget; scope?: 'global' | 'project'; force?: boolean },
  ): Promise<ResponseLike | null>;
}

type MemoryWindow = Window & {
  Api?: { memory?: MemoryApi };
  t?: (key: string, values?: Record<string, unknown>) => string;
  renderMarkdown?: (markdown: string, options?: { escapeRawHtml?: boolean }) => string;
  debugLog?: (message: string, kind?: string) => void;
  showConfirm?: (message: string, options?: { danger?: boolean }) => Promise<boolean>;
  refreshPreferences?: () => Promise<void> | void;
  _applyMemoryUI?: (enabled: boolean) => void;
  captureActiveConversationSettings?: () => void;
  updateSubmenuCounts?: () => void;
  openSettings?: () => void;
  switchSettingsTab?: (tab: string) => void;
  toggleMemory?: () => void;
  toggleMemoryFromModal?: () => void;
  openMemoryModal?: () => void;
  closeMemoryModal?: () => void;
  toggleMemoryAddForm?: () => void;
  switchMemoryTab?: (scope: string) => void;
  filterMemoryList?: (query: string) => void;
  refreshMemoryList?: (scope?: string, targetId?: string) => Promise<void>;
  toggleMemoryBody?: (header: Element) => Promise<void>;
  toggleMemoryEnabled?: (id: string) => Promise<void>;
  deleteMemory?: (id: string) => Promise<void>;
  promoteMemory?: (id: string, target: MemoryPromoteTarget) => Promise<void>;
  createMemoryFromModal?: () => Promise<void>;
  _renderMemoryCards?: (items: MemoryItem[]) => void;
  _updateMemoryModalBtn?: () => void;
  _updateMemoryStats?: (memories: MemoryItem[]) => void;
  _openSkillsStoreFromMemory?: () => void;
  _memoryCache?: MemoryItem[];
  readonly memoryEnabled?: boolean;
};

/** Graduation threshold matching backend `MEMORY_GRADUATION_RECURRENCE_THRESHOLD`. */
const MEMORY_GRADUATION_THRESHOLD = 3;
const MEMORY_PAGE_SIZE = 100;

let allMemoriesCache: MemoryItem[] = [];
let memoryCache: MemoryItem[] = [];
let activeScope = 'all';
let memoryFilter = '';
let searchResults: MemoryItem[] | null = null;
let searchMode: string | null = null;
let searchSequence = 0;
let activeSearchController: AbortController | null = null;
let currentTargetId = 'memoryList';

const memoryPages = new Map<string, number>();
const requestGenerations = new Map<string, number>();
let listenerAttached = false;
let memoryListEpoch = 0;
let activeMemoryListRequest: {
  epoch: number;
  promise: Promise<MemoryItem[]>;
} | undefined;
let trailingMemoryListEpoch = 0;
let trailingMemoryListRequest: Promise<MemoryItem[]> | undefined;

function globals(): MemoryWindow { return featureRegistry as unknown as MemoryWindow; }
function isMemoryEnabled(): boolean { return globals().memoryEnabled ?? true; }
function translate(key: I18nKey, values?: Record<string, unknown>): string {
  return globals().t?.(key, values) || key;
}
function api(): MemoryApi {
  const value = globals().Api?.memory;
  if (!value) throw new Error('Memory API is not ready');
  return value;
}
function input(id: string): HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement | null {
  const element = document.getElementById(id);
  return element instanceof HTMLInputElement || element instanceof HTMLTextAreaElement
    || element instanceof HTMLSelectElement ? element : null;
}

export function isMemoryPromotable(item: MemoryItem): boolean {
  if (item.promoted_to && typeof item.promoted_to === 'object' && item.promoted_to.target) {
    return false;
  }
  const count = typeof item.recurrence_count === 'number' ? item.recurrence_count : 0;
  return count >= MEMORY_GRADUATION_THRESHOLD || Boolean(item.graduation_proposal);
}

function targetDisplayLabel(target: string | undefined): string {
  if (target === 'skill') return translate('memory.promoteTargetSkill');
  if (target === 'work_rule') return translate('memory.promoteTargetWorkRule');
  if (target === 'project_rule') return translate('memory.promoteTargetProjectRule');
  return target || '';
}

function filterByScope(items: MemoryItem[], scope: string): MemoryItem[] {
  if (scope === 'promotable') return items.filter(isMemoryPromotable);
  if (scope === 'project' || scope === 'global') {
    return items.filter((item) => item.scope === scope);
  }
  return items;
}

function collectHighlightTerms(item: MemoryItem, query: string): string[] {
  const seen = new Set<string>();
  const terms: string[] = [];
  for (const term of item.matched_terms || []) {
    const clean = String(term || '').trim();
    const key = clean.toLowerCase();
    if (clean.length >= 2 && !seen.has(key)) {
      seen.add(key);
      terms.push(clean);
    }
  }
  for (const part of query.trim().split(/\s+/)) {
    const clean = part.trim();
    const key = clean.toLowerCase();
    if (clean.length >= 2 && !seen.has(key)) {
      seen.add(key);
      terms.push(clean);
    }
  }
  terms.sort((a, b) => b.length - a.length);
  return terms;
}

function highlightEscapedText(text: string, terms: string[]): string {
  if (!terms.length || !text) return escape(text);
  const pattern = new RegExp(`(${terms.map(escapeRegExp).join('|')})`, 'gi');
  let out = '';
  let lastIndex = 0;
  for (const match of text.matchAll(pattern)) {
    const start = match.index ?? 0;
    const hit = match[0];
    if (start > lastIndex) out += escape(text.slice(lastIndex, start));
    out += `<mark class="memory-highlight">${escape(hit)}</mark>`;
    lastIndex = start + hit.length;
  }
  if (lastIndex < text.length) out += escape(text.slice(lastIndex));
  return out;
}

function buildSearchSnippetHtml(item: MemoryItem, query: string): string {
  const body = typeof item.body === 'string' ? item.body.replace(/\s+/g, ' ').trim() : '';
  if (!body) return '';
  const terms = collectHighlightTerms(item, query);
  const lower = body.toLowerCase();
  let matchPos = -1;
  for (const term of terms) {
    const idx = lower.indexOf(term.toLowerCase());
    if (idx >= 0 && (matchPos < 0 || idx < matchPos)) {
      matchPos = idx;
    }
  }
  if (matchPos < 0) return '';
  const windowRadius = 70;
  const start = Math.max(0, matchPos - windowRadius);
  const end = Math.min(body.length, matchPos + windowRadius * 2);
  const prefix = start > 0 ? '…' : '';
  const suffix = end < body.length ? '…' : '';
  return `<div class="memory-search-snippet">${prefix}${highlightEscapedText(body.slice(start, end), terms)}${suffix}</div>`;
}

function renderSearchStatus(statusText: string | null): void {
  const el = document.getElementById('memorySearchStatus');
  if (!el) return;
  if (!statusText) {
    el.hidden = true;
    el.textContent = '';
    return;
  }
  el.hidden = false;
  el.textContent = statusText;
}

function updatePromotableBadge(allMemories: MemoryItem[]): void {
  const badge = document.getElementById('memoryPromotableBadge');
  if (!badge) return;
  const count = allMemories.filter(isMemoryPromotable).length;
  if (count > 0) {
    badge.textContent = String(count);
    badge.hidden = false;
  } else {
    badge.textContent = '';
    badge.hidden = true;
  }
}

function ensureListener(): void {
  if (listenerAttached) return;
  document.addEventListener('click', onMemoryClick);
  listenerAttached = true;
}

export function toggleMemory(): void {
  if (!isMemoryEnabled()) { openMemoryModal(); return; }
  globals()._applyMemoryUI?.(false);
  globals().captureActiveConversationSettings?.();
  globals().debugLog?.('Memory applied: OFF (AI still accumulates in background)', 'success');
}

export function toggleMemoryFromModal(): void {
  globals()._applyMemoryUI?.(!isMemoryEnabled());
  globals().captureActiveConversationSettings?.();
  globals().updateSubmenuCounts?.();
  globals().debugLog?.(`Memory applied: ${isMemoryEnabled() ? 'ON — existing memories injected into context' : 'OFF — AI still accumulates in background'}`, 'success');
  closeMemoryModal();
}

function updateModalButton(): void {
  const button = document.getElementById('memoryModalToggleBtn');
  if (!(button instanceof HTMLButtonElement)) return;
  button.innerHTML = isMemoryEnabled()
    ? '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M18.36 6.64a9 9 0 11-12.73 0"/><line x1="12" y1="2" x2="12" y2="12"/></svg> ' + escape(translate('memory.disable'))
    : '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M5 12h14"/><path d="M12 5v14"/></svg> ' + escape(translate('memory.enable'));
  button.className = `memory-action-btn ${isMemoryEnabled() ? 'memory-btn-off' : 'memory-btn-on'}`;
}

export function openMemoryModal(): void {
  ensureListener();
  openMemoryDialog(closeMemoryModal);
  memoryFilter = '';
  searchResults = null;
  searchMode = null;
  activeSearchController?.abort();
  activeSearchController = null;
  renderSearchStatus(null);
  const search = input('memorySearchInput');
  if (search) search.value = '';
  void refreshMemoryList();
  updateModalButton();
  attachMemorySkillDropZone();
}

export function closeMemoryModal(): void {
  closeMemoryDialog();
  const add = document.getElementById('memoryAddSection');
  if (add instanceof HTMLElement) add.style.display = 'none';
  activeSearchController?.abort();
  activeSearchController = null;
  requestGenerations.set('memoryList', (requestGenerations.get('memoryList') || 0) + 1);
  memoryListEpoch += 1;
}

export function openSkillsStoreFromMemory(): void {
  closeMemoryModal();
  globals().openSettings?.();
  window.setTimeout(() => globals().switchSettingsTab?.('skills'), 50);
}

export function toggleMemoryAddForm(): void {
  const section = document.getElementById('memoryAddSection');
  if (!(section instanceof HTMLElement)) return;
  const hidden = !section.style.display || section.style.display === 'none';
  section.style.display = hidden ? 'block' : 'none';
  if (hidden) try { section.scrollIntoView({ behavior: 'smooth', block: 'nearest' }); } catch { /* optional */ }
}

export function switchMemoryTab(scope: string): void {
  activeScope = scope || 'all';
  document.querySelectorAll<HTMLElement>('.memory-tab').forEach((tab) => {
    tab.classList.toggle('active', tab.dataset.scope === activeScope);
  });
  if (memoryFilter) {
    void runHybridMemorySearch(memoryFilter);
    return;
  }
  void refreshMemoryList(activeScope);
}

async function runHybridMemorySearch(rawQuery: string): Promise<void> {
  const trimmed = rawQuery.trim();
  activeSearchController?.abort();
  activeSearchController = null;

  if (!trimmed) {
    searchResults = null;
    searchMode = null;
    renderSearchStatus(null);
    memoryPages.set('memoryList', 0);
    renderMemoryCards(memoryCache, 'memoryList');
    return;
  }

  const memApi = globals().Api?.memory;
  if (!memApi || typeof memApi.search !== 'function') {
    searchResults = null;
    searchMode = null;
    renderSearchStatus(null);
    memoryPages.set('memoryList', 0);
    renderMemoryCards(memoryCache, 'memoryList');
    return;
  }

  const seq = ++searchSequence;
  const controller = new AbortController();
  activeSearchController = controller;
  renderSearchStatus(translate('memory.searching'));

  try {
    const apiScope = activeScope === 'project' || activeScope === 'global' ? activeScope : 'all';
    const data = await memApi.search({ q: trimmed, scope: apiScope }, { signal: controller.signal });
    if (seq !== searchSequence) return;
    const rawHits = Array.isArray(data?.memories)
      ? data.memories
      : Array.isArray(data?.hits)
        ? data.hits
        : [];
    const hits = activeScope === 'promotable' ? rawHits.filter(isMemoryPromotable) : rawHits;
    searchResults = hits;
    searchMode = typeof data?.mode === 'string' ? data.mode : 'bm25';
    const modeLabel = searchMode === 'hybrid'
      ? translate('memory.searchModeHybrid')
      : searchMode === 'vector'
        ? translate('memory.searchModeVector')
        : translate('memory.searchModeBm25');
    renderSearchStatus(translate('memory.searchStatus', { mode: modeLabel, count: hits.length }));
    memoryPages.set('memoryList', 0);
    renderMemoryCards(hits, 'memoryList');
  } catch (error: unknown) {
    if (seq !== searchSequence) return;
    if (error instanceof DOMException && error.name === 'AbortError') return;
    searchResults = null;
    searchMode = null;
    renderSearchStatus(translate('memory.searchFallback'));
    memoryPages.set('memoryList', 0);
    renderMemoryCards(memoryCache, 'memoryList');
  } finally {
    if (activeSearchController === controller) activeSearchController = null;
  }
}

export function filterMemoryList(query: string): void {
  memoryFilter = String(query || '').trim();
  memoryPages.set('memoryList', 0);
  if (!memoryFilter) {
    activeSearchController?.abort();
    activeSearchController = null;
    searchResults = null;
    searchMode = null;
    renderSearchStatus(null);
    renderMemoryCards(memoryCache, 'memoryList');
    return;
  }
  void runHybridMemorySearch(memoryFilter);
}

function updateStats(memories: MemoryItem[]): void {
  const element = document.getElementById('memoryStats');
  if (!element) return;
  const base = allMemoriesCache.length >= memories.length ? allMemoriesCache : memories;
  const enabled = memories.filter((item) => item.enabled).length;
  const project = memories.filter((item) => item.scope === 'project').length;
  const global = memories.filter((item) => item.scope === 'global').length;
  const promotable = base.filter(isMemoryPromotable).length;
  element.innerHTML = `<div class="memory-stat"><span class="memory-stat-num">${memories.length}</span><span class="memory-stat-label">${escape(translate('memory.statTotal'))}</span></div>
    <div class="memory-stat"><span class="memory-stat-num memory-stat-active">${enabled}</span><span class="memory-stat-label">${escape(translate('memory.statEnabled'))}</span></div>
    <div class="memory-stat"><span class="memory-stat-num">${project}</span><span class="memory-stat-label">${escape(translate('memory.statProject'))}</span></div>
    <div class="memory-stat"><span class="memory-stat-num">${global}</span><span class="memory-stat-label">${escape(translate('memory.statGlobal'))}</span></div>
    ${promotable > 0 ? `<div class="memory-stat"><span class="memory-stat-num memory-stat-promotable">${promotable}</span><span class="memory-stat-label">${escape(translate('memory.statPromotable'))}</span></div>` : ''}`;
  updatePromotableBadge(base);
}

function startMemoryListRequest(epoch: number): Promise<MemoryItem[]> {
  const promise = api().list('all').then((data) => {
    if (!data) throw new Error('empty response');
    return Array.isArray(data.memories) ? data.memories : [];
  });
  const flight = { epoch, promise };
  activeMemoryListRequest = flight;
  void promise.then(
    () => { if (activeMemoryListRequest === flight) activeMemoryListRequest = undefined; },
    () => { if (activeMemoryListRequest === flight) activeMemoryListRequest = undefined; },
  );
  return promise;
}

function loadMemoryList(): Promise<MemoryItem[]> {
  if (!activeMemoryListRequest) return startMemoryListRequest(memoryListEpoch);
  if (activeMemoryListRequest.epoch === memoryListEpoch) {
    return activeMemoryListRequest.promise;
  }

  trailingMemoryListEpoch = memoryListEpoch;
  if (trailingMemoryListRequest) return trailingMemoryListRequest;
  const current = activeMemoryListRequest.promise;
  const trailing = current.catch(() => undefined).then(
    () => startMemoryListRequest(trailingMemoryListEpoch),
  );
  trailingMemoryListRequest = trailing;
  void trailing.then(
    () => { if (trailingMemoryListRequest === trailing) trailingMemoryListRequest = undefined; },
    () => { if (trailingMemoryListRequest === trailing) trailingMemoryListRequest = undefined; },
  );
  return trailing;
}

export async function refreshMemoryList(scope?: string, targetId = 'memoryList'): Promise<void> {
  ensureListener();
  currentTargetId = targetId;
  const list = document.getElementById(targetId);
  if (!list) return;
  const selected = scope || document.querySelector<HTMLElement>('.memory-tab.active')?.dataset.scope || 'all';
  if (targetId === 'memoryList') activeScope = selected;
  const generation = (requestGenerations.get(targetId) || 0) + 1;
  requestGenerations.set(targetId, generation);
  list.replaceChildren();
  const loadingWrap = document.createElement('div');
  loadingWrap.className = 'memory-loading';
  loadingWrap.setAttribute('role', 'status');
  loadingWrap.setAttribute('aria-label', translate('memory.loading'));
  for (let idx = 0; idx < 3; idx += 1) {
    loadingWrap.append(createSkeleton({ lines: 2, className: 'memory-loading-card' }));
  }
  list.append(loadingWrap);
  try {
    const allMemories = await loadMemoryList();
    if (requestGenerations.get(targetId) !== generation) return;
    allMemoriesCache = allMemories;
    const memories = filterByScope(allMemories, selected);
    memoryCache = memories;
    globals()._memoryCache = memoryCache;
    updateStats(memories);
    memoryPages.set(targetId, 0);
    renderMemoryCards(memories, targetId);
  } catch (error: unknown) {
    if (requestGenerations.get(targetId) !== generation) return;
    list.innerHTML = `<div class="memory-empty"><span class="memory-empty-icon"></span>
      <div class="memory-empty-title">${escape(translate('memory.loadFailed'))}</div>
      <div class="memory-empty-error">${escape(errorMessage(error))}</div>
      <button class="memory-retry-btn" data-memory-action="retry" data-target-id="${escape(targetId)}">${escape(translate('memory.retry'))}</button></div>`;
  }
}

function buildSearchBadgesHtml(item: MemoryItem): string {
  const badges: string[] = [];
  if (typeof item.bm25_score === 'number') {
    badges.push(`<span class="memory-hit-badge is-bm25">${escape(translate('memory.hitBm25'))}</span>`);
  }
  if (typeof item.vector_score === 'number') {
    badges.push(`<span class="memory-hit-badge is-vector">${escape(translate('memory.hitVector'))}</span>`);
  }
  return badges.join('');
}

function buildGraduationBarHtml(item: MemoryItem): string {
  if (!isMemoryPromotable(item)) return '';
  const count = typeof item.recurrence_count === 'number' && item.recurrence_count > 0
    ? item.recurrence_count
    : MEMORY_GRADUATION_THRESHOLD;
  return `<div class="memory-graduation-bar">
    <span class="memory-graduation-hint">${escape(translate('memory.graduationReadyHint', { count }))}</span>
    <div class="memory-graduation-actions">
      <button type="button" class="memory-promote-btn" data-memory-action="promote" data-promote-target="skill">${escape(translate('memory.promoteSkill'))}</button>
      <button type="button" class="memory-promote-btn" data-memory-action="promote" data-promote-target="work_rule">${escape(translate('memory.promoteWorkRule'))}</button>
      <button type="button" class="memory-promote-btn" data-memory-action="promote" data-promote-target="project_rule">${escape(translate('memory.promoteProjectRule'))}</button>
    </div>
  </div>`;
}

function buildCard(item: MemoryItem, activeSearchQuery: string): HTMLElement {
  const card = document.createElement('div');
  const promotable = isMemoryPromotable(item);
  card.className = `memory-card${item.enabled === false ? ' is-disabled' : ''}${promotable ? ' is-promotable' : ''}`;
  card.dataset.id = item.id;

  const terms = activeSearchQuery ? collectHighlightTerms(item, activeSearchQuery) : [];
  const nameHtml = terms.length ? highlightEscapedText(item.name, terms) : escape(item.name);
  const descHtml = item.description
    ? `<div class="memory-card-desc">${terms.length ? highlightEscapedText(item.description, terms) : escape(item.description)}</div>`
    : '';
  const snippetHtml = activeSearchQuery ? buildSearchSnippetHtml(item, activeSearchQuery) : '';

  const recurrence = typeof item.recurrence_count === 'number' ? item.recurrence_count : 0;
  const recurrenceBadge = recurrence >= 2
    ? `<span class="memory-recurrence-badge${promotable ? ' is-promotable' : ''}" title="${escape(translate('memory.recurrenceTip', { count: recurrence }))}">${recurrence}×</span>`
    : '';
  const promotedBadge = item.promoted_to?.target
    ? `<span class="memory-promoted-badge">${escape(translate('memory.promotedBadge', { target: targetDisplayLabel(item.promoted_to.target) }))}</span>`
    : '';
  const searchBadges = activeSearchQuery ? buildSearchBadgesHtml(item) : '';
  const graduationHtml = buildGraduationBarHtml(item);

  card.innerHTML = `<div class="memory-card-header" data-memory-action="expand">
      <span class="memory-card-expand-icon"><svg width="10" height="10" viewBox="0 0 10 10"><path d="M3 1l4 4-4 4" fill="none" stroke="currentColor" stroke-width="1.5"/></svg></span>
      <span class="memory-card-name">${nameHtml}</span>
      ${recurrenceBadge}
      ${promotedBadge}
      ${searchBadges}
      <span class="memory-card-scope ${escape(item.scope || '')}">${escape(item.scope === 'global' ? translate('memory.scopeGlobal') : translate('memory.scopeProject'))}</span>
      <div class="memory-card-actions">
        <button class="memory-toggle-switch${item.enabled !== false ? ' on' : ''}" data-memory-action="toggle" title="${escape(translate(item.enabled !== false ? 'memory.toggleOnTip' : 'memory.toggleOffTip'))}"><span class="memory-toggle-track"><span class="memory-toggle-thumb"></span></span></button>
        <button class="memory-delete-btn" data-memory-action="delete" title="${escape(translate('memory.deleteTip'))}"><svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg></button>
      </div></div>
    ${descHtml}
    ${snippetHtml}
    ${item.tags?.length ? `<div class="memory-card-tags">${item.tags.map((tag) => `<span class="memory-card-tag">${escape(tag)}</span>`).join('')}</div>` : ''}
    ${graduationHtml}
    <div class="memory-card-body"><div class="memory-card-body-inner"${typeof item.body === 'string' ? ` data-raw="${escape(item.body || '(empty)')}"` : ''}></div></div>`;
  return card;
}

export function renderMemoryCards(memories: MemoryItem[], targetId = currentTargetId): void {
  const list = document.getElementById(targetId);
  if (!list) return;
  const usingServerSearch = targetId === 'memoryList' && Boolean(memoryFilter) && searchResults !== null;
  const activeQuery = targetId === 'memoryList' ? memoryFilter : '';
  const lowerQuery = activeQuery.toLowerCase();
  const filtered = usingServerSearch
    ? searchResults || []
    : (activeQuery
        ? memories.filter((item) => (
            [item.name, item.description, item.body, ...(item.tags || [])]
              .filter(Boolean)
              .join(' ')
              .toLowerCase()
              .includes(lowerQuery)
          ))
        : memories);

  if (!filtered.length) {
    const title = activeQuery
      ? translate('memory.noMatch', { q: activeQuery })
      : (activeScope === 'promotable' && targetId === 'memoryList'
          ? translate('memory.noPromotable')
          : translate('memory.emptyTitle'));
    list.innerHTML = `<div class="memory-empty"><span class="memory-empty-icon"></span><div class="memory-empty-title">${escape(title)}</div></div>`;
    return;
  }
  const lastPage = Math.max(0, Math.ceil(filtered.length / MEMORY_PAGE_SIZE) - 1);
  const page = Math.min(Math.max(0, memoryPages.get(targetId) || 0), lastPage);
  memoryPages.set(targetId, page);
  const start = page * MEMORY_PAGE_SIZE;
  const visible = filtered.slice(start, start + MEMORY_PAGE_SIZE);
  const fragment = document.createDocumentFragment();
  if (filtered.length > MEMORY_PAGE_SIZE) {
    const controls = document.createElement('div');
    controls.className = 'memory-page-controls';
    controls.innerHTML = `<button class="memory-retry-btn" type="button" data-memory-action="page-previous" data-target-id="${escape(targetId)}"${page === 0 ? ' disabled' : ''}>${escape(translate('memory.pagePrevious'))}</button>
      <span class="memory-page-status" aria-live="polite">${escape(translate('memory.pageStatus', {
        from: start + 1,
        to: start + visible.length,
        total: filtered.length,
      }))}</span>
      <button class="memory-retry-btn" type="button" data-memory-action="page-next" data-target-id="${escape(targetId)}"${page === lastPage ? ' disabled' : ''}>${escape(translate('memory.pageNext'))}</button>`;
    fragment.appendChild(controls);
  }
  for (const item of visible) fragment.appendChild(buildCard(item, activeQuery));
  list.replaceChildren(fragment);
}

function moveMemoryPage(targetId: string, direction: -1 | 1): void {
  const current = memoryPages.get(targetId) || 0;
  memoryPages.set(targetId, Math.max(0, current + direction));
  renderMemoryCards(searchResults ?? memoryCache, targetId);
  const list = document.getElementById(targetId);
  if (typeof list?.scrollTo === 'function') {
    list.scrollTo({ top: 0, behavior: 'auto' });
  }
}

export async function toggleMemoryBody(header: Element): Promise<void> {
  const card = header.closest<HTMLElement>('.memory-card');
  const body = card?.querySelector<HTMLElement>('.memory-card-body');
  if (!body || !card) return;
  const open = body.classList.toggle('open');
  header.querySelector('.memory-card-expand-icon')?.classList.toggle('expanded', open);
  if (!open) return;
  const inner = body.querySelector<HTMLElement>('.memory-card-body-inner');
  if (!inner || inner.dataset.loaded === '1') return;
  const render = (raw: string): void => {
    try {
      const renderMd = globals().renderMarkdown;
      inner.innerHTML = typeof renderMd === 'function'
        ? renderMd(raw, { escapeRawHtml: true })
        : `<pre>${escape(raw)}</pre>`;
    } catch {
      inner.innerHTML = `<pre>${escape(raw)}</pre>`;
    }
    inner.dataset.loaded = '1';
  };
  if (inner.dataset.raw != null) {
    const raw = inner.dataset.raw;
    delete inner.dataset.raw;
    render(raw);
    return;
  }
  const id = card.dataset.id || '';
  const cached = allMemoriesCache.find((entry) => entry.id === id)
    ?? memoryCache.find((entry) => entry.id === id);
  if (typeof cached?.body === 'string') { render(cached.body || '(empty)'); return; }
  inner.innerHTML = `<pre>${escape(translate('memory.loading'))}</pre>`;
  try {
    const mem = await api().get(id);
    if (!inner.isConnected) return;
    const raw = typeof mem?.body === 'string' ? mem.body : '';
    if (cached) cached.body = raw;
    render(raw || '(empty)');
  } catch (error: unknown) {
    if (inner.isConnected) inner.innerHTML = `<pre>${escape(errorMessage(error))}</pre>`;
  }
}

function cardsFor(id: string): HTMLElement[] {
  return [...document.querySelectorAll<HTMLElement>('.memory-card')]
    .filter((card) => card.dataset.id === id);
}

export async function toggleMemoryEnabled(id: string): Promise<void> {
  const item = memoryCache.find((entry) => entry.id === id)
    ?? allMemoriesCache.find((entry) => entry.id === id);
  const previous = item?.enabled;
  const next = item ? !item.enabled : true;
  if (item) item.enabled = next;
  for (const card of cardsFor(id)) {
    card.classList.toggle('is-disabled', !next);
    card.querySelector('.memory-toggle-switch')?.classList.toggle('on', next);
  }
  updateStats(memoryCache);
  try {
    const response = await api().toggle(id);
    if (!response?.ok) throw new Error(`HTTP ${response?.status || 'no response'}`);
    const updated = await response.json();
    if (item) Object.assign(item, updated);
  } catch (error: unknown) {
    globals().debugLog?.(`Toggle memory failed: ${errorMessage(error)}`, 'error');
    if (item) item.enabled = previous;
    for (const card of cardsFor(id)) {
      card.classList.toggle('is-disabled', !previous);
      card.querySelector('.memory-toggle-switch')?.classList.toggle('on', Boolean(previous));
    }
    updateStats(memoryCache);
  }
}

export async function promoteMemory(id: string, target: MemoryPromoteTarget): Promise<void> {
  const item = allMemoriesCache.find((entry) => entry.id === id)
    ?? memoryCache.find((entry) => entry.id === id)
    ?? searchResults?.find((entry) => entry.id === id);
  const targetLabel = targetDisplayLabel(target);
  const confirmMessage = translate('memory.promoteConfirm', {
    name: item?.name || id,
    target: targetLabel,
  });
  const confirmed = await (globals().showConfirm?.(confirmMessage) ?? Promise.resolve(true));
  if (!confirmed) return;

  const memApi = api();
  if (typeof memApi.promote !== 'function') {
    const status = document.getElementById('memoryModalStatus');
    if (status) status.textContent = translate('memory.promoteFailed');
    return;
  }

  const cards = cardsFor(id);
  cards.forEach((card) => {
    card.querySelectorAll<HTMLButtonElement>('.memory-promote-btn').forEach((btn) => {
      btn.disabled = true;
    });
  });

  const status = document.getElementById('memoryModalStatus');
  try {
    const payload: { target: MemoryPromoteTarget; scope?: 'global' | 'project' } = { target };
    if (target === 'skill' && (item?.scope === 'project' || item?.scope === 'global')) {
      payload.scope = item.scope;
    }
    const response = await memApi.promote(id, payload);
    const data = response ? await response.json() : {};
    if (!response?.ok) {
      const detail = typeof data.detail === 'string'
        ? data.detail
        : typeof data.error === 'string'
          ? data.error
          : translate('memory.promoteFailed');
      throw new Error(detail);
    }
    const updatedMemory = (data.memory && typeof data.memory === 'object'
      ? data.memory
      : {
          promoted_to: {
            target,
            artifact: (data.artifact as Record<string, unknown>) || {},
            promoted_at_ms: Date.now(),
          },
          promoted_at_ms: Date.now(),
          graduation_proposal: undefined,
        }) as Partial<MemoryItem>;

    for (const list of [allMemoriesCache, memoryCache, searchResults]) {
      if (!list) continue;
      const hit = list.find((entry) => entry.id === id);
      if (hit) {
        Object.assign(hit, updatedMemory);
        if (!updatedMemory.graduation_proposal) delete hit.graduation_proposal;
      }
    }
    if (activeScope === 'promotable') {
      memoryCache = filterByScope(allMemoriesCache, activeScope);
      if (searchResults) searchResults = searchResults.filter(isMemoryPromotable);
    }
    globals()._memoryCache = memoryCache;
    updateStats(memoryCache);
    renderMemoryCards(searchResults ?? memoryCache, currentTargetId);
    if (target === 'work_rule') {
      void globals().refreshPreferences?.();
    }
    const successMsg = translate('memory.promoteSuccess', {
      name: item?.name || id,
      target: targetLabel,
    });
    if (status) status.textContent = successMsg;
    toast(successMsg, { variant: 'success' });
    globals().debugLog?.(successMsg, 'success');
  } catch (error: unknown) {
    const msg = translate('memory.errorPrefix', { err: errorMessage(error) });
    if (status) status.textContent = msg;
    toast(msg, { variant: 'error' });
    globals().debugLog?.(`Promote memory failed: ${errorMessage(error)}`, 'error');
    cards.forEach((card) => {
      card.querySelectorAll<HTMLButtonElement>('.memory-promote-btn').forEach((btn) => {
        btn.disabled = false;
      });
    });
  }
}

export async function deleteMemory(id: string): Promise<void> {
  const confirmed = await (globals().showConfirm?.(translate('memory.deleteConfirm'), { danger: true }) ?? Promise.resolve(true));
  if (!confirmed) return;
  const cards = cardsFor(id);
  cards.forEach((card) => { card.style.opacity = '0'; card.style.transform = 'scale(.96)'; });
  try {
    const response = await api().remove(id);
    if (!response?.ok) throw new Error(`HTTP ${response?.status || 'no response'}`);
    allMemoriesCache = allMemoriesCache.filter((item) => item.id !== id);
    memoryCache = memoryCache.filter((item) => item.id !== id);
    if (searchResults) searchResults = searchResults.filter((item) => item.id !== id);
    globals()._memoryCache = memoryCache;
    cards.forEach((card) => card.remove());
    renderMemoryCards(searchResults ?? memoryCache, currentTargetId);
    updateStats(memoryCache);
    globals().debugLog?.('Memory deleted', 'success');
  } catch (error: unknown) {
    globals().debugLog?.(`Delete memory failed: ${errorMessage(error)}`, 'error');
    cards.forEach((card) => { card.style.opacity = '1'; card.style.transform = ''; });
  }
}

export async function createMemoryFromModal(): Promise<void> {
  const name = input('memoryNewName')?.value.trim() || '';
  const description = input('memoryNewDesc')?.value.trim() || '';
  const body = input('memoryNewBody')?.value.trim() || '';
  const scope = input('memoryNewScope')?.value || 'project';
  const tags = (input('memoryNewTags')?.value || '').split(',').map((tag) => tag.trim()).filter(Boolean);
  const status = document.getElementById('memoryModalStatus');
  if (!name || !body) { if (status) status.textContent = translate('memory.nameBodyRequired'); return; }
  try {
    const response = await api().create({ name, description, body, scope, tags });
    const data = response ? await response.json() : {};
    if (!response?.ok) { if (status) status.textContent = String(data.error || translate('memory.createFailed')); return; }
    for (const id of ['memoryNewName', 'memoryNewDesc', 'memoryNewBody', 'memoryNewTags']) {
      const field = input(id); if (field) field.value = '';
    }
    const section = document.getElementById('memoryAddSection');
    if (section instanceof HTMLElement) section.style.display = 'none';
    if (status) status.textContent = '';
    const created = (data.memory && typeof data.memory === 'object' ? data.memory : data) as unknown as MemoryItem;
    allMemoriesCache.unshift(created);
    memoryCache = filterByScope(allMemoriesCache, activeScope);
    globals()._memoryCache = memoryCache;
    memoryPages.set('memoryList', 0);
    renderMemoryCards(memoryCache, 'memoryList');
    updateStats(memoryCache);
    globals().debugLog?.(`Memory created: ${name}`, 'success');
  } catch (error: unknown) {
    if (status) status.textContent = translate('memory.errorPrefix', { err: errorMessage(error) });
  }
}

function onMemoryClick(event: Event): void {
  const target = event.target instanceof Element
    ? event.target.closest<HTMLElement>('[data-memory-action]') : null;
  if (!target) return;
  const action = target.dataset.memoryAction;
  const card = target.closest<HTMLElement>('.memory-card');
  const id = card?.dataset.id || '';
  if (action === 'expand') void toggleMemoryBody(target);
  else if (action === 'toggle') { event.stopPropagation(); void toggleMemoryEnabled(id); }
  else if (action === 'delete') { event.stopPropagation(); void deleteMemory(id); }
  else if (action === 'promote') {
    event.stopPropagation();
    const promoteTarget = target.dataset.promoteTarget as MemoryPromoteTarget | undefined;
    if (id && promoteTarget) void promoteMemory(id, promoteTarget);
  } else if (action === 'retry') void refreshMemoryList(undefined, target.dataset.targetId || 'memoryList');
  else if (action === 'page-previous') {
    moveMemoryPage(target.dataset.targetId || currentTargetId, -1);
  } else if (action === 'page-next') {
    moveMemoryPage(target.dataset.targetId || currentTargetId, 1);
  }
}

ensureListener();
const bridge = globals();
bridge.toggleMemory = toggleMemory;
bridge.toggleMemoryFromModal = toggleMemoryFromModal;
bridge.openMemoryModal = openMemoryModal;
bridge.closeMemoryModal = closeMemoryModal;
bridge._openSkillsStoreFromMemory = openSkillsStoreFromMemory;
bridge.toggleMemoryAddForm = toggleMemoryAddForm;
bridge.switchMemoryTab = switchMemoryTab;
bridge.filterMemoryList = filterMemoryList;
bridge.refreshMemoryList = refreshMemoryList;
bridge.toggleMemoryBody = toggleMemoryBody;
bridge.toggleMemoryEnabled = toggleMemoryEnabled;
bridge.deleteMemory = deleteMemory;
bridge.promoteMemory = promoteMemory;
bridge.createMemoryFromModal = createMemoryFromModal;
bridge._renderMemoryCards = renderMemoryCards;
bridge._updateMemoryModalBtn = updateModalButton;
globals()._updateMemoryStats = updateStats;
bridge._memoryCache = memoryCache;

window.addEventListener('tofu:language-change', () => {
  const modal = document.getElementById('memoryModal');
  if (!modal?.classList.contains('open')) return;
  updateModalButton();
  updateStats(memoryCache);
  renderMemoryCards(searchResults ?? memoryCache);
});
