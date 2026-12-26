/** Paper-mode adapter for the shared instantiated PDF reader.
 * Owns existing Paper actions/metadata only; rendering and cancellation live in
 * pdf-reader.ts. The private registry is the retained UI compatibility boundary.
 */
import { readBrowserStorage } from '../../core/browser-storage';
import { featureRegistry } from '../../feature-registry';
import { t } from '../../i18n';
import { ensurePdfJs } from './pdf-loader';
import { createPdfReader, type PdfReader, type PdfDocument } from './pdf-reader';
import type { OutlineItem, SearchResult } from './pdf-reader-content';
export { ensurePdfJs } from './pdf-loader';

interface PaperEntry { pageCount?: number; [key: string]: unknown }
interface PaperPorts {
  Api?: { paper?: { pdfArrayBuffer(url: string, options: { timeout: number; signal?: AbortSignal }): Promise<ArrayBuffer | Uint8Array> } };
  apiUrl?: (url: string) => string;
  debugLog?: (message: string, level?: string) => void;
  _paperPdfDoc?: PdfDocument | null;
  _paperScale?: number;
  _paperTotalPages?: number;
  _paperCurrentPage?: number;
  _paperZoomDebounce?: number | null;
  _getActivePaperEntry?: () => PaperEntry | null;
  _persistPaperEntry?: (entry: PaperEntry) => void;
  _renderPaperLibrary?: () => void;
  _updatePaperTitles?: () => void;
  _setPaperMobileView?: (view: string) => void;
}
const ports = (): PaperPorts => featureRegistry as unknown as PaperPorts;
let reader: PdfReader | null = null;
let currentUrl = '';
let sourceGeneration = 0;

export interface PaperSourceSearch extends SearchResult {
  status: 'ready' | 'unavailable' | 'stale';
  sourceId: string;
  generation: number;
}

export interface LoadPaperPdfOptions {
  initialPage?: number | null;
}

const clampScale = (value: number): number => Math.max(0.25, Math.min(4, value));

function ensurePageNavControls(): {
  prevBtn: HTMLButtonElement;
  input: HTMLInputElement;
  totalEl: HTMLSpanElement;
  nextBtn: HTMLButtonElement;
} | null {
  const toolbar = document.querySelector<HTMLElement>('#paperModeContainer .paper-pdf-toolbar');
  if (!toolbar) return null;
  let nav = toolbar.querySelector<HTMLElement>('.paper-pdf-page-nav');
  if (!nav) {
    nav = document.createElement('div');
    nav.className = 'paper-pdf-page-nav';

    const prevBtn = document.createElement('button');
    prevBtn.type = 'button';
    prevBtn.className = 'paper-toolbar-btn icon-box';
    prevBtn.dataset.paperPageAction = 'prev';
    prevBtn.title = t('paper.pdfNav.prevPage');
    prevBtn.setAttribute('aria-label', t('paper.pdfNav.prevPage'));
    prevBtn.textContent = '‹';
    prevBtn.addEventListener('click', () => {
      if (reader) goToPaperPage(reader.state.page - 1);
    });

    const input = document.createElement('input');
    input.type = 'text';
    input.inputMode = 'numeric';
    input.className = 'paper-pdf-page-input';
    input.value = '1';
    input.title = t('paper.pdfNav.pageInput');
    input.setAttribute('aria-label', t('paper.pdfNav.pageInput'));
    const commit = () => {
      const parsed = Number.parseInt(input.value, 10);
      if (Number.isFinite(parsed) && parsed >= 1) goToPaperPage(parsed);
      syncPageNavUI();
    };
    input.addEventListener('change', commit);
    input.addEventListener('keydown', event => {
      if (event.key === 'Enter') {
        event.preventDefault();
        commit();
        input.blur();
      }
    });

    const totalEl = document.createElement('span');
    totalEl.className = 'paper-pdf-page-total';
    totalEl.textContent = '/ 0';

    const nextBtn = document.createElement('button');
    nextBtn.type = 'button';
    nextBtn.className = 'paper-toolbar-btn icon-box';
    nextBtn.dataset.paperPageAction = 'next';
    nextBtn.title = t('paper.pdfNav.nextPage');
    nextBtn.setAttribute('aria-label', t('paper.pdfNav.nextPage'));
    nextBtn.textContent = '›';
    nextBtn.addEventListener('click', () => {
      if (reader) goToPaperPage(reader.state.page + 1);
    });

    nav.append(prevBtn, input, totalEl, nextBtn);
    toolbar.prepend(nav);
  }
  const prevBtn = nav.querySelector<HTMLButtonElement>('[data-paper-page-action="prev"]');
  const input = nav.querySelector<HTMLInputElement>('.paper-pdf-page-input');
  const totalEl = nav.querySelector<HTMLSpanElement>('.paper-pdf-page-total');
  const nextBtn = nav.querySelector<HTMLButtonElement>('[data-paper-page-action="next"]');
  if (!prevBtn || !input || !totalEl || !nextBtn) return null;
  return { prevBtn, input, totalEl, nextBtn };
}

export function syncPageNavUI(): void {
  const controls = ensurePageNavControls();
  if (!controls) return;
  const pages = reader?.state.pages ?? ports()._paperTotalPages ?? 0;
  const page = pages > 0 ? Math.max(1, Math.min(pages, reader?.state.page ?? 1)) : 0;
  controls.prevBtn.title = t('paper.pdfNav.prevPage');
  controls.prevBtn.setAttribute('aria-label', t('paper.pdfNav.prevPage'));
  controls.nextBtn.title = t('paper.pdfNav.nextPage');
  controls.nextBtn.setAttribute('aria-label', t('paper.pdfNav.nextPage'));
  controls.input.title = t('paper.pdfNav.pageInput');
  controls.input.setAttribute('aria-label', t('paper.pdfNav.pageInput'));
  if (document.activeElement !== controls.input) {
    controls.input.value = pages > 0 ? String(page) : '—';
  }
  controls.input.disabled = pages <= 0;
  controls.totalEl.textContent = pages > 0 ? `/ ${pages}` : '/ —';
  controls.prevBtn.disabled = pages <= 1 || page <= 1;
  controls.nextBtn.disabled = pages <= 1 || page >= pages;
}

/** Jump the active Paper Mode PDF viewer to an exact 1-based page number. */
export function goToPaperPage(page: number): boolean {
  if (!reader?.document || reader.state.pages <= 0) return false;
  const clamped = Math.max(1, Math.min(reader.state.pages, Math.round(page)));
  reader.goToPage(clamped);
  ports()._paperCurrentPage = clamped;
  syncPageNavUI();
  return true;
}

/** Read the PDF document's native bookmark/section outline when available. */
export async function getPaperPdfOutline(): Promise<OutlineItem[]> {
  if (!reader?.document) return [];
  try {
    return await reader.outline();
  } catch {
    return [];
  }
}

/** Jump the active Paper Mode PDF viewer to a native PDF outline destination. */
export async function goToPaperDestination(destination: string | unknown[]): Promise<void> {
  if (!reader?.document) return;
  try {
    await reader.goToDestination(destination);
    ports()._paperCurrentPage = reader.state.page;
    syncPageNavUI();
  } catch {
    // ignore invalid destination
  }
}

/** Search the displayed source, fencing results against reload and teardown. */
export async function searchPaperSource(query: string, signal: AbortSignal): Promise<PaperSourceSearch> {
  const active = reader;
  const generation = sourceGeneration;
  const sourceId = currentUrl;
  const empty = { matches: [], truncated: false, sourceId, generation };
  if (!active?.document || active.state.loading) return { ...empty, status: 'unavailable' };
  const result = await active.search(query, signal);
  if (signal.aborted || active !== reader || generation !== sourceGeneration || sourceId !== currentUrl) {
    return { ...empty, status: 'stale' };
  }
  return { ...result, sourceId, generation, status: 'ready' };
}

/** A match is navigable only while the exact searched document is displayed. */
export function openPaperSourceMatch(result: PaperSourceSearch, page: number): boolean {
  if (result.status !== 'ready' || result.generation !== sourceGeneration || result.sourceId !== currentUrl
      || !reader?.document || reader.state.loading || !result.matches.some(match => match.page === page)) return false;
  const active = reader;
  ports()._setPaperMobileView?.('pdf');
  active.goToPage(page);
  // The native verification dialog closes in this click stack. Focus after
  // that close so the reader's keyboard navigation becomes available.
  queueMicrotask(() => {
    if (reader === active && result.generation === sourceGeneration) active.container.focus({ preventScroll: true });
  });
  return true;
}

export function resolvePaperPdfUrl(url: string): string {
  if (!url) return '';
  const trimmed = url.trim();
  if (!trimmed || trimmed.startsWith('//')) return '';
  if (/^blob:/i.test(trimmed) || /^data:application\/pdf;base64,/i.test(trimmed)) return trimmed;
  if (/^https?:/i.test(trimmed)) {
    const index = trimmed.indexOf('/api/');
    if (index >= 0) {
      const canonical = trimmed.slice(index);
      return ports().apiUrl?.(canonical) ?? canonical;
    }
    return trimmed;
  }
  if (/^[a-z][a-z0-9+.-]*:/i.test(trimmed)) return '';
  const index = trimmed.indexOf('/api/');
  const canonical = index >= 0 ? trimmed.slice(index) : trimmed;
  return ports().apiUrl?.(canonical) ?? canonical;
}
export function shouldFetchPdfAsData(): boolean { return readBrowserStorage('tofu_paper_pdf_data') === '1'; }
export async function fetchPdfArrayBuffer(url: string, signal?: AbortSignal): Promise<ArrayBuffer | Uint8Array> {
  const paper = ports().Api?.paper;
  if (!paper) throw new Error('Paper PDF API unavailable');
  return paper.pdfArrayBuffer(url, { timeout: 0, signal });
}
export async function loadPaperPdf(
  inputUrl: string,
  options: LoadPaperPdfOptions = {},
): Promise<void> {
  const container = document.getElementById('paperPdfViewer');
  if (!container) return;
  const url = resolvePaperPdfUrl(inputUrl);
  const sameDocumentLoaded = Boolean(reader && reader.container === container && currentUrl === url && reader.document);
  if (sameDocumentLoaded) {
    if (options.initialPage && options.initialPage > 0) goToPaperPage(options.initialPage);
    syncPageNavUI();
    return;
  }
  if (reader && (reader.container !== container || currentUrl !== url)) destroyPaperPdfViewer();
  currentUrl = url;
  if (!reader) {
    const loading = document.createElement('div');
    loading.className = 'paper-loading';
    loading.textContent = t('common.loading');
    container.replaceChildren(loading);
    reader = createPdfReader(container, { onChange: (state) => {
      const shared = ports();
      shared._paperScale = state.scale;
      shared._paperTotalPages = state.pages;
      shared._paperCurrentPage = state.page;
      shared._paperPdfDoc = reader?.document ?? null;
      container.setAttribute('aria-busy', String(state.loading));
      syncZoomUI();
      syncPageNavUI();
    }});
  }
  const active = reader;
  sourceGeneration++;
  try {
    const initialView = options.initialPage && options.initialPage > 0
      ? { page: Math.round(options.initialPage), fraction: 0, horizontal: 0.5, scale: 1, fit: true }
      : undefined;
    const loaded = await active.load({
      id: url,
      url,
      preferBytes: shouldFetchPdfAsData(),
      loadBytes: (signal) => fetchPdfArrayBuffer(url, signal),
      ...(initialView ? { initialView } : {}),
    });
    if (!loaded || reader !== active) return;
    const shared = ports();
    shared._paperPdfDoc = active.document;
    shared._paperTotalPages = active.state.pages;
    shared._paperCurrentPage = active.state.page;
    shared._updatePaperTitles?.();
    const entry = shared._getActivePaperEntry?.();
    if (entry) { entry.pageCount = active.state.pages; shared._persistPaperEntry?.(entry); }
    shared._renderPaperLibrary?.();
    syncPageNavUI();
    if (options.initialPage && options.initialPage > 0 && active.state.page !== options.initialPage) {
      goToPaperPage(options.initialPage);
    }
    window.dispatchEvent(new CustomEvent('tofu:paper-pdf-loaded', { detail: { url, pages: active.state.pages } }));
  } catch (error) {
    if (reader !== active) return;
    ports().debugLog?.(`[Paper] PDF load failed: ${String(error)}`, 'warning');
    if (!active.document) {
      const message = document.createElement('div');
      message.className = 'paper-error';
      message.textContent = t('paper.pdfLoadFailed');
      container.replaceChildren(message);
    }
    syncPageNavUI();
  }
}
export function paperZoomIn(): void {
  const current = reader?.state.scale ?? ports()._paperScale ?? 1;
  reader?.setScale(clampScale(Math.round((current + 0.25) * 100) / 100));
}
export function paperZoomOut(): void {
  const current = reader?.state.scale ?? ports()._paperScale ?? 1;
  reader?.setScale(clampScale(Math.round((current - 0.25) * 100) / 100));
}
export function paperSetScaleFromSlider(value: string | number): void {
  const parsed = Number.parseFloat(String(value));
  if (!Number.isFinite(parsed) || parsed <= 0) {
    syncZoomUI();
    return;
  }
  reader?.setScale(clampScale(parsed / 100));
}
export function paperSetScaleFromInput(value: string): void { paperSetScaleFromSlider(value); }
export function paperFitWidth(): void { reader?.setScale('fit'); }
/** Existing wheel controls dispatch a scale change through this adapter. */
export async function renderAllPages(): Promise<false> { reader?.setScale(clampScale(ports()._paperScale ?? 1)); return false; }
export function paperViewerPadX(_container: Element): number { return 32; }
export function syncZoomUI(): void {
  const scale = reader?.state.scale ?? ports()._paperScale ?? 1;
  const percentage = Number.isFinite(scale) ? Math.round(clampScale(scale) * 100) : 100;
  const input = document.getElementById('paperZoomLevel') as HTMLInputElement | null;
  const slider = document.getElementById('paperZoomSlider') as HTMLInputElement | null;
  if (input) input.value = `${percentage}%`;
  if (slider) slider.value = String(percentage);
}
export function destroyPaperPdfViewer(): void {
  sourceGeneration++;
  reader?.container.removeAttribute('aria-busy');
  reader?.destroy();
  reader = null;
  currentUrl = '';
  const shared = ports();
  shared._paperPdfDoc = null;
  shared._paperTotalPages = 0;
  shared._paperCurrentPage = 0;
  if (shared._paperZoomDebounce != null) window.clearTimeout(shared._paperZoomDebounce);
  shared._paperZoomDebounce = null;
  syncPageNavUI();
}
export function installPaperPdfViewerGlobals(): void {
  Object.assign(featureRegistry, {
    _ensurePdfJs: ensurePdfJs, _resolvePaperPdfUrl: resolvePaperPdfUrl,
    _shouldFetchPdfAsData: shouldFetchPdfAsData, _fetchPdfArrayBuffer: fetchPdfArrayBuffer,
    _loadPaperPdf: loadPaperPdf, _goToPaperPage: goToPaperPage, _renderAllPages: renderAllPages,
    paperZoomIn, paperZoomOut, paperSetScaleFromSlider, paperSetScaleFromInput, paperFitWidth,
    _paperViewerPadX: paperViewerPadX, _syncZoomUI: syncZoomUI, _updateZoomLabel: syncZoomUI,
    _syncPageNavUI: syncPageNavUI, _destroyPaperPdfViewer: destroyPaperPdfViewer,
  });
}
installPaperPdfViewerGlobals();
