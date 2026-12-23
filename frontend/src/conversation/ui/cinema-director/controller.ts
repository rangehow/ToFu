/** Single-owner interactive controller for the unified, modeless Deliverable Studio UX:
 * - Delegated click handling on pure `motion-card/{cinema,production}.ts` cards
 *   (`zoom` lightbox, one-click `approve-quote`, `use-cheaper`, visual candidate tasting grid,
 *   `quick-prompt` revision & cross-deliverable handoffs for Video, Slides/PPTX, and Reports)
 * - Auto-surfacing Deliverable Studio Bar (`#deliverableStudioBar`) rendered declaratively via
 *   `lit-html` (zero `.innerHTML` wipes, preserving media playback state & focus across refreshes)
 * - Deterministic `AbortController` teardown (`dispose()`) for document-level listeners & timers
 * - Seamless cross-studio handoffs into Media Studio (`refine-in-media`) and Paper Reader (`open-in-paper`)
 */
import "../../../styles/application/09-cinema-studio.css";
import { html, nothing, repeat, safeLitRender } from "./lit-render";
import {
  submitTurnIntent,
  type TurnIntentName,
  type TypedTurnIntent,
} from "../../application/turn-intent";
import { featureRegistry } from "../../../feature-registry";
import { t, type I18nKey } from "../../../i18n";
import type { SlideStudioApi } from "./studio-types";

export interface CinemaApiFacade extends SlideStudioApi {
  cinemaFileUrl(convId: string, filePath: string): string;
  cinemaWorkspace(convId: string, projectDir?: string): Promise<unknown>;
  cinemaApproveQuote(body: Record<string, unknown>): Promise<unknown>;
  cinemaSubmitTaste(body: Record<string, unknown>): Promise<unknown>;
}

function closeMediaLightboxModal(doc: Document): void {
  const lb = doc.getElementById("cinemaLightbox") as (HTMLElement & { __videoTheaterAbort?: AbortController }) | null;
  if (lb) {
    lb.__videoTheaterAbort?.abort();
    lb.__videoTheaterAbort = undefined;
    lb.remove();
  }
}

export interface CinemaDirectorPorts {
  getConvId(): string;
  getApi(): CinemaApiFacade | null;
  sendPrompt?(text: string): void;
  fillPrompt?(text: string): void;
  submitIntent?(intent: TypedTurnIntent): void | Promise<unknown>;
  showToast?(message: string, type?: string): void;
  onVisibilityChange?(): void;
  onSnapshotChange?(): void;
  openInMediaStudio?(payload: { modality?: "image" | "video"; assetUrl: string; name?: string; prompt?: string }): void;
  openInPaperReader?(pdfUrl: string, fileName: string): void;
}

interface WorkspaceStage {
  id?: string;
  status?: string;
}

interface WorkspaceArtifact {
  name?: string;
  path?: string;
  kind?: string;
  size_bytes?: number;
  editable?: boolean;
  slide_count?: number;
  theme_preset?: string;
  subtitle_vtt?: string;
  can_redub?: boolean;
}

interface WorkspaceSnapshot {
  conv_id?: string;
  workspace_exists?: boolean;
  project_dir?: string;
  has_deliverables?: boolean;
  has_cinema?: boolean;
  has_slides?: boolean;
  has_documents?: boolean;
  stages?: WorkspaceStage[];
  cut_versions?: number[];
  latest_video?: string | null;
  latest_video_vtt?: string | null;
  latest_audio?: string | null;
  lock_sheet?: string | null;
  spend?: {
    total_usd?: number;
    entries?: number;
    approved_quotes?: { quote_hash?: string; max_usd?: number }[];
  };
  slides?: WorkspaceArtifact[];
  audio?: WorkspaceArtifact[];
  documents?: WorkspaceArtifact[];
  artifacts?: WorkspaceArtifact[];
}

const STAGE_LABEL_KEYS: Readonly<Record<string, I18nKey>> = {
  forensics: "deliverable.stageForensics",
  plates: "deliverable.stagePlates",
  lock: "deliverable.stageLock",
  motion: "deliverable.stageMotion",
  score: "deliverable.stageScore",
  final: "deliverable.stageFinal",
};

function starterIntentFor(key: string): TypedTurnIntent | null {
  if (key === "forensics") {
    return {
      intent: "cinema.starter",
      params: { mode: "forensics" },
      displayLabel: t("deliverable.starterForensics"),
    };
  }
  if (key === "scratch") {
    return {
      intent: "cinema.starter",
      params: { mode: "scratch" },
      displayLabel: t("deliverable.starterScratch"),
    };
  }
  if (key === "score") {
    return {
      intent: "cinema.starter",
      params: { mode: "score" },
      displayLabel: t("deliverable.starterScore"),
    };
  }
  return null;
}

function unwrapData<T>(resp: unknown): T | null {
  if (!resp || typeof resp !== "object") return null;
  const rec = resp as Record<string, unknown>;
  if (rec.data && typeof rec.data === "object") return rec.data as T;
  return rec as T;
}

export function createCinemaDirectorController(ports: CinemaDirectorPorts) {
  let installed = false;
  let installAbort: AbortController | null = null;
  let refreshTimer: ReturnType<typeof setTimeout> | null = null;
  let refreshSeq = 0;
  let drawerOpen = false;
  let drawerFilter: "all" | "slides" | "video" | "audio" | "image" | "document" = "all";
  let lastConvId = "";
  let dismissedConvId = "";
  let lastSnapshot: WorkspaceSnapshot | null = null;
  let approvedHashes = new Set<string>();

  function dispatchIntent(intent: TypedTurnIntent, convIdOverride?: string): void {
    const convId = (convIdOverride || ports.getConvId() || lastConvId || "").trim();
    if (ports.submitIntent) {
      void Promise.resolve(ports.submitIntent(intent)).catch((err) => {
        const msg = err instanceof Error ? err.message : String(err);
        ports.showToast?.(msg, "error");
      });
      return;
    }
    void submitTurnIntent(convId, intent).catch((err) => {
      const msg = err instanceof Error ? err.message : String(err);
      ports.showToast?.(msg, "error");
    });
  }

  function handoffToMediaStudio(payload: {
    modality?: "image" | "video";
    assetUrl: string;
    name?: string;
    prompt?: string;
  }): void {
    if (ports.openInMediaStudio) {
      ports.openInMediaStudio(payload);
      return;
    }
    const opener = featureRegistry._openInMediaStudio as ((p: typeof payload) => void) | undefined;
    if (opener) {
      opener(payload);
      return;
    }
    void import("../../../features/media-studio/composer-bar").then(({ openAssetInMediaStudio }) => {
      openAssetInMediaStudio(payload);
    }).catch((error: unknown) => {
      console.warn("[CinemaDirector] failed to open Media Studio:", error);
    });
  }

  function handoffToPaperReader(pdfUrl: string, fileName: string): void {
    if (ports.openInPaperReader) {
      ports.openInPaperReader(pdfUrl, fileName);
      return;
    }
    const enterPaper = featureRegistry.enterPaperMode as ((url?: string, name?: string) => void | Promise<void>) | undefined;
    if (typeof enterPaper === "function") {
      void enterPaper(pdfUrl, fileName);
    }
  }

  function setBarVisibility(doc: Document, visible: boolean): void {
    const box = doc.querySelector<HTMLElement>(".input-box");
    if (!box) return;
    const prev = box.classList.contains("deliverables-active");
    if (prev !== visible) {
      box.classList.toggle("deliverables-active", visible);
      if (!visible) {
        drawerOpen = false;
        doc.getElementById("cinemaArtifactsDrawer")?.classList.remove("open");
        doc.getElementById("cinemaDrawerToggleBtn")?.classList.remove("active");
      }
      ports.onVisibilityChange?.();
    }
  }

  function closeLightbox(doc: Document): void {
    closeMediaLightboxModal(doc);
  }

  function openLightbox(
    doc: Document,
    src: string,
    caption: string,
    opts?: { kind?: "image" | "video"; vttUrl?: string; videoPath?: string; convId?: string },
  ): void {
    const cid = opts?.convId || ports.getConvId() || "";
    void import("./video-theater")
      .then(({ openMediaLightbox }) =>
        openMediaLightbox({
          doc,
          src,
          caption,
          kind: opts?.kind,
          vttUrl: opts?.vttUrl,
          convId: cid,
          videoPath: opts?.videoPath,
          api: ports.getApi(),
          showToast: ports.showToast,
          onVideoUpdated: () => {
            void refresh(cid);
          },
        }),
      )
      .catch((err) => {
        const msg = err instanceof Error ? err.message : String(err);
        ports.showToast?.(msg, "error");
      });
  }

  function syncApprovedQuoteBars(doc: Document): void {
    if (!approvedHashes.size) return;
    doc.querySelectorAll<HTMLElement>("[data-cinema-quote-bar]").forEach((bar) => {
      const hash = bar.dataset.quoteHash || "";
      if (!hash || !approvedHashes.has(hash)) return;
      bar.classList.add("cinema-approved");
      const approveBtn = bar.querySelector<HTMLButtonElement>('[data-cinema-action="approve-quote"]');
      if (approveBtn) {
        approveBtn.disabled = true;
        approveBtn.textContent = t("deliverable.quoteApproved");
      }
      const status = bar.querySelector<HTMLElement>("[data-cinema-status]");
      if (status && !status.textContent) {
        status.textContent = t("deliverable.quoteSignedStatus");
      }
    });
  }

  function renderToolbarSnapshot(doc: Document, snap: WorkspaceSnapshot | null): void {
    const stepper = doc.getElementById("cinemaStageStepper");
    const summaryPills = doc.getElementById("deliverableSummaryPills");
    const spendEl = doc.getElementById("cinemaSpendPill");
    const countEl = doc.getElementById("cinemaArtifactsCount");
    const drawer = doc.getElementById("cinemaArtifactsDrawer");

    const artifacts = Array.isArray(snap?.artifacts) ? snap.artifacts : [];
    const slides = Array.isArray(snap?.slides)
      ? snap.slides
      : artifacts.filter((a) => a.kind === "slides");
    const documents = Array.isArray(snap?.documents)
      ? snap.documents
      : artifacts.filter((a) => a.kind === "document");
    const totalUsd = typeof snap?.spend?.total_usd === "number" ? snap.spend.total_usd : 0;
    const hasCinema = Boolean(snap?.has_cinema);
    const hasDeliverables = Boolean(
      snap?.has_deliverables || hasCinema || slides.length > 0 || documents.length > 0 || artifacts.length > 0,
    );
    const activeConv = String(snap?.conv_id || ports.getConvId() || "").trim();
    const shouldShow = Boolean(activeConv) && hasDeliverables && dismissedConvId !== activeConv;
    setBarVisibility(doc, shouldShow);

    if (stepper) {
      stepper.hidden = !hasCinema;
      if (hasCinema) {
        const stages = Array.isArray(snap?.stages) && snap.stages.length
          ? snap.stages
          : Object.keys(STAGE_LABEL_KEYS).map((id, idx) => ({ id, status: idx === 0 ? "active" : "pending" }));
        safeLitRender(
          html`${repeat(
            stages,
            (st, idx) => `${st.id || idx}`,
            (st) => {
              const id = String(st.id || "");
              const status = String(st.status || "pending");
              const key = STAGE_LABEL_KEYS[id];
              const label = key ? t(key, {} as never) : id;
              return html`<span class=${`cinema-stage-pill cinema-stage-${status}`} data-stage=${id}>${label}</span>`;
            },
          )}`,
          stepper,
        );
      }
    }

    if (summaryPills) {
      const videoCount = artifacts.filter((a) => a.kind === "video").length;
      const audioCount = artifacts.filter((a) => a.kind === "audio").length;
      const hasAny = slides.length > 0 || videoCount > 0 || audioCount > 0 || documents.length > 0;
      safeLitRender(
        html`
          ${slides.length > 0
            ? html`<button type="button" class="deliverable-pill deliverable-pill-slides" data-cinema-action="open-drawer-filter" data-drawer-filter="slides">${t("deliverable.pillSlides", { count: slides.length })}</button>`
            : nothing}
          ${videoCount > 0
            ? html`<button type="button" class="deliverable-pill deliverable-pill-media" data-cinema-action="open-drawer-filter" data-drawer-filter="video">${t("deliverable.pillVideo", { count: videoCount })}</button>`
            : nothing}
          ${audioCount > 0
            ? html`<button type="button" class="deliverable-pill deliverable-pill-media" data-cinema-action="open-drawer-filter" data-drawer-filter="audio">${t("deliverable.pillAudio", { count: audioCount })}</button>`
            : nothing}
          ${documents.length > 0
            ? html`<button type="button" class="deliverable-pill deliverable-pill-doc" data-cinema-action="open-drawer-filter" data-drawer-filter="document">${t("deliverable.pillDocument", { count: documents.length })}</button>`
            : nothing}
        `,
        summaryPills,
      );
      summaryPills.hidden = !hasAny;
    }

    if (spendEl) {
      spendEl.hidden = !(hasCinema || totalUsd > 0);
      spendEl.textContent = `$${totalUsd.toFixed(2)}`;
      spendEl.title = t("deliverable.spendTooltip", { amount: totalUsd.toFixed(4) });
    }

    approvedHashes = new Set(
      (snap?.spend?.approved_quotes || [])
        .map((q) => String(q.quote_hash || ""))
        .filter(Boolean),
    );
    syncApprovedQuoteBars(doc);

    if (countEl) {
      countEl.textContent = String(artifacts.length);
    }
    if (drawer) {
      drawer.classList.toggle("open", drawerOpen && shouldShow);
      if (drawerOpen && shouldShow) {
        renderArtifactsDrawer(drawer, snap);
      }
    }
  }

  function renderArtifactsDrawer(drawer: HTMLElement, snap: WorkspaceSnapshot | null): void {
    const api = ports.getApi();
    const convId = snap?.conv_id || ports.getConvId();
    const allArtifacts = (Array.isArray(snap?.artifacts) ? snap.artifacts : [])
      .filter((a) => a.kind !== "subtitle");
    if (!allArtifacts.length || !api || !convId) {
      safeLitRender(
        html`<div class="cinema-drawer-empty">${t("deliverable.drawerEmpty")}</div>`,
        drawer,
      );
      return;
    }
    const counts = {
      all: allArtifacts.length,
      slides: allArtifacts.filter((a) => a.kind === "slides").length,
      video: allArtifacts.filter((a) => a.kind === "video").length,
      audio: allArtifacts.filter((a) => a.kind === "audio").length,
      image: allArtifacts.filter((a) => a.kind === "image").length,
      document: allArtifacts.filter((a) => a.kind === "document").length,
    };
    if (drawerFilter !== "all" && counts[drawerFilter] === 0) {
      drawerFilter = "all";
    }
    const rawFilterDefs: { id: typeof drawerFilter; label: string; count: number }[] = [
      { id: "all", label: t("deliverable.filterAll"), count: counts.all },
      { id: "slides", label: t("deliverable.filterSlides"), count: counts.slides },
      { id: "video", label: t("deliverable.filterVideo"), count: counts.video },
      { id: "audio", label: t("deliverable.filterAudio"), count: counts.audio },
      { id: "image", label: t("deliverable.filterImage"), count: counts.image },
      { id: "document", label: t("deliverable.filterDocument"), count: counts.document },
    ];
    const filterDefs = rawFilterDefs.filter((f) => f.id === "all" || f.count > 0);

    const artifacts = drawerFilter === "all"
      ? allArtifacts
      : allArtifacts.filter((a) => a.kind === drawerFilter);

    safeLitRender(
      html`
        ${filterDefs.length > 2
          ? html`<div class="cinema-drawer-tabs" role="tablist">
              ${repeat(
                filterDefs,
                (f) => f.id,
                (f) => html`<button
                  type="button"
                  role="tab"
                  aria-selected=${drawerFilter === f.id ? "true" : "false"}
                  class=${`cinema-drawer-tab${drawerFilter === f.id ? " active" : ""}`}
                  data-cinema-action="drawer-filter"
                  data-drawer-filter=${f.id}
                >${`${f.label} (${f.count})`}</button>`,
              )}
            </div>`
          : nothing}
        <div class="cinema-drawer-strip">
          ${repeat(
            artifacts,
            (art, idx) => `${art.kind || ""}:${art.path || art.name || idx}`,
            (art) => {
              const p = String(art.path || "");
              const name = String(art.name || p);
              const kind = String(art.kind || "");
              const url = api.cinemaFileUrl(convId, p);
              if (kind === "slides") {
                const slideMeta = [
                  typeof art.slide_count === "number" ? t("deliverable.slideCount", { count: art.slide_count }) : "",
                  art.theme_preset || "",
                ].filter(Boolean).join(" · ");
                return html`<div class="cinema-drawer-item cinema-drawer-doc-item">
                  <div class="cinema-drawer-doc-badge">${`${t("deliverable.badgePptx")}${art.editable ? ` · ${t("deliverable.badgeEditable")}` : ""}`}</div>
                  <span class="cinema-drawer-name" title=${p}>${name}</span>
                  ${slideMeta ? html`<span class="cinema-drawer-submeta">${slideMeta}</span>` : nothing}
                  <div class="cinema-drawer-doc-actions">
                    <button
                      type="button"
                      class="cinema-link-btn"
                      data-cinema-action="open-slide-studio"
                      data-deck-path=${p}
                      data-slide-page="1"
                      data-conv-id=${convId}
                    >${t("deliverable.actionPreviewEdit")}</button>
                    <a class="cinema-media-dl" href=${url} download=${name}>${t("deliverable.actionDownload")}</a>
                  </div>
                </div>`;
              }
              if (kind === "document" || kind === "pdf") {
                const intentParams = JSON.stringify({ path: p, maxPages: 8 });
                const isPdf = /\.pdf$/i.test(p) || /\.pdf$/i.test(name);
                return html`<div class="cinema-drawer-item cinema-drawer-doc-item">
                  <div class="cinema-drawer-doc-badge">${t("deliverable.badgePdf")}</div>
                  <span class="cinema-drawer-name" title=${p}>${name}</span>
                  <div class="cinema-drawer-doc-actions">
                    <a class="cinema-media-dl" href=${url} download=${name}>${t("deliverable.actionDownload")}</a>
                    ${isPdf
                      ? html`<button
                          type="button"
                          class="cinema-link-btn"
                          data-cinema-action="open-in-paper"
                          data-cinema-src=${url}
                          data-cinema-name=${name}
                        >${t("deliverable.actionOpenInPaper")}</button>`
                      : nothing}
                    <button
                      type="button"
                      class="cinema-link-btn"
                      data-cinema-action="submit-intent"
                      data-cinema-intent="slides.from_report"
                      data-cinema-params=${intentParams}
                      data-cinema-label=${t("deliverable.reportToSlidesIntent", { name })}
                    >${t("deliverable.actionToSlides")}</button>
                  </div>
                </div>`;
              }
              if (kind === "image") {
                return html`<div class="cinema-drawer-item cinema-drawer-img-item">
                  <button
                    type="button"
                    class="cinema-drawer-img-trigger"
                    data-cinema-action="zoom"
                    data-cinema-src=${url}
                    data-cinema-caption=${p}
                  >
                    <img src=${url} alt=${name} loading="lazy" />
                    <span class="cinema-drawer-name">${name}</span>
                  </button>
                  <div class="cinema-drawer-doc-actions">
                    <button
                      type="button"
                      class="cinema-link-btn"
                      data-cinema-action="refine-in-media"
                      data-cinema-src=${url}
                      data-cinema-name=${name}
                      data-cinema-modality="image"
                    >${t("deliverable.actionRefineMedia")}</button>
                  </div>
                </div>`;
              }
              if (kind === "video") {
                const vttUrl = art.subtitle_vtt ? api.cinemaFileUrl(convId, art.subtitle_vtt) : "";
                return html`<div class="cinema-drawer-item cinema-drawer-media-item">
                  <video src=${url} controls playsinline preload="metadata" crossorigin="use-credentials">
                    ${vttUrl
                      ? html`<track kind="subtitles" srclang="zh" label=${t("deliverable.subtitleTrackLabel")} src=${vttUrl} default />`
                      : nothing}
                  </video>
                  <span class="cinema-drawer-name" title=${p}>${`${name}${vttUrl ? " · 💬" : ""}`}</span>
                  <div class="cinema-drawer-doc-actions">
                    <button
                      type="button"
                      class="cinema-link-btn"
                      data-cinema-action="zoom-video"
                      data-cinema-src=${url}
                      data-video-path=${p}
                      data-cinema-vtt=${vttUrl || nothing}
                      data-cinema-caption=${p}
                    >${t("deliverable.actionZoom")}</button>
                    <button
                      type="button"
                      class="cinema-link-btn"
                      data-cinema-action="refine-in-media"
                      data-cinema-src=${url}
                      data-cinema-name=${name}
                      data-cinema-modality="video"
                    >${t("deliverable.actionRefineMedia")}</button>
                    <a class="cinema-media-dl" href=${url} download=${name}>${t("deliverable.actionDownload")}</a>
                  </div>
                </div>`;
              }
              return html`<div class="cinema-drawer-item cinema-drawer-media-item">
                <div class="cinema-drawer-doc-badge">${t("deliverable.badgeAudio")}</div>
                <audio src=${url} controls preload="metadata"></audio>
                <span class="cinema-drawer-name" title=${p}>${name}</span>
              </div>`;
            },
          )}
        </div>
      `,
      drawer,
    );
  }

  async function refresh(explicitConvId?: string): Promise<void> {
    if (typeof document === "undefined") return;
    const convId = (explicitConvId !== undefined ? explicitConvId : (ports.getConvId() || "")).trim();
    if (convId !== lastConvId) {
      lastConvId = convId;
      dismissedConvId = "";
      drawerOpen = false;
    }
    const api = ports.getApi();
    const seq = ++refreshSeq;
    if (!convId || !api) {
      lastSnapshot = null;
      renderToolbarSnapshot(document, null);
      ports.onSnapshotChange?.();
      return;
    }
    try {
      const resp = await api.cinemaWorkspace(convId);
      if (seq !== refreshSeq) return;
      const snap = unwrapData<WorkspaceSnapshot>(resp);
      lastSnapshot = snap;
      renderToolbarSnapshot(document, snap);
      ports.onSnapshotChange?.();
    } catch {
      if (seq !== refreshSeq) return;
      renderToolbarSnapshot(document, null);
      ports.onSnapshotChange?.();
    }
  }

  function scheduleRefresh(): void {
    dismissedConvId = "";
    if (refreshTimer) clearTimeout(refreshTimer);
    refreshTimer = setTimeout(() => {
      refreshTimer = null;
      void refresh();
    }, 350);
  }

  async function handleApproveQuote(btn: HTMLButtonElement): Promise<void> {
    const bar = btn.closest<HTMLElement>("[data-cinema-quote-bar]");
    const quoteHash = btn.dataset.quoteHash || bar?.dataset.quoteHash || "";
    const convId = bar?.dataset.convId || ports.getConvId() || "";
    const projectDir = btn.dataset.projectDir || bar?.dataset.projectDir || "";
    const capInput = bar?.querySelector<HTMLInputElement>("[data-cinema-cap]");
    const statusEl = bar?.querySelector<HTMLElement>("[data-cinema-status]");
    const api = ports.getApi();
    if (!quoteHash || !convId || !api) {
      ports.showToast?.(t("deliverable.quoteNeedConv"), "warning");
      return;
    }
    const maxUsd = Number(capInput?.value || btn.dataset.baseUsd || "1");
    if (!Number.isFinite(maxUsd) || maxUsd <= 0) {
      ports.showToast?.(t("deliverable.quoteInvalidCap"), "error");
      return;
    }
    btn.disabled = true;
    const prevLabel = btn.textContent || "";
    btn.textContent = t("deliverable.quoteSigning");
    try {
      const body: Record<string, unknown> = {
        conv_id: convId,
        quote_hash: quoteHash,
        max_usd: maxUsd,
      };
      if (projectDir) body.project_dir = projectDir;
      await api.cinemaApproveQuote(body);
      approvedHashes.add(quoteHash);
      bar?.classList.add("cinema-approved");
      const amount = maxUsd.toFixed(2);
      btn.textContent = t("deliverable.quoteApprovedAmount", { amount });
      if (statusEl) statusEl.textContent = t("deliverable.quoteSavedStatus");
      ports.showToast?.(t("deliverable.quoteApprovedToast", { amount }), "success");
      void refresh(convId);
      dispatchIntent({
        intent: "cinema.quote.approve",
        params: { quoteHash, maxUsd },
        displayLabel: t("deliverable.quoteApproveIntent", { amount }),
      }, convId);
    } catch (err) {
      btn.disabled = false;
      btn.textContent = prevLabel;
      const msg = err instanceof Error ? err.message : String(err);
      if (statusEl) statusEl.textContent = t("deliverable.quoteApproveFailed", { error: msg });
      ports.showToast?.(t("deliverable.quoteApproveFailedToast", { error: msg }), "error");
    }
  }

  async function handleSubmitTaste(btn: HTMLButtonElement): Promise<void> {
    const panel = btn.closest<HTMLElement>("[data-cinema-taste-form]");
    const convId = panel?.dataset.convId || ports.getConvId() || "";
    const projectDir = panel?.dataset.projectDir || "";
    const statusEl = panel?.querySelector<HTMLElement>("[data-cinema-taste-status]");
    const api = ports.getApi();
    if (!panel || !convId || !api) return;

    const ratings: Record<string, unknown>[] = [];
    const likedNames: string[] = [];
    const rejectedNames: string[] = [];
    panel.querySelectorAll<HTMLElement>("[data-cinema-plate]").forEach((card) => {
      const plateId = card.dataset.cinemaPlate || "";
      if (!plateId) return;
      const activeVerdictBtn = card.querySelector<HTMLButtonElement>('[data-cinema-action="rate-plate"].active');
      const verdict = activeVerdictBtn?.dataset.verdict || "";
      const tags: string[] = [];
      card.querySelectorAll<HTMLButtonElement>('[data-cinema-action="toggle-tag"].active').forEach((chip) => {
        if (chip.dataset.tag) tags.push(chip.dataset.tag);
      });
      if (!verdict && !tags.length) return;
      if (verdict === "like") likedNames.push(plateId);
      if (verdict === "reject") rejectedNames.push(plateId);
      ratings.push({
        candidate_id: plateId,
        shot_id: plateId,
        modality: "image",
        moving: tags.includes("moving"),
        verdict: verdict || "neutral",
        tags,
      });
    });

    if (!ratings.length) {
      ports.showToast?.(t("deliverable.tasteSelectFirst"), "warning");
      return;
    }

    btn.disabled = true;
    const prevLabel = btn.textContent || "";
    btn.textContent = t("deliverable.tasteSubmitting");
    try {
      const body: Record<string, unknown> = { conv_id: convId, ratings };
      if (projectDir) body.project_dir = projectDir;
      await api.cinemaSubmitTaste(body);
      btn.textContent = t("deliverable.tasteSynced");
      if (statusEl) statusEl.textContent = t("deliverable.tasteSavedStatus", { count: ratings.length });
      void refresh(convId);
      const summaryParts = [
        likedNames.length ? t("deliverable.tasteLiked", { names: likedNames.join(", ") }) : "",
        rejectedNames.length ? t("deliverable.tasteRejected", { names: rejectedNames.join(", ") }) : "",
      ].filter(Boolean);
      dispatchIntent({
        intent: "cinema.taste.submit",
        params: { liked: likedNames, rejected: rejectedNames, count: ratings.length },
        displayLabel: summaryParts.length
          ? t("deliverable.tasteIntentSummary", { summary: summaryParts.join("; ") })
          : t("deliverable.tasteIntentCount", { count: ratings.length }),
      }, convId);
    } catch (err) {
      btn.disabled = false;
      btn.textContent = prevLabel;
      const msg = err instanceof Error ? err.message : String(err);
      if (statusEl) statusEl.textContent = t("deliverable.tasteSubmitFailed", { error: msg });
      ports.showToast?.(t("deliverable.tasteSubmitFailedToast", { error: msg }), "error");
    }
  }

  function dispose(): void {
    if (refreshTimer) {
      clearTimeout(refreshTimer);
      refreshTimer = null;
    }
    installAbort?.abort();
    installAbort = null;
    installed = false;
  }

  function install(doc: Document): void {
    if (installed || !doc) return;
    installed = true;
    const AbortCtor = doc.defaultView?.AbortController ?? AbortController;
    installAbort = new AbortCtor();
    const { signal } = installAbort;

    doc.addEventListener("click", (ev) => {
      const target = (ev.target as HTMLElement | null)?.closest<HTMLElement>("[data-cinema-action]");
      if (!target) return;
      const action = target.dataset.cinemaAction || "";
      if (!action) return;

      if (action === "zoom") {
        ev.preventDefault();
        openLightbox(doc, target.dataset.cinemaSrc || "", target.dataset.cinemaCaption || "", { kind: "image" });
        return;
      }
      if (action === "zoom-video") {
        ev.preventDefault();
        openLightbox(doc, target.dataset.cinemaSrc || "", target.dataset.cinemaCaption || "", {
          kind: "video",
          vttUrl: target.dataset.cinemaVtt || "",
          videoPath: target.dataset.videoPath || "",
          convId: target.dataset.convId || ports.getConvId() || "",
        });
        return;
      }
      if (action === "refine-in-media") {
        ev.preventDefault();
        const assetUrl = target.dataset.cinemaSrc || "";
        if (!assetUrl) return;
        const modality = target.dataset.cinemaModality === "video" ? "video" : "image";
        handoffToMediaStudio({
          modality,
          assetUrl,
          name: target.dataset.cinemaName || "",
          prompt: target.dataset.cinemaCaption || "",
        });
        return;
      }
      if (action === "open-in-paper") {
        ev.preventDefault();
        const pdfUrl = target.dataset.cinemaSrc || "";
        const name = target.dataset.cinemaName || "";
        if (pdfUrl) handoffToPaperReader(pdfUrl, name);
        return;
      }
      if (action === "video-speed") {
        ev.preventDefault();
        const spd = Number(target.dataset.speed || "1");
        const lb = doc.getElementById("cinemaLightbox");
        const vid = lb?.querySelector<HTMLVideoElement>("video");
        if (vid && Number.isFinite(spd) && spd > 0) {
          vid.playbackRate = spd;
          lb?.querySelectorAll<HTMLElement>('[data-cinema-action="video-speed"]').forEach((b) => {
            b.classList.toggle("active", b === target);
          });
        }
        return;
      }
      if (action === "open-slide-studio") {
        ev.preventDefault();
        const deckPath = target.dataset.deckPath || "";
        const convId = target.dataset.convId || ports.getConvId() || "";
        const page = Number(target.dataset.slidePage || "1");
        launchSlideStudio(doc, deckPath, convId, page);
        return;
      }
      if (action === "drawer-filter") {
        ev.preventDefault();
        const next = target.dataset.drawerFilter as typeof drawerFilter | undefined;
        if (next && ["all", "slides", "video", "audio", "image", "document"].includes(next)) {
          drawerFilter = next;
          const drawer = doc.getElementById("cinemaArtifactsDrawer");
          if (drawer) renderArtifactsDrawer(drawer, lastSnapshot);
        }
        return;
      }
      if (action === "open-drawer-filter") {
        ev.preventDefault();
        const next = target.dataset.drawerFilter as typeof drawerFilter | undefined;
        if (next && ["all", "slides", "video", "audio", "image", "document"].includes(next)) {
          drawerFilter = next;
        }
        drawerOpen = true;
        doc.getElementById("cinemaDrawerToggleBtn")?.classList.add("active");
        const drawer = doc.getElementById("cinemaArtifactsDrawer");
        if (drawer) {
          drawer.classList.add("open");
          renderArtifactsDrawer(drawer, lastSnapshot);
          void refresh();
        }
        return;
      }
      if (action === "close-lightbox") {
        ev.preventDefault();
        closeLightbox(doc);
        return;
      }
      if (action === "approve-quote") {
        ev.preventDefault();
        void handleApproveQuote(target as HTMLButtonElement);
        return;
      }
      if (action === "use-cheaper") {
        ev.preventDefault();
        const qh = target.dataset.quoteHash || "";
        dispatchIntent({
          intent: "cinema.quote.cheaper",
          params: { quoteHash: qh },
          displayLabel: t("deliverable.quoteCheaperIntent"),
        });
        return;
      }
      if (action === "rate-plate") {
        ev.preventDefault();
        const card = target.closest<HTMLElement>("[data-cinema-plate]");
        const wasActive = target.classList.contains("active");
        card?.querySelectorAll<HTMLButtonElement>('[data-cinema-action="rate-plate"]').forEach((b) => {
          b.classList.remove("active");
          b.setAttribute("aria-pressed", "false");
        });
        if (!wasActive) {
          target.classList.add("active");
          target.setAttribute("aria-pressed", "true");
        }
        return;
      }
      if (action === "toggle-tag") {
        ev.preventDefault();
        const active = target.classList.toggle("active");
        target.setAttribute("aria-pressed", active ? "true" : "false");
        return;
      }
      if (action === "submit-taste") {
        ev.preventDefault();
        void handleSubmitTaste(target as HTMLButtonElement);
        return;
      }
      if (action === "submit-intent") {
        ev.preventDefault();
        const intentName = (target.dataset.cinemaIntent || "").trim() as TurnIntentName;
        if (!intentName) return;
        let params: Record<string, unknown> | undefined;
        if (target.dataset.cinemaParams) {
          try {
            const parsed = JSON.parse(target.dataset.cinemaParams) as unknown;
            if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) {
              params = parsed as Record<string, unknown>;
            }
          } catch { /* ignore malformed params */ }
        }
        dispatchIntent({
          intent: intentName,
          ...(params ? { params } : {}),
          ...(target.dataset.cinemaLabel ? { displayLabel: target.dataset.cinemaLabel } : {}),
        });
        return;
      }
      if (action === "quick-prompt") {
        ev.preventDefault();
        const prompt = target.dataset.cinemaPrompt || "";
        if (prompt && ports.sendPrompt) ports.sendPrompt(prompt);
        return;
      }
      if (action === "starter") {
        ev.preventDefault();
        const key = target.dataset.cinemaStarter || "";
        const starterIntent = starterIntentFor(key);
        if (starterIntent) dispatchIntent(starterIntent);
        return;
      }
      if (action === "dismiss-bar") {
        ev.preventDefault();
        dismissedConvId = (ports.getConvId() || lastConvId || "").trim();
        setBarVisibility(doc, false);
        return;
      }
      if (action === "toggle-drawer") {
        ev.preventDefault();
        drawerOpen = !drawerOpen;
        const btn = doc.getElementById("cinemaDrawerToggleBtn");
        btn?.classList.toggle("active", drawerOpen);
        const drawer = doc.getElementById("cinemaArtifactsDrawer");
        if (drawer) {
          drawer.classList.toggle("open", drawerOpen);
          if (drawerOpen) {
            renderArtifactsDrawer(drawer, lastSnapshot);
            void refresh();
          }
        }
      }
    }, { signal });

    doc.addEventListener("keydown", (ev) => {
      if (ev.key === "Escape") {
        closeLightbox(doc);
      }
    }, { signal });
  }

  function launchSlideStudio(doc: Document, deckPath: string, convId: string, page = 1): void {
    const api = ports.getApi();
    if (!api || !deckPath || !convId) return;
    void import("./slide-studio")
      .then(({ openSlideStudio }) =>
        openSlideStudio({
          doc,
          convId,
          deckPath,
          initialPage: Number.isFinite(page) && page >= 1 ? page : 1,
          api,
          submitIntent: (intent) => dispatchIntent(intent, convId),
          sendPrompt: ports.sendPrompt,
          showToast: ports.showToast,
          onDeckMutated: () => { void refresh(convId); },
          onRefineImageInMediaStudio: (payload) => handoffToMediaStudio({ modality: "image", ...payload }),
          onOpenVideo: (videoPath, vttPath, caption) => {
            openLightbox(
              doc,
              api.cinemaFileUrl(convId, videoPath),
              caption || videoPath,
              {
                kind: "video",
                vttUrl: vttPath ? api.cinemaFileUrl(convId, vttPath) : "",
                videoPath,
                convId,
              },
            );
          },
        }),
      )
      .catch((err) => {
        const msg = err instanceof Error ? err.message : String(err);
        ports.showToast?.(msg, "error");
      });
  }

  return Object.freeze({
    install,
    dispose,
    refresh,
    scheduleRefresh,
    getSnapshot: () => lastSnapshot,
    openSlideStudio(deckPath: string, convId?: string, page = 1) {
      if (typeof document === "undefined") return;
      launchSlideStudio(document, deckPath, convId || ports.getConvId() || "", page);
    },
    openVideoTheater(
      src: string,
      caption: string,
      opts?: { vttUrl?: string; videoPath?: string; convId?: string },
    ) {
      if (typeof document === "undefined" || !src) return;
      openLightbox(document, src, caption, {
        kind: "video",
        vttUrl: opts?.vttUrl,
        videoPath: opts?.videoPath,
        convId: opts?.convId || ports.getConvId() || "",
      });
    },
    previewImage(src: string, caption: string) {
      if (typeof document === "undefined" || !src) return;
      openLightbox(document, src, caption, { kind: "image" });
    },
    closeDrawer() {
      drawerOpen = false;
      if (typeof document !== "undefined") {
        document.getElementById("cinemaArtifactsDrawer")?.classList.remove("open");
        document.getElementById("cinemaDrawerToggleBtn")?.classList.remove("active");
      }
    },
  });
}
