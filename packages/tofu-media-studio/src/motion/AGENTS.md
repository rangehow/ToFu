# `tofu-media-studio` Motion Video & Cinema Engine (`src/motion/`)

Parent crate guide: [`../../AGENTS.md`](../../AGENTS.md).

## Scope & boundaries

Owns Tofu's pure-Rust motion-video planning, storyboard/timeline authoring,
subtitle & narration revision, FFmpeg render/concat graph synthesis, quality
gates, and the deterministic Cinema Director engine (`cinema/`,
`docs/modules/production.md`).

- **Owns**: creative plans, recipes, shot/scene authoring & revision, timeline
  assembly, SRT/subtitle frame rendering & publication, audio cues & scoring,
  quality/continuity gates, and Cinema Director image/flow/VFX/compositor/budget
  primitives.
- **Does not own**: browser video players (`frontend/src/`), HTTP media routes
  (`packages/tofu-front-rs/host/src/routes/motion/`), or generic LLM/provider
  transports (`packages/tofu-model-routing/` owns model pricing/capabilities).

## Key entry points (1-hop map)

- **Planning, authoring & film orchestration**:
  - `mod.rs`, `creative_plan.rs`, `recipe.rs`, `shot_recipes.rs`, `template.rs`,
    `storyboard.rs`, `timeline.rs`, `continuity.rs`, `craft.rs`, `gates.rs`,
    `quality.rs`.
  - `initial_production.rs`, `initial_sources.rs`, `film.rs`, `film_audio.rs`,
    `scene_author.rs`, `scene_revision.rs`, `scene_publication.rs`,
    `narration_revision.rs`.
- **Rendering, assets, audio & subtitles**:
  - `assets.rs`, `runtime_assets.rs`, `fonts.rs`, `fill.rs`, `render.rs`,
    `concat.rs`, `audio.rs`, `audio_cues.rs`, `engine_helpers.rs`.
  - `srt.rs`, `subtitle.rs`, `subtitle_frames.rs`, `subtitle_revision.rs`,
    `subtitle_publication.rs`.
- **Pure-Rust Cinema Director (`cinema/`)**:
  - `cinema/mod.rs` (binary resolver & Cinema entry points), `cinema/image_ops.rs`
    (CIE Lab ops, warps, contact sheets), `cinema/anchor_lock.rs` (geometric
    anchor tracking), `cinema/flow.rs` (4-level Lucas-Kanade optical flow),
    `cinema/cadence.rs` (judder/speed-drift checks), `cinema/retime.rs`
    (optical-flow retimer with self-verification), `cinema/forensics.rs`
    (cut polarity, FFT saliency, glitch scan), `cinema/vfx.rs` (10 seeded
    procedural VFX passes), `cinema/cutlist.rs` (immutable `motion-cutlist-v1`
    + multi-title curved overlays + per-shot framing/grading/push overrides +
    resolution-aware SHA-256 first-frame binding), `cinema/compositor.rs`
    (multi-modality compositor & A/V muxing), `cinema/compare.rs` (stacked &
    side-by-side A/B comparison compositor with audio passthrough),
    `cinema/showcase.rs` (streaming RGB24 frame pipe, living-backdrop compositor
    & Process-vs-Output split-screen showcase), `cinema/finish.rs` (optical film
    finish, living-backdrop Gaussian-approx blur/scrim, cinema trailer transitions
    `zoom_dissolve`/`soft_wipe`, and pure-Rust `rustfft` per-frame spectrum
    export), `cinema/typography.rs`,
    `cinema/narrated_deck.rs`, `cinema/score.rs` (`rustfft` stem analysis &
    `motion-audio-v2`), `cinema/budget.rs` (currency-aware pre-spend cost quotes
    & ledger gate).

## Core data flow

1. Briefs compile through `creative_plan.rs` -> `storyboard.rs` -> `timeline.rs`
   and `scene_author.rs` / `shot_recipes.rs`, validated by `gates.rs` and `quality.rs`.
2. Cinema workflows pin first frames and shots in immutable `cinema/cutlist.rs`
   manifests, gate spend via `cinema/budget.rs`, apply optical-flow/VFX/score
   passes, and composite final frames & audio.
3. Revisions (`scene_revision.rs`, `subtitle_revision.rs`, `narration_revision.rs`)
   publish new versioned artifacts (`*_publication.rs`) without mutating prior receipts.

## Invariants & forbidden zones

- **Typed missing-asset refusals**: every rendered video names its brief,
  recipe, assets, and build receipt; never substitute silent placeholders.
- **Deterministic Cinema primitives**: seeded VFX, SHA-256 first-frame bindings,
  and versioned cutlists keep renders reproducible and diffable.
- **No arbitrary duration/size caps**: rely on explicit media contracts or
  correctness/liveness bounds only (root Design Principle 5).

## Verification

```sh
cargo test --locked --offline -p tofu-media-studio motion
cargo clippy --locked --offline -p tofu-media-studio --all-targets -- -D warnings
```
