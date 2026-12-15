/** Single-owner interactive controller for the unified, modeless Deliverable Studio UX:
 * - Delegated click handling on pure `motion-card/{cinema,production}.ts` cards
 *   (`zoom` lightbox, one-click `approve-quote`, `use-cheaper`, visual candidate tasting grid,
 *   `quick-prompt` revision & cross-deliverable handoffs for Video, Slides/PPTX, and Reports)
 * - Auto-surfacing Deliverable Studio Bar (`#deliverableStudioBar`) that stays completely hidden
 *   on ordinary chat and automatically appears whenever a conversation (plain chat, project chat,
 *   or delegated Worker session) produces Cinema, Slides/PPTX, or Document deliverables.
 */
import '../../../styles/application/09-cinema-studio.css';
import {
  submitTurnIntent,
  type TurnIntentName,
  type TypedTurnIntent,
} from "../../application/turn-intent";
import { escapeHtml } from "../../../html-safety";
import { t, type I18nKey } from "../../../i18n";
import type { SlideStudioApi } from "./studio-types";

export interface CinemaApiFacade extends SlideStudioApi {
  cinemaFileUrl(convId: string, filePath: string): string;
  cinemaWorkspace(convId: string, projectDir?: string): Promise<unknown>;
  cinemaApproveQuote(body: Record<string, unknown>): Promise<unknown>;
  cinemaSubmitTaste(body: Record<string, unknown>): Promise<unknown>;
}

function closeMediaLightboxModal(doc: Document): void {
  const lb = doc.getElementById("cinemaLightbox");
  if (lb) lb.remove();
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

const STARTER_INTENTS: Readonly<Record<string, TypedTurnIntent>> = {
  forensics: {
    intent: "cinema.starter",
    params: { mode: "forensics" },
    displayLabel: "拉片拆解参考短片并制定分镜方案",
  },
  scratch: {
    intent: "cinema.starter",
    params: { mode: "scratch" },
    displayLabel: "策划并制作 15 秒电影级短片（先出分镜与报价）",
  },
  score: {
    intent: "cinema.starter",
    params: { mode: "score" },
    displayLabel: "规划分轨卡点配乐并报价",
  },
};

function unwrapData<T>(resp: unknown): T | null {
  if (!resp || typeof resp !== "object") return null;
  const rec = resp as Record<string, unknown>;
  if (rec.data && typeof rec.data === "object") return rec.data as T;
  return rec as T;
}

export function createCinemaDirectorController(ports: CinemaDirectorPorts) {
  let installed = false;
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
        approveBtn.textContent = "✓ 已批准";
      }
      const status = bar.querySelector<HTMLElement>("[data-cinema-status]");
      if (status && !status.textContent) {
        status.textContent = "预算已签署并生效";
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
        stepper.innerHTML = stages
          .map((st) => {
            const id = String(st.id || "");
            const status = String(st.status || "pending");
            const key = STAGE_LABEL_KEYS[id];
            const label = key ? t(key, {} as never) : id;
            return `<span class="cinema-stage-pill cinema-stage-${escapeHtml(status)}" data-stage="${escapeHtml(id)}">${escapeHtml(label)}</span>`;
          })
          .join("");
      }
    }

    if (summaryPills) {
      const pills: string[] = [];
      if (slides.length > 0) {
        pills.push(
          `<button type="button" class="deliverable-pill deliverable-pill-slides" data-cinema-action="open-drawer-filter" data-drawer-filter="slides">📊 PPT (${slides.length})</button>`,
        );
      }
      const videoCount = artifacts.filter((a) => a.kind === "video").length;
      if (videoCount > 0) {
        pills.push(
          `<button type="button" class="deliverable-pill deliverable-pill-media" data-cinema-action="open-drawer-filter" data-drawer-filter="video">🎬 视频 (${videoCount})</button>`,
        );
      }
      const audioCount = artifacts.filter((a) => a.kind === "audio").length;
      if (audioCount > 0) {
        pills.push(
          `<button type="button" class="deliverable-pill deliverable-pill-media" data-cinema-action="open-drawer-filter" data-drawer-filter="audio">🔊 音频 (${audioCount})</button>`,
        );
      }
      if (documents.length > 0) {
        pills.push(
          `<button type="button" class="deliverable-pill deliverable-pill-doc" data-cinema-action="open-drawer-filter" data-drawer-filter="document">📄 报告 (${documents.length})</button>`,
        );
      }
      summaryPills.innerHTML = pills.join("");
      summaryPills.hidden = pills.length === 0;
    }

    if (spendEl) {
      spendEl.hidden = !(hasCinema || totalUsd > 0);
      spendEl.textContent = `$${totalUsd.toFixed(2)}`;
      spendEl.title = `本会话累计生成花费 $${totalUsd.toFixed(4)} USD`;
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
      drawer.innerHTML = `<div class="cinema-drawer-empty">工作区暂无交付物。直接在对话中要求生成视频、PPT 或报告即可自动收纳到这里。</div>`;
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
      { id: "all", label: "全部", count: counts.all },
      { id: "slides", label: "📊 PPT", count: counts.slides },
      { id: "video", label: "🎬 视频", count: counts.video },
      { id: "audio", label: "🔊 音频", count: counts.audio },
      { id: "image", label: "🖼️ 素材", count: counts.image },
      { id: "document", label: "📄 文档", count: counts.document },
    ];
    const filterDefs = rawFilterDefs.filter((f) => f.id === "all" || f.count > 0);
    const filterTabsHtml = filterDefs.length > 2
      ? `<div class="cinema-drawer-tabs" role="tablist">`
        + filterDefs.map((f) =>
          `<button type="button" role="tab" aria-selected="${drawerFilter === f.id ? "true" : "false"}"`
          + ` class="cinema-drawer-tab${drawerFilter === f.id ? " active" : ""}"`
          + ` data-cinema-action="drawer-filter" data-drawer-filter="${f.id}">${escapeHtml(f.label)} (${f.count})</button>`,
        ).join("")
        + `</div>`
      : "";

    const artifacts = drawerFilter === "all"
      ? allArtifacts
      : allArtifacts.filter((a) => a.kind === drawerFilter);

    const itemsHtml = artifacts
      .map((art) => {
        const p = String(art.path || "");
        const name = String(art.name || p);
        const kind = String(art.kind || "");
        const url = api.cinemaFileUrl(convId, p);
        if (kind === "slides") {
          const slideMeta = [
            typeof art.slide_count === "number" ? `${art.slide_count} 页` : "",
            art.theme_preset || "",
          ].filter(Boolean).join(" · ");
          return `<div class="cinema-drawer-item cinema-drawer-doc-item">`
            + `<div class="cinema-drawer-doc-badge">📊 PPTX${art.editable ? " · 可编辑" : ""}</div>`
            + `<span class="cinema-drawer-name" title="${escapeHtml(p)}">${escapeHtml(name)}</span>`
            + (slideMeta ? `<span class="cinema-drawer-submeta">${escapeHtml(slideMeta)}</span>` : "")
            + `<div class="cinema-drawer-doc-actions">`
            + `<button type="button" class="cinema-link-btn" data-cinema-action="open-slide-studio"`
            + ` data-deck-path="${escapeHtml(p)}" data-slide-page="1" data-conv-id="${escapeHtml(convId)}">✨ 预览编辑</button>`
            + `<a class="cinema-media-dl" href="${escapeHtml(url)}" download="${escapeHtml(name)}">⬇ 下载</a>`
            + `</div></div>`;
        }
        if (kind === "document") {
          const intentParams = JSON.stringify({ path: p, maxPages: 8 });
          return `<div class="cinema-drawer-item cinema-drawer-doc-item">`
            + `<div class="cinema-drawer-doc-badge">📄 PDF</div>`
            + `<span class="cinema-drawer-name" title="${escapeHtml(p)}">${escapeHtml(name)}</span>`
            + `<div class="cinema-drawer-doc-actions">`
            + `<a class="cinema-media-dl" href="${escapeHtml(url)}" download="${escapeHtml(name)}">⬇ 下载</a>`
            + `<button type="button" class="cinema-link-btn" data-cinema-action="submit-intent" data-cinema-intent="slides.from_report" data-cinema-params="${escapeHtml(intentParams)}" data-cinema-label="${escapeHtml(`将报告 ${name} 转为可编辑 PPT`)}">转 PPT</button>`
            + `</div></div>`;
        }
        if (kind === "image") {
          return `<button type="button" class="cinema-drawer-item cinema-drawer-img-item" data-cinema-action="zoom"`
            + ` data-cinema-src="${escapeHtml(url)}" data-cinema-caption="${escapeHtml(p)}">`
            + `<img src="${escapeHtml(url)}" alt="${escapeHtml(name)}" loading="lazy" />`
            + `<span class="cinema-drawer-name">${escapeHtml(name)}</span>`
            + `</button>`;
        }
        if (kind === "video") {
          const vttUrl = art.subtitle_vtt ? api.cinemaFileUrl(convId, art.subtitle_vtt) : "";
          const track = vttUrl
            ? `<track kind="subtitles" srclang="zh" label="字幕" src="${escapeHtml(vttUrl)}" default />`
            : "";
          return `<div class="cinema-drawer-item cinema-drawer-media-item">`
            + `<video src="${escapeHtml(url)}" controls playsinline preload="metadata" crossorigin="use-credentials">${track}</video>`
            + `<span class="cinema-drawer-name" title="${escapeHtml(p)}">${escapeHtml(name)}${vttUrl ? " · 💬" : ""}</span>`
            + `<div class="cinema-drawer-doc-actions">`
            + `<button type="button" class="cinema-link-btn" data-cinema-action="zoom-video"`
            + ` data-cinema-src="${escapeHtml(url)}"`
            + ` data-video-path="${escapeHtml(p)}"`
            + (vttUrl ? ` data-cinema-vtt="${escapeHtml(vttUrl)}"` : "")
            + ` data-cinema-caption="${escapeHtml(p)}">⛶ 放大</button>`
            + `<a class="cinema-media-dl" href="${escapeHtml(url)}" download="${escapeHtml(name)}">⬇ 下载</a>`
            + `</div></div>`;
        }
        return `<div class="cinema-drawer-item cinema-drawer-media-item">`
          + `<div class="cinema-drawer-doc-badge">🔊 音频</div>`
          + `<audio src="${escapeHtml(url)}" controls preload="metadata"></audio>`
          + `<span class="cinema-drawer-name" title="${escapeHtml(p)}">${escapeHtml(name)}</span>`
          + `</div>`;
      })
      .join("");
    drawer.innerHTML = filterTabsHtml + `<div class="cinema-drawer-strip">${itemsHtml}</div>`;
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
      // Non-fatal: keep bar hidden if workspace cannot be inspected.
      renderToolbarSnapshot(document, null);
      ports.onSnapshotChange?.();
    }
  }

  function scheduleRefresh(): void {
    // A fresh deliverable card rendered — re-surface the bar even if previously collapsed.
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
      ports.showToast?.("请先发送一条消息创建会话后再批准预算", "warning");
      return;
    }
    const maxUsd = Number(capInput?.value || btn.dataset.baseUsd || "1");
    if (!Number.isFinite(maxUsd) || maxUsd <= 0) {
      ports.showToast?.("请输入有效的预算上限（美元）", "error");
      return;
    }
    btn.disabled = true;
    const prevLabel = btn.textContent || "";
    btn.textContent = "签署中…";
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
      btn.textContent = `✓ 已批准 ($${maxUsd.toFixed(2)})`;
      if (statusEl) statusEl.textContent = "服务端已签名并落盘 approvals.json";
      ports.showToast?.(`预算上限 $${maxUsd.toFixed(2)} 已批准，导演将继续生成`, "success");
      void refresh(convId);
      dispatchIntent({
        intent: "cinema.quote.approve",
        params: { quoteHash, maxUsd },
        displayLabel: `已批准预算报价（上限 $${maxUsd.toFixed(2)} USD），继续生成`,
      }, convId);
    } catch (err) {
      btn.disabled = false;
      btn.textContent = prevLabel;
      const msg = err instanceof Error ? err.message : String(err);
      if (statusEl) statusEl.textContent = `批准失败：${msg}`;
      ports.showToast?.(`批准预算失败：${msg}`, "error");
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
      ports.showToast?.("请先为至少一张候选图点选 👍 留用 / 👎 淘汰 或特征标签", "warning");
      return;
    }

    btn.disabled = true;
    const prevLabel = btn.textContent || "";
    btn.textContent = "提交中…";
    try {
      const body: Record<string, unknown> = { conv_id: convId, ratings };
      if (projectDir) body.project_dir = projectDir;
      await api.cinemaSubmitTaste(body);
      btn.textContent = "✓ 品鉴已同步";
      if (statusEl) statusEl.textContent = `已保存 ${ratings.length} 条品鉴至 taste_summary.json`;
      void refresh(convId);
      const summaryParts = [
        likedNames.length ? `留用：${likedNames.join("、")}` : "",
        rejectedNames.length ? `淘汰：${rejectedNames.join("、")}` : "",
      ].filter(Boolean);
      dispatchIntent({
        intent: "cinema.taste.submit",
        params: { liked: likedNames, rejected: rejectedNames, count: ratings.length },
        displayLabel: summaryParts.length
          ? `已提交画面品鉴（${summaryParts.join("；")}）`
          : `已提交 ${ratings.length} 项候选画面品鉴`,
      }, convId);
    } catch (err) {
      btn.disabled = false;
      btn.textContent = prevLabel;
      const msg = err instanceof Error ? err.message : String(err);
      if (statusEl) statusEl.textContent = `提交失败：${msg}`;
      ports.showToast?.(`提交品鉴失败：${msg}`, "error");
    }
  }

  function install(doc: Document): void {
    if (installed || !doc) return;
    installed = true;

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
          displayLabel: "切换为更经济的认证模型档位并重新报价",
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
        const starterIntent = STARTER_INTENTS[key];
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
    });

    doc.addEventListener("keydown", (ev) => {
      if (ev.key === "Escape") {
        closeLightbox(doc);
      }
    });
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
