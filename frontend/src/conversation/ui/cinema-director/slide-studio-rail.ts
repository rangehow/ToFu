/** Left filmstrip rail for Slide Deck Studio:
 * - Miniature scaled sandboxed slide canvas previews (real HTML+SVG slides, lazy loaded)
 * - Page management toolbar (+ Add, Duplicate, Delete)
 * - HTML5 drag-and-drop & accessible up/down page reordering
 * - Declarative `lit-html` rendering preserving thumbnail iframe identity across updates
 */
import { html, nothing, repeat, safeLitRender } from "./lit-render";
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

const draggingState = new WeakMap<HTMLElement, { fromPage: number }>();

export function renderSlideRail(args: RailRenderArgs): void {
  const { railEl, manifest, currentPage, convId, deckPath, iframeRev, pageRevFor, busy, api } = args;
  const pages = manifest.pages || [];
  const editable = manifest.editable === true;
  const deckW = Math.max(320, Number(manifest.width || 1280));
  const deckH = Math.max(240, Number(manifest.height || 720));
  const thumbW = 196;
  const scale = thumbW / deckW;
  const thumbH = Math.round(deckH * scale);

  let drag = draggingState.get(railEl);
  if (!drag) {
    drag = { fromPage: 0 };
    draggingState.set(railEl, drag);
  }
  const dragRef = drag;

  railEl.dataset.railEditable = editable ? "1" : "0";
  railEl.dataset.railDeckDim = `${deckW}x${deckH}`;

  safeLitRender(
    html`
      ${editable
        ? html`<div class="slide-studio-rail-toolbar">
            <button type="button" class="cinema-btn cinema-btn-secondary slide-rail-btn" data-studio-action="add-page" ?disabled=${busy}>${t("slideStudio.addPage")}</button>
            <button type="button" class="cinema-btn cinema-btn-secondary slide-rail-btn" data-studio-action="duplicate-page" ?disabled=${busy}>${t("slideStudio.duplicatePage")}</button>
            <button type="button" class="cinema-btn cinema-btn-secondary slide-rail-btn" data-studio-action="delete-page" ?disabled=${busy || pages.length <= 1}>${t("slideStudio.deletePage")}</button>
          </div>`
        : nothing}
      <div class="slide-studio-rail-list">
        ${pages.length
          ? repeat(
              pages,
              (pg, idx) => pg.page || idx + 1,
              (pg, idx) => {
                const pNum = pg.page || idx + 1;
                const pRev = pageRevFor ? pageRevFor(pNum) : iframeRev;
                const isCur = pNum === currentPage;
                const hasNotes = Boolean((pg.notes || "").trim());
                const thumbUrl = api.cinemaSlidesPageHtmlUrl
                  ? api.cinemaSlidesPageHtmlUrl(convId, deckPath, pNum, pRev)
                  : "";
                const meta = [pg.layout || "", hasNotes ? t("slideStudio.notesBadge") : ""]
                  .filter(Boolean)
                  .join(" · ");
                return html`<div
                  class=${`slide-studio-thumb-wrap${isCur ? " active" : ""}`}
                  data-thumb-page=${pNum}
                  draggable=${editable ? "true" : nothing}
                  @dragstart=${editable
                    ? (ev: DragEvent) => {
                        const card = ev.currentTarget as HTMLElement;
                        dragRef.fromPage = Number(card.dataset.thumbPage || "0");
                        card.classList.add("dragging");
                        ev.dataTransfer?.setData("text/plain", String(dragRef.fromPage));
                      }
                    : nothing}
                  @dragend=${editable
                    ? () => {
                        dragRef.fromPage = 0;
                        railEl.querySelectorAll(".drag-over, .dragging").forEach((n) => {
                          n.classList.remove("drag-over", "dragging");
                        });
                      }
                    : nothing}
                  @dragover=${editable
                    ? (ev: DragEvent) => {
                        if (!dragRef.fromPage) return;
                        ev.preventDefault();
                        (ev.currentTarget as HTMLElement).classList.add("drag-over");
                      }
                    : nothing}
                  @dragleave=${editable
                    ? (ev: DragEvent) => {
                        (ev.currentTarget as HTMLElement).classList.remove("drag-over");
                      }
                    : nothing}
                  @drop=${editable
                    ? (ev: DragEvent) => {
                        ev.preventDefault();
                        const card = ev.currentTarget as HTMLElement;
                        card.classList.remove("drag-over");
                        const toPage = Number(card.dataset.thumbPage || "0");
                        const fromPage = dragRef.fromPage || Number(ev.dataTransfer?.getData("text/plain") || "0");
                        if (fromPage >= 1 && toPage >= 1 && fromPage !== toPage) {
                          args.onMovePage(fromPage, toPage);
                        }
                      }
                    : nothing}
                >
                  <button
                    type="button"
                    class=${`slide-studio-thumb${isCur ? " active" : ""}`}
                    data-studio-action="select-page"
                    data-page=${pNum}
                  >
                    ${thumbUrl
                      ? html`<div class="slide-studio-thumb-preview" style=${`width:${thumbW}px;height:${thumbH}px`}>
                          <iframe
                            class="slide-studio-thumb-iframe"
                            sandbox="allow-same-origin"
                            loading="lazy"
                            tabindex="-1"
                            aria-hidden="true"
                            data-thumb-rev=${pRev}
                            src=${thumbUrl}
                            style=${`width:${deckW}px;height:${deckH}px;transform:scale(${scale.toFixed(4)})`}
                          ></iframe>
                        </div>`
                      : nothing}
                    <span class="slide-studio-thumb-foot">
                      <span class="slide-studio-thumb-num">${pNum}</span>
                      <span class="slide-studio-thumb-body">
                        <span class="slide-studio-thumb-title">${pg.title || t("slideStudio.pageNum", { page: String(pNum) })}</span>
                        ${meta ? html`<span class="slide-studio-thumb-meta">${meta}</span>` : nothing}
                      </span>
                    </span>
                  </button>
                  ${editable && pages.length > 1
                    ? html`<span class="slide-studio-thumb-reorder">
                        <button
                          type="button"
                          class="slide-reorder-btn"
                          data-studio-action="move-page-up"
                          data-page=${pNum}
                          ?disabled=${pNum <= 1 || busy}
                          aria-label=${t("slideStudio.moveSlideUpAria", { page: pNum })}
                        >↑</button>
                        <button
                          type="button"
                          class="slide-reorder-btn"
                          data-studio-action="move-page-down"
                          data-page=${pNum}
                          ?disabled=${pNum >= pages.length || busy}
                          aria-label=${t("slideStudio.moveSlideDownAria", { page: pNum })}
                        >↓</button>
                      </span>`
                    : nothing}
                </div>`;
              },
            )
          : html`<div class="cinema-drawer-empty">${t("slideStudio.noElements")}</div>`}
      </div>
    `,
    railEl,
  );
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
