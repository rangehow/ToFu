/** Pure presentation renderers for Cinema Director, visual inspection, candidate tasting,
 * and pre-spend budget-quote tool receipts. Zero DOM, listener, cache, or network work.
 * Interactive controls emit declarative `data-cinema-action` hooks handled by
 * `cinema-director/controller.ts`.
 */
import type { MotionCardPorts, MotionPayload } from "./contracts";
import { detailRow, escapeValue, list, section } from "./markup";
import {
  renderUnifiedMediaCardHtml,
  type UnifiedMediaCardModel,
} from "../../../features/media-studio/media-card";

export interface CinemaToolDisplayMeta {
  title: string;
  purpose: string;
  source: string;
}

const CINEMA_META_ROWS: Readonly<Record<string, readonly [string, string, string]>> = {
  inspect_image: ["Inspected an image visually", "Transforms and attaches a workspace image to vision context.", "Vision"],
  inspect_video: ["Inspected a video contact sheet", "Samples frames into an annotated cadence sheet for vision.", "Vision"],
  cinema_analyze_reference: ["Analyzed film forensics & rules", "Extracts shot pacing, motion, anchor IQR, Lab flips, and glitches.", "Cinema"],
  cinema_lock_anchor: ["Locked geometric anchor across plates", "Solves subpixel anchor framing across plates to eliminate cut jump.", "Cinema"],
  cinema_prepare_first_frame: ["Prepared locked I2V first frame", "Warps a plate into an anchor-locked first-frame PNG with SHA-256.", "Cinema"],
  cinema_check_clip: ["Checked clip cadence & anchor drift", "Detects 30→24 drop-frame judder, speed drift, and anchor drift.", "Cinema"],
  cinema_retime_clip: ["Retimed clip via dense optical flow", "Rebuilds even 24fps frames and self-verifies cadence.", "Cinema"],
  cinema_render_cutlist: ["Rendered versioned cinema cut-list", "Composites shots, ducked narration+BGM, subtitles, and A/V QA.", "Cinema"],
  cinema_mux_av: ["Muxed audio & subtitles onto video", "Attaches narration, ducked BGM, and captions onto MP4.", "Cinema"],
  cinema_compare_versions: ["Rendered A/B version comparison", "Composites previous vs current cuts (stacked or side-by-side) with optional audio and motion bars.", "Cinema"],
  cinema_compose_showcase: ["Composed split-screen showcase video", "Streams Process-vs-Output split-screen panels, live video segments, HUD overlays, and audio.", "Cinema"],
  cinema_audio_analyze: ["Analyzed audio stem / cut sync", "Pure-Rust FFT/YIN analysis for key, BPM, and cut-to-onset sync.", "Audio"],
  cinema_score_render: ["Rendered cut-synced multi-bus score", "Assembles motion-audio-v2 stems with EQ, reverb, and loudnorm.", "Audio"],
  cinema_cost_quote: ["Quoted media generation cost", "Computes itemised USD cost, retry ceiling, and quote_hash.", "Budget"],
  cinema_taste_summary: ["Summarized candidate taste ratings", "Correlates liked vs rejected plates into director guidance.", "Tasting"],
  cinema_blender_render: ["Rendered headless Blender 3D frames", "Runs headless Blender to output deterministic PNG sequences.", "3D"],
  generate_image: ["Generated image plate (budget-gated)", "Generates T2I/I2I plates after verifying spend approval.", "Media"],
  generate_video: ["Generated video clip (budget-gated)", "Generates I2V/T2V clips after verifying spend approval.", "Media"],
  generate_music: ["Generated music soundtrack (budget-gated)", "Generates full tracks or instrumental scores via any unlocked subscription.", "Music"],
  generate_audio_stem: ["Generated solo audio stem (budget-gated)", "Generates a solo music stem after verifying spend approval.", "Audio"],
  generate_speech: ["Synthesized narration voiceover & subtitles", "Cached multi-segment TTS WAV with synced SRT/VTT captions.", "Voiceover"],
  slides_to_video: ["Rendered narrated slide video", "One-step PPTX-to-MP4 with cached frames/TTS, vector captions, ducked BGM, and -14 LUFS.", "Video"],
};

export const CINEMA_TOOL_META: Readonly<Record<string, CinemaToolDisplayMeta>> = Object.fromEntries(
  Object.entries(CINEMA_META_ROWS).map(([k, [title, purpose, source]]) => [k, { title, purpose, source }]),
);

const TASTE_TAG_CHIPS: readonly { id: string; label: string }[] = [
  { id: "moving", label: "动感好" },
  { id: "clean_composition", label: "构图稳" },
  { id: "clean_sky", label: "干净" },
  { id: "cluttered", label: "杂乱" },
  { id: "needs_regen", label: "重绘" },
];

export function asObj(v: unknown): Record<string, unknown> {
  return v && typeof v === "object" && !Array.isArray(v) ? (v as Record<string, unknown>) : {};
}

export function numStr(v: unknown, digits = 2, suffix = ""): string {
  return typeof v === "number" && Number.isFinite(v) ? `${v.toFixed(digits)}${suffix}` : "";
}

export function strVal(v: unknown): string {
  return typeof v === "string" ? v.trim() : "";
}

export function resolveConvId(ports?: MotionCardPorts): string {
  if (!ports || !ports.convId) return "";
  try {
    const raw = typeof ports.convId === "function" ? ports.convId() : ports.convId;
    return typeof raw === "string" ? raw.trim() : "";
  } catch {
    return "";
  }
}

export function cinemaFileUrl(ports: MotionCardPorts | undefined, filePath: unknown): string {
  const clean = strVal(filePath);
  const convId = resolveConvId(ports);
  if (!clean || !convId) return "";
  if (ports?.resolveCinemaFileUrl) {
    return ports.resolveCinemaFileUrl(convId, clean);
  }
  return `/api/v4/motion/cinema/file?conv_id=${encodeURIComponent(convId)}&path=${encodeURIComponent(clean)}`;
}

function mediaKindFromPath(filePath: string): "image" | "video" | "audio" | "" {
  const lower = filePath.toLowerCase();
  if (/\.(png|jpe?g|webp|gif)$/.test(lower)) return "image";
  if (/\.(mp4|webm|mov)$/.test(lower)) return "video";
  if (/\.(wav|mp3|m4a)$/.test(lower)) return "audio";
  return "";
}

export function baseName(filePath: string): string {
  const parts = filePath.replace(/\\/g, "/").split("/");
  return parts[parts.length - 1] || filePath;
}

export interface QuickActionSpec {
  label: string;
  intent: string;
  params?: Record<string, unknown>;
  displayLabel?: string;
  primary?: boolean;
}

export function renderQuickActions(actions: QuickActionSpec[]): string {
  if (!actions.length) return "";
  const btns = actions
    .map((a) => {
      const cls = a.primary ? "cinema-btn cinema-btn-primary" : "cinema-btn cinema-btn-secondary";
      const paramsAttr = a.params
        ? ` data-cinema-params="${escapeValue(JSON.stringify(a.params))}"`
        : "";
      const labelAttr = a.displayLabel
        ? ` data-cinema-label="${escapeValue(a.displayLabel)}"`
        : ` data-cinema-label="${escapeValue(a.label)}"`;
      return `<button type="button" class="${cls}" data-cinema-action="submit-intent"`
        + ` data-cinema-intent="${escapeValue(a.intent)}"${paramsAttr}${labelAttr}>${escapeValue(a.label)}</button>`;
    })
    .join("");
  return `<div class="cinema-quick-actions">${btns}</div>`;
}

export function renderMediaPreview(
  ports: MotionCardPorts | undefined,
  filePath: unknown,
  caption: string,
  expectedKind?: "image" | "video" | "audio",
  subtitleVttPath?: unknown,
): string {
  const clean = strVal(filePath);
  if (!clean) return "";
  const kind = expectedKind || mediaKindFromPath(clean);
  if (!kind) return "";
  const url = cinemaFileUrl(ports, clean);
  if (!url) return "";
  const escUrl = escapeValue(url);
  const escCap = escapeValue(caption || baseName(clean));
  if (kind === "image") {
    return `<div class="cinema-media-card cinema-media-image">`
      + `<img class="cinema-preview-img" src="${escUrl}" alt="${escCap}" loading="lazy"`
      + ` data-cinema-action="zoom" data-cinema-src="${escUrl}" data-cinema-caption="${escCap}" />`
      + `<div class="cinema-media-meta"><span>${escCap}</span>`
      + `<button type="button" class="cinema-link-btn" data-cinema-action="zoom" data-cinema-src="${escUrl}" data-cinema-caption="${escCap}">放大查看</button>`
      + `</div></div>`;
  }
  if (kind === "video") {
    const vttUrl = subtitleVttPath ? cinemaFileUrl(ports, subtitleVttPath) : "";
    const trackHtml = vttUrl
      ? `<track kind="subtitles" srclang="zh" label="字幕" src="${escapeValue(vttUrl)}" default />`
      : "";
    return `<div class="cinema-media-card cinema-media-video">`
      + `<video class="cinema-preview-video" src="${escUrl}" controls playsinline preload="metadata" crossorigin="use-credentials">${trackHtml}</video>`
      + `<div class="cinema-media-meta"><span>${escCap}</span>`
      + `<span class="cinema-media-meta-links">`
      + `<button type="button" class="cinema-link-btn" data-cinema-action="zoom-video" data-cinema-src="${escUrl}"`
      + ` data-video-path="${escapeValue(clean)}"`
      + (vttUrl ? ` data-cinema-vtt="${escapeValue(vttUrl)}"` : "")
      + ` data-cinema-caption="${escCap}">⛶ 影院放大</button>`
      + (vttUrl ? `<a class="cinema-media-dl" href="${escapeValue(vttUrl)}" download="${escapeValue(baseName(strVal(subtitleVttPath)))}">字幕 VTT</a>` : "")
      + `<a class="cinema-media-dl" href="${escUrl}" download="${escapeValue(baseName(clean))}">下载视频</a>`
      + `</span></div></div>`;
  }
  return `<div class="cinema-media-card cinema-media-audio">`
    + `<audio class="cinema-preview-audio" src="${escUrl}" controls preload="metadata"></audio>`
    + `<div class="cinema-media-meta"><span>${escCap}</span>`
    + `<a class="cinema-media-dl" href="${escUrl}" download="${escapeValue(baseName(clean))}">下载音频</a>`
    + `</div></div>`;
}

function qaPill(ok: boolean, label: string): string {
  return `<span class="av-qa-pill ${ok ? "av-qa-ok" : "av-qa-warn"}">${label}</span>`;
}

function renderAvQaStrip(raw: Record<string, unknown>): string {
  const avQa = asObj(raw.av_qa);
  const audioQa = asObj(raw.audio_qa);
  const pills: string[] = [];
  if (Object.keys(avQa).length > 0) {
    if (avQa.has_audio === true) {
      const codec = strVal(avQa.audio_codec).toUpperCase() || "AAC";
      const sr = typeof avQa.audio_sample_rate === "number" ? `${Math.round(avQa.audio_sample_rate / 1000)}kHz` : "";
      pills.push(qaPill(true, `🔊 含音轨 ${escapeValue([codec, sr].filter(Boolean).join(" · "))}`));
    } else if (avQa.has_audio === false) {
      pills.push(qaPill(false, "🔇 无音轨"));
    }
    if (typeof avQa.sync_delta_s === "number" && Number.isFinite(avQa.sync_delta_s)) {
      const ms = Math.round(Math.abs(avQa.sync_delta_s) * 1000);
      pills.push(qaPill(ms <= 120, `⏱️ 音画差 ${ms}ms`));
    }
  }
  if (raw.subtitle_vtt_path) pills.push(qaPill(true, "💬 WebVTT 字幕"));
  else if (raw.subtitles_burned === true) pills.push(qaPill(true, "💬 字幕已烧录"));
  if (typeof audioQa.integrated_lufs === "number" && Number.isFinite(audioQa.integrated_lufs)) {
    pills.push(qaPill(audioQa.is_silent !== true, `🎚️ ${audioQa.integrated_lufs.toFixed(1)} LUFS`));
  } else if (typeof audioQa.rms_dbfs === "number" && Number.isFinite(audioQa.rms_dbfs)) {
    pills.push(qaPill(audioQa.is_silent !== true, `🎚️ ${audioQa.rms_dbfs.toFixed(1)} dBFS`));
  }
  const ducked = Array.isArray(audioQa.ducked_buses) ? audioQa.ducked_buses.map(String) : [];
  if (ducked.length > 0) pills.push(qaPill(true, `🦆 自动闪避 ${escapeValue(ducked.join(", "))}`));
  if (raw.typography_engine === "chromium_truetype_vector") pills.push(qaPill(true, "🔤 TrueType 矢量字幕"));
  if (raw.budget_mode === "zero_cost_local") pills.push(qaPill(true, "⚡ 零成本本地"));
  return pills.length ? `<div class="av-qa-strip">${pills.join("")}</div>` : "";
}



function renderBudgetApprovalBar(raw: Record<string, unknown>, ports?: MotionCardPorts): string {
  const quoteHash = strVal(raw.quote_hash);
  if (!quoteHash) return "";
  const ceiling = typeof raw.retry_ceiling_usd === "number" && Number.isFinite(raw.retry_ceiling_usd)
    ? raw.retry_ceiling_usd
    : (typeof raw.base_total_usd === "number" && Number.isFinite(raw.base_total_usd) ? raw.base_total_usd : 1.0);
  const explicitCap = typeof raw.budget_cap_usd === "number" && Number.isFinite(raw.budget_cap_usd)
    ? raw.budget_cap_usd
    : Math.max(ceiling, 0.1);
  const defaultCap = Math.max(explicitCap, 0.05).toFixed(2);
  const projectDir = strVal(raw.project_dir);
  const convId = resolveConvId(ports);
  const hasCheaper = Array.isArray(raw.cheaper_alternatives) && raw.cheaper_alternatives.length > 0;
  return `<div class="cinema-approval-bar" data-cinema-quote-bar data-quote-hash="${escapeValue(quoteHash)}"`
    + ` data-project-dir="${escapeValue(projectDir)}" data-conv-id="${escapeValue(convId)}">`
    + `<label class="cinema-cap-label">批准上限 ($ USD)`
    + `<input type="number" step="0.05" min="0.01" class="cinema-cap-input" data-cinema-cap value="${escapeValue(defaultCap)}" />`
    + `</label>`
    + `<button type="button" class="cinema-btn cinema-btn-primary" data-cinema-action="approve-quote"`
    + ` data-quote-hash="${escapeValue(quoteHash)}" data-project-dir="${escapeValue(projectDir)}"`
    + ` data-base-usd="${escapeValue(numStr(raw.base_total_usd, 4) || defaultCap)}">✓ 批准预算并继续</button>`
    + (hasCheaper
      ? `<button type="button" class="cinema-btn cinema-btn-secondary" data-cinema-action="use-cheaper"`
        + ` data-quote-hash="${escapeValue(quoteHash)}">切换更便宜模型</button>`
      : "")
    + `<span class="cinema-approval-status" data-cinema-status></span>`
    + `</div>`;
}

function renderTastingGrid(raw: Record<string, unknown>, ports?: MotionCardPorts): string {
  const records = asObj(raw.records);
  const entries = Object.entries(records);
  if (!entries.length) return "";
  const lowConf = new Set(
    Array.isArray(raw.low_confidence_plates) ? raw.low_confidence_plates.map((x) => String(x)) : [],
  );
  const projectDir = strVal(raw.project_dir);
  const convId = resolveConvId(ports);

  const cards = entries
    .map(([plateName, recVal]) => {
      const rec = asObj(recVal);
      const platePath = strVal(rec.path || rec.plate_path);
      const url = cinemaFileUrl(ports, platePath);
      const isLow = lowConf.has(plateName);
      const confText = typeof rec.confidence === "number" && Number.isFinite(rec.confidence)
        ? `${Math.round(rec.confidence * 100)}%`
        : "";
      const thumbHtml = url
        ? `<img class="cinema-taste-thumb" src="${escapeValue(url)}" alt="${escapeValue(plateName)}" loading="lazy"`
          + ` data-cinema-action="zoom" data-cinema-src="${escapeValue(url)}" data-cinema-caption="${escapeValue(plateName)}" />`
        : `<div class="cinema-taste-thumb-placeholder">${escapeValue(plateName)}</div>`;
      const chips = TASTE_TAG_CHIPS.map(
        (tag) => `<button type="button" class="cinema-tag-chip" data-cinema-action="toggle-tag"`
          + ` data-tag="${escapeValue(tag.id)}" aria-pressed="false">${escapeValue(tag.label)}</button>`,
      ).join("");
      return `<div class="cinema-taste-item${isLow ? " cinema-taste-low" : ""}" data-cinema-plate="${escapeValue(plateName)}">`
        + thumbHtml
        + `<div class="cinema-taste-head">`
        + `<span class="cinema-taste-name">${escapeValue(plateName)}</span>`
        + (confText ? `<span class="cinema-taste-conf">${escapeValue(confText)}</span>` : "")
        + `</div>`
        + `<div class="cinema-taste-verdicts">`
        + `<button type="button" class="cinema-verdict-btn" data-cinema-action="rate-plate" data-verdict="like" aria-pressed="false">👍 留用</button>`
        + `<button type="button" class="cinema-verdict-btn" data-cinema-action="rate-plate" data-verdict="reject" aria-pressed="false">👎 淘汰</button>`
        + `</div>`
        + `<div class="cinema-taste-tags">${chips}</div>`
        + `</div>`;
    })
    .join("");

  return `<div class="cinema-taste-panel" data-cinema-taste-form data-project-dir="${escapeValue(projectDir)}"`
    + ` data-conv-id="${escapeValue(convId)}">`
    + `<div class="ptool-motion-section-title">候选画面品鉴（点选留用/淘汰与特征标签）</div>`
    + `<div class="cinema-taste-grid">${cards}</div>`
    + `<div class="cinema-taste-footer">`
    + `<button type="button" class="cinema-btn cinema-btn-primary" data-cinema-action="submit-taste">提交品鉴结果给导演</button>`
    + `<span class="cinema-approval-status" data-cinema-taste-status></span>`
    + `</div></div>`;
}

export function renderCinemaReceipt(
  toolName: string,
  p: MotionPayload,
  ports?: MotionCardPorts,
): string {
  const raw = p as unknown as Record<string, unknown>;
  const rows: string[] = [];

  if (toolName === "inspect_image") {
    const sw = raw.source_width, sh = raw.source_height;
    const ow = raw.output_width, oh = raw.output_height;
    if (sw != null && sh != null) rows.push(detailRow("Source", `${sw}×${sh}`, true));
    if (ow != null && oh != null) rows.push(detailRow("Inspected", `${ow}×${oh}`, true));
    if (raw.path) rows.push(detailRow("Path", raw.path, true));
    if (raw.anchor_y != null) rows.push(detailRow("Anchor line", `${(Number(raw.anchor_y) * 100).toFixed(1)}%`, true));
    if (raw.attached_for_vision === true) rows.push(detailRow("Vision", "attached to model context"));
    return renderMediaPreview(ports, raw.path, `Inspect: ${baseName(strVal(raw.path))}`, "image") + rows.join("");
  }

  if (toolName === "inspect_video") {
    const cad = asObj(raw.cadence);
    if (raw.path) rows.push(detailRow("Path", raw.path, true));
    if (raw.total_frames != null) rows.push(detailRow("Frames", `${raw.total_frames} (${numStr(raw.duration_s, 2, "s")})`, true));
    if (cad.status) rows.push(detailRow("Cadence", `${cad.status} (max ratio ${numStr(cad.max_phase_ratio, 3)})`, true));
    if (raw.attached_for_vision === true) rows.push(detailRow("Vision", "contact sheet attached"));
    const sheet = renderMediaPreview(ports, raw.contact_sheet || raw.sheet_path, "Video Contact Sheet", "image");
    return sheet + rows.join("");
  }

  if (toolName === "cinema_cost_quote") {
    const totalsByCur = asObj(raw.totals_by_currency);
    const ceilingsByCur = asObj(raw.retry_ceilings_by_currency);
    const hasCny = typeof totalsByCur.CNY === "number" && Number.isFinite(totalsByCur.CNY);
    if (raw.usd_equivalent_known === false && hasCny) {
      rows.push(detailRow("Base estimate", `¥${numStr(totalsByCur.CNY, 2)} CNY`, true));
      if (typeof ceilingsByCur.CNY === "number") {
        rows.push(detailRow("Retry ceiling", `¥${numStr(ceilingsByCur.CNY, 2)} CNY (${raw.retry_multiplier ?? 1.5}×)`, true));
      }
    } else {
      rows.push(detailRow("Base estimate", `$${numStr(raw.base_total_usd, 4)} USD`, true));
      rows.push(detailRow("Retry ceiling", `$${numStr(raw.retry_ceiling_usd, 4)} USD (${raw.retry_multiplier ?? 1.5}×)`, true));
      if (hasCny) {
        rows.push(detailRow("Native CNY", `¥${numStr(totalsByCur.CNY, 2)} CNY`, true));
      }
    }
    if (raw.budget_cap_usd != null) rows.push(detailRow("Budget cap", `$${numStr(raw.budget_cap_usd, 2)} USD`, true));
    if (raw.exceeds_budget_cap === true) rows.push(detailRow("Cap warning", "exceeds budget_cap_usd"));
    if (raw.pricing_known === false) rows.push(detailRow("Pricing", "unverified model — confirm provider rate"));
    if (raw.quote_hash) rows.push(detailRow("Quote hash", String(raw.quote_hash).slice(0, 16), true));
    const items = Array.isArray(raw.items)
      ? raw.items.map((it) => {
          const obj = asObj(it);
          const sub = obj.subtotal_usd != null
            ? `$${numStr(obj.subtotal_usd, 4)}`
            : (obj.native_subtotal != null
              ? `${obj.native_currency === "CNY" ? "¥" : ""}${numStr(obj.native_subtotal, 2)} ${obj.native_currency ?? ""}`.trim()
              : "待确认");
          const dur = obj.duration_s != null ? ` · ${obj.duration_s}s` : "";
          return `${obj.creator_id ?? ""}/${obj.model_id ?? ""} ×${obj.count ?? 1}${dur} → ${sub}`;
        })
      : [];
    const alts = Array.isArray(raw.cheaper_alternatives)
      ? raw.cheaper_alternatives.map((a) => {
          const obj = asObj(a);
          const alt = asObj(obj.alternative);
          const priceStr = alt.unit_price_usd != null
            ? `$${alt.unit_price_usd}`
            : (alt.unit_price != null ? `${alt.currency === "CNY" ? "¥" : ""}${alt.unit_price} ${alt.currency ?? ""}`.trim() : "?");
          return `${obj.for_model ?? ""} → ${alt.creator_id ?? ""}/${alt.model_id ?? ""} (${priceStr}/${alt.unit ?? "unit"})`;
        })
      : [];
    return rows.join("")
      + section("Line items", list(items, "", 10))
      + section("Cheaper verified options", list(alts, "ptool-motion-hint", 6))
      + renderBudgetApprovalBar(raw, ports);
  }

  if (toolName === "cinema_taste_summary") {
    rows.push(detailRow("Ratings", `${raw.liked ?? 0} liked · ${raw.rejected ?? 0} rejected · ${raw.neutral ?? 0} neutral`, true));
    rows.push(detailRow("Motion preference", `moving ${numStr(Number(raw.moving_like_rate ?? 0) * 100, 0, "%")} vs static ${numStr(Number(raw.static_like_rate ?? 0) * 100, 0, "%")}`, true));
    const likedTags = Array.isArray(raw.liked_tags)
      ? raw.liked_tags.map((t) => `${asObj(t).tag} (${asObj(t).count})`) : [];
    const rejTags = Array.isArray(raw.rejected_tags)
      ? raw.rejected_tags.map((t) => `${asObj(t).tag} (${asObj(t).count})`) : [];
    return rows.join("")
      + section("Director guidance", list(raw.director_guidance, "ptool-motion-hint", 6))
      + section("Liked traits", list(likedTags, "", 8))
      + section("Avoid traits", list(rejTags, "ptool-motion-warn", 8));
  }

  if (toolName === "cinema_lock_anchor") {
    rows.push(detailRow("Plates locked", raw.count, true));
    rows.push(detailRow("Raw crest IQR", numStr(raw.raw_crest_iqr_pct, 2, "%"), true));
    rows.push(detailRow("Locked crest IQR", numStr(raw.locked_crest_iqr_pct, 2, "%"), true));
    if (raw.lock_json) rows.push(detailRow("Lock file", raw.lock_json, true));
    const sheet = renderMediaPreview(ports, raw.contact_sheet || raw.sheet_path, "Anchor Lock Contact Sheet", "image");
    return sheet
      + rows.join("")
      + section("Low-confidence plates", list(raw.low_confidence_plates, "ptool-motion-warn", 8))
      + renderTastingGrid(raw, ports);
  }

  if (toolName === "cinema_prepare_first_frame") {
    rows.push(detailRow("Plate", raw.plate, true));
    rows.push(detailRow("Output", raw.output_path, true));
    rows.push(detailRow("Size", `${raw.width ?? "?"}×${raw.height ?? "?"} (shift_only=${String(raw.shift_only ?? false)})`, true));
    if (raw.framing_binding_digest) rows.push(detailRow("Binding SHA-256", String(raw.framing_binding_digest).slice(0, 16), true));
    return renderMediaPreview(ports, raw.output_path, `Locked First Frame: ${strVal(raw.plate)}`, "image") + rows.join("");
  }

  if (toolName === "cinema_check_clip" || toolName === "cinema_retime_clip") {
    const cad = asObj(raw.cadence ?? asObj(raw.outcome).post_cadence);
    if (cad.status) rows.push(detailRow("Cadence", `${cad.status} (max ratio ${numStr(cad.max_phase_ratio, 3)})`, true));
    if (cad.jump_frame_mod4 != null) rows.push(detailRow("Jump phase mod4", cad.jump_frame_mod4, true));
    if (raw.max_crest_drift_pct != null) rows.push(detailRow("Max crest drift", numStr(raw.max_crest_drift_pct, 2, "%"), true));
    const outcome = asObj(raw.outcome);
    if (outcome.verified_even != null) rows.push(detailRow("Verified even", String(outcome.verified_even), true));
    if (raw.output_dir) rows.push(detailRow("Frames dir", raw.output_dir, true));
    if (cad.recommendation) rows.push(detailRow("Action", cad.recommendation));
    const sheet = renderMediaPreview(ports, raw.contact_sheet || raw.sheet_path, "Clip Cadence Sheet", "image");
    const actions: QuickActionSpec[] = [];
    if (toolName === "cinema_check_clip" && (cad.status === "drop_frame_judder" || cad.status === "speed_drift")) {
      const clipPath = strVal(raw.clip_path || raw.path);
      const mode = cad.status === "drop_frame_judder" ? "drop_frame" : "even_speed";
      actions.push({
        label: "⚡ 一键光流重定时修复卡顿",
        intent: "cinema.retime_clip",
        params: {
          mode,
          ...(clipPath ? { clipPath } : {}),
          ...(cad.jump_frame_mod4 != null ? { jumpFrameMod4: cad.jump_frame_mod4 } : {}),
        },
        primary: true,
      });
    }
    return sheet + rows.join("") + renderQuickActions(actions);
  }

  if (toolName === "cinema_analyze_reference") {
    const rules = asObj(raw.derived_rules);
    if (raw.shot_count != null) rows.push(detailRow("Shots", raw.shot_count, true));
    if (rules.median_shot_s != null) rows.push(detailRow("Median shot", numStr(rules.median_shot_s, 2, "s"), true));
    if (rules.moving_ratio != null) rows.push(detailRow("Moving ratio", numStr(Number(rules.moving_ratio) * 100, 0, "%"), true));
    if (rules.crest_iqr_pct != null) rows.push(detailRow("Crest IQR", numStr(rules.crest_iqr_pct, 2, "%"), true));
    const glitches = Array.isArray(raw.glitches) ? raw.glitches.map((g) => `f=${asObj(g).frame} ${asObj(g).kind} (${asObj(g).shot})`) : [];
    const sheet = renderMediaPreview(ports, raw.lines_sheet || raw.contact_sheet, "Reference Forensics Sheet", "image");
    return sheet + rows.join("") + section("Detected glitches", list(glitches, "ptool-motion-err", 10));
  }

  if (toolName === "slides_to_video") {
    const outPath = strVal(raw.mp4_path || raw.output_path);
    const vttPath = strVal(raw.subtitle_vtt_path);
    const srtPath = strVal(raw.subtitle_srt_path);
    if (raw.slide_count != null) rows.push(detailRow("Slides", `${raw.slide_count} 页 · ${numStr(raw.duration_s, 2, "s")}`, true));
    if (raw.tts_backend) rows.push(detailRow("TTS", String(raw.tts_backend), true));
    const cache = asObj(raw.cache);
    if (cache.frame_hits != null || cache.audio_hits != null) {
      rows.push(detailRow("Incremental cache", `frames ${cache.frame_hits ?? 0}/${raw.slide_count ?? "?"} · audio ${cache.audio_hits ?? 0}/${raw.slide_count ?? "?"}`, true));
    }
    if (outPath) rows.push(detailRow("Output", outPath, true));
    if (vttPath || srtPath) rows.push(detailRow("Subtitles", [vttPath, srtPath].filter(Boolean).join(" · "), true));
    const video = renderMediaPreview(ports, outPath, `Narrated Deck: ${baseName(outPath)}`, "video", vttPath);
    const sheet = renderMediaPreview(ports, raw.contact_sheet || raw.sheet_path, "Video Contact Sheet", "image");
    const qaStrip = renderAvQaStrip(raw);
    const dlLinks: string[] = [];
    const srtUrl = cinemaFileUrl(ports, srtPath);
    if (srtUrl) dlLinks.push(`<a class="cinema-btn cinema-btn-secondary" href="${escapeValue(srtUrl)}" download="${escapeValue(baseName(srtPath))}">⬇ 字幕 .srt</a>`);
    const dlBar = dlLinks.length ? `<div class="cinema-quick-actions">${dlLinks.join("")}</div>` : "";
    return video + qaStrip + sheet + rows.join("") + dlBar;
  }

  if (toolName === "cinema_render_cutlist" || toolName === "cinema_compare_versions" || toolName === "cinema_compose_showcase" || toolName === "cinema_mux_av") {
    if (raw.version != null) rows.push(detailRow("Cut version", `v${raw.version}`, true));
    if (raw.shots != null) rows.push(detailRow("Shots", raw.shots, true));
    if (raw.segments != null) rows.push(detailRow("Segments", raw.segments, true));
    if (raw.total_frames != null) rows.push(detailRow("Duration", `${raw.total_frames}f (${numStr(raw.duration_s, 2, "s")})`, true));
    if (raw.output_path) rows.push(detailRow("Output", raw.output_path, true));
    if (raw.subtitle_vtt_path) rows.push(detailRow("Subtitles", raw.subtitle_vtt_path, true));
    if (raw.sheet_path) rows.push(detailRow("Contact sheet", raw.sheet_path, true));
    const avQa = asObj(raw.av_qa);
    const caption = toolName === "cinema_compare_versions"
      ? "A/B Version Comparison"
      : (toolName === "cinema_compose_showcase"
        ? `Showcase: ${baseName(strVal(raw.output_path))}`
        : (toolName === "cinema_mux_av" ? `A/V Master: ${baseName(strVal(raw.output_path))}` : `Cut v${raw.version ?? 1}`));
    const video = renderMediaPreview(
      ports,
      raw.output_path,
      caption,
      "video",
      raw.subtitle_vtt_path,
    );
    const sheet = renderMediaPreview(ports, raw.sheet_path, "Cut Contact Sheet", "image");
    const qaStrip = renderAvQaStrip(raw);
    const actions: QuickActionSpec[] = [];
    const outMp4 = strVal(raw.output_path);
    if (avQa.has_audio === false && outMp4) {
      actions.push({
        label: "🎙️ 添加旁白配音与闪避配乐",
        intent: "cinema.action",
        params: { action: "add_voiceover", targetPath: outMp4 },
        primary: true,
      });
    }
    if (toolName === "cinema_render_cutlist") {
      const ver = Number(raw.version ?? 0);
      if (Number.isFinite(ver) && ver >= 2) {
        actions.push({
          label: `🔀 生成 v${ver - 1} vs v${ver} A/B 对比视频`,
          intent: "cinema.action",
          params: { action: "compare_versions", targetPath: outMp4, detail: `v${ver - 1}:v${ver}` },
          primary: avQa.has_audio !== false,
        });
      }
      if (avQa.has_audio !== false) {
        actions.push({
          label: "🎵 精调配乐与闪避比例",
          intent: "cinema.mux_av",
          params: { videoPath: outMp4 },
        });
      }
    }
    return video + qaStrip + sheet + rows.join("") + renderQuickActions(actions);
  }

  if (toolName === "cinema_audio_analyze" || toolName === "cinema_score_render") {
    if (raw.mode) rows.push(detailRow("Mode", raw.mode, true));
    if (raw.estimated_key) rows.push(detailRow("Key / BPM", `${raw.estimated_key} · ${raw.estimated_bpm ?? "?"} BPM`, true));
    if (raw.stroke_count != null) rows.push(detailRow("Strokes", raw.stroke_count, true));
    if (raw.note_count != null) rows.push(detailRow("Held notes", raw.note_count, true));
    const cuts = asObj(raw.cuts_verification ?? (raw.mode === "cuts" ? raw : null));
    if (cuts.within_one_frame_rate != null) {
      rows.push(detailRow("Cut-onset sync", `${numStr(Number(cuts.within_one_frame_rate) * 100, 1, "%")} within 1f (median ${numStr(cuts.median_abs_error_ms, 1, "ms")})`, true));
    }
    if (raw.measured_integrated_lufs != null) rows.push(detailRow("Loudness", `${numStr(raw.measured_integrated_lufs, 2, " LUFS")}`, true));
    if (raw.output_path) rows.push(detailRow("Output", raw.output_path, true));
    const audio = renderMediaPreview(
      ports,
      raw.output_path || raw.audio_path,
      toolName === "cinema_score_render" ? "Master Score Mix" : "Analyzed Stem",
      "audio",
    );
    return audio + renderAvQaStrip(raw) + rows.join("");
  }

  if (toolName === "generate_speech") {
    if (raw.provider || raw.model) rows.push(detailRow("TTS Model", `${raw.provider ?? ""} · ${raw.model ?? ""}`, true));
    if (raw.voice) rows.push(detailRow("Voice", raw.voice, true));
    if (raw.segment_count != null) {
      const dur = numStr(raw.total_duration_s, 2, "s");
      const f24 = raw.recommended_total_frames_24fps != null ? ` · ${raw.recommended_total_frames_24fps}f@24fps` : "";
      rows.push(detailRow("Narration", `${raw.segment_count} 段 · ${dur}${f24}`, true));
    }
    if (typeof raw.cache_hits === "number" && raw.cache_hits > 0) {
      rows.push(detailRow("Cache", `${raw.cache_hits} 段命中缓存（零重复计费）`, true));
    }
    if (raw.output_path) rows.push(detailRow("Audio WAV", raw.output_path, true));
    if (raw.vtt_path || raw.srt_path) {
      rows.push(detailRow("Subtitles", [strVal(raw.vtt_path), strVal(raw.srt_path)].filter(Boolean).join(" · "), true));
    }
    const ledger = asObj(raw.ledger);
    if (ledger.cumulative_usd != null) {
      const cap = ledger.budget_cap_usd != null ? ` / $${numStr(ledger.budget_cap_usd, 2)}` : "";
      rows.push(detailRow("Spend ledger", `$${numStr(ledger.cumulative_usd, 4)}${cap} USD`, true));
    }
    const speechUrl = cinemaFileUrl(ports, raw.output_path);
    const speechCard = speechUrl
      ? renderUnifiedMediaCardHtml({
          generationId: strVal(raw.request_id) || `tool-speech-${baseName(strVal(raw.output_path))}`,
          modality: "speech",
          status: "ready",
          prompt: strVal(raw.prompt) || `旁白配音 · ${baseName(strVal(raw.output_path))}`,
          modelId: strVal(raw.model),
          providerId: strVal(raw.provider),
          actualCostUsd: typeof raw.cost_usd === "number" ? raw.cost_usd : undefined,
          assets: [{
            url: speechUrl,
            downloadUrl: speechUrl,
            modality: "speech",
            filename: baseName(strVal(raw.output_path)),
            durationSeconds: typeof raw.total_duration_s === "number" ? raw.total_duration_s : undefined,
            ok: true,
          }],
        })
      : renderMediaPreview(ports, raw.output_path, `旁白配音: ${baseName(strVal(raw.output_path))}`, "audio");
    const qaStrip = renderAvQaStrip(raw);

    const cues = Array.isArray(raw.timeline_cues) ? raw.timeline_cues : [];
    let cuesHtml = "";
    if (cues.length > 0) {
      const cueRows = cues.slice(0, 14).map((c) => {
        const obj = asObj(c);
        const start = numStr(obj.start_s, 1, "s");
        const end = numStr(obj.end_s, 1, "s");
        const id = strVal(obj.id);
        const txt = strVal(obj.text);
        return `<div class="speech-cue-row">`
          + `<span class="speech-cue-time">${escapeValue(`${start}–${end}`)}</span>`
          + (id ? `<span class="speech-cue-id">${escapeValue(id)}</span>` : "")
          + `<span class="speech-cue-text">${escapeValue(txt)}</span>`
          + `</div>`;
      }).join("");
      cuesHtml = `<div class="speech-cue-list"><div class="ptool-motion-section-title">旁白时间轴与字幕节点</div>${cueRows}</div>`;
    }

    const dlLinks: string[] = [];
    const vttUrl = cinemaFileUrl(ports, raw.vtt_path);
    const srtUrl = cinemaFileUrl(ports, raw.srt_path);
    if (vttUrl) dlLinks.push(`<a class="cinema-btn cinema-btn-secondary" href="${escapeValue(vttUrl)}" download="${escapeValue(baseName(strVal(raw.vtt_path)))}">⬇ 字幕 .vtt</a>`);
    if (srtUrl) dlLinks.push(`<a class="cinema-btn cinema-btn-secondary" href="${escapeValue(srtUrl)}" download="${escapeValue(baseName(strVal(raw.srt_path)))}">⬇ 字幕 .srt</a>`);
    const dlBar = dlLinks.length ? `<div class="cinema-quick-actions">${dlLinks.join("")}</div>` : "";

    const narrPath = strVal(raw.output_path);
    const subPath = strVal(raw.vtt_path || raw.srt_path);
    const actions = renderQuickActions([
      {
        label: "🎬 按旁白时间轴合成带字幕视频",
        intent: "cinema.action",
        params: { action: "narrate_cutlist", targetPath: narrPath, detail: subPath },
        primary: true,
      },
      {
        label: "🎵 混入背景音乐（自动闪避）",
        intent: "cinema.action",
        params: { action: "mix_bgm", targetPath: narrPath },
      },
    ]);
    return speechCard + qaStrip + cuesHtml + rows.join("") + dlBar + actions;
  }

  // Budget-gated media generation (`generate_image`, `generate_video`, `generate_music`, `generate_audio_stem`) & Blender
  if (raw.provider || raw.model) rows.push(detailRow("Provider / Model", `${raw.provider ?? ""} · ${raw.model ?? ""}`, true));
  if (raw.mode) rows.push(detailRow("Mode", raw.mode, true));
  if (toolName === "generate_video") {
    rows.push(detailRow("Native audio", raw.generate_audio === true ? "enabled" : "muted (ready for TTS+BGM mix)", true));
  }
  if (raw.output_path || raw.output_dir) rows.push(detailRow("Output", raw.output_path ?? raw.output_dir, true));
  if (raw.frame_count != null) rows.push(detailRow("Frames", raw.frame_count, true));
  const ledger = asObj(raw.ledger);
  if (ledger.cumulative_usd != null) {
    const cap = ledger.budget_cap_usd != null ? ` / $${numStr(ledger.budget_cap_usd, 2)}` : "";
    rows.push(detailRow("Spend ledger", `$${numStr(ledger.cumulative_usd, 4)}${cap} USD`, true));
  }
  const unifiedModality = toolName === "generate_image"
    ? "image"
    : toolName === "generate_video"
      ? "video"
      : (toolName === "generate_music" || toolName === "generate_audio_stem")
        ? "music"
        : null;
  const mediaFileUrl = unifiedModality ? cinemaFileUrl(ports, raw.output_path) : "";
  const preview = unifiedModality && mediaFileUrl
    ? renderUnifiedMediaCardHtml({
        generationId: strVal(raw.request_id) || `tool-${unifiedModality}-${baseName(strVal(raw.output_path))}`,
        modality: unifiedModality,
        status: "ready",
        prompt: strVal(raw.prompt) || baseName(strVal(raw.output_path)),
        modelId: strVal(raw.model),
        providerId: strVal(raw.provider),
        actualCostUsd: typeof raw.cost_usd === "number" ? raw.cost_usd : undefined,
        assets: [{
          url: mediaFileUrl,
          downloadUrl: mediaFileUrl,
          modality: unifiedModality,
          filename: baseName(strVal(raw.output_path)),
          sizeBytes: typeof raw.bytes === "number" ? raw.bytes : undefined,
          durationSeconds: typeof raw.duration_s === "number" ? raw.duration_s : undefined,
          ok: true,
        }],
      } satisfies UnifiedMediaCardModel)
    : "";
  const actions: QuickActionSpec[] = [];
  if (toolName === "generate_video" && strVal(raw.output_path)) {
    actions.push({
      label: "🔍 检测帧率与卡顿",
      intent: "cinema.action",
      params: { action: "check_clip", targetPath: strVal(raw.output_path) },
    });
    if (raw.generate_audio !== true) {
      actions.push({
        label: "🎙️ 添加旁白配音与配乐",
        intent: "cinema.action",
        params: { action: "add_voiceover", targetPath: strVal(raw.output_path) },
      });
    }
  }
  return preview + rows.join("") + renderQuickActions(actions);
}
