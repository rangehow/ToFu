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

function renderDeliverableDownloadCard(
  ports: MotionCardPorts | undefined,
  filePath: string,
  badge: string,
  downloadLabel: string,
): string {
  const url = deliverableFileUrl(ports, filePath);
  if (!url) return "";
  const name = baseName(filePath);
  return `<div class="cinema-media-card cinema-media-doc">`
    + `<div class="cinema-media-meta">`
    + `<span class="cinema-doc-title"><strong>${escapeValue(badge)}</strong> ${escapeValue(name)}</span>`
    + `<a class="cinema-btn cinema-btn-primary" href="${escapeValue(url)}" download="${escapeValue(name)}">${escapeValue(downloadLabel)}</a>`
    + `</div></div>`;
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
  const slidesArr = Array.isArray(raw.slides) ? raw.slides : (Array.isArray(raw.cards) ? raw.cards : []);
  const slideCount = raw.slide_count ?? raw.pages ?? (slidesArr.length || undefined);
  if (slideCount != null) rows += detailRow("Slides", String(slideCount), true);
  if (raw.theme || raw.style) rows += detailRow("Theme", String(raw.theme || raw.style), true);
  if (raw.canvas || raw.aspect_ratio) rows += detailRow("Canvas", String(raw.canvas || raw.aspect_ratio), true);
  const titles = slidesArr
    .map((s, idx) => {
      const obj = asObj(s);
      const t = strVal(obj.title || obj.heading || obj.headline);
      return t ? `${idx + 1}. ${t}` : "";
    })
    .filter(Boolean);
  const outlineHtml = titles.length ? section("Slide outline", list(titles, "", 12)) : "";
  const actions = renderDeliverableQuickActions([
    {
      label: "⚡ 按此规划生成 PPTX",
      prompt: `请严格按照刚才的 slides_plan 规划调用 produce_slides 生成可编辑 PPTX 演示稿，并附带 pptx_qa 质检结果。`,
      primary: true,
    },
    {
      label: "✂️ 精简页数",
      prompt: "请将这份 PPT 规划精简到更紧凑的页数，每页只保留一个核心结论后再生成 PPTX。",
    },
  ]);
  return rows + outlineHtml + actions;
}

export function renderSlidesQa(p: MotionPayload, _text: MotionText): string {
  const raw = p as unknown as Record<string, unknown>;
  const qa = asObj(raw.pptx_qa);
  const src = Object.keys(qa).length ? qa : raw;
  const passed = src.ok !== false && p.ok !== false;
  let rows = detailRow("QA status", passed ? "passed" : "issues found", true);
  if (src.slide_count != null) rows += detailRow("Slides", String(src.slide_count), true);
  if (raw.path || raw.out_path || raw.output_path) {
    rows += detailRow("Deck", String(raw.path || raw.out_path || raw.output_path), true);
  }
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
        prompt: "请根据刚才 slides_qa 报告的排版问题自动修复对应页面并重新导出 PPTX，复检通过后给我下载。",
        primary: true,
      },
    ])
    : "";
  return rows + issuesHtml + warnHtml + actions;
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
  const slideCount = raw.slide_count ?? raw.pages ?? qa.slide_count;
  if (slideCount != null) rows += detailRow("Slides", String(slideCount), true);
  if (outPath) rows += detailRow("Output", outPath, true);
  if (Object.keys(qa).length > 0) {
    const qaIssues = Array.isArray(qa.issues) ? qa.issues : (Array.isArray(qa.errors) ? qa.errors : []);
    rows += detailRow("PPTX QA", qa.ok === false ? `${qaIssues.length || 1} issue(s)` : "passed", true);
    if (qaIssues.length > 0) {
      rows += section("QA findings", list(qaIssues, "ptool-motion-err", 8));
    }
  }

  let downloadHtml = "";
  let actionsHtml = "";
  if (isSlidesTool && outPath && outPath.toLowerCase().endsWith(".pptx")) {
    downloadHtml = renderDeliverableDownloadCard(ports, outPath, "📊 PPTX", "⬇ 下载 PPTX");
    actionsHtml = renderDeliverableQuickActions([
      {
        label: "🎨 换一套风格",
        prompt: `请给刚生成的演示稿 ${outPath} 换一套更高级克制的视觉配色和排版风格并重新导出 PPTX。`,
      },
      {
        label: "✂️ 精简文案",
        prompt: `请精简演示稿 ${outPath} 每页的文字密度，突出核心观点与数据指标后重新导出 PPTX。`,
      },
      {
        label: "🌐 翻成英文版",
        prompt: `请将演示稿 ${outPath} 完整翻译为地道英文商务版，保持排版不溢出并另存一份英文 PPTX。`,
      },
      {
        label: "🔍 视觉巡检",
        prompt: `请对演示稿 ${outPath} 运行 slides_qa 检查是否存在文字溢出或对比度问题。`,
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
          label: "🎬 转为 15 秒宣传短片",
          prompt: `请基于 ${refTarget} 的核心亮点策划一条 15 秒电影级宣传短片，先给出分镜与 cinema_cost_quote 预算报价，等我批准后再生成。`,
        },
      ]);
    }
  }
  return downloadHtml + rows + actionsHtml;
}

export function renderPatchSlides(p: MotionPayload, text: MotionText): string {
  if (!p.ok) {
    const errs = Array.isArray(p.errors) && p.errors.length ? p.errors : [p.detail];
    return errs.filter(Boolean).map((e) =>
      `<div class="ptool-motion-li ptool-motion-err">${escapeValue(String(e).slice(0, 300))}</div>`).join("");
  }
  let rows = "";
  const changes = Array.isArray(p.changes) ? p.changes : [];
  for (const c of changes.slice(0, 12)) {
    const label = `${c.op} ${c.target || c.page_target || ""}`;
    const delta = c.before || c.after
      ? ` — ${c.before || ""} → ${c.after || ""}` : "";
    rows += `<div class="ptool-motion-li">${escapeValue((label + delta).slice(0, 240))}</div>`;
  }
  if (changes.length > 12) rows += `<div class="ptool-motion-li ptool-motion-more">… +${changes.length - 12} more</div>`;
  return rows;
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

export function renderRestyleSlides(p: MotionPayload, text: MotionText): string {
  if (!p.ok) {
    const errs = Array.isArray(p.errors) && p.errors.length ? p.errors : [p.detail];
    let rows = errs.filter(Boolean).map((e) =>
      `<div class="ptool-motion-li ptool-motion-err">${escapeValue(String(e).slice(0, 300))}</div>`).join("");
    const avail = Array.isArray(p.available_themes) ? p.available_themes : [];
    if (avail.length) rows += `<div class="ptool-motion-li">${escapeValue(avail.join(", "))}</div>`;
    return rows;
  }
  const changes = Array.isArray(p.changes) ? p.changes : [];
  return changes.map((c) => {
    const after = (c.after && typeof c.after === "object")
      ? Object.entries(c.after).map(([k, v]) => `${k}=${v}`).join(" ")
      : String(c.after || "");
    return `<div class="ptool-motion-li">${escapeValue(`${c.op} → ${after}`.slice(0, 240))}</div>`;
  }).join("");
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
