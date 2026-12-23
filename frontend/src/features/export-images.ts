/** Lazy phone-screen (9:16, 1080x1920) PNG exporter for assistant Turns.
 * Entry points: exportMessage, exportMessageWithPreview.
 * Loaded on first export click so the startup bundle does not pay for export UI.
 */
import { errorMessage } from '../api/errors';
import { loadHtml2Canvas } from '../vendor-runtime';

export interface ExportImagesPorts {
  getActiveConv(): { id: string } | null | undefined;
  getTurn(convId: string, turnId: string): { actor?: string } | null | undefined;
  icon(name: string, size: number): string;
  showToast(iconOrMessage: string, title?: string, detail?: string): void;
}

type Html2CanvasFn = Awaited<ReturnType<typeof loadHtml2Canvas>>;
let html2canvasFn: Html2CanvasFn | null = null;
let html2canvasReady: Promise<void> | null = null;

function ensureHtml2Canvas(): Promise<void> {
  if (html2canvasFn) return Promise.resolve();
  if (html2canvasReady) return html2canvasReady;
  html2canvasReady = loadHtml2Canvas().then((mod) => { html2canvasFn = mod; }).catch((err) => {
    html2canvasReady = null;
    throw err;
  });
  return html2canvasReady;
}

const PAGE_W = 1080;
const PAGE_H = 1920;
const PAD_X = 72;
const PAD_TOP = 100;
const PAD_BOT = 120;
const CONTENT_W = PAGE_W - PAD_X * 2;
const CONTENT_H = PAGE_H - PAD_TOP - PAD_BOT;
const SCALE = 2;
/** Pause between automatic downloads of multi-page exports: browsers pace
 * consecutive programmatic downloads, and back-to-back clicks get dropped
 * or permission-prompted. Named for that external constraint. */
const DOWNLOAD_PACING_MS = 300;

/** Resolve after the next two animation frames: the cloned export subtree
 * has been laid out and painted, so html2canvas reads settled boxes
 * instead of guessing with a fixed sleep. */
function afterNextPaint(): Promise<void> {
  return new Promise((resolve) => {
    requestAnimationFrame(() => requestAnimationFrame(() => resolve()));
  });
}

const THEME = {
  bg: '#0a0a0c',
  text: '#e8e8ed',
  textTer: '#6a6a7a',
  accent: '#6e56cf',
} as const;

let toastCounter = 0;
let previewModalEscHandler: ((e: KeyboardEvent) => void) | null = null;

function createOffscreenContainer(): { container: HTMLDivElement; contentDiv: HTMLDivElement } {
  const container = document.createElement('div');
  container.id = 'export-offscreen';
  container.style.cssText = `
    position: fixed; left: -9999px; top: 0; z-index: -1;
    width: ${CONTENT_W}px; overflow: hidden;
    background: ${THEME.bg}; color: ${THEME.text};
    font-family: 'Plus Jakarta Sans', -apple-system, sans-serif;
  `;
  const contentDiv = document.createElement('div');
  contentDiv.className = 'md-content export-md-content';
  contentDiv.style.cssText = `
    width: ${CONTENT_W}px;
    font-size: 17px;
    line-height: 1.8;
    color: ${THEME.text};
    overflow: visible;
  `;
  container.appendChild(contentDiv);
  return { container, contentDiv };
}

function findBreakPoint(contentDiv: HTMLElement, startY: number, targetY: number): number {
  const allElements = contentDiv.querySelectorAll(
    'p, h1, h2, h3, h4, li, pre, blockquote, table, hr, .code-header, .katex-display, br',
  );
  const containerTop = contentDiv.getBoundingClientRect().top;
  let lastGoodBreak = startY + CONTENT_H * 0.3;
  for (const el of allElements) {
    const rect = el.getBoundingClientRect();
    const elBottom = rect.bottom - containerTop;
    const elTop = rect.top - containerTop;
    if (elBottom > startY && elBottom <= targetY && elBottom > lastGoodBreak) {
      lastGoodBreak = elBottom;
    }
    if (elTop > startY + CONTENT_H * 0.3 && elTop <= targetY && elBottom > targetY) {
      if (elTop > startY + CONTENT_H * 0.2) return elTop;
    }
  }
  return lastGoodBreak > startY ? lastGoodBreak : targetY;
}

function splitIntoPages(contentDiv: HTMLElement): Array<{ startY: number; endY: number }> {
  const totalHeight = contentDiv.scrollHeight;
  if (totalHeight <= CONTENT_H) return [{ startY: 0, endY: totalHeight }];
  const pages: Array<{ startY: number; endY: number }> = [];
  let currentY = 0;
  while (currentY < totalHeight) {
    const endY = currentY + CONTENT_H;
    if (endY >= totalHeight) {
      pages.push({ startY: currentY, endY: totalHeight });
      break;
    }
    const breakY = findBreakPoint(contentDiv, currentY, endY);
    pages.push({ startY: currentY, endY: breakY });
    currentY = breakY;
  }
  return pages;
}

async function renderPage(
  contentDiv: HTMLElement,
  pageRange: { startY: number; endY: number },
  pageIdx: number,
  totalPages: number,
): Promise<HTMLCanvasElement> {
  const { startY } = pageRange;
  const pageDiv = document.createElement('div');
  pageDiv.style.cssText = `
    width: ${PAGE_W}px; height: ${PAGE_H}px; background: ${THEME.bg};
    position: fixed; left: -9999px; top: 0; z-index: -1; overflow: hidden;
  `;

  const headerBar = document.createElement('div');
  headerBar.style.cssText = `
    position: absolute; top: 0; left: 0; right: 0; height: 4px;
    background: linear-gradient(90deg, ${THEME.accent}, #a78bfa, #6e56cf);
  `;
  pageDiv.appendChild(headerBar);

  if (totalPages > 1) {
    const pageLabel = document.createElement('div');
    pageLabel.style.cssText = `
      position: absolute; top: 24px; right: ${PAD_X}px;
      font-size: 13px; color: ${THEME.textTer};
      font-family: 'JetBrains Mono', monospace; letter-spacing: 0.05em;
    `;
    pageLabel.textContent = `${pageIdx + 1} / ${totalPages}`;
    pageDiv.appendChild(pageLabel);
  }

  const brand = document.createElement('div');
  brand.style.cssText = `
    position: absolute; top: 22px; left: ${PAD_X}px;
    font-size: 14px; font-weight: 700; letter-spacing: -0.02em;
    background: linear-gradient(135deg, ${THEME.accent}, #a78bfa);
    -webkit-background-clip: text; -webkit-text-fill-color: transparent;
    font-family: 'Plus Jakarta Sans', -apple-system, sans-serif;
  `;
  brand.textContent = '✦ Claude';
  pageDiv.appendChild(brand);

  const viewport = document.createElement('div');
  viewport.style.cssText = `
    position: absolute; left: ${PAD_X}px; top: ${PAD_TOP}px;
    width: ${CONTENT_W}px; height: ${CONTENT_H}px; overflow: hidden;
  `;

  const contentClone = contentDiv.cloneNode(true) as HTMLElement;
  contentClone.style.cssText = `
    position: absolute; top: ${-startY}px; left: 0; width: ${CONTENT_W}px;
    font-size: 17px; line-height: 1.8; color: ${THEME.text};
  `;
  viewport.appendChild(contentClone);
  pageDiv.appendChild(viewport);

  const footer = document.createElement('div');
  footer.style.cssText = `
    position: absolute; bottom: 32px; left: 0; right: 0; text-align: center;
    font-size: 11px; color: ${THEME.textTer};
    font-family: 'JetBrains Mono', monospace; opacity: 0.5;
  `;
  footer.textContent = 'Generated by Tofu';
  pageDiv.appendChild(footer);

  const footerBar = document.createElement('div');
  footerBar.style.cssText = `
    position: absolute; bottom: 0; left: 0; right: 0; height: 3px;
    background: linear-gradient(90deg, #a78bfa, ${THEME.accent}); opacity: 0.5;
  `;
  pageDiv.appendChild(footerBar);

  document.body.appendChild(pageDiv);
  try {
    await ensureHtml2Canvas();
    return await html2canvasFn!(pageDiv, {
      width: PAGE_W,
      height: PAGE_H,
      scale: SCALE,
      backgroundColor: THEME.bg,
      useCORS: true,
      logging: false,
    });
  } finally {
    pageDiv.remove();
  }
}

function canvasToBlob(canvas: HTMLCanvasElement): Promise<Blob | null> {
  return new Promise(resolve => canvas.toBlob(blob => resolve(blob), 'image/png'));
}

function canvasToBlobSync(canvas: HTMLCanvasElement): Blob | null {
  try {
    const dataUrl = canvas.toDataURL('image/png');
    const parts = dataUrl.split(',');
    const mimeMatch = parts[0].match(/:(.*?);/);
    const mime = mimeMatch ? mimeMatch[1] : 'image/png';
    const bstr = atob(parts[1]);
    const u8 = new Uint8Array(bstr.length);
    for (let i = 0; i < bstr.length; i++) u8[i] = bstr.charCodeAt(i);
    return new Blob([u8], { type: mime });
  } catch {
    return null;
  }
}

function downloadBlob(blob: Blob | null, filename: string): void {
  if (!blob) return;
  const url = URL.createObjectURL(blob);
  const a = document.createElement('a');
  a.href = url;
  a.download = filename;
  a.style.display = 'none';
  document.body.appendChild(a);
  a.click();
  setTimeout(() => {
    a.remove();
    URL.revokeObjectURL(url);
  }, 100);
}

async function downloadImages(canvases: HTMLCanvasElement[]): Promise<void> {
  const timestamp = new Date().toISOString().slice(0, 19).replace(/[T:]/g, '-');
  const prefix = `chat-export-${timestamp}`;
  if (canvases.length === 1) {
    downloadBlob(await canvasToBlob(canvases[0]), `${prefix}.png`);
    return;
  }
  for (let i = 0; i < canvases.length; i++) {
    downloadBlob(await canvasToBlob(canvases[i]), `${prefix}-${String(i + 1).padStart(2, '0')}.png`);
    if (i < canvases.length - 1) await new Promise(r => setTimeout(r, DOWNLOAD_PACING_MS));
  }
}

function showProgress(ports: ExportImagesPorts, text: string, pct: number): string {
  const id = `export-progress-${++toastCounter}`;
  const el = document.createElement('div');
  el.id = id;
  el.className = 'export-progress-toast';
  el.innerHTML = `
    <div class="export-progress-icon">${ports.icon('image', 18)}</div>
    <div class="export-progress-body">
      <div class="export-progress-text">${text}</div>
      <div class="export-progress-bar-wrap">
        <div class="export-progress-bar-fill" style="width:${Math.max(pct, 0)}%"></div>
      </div>
    </div>
  `;
  const container = document.getElementById('toastContainer');
  if (container) container.appendChild(el);
  return id;
}

function updateProgress(id: string, text: string, pct: number): void {
  const el = document.getElementById(id);
  if (!el) return;
  const textEl = el.querySelector('.export-progress-text');
  const barEl = el.querySelector<HTMLElement>('.export-progress-bar-fill');
  if (textEl) textEl.textContent = text;
  if (barEl) barEl.style.width = `${Math.max(pct, 0)}%`;
  if (pct >= 100 || pct < 0) el.classList.add(pct >= 100 ? 'done' : 'error');
}

function removeProgress(id: string): void {
  const el = document.getElementById(id);
  if (!el) return;
  el.style.opacity = '0';
  el.style.transform = 'translateX(100%)';
  setTimeout(() => el.remove(), 300);
}

function showPreviewModal(ports: ExportImagesPorts, canvases: HTMLCanvasElement[]): void {
  const existing = document.getElementById('export-preview-modal');
  if (existing) {
    existing.querySelectorAll<HTMLImageElement>('img[src^="blob:"]').forEach(img => URL.revokeObjectURL(img.src));
    existing.remove();
  }
  if (previewModalEscHandler) {
    document.removeEventListener('keydown', previewModalEscHandler);
    previewModalEscHandler = null;
  }

  const overlay = document.createElement('div');
  overlay.id = 'export-preview-modal';
  overlay.className = 'export-preview-overlay';
  const blobUrls: string[] = [];

  const escHandler = (e: KeyboardEvent) => {
    if (e.key === 'Escape') cleanup();
  };
  function cleanup(): void {
    blobUrls.forEach(u => URL.revokeObjectURL(u));
    blobUrls.length = 0;
    overlay.remove();
    document.removeEventListener('keydown', escHandler);
    if (previewModalEscHandler === escHandler) previewModalEscHandler = null;
  }

  overlay.onclick = (e) => { if (e.target === overlay) cleanup(); };

  const toolbar = document.createElement('div');
  toolbar.className = 'epv-toolbar';
  toolbar.innerHTML = `
    <span style="font-size:15px;display:flex;align-items:center;gap:6px">
      ${ports.icon('image', 16)} <strong>Export Preview</strong>
      <span style="opacity:0.6;font-weight:400">${canvases.length} page${canvases.length > 1 ? 's' : ''}</span>
    </span>
    <button class="primary" id="exportDownloadAll">
      <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" style="vertical-align:-2px">
        <path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/>
        <polyline points="7 10 12 15 17 10"/>
        <line x1="12" y1="15" x2="12" y2="3"/>
      </svg>
      Download All
    </button>
    <button id="exportCloseBtn">✕ Close</button>
  `;
  overlay.appendChild(toolbar);

  const grid = document.createElement('div');
  grid.className = 'epv-grid';
  canvases.forEach((canvas, i) => {
    const card = document.createElement('div');
    card.className = 'epv-card';
    const img = document.createElement('img');
    const blob = canvasToBlobSync(canvas);
    if (blob) {
      const blobUrl = URL.createObjectURL(blob);
      blobUrls.push(blobUrl);
      img.src = blobUrl;
    } else {
      img.src = canvas.toDataURL('image/png');
    }
    img.alt = `Page ${i + 1}`;
    img.loading = 'lazy';
    const label = document.createElement('div');
    label.className = 'epv-label';
    label.innerHTML = `
      <span>Page ${i + 1}</span>
      <button class="epv-card-dl" data-idx="${i}" title="Download this page">
        <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
          <path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/>
          <polyline points="7 10 12 15 17 10"/>
          <line x1="12" y1="15" x2="12" y2="3"/>
        </svg>
      </button>
    `;
    card.appendChild(img);
    card.appendChild(label);
    grid.appendChild(card);
  });

  overlay.appendChild(grid);
  document.body.appendChild(overlay);

  const closeBtn = document.getElementById('exportCloseBtn');
  if (closeBtn) closeBtn.onclick = () => cleanup();
  const dlAllBtn = document.getElementById('exportDownloadAll');
  if (dlAllBtn) {
    dlAllBtn.onclick = async () => {
      try {
        await downloadImages(canvases);
        ports.showToast('✅', 'Downloaded', `${canvases.length} image(s) saved`);
      } catch (err) {
        console.error('[ExportImages] Download all failed:', err);
        ports.showToast('❌', 'Export failed', errorMessage(err, 'Download failed'));
      }
    };
  }
  grid.querySelectorAll<HTMLButtonElement>('.epv-card-dl').forEach(btn => {
    btn.onclick = async (e) => {
      e.stopPropagation();
      const i = Number.parseInt(btn.dataset.idx || '', 10);
      if (!Number.isInteger(i) || i < 0 || i >= canvases.length) return;
      try {
        const timestamp = new Date().toISOString().slice(0, 19).replace(/[T:]/g, '-');
        downloadBlob(await canvasToBlob(canvases[i]), `chat-export-${timestamp}-${String(i + 1).padStart(2, '0')}.png`);
      } catch (err) {
        console.error('[ExportImages] Page download failed:', err);
        ports.showToast('❌', 'Export failed', errorMessage(err, 'Download failed'));
      }
    };
  });

  previewModalEscHandler = escHandler;
  document.addEventListener('keydown', escHandler);
}

async function renderTurnCanvases(
  turnId: string,
  ports: ExportImagesPorts,
  initialLabel: string,
): Promise<{ canvases: HTMLCanvasElement[]; toastId: string } | null> {
  const conv = ports.getActiveConv();
  if (!conv) return null;
  const turn = ports.getTurn(conv.id, turnId);
  if (!turn || !['assistant', 'planner'].includes(String(turn.actor || ''))) return null;

  const toastId = showProgress(ports, initialLabel, 0);
  let container: HTMLDivElement | null = null;
  try {
    const msgEl = Array.from(document.querySelectorAll<HTMLElement>('[data-turn-id]'))
      .find(node => node.dataset.turnId === turnId);
    if (!msgEl) throw new Error('Message element not found');
    const mdEl = msgEl.querySelector('.md-content');
    if (!mdEl) throw new Error('No content to export');

    const offscreen = createOffscreenContainer();
    container = offscreen.container;
    document.body.appendChild(container);

    const clonedContent = mdEl.cloneNode(true) as HTMLElement;
    clonedContent.classList.remove('user-content');
    offscreen.contentDiv.appendChild(clonedContent);
    await afterNextPaint();

    const pages = splitIntoPages(offscreen.contentDiv);
    updateProgress(toastId, `Rendering ${pages.length} page(s)…`, 10);

    const canvases: HTMLCanvasElement[] = [];
    for (let i = 0; i < pages.length; i++) {
      const pct = 10 + Math.round((i / pages.length) * 80);
      updateProgress(toastId, `Rendering page ${i + 1}/${pages.length}…`, pct);
      canvases.push(await renderPage(offscreen.contentDiv, pages[i], i, pages.length));
    }
    container.remove();
    container = null;
    return { canvases, toastId };
  } catch (err) {
    if (container) container.remove();
    console.error('[ExportImages] Error:', err);
    updateProgress(toastId, `❌ Export failed: ${(err as Error)?.message || String(err)}`, -1);
    setTimeout(() => removeProgress(toastId), 4000);
    return null;
  }
}

export async function exportMessage(turnId: string, ports: ExportImagesPorts): Promise<void> {
  const rendered = await renderTurnCanvases(turnId, ports, 'Preparing export…');
  if (!rendered) return;
  const { canvases, toastId } = rendered;
  try {
    updateProgress(toastId, 'Downloading…', 95);
    await downloadImages(canvases);
    updateProgress(toastId, `✅ Exported ${canvases.length} image(s)`, 100);
    setTimeout(() => removeProgress(toastId), 2500);
  } catch (err) {
    console.error('[ExportImages] Error:', err);
    updateProgress(toastId, `❌ Export failed: ${(err as Error)?.message || String(err)}`, -1);
    setTimeout(() => removeProgress(toastId), 4000);
  }
}

export async function exportMessageWithPreview(turnId: string, ports: ExportImagesPorts): Promise<void> {
  const rendered = await renderTurnCanvases(turnId, ports, 'Preparing preview…');
  if (!rendered) return;
  const { canvases, toastId } = rendered;
  updateProgress(toastId, '✅ Preview ready', 100);
  setTimeout(() => removeProgress(toastId), 1500);
  showPreviewModal(ports, canvases);
}
