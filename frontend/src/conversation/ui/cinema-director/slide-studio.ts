/** Full-screen Interactive Slide Deck Studio modal for workspace-confined editable PPTX decks.
 *
 * Security & architecture:
 * - Renders slide pages inside a same-origin sandboxed iframe served with strict CSP
 *   (`default-src 'none'; script-src 'none'; style-src 'unsafe-inline'; img-src data:;
 *   sandbox allow-same-origin`) via `/api/v4/motion/cinema/slides/page-html`.
 * - Deterministic element edits (`set_text`, `set_style`, `delete`), speaker notes updates,
 *   and zero-LLM curated WCAG theme preset switches post to `/api/v4/motion/cinema/slides/patch`
 *   which re-exports the native `.pptx` and updates `<stem>.pptd.json` + `pptx_qa` atomically.
 * - Cross-deliverable handoffs ("让 AI 重绘本页", "用备注生成配音视频") delegate cleanly via
 *   `ports.sendPrompt` so the Lead / Worker pipeline stays the single AI authority.
 */
import { escapeHtml } from "../../../html-safety";

export interface SlideStudioApi {
  cinemaFileUrl(convId: string, filePath: string): string;
  cinemaSlidesManifest?(convId: string, filePath: string): Promise<unknown>;
  cinemaSlidesPageHtmlUrl?(convId: string, filePath: string, page: number, rev?: number): string;
  cinemaSlidesPatch?(body: Record<string, unknown>): Promise<unknown>;
}

export interface SlideStudioOptions {
  doc: Document;
  convId: string;
  deckPath: string;
  initialPage?: number;
  api: SlideStudioApi;
  sendPrompt(text: string): void;
  showToast?(message: string, type?: string): void;
  onDeckMutated?(): void;
}

interface SlideElementManifest {
  elementId?: string;
  elementType?: string;
  bounds?: number[];
  text?: string | null;
  style?: {
    style?: string | null;
    fontSize?: number | null;
    color?: string | null;
    bold?: boolean | null;
    align?: string | null;
  };
}

interface SlidePageManifest {
  page?: number;
  title?: string;
  layout?: string;
  notes?: string;
  elements?: SlideElementManifest[];
}

interface ThemePresetManifest {
  id?: string;
  name?: string;
  label?: string;
  colors?: Record<string, string>;
}

interface DeckManifest {
  ok?: boolean;
  editable?: boolean;
  title?: string;
  width?: number;
  height?: number;
  slide_count?: number;
  theme_preset?: string | null;
  theme_colors?: Record<string, string>;
  available_themes?: ThemePresetManifest[];
  pages?: SlidePageManifest[];
  pptx_qa?: { ok?: boolean; issues?: unknown[]; warnings?: unknown[]; slide_count?: number };
  rel_path?: string;
}

const MODAL_ID = "cinemaSlideStudioModal";

function unwrap<T>(resp: unknown): T | null {
  if (!resp || typeof resp !== "object") return null;
  const rec = resp as Record<string, unknown>;
  if (rec.data && typeof rec.data === "object") return rec.data as T;
  return rec as T;
}

function safeHex(v: unknown): string {
  const s = typeof v === "string" ? v.trim() : "";
  return /^#[0-9a-fA-F]{3,8}$/.test(s) ? s : "";
}

function baseName(p: string): string {
  const parts = p.replace(/\\/g, "/").split("/");
  return parts[parts.length - 1] || p;
}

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
    opts.showToast?.("当前环境暂不支持在线幻灯片工作室预览", "warning");
    return;
  }

  closeSlideStudio(doc);

  let manifest: DeckManifest | null = null;
  let currentPage = Math.max(1, Number(opts.initialPage || 1));
  let selectedElementId = "";
  let iframeRev = 1;
  let busy = false;

  const modal = doc.createElement("div");
  modal.id = MODAL_ID;
  modal.className = "slide-studio-modal";
  modal.setAttribute("role", "dialog");
  modal.setAttribute("aria-modal", "true");
  modal.setAttribute("aria-label", `Slide Studio: ${baseName(deckPath)}`);
  modal.innerHTML =
    `<div class="slide-studio-backdrop" data-studio-action="close"></div>`
    + `<div class="slide-studio-shell">`
    + `<div class="slide-studio-loading">正在加载可编辑 PPTX 工作室…</div>`
    + `</div>`;
  doc.body.appendChild(modal);

  const onKeyDown = (ev: KeyboardEvent) => {
    const active = doc.activeElement as HTMLElement | null;
    const typing = active && (active.tagName === "TEXTAREA" || active.tagName === "INPUT" || active.tagName === "SELECT");
    if (ev.key === "Escape") {
      ev.preventDefault();
      closeSlideStudio(doc);
      return;
    }
    if (typing || !manifest) return;
    const total = manifest.pages?.length || 0;
    if (ev.key === "ArrowLeft" && currentPage > 1) {
      ev.preventDefault();
      currentPage -= 1;
      selectedElementId = "";
      renderShell();
    } else if (ev.key === "ArrowRight" && currentPage < total) {
      ev.preventDefault();
      currentPage += 1;
      selectedElementId = "";
      renderShell();
    }
  };
  doc.addEventListener("keydown", onKeyDown);
  (modal as HTMLElement & { __slideStudioCleanup?: () => void }).__slideStudioCleanup = () => {
    doc.removeEventListener("keydown", onKeyDown);
  };

  function currentPageObj(): SlidePageManifest | null {
    const pages = manifest?.pages || [];
    if (!pages.length) return null;
    return pages[Math.min(Math.max(currentPage - 1, 0), pages.length - 1)] || null;
  }

  function editableElements(page: SlidePageManifest | null): SlideElementManifest[] {
    if (!page?.elements) return [];
    return page.elements.filter((el) => Boolean(el.elementId));
  }

  function syncIframeSelection(iframe: HTMLIFrameElement): void {
    try {
      const idoc = iframe.contentDocument;
      if (!idoc) return;
      idoc.querySelectorAll<HTMLElement>("[data-element-id]").forEach((node) => {
        const isSel = selectedElementId && node.getAttribute("data-element-id") === selectedElementId;
        node.style.outline = isSel ? "3px solid #38bdf8" : "";
        node.style.outlineOffset = isSel ? "2px" : "";
        node.style.cursor = "pointer";
      });
    } catch {
      // Cross-origin or sandboxed fallback: keep inspector usable via dropdown.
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
          syncIframeSelection(iframe);
          renderInspector();
        });
      } catch {
        // Non-fatal
      }
    });
  }

  function renderInspector(): void {
    const panel = modal.querySelector<HTMLElement>("[data-studio-inspector]");
    if (!panel) return;
    const page = currentPageObj();
    const isEditable = manifest?.editable === true;
    const elements = editableElements(page);
    if (!selectedElementId && elements.length > 0) {
      const firstText = elements.find((e) => typeof e.text === "string" && e.text.trim().length > 0);
      selectedElementId = String(firstText?.elementId || elements[0].elementId || "");
    }
    const sel = elements.find((e) => e.elementId === selectedElementId) || null;
    const selStyle = sel?.style || {};

    if (!isEditable) {
      panel.innerHTML =
        `<div class="slide-studio-readonly-note">`
        + `<strong>只读模式</strong><p>该 PPTX 缺少 .pptd.json 可编辑清单，可下载或点击下方让 AI 重新编排为可在线编辑演示稿。</p>`
        + `</div>`;
      return;
    }

    const optsHtml = elements
      .map((el) => {
        const eid = String(el.elementId || "");
        const preview = (el.text || "").trim().replace(/\s+/g, " ").slice(0, 28);
        const label = `[${el.elementType || "el"}] ${eid}${preview ? ` — ${preview}` : ""}`;
        const selAttr = eid === selectedElementId ? " selected" : "";
        return `<option value="${escapeHtml(eid)}"${selAttr}>${escapeHtml(label)}</option>`;
      })
      .join("");

    const colorVal = safeHex(selStyle.color) || "";
    const fontSizeVal = typeof selStyle.fontSize === "number" ? String(selStyle.fontSize) : "";
    const isBold = selStyle.bold === true;
    const alignVal = String(selStyle.align || "left");
    const hasText = sel && (sel.elementType === "text" || typeof sel.text === "string");

    panel.innerHTML =
      `<div class="slide-studio-field">`
      + `<label class="slide-studio-label">选中页面元素（或直接点击左侧画布）</label>`
      + `<select class="slide-studio-select" data-studio-el-select>${optsHtml || `<option value="">（本页无可选元素）</option>`}</select>`
      + `</div>`
      + (sel && hasText
        ? `<div class="slide-studio-field">`
          + `<label class="slide-studio-label">文案内容</label>`
          + `<textarea class="slide-studio-textarea" rows="4" data-studio-el-text>${escapeHtml(String(sel.text || ""))}</textarea>`
          + `</div>`
          + `<div class="slide-studio-style-row">`
          + `<label class="slide-studio-mini-field"><span>字号</span><input type="number" min="10" max="120" step="1" class="slide-studio-input" data-studio-el-size value="${escapeHtml(fontSizeVal)}" placeholder="auto" /></label>`
          + `<label class="slide-studio-mini-field"><span>颜色</span><input type="text" class="slide-studio-input" data-studio-el-color value="${escapeHtml(colorVal)}" placeholder="#111827" /></label>`
          + `<label class="slide-studio-mini-field"><span>对齐</span><select class="slide-studio-select" data-studio-el-align>`
          + `<option value="left"${alignVal === "left" ? " selected" : ""}>左对齐</option>`
          + `<option value="center"${alignVal === "center" ? " selected" : ""}>居中</option>`
          + `<option value="right"${alignVal === "right" ? " selected" : ""}>右对齐</option>`
          + `</select></label>`
          + `<label class="slide-studio-check"><input type="checkbox" data-studio-el-bold${isBold ? " checked" : ""} /><span>加粗</span></label>`
          + `</div>`
          + `<div class="slide-studio-el-actions">`
          + `<button type="button" class="cinema-btn cinema-btn-secondary" data-studio-action="delete-el">🗑 删除此元素</button>`
          + `</div>`
        : (sel
          ? `<div class="slide-studio-readonly-note">当前选中 <code>${escapeHtml(String(sel.elementType || "element"))}</code>（${escapeHtml(String(sel.elementId || ""))}）。可删除或点击下方“让 AI 重绘本页”调整结构。</div>`
            + `<div class="slide-studio-el-actions"><button type="button" class="cinema-btn cinema-btn-secondary" data-studio-action="delete-el">🗑 删除此元素</button></div>`
          : ""))
      + `<div class="slide-studio-field slide-studio-notes-field">`
      + `<label class="slide-studio-label">🎙️ 演讲备注（写入 PPTX 备注栏，可直接一键转配音视频）</label>`
      + `<textarea class="slide-studio-textarea" rows="4" data-studio-notes placeholder="填写本页讲解词…">${escapeHtml(String(page?.notes || ""))}</textarea>`
      + `</div>`
      + `<div class="slide-studio-save-bar">`
      + `<button type="button" class="cinema-btn cinema-btn-primary" data-studio-action="save-page"${busy ? " disabled" : ""}>✓ 保存并重新导出 PPTX</button>`
      + `<button type="button" class="cinema-btn cinema-btn-secondary" data-studio-action="ai-rewrite-page">💬 让 AI 重绘本页</button>`
      + `</div>`;

    const selEl = panel.querySelector<HTMLSelectElement>("[data-studio-el-select]");
    selEl?.addEventListener("change", () => {
      selectedElementId = selEl.value;
      const iframe = modal.querySelector<HTMLIFrameElement>("[data-studio-iframe]");
      if (iframe) syncIframeSelection(iframe);
      renderInspector();
    });
  }

  function renderShell(): void {
    const shell = modal.querySelector<HTMLElement>(".slide-studio-shell");
    if (!shell || !manifest) return;
    const pages = manifest.pages || [];
    const total = pages.length || manifest.slide_count || 0;
    const activePage = currentPageObj();
    const downloadUrl = api.cinemaFileUrl(convId, deckPath);
    const pageHtmlUrl = api.cinemaSlidesPageHtmlUrl!(convId, deckPath, currentPage, iframeRev);
    const qaOk = manifest.pptx_qa?.ok !== false;
    const themes = Array.isArray(manifest.available_themes) ? manifest.available_themes : [];

    const themeChips = themes.slice(0, 8).map((th) => {
      const tid = String(th.id || "");
      if (!tid) return "";
      const active = manifest?.theme_preset === tid;
      const colors = th.colors || {};
      const dots = ["bg", "accent", "ink"]
        .map((k) => {
          const hex = safeHex(colors[k]);
          return hex ? `<span class="slides-swatch-dot" style="background:${hex}"></span>` : "";
        })
        .join("");
      return `<button type="button" class="slide-studio-theme-pill${active ? " active" : ""}"`
        + ` data-studio-action="apply-theme" data-theme-id="${escapeHtml(tid)}"`
        + `${busy || !manifest?.editable ? " disabled" : ""}>${dots}<span>${escapeHtml(th.name || th.label || tid)}</span></button>`;
    }).join("");

    const filmstripHtml = pages.map((pg, idx) => {
      const pNum = pg.page || idx + 1;
      const isCur = pNum === currentPage;
      const hasNotes = Boolean((pg.notes || "").trim());
      return `<button type="button" class="slide-studio-thumb${isCur ? " active" : ""}"`
        + ` data-studio-action="select-page" data-page="${pNum}">`
        + `<span class="slide-studio-thumb-num">${pNum}</span>`
        + `<span class="slide-studio-thumb-body">`
        + `<span class="slide-studio-thumb-title">${escapeHtml(pg.title || `Slide ${pNum}`)}</span>`
        + `<span class="slide-studio-thumb-meta">${escapeHtml([pg.layout || "", hasNotes ? "🎙️ 备注" : ""].filter(Boolean).join(" · "))}</span>`
        + `</span></button>`;
    }).join("");

    shell.innerHTML =
      `<div class="slide-studio-header">`
      + `<div class="slide-studio-title-group">`
      + `<span class="slide-studio-title">📊 ${escapeHtml(manifest.title || baseName(deckPath))}</span>`
      + `<span class="slides-meta-pill">${currentPage} / ${total || 1}</span>`
      + `<span class="av-qa-pill ${qaOk ? "av-qa-ok" : "av-qa-warn"}">${qaOk ? "✓ PPTX QA 通过" : "⚠ QA 告警"}</span>`
      + `</div>`
      + `<div class="slide-studio-header-actions">`
      + `<button type="button" class="cinema-btn cinema-btn-secondary" data-studio-action="to-narrated-video">🎙️ 用备注生成配音视频</button>`
      + `<a class="cinema-btn cinema-btn-secondary" href="${escapeHtml(downloadUrl)}" download="${escapeHtml(baseName(deckPath))}">⬇ 下载 PPTX</a>`
      + `<button type="button" class="cinema-btn cinema-btn-secondary" data-studio-action="close">关闭 (Esc)</button>`
      + `</div></div>`
      + (themeChips
        ? `<div class="slide-studio-theme-bar"><span class="slide-studio-theme-label">零消耗一键换肤：</span><div class="slide-studio-theme-list">${themeChips}</div></div>`
        : "")
      + `<div class="slide-studio-main">`
      + `<aside class="slide-studio-rail" aria-label="Slide pages">${filmstripHtml || `<div class="cinema-drawer-empty">无页面清单</div>`}</aside>`
      + `<section class="slide-studio-stage-wrap">`
      + `<div class="slide-studio-stage-toolbar">`
      + `<button type="button" class="cinema-btn cinema-btn-secondary" data-studio-action="prev-page"${currentPage <= 1 ? " disabled" : ""}>← 上一页</button>`
      + `<span class="slide-studio-page-caption">${escapeHtml(activePage?.title || `第 ${currentPage} 页`)}</span>`
      + `<button type="button" class="cinema-btn cinema-btn-secondary" data-studio-action="next-page"${currentPage >= total ? " disabled" : ""}>下一页 →</button>`
      + `</div>`
      + `<div class="slide-studio-canvas-frame">`
      + `<iframe class="slide-studio-iframe" data-studio-iframe sandbox="allow-same-origin"`
      + ` src="${escapeHtml(pageHtmlUrl)}" title="${escapeHtml(`Slide ${currentPage}`)}"></iframe>`
      + `</div></section>`
      + `<aside class="slide-studio-inspector" data-studio-inspector></aside>`
      + `</div>`;

    const iframe = shell.querySelector<HTMLIFrameElement>("[data-studio-iframe]");
    if (iframe) bindIframeCanvas(iframe);
    renderInspector();
  }

  async function submitPatch(payload: Record<string, unknown>, successMsg: string): Promise<void> {
    if (!api.cinemaSlidesPatch || busy) return;
    busy = true;
    try {
      const resp = await api.cinemaSlidesPatch({
        conv_id: convId,
        path: deckPath,
        ...payload,
      });
      const data = unwrap<{ manifest?: DeckManifest; ok?: boolean }>(resp);
      if (data?.manifest) {
        manifest = data.manifest;
      } else {
        const refreshed = unwrap<DeckManifest>(await api.cinemaSlidesManifest!(convId, deckPath));
        if (refreshed) manifest = refreshed;
      }
      iframeRev += 1;
      opts.showToast?.(successMsg, "success");
      opts.onDeckMutated?.();
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      opts.showToast?.(`更新 PPTX 失败：${msg}`, "error");
    } finally {
      busy = false;
      renderShell();
    }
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
      if (Number.isFinite(p) && p >= 1) {
        currentPage = p;
        selectedElementId = "";
        renderShell();
      }
      return;
    }
    if (action === "prev-page" && currentPage > 1) {
      ev.preventDefault();
      currentPage -= 1;
      selectedElementId = "";
      renderShell();
      return;
    }
    if (action === "next-page") {
      ev.preventDefault();
      const total = manifest?.pages?.length || 1;
      if (currentPage < total) {
        currentPage += 1;
        selectedElementId = "";
        renderShell();
      }
      return;
    }
    if (action === "apply-theme") {
      ev.preventDefault();
      const themeId = target.dataset.themeId || "";
      if (themeId) {
        void submitPatch({ theme_preset: themeId }, `已切换为主题「${themeId}」并重新导出 PPTX`);
      }
      return;
    }
    if (action === "delete-el" && selectedElementId) {
      ev.preventDefault();
      const targetId = selectedElementId;
      selectedElementId = "";
      void submitPatch(
        { page: currentPage, ops: [{ op: "delete", target: targetId }] },
        `已删除元素 ${targetId} 并重新导出 PPTX`,
      );
      return;
    }
    if (action === "save-page") {
      ev.preventDefault();
      const page = currentPageObj();
      const elements = editableElements(page);
      const sel = elements.find((e) => e.elementId === selectedElementId) || null;
      const ops: Record<string, unknown>[] = [];
      const textEl = modal.querySelector<HTMLTextAreaElement>("[data-studio-el-text]");
      const sizeEl = modal.querySelector<HTMLInputElement>("[data-studio-el-size]");
      const colorEl = modal.querySelector<HTMLInputElement>("[data-studio-el-color]");
      const alignEl = modal.querySelector<HTMLSelectElement>("[data-studio-el-align]");
      const boldEl = modal.querySelector<HTMLInputElement>("[data-studio-el-bold]");
      const notesEl = modal.querySelector<HTMLTextAreaElement>("[data-studio-notes]");

      if (sel?.elementId && textEl && textEl.value !== String(sel.text || "")) {
        ops.push({ op: "set_text", target: sel.elementId, text: textEl.value });
      }
      if (sel?.elementId && (sizeEl || colorEl || alignEl || boldEl)) {
        const stylePatch: Record<string, unknown> = {};
        const prev = sel.style || {};
        if (sizeEl && sizeEl.value.trim()) {
          const fs = Number(sizeEl.value.trim());
          if (Number.isFinite(fs) && fs >= 8 && fs <= 144 && fs !== prev.fontSize) {
            stylePatch.fontSize = fs;
          }
        }
        if (colorEl && safeHex(colorEl.value) && safeHex(colorEl.value) !== safeHex(prev.color)) {
          stylePatch.color = safeHex(colorEl.value);
        }
        if (alignEl && alignEl.value && alignEl.value !== (prev.align || "left")) {
          stylePatch.align = alignEl.value;
        }
        if (boldEl && boldEl.checked !== Boolean(prev.bold)) {
          stylePatch.bold = boldEl.checked;
        }
        if (Object.keys(stylePatch).length > 0) {
          ops.push({ op: "set_style", target: sel.elementId, style: stylePatch });
        }
      }
      const notesChanged = notesEl && notesEl.value !== String(page?.notes || "");
      const body: Record<string, unknown> = { page: currentPage };
      if (ops.length > 0) body.ops = ops;
      if (notesChanged) body.notes = notesEl!.value;
      if (!ops.length && !notesChanged) {
        opts.showToast?.("当前页面没有未保存的改动", "info");
        return;
      }
      void submitPatch(body, `已保存第 ${currentPage} 页并重新导出可编辑 PPTX`);
      return;
    }
    if (action === "ai-rewrite-page") {
      ev.preventDefault();
      const pgTitle = currentPageObj()?.title || `第 ${currentPage} 页`;
      closeSlideStudio(doc);
      opts.sendPrompt(
        `请使用 patch_slides 优化可编辑演示稿 ${deckPath} 的第 ${currentPage} 页（${pgTitle}）：提升视觉层次、精简文案并确保无溢出，然后重新导出 PPTX 并验证 pptx_qa。`,
      );
      return;
    }
    if (action === "to-narrated-video") {
      ev.preventDefault();
      closeSlideStudio(doc);
      opts.sendPrompt(
        `请读取可编辑演示稿 ${deckPath} 每页的演讲备注（notes）和页面结构，先用 cinema_cost_quote 给出 TTS 配音与背景音乐的预算报价（待我批准），批准后调用 generate_speech 合成带字幕的旁白音轨，并合成为带 WebVTT 字幕和自动闪避配乐的讲解视频 MP4。`,
      );
    }
  });

  try {
    const resp = await api.cinemaSlidesManifest(convId, deckPath);
    const loaded = unwrap<DeckManifest>(resp);
    if (!loaded || loaded.ok === false) {
      throw new Error("无法读取该 PPTX 清单");
    }
    manifest = loaded;
    const total = manifest.pages?.length || 1;
    currentPage = Math.min(Math.max(1, currentPage), total);
    renderShell();
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    const shell = modal.querySelector<HTMLElement>(".slide-studio-shell");
    if (shell) {
      shell.innerHTML =
        `<div class="slide-studio-header">`
        + `<span class="slide-studio-title">📊 ${escapeHtml(baseName(deckPath))}</span>`
        + `<button type="button" class="cinema-btn cinema-btn-secondary" data-studio-action="close">关闭 (Esc)</button>`
        + `</div>`
        + `<div class="slide-studio-loading">加载失败：${escapeHtml(msg)}</div>`;
    }
  }
}
