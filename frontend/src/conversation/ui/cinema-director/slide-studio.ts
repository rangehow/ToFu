/** Full-screen Interactive Slide Deck Studio modal:
 * - Flicker-free declarative `lit-html` DOM updates (builds shell ONCE on open; zero `.innerHTML` wipes)
 * - Miniature scaled slide preview rail with drag-and-drop reordering & page add/duplicate/delete
 * - Full element editing (text, native charts, native tables, shapes, images, [x,y,w,h] bounds, add/duplicate/delete)
 * - Durable Undo/Redo (Ctrl+Z / Ctrl+Shift+Z + header controls)
 * - One-click deterministic narrated MP4 export via `/api/v4/motion/cinema/slides/to-video` -> launches Video Theater
 * - Cross-studio handoff to Media Studio for refining slide images
 * - 100% 7-locale i18n and semantic CSS tokens (zero hardcoded hex)
 */
import { html, nothing, repeat, safeLitRender, type TemplateResult } from "./lit-render";
import { submitTurnIntent, type TypedTurnIntent } from "../../application/turn-intent";
import { featureRegistry } from "../../../feature-registry";
import { t } from "../../../i18n";
import { createSlideEditorDialog } from "../../../ui/slide-editor-shell";
import {
  collectInspectorOps,
  editableElements,
  renderSlideInspectorPanel,
  renderThemeSwatchDotsTemplate,
} from "./slide-studio-inspector";
import { renderSlideRail, syncSlideRailInPlace, syncSlideRailSelection } from "./slide-studio-rail";
import {
  baseName,
  resolveAccentTokenColor,
  unwrap,
  type DeckManifest,
  type SlidePageManifest,
  type SlideStudioApi,
} from "./studio-types";

export type { SlideStudioApi };

export interface SlideStudioOptions {
  doc: Document;
  convId: string;
  deckPath: string;
  initialPage?: number;
  api: SlideStudioApi;
  submitIntent?(intent: TypedTurnIntent): void | Promise<unknown>;
  sendPrompt?(text: string): void;
  showToast?(message: string, type?: string): void;
  onDeckMutated?(): void;
  onOpenVideo?(videoPath: string, vttPath?: string, caption?: string): void;
  onRefineImageInMediaStudio?(payload: { assetUrl: string; name?: string; prompt?: string }): void;
}

const MODAL_ID = "cinemaSlideStudioModal";

export function closeSlideStudio(doc: Document): void {
  const existing = doc.getElementById(MODAL_ID);
  if (existing) {
    const cleanup = (existing as HTMLElement & { __slideStudioCleanup?: () => void }).__slideStudioCleanup;
    cleanup?.();
    existing.remove();
  }
}

export async function openSlideStudio(opts: SlideStudioOptions): Promise<void> {
  const { doc, convId, deckPath, api } = opts;
  if (!doc || !convId || !deckPath || !api.cinemaSlidesManifest || !api.cinemaSlidesPageHtmlUrl) {
    opts.showToast?.(t("slideStudio.unsupported"), "warning");
    return;
  }

  closeSlideStudio(doc);

  let manifest: DeckManifest | null = null;
  let currentPage = Math.max(1, Number(opts.initialPage || 1));
  let selectedElementId = "";
  let revCounter = 1;
  let iframeRev = 1;
  const pageRevs = new Map<number, number>();
  let busy = false;
  let mounted = false;
  let lastStageKey = "";
  let lastRailKey = "";
  let draftTableRows: string[][] | null = null;

  function pageRevFor(pageNum: number): number {
    return pageRevs.get(pageNum) ?? iframeRev;
  }

  const dialogHandle = createSlideEditorDialog({
    doc,
    id: MODAL_ID,
    className: "slide-studio-modal",
    ariaLabel: t("slideStudio.modalAriaLabel", { name: baseName(deckPath) }),
    onRequestClose: () => closeSlideStudio(doc),
  });
  const modal = dialogHandle.dialog;
  safeLitRender(
    html`<div class="slide-studio-shell">
      <div class="slide-studio-loading">${t("slideStudio.loading")}</div>
    </div>`,
    modal,
  );
  dialogHandle.open();

  const AbortCtor = doc.defaultView?.AbortController ?? AbortController;
  const lifecycleAbort = new AbortCtor();
  const { signal } = lifecycleAbort;

  const onKeyDown = (ev: KeyboardEvent) => {
    const active = doc.activeElement as HTMLElement | null;
    const typing = active && (active.tagName === "TEXTAREA" || active.tagName === "INPUT" || active.tagName === "SELECT");
    if (ev.key === "Escape") {
      ev.preventDefault();
      closeSlideStudio(doc);
      return;
    }
    if ((ev.metaKey || ev.ctrlKey) && ev.key.toLowerCase() === "z" && !typing) {
      ev.preventDefault();
      if (ev.shiftKey) {
        if (manifest?.history?.can_redo) void submitPatch({ history_action: "redo" }, t("slideStudio.redone"));
      } else if (manifest?.history?.can_undo) {
        void submitPatch({ history_action: "undo" }, t("slideStudio.undone"));
      }
      return;
    }
    if (typing || !manifest) return;
    const total = manifest.pages?.length || 0;
    if (ev.key === "ArrowLeft" && currentPage > 1) {
      ev.preventDefault();
      goToPage(currentPage - 1);
    } else if (ev.key === "ArrowRight" && currentPage < total) {
      ev.preventDefault();
      goToPage(currentPage + 1);
    }
  };
  doc.addEventListener("keydown", onKeyDown, { signal });
  (modal as HTMLElement & { __slideStudioCleanup?: () => void }).__slideStudioCleanup = () => {
    lifecycleAbort.abort();
    dialogHandle.close();
  };

  function currentPageObj(): SlidePageManifest | null {
    const pages = manifest?.pages || [];
    if (!pages.length) return null;
    return pages[Math.min(Math.max(currentPage - 1, 0), pages.length - 1)] || null;
  }

  function syncIframeSelection(iframe: HTMLIFrameElement): void {
    try {
      const idoc = iframe.contentDocument;
      if (!idoc) return;
      const accent = resolveAccentTokenColor(doc);
      idoc.querySelectorAll<HTMLElement>("[data-element-id]").forEach((node) => {
        const isSel = Boolean(selectedElementId) && node.getAttribute("data-element-id") === selectedElementId;
        node.style.outline = isSel ? `3px solid ${accent}` : "";
        node.style.outlineOffset = isSel ? "2px" : "";
        node.style.cursor = "pointer";
      });
    } catch {
      // Cross-origin or sandboxed fallback: inspector select remains fully functional.
    }
  }

  function bindIframeCanvas(iframe: HTMLIFrameElement): void {
    iframe.addEventListener("load", () => {
      syncIframeSelection(iframe);
      try {
        const idoc = iframe.contentDocument;
        if (!idoc) return;
        idoc.addEventListener("click", (ev) => {
          const hit = (ev.target as HTMLElement | null)?.closest<HTMLElement>("[data-element-id]");
          if (!hit) return;
          const eid = hit.getAttribute("data-element-id") || "";
          if (!eid) return;
          selectedElementId = eid;
          draftTableRows = null;
          syncIframeSelection(iframe);
          syncInspector();
        });
      } catch {
        // Non-fatal
      }
    }, { signal });
  }

  function mountShell(): void {
    const shell = modal.querySelector<HTMLElement>(".slide-studio-shell");
    if (!shell || !manifest) return;
    const downloadUrl = api.cinemaFileUrl(convId, deckPath);
    safeLitRender(
      html`
        <div class="slide-studio-header">
          <div class="slide-studio-title-group">
            <span class="slide-studio-title" data-studio-title>${`📊 ${manifest.title || baseName(deckPath)}`}</span>
            <span class="slides-meta-pill" data-studio-page-counter>1 / 1</span>
            <span class="av-qa-pill av-qa-ok" data-studio-qa-pill>${t("slideStudio.qaPassed")}</span>
          </div>
          <div class="slide-studio-header-actions">
            <button type="button" class="cinema-btn cinema-btn-secondary" data-studio-action="undo" data-studio-undo disabled>${t("slideStudio.undo")}</button>
            <button type="button" class="cinema-btn cinema-btn-secondary" data-studio-action="redo" data-studio-redo disabled>${t("slideStudio.redo")}</button>
            <button type="button" class="cinema-btn cinema-btn-secondary" data-studio-action="to-narrated-video" data-studio-to-video>${t("slideStudio.toVideo")}</button>
            <button type="button" class="cinema-btn cinema-btn-secondary" data-studio-action="download-pptx" data-download-url=${downloadUrl}>${t("slideStudio.downloadPptx")}</button>
            <button type="button" class="cinema-btn cinema-btn-secondary" data-studio-action="close">${t("slideStudio.close")}</button>
          </div>
        </div>
        <div class="slide-studio-theme-bar" data-studio-theme-bar></div>
        <div class="slide-studio-main">
          <aside class="slide-studio-rail" data-studio-rail aria-label=${t("slideStudio.railAriaLabel")}></aside>
          <section class="slide-studio-stage-wrap">
            <div class="slide-studio-stage-toolbar">
              <button type="button" class="cinema-btn cinema-btn-secondary" data-studio-action="prev-page" data-studio-prev>${t("slideStudio.prevPage")}</button>
              <span class="slide-studio-page-caption" data-studio-page-caption></span>
              <button type="button" class="cinema-btn cinema-btn-secondary" data-studio-action="next-page" data-studio-next>${t("slideStudio.nextPage")}</button>
            </div>
            <div class="slide-studio-canvas-frame">
              <iframe class="slide-studio-iframe" data-studio-iframe sandbox="allow-same-origin" title=${t("slideStudio.stagePreviewTitle")}></iframe>
            </div>
          </section>
          <aside class="slide-studio-inspector" data-studio-inspector></aside>
        </div>
      `,
      shell,
    );

    const iframe = shell.querySelector<HTMLIFrameElement>("[data-studio-iframe]");
    if (iframe) bindIframeCanvas(iframe);
    mounted = true;
  }

  function syncHeader(): void {
    if (!manifest) return;
    const total = manifest.pages?.length || manifest.slide_count || 1;
    const qaOk = manifest.pptx_qa?.ok !== false;
    const titleEl = modal.querySelector<HTMLElement>("[data-studio-title]");
    if (titleEl) titleEl.textContent = `📊 ${manifest.title || baseName(deckPath)}`;
    const counterEl = modal.querySelector<HTMLElement>("[data-studio-page-counter]");
    if (counterEl) counterEl.textContent = `${currentPage} / ${total}`;
    const qaEl = modal.querySelector<HTMLElement>("[data-studio-qa-pill]");
    if (qaEl) {
      qaEl.className = `av-qa-pill ${qaOk ? "av-qa-ok" : "av-qa-warn"}`;
      qaEl.textContent = qaOk ? t("slideStudio.qaPassed") : t("slideStudio.qaWarn");
    }
    const undoBtn = modal.querySelector<HTMLButtonElement>("[data-studio-undo]");
    if (undoBtn) undoBtn.disabled = busy || !manifest.editable || manifest.history?.can_undo !== true;
    const redoBtn = modal.querySelector<HTMLButtonElement>("[data-studio-redo]");
    if (redoBtn) redoBtn.disabled = busy || !manifest.editable || manifest.history?.can_redo !== true;
    const vidBtn = modal.querySelector<HTMLButtonElement>("[data-studio-to-video]");
    if (vidBtn) vidBtn.disabled = busy;
  }

  function syncThemeBar(): void {
    const bar = modal.querySelector<HTMLElement>("[data-studio-theme-bar]");
    if (!bar || !manifest) return;
    const themes = (Array.isArray(manifest.available_themes) ? manifest.available_themes : [])
      .filter((th) => Boolean(th.id))
      .slice(0, 8);
    if (!themes.length) {
      bar.hidden = true;
      return;
    }
    bar.hidden = false;
    safeLitRender(
      html`
        <span class="slide-studio-theme-label">${t("slideStudio.themeBarLabel")}</span>
        <div class="slide-studio-theme-list">
          ${repeat(
            themes,
            (th) => String(th.id || ""),
            (th) => {
              const tid = String(th.id || "");
              const active = manifest?.theme_preset === tid;
              return html`<button
                type="button"
                class=${`slide-studio-theme-pill${active ? " active" : ""}`}
                data-studio-action="apply-theme"
                data-theme-id=${tid}
                ?disabled=${busy || !manifest?.editable}
              >${renderThemeSwatchDotsTemplate(th.colors)}<span>${th.name || th.label || tid}</span></button>`;
            },
          )}
        </div>
      `,
      bar,
    );
  }

  function syncRail(forceRebuild = false): void {
    const railEl = modal.querySelector<HTMLElement>("[data-studio-rail]");
    if (!railEl || !manifest) return;
    const pages = manifest.pages || [];
    const key = `${iframeRev}|${busy ? 1 : 0}|${pages.map((p, i) => {
      const pNum = p.page || i + 1;
      return `${pNum}@${pageRevFor(pNum)}:${p.title}:${(p.notes || "").length}`;
    }).join(",")}`;
    if (forceRebuild || key !== lastRailKey) {
      lastRailKey = key;
      const railArgs = {
        railEl,
        manifest,
        currentPage,
        convId,
        deckPath,
        iframeRev,
        pageRevFor,
        busy,
        api,
        onMovePage: (fromPage: number, toPage: number) => {
          void submitPatch(
            { page_ops: [{ op: "move_page", from_page: fromPage, to_page: toPage }] },
            t("slideStudio.saveSuccess", { page: String(toPage) }),
            toPage,
          );
        },
      };
      if (forceRebuild || !syncSlideRailInPlace(railArgs)) {
        renderSlideRail(railArgs);
      }
    } else {
      syncSlideRailSelection(railEl, currentPage);
    }
  }

  function syncStage(): void {
    if (!manifest) return;
    const total = manifest.pages?.length || manifest.slide_count || 1;
    const activePage = currentPageObj();
    const prevBtn = modal.querySelector<HTMLButtonElement>("[data-studio-prev]");
    const nextBtn = modal.querySelector<HTMLButtonElement>("[data-studio-next]");
    const capEl = modal.querySelector<HTMLElement>("[data-studio-page-caption]");
    if (prevBtn) prevBtn.disabled = currentPage <= 1;
    if (nextBtn) nextBtn.disabled = currentPage >= total;
    if (capEl) capEl.textContent = activePage?.title || t("slideStudio.pageNum", { page: String(currentPage) });

    const activeRev = pageRevFor(currentPage);
    const stageKey = `${currentPage}:${activeRev}`;
    const iframe = modal.querySelector<HTMLIFrameElement>("[data-studio-iframe]");
    if (iframe && stageKey !== lastStageKey) {
      lastStageKey = stageKey;
      iframe.title = t("slideStudio.pageNum", { page: String(currentPage) });
      iframe.src = api.cinemaSlidesPageHtmlUrl!(convId, deckPath, currentPage, activeRev);
    }
  }

  function syncInspector(): void {
    const panel = modal.querySelector<HTMLElement>("[data-studio-inspector]");
    if (!panel || !manifest) return;
    selectedElementId = renderSlideInspectorPanel({
      panel,
      manifest,
      page: currentPageObj(),
      selectedElementId,
      busy,
      draftTableRows,
      onSelectElement: (eid) => {
        selectedElementId = eid;
        draftTableRows = null;
        const iframe = modal.querySelector<HTMLIFrameElement>("[data-studio-iframe]");
        if (iframe) syncIframeSelection(iframe);
        syncInspector();
      },
    });
  }

  function syncAll(forceRail = false): void {
    if (!manifest) return;
    if (!mounted) mountShell();
    const total = manifest.pages?.length || 1;
    currentPage = Math.min(Math.max(1, currentPage), total);
    syncHeader();
    syncThemeBar();
    syncRail(forceRail);
    syncStage();
    syncInspector();
  }

  function goToPage(nextPage: number): void {
    const total = manifest?.pages?.length || 1;
    const clamped = Math.min(Math.max(1, nextPage), total);
    if (clamped === currentPage) return;
    currentPage = clamped;
    selectedElementId = "";
    draftTableRows = null;
    syncHeader();
    syncRail(false);
    syncStage();
    syncInspector();
  }

  async function submitPatch(
    payload: Record<string, unknown>,
    successMsg: string,
    nextFocusPage?: number,
  ): Promise<void> {
    if (!api.cinemaSlidesPatch || busy) return;
    busy = true;
    syncHeader();
    try {
      const resp = await api.cinemaSlidesPatch({
        conv_id: convId,
        path: deckPath,
        ...payload,
      });
      if (signal.aborted) return;
      const data = unwrap<{ manifest?: DeckManifest; receipt?: { page?: number }; ok?: boolean }>(resp);
      if (data?.manifest) {
        manifest = data.manifest;
      } else {
        const refreshed = unwrap<DeckManifest>(await api.cinemaSlidesManifest!(convId, deckPath));
        if (refreshed) manifest = refreshed;
      }
      draftTableRows = null;
      if (typeof nextFocusPage === "number" && nextFocusPage >= 1) {
        currentPage = nextFocusPage;
        selectedElementId = "";
      } else if (typeof data?.receipt?.page === "number" && data.receipt.page >= 1 && payload.page_ops) {
        currentPage = data.receipt.page;
        selectedElementId = "";
      }
      const singlePageTarget = typeof payload.page === "number"
        && payload.page >= 1
        && !payload.page_ops
        && !payload.theme_preset
        && !payload.history_action
        ? payload.page
        : null;
      if (singlePageTarget !== null) {
        pageRevs.set(singlePageTarget, ++revCounter);
      } else {
        iframeRev = ++revCounter;
        pageRevs.clear();
      }
      opts.showToast?.(successMsg, "success");
      opts.onDeckMutated?.();
    } catch (err) {
      if (signal.aborted) return;
      const msg = err instanceof Error ? err.message : String(err);
      opts.showToast?.(t("slideStudio.updateFailed", { error: msg }), "error");
    } finally {
      if (!signal.aborted) {
        busy = false;
        syncAll(Boolean(payload.page_ops));
      }
    }
  }

  async function handleExportNarratedVideo(): Promise<void> {
    if (busy) return;
    if (!api.cinemaSlidesToVideo) {
      closeSlideStudio(doc);
      const intent: TypedTurnIntent = {
        intent: "slides.to_video",
        params: { deckPath },
        displayLabel: t("slideStudio.toVideoIntent", { name: baseName(deckPath) }),
      };
      if (opts.submitIntent) {
        void Promise.resolve(opts.submitIntent(intent));
      } else {
        void submitTurnIntent(convId, intent);
      }
      return;
    }
    busy = true;
    const vidBtn = modal.querySelector<HTMLButtonElement>("[data-studio-to-video]");
    const prevText = vidBtn?.textContent || "";
    if (vidBtn) {
      vidBtn.disabled = true;
      vidBtn.textContent = t("slideStudio.renderingVideo");
    }
    try {
      const resp = await api.cinemaSlidesToVideo({
        conv_id: convId,
        path: deckPath,
        tts_backend: "auto",
        bgm_preset: "ambient_editorial",
        ken_burns: true,
        burn_subtitles: true,
        lower_third: true,
      });
      if (signal.aborted) return;
      const data = unwrap<{ mp4_path?: string; output_path?: string; subtitle_vtt_path?: string }>(resp);
      const mp4Path = data?.mp4_path || data?.output_path || "";
      opts.showToast?.(t("slideStudio.videoExported"), "success");
      opts.onDeckMutated?.();
      if (mp4Path && opts.onOpenVideo) {
        closeSlideStudio(doc);
        opts.onOpenVideo(mp4Path, data?.subtitle_vtt_path || undefined, baseName(mp4Path));
        return;
      }
    } catch (err) {
      if (signal.aborted) return;
      const msg = err instanceof Error ? err.message : String(err);
      opts.showToast?.(t("slideStudio.updateFailed", { error: msg }), "error");
    } finally {
      if (!signal.aborted) {
        busy = false;
        if (vidBtn) {
          vidBtn.disabled = false;
          vidBtn.textContent = prevText || t("slideStudio.toVideo");
        }
        syncHeader();
      }
    }
  }

  function readLiveTableRows(): string[][] {
    const tbody = modal.querySelector<HTMLTableSectionElement>("[data-studio-table-grid] tbody");
    if (!tbody) return [];
    const rows: string[][] = [];
    tbody.querySelectorAll<HTMLTableRowElement>("tr").forEach((tr) => {
      const vals: string[] = [];
      tr.querySelectorAll<HTMLInputElement>("input[data-table-r]").forEach((inp) => {
        vals.push(inp.value);
      });
      if (vals.length) rows.push(vals);
    });
    return rows;
  }

  modal.addEventListener("click", (ev) => {
    const target = (ev.target as HTMLElement | null)?.closest<HTMLElement>("[data-studio-action]");
    if (!target) return;
    const action = target.dataset.studioAction || "";
    if (action === "close") {
      ev.preventDefault();
      closeSlideStudio(doc);
      return;
    }
    if (action === "select-page") {
      ev.preventDefault();
      const p = Number(target.dataset.page || "1");
      if (Number.isFinite(p) && p >= 1) goToPage(p);
      return;
    }
    if (action === "prev-page") {
      ev.preventDefault();
      goToPage(currentPage - 1);
      return;
    }
    if (action === "next-page") {
      ev.preventDefault();
      goToPage(currentPage + 1);
      return;
    }
    if (action === "undo") {
      ev.preventDefault();
      void submitPatch({ history_action: "undo" }, t("slideStudio.undone"));
      return;
    }
    if (action === "redo") {
      ev.preventDefault();
      void submitPatch({ history_action: "redo" }, t("slideStudio.redone"));
      return;
    }
    if (action === "add-page") {
      ev.preventDefault();
      void submitPatch(
        { page_ops: [{ op: "add_page", after_page: currentPage, layout: "content", title: t("slideStudio.pageNum", { page: String(currentPage + 1) }) }] },
        t("slideStudio.saveSuccess", { page: String(currentPage + 1) }),
        currentPage + 1,
      );
      return;
    }
    if (action === "duplicate-page") {
      ev.preventDefault();
      void submitPatch(
        { page_ops: [{ op: "duplicate_page", page: currentPage }] },
        t("slideStudio.saveSuccess", { page: String(currentPage + 1) }),
        currentPage + 1,
      );
      return;
    }
    if (action === "delete-page") {
      ev.preventDefault();
      void submitPatch(
        { page_ops: [{ op: "delete_page", page: currentPage }] },
        t("slideStudio.saveSuccess", { page: String(Math.max(1, currentPage - 1)) }),
        Math.max(1, currentPage - 1),
      );
      return;
    }
    if (action === "move-page-up" || action === "move-page-down") {
      ev.preventDefault();
      const p = Number(target.dataset.page || String(currentPage));
      const dest = action === "move-page-up" ? p - 1 : p + 1;
      void submitPatch(
        { page_ops: [{ op: "move_page", from_page: p, to_page: dest }] },
        t("slideStudio.saveSuccess", { page: String(dest) }),
        dest,
      );
      return;
    }
    if (action === "add-el") {
      ev.preventDefault();
      const elType = target.dataset.elType || "text";
      void submitPatch(
        { page: currentPage, ops: [{ op: "add_element", elementType: elType }] },
        t("slideStudio.saveSuccess", { page: String(currentPage) }),
      );
      return;
    }
    if (action === "duplicate-el" && selectedElementId) {
      ev.preventDefault();
      void submitPatch(
        { page: currentPage, ops: [{ op: "duplicate", target: selectedElementId }] },
        t("slideStudio.saveSuccess", { page: String(currentPage) }),
      );
      return;
    }
    if (action === "delete-el" && selectedElementId) {
      ev.preventDefault();
      const targetId = selectedElementId;
      selectedElementId = "";
      draftTableRows = null;
      void submitPatch(
        { page: currentPage, ops: [{ op: "delete", target: targetId }] },
        t("slideStudio.saveSuccess", { page: String(currentPage) }),
      );
      return;
    }
    if (action === "table-add-row" || action === "table-add-col") {
      ev.preventDefault();
      const currentRows = readLiveTableRows();
      if (!currentRows.length) return;
      if (action === "table-add-row") {
        const cols = currentRows[0]?.length || 2;
        draftTableRows = [...currentRows, Array.from({ length: cols }, () => "")];
      } else {
        draftTableRows = currentRows.map((row) => [...row, ""]);
      }
      syncInspector();
      return;
    }
    if (action === "refine-image-in-media") {
      ev.preventDefault();
      const page = currentPageObj();
      const sel = editableElements(page).find((e) => e.elementId === selectedElementId);
      const rawSrc = modal.querySelector<HTMLInputElement>("[data-studio-img-src]")?.value.trim()
        || String(sel?.image?.src || "").trim();
      if (!rawSrc) return;
      if (/^(?:javascript:|vbscript:|data:(?!image\/(?:png|jpe?g|webp|gif|avif|bmp);base64,)|\/\/)/i.test(rawSrc)) {
        return;
      }
      const assetUrl = /^(?:https?:|blob:|\/(?!\/)|data:image\/(?:png|jpe?g|webp|gif|avif|bmp);base64,)/i.test(rawSrc)
        ? rawSrc
        : api.cinemaFileUrl(convId, rawSrc);
      const handoff = {
        assetUrl,
        name: baseName(rawSrc),
        prompt: String(sel?.image?.alt || page?.title || ""),
      };
      closeSlideStudio(doc);
      if (opts.onRefineImageInMediaStudio) {
        opts.onRefineImageInMediaStudio(handoff);
      } else {
        const opener = featureRegistry._openInMediaStudio as ((payload: {
          modality?: "image" | "video";
          assetUrl: string;
          name?: string;
          prompt?: string;
        }) => void) | undefined;
        if (opener) {
          opener({ modality: "image", ...handoff });
        } else {
          void import("../../../features/media-studio/composer-bar").then(({ openAssetInMediaStudio }) => {
            openAssetInMediaStudio({ modality: "image", ...handoff });
          }).catch((error: unknown) => {
            console.warn("[SlideStudio] failed to open Media Studio:", error);
          });
        }
      }
      return;
    }
    if (action === "apply-theme") {
      ev.preventDefault();
      const themeId = target.dataset.themeId || "";
      if (themeId) {
        void submitPatch({ theme_preset: themeId }, t("slideStudio.themeApplied", { theme: themeId }));
      }
      return;
    }
    if (action === "save-page") {
      ev.preventDefault();
      const { ops, notesChanged, notesValue } = collectInspectorOps(modal, currentPageObj(), selectedElementId);
      const body: Record<string, unknown> = { page: currentPage };
      if (ops.length > 0) body.ops = ops;
      if (notesChanged) body.notes = notesValue;
      if (!ops.length && !notesChanged) {
        opts.showToast?.(t("slideStudio.noChanges"), "info");
        return;
      }
      void submitPatch(body, t("slideStudio.saveSuccess", { page: String(currentPage) }));
      return;
    }
    if (action === "ai-rewrite-page") {
      ev.preventDefault();
      const pgTitle = currentPageObj()?.title || t("slideStudio.pageNum", { page: String(currentPage) });
      closeSlideStudio(doc);
      const intent: TypedTurnIntent = {
        intent: "slides.rewrite_page",
        params: { deckPath, page: currentPage, pageTitle: pgTitle },
        displayLabel: t("slideStudio.aiRewriteIntent", { page: currentPage, title: pgTitle }),
      };
      if (opts.submitIntent) {
        void Promise.resolve(opts.submitIntent(intent));
      } else {
        void submitTurnIntent(convId, intent);
      }
      return;
    }
    if (action === "download-pptx") {
      ev.preventDefault();
      const url = target.dataset.downloadUrl || (api.cinemaFileUrl ? api.cinemaFileUrl(convId, deckPath) : "");
      if (!url) return;
      const pages = manifest?.pages?.length || manifest?.slide_count || 1;
      void import("../../../features/licensing/upgrade-gate").then(({ runStudioExportGate }) =>
        runStudioExportGate({
          kind: "slides_pptx",
          feature: "slides_morph_clean_export",
          title: manifest?.title || baseName(deckPath),
          pages,
          doc,
          onProceed: () => {
            const link = doc.createElement("a");
            link.href = url;
            link.download = baseName(deckPath);
            link.rel = "noopener";
            doc.body.appendChild(link);
            link.click();
            link.remove();
          },
        }),
      ).catch((error: unknown) => {
        console.warn("[SlideStudio] export gate failed:", error);
      });
      return;
    }
    if (action === "to-narrated-video") {
      ev.preventDefault();
      void handleExportNarratedVideo();
    }
  }, { signal });

  try {
    const resp = await api.cinemaSlidesManifest(convId, deckPath);
    if (signal.aborted) return;
    const loaded = unwrap<DeckManifest>(resp);
    if (!loaded || loaded.ok === false) {
      throw new Error(t("slideStudio.unsupported"));
    }
    manifest = loaded;
    syncAll(true);
  } catch (err) {
    if (signal.aborted) return;
    const msg = err instanceof Error ? err.message : String(err);
    const shell = modal.querySelector<HTMLElement>(".slide-studio-shell");
    if (shell) {
      safeLitRender(
        html`
          <div class="slide-studio-header">
            <span class="slide-studio-title">${`📊 ${baseName(deckPath)}`}</span>
            <button type="button" class="cinema-btn cinema-btn-secondary" data-studio-action="close">${t("slideStudio.close")}</button>
          </div>
          <div class="slide-studio-loading">${t("slideStudio.loadFailed", { error: msg })}</div>
        `,
        shell,
      );
    }
  }
}
