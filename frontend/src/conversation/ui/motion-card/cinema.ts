/** Pure presentation renderers for Cinema Director, visual inspection, candidate tasting,
 * and pre-spend budget-quote tool receipts. Zero DOM, listener, cache, or network work.
 */
import type { MotionPayload } from "./contracts";
import { detailRow, list, section } from "./markup";

export interface CinemaToolDisplayMeta {
  title: string;
  purpose: string;
  source: string;
}

export const CINEMA_TOOL_META: Readonly<Record<string, CinemaToolDisplayMeta>> = {
  inspect_image: {
    title: "Inspected an image visually",
    purpose: "Loads, transforms (crop/zoom/grid/anchor line), and attaches a workspace image to the model's vision context.",
    source: "Vision",
  },
  inspect_video: {
    title: "Inspected a video contact sheet",
    purpose: "Samples video frames into an annotated contact sheet with cadence metrics and attaches it to vision context.",
    source: "Vision",
  },
  cinema_analyze_reference: {
    title: "Analyzed film forensics & rules",
    purpose: "Extracts shot pacing, camera/subject motion, anchor crest IQR, Lab polarity flips, saliency jump, and glitch scan.",
    source: "Cinema",
  },
  cinema_lock_anchor: {
    title: "Locked geometric anchor across plates",
    purpose: "Fits parabola/horizon/focal anchor across candidate plates and solves subpixel framing to eliminate cut jump.",
    source: "Cinema",
  },
  cinema_prepare_first_frame: {
    title: "Prepared locked I2V first frame",
    purpose: "Warps a plate into an exact anchor-locked first-frame PNG with a SHA-256 framing digest before video generation.",
    source: "Cinema",
  },
  cinema_check_clip: {
    title: "Checked clip cadence & anchor drift",
    purpose: "Detects 30→24 drop-frame judder (exact jump_frame_mod4), speed drift, and anchor crest drift.",
    source: "Cinema",
  },
  cinema_retime_clip: {
    title: "Retimed clip via dense optical flow",
    purpose: "Rebuilds clean 24fps frames (drop_frame / even_speed / fill_gaps) and self-verifies even cadence.",
    source: "Cinema",
  },
  cinema_render_cutlist: {
    title: "Rendered versioned cinema cut-list",
    purpose: "Composites multi-modality shots with unified print grade, curved anchor title, and immutable cut_vN.json snapshot.",
    source: "Cinema",
  },
  cinema_compare_versions: {
    title: "Rendered A/B version comparison",
    purpose: "Stacks previous vs current cuts vertically with live motion bars and white cut-boundary markers.",
    source: "Cinema",
  },
  cinema_audio_analyze: {
    title: "Analyzed audio stem / cut sync",
    purpose: "Runs pure-Rust FFT/YIN analysis (key, BPM, strokes, held notes, cut-to-onset sync ms, and drop arc).",
    source: "Audio",
  },
  cinema_score_render: {
    title: "Rendered cut-synced multi-bus score",
    purpose: "Assembles declarative motion-audio-v2 stems with EQ, FFT reverb, 4× soft-clipper, and EBU R128 loudnorm.",
    source: "Audio",
  },
  cinema_cost_quote: {
    title: "Quoted media generation cost",
    purpose: "Computes itemised USD cost, retry ceiling, cheaper verified tiers, and quote_hash prior to human spend approval.",
    source: "Budget",
  },
  cinema_taste_summary: {
    title: "Summarized candidate taste ratings",
    purpose: "Correlates liked vs rejected candidate plates by motion, modality, and tags into actionable director guidance.",
    source: "Tasting",
  },
  cinema_blender_render: {
    title: "Rendered headless Blender 3D frames",
    purpose: "Executes headless Blender (--factory-startup) to output deterministic PNG frame sequences.",
    source: "3D",
  },
  generate_image: {
    title: "Generated image plate (budget-gated)",
    purpose: "Generates T2I/I2I plates after verifying pre-spend approval_token and updating ledger.jsonl.",
    source: "Media",
  },
  generate_video: {
    title: "Generated video clip (budget-gated)",
    purpose: "Generates locked first-frame I2V or T2V clips after verifying pre-spend approval_token and updating ledger.jsonl.",
    source: "Media",
  },
  generate_audio_stem: {
    title: "Generated solo audio stem (budget-gated)",
    purpose: "Generates a solo-instrument music stem after verifying pre-spend approval_token and updating ledger.jsonl.",
    source: "Audio",
  },
};

function asObj(v: unknown): Record<string, unknown> {
  return v && typeof v === "object" && !Array.isArray(v) ? (v as Record<string, unknown>) : {};
}

function numStr(v: unknown, digits = 2, suffix = ""): string {
  return typeof v === "number" && Number.isFinite(v) ? `${v.toFixed(digits)}${suffix}` : "";
}

export function renderCinemaReceipt(toolName: string, p: MotionPayload): string {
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
    return rows.join("");
  }

  if (toolName === "inspect_video") {
    const cad = asObj(raw.cadence);
    if (raw.path) rows.push(detailRow("Path", raw.path, true));
    if (raw.total_frames != null) rows.push(detailRow("Frames", `${raw.total_frames} (${numStr(raw.duration_s, 2, "s")})`, true));
    if (cad.status) rows.push(detailRow("Cadence", `${cad.status} (max ratio ${numStr(cad.max_phase_ratio, 3)})`, true));
    if (raw.attached_for_vision === true) rows.push(detailRow("Vision", "contact sheet attached"));
    return rows.join("");
  }

  if (toolName === "cinema_cost_quote") {
    rows.push(detailRow("Base estimate", `$${numStr(raw.base_total_usd, 4)} USD`, true));
    rows.push(detailRow("Retry ceiling", `$${numStr(raw.retry_ceiling_usd, 4)} USD (${raw.retry_multiplier ?? 1.5}×)`, true));
    if (raw.budget_cap_usd != null) rows.push(detailRow("Budget cap", `$${numStr(raw.budget_cap_usd, 2)} USD`, true));
    if (raw.exceeds_budget_cap === true) rows.push(detailRow("Cap warning", "exceeds budget_cap_usd"));
    if (raw.pricing_known === false) rows.push(detailRow("Pricing", "unverified model — confirm provider rate"));
    if (raw.quote_hash) rows.push(detailRow("Quote hash", String(raw.quote_hash).slice(0, 16), true));
    const alts = Array.isArray(raw.cheaper_alternatives)
      ? raw.cheaper_alternatives.map((a) => {
          const obj = asObj(a);
          const alt = asObj(obj.alternative);
          return `${obj.for_model ?? ""} → ${alt.creator_id ?? ""}/${alt.model_id ?? ""} ($${alt.unit_price_usd ?? "?"}/${alt.unit ?? "unit"})`;
        })
      : [];
    return rows.join("") + section("Cheaper verified options", list(alts, "ptool-motion-hint", 6));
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
    return rows.join("") + section("Low-confidence plates", list(raw.low_confidence_plates, "ptool-motion-warn", 8));
  }

  if (toolName === "cinema_prepare_first_frame") {
    rows.push(detailRow("Plate", raw.plate, true));
    rows.push(detailRow("Output", raw.output_path, true));
    rows.push(detailRow("Size", `${raw.width ?? "?"}×${raw.height ?? "?"} (shift_only=${String(raw.shift_only ?? false)})`, true));
    if (raw.framing_binding_digest) rows.push(detailRow("Binding SHA-256", String(raw.framing_binding_digest).slice(0, 16), true));
    return rows.join("");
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
    return rows.join("");
  }

  if (toolName === "cinema_analyze_reference") {
    const rules = asObj(raw.derived_rules);
    if (raw.shot_count != null) rows.push(detailRow("Shots", raw.shot_count, true));
    if (rules.median_shot_s != null) rows.push(detailRow("Median shot", numStr(rules.median_shot_s, 2, "s"), true));
    if (rules.moving_ratio != null) rows.push(detailRow("Moving ratio", numStr(Number(rules.moving_ratio) * 100, 0, "%"), true));
    if (rules.crest_iqr_pct != null) rows.push(detailRow("Crest IQR", numStr(rules.crest_iqr_pct, 2, "%"), true));
    const glitches = Array.isArray(raw.glitches) ? raw.glitches.map((g) => `f=${asObj(g).frame} ${asObj(g).kind} (${asObj(g).shot})`) : [];
    return rows.join("") + section("Detected glitches", list(glitches, "ptool-motion-err", 10));
  }

  if (toolName === "cinema_render_cutlist" || toolName === "cinema_compare_versions") {
    if (raw.version != null) rows.push(detailRow("Cut version", `v${raw.version}`, true));
    if (raw.shots != null) rows.push(detailRow("Shots", raw.shots, true));
    if (raw.total_frames != null) rows.push(detailRow("Duration", `${raw.total_frames}f (${numStr(raw.duration_s, 2, "s")})`, true));
    if (raw.output_path) rows.push(detailRow("Output", raw.output_path, true));
    if (raw.sheet_path) rows.push(detailRow("Contact sheet", raw.sheet_path, true));
    return rows.join("");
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
    return rows.join("");
  }

  // Budget-gated media generation (`generate_image`, `generate_video`, `generate_audio_stem`) & Blender
  if (raw.provider || raw.model) rows.push(detailRow("Provider / Model", `${raw.provider ?? ""} · ${raw.model ?? ""}`, true));
  if (raw.mode) rows.push(detailRow("Mode", raw.mode, true));
  if (raw.output_path || raw.output_dir) rows.push(detailRow("Output", raw.output_path ?? raw.output_dir, true));
  if (raw.frame_count != null) rows.push(detailRow("Frames", raw.frame_count, true));
  const ledger = asObj(raw.ledger);
  if (ledger.cumulative_usd != null) {
    const cap = ledger.budget_cap_usd != null ? ` / $${numStr(ledger.budget_cap_usd, 2)}` : "";
    rows.push(detailRow("Spend ledger", `$${numStr(ledger.cumulative_usd, 4)}${cap} USD`, true));
  }
  return rows.join("");
}
