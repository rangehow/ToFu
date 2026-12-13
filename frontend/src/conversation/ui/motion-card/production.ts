/** Production, slides/PPTX, report, edit and version receipts. Projection only; no I/O or browser state. */
import type { MotionCardPorts, MotionPayload, MotionText } from "./contracts";
import { detailRow, section, list, escapeValue } from "./markup";

export interface DeliverableToolDisplayMeta {
  title: string;
  purpose: string;
  source: string;
}

export const DELIVERABLE_TOOL_META: Readonly<Record<string, DeliverableToolDisplayMeta>> = {
  slides_plan: {
    title: "Planned slide deck outline",
    purpose: "Structures audience, page budget, visual hierarchy, and slide cards before generating the editable PPTX.",
    source: "Slides",
  },
  slides_render: {
    title: "Generated editable PPTX deck",
    purpose: "Compiles the slide specification into a native editable PPTX and runs built-in pptx_qa layout checks.",
    source: "Slides",
  },
  slides_create: {
    title: "Generated editable PPTX deck",
    purpose: "Compiles the slide specification into a native editable PPTX and runs built-in pptx_qa layout checks.",
    source: "Slides",
  },
  slides_qa: {
    title: "Audited PPTX layout & packaging",
    purpose: "Verifies slide density, overflow, contrast, and OOXML packaging integrity on a generated presentation.",
    source: "Slides",
  },
  slides_import: {
    title: "Inspected existing PPTX structure",
    purpose: "Reads template metadata, slide geometry, shapes, and text runs from an existing PowerPoint package.",
    source: "Slides",
  },
};

function asObj(v: unknown): Record<string, unknown> {
  return v && typeof v === "object" && !Array.isArray(v) ? (v as Record<string, unknown>) : {};
}

function strVal(v: unknown): string {
  return typeof v === "string" ? v.trim() : "";
}

function baseName(filePath: string): string {
  const parts = filePath.replace(/\\/g, "/").split("/");
  return parts[parts.length - 1] || filePath;
}

function resolveConvId(ports?: MotionCardPorts): string {
  if (!ports || !ports.convId) return "";
  try {
    const raw = typeof ports.convId === "function" ? ports.convId() : ports.convId;
    return typeof raw === "string" ? raw.trim() : "";
  } catch {
    return "";
  }
}

function deliverableFileUrl(ports: MotionCardPorts | undefined, filePath: string): string {
  const convId = resolveConvId(ports);
  if (!filePath || !convId) return "";
  if (ports?.resolveCinemaFileUrl) {
    return ports.resolveCinemaFileUrl(convId, filePath);
  }
  return `/api/v4/motion/cinema/file?conv_id=${encodeURIComponent(convId)}&path=${encodeURIComponent(filePath)}`;
}

function safeHexColor(v: unknown): string {
  const raw = strVal(v);
  return /^#[0-9a-fA-F]{3,8}$/.test(raw) ? raw : "";
}

function renderPaletteSwatches(palette: unknown): string {
  const pal = asObj(palette);
  const keys = ["bg", "surface", "accent", "ink"];
  const dots = keys
    .map((k) => {
      const hex = safeHexColor(pal[k]);
      return hex
        ? `<span class="slides-swatch-dot" title="${escapeValue(`${k}: ${hex}`)}" style="background:${hex}"></span>`
        : "";
    })
    .filter(Boolean)
    .join("");
  return dots ? `<span class="slides-swatch-group" aria-hidden="true">${dots}</span>` : "";
}

function renderDeliverableDownloadCard(
  ports: MotionCardPorts | undefined,
  filePath: string,
  badge: string,
  downloadLabel: string,
  opts?: {
    editable?: boolean;
    slideCount?: number;
    themePreset?: string;
    palette?: unknown;
  },
): string {
  const url = deliverableFileUrl(ports, filePath);
  if (!url) return "";
  const name = baseName(filePath);
  const convId = resolveConvId(ports);
  const isPptx = filePath.toLowerCase().endsWith(".pptx");
  const swatches = renderPaletteSwatches(opts?.palette);
  const metaBits = [
    opts?.slideCount ? `${opts.slideCount} 页` : "",
    opts?.themePreset ? opts.themePreset : "",
    opts?.editable ? "可在线编辑" : "",
  ].filter(Boolean);
  const studioBtn = isPptx && convId
    ? `<button type="button" class="cinema-btn cinema-btn-primary" data-cinema-action="open-slide-studio"`
      + ` data-deck-path="${escapeValue(filePath)}" data-slide-page="1"`
      + ` data-conv-id="${escapeValue(convId)}">✨ 预览与在线编辑</button>`
    : "";
  const dlClass = studioBtn ? "cinema-btn cinema-btn-secondary" : "cinema-btn cinema-btn-primary";
  return `<div class="cinema-media-card cinema-media-doc">`
    + `<div class="cinema-media-meta slides-deliverable-head">`
    + `<div class="slides-deliverable-info">`
    + `<span class="cinema-doc-title"><strong>${escapeValue(badge)}</strong> ${escapeValue(name)}</span>`
    + (swatches || metaBits.length
      ? `<span class="slides-deliverable-sub">${swatches}${metaBits.map((b) => `<span class="slides-meta-pill">${escapeValue(b)}</span>`).join("")}</span>`
      : "")
    + `</div>`
    + `<div class="slides-deliverable-btns">`
    + studioBtn
    + `<a class="${dlClass}" href="${escapeValue(url)}" download="${escapeValue(name)}">${escapeValue(downloadLabel)}</a>`
    + `</div>`
    + `</div></div>`;
}

function renderSlideOutlineStrip(
  ports: MotionCardPorts | undefined,
  filePath: string,
  outline: unknown,
): string {
  if (!Array.isArray(outline) || !outline.length) return "";
  const convId = resolveConvId(ports);
  const cards = outline.slice(0, 16).map((item, idx) => {
    const obj = asObj(item);
    const pageNum = typeof obj.page === "number" ? obj.page : idx + 1;
    const title = strVal(obj.title || obj.heading) || `Slide ${pageNum}`;
    const layout = strVal(obj.layout || obj.pageType);
    const hasNotes = obj.has_notes === true || Boolean(strVal(obj.notes));
    const elCount = typeof obj.element_count === "number" ? obj.element_count : null;
    const meta = [layout, elCount != null ? `${elCount} 元素` : "", hasNotes ? "🎙️ 备注" : ""]
      .filter(Boolean)
      .join(" · ");
    if (filePath && convId) {
      return `<button type="button" class="slides-outline-card" data-cinema-action="open-slide-studio"`
        + ` data-deck-path="${escapeValue(filePath)}" data-slide-page="${escapeValue(String(pageNum))}"`
        + ` data-conv-id="${escapeValue(convId)}">`
        + `<span class="slides-outline-num">#${escapeValue(String(pageNum))}</span>`
        + `<span class="slides-outline-title">${escapeValue(title)}</span>`
        + (meta ? `<span class="slides-outline-meta">${escapeValue(meta)}</span>` : "")
        + `</button>`;
    }
    return `<div class="slides-outline-card">`
      + `<span class="slides-outline-num">#${escapeValue(String(pageNum))}</span>`
      + `<span class="slides-outline-title">${escapeValue(title)}</span>`
      + (meta ? `<span class="slides-outline-meta">${escapeValue(meta)}</span>` : "")
      + `</div>`;
  }).join("");
  return `<div class="slides-outline-strip" aria-label="Slide overview">${cards}</div>`;
}

function renderDeliverableQuickActions(actions: { label: string; prompt: string; primary?: boolean }[]): string {
  if (!actions.length) return "";
  const btns = actions
    .map((a) => {
      const cls = a.primary ? "cinema-btn cinema-btn-primary" : "cinema-btn cinema-btn-secondary";
      return `<button type="button" class="${cls}" data-cinema-action="quick-prompt"`
        + ` data-cinema-prompt="${escapeValue(a.prompt)}">${escapeValue(a.label)}</button>`;
    })
    .join("");
  return `<div class="cinema-quick-actions">${btns}</div>`;
}

export function renderSlidesPlan(p: MotionPayload, _text: MotionText): string {
  const raw = p as unknown as Record<string, unknown>;
  if (p.ok === false) {
    return `<div class="ptool-motion-li ptool-motion-err">${escapeValue(p.detail || "slide planning failed")}</div>`;
  }
  let rows = "";
  const topic = strVal(raw.topic || raw.title);
  if (topic) rows += detailRow("Topic", topic);
  const slidesArr = Array.isArray(raw.slides)
    ? raw.slides
    : (Array.isArray(raw.recommended_arc) ? raw.recommended_arc : (Array.isArray(raw.cards) ? raw.cards : []));
  const slideCount = raw.page_count ?? raw.slide_count ?? raw.pages ?? (slidesArr.length || undefined);
  if (slideCount != null) rows += detailRow("Slides", String(slideCount), true);
  if (raw.recommended_theme || raw.theme_preset || raw.theme || raw.style) {
    rows += detailRow("Theme", String(raw.recommended_theme || raw.theme_preset || raw.theme || raw.style), true);
  }
  if (Array.isArray(raw.size) && raw.size.length === 2) {
    rows += detailRow("Canvas", `${raw.size[0]}×${raw.size[1]}`, true);
  } else if (raw.canvas || raw.aspect_ratio) {
    rows += detailRow("Canvas", String(raw.canvas || raw.aspect_ratio), true);
  }
  if (Array.isArray(raw.material_cards) && raw.material_cards.length > 0) {
    rows += detailRow("Material cards", String(raw.material_cards.length), true);
  }
  const titles = slidesArr
    .map((s, idx) => {
      if (typeof s === "string") return `${idx + 1}. ${s}`;
      const obj = asObj(s);
      const t = strVal(obj.title || obj.heading || obj.headline || obj.purpose);
      const lay = strVal(obj.layout);
      return t ? `${idx + 1}. ${lay ? `[${lay}] ` : ""}${t}` : "";
    })
    .filter(Boolean);
  const outlineHtml = titles.length ? section("Slide outline", list(titles, "", 14)) : "";

  // Interactive curated theme preset picker so user can launch generation with any WCAG theme in 1 click.
  let presetsHtml = "";
  const presets = Array.isArray(raw.theme_presets) ? raw.theme_presets : [];
  if (presets.length > 0) {
    const chips = presets.slice(0, 8).map((presetVal) => {
      const obj = asObj(presetVal);
      const id = strVal(obj.id);
      if (!id) return "";
      const label = strVal(obj.name || obj.label) || id;
      const dots = renderPaletteSwatches(obj.colors || obj);
      const prompt = `请严格按照刚才的 slides_plan 规划，使用主题预设 theme_preset="${id}" 调用 produce_slides 生成可编辑 PPTX 演示稿，为每页撰写简洁演讲备注，并附带 pptx_qa 质检结果。`;
      return `<button type="button" class="slides-theme-chip" data-cinema-action="quick-prompt"`
        + ` data-cinema-prompt="${escapeValue(prompt)}">${dots}<span>${escapeValue(label)}</span></button>`;
    }).filter(Boolean).join("");
    if (chips) {
      presetsHtml = `<div class="slides-theme-picker">`
        + `<div class="ptool-motion-section-title">选择配色风格并一键生成可编辑 PPTX</div>`
        + `<div class="slides-theme-grid">${chips}</div></div>`;
    }
  }

  const actions = renderDeliverableQuickActions([
    {
      label: "⚡ 按此规划生成 PPTX",
      prompt: `请严格按照刚才的 slides_plan 规划调用 produce_slides 生成可编辑 PPTX 演示稿（附带演讲备注与 .pptd.json 可编辑清单），并附带 pptx_qa 质检结果。`,
      primary: true,
    },
    {
      label: "✂️ 精简页数",
      prompt: "请将这份 PPT 规划精简到更紧凑的页数，每页只保留一个核心结论后再生成 PPTX。",
    },
  ]);
  return rows + outlineHtml + presetsHtml + actions;
}

export function renderSlidesQa(p: MotionPayload, _text: MotionText, ports?: MotionCardPorts): string {
  const raw = p as unknown as Record<string, unknown>;
  const qa = asObj(raw.pptx_qa);
  const src = Object.keys(qa).length ? qa : raw;
  const passed = src.ok !== false && p.ok !== false;
  const deckPath = strVal(raw.path || raw.pptx_path || raw.out_path || raw.output_path);
  const slideCount = typeof (src.slide_count ?? src.slides ?? raw.slide_count) === "number"
    ? Number(src.slide_count ?? src.slides ?? raw.slide_count)
    : undefined;
  let head = "";
  if (deckPath && deckPath.toLowerCase().endsWith(".pptx")) {
    head = renderDeliverableDownloadCard(ports, deckPath, "📊 PPTX", "⬇ 下载 PPTX", {
      editable: raw.editable === true,
      slideCount,
      themePreset: strVal(raw.theme_preset),
      palette: raw.theme_colors || raw.palette,
    });
  }
  let rows = detailRow("QA status", passed ? "passed" : "issues found", true);
  if (slideCount != null) rows += detailRow("Slides", String(slideCount), true);
  if (raw.editable === true) rows += detailRow("Editable studio", "ready (.pptd.json sidecar)", true);
  if (raw.theme_preset) rows += detailRow("Theme preset", String(raw.theme_preset), true);
  if (deckPath) rows += detailRow("Deck", deckPath, true);
  const outlineHtml = renderSlideOutlineStrip(ports, deckPath, raw.pages_outline);
  const issues = Array.isArray(src.issues)
    ? src.issues
    : (Array.isArray(src.findings) ? src.findings : (Array.isArray(src.errors) ? src.errors : []));
  const issuesHtml = issues.length ? section("Findings", list(issues, "ptool-motion-err", 10)) : "";
  const warnings = Array.isArray(src.warnings) ? src.warnings : [];
  const warnHtml = warnings.length ? section("Warnings", list(warnings, "ptool-motion-warn", 8)) : "";
  const actions = !passed || issues.length > 0
    ? renderDeliverableQuickActions([
      {
        label: "🔧 自动修复排版问题",
        prompt: `请根据刚才 slides_qa 报告的排版问题使用 patch_slides 自动修复 ${deckPath || "对应演示稿"} 并重新导出 PPTX，复检通过后给我下载。`,
        primary: true,
      },
    ])
    : "";
  return head + outlineHtml + rows + issuesHtml + warnHtml + actions;
}

export function renderProduce(
  p: MotionPayload,
  text: MotionText,
  ports?: MotionCardPorts,
  toolName?: string,
): string {
  const raw = p as unknown as Record<string, unknown>;
  const outPath = strVal(raw.out_path || raw.output_path || raw.pptx_path || raw.pdf_path || raw.path);
  const isSlidesTool = toolName === "produce_slides" || toolName === "slides_render" || toolName === "slides_create";
  const isReportTool = toolName === "produce_report";
  if (p.ok === false || (!p.ok && !outPath)) {
    return `<div class="ptool-motion-li ptool-motion-err">${escapeValue(p.detail || text("motionRow.jobFailed", "job failed to start"))}</div>`;
  }
  let rows = "";
  if (p.task_id) rows += detailRow(text("motionRow.taskId", "Task"), String(p.task_id).slice(0, 20), true);
  if (p.topic) rows += detailRow(text("motionRow.topic", "Topic"), p.topic);
  if (p.direction) rows += detailRow(text("motionRow.direction", "Direction"), p.direction);
  if (p.visual_quality) rows += detailRow(text("motionRow.quality", "Quality"), p.visual_quality, true);
  if (p.depth) rows += detailRow(text("motionRow.depth", "Depth"), p.depth, true);
  if (p.deduped) rows += detailRow(text("motionRow.deduped", "Note"), text("motionRow.dedupedText", "joined the already-running job"));
  if (p.quality_hint) rows += `<div class="ptool-motion-li">${escapeValue(p.quality_hint)}</div>`;

  const qa = asObj(raw.pptx_qa);
  const slideCountNum = typeof (raw.slide_count ?? raw.page_count ?? raw.pages ?? qa.slide_count ?? qa.slides) === "number"
    ? Number(raw.slide_count ?? raw.page_count ?? raw.pages ?? qa.slide_count ?? qa.slides)
    : undefined;
  if (slideCountNum != null) rows += detailRow("Slides", String(slideCountNum), true);
  const editableStats = [
    typeof raw.total_editable_elements === "number" ? `${raw.total_editable_elements} 可编辑元素` : "",
    typeof raw.native_charts === "number" && raw.native_charts > 0 ? `${raw.native_charts} 原生图表` : "",
    typeof raw.native_tables === "number" && raw.native_tables > 0 ? `${raw.native_tables} 原生表格` : "",
    typeof raw.motion_enabled_pages === "number" && raw.motion_enabled_pages > 0 ? `${raw.motion_enabled_pages} 页动效` : "",
  ].filter(Boolean);
  if (editableStats.length > 0) rows += detailRow("Editable OOXML", editableStats.join(" · "), true);
  if (raw.theme_preset) rows += detailRow("Theme", String(raw.theme_preset), true);
  if (outPath) rows += detailRow("Output", outPath, true);
  if (Object.keys(qa).length > 0) {
    const qaIssues = Array.isArray(qa.issues) ? qa.issues : (Array.isArray(qa.errors) ? qa.errors : []);
    rows += detailRow("PPTX QA", qa.ok === false ? `${qaIssues.length || 1} issue(s)` : "passed", true);
    if (qaIssues.length > 0) {
      rows += section("QA findings", list(qaIssues, "ptool-motion-err", 8));
    }
  }

  let downloadHtml = "";
  let outlineHtml = "";
  let actionsHtml = "";
  if (isSlidesTool && outPath && outPath.toLowerCase().endsWith(".pptx")) {
    downloadHtml = renderDeliverableDownloadCard(ports, outPath, "📊 PPTX", "⬇ 下载 PPTX", {
      editable: raw.editable !== false,
      slideCount: slideCountNum,
      themePreset: strVal(raw.theme_preset),
      palette: raw.theme_colors || raw.palette,
    });
    outlineHtml = renderSlideOutlineStrip(ports, outPath, raw.pages_outline);
    actionsHtml = renderDeliverableQuickActions([
      {
        label: "🎙️ 转为配音视频",
        prompt: `请基于可编辑演示稿 ${outPath} 的每页内容与演讲备注，先用 cinema_cost_quote 给出 TTS 配音与背景音乐报价（待我批准），批准后调用 generate_speech 生成分段旁白与字幕，再合成为带字幕和自动闪避配乐的讲解视频 MP4。`,
      },
      {
        label: "🎨 零成本换风格",
        prompt: `请调用 restyle_slides 给演示稿 ${outPath} 换一套更高级克制的主题风格（如 executive_navy 或 warm_studio）并重新导出 PPTX。`,
      },
      {
        label: "✂️ 精简文案",
        prompt: `请使用 patch_slides 精简演示稿 ${outPath} 每页的文字密度，突出核心观点与数据指标后重新导出 PPTX。`,
      },
      {
        label: "🌐 翻成英文版",
        prompt: `请将演示稿 ${outPath} 完整翻译为地道英文商务版，保持排版不溢出并另存一份英文 PPTX。`,
      },
    ]);
  } else if (isReportTool) {
    if (outPath && outPath.toLowerCase().endsWith(".pdf")) {
      downloadHtml = renderDeliverableDownloadCard(ports, outPath, "📄 PDF", "⬇ 下载 PDF");
    }
    if (outPath || p.topic || p.task_id) {
      const refTarget = outPath || String(p.topic || "刚才的报告");
      actionsHtml = renderDeliverableQuickActions([
        {
          label: "📊 转为 PPT 演示稿",
          prompt: `请将 ${refTarget} 的核心洞察与数据提炼成一份 8–10 页可编辑 PPTX 演示稿（先 slides_plan 规划结构再 produce_slides 生成）。`,
        },
        {
          label: "🎬 转为配音宣传短片",
          prompt: `请基于 ${refTarget} 的核心亮点策划一条带旁白配音、字幕与卡点配乐的 15 秒宣传短片，先给出分镜脚本与 cinema_cost_quote 预算报价，等我批准后再生成。`,
        },
      ]);
    }
  }
  return downloadHtml + outlineHtml + rows + actionsHtml;
}

export function renderPatchSlides(p: MotionPayload, _text: MotionText, ports?: MotionCardPorts): string {
  const raw = p as unknown as Record<string, unknown>;
  if (!p.ok) {
    const errs = Array.isArray(p.errors) && p.errors.length ? p.errors : [p.detail];
    return errs.filter(Boolean).map((e) =>
      `<div class="ptool-motion-li ptool-motion-err">${escapeValue(String(e).slice(0, 300))}</div>`).join("");
  }
  const outPath = strVal(raw.out_path || raw.pptx_path || raw.path);
  const head = outPath && outPath.toLowerCase().endsWith(".pptx")
    ? renderDeliverableDownloadCard(ports, outPath, "📊 PPTX", "⬇ 下载最新 PPTX", {
        editable: true,
        slideCount: typeof raw.slide_count === "number" ? raw.slide_count : undefined,
      })
    : "";
  let rows = "";
  const changes = Array.isArray(p.changes) ? p.changes : [];
  for (const c of changes.slice(0, 12)) {
    const label = `${c.op} ${c.target || c.page_target || ""}`;
    const delta = c.before || c.after
      ? ` — ${c.before || ""} → ${c.after || ""}` : "";
    rows += `<div class="ptool-motion-li">${escapeValue((label + delta).slice(0, 240))}</div>`;
  }
  if (changes.length > 12) rows += `<div class="ptool-motion-li ptool-motion-more">… +${changes.length - 12} more</div>`;
  return head + rows;
}

export function renderEditVideo(p: MotionPayload, text: MotionText): string {
  if (!p.ok) {
    return `<div class="ptool-motion-li ptool-motion-err">${escapeValue(p.detail || text("motionRow.jobFailed", "job failed to start"))}</div>`;
  }
  let rows = "";
  if (p.scene_id) rows += detailRow(text("motionRow.scene", "Scene"), p.scene_id, true);
  if (p.edit_of) rows += detailRow(text("motionRow.editOf", "Video job"), String(p.edit_of).slice(0, 20), true);
  if (p.note) rows += `<div class="ptool-motion-li">${escapeValue(p.note)}</div>`;
  return rows;
}

export function renderRestyleSlides(p: MotionPayload, _text: MotionText, ports?: MotionCardPorts): string {
  const raw = p as unknown as Record<string, unknown>;
  if (!p.ok) {
    const errs = Array.isArray(p.errors) && p.errors.length ? p.errors : [p.detail];
    let rows = errs.filter(Boolean).map((e) =>
      `<div class="ptool-motion-li ptool-motion-err">${escapeValue(String(e).slice(0, 300))}</div>`).join("");
    const avail = Array.isArray(p.available_themes) ? p.available_themes : [];
    if (avail.length) rows += `<div class="ptool-motion-li">${escapeValue(avail.join(", "))}</div>`;
    return rows;
  }
  const outPath = strVal(raw.out_path || raw.pptx_path || raw.path);
  const head = outPath && outPath.toLowerCase().endsWith(".pptx")
    ? renderDeliverableDownloadCard(ports, outPath, "📊 PPTX", "⬇ 下载最新 PPTX", {
        editable: true,
        slideCount: typeof raw.slide_count === "number" ? raw.slide_count : undefined,
        themePreset: strVal(raw.theme_preset),
        palette: raw.theme_colors,
      })
    : "";
  const changes = Array.isArray(p.changes) ? p.changes : [];
  const rows = changes.map((c) => {
    const after = (c.after && typeof c.after === "object")
      ? Object.entries(c.after).map(([k, v]) => `${k}=${v}`).join(" ")
      : String(c.after || "");
    return `<div class="ptool-motion-li">${escapeValue(`${c.op} → ${after}`.slice(0, 240))}</div>`;
  }).join("");
  return head + rows;
}

export function renderRevert(p: MotionPayload, text: MotionText): string {
  if (!p.ok) {
    const errs = Array.isArray(p.errors) && p.errors.length ? p.errors : [p.detail];
    return errs.filter(Boolean).map((e) =>
      `<div class="ptool-motion-li ptool-motion-err">${escapeValue(String(e).slice(0, 300))}</div>`).join("");
  }
  let rows = "";
  if (p.version != null) rows += detailRow(text("motionRow.version", "Version"), `v${p.version}`, true);
  if (p.scene_id) rows += detailRow(text("motionRow.scene", "Scene"), p.scene_id, true);
  if (p.note) rows += `<div class="ptool-motion-li">${escapeValue(p.note)}</div>`;
  return rows;
}
