# Cinema Director Playbook — Model-Agnostic High-Craft Video Workflow

> Use this playbook whenever the user asks for a cinema-grade montage, brand film,
> music-synced short, or multi-modality reel (AI stills + I2V + 3D + procedural VFX +
> HTML motion + beat-synced score). Every step is backed by deterministic pure-Rust
> `cinema_*` and `inspect_*` tools so lightweight vision-capable models (including
> `deepseek-v4.1-flash` via OpenCode Go) achieve the same quantitative precision and
> editorial discipline proven in [`zahT3/china`](https://github.com/zahT3/china).

## Core Principles

1. **Measure before you prompt; watch every frame you ship.** Never eyeball cadence,
   horizon alignment, or cut sync from text logs. Every sheet-generating cinema tool
   automatically attaches its contact sheet (`lock_sheet.jpg`, `clip_sheet.jpg`,
   `lines_sheet.jpg`, `cut_sheet.jpg`) to your vision context, and `inspect_image` /
   `inspect_video` let you zoom, crop, and overlay a `grid` + `anchor_y` reference line
   on any workspace asset.
2. **Never spend before quoting.** Paid generation (`generate_image`, `generate_video`,
   `generate_audio_stem`) is hard-gated at the tool boundary. Always call
   `cinema_cost_quote` (with `project_dir: ".tofu_cinema"`), present the quote card to
   the user, and STOP until the user clicks **「✓ 批准预算并继续」** in the UI (which
   server-signs and persists `<project_dir>/approvals.json`). Once approved, pass the
   approved `quote_hash` and `estimated_cost_usd` directly — no need to transcribe any
   64-char signature.
3. **Modeless Deliverable Studio (zero mode toggles; native Coordinator↔Worker parity).**
   Video/Cinema, Slides/PPTX, and Reports are first-class modeless capabilities — never
   separate composer modes:
   - In plain chat (no attached project), Cinema/Media, Slides/PPTX, and Report tools stay
     out of eager wire schemas (`< 1,000` schema tokens) and are discovered on demand via
     `search_tools` + `execute` (which automatically appends this workflow guide on discovery),
     lazily isolating artifacts into `<data_root>/deliverables/<conv_id>/` (with automatic
     fallback to legacy `cinema_projects/<conv_id>/`).
   - In project-attached chats and delegated `TaskWorkerL2` sessions (when a Coordinator
     delegates media/deck/report production to a Worker), the full deliverable toolset is
     advertised directly on the session's workspace/worktree.
   - In the browser UI, `#deliverableStudioBar` stays invisible on ordinary chat and
     automatically surfaces whenever any conversation produces Cinema, Slides/PPTX, or
     Report artifacts — showing Cinema 6-stage progress + cumulative `$USD` spend, PPT/Report
     summary pills, and the unified Workspace Deliverables drawer alongside inline chat cards.
4. **Immutable cuts, reversible iteration.** Never overwrite `cut_vN.json`. Every edit
   writes `cut_v(N+1).json` via `cinema_render_cutlist(save_version_dir=...)`, records
   a structured diff in `changelog.jsonl`, and can be compared vertically against `vN`
   with `cinema_compare_versions`.
5. **Mix modalities deliberately.** Reserve AI video (`generate_video` I2V) for shots
   needing rich physical motion. Use zero-cost pure-Rust `procedural_vfx` (10 seeded
   deterministic passes: `sparks`, `embers`, `ink_reveal`, `steam_advect`, `color_wash`,
   `light_trails`, `orbit_drift`, `ripple`, `thermal_map`, `wireframe_edge`), locked
   `still` zooms, `html_motion`, or headless 3D (`cinema_blender_render`) wherever
   crisp graphic stability wins.

---

## 10-Step Production Pipeline

### Step 0 — Quantitative Reference Analysis (Checkpoint 1)
When the user supplies a reference video (or style benchmark), run:
```json
cinema_analyze_reference({
  "video_path": "ref/reference.mp4",
  "anchor_mode": "convex_arc",
  "rules_out": "project/derived_rules.json",
  "lines_sheet_out": "project/ref_lines.jpg"
})
```
Inspect the attached `ref_lines.jpg` and read `derived_rules.json` (median shot duration,
moving shot ratio, anchor crest IQR, upper-frame clutter ceiling, Lab ΔL\* cut polarity
flips). Present the target blueprint and get **Checkpoint 1** confirmation before generating.

### Step 1 — Subject-Native Geometry Prompting
Never tell an image model "draw a curved arc at 50% height". Instead choose real-world
subjects whose natural silhouette forms your chosen anchor (`convex_arc`, `horizon_line`,
or `focal_point`):
- Arch bridges, domed roofs, dunes, curved coastlines, porcelain rims, viaducts, mountains.
- Keep the **top 25% of frame clean** (low clutter) so match cuts read instantly and
  curved typography has breathing room.
- Alternate **upper/lower Lab luminance polarity** across consecutive cuts (bright sky /
  dark foreground → dark sky / bright foreground) to maximize visual punch.

### Step 2 — Pre-Spend Cost Quote & Approval (Checkpoint 2)
Before generating plates, clips, or stems, call:
```json
cinema_cost_quote({
  "items": [
    {"kind": "image", "creator_id": "openai", "model_id": "gpt-image-2", "tier": "medium", "count": 12},
    {"kind": "video", "creator_id": "google", "model_id": "gemini-omni-1.1-flash", "count": 6, "duration_s": 5},
    {"kind": "audio", "creator_id": "google", "model_id": "lyria-3-clip-preview", "count": 4}
  ],
  "retry_multiplier": 1.5,
  "budget_cap_usd": 5.0,
  "project_dir": "project"
})
```
Show the user `base_total_usd`, `retry_ceiling_usd`, `cheaper_alternatives`, and any
`pricing_known: false` warnings. Only proceed once the user approves (**Checkpoint 2**).

### Step 3 — Hero Candidate Generation & Taste Calibration (Checkpoint 3)
Generate 2–4 plates for hero shots (`generate_image`), inspect each with
`inspect_image(path=..., grid=true, anchor_y=0.505)`, and ask the user to rate/tag
favorites (**Checkpoint 3**). Persist ratings via `cinema_taste_summary` into
`project/taste_summary.json` and honor its `director_guidance` (moving vs static ratio,
liked modalities, traits to avoid) for the remaining shots.

### Step 4 — Geometric Anchor Lock
Batch-lock every candidate plate to your target anchor coordinate:
```json
cinema_lock_anchor({
  "plates": [{"name": "s01", "path": "plates/s01.png"}, ...],
  "anchor_mode": "convex_arc",
  "canvas_w": 1920,
  "canvas_h": 1080,
  "target_x": 0.5,
  "target_y": 0.505,
  "sag_target": 0.14,
  "max_scale": 1.55,
  "lock_json_out": "project/lock.json",
  "sheet_out": "project/lock_sheet.jpg"
})
```
Inspect the auto-attached `lock_sheet.jpg` (`yellow` = detected curve, `magenta` = vertex,
`cyan` = target line). If any plate appears in `low_confidence_plates`, re-run with a
narrower `hints[name] = {"crest_range": [lo, hi], "sag_range": [s_lo, s_hi]}`. Target
`locked_crest_iqr_pct < 0.5%`.

### Step 5 — Locked First-Frame & I2V Generation
**NEVER run I2V on an unlocked plate.** First warp the plate to exact locked framing:
```json
cinema_prepare_first_frame({
  "plate_path": "plates/s04.png",
  "lock_json_path": "project/lock.json",
  "plate_name": "s04",
  "out_path": "first_frames/s04.png",
  "width": 1920,
  "height": 1080,
  "shift_only": false
})
```
Use `shift_only: true` on wide architectural plates that must preserve full horizontal span.
Pass `first_frame_path` to `generate_video` (Seedance / Veo / Omni) and set
`is_locked_first_frame: true` in the cut-list so the compositor never double-warps it.

### Step 6 — Mandatory Cadence Inspection & Optical-Flow Retime
Run `cinema_check_clip` on **every** generated video clip:
```json
cinema_check_clip({
  "clip_path": "clips/s04.mp4",
  "target_y": 0.505,
  "sheet_out": "checks/s04_sheet.jpg"
})
```
If `status` is `drop_frame_judder` (e.g. 30→24 dropped frame every 4th step) or
`speed_drift`, immediately call `cinema_retime_clip` using the exact reported
`jump_frame_mod4` (`mode: "drop_frame"`, `"even_speed"`, or `"fill_gaps"` for non-rigid
motion using the forward-backward consistency mask) and confirm `outcome.verified_even == true`.
Reference the retimed PNG folder in the cut-list with `modality: "frames"`.

### Step 7 — Rough Cut Assembly & A/B Inspection (Checkpoint 4)
Author `cut_v1.json` (`motion-cutlist-v1`) combining `still`, `frames`, `video`,
`procedural_vfx`, and `html_motion` shots with unified `grade: {"enabled": true}`,
optional curved anchor-following `title_overlay` (`max_tilt_slope: 0.19`), and
`credit_overlay`. Render with:
```json
cinema_render_cutlist({
  "cutlist_path": "project/cut_v1.json",
  "lock_json_path": "project/lock.json",
  "save_version_dir": "project/versions",
  "change_reason": "v1 rough cut",
  "out_mp4": "project/v1_silent.mp4",
  "sheet_out": "project/v1_sheet.jpg"
})
```
Inspect `v1_sheet.jpg` and call `inspect_video(path="project/v1_silent.mp4", anchor_y=0.505)`.
Present rough cut to the user (**Checkpoint 4**).

### Step 8 — Solo-Instrument Stem Analysis & Cut-Synced Score (Checkpoint 5)
Never ask a music generator for a full finished soundtrack and hope cuts align.
1. Generate **solo-instrument stems** (`generate_audio_stem` with Lyria: e.g. solo drum,
   solo plucked string, solo gong, solo wind).
2. Analyze each stem quantitatively:
   - `cinema_audio_analyze(mode="pick")` → RMS, key, BPM, >6kHz burst profile.
   - `cinema_audio_analyze(mode="strokes")` → exact hit timestamps, `-30 dB` ring ms,
     pitch glide in semitones, instrument classification.
   - `cinema_audio_analyze(mode="notes")` → YIN fundamental pitch & held-note list.
3. Author a declarative `motion-audio-v2` `ScoreSpec` placing attack-aligned slices
   directly onto `cut_timestamps_s` from Step 7, plus `loop_bed`, `sub_drone`, and
   `sub_drop` on the title reveal.
4. Render with `cinema_score_render(out_wav="project/score.wav", stems_dir="project/stems")`.
   Inspect `cuts_verification.within_one_frame_rate` (target ≥ 0.85) and
   `arc_verification.pre_build_rise_db`. Present audio sync receipt (**Checkpoint 5**).

### Step 9 — Final Mux, Self-Forensics & A/B Comparison Gate (Checkpoint 6)
1. Set `audio_path: "project/score.wav"` in `cut_v(N+1).json` and render final MP4.
2. Run self-forensics (`cinema_analyze_reference`) on the final MP4 and verify:
   - Zero repeat/jump glitches (`glitches` empty).
   - Anchor crest IQR meets derived target.
   - Cut polarity flips and pacing match plan.
3. Render stacked vertical A/B comparison (`cinema_compare_versions` of `v(N)` vs `v(N+1)`)
   and inspect with `inspect_video`. Deliver final MP4, cut-list changelog, forensics
   receipt, and cumulative `ledger.jsonl` cost summary (**Checkpoint 6**).
