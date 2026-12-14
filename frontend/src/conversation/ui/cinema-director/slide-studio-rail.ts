/** Left filmstrip rail for Slide Deck Studio:
 * - Miniature scaled sandboxed slide canvas previews (real HTML+SVG slides, lazy loaded)
 * - Page management toolbar (+ Add, Duplicate, Delete)
 * - HTML5 drag-and-drop & accessible up/down page reordering
 */
import { escapeHtml } from "../../../html-safety";
import { t } from "../../../i18n";
import type { DeckManifest, SlideStudioApi } from "./studio-types";

export interface RailRenderArgs {
  railEl: HTMLElement;
  manifest: DeckManifest;
  currentPage: number;
  convId: string;
  deckPath: string;
  iframeRev: number;
  pageRevFor?: (pageNum: number) => number;
  busy: boolean;
  api: SlideStudioApi;
  onMovePage(fromPage: number, toPage: number): void;
}

export function renderSlideRail(args: RailRenderArgs): void {
  const { railEl, manifest, currentPage, convId, deckPath, iframeRev, pageRevFor, busy, api } = args;
  const pages = manifest.pages || [];
  const editable = manifest.editable === true;
  const deckW = Math.max(320, Number(manifest.width || 1280));
  const deckH = Math.max(240, Number(manifest.height || 720));
  const thumbW = 196;
  const scale = thumbW / deckW;
  const thumbH = Math.round(deckH * scale);

  const pageToolbar = editable
    ? `<div class="slide-studio-rail-toolbar">`
      + `<button type="button" class="cinema-btn cinema-btn-secondary slide-rail-btn" data-studio-action="add-page"${busy ? " disabled" : ""}>${escapeHtml(t("slideStudio.addPage"))}</button>`
      + `<button type="button" class="cinema-btn cinema-btn-secondary slide-rail-btn" data-studio-action="duplicate-page"${busy ? " disabled" : ""}>${escapeHtml(t("slideStudio.duplicatePage"))}</button>`
      + `<button type="button" class="cinema-btn cinema-btn-secondary slide-rail-btn" data-studio-action="delete-page"${busy || pages.length <= 1 ? " disabled" : ""}>${escapeHtml(t("slideStudio.deletePage"))}</button>`
      + `</div>`
    : "";

  const listHtml = pages
    .map((pg, idx) => {
      const pNum = pg.page || idx + 1;
      const pRev = pageRevFor ? pageRevFor(pNum) : iframeRev;
      const isCur = pNum === currentPage;
      const hasNotes = Boolean((pg.notes || "").trim());
      const thumbUrl = api.cinemaSlidesPageHtmlUrl
        ? api.cinemaSlidesPageHtmlUrl(convId, deckPath, pNum, pRev)
        : "";
      const previewFrame = thumbUrl
        ? `<div class="slide-studio-thumb-preview" style="width:${thumbW}px;height:${thumbH}px">`
          + `<iframe class="slide-studio-thumb-iframe" sandbox="allow-same-origin" loading="lazy" tabindex="-1"`
          + ` aria-hidden="true" data-thumb-rev="${pRev}" src="${escapeHtml(thumbUrl)}"`
          + ` style="width:${deckW}px;height:${deckH}px;transform:scale(${scale.toFixed(4)})"></iframe>`
          + `</div>`
        : "";
      const reorderControls = editable && pages.length > 1
        ? `<span class="slide-studio-thumb-reorder">`
          + `<button type="button" class="slide-reorder-btn" data-studio-action="move-page-up" data-page="${pNum}"${pNum <= 1 || busy ? " disabled" : ""} aria-label="Move slide ${pNum} up">↑</button>`
          + `<button type="button" class="slide-reorder-btn" data-studio-action="move-page-down" data-page="${pNum}"${pNum >= pages.length || busy ? " disabled" : ""} aria-label="Move slide ${pNum} down">↓</button>`
          + `</span>`
        : "";
      const meta = [pg.layout || "", hasNotes ? t("slideStudio.notesBadge") : ""]
        .filter(Boolean)
        .join(" · ");
      return `<div class="slide-studio-thumb-wrap${isCur ? " active" : ""}"`
        + ` data-thumb-page="${pNum}"${editable ? ` draggable="true"` : ""}>`
        + `<button type="button" class="slide-studio-thumb${isCur ? " active" : ""}"`
        + ` data-studio-action="select-page" data-page="${pNum}">`
        + previewFrame
        + `<span class="slide-studio-thumb-foot">`
        + `<span class="slide-studio-thumb-num">${pNum}</span>`
        + `<span class="slide-studio-thumb-body">`
        + `<span class="slide-studio-thumb-title">${escapeHtml(pg.title || t("slideStudio.pageNum", { page: String(pNum) }))}</span>`
        + (meta ? `<span class="slide-studio-thumb-meta">${escapeHtml(meta)}</span>` : "")
        + `</span></span></button>`
        + reorderControls
        + `</div>`;
    })
    .join("");

  railEl.dataset.railEditable = editable ? "1" : "0";
  railEl.dataset.railDeckDim = `${deckW}x${deckH}`;
  railEl.innerHTML =
    pageToolbar
    + `<div class="slide-studio-rail-list">${listHtml || `<div class="cinema-drawer-empty">${escapeHtml(t("slideStudio.noElements"))}</div>`}</div>`;

  if (editable) {
    let draggingFrom = 0;
    railEl.querySelectorAll<HTMLElement>("[data-thumb-page]").forEach((card) => {
      card.addEventListener("dragstart", (ev) => {
        draggingFrom = Number(card.dataset.thumbPage || "0");
        card.classList.add("dragging");
        ev.dataTransfer?.setData("text/plain", String(draggingFrom));
      });
      card.addEventListener("dragend", () => {
        draggingFrom = 0;
        railEl.querySelectorAll(".drag-over, .dragging").forEach((n) => {
          n.classList.remove("drag-over", "dragging");
        });
      });
      card.addEventListener("dragover", (ev) => {
        if (!draggingFrom) return;
        ev.preventDefault();
        card.classList.add("drag-over");
      });
      card.addEventListener("dragleave", () => {
        card.classList.remove("drag-over");
      });
      card.addEventListener("drop", (ev) => {
        ev.preventDefault();
        card.classList.remove("drag-over");
        const toPage = Number(card.dataset.thumbPage || "0");
        const fromPage = draggingFrom || Number(ev.dataTransfer?.getData("text/plain") || "0");
        if (fromPage >= 1 && toPage >= 1 && fromPage !== toPage) {
          args.onMovePage(fromPage, toPage);
        }
      });
    });
  }
}

/** Update rail buttons, selection, card text, and ONLY modified slide iframes in-place.
 * Returns false if deck structure changed and a full renderSlideRail() rebuild is needed. */
export function syncSlideRailInPlace(args: RailRenderArgs): boolean {
  const { railEl, manifest, currentPage, convId, deckPath, iframeRev, pageRevFor, busy, api } = args;
  const pages = manifest.pages || [];
  if (!pages.length) return false;
  const editable = manifest.editable === true;
  const deckW = Math.max(320, Number(manifest.width || 1280));
  const deckH = Math.max(240, Number(manifest.height || 720));
  if (railEl.dataset.railEditable !== (editable ? "1" : "0")) return false;
  if (railEl.dataset.railDeckDim !== `${deckW}x${deckH}`) return false;

  const wraps = railEl.querySelectorAll<HTMLElement>("[data-thumb-page]");
  if (wraps.length !== pages.length) return false;
  const expectReorder = editable && pages.length > 1;
  if (Boolean(wraps[0]?.querySelector(".slide-studio-thumb-reorder")) !== expectReorder) return false;
  for (let idx = 0; idx < pages.length; idx += 1) {
    const pNum = pages[idx].page || idx + 1;
    if (Number(wraps[idx].dataset.thumbPage || "0") !== pNum) return false;
  }

  // Toggle toolbar button disabled states in-place.
  const addBtn = railEl.querySelector<HTMLButtonElement>('[data-studio-action="add-page"]');
  if (addBtn) addBtn.disabled = busy;
  const dupBtn = railEl.querySelector<HTMLButtonElement>('[data-studio-action="duplicate-page"]');
  if (dupBtn) dupBtn.disabled = busy;
  const delBtn = railEl.querySelector<HTMLButtonElement>('[data-studio-action="delete-page"]');
  if (delBtn) delBtn.disabled = busy || pages.length <= 1;

  for (let idx = 0; idx < pages.length; idx += 1) {
    const pg = pages[idx];
    const wrap = wraps[idx];
    const pNum = pg.page || idx + 1;
    const pRev = pageRevFor ? pageRevFor(pNum) : iframeRev;
    const isCur = pNum === currentPage;

    wrap.classList.toggle("active", isCur);
    wrap.querySelector(".slide-studio-thumb")?.classList.toggle("active", isCur);

    const upBtn = wrap.querySelector<HTMLButtonElement>('[data-studio-action="move-page-up"]');
    if (upBtn) upBtn.disabled = pNum <= 1 || busy;
    const downBtn = wrap.querySelector<HTMLButtonElement>('[data-studio-action="move-page-down"]');
    if (downBtn) downBtn.disabled = pNum >= pages.length || busy;

    const titleEl = wrap.querySelector<HTMLElement>(".slide-studio-thumb-title");
    const nextTitle = pg.title || t("slideStudio.pageNum", { page: String(pNum) });
    if (titleEl && titleEl.textContent !== nextTitle) titleEl.textContent = nextTitle;

    const hasNotes = Boolean((pg.notes || "").trim());
    const meta = [pg.layout || "", hasNotes ? t("slideStudio.notesBadge") : ""].filter(Boolean).join(" · ");
    const bodyEl = wrap.querySelector<HTMLElement>(".slide-studio-thumb-body");
    let metaEl = wrap.querySelector<HTMLElement>(".slide-studio-thumb-meta");
    if (meta) {
      if (!metaEl && bodyEl) {
        metaEl = wrap.ownerDocument.createElement("span");
        metaEl.className = "slide-studio-thumb-meta";
        bodyEl.appendChild(metaEl);
      }
      if (metaEl && metaEl.textContent !== meta) metaEl.textContent = meta;
    } else if (metaEl) {
      metaEl.remove();
    }

    const iframe = wrap.querySelector<HTMLIFrameElement>(".slide-studio-thumb-iframe");
    if (iframe && api.cinemaSlidesPageHtmlUrl) {
      const revStr = String(pRev);
      if (iframe.dataset.thumbRev !== revStr) {
        iframe.dataset.thumbRev = revStr;
        iframe.src = api.cinemaSlidesPageHtmlUrl(convId, deckPath, pNum, pRev);
      }
    }
  }
  return true;
}

/** Update ONLY active selection classes on existing rail thumbnails (zero iframe reload / zero flicker). */
export function syncSlideRailSelection(railEl: HTMLElement, currentPage: number): void {
  railEl.querySelectorAll<HTMLElement>("[data-thumb-page]").forEach((wrap) => {
    const isCur = Number(wrap.dataset.thumbPage || "0") === currentPage;
    wrap.classList.toggle("active", isCur);
    wrap.querySelector(".slide-studio-thumb")?.classList.toggle("active", isCur);
  });
}
