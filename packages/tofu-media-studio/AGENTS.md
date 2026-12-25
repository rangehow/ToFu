# Media studio

## Scope

`packages/tofu-media-studio/` owns slide and motion-video production logic:
PPTD/HTML/SVG layout, layout QA, patching, authoring/coverage, PPTX
import/export; motion stories, SRT/subtitles, storyboard, timeline, shot
recipes, gates, audio cues, FFmpeg graphs, and the pure-Rust Cinema Director
engine (`src/motion/cinema/`: CIE Lab image ops, geometric anchor lock, dense
optical flow, cadence/retime, reference/self forensics, 10 deterministic
procedural VFX passes, immutable `motion-cutlist-v1` compositor, `rustfft`
stem analysis & `motion-audio-v2` score engine, and `media_model_facts.json`
pre-spend cost quote/ledger gate).

Entry points: `src/generation/` (unified multimodal adapters & crash-consistent async state machine), `src/slides/` (`src/slides/AGENTS.md`), `src/motion/`
(`src/motion/AGENTS.md`), `src/motion/cinema/` (including `showcase.rs` split-screen compositor), `src/bin/tofu-cinema-cli.rs` (direct CLI driver), `src/common.rs`, `src/lib.rs`.

## Boundaries

- This crate owns media-domain planning and validation; it does not own the
  browser renderer, the task loop or a generic provider transport.
- A generated deck/video names its source brief, recipe, assets and build
  receipt. A missing asset is a typed refusal, not a silent placeholder.
- The hardened LaTeX/PDF build lives in `packages/tofu-paper/`; slide motion
  export lives in this crate's slides owner.
- Media model prices/capabilities come from the model-routing catalog; do not
  duplicate them here.
- No new arbitrary duration/size cap; use the media contract or a
  correctness/liveness reason.

## Verification

```sh
cargo test --locked --offline -p tofu-media-studio
make test-contracts
make test-frontend
```

Domain authority: `docs/MEDIA_GENERATION.md`, `docs/modules/production.md`, `docs/SLIDE_MOTION.md`.
