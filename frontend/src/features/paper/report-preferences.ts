/**
 * Bounded paper report/review preferences, snapshots, rebuttal drafts,
 * reconstructible reading anchors, and shared runtime state helpers.
 */
import {
  featureRegistry,
  readLiveRuntimeBinding,
  writeLiveRuntimeBinding,
} from '../../feature-registry';
import { _i18nLang } from '../../i18n';
import { BoundedMap } from '../../core/bounded-map';

export type LooseObject = Record<string, any>;
export type ReportWindow = Window & Record<string, any>;
export type ReviewLanguage = 'en' | 'zh';

export interface ReadingAnchor {
  frac?: number;
  index?: number;
  offset?: number;
}

const REPORT_LANGUAGE_STORAGE_KEY = 'paper_report_lang_by_id';
const REVIEW_LANGUAGE_STORAGE_KEY = 'paper_review_lang_by_id';
const READING_POSITION_STORAGE_KEY = 'paper_read_pos_by_key';
const LANGUAGE_PREFERENCE_MAX_ENTRIES = 2_048;
const READING_POSITION_MAX_ENTRIES = 2_048;
const REPORT_SNAPSHOT_MAX_ENTRIES = 12;
export const PAPER_REPORT_SOURCE_MAX_CHARS = 120_000;
const REBUTTAL_TEXT_STORAGE_KEY = 'paper_rebuttal_text_by_id';
const REBUTTAL_TEXT_MAX_ENTRIES = 32;
export const REBUTTAL_TEXT_MAX_CHARS = 40_000;

const reportSnapshots = new BoundedMap<string, LooseObject>(
  REPORT_SNAPSHOT_MAX_ENTRIES,
);
const reportStartGenerations = new Map<string, number>();
let reportLoadGeneration = 0;
let paperRebuttalInputText = '';

export function globals(): ReportWindow {
  return featureRegistry as unknown as ReportWindow;
}

export function activePaperHash(): string {
  return String(readLiveRuntimeBinding('_paperHash') || '').trim();
}

export function setActivePaperHash(value: unknown): void {
  writeLiveRuntimeBinding('_paperHash', String(value || ''));
}

export function paperApi(): LooseObject | undefined {
  const api = globals().Api as LooseObject | undefined;
  return api?.paper as LooseObject | undefined;
}

export function reportView(kind = 'report'): LooseObject | null {
  return (globals()._reportView?.(kind) as LooseObject | null | undefined) ?? null;
}

export function errorText(error: unknown, fallback: string): string {
  const helper = globals().errorEnvelopeMessage;
  const normalized = typeof helper === 'function' ? String(helper(error) || '') : '';
  return normalized || (typeof error === 'string' ? error : '') || fallback;
}

export function nextReportLoadGeneration(): number {
  reportLoadGeneration += 1;
  return reportLoadGeneration;
}

export function bumpReportLoadGeneration(): void {
  reportLoadGeneration += 1;
}

export function reportLoadIsCurrent(generation: number, paperId: string): boolean {
  return reportLoadGeneration === generation
    && String(globals()._activePaperId || '') === paperId;
}

function reportStartKey(view: LooseObject): string {
  return String(view.kind || 'report');
}

export function beginReportStart(view: LooseObject): number {
  const key = reportStartKey(view);
  const generation = (reportStartGenerations.get(key) ?? 0) + 1;
  reportStartGenerations.set(key, generation);
  return generation;
}

export function invalidateReportStart(view: LooseObject): void {
  beginReportStart(view);
}

export function reportStartIsCurrent(
  view: LooseObject,
  generation: number,
  paperId: string,
  provisionalStream?: LooseObject,
): boolean {
  return reportStartGenerations.get(reportStartKey(view)) === generation
    && String(globals()._activePaperId || '') === paperId
    && (!provisionalStream || view.stream === provisionalStream);
}

export function getPaperRebuttalInputText(): string {
  return paperRebuttalInputText;
}

export function setPaperRebuttalInputText(value: unknown): void {
  paperRebuttalInputText = String(value ?? '').slice(0, REBUTTAL_TEXT_MAX_CHARS);
}

export function setReportRegenIntent(
  paperHash: string,
  lang = 'en',
  key?: string,
): void {
  const storageKey = key || globals()._REPORT_REGEN_INTENT_KEY;
  if (!storageKey) return;
  try {
    if (!paperHash) {
      localStorage.removeItem(storageKey);
      return;
    }
    localStorage.setItem(storageKey, JSON.stringify({ paperHash, lang, ts: Date.now() }));
  } catch (error: unknown) {
    console.warn('[Paper:Report] persist regen intent failed:', error);
  }
}

export function getReportRegenIntent(key?: string): LooseObject | null {
  const storageKey = key || globals()._REPORT_REGEN_INTENT_KEY;
  if (!storageKey) return null;
  try {
    const raw = localStorage.getItem(storageKey);
    return raw ? JSON.parse(raw) as LooseObject : null;
  } catch (error: unknown) {
    console.warn('[Paper:Report] read regen intent failed:', error);
    return null;
  }
}

export function clearReportRegenIntent(key?: string): void {
  const storageKey = key || globals()._REPORT_REGEN_INTENT_KEY;
  if (!storageKey) return;
  try { localStorage.removeItem(storageKey); }
  catch (error: unknown) {
    console.warn('[Paper:Report] clear regen intent failed:', error);
  }
}

export function hasReportRegenIntent(
  paperHash: string,
  lang = 'en',
  key?: string,
): boolean {
  const intent = getReportRegenIntent(key);
  return Boolean(intent?.paperHash === paperHash && (intent.lang || 'en') === lang);
}

/** Return a bounded, validated per-paper language preference map. */
function readLanguageMap(storageKey: string): Record<string, ReviewLanguage> {
  const result = Object.create(null) as Record<string, ReviewLanguage>;
  try {
    const raw = localStorage.getItem(storageKey);
    if (!raw) return result;
    const parsed = JSON.parse(raw) as unknown;
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return result;
    const entries = Object.entries(parsed as Record<string, unknown>);
    const start = Math.max(0, entries.length - LANGUAGE_PREFERENCE_MAX_ENTRIES);
    for (let index = start; index < entries.length; index += 1) {
      const [paperId, lang] = entries[index];
      if (paperId && paperId.length <= 256 && (lang === 'en' || lang === 'zh')) {
        result[paperId] = lang;
      }
    }
  } catch (error: unknown) {
    console.warn('[Paper:Review] read lang map failed:', error);
  }
  return result;
}

function persistLanguage(
  storageKey: string,
  paperId: string,
  lang: ReviewLanguage,
): void {
  if (!paperId || paperId.length > 256) return;
  try {
    const map = readLanguageMap(storageKey);
    delete map[paperId];
    map[paperId] = lang;
    const keys = Object.keys(map);
    for (
      let index = 0;
      index < keys.length - LANGUAGE_PREFERENCE_MAX_ENTRIES;
      index += 1
    ) {
      delete map[keys[index]];
    }
    localStorage.setItem(storageKey, JSON.stringify(map));
  } catch (error: unknown) {
    console.warn('[Paper:Review] persist lang failed:', error);
  }
}

export function persistReviewLanguage(paperId: string, lang: ReviewLanguage): void {
  persistLanguage(REVIEW_LANGUAGE_STORAGE_KEY, paperId, lang);
}

export function activeReportLanguage(): ReviewLanguage {
  const fallback: ReviewLanguage = _i18nLang === 'zh' ? 'zh' : 'en';
  const paperId = String(globals()._activePaperId || '');
  return paperId
    ? readLanguageMap(REPORT_LANGUAGE_STORAGE_KEY)[paperId] ?? fallback
    : fallback;
}

export function persistReportLanguage(paperId: string, lang: string): void {
  if (lang === 'en' || lang === 'zh') {
    persistLanguage(REPORT_LANGUAGE_STORAGE_KEY, paperId, lang);
  }
}

export function activeReviewLanguage(): ReviewLanguage {
  const paperId = String(globals()._activePaperId || '');
  return paperId
    && readLanguageMap(REVIEW_LANGUAGE_STORAGE_KEY)[paperId] === 'zh'
    ? 'zh'
    : 'en';
}

export function reportSnapshotKey(viewArg?: LooseObject | null): string {
  const view = viewArg || reportView('report');
  return `${String(globals()._activePaperId || '')}::${String(view?.langKey?.() || '')}`;
}

export function rememberReportSnapshot(
  view: LooseObject,
  report: string,
  meta: unknown,
): void {
  if (!report) return;
  const key = reportSnapshotKey(view);
  reportSnapshots.set(key, { report, meta: meta || null });
}

export function getReportSnapshot(view: LooseObject): LooseObject | null {
  return reportSnapshots.get(reportSnapshotKey(view)) ?? null;
}

export function resetReportSnapshots(): void {
  reportSnapshots.clear();
}

export function syncReportLanguageToggle(viewArg?: LooseObject | null): void {
  const view = viewArg || reportView('report');
  if (!view) return;
  const wrap = document.getElementById(`${String(view.idPrefix || '')}LangToggle`);
  if (!wrap) return;
  const current = view.kind === 'review'
    ? activeReviewLanguage()
    : activeReportLanguage();
  wrap.querySelectorAll<HTMLButtonElement>('.paper-report-lang-opt').forEach((button) => {
    button.classList.toggle('active', button.dataset.lang === current);
  });
}

function readRebuttalTextMap(): Record<string, string> {
  const result = Object.create(null) as Record<string, string>;
  try {
    const raw = localStorage.getItem(REBUTTAL_TEXT_STORAGE_KEY);
    if (!raw) return result;
    const parsed = JSON.parse(raw) as unknown;
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return result;
    const entries = Object.entries(parsed as Record<string, unknown>);
    const start = Math.max(0, entries.length - REBUTTAL_TEXT_MAX_ENTRIES);
    for (let index = start; index < entries.length; index += 1) {
      const [paperId, value] = entries[index];
      if (paperId && paperId.length <= 256 && typeof value === 'string') {
        result[paperId] = value.slice(0, REBUTTAL_TEXT_MAX_CHARS);
      }
    }
  } catch (error: unknown) {
    console.warn('[Paper:Rebuttal] read input map failed:', error);
  }
  return result;
}

function persistRebuttalInput(): void {
  const paperId = String(globals()._activePaperId || '');
  if (!paperId || paperId.length > 256) return;
  try {
    const map = readRebuttalTextMap();
    delete map[paperId];
    const persisted = paperRebuttalInputText.slice(0, REBUTTAL_TEXT_MAX_CHARS);
    if (persisted) map[paperId] = persisted;
    const keys = Object.keys(map);
    for (
      let index = 0;
      index < keys.length - REBUTTAL_TEXT_MAX_ENTRIES;
      index += 1
    ) {
      delete map[keys[index]];
    }
    if (Object.keys(map).length) {
      localStorage.setItem(REBUTTAL_TEXT_STORAGE_KEY, JSON.stringify(map));
    } else {
      localStorage.removeItem(REBUTTAL_TEXT_STORAGE_KEY);
    }
  } catch (error: unknown) {
    console.warn('[Paper:Rebuttal] persist input failed:', error);
  }
}

export function onRebuttalInputChange(value: unknown): void {
  paperRebuttalInputText = String(value ?? '').slice(0, REBUTTAL_TEXT_MAX_CHARS);
  persistRebuttalInput();
}

export function restorePaperRebuttalInputText(): string {
  const paperId = String(globals()._activePaperId || '');
  paperRebuttalInputText = paperId ? (readRebuttalTextMap()[paperId] || '') : '';
  return paperRebuttalInputText;
}

function normalizeReadingAnchor(value: unknown): ReadingAnchor | null {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return null;
  const offered = value as Record<string, unknown>;
  if (typeof offered.frac === 'number' && Number.isFinite(offered.frac)) {
    return { frac: Math.max(0, Math.min(1, offered.frac)) };
  }
  if (
    typeof offered.index === 'number'
    && Number.isInteger(offered.index)
    && offered.index >= 0
    && offered.index <= 100_000
    && typeof offered.offset === 'number'
    && Number.isFinite(offered.offset)
    && Math.abs(offered.offset) <= 1_000_000
  ) {
    return { index: offered.index, offset: offered.offset };
  }
  return null;
}

function readReadingPositionMap(): Record<string, ReadingAnchor> {
  const result = Object.create(null) as Record<string, ReadingAnchor>;
  try {
    const raw = localStorage.getItem(READING_POSITION_STORAGE_KEY);
    if (!raw) return result;
    const parsed = JSON.parse(raw) as unknown;
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return result;
    const entries = Object.entries(parsed as Record<string, unknown>);
    const start = Math.max(0, entries.length - READING_POSITION_MAX_ENTRIES);
    for (let index = start; index < entries.length; index += 1) {
      const [key, offered] = entries[index];
      const anchor = normalizeReadingAnchor(offered);
      if (key && key.length <= 512 && anchor) result[key] = anchor;
    }
  } catch (error: unknown) {
    console.warn('[Paper] read reading-position map failed:', error);
  }
  return result;
}

export function persistReadingPosition(
  viewArg: LooseObject | null | undefined,
  anchorValue: unknown,
): void {
  const view = viewArg || reportView('report');
  if (!view || !globals()._activePaperId) return;
  try {
    const map = readReadingPositionMap();
    const key = reportSnapshotKey(view);
    const anchor = normalizeReadingAnchor(anchorValue);
    delete map[key];
    if (anchor) map[key] = anchor;
    const keys = Object.keys(map);
    for (let index = 0; index < keys.length - READING_POSITION_MAX_ENTRIES; index += 1) {
      delete map[keys[index]];
    }
    localStorage.setItem(READING_POSITION_STORAGE_KEY, JSON.stringify(map));
  } catch (error: unknown) {
    console.warn('[Paper] persist reading-position failed:', error);
  }
}

export function loadReadingPosition(
  viewArg?: LooseObject | null,
): ReadingAnchor | null {
  const view = viewArg || reportView('report');
  if (!view || !globals()._activePaperId) return null;
  return readReadingPositionMap()[reportSnapshotKey(view)] ?? null;
}

export function captureReadingAnchor(scroller: HTMLElement | null): ReadingAnchor | null {
  try {
    if (!scroller || scroller.scrollTop <= 2) return null;
    const headings = scroller.querySelectorAll<HTMLElement>(
      '.paper-report-article h2, .paper-report-article h3',
    );
    if (!headings.length) {
      const maximum = scroller.scrollHeight - scroller.clientHeight;
      return maximum > 0 ? { frac: scroller.scrollTop / maximum } : null;
    }
    const scrollerTop = scroller.getBoundingClientRect().top;
    let best = 0;
    let bestAbove = Number.NEGATIVE_INFINITY;
    headings.forEach((heading, index) => {
      const relative = heading.getBoundingClientRect().top - scrollerTop;
      if (relative <= 1 && relative > bestAbove) {
        bestAbove = relative;
        best = index;
      }
    });
    const offset = headings[best].getBoundingClientRect().top - scrollerTop;
    return { index: best, offset };
  } catch (error: unknown) {
    console.debug('[Paper] captureReadingAnchor failed:', error);
    return null;
  }
}

export function restoreReadingAnchor(
  scroller: HTMLElement | null,
  article: HTMLElement | null,
  anchorValue: unknown,
): void {
  const anchor = normalizeReadingAnchor(anchorValue);
  if (!scroller || !article || !anchor) return;
  try {
    if (anchor.frac != null) {
      const maximum = scroller.scrollHeight - scroller.clientHeight;
      scroller.scrollTop = Math.max(0, Math.round(anchor.frac * maximum));
      return;
    }
    const headings = article.querySelectorAll<HTMLElement>('h2, h3');
    if (!headings.length || anchor.index == null) return;
    const index = Math.min(anchor.index, headings.length - 1);
    const scrollerTop = scroller.getBoundingClientRect().top;
    const headingTop = headings[index].getBoundingClientRect().top
      - scrollerTop + scroller.scrollTop;
    scroller.scrollTop = Math.max(0, Math.round(headingTop - (anchor.offset || 0)));
  } catch (error: unknown) {
    console.debug('[Paper] restoreReadingAnchor failed:', error);
  }
}
