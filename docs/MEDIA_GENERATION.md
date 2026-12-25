# Unified Multimodal Generation (`tofu.media-generation/v1`)

Single-authority architecture for subscription-backed multimodal generation across **image**, **video**, **music**, and **speech** in ToFu.

## Problem

Previously, media generation was split across five separate paths:
1. `packages/tofu-front-rs/host/src/routes/llm_live.rs` handled `/api/v4/images/generate` with OpenAI-only synchronous requests.
2. `packages/tofu-front-rs/host/src/routes/uploads.rs` read flat legacy offering fields for `/api/v4/images/models`, missing `tofu.model-routing/v2` offerings and non-image modalities.
3. `packages/tofu-front-rs/host/src/routes/motion/media_providers.rs` and `packages/tofu-core-rs/src/engine/tools/media_provider_exec.rs` duplicated provider wire codecs and lacked MiniMax image/music/speech, DashScope image/TTS, Suno, and unified async persistence.
4. Binding one subscription (e.g., Google Gemini OAuth, OpenAI/ChatGPT OAuth, MiniMax, DashScope, Volcengine, Kling, Suno) did not automatically unlock all supported modalities or share quota/overflow state across them.
5. The browser image-generation bar (`image-gen.js` + `02-image-*.css`) hardcoded models, used rotating neon rainbow styling with WCAG contrast failures (`2.73:1`), and used gacha copy (`单抽`/`4连抽`) with no video, music, speech, or reload-safe job gallery.

## Decision

Unify all four generation modalities (`image`, `video`, `music`, `speech`) behind one contract, one capability compiler, one transport-agnostic adapter kernel, one crash-consistent async state machine, and one Calm Editorial UI card/composer surface:

1. **Single-Authority Contract (`contracts/media_generation_v1.schema.json`)**:
   - Defines `MediaModality`, `MediaCapabilitiesCatalog`, `MediaModelCapability`, declarative `ParameterField` schemas (`primary` / `advanced` / `reference`), `SubscriptionSource` provenance, `PricingEstimate`, `MediaGenerationJob`, `MediaAsset`, and request/response DTOs.
   - Extends `contracts/model_routing_v2.schema.json` `$defs.mediaProfile` (`generation_modality`, `fps_options`, `supports_first_last_frame`, `supports_edit`, `supports_lyrics`, `supports_instrumental`, `styles`, `execution_protocol`).
   - Adds PushHub frames `media_generation.updated` and `media_generation.settled` on channel `media_generation` in `contracts/events_v1.json`.
   - Generated Rust (`packages/tofu-contracts/src/generated_media_generation.rs`) and TypeScript (`frontend/src/api/media-generation.generated.ts`) DTOs are produced via `make contracts` (`packages/tofu-xtask/src/media_generation.rs`).

2. **Subscription-Backed Capability Compiler (`packages/tofu-model-routing/src/media_capabilities.rs`)**:
   - Compiles explicit v2 offerings plus automatic subscription unlocks from `lib/model_info/media_model_facts.json` for every enabled `provider_access` + `credential` (respecting `revocation_history`).
   - Shares owner/tenant-scoped `OwnerRouteHealth` transient circuit cooldowns (hydrated from each owner's durable `SupplyHealthLedger` via `route_health_for_owner`), live OAuth `QuotaSnapshot` windows, multi-account ranking, and companion API-credit (`sub_credit_<id>`) overflow ordering with chat routing.
   - Never invents prices: uses maintained official pricing facts, marks `included_in_subscription: true` for primary plan/OAuth channels (`channel_tier == 0`), and marks `pricing_known: false` otherwise.

3. **Pure-Rust Adapter Kernel & Persistent Async State Machine (`packages/tofu-media-studio/src/generation/`)**:
   - `state_machine.rs`: crash-consistent lifecycle `queued -> submitting -> rendering -> downloading -> ready | failed | cancelled` with terminal fencing, atomic owner-scoped job/asset persistence under `<data_dir>/media_generations/owner_<id>/`, magic-byte MIME/dimension sniffing, startup recovery (`recover_inflight_jobs`), and spend recording into `ledger.jsonl`.
   - `adapters.rs`: transport-agnostic `MediaGenerationAdapter` trait covering 12 protocol families (OpenAI Images/Sora/Audio, Google Gemini/Nano Banana/Imagen/Veo/Lyria/TTS with OAuth Bearer & API key, MiniMax Image-01/H3/Music-2.5/Speech-2.6, DashScope Qwen-Image/Wan/Qwen-TTS, Volcengine Ark Seedream/Seedance, Kling, Runway, PixVerse, xAI, Suno, OpenRouter, OpenAI-compat).

4. **Unified HTTP Routes & Resident Agent Tools**:
   - `packages/tofu-front-rs/host/src/routes/media_generations.rs` owns:
     - `GET /api/v4/media/capabilities`
     - `GET /api/v4/media/generations` & `POST /api/v4/media/generations`
     - `GET /api/v4/media/generations/{generation_id}`
     - `POST /api/v4/media/generations/{generation_id}/cancel`
     - `GET /api/v4/media/assets/{asset_id}` (owner-scoped Range streaming with `nosniff`, `private, no-store`, and `?download=1`)
   - Legacy `/api/v4/images/models` (`packages/tofu-front-rs/host/src/routes/uploads.rs`) and `/api/v4/images/generate` (`packages/tofu-front-rs/host/src/routes/llm_live.rs`) delegate to this engine for v2 owners while preserving response compatibility.
   - `packages/tofu-server/src/composition.rs` routes all five native media tools (`generate_image`, `generate_video`, `generate_music`, `generate_audio_stem`, `generate_speech`) through `tofu_front_host::routes::media_generations::execute_tool_media_generation` so agent/cinema/narration turns automatically share multi-subscription OAuth + companion-credit overflow, `GenerationStore` gallery persistence, and `PushHub` (`channel: "media_generation"`, `taskId`) real-time cards.
   - Single authorized requests never replay another candidate after HTTP `429` or an ambiguous post-POST transport failure (EOF, timeout, or response-body failure); among transport failures only provably pre-send failures (URL/build/connect) may overflow, while existing HTTP `401`/`402`/`403` credential/quota overflow behavior is unchanged. Such `429`/ambiguous failures keep actual cost unknown (no estimate or fallback cost, no ledger write), and multi-segment `generate_speech` rejects every blank segment before any provider request, output write, or job creation.
   - Resident sync Agent tools in `packages/tofu-core-rs/src/engine/tools/media_provider_exec.rs` reuse `tofu-media-studio::generation::adapters` (including `FollowUpFetch` and Gemini `audio/L16` PCM-to-WAV framing), ranked candidate overflow via `provider_routing::resolve_media_candidates`, and `GenerationStore` persistence.
   - Both execution paths enforce one single-authorized send contract: only provably pre-send URL/build/connect failures may overflow to another candidate; HTTP `429`, HTTP `5xx`, and ambiguous post-POST transport failures (EOF, timeout, response-body failure) never replay another candidate and keep actual cost unknown (no estimate/fallback cost, no ledger write). Resident sync media provider requests use an isolated no-redirect policy (`web::http_fetch_no_redirect`, while default `web_fetch` preserves redirect semantics), so a submit/poll 3xx is already delivered and never re-sends its body or follows; once any hop/request has been dispatched, later hop failures are never classified pre-send. Core `403` overflow only matches explicit quota/credit/balance/billing bodies (permission denial and rate-limit bodies do not overflow); `401`/`402` and explicit quota `403` still overflow. Resident sync `generate_speech` rejects empty `segments: []`, missing input, blank segments, and whitespace-only scalar input in a whole-batch precheck before candidate/OAuth resolution, any provider request, output write, or job creation (`media_provider_not_delivered:` for pre-send/429/input rejections, `delivery_unknown:` for ambiguous send outcomes); cost-bearing loopback ledger tests assert success writes exactly one entry and failures write none.

5. **Calm Editorial Unified Frontend (`frontend/src/features/media-studio/`)**:
   - `composer-bar.ts`: elevated from the overflow menu to a first-class composer toolbar trigger (`#imageGenModeBtn`), exposing the 4-modality switcher (`图片` / `视频` / `音乐` / `配音`), dynamic subscription-grouped model picker, schema-driven inline & advanced controls, first/last frame & reference upload, provenance & live cost strip, and reload-safe Asset Gallery (`PushHub` via `pushSubscribe` + polling fallback).
   - `media-card.ts`: single Calm Editorial card component shared by Composer generations, Asset Gallery, and Agent tool calls (`frontend/src/conversation/ui/renderers/media-blocks.ts` + `frontend/src/conversation/ui/motion-card/cinema.ts`) — progress stepper, lightbox viewer, multi-image side-by-side comparison, Remix, inline video player, interactive SVG audio waveform player, download, one-click **Public Share** (`POST /api/v4/public-pages` with owner-scoped `media_asset_id`), one-click **Insert into Conversation**, and Slides / Narrated Video handoff.
   - Styled exclusively with `00-design-tokens.css` (`frontend/src/styles/application/02-image-*.css`), achieving WCAG AA (`>= 4.5:1`) contrast across Dark, Light, and Tofu themes with zero neon washes or hardware caps.

## Alternatives Considered

- **Separate `/api/v4/{images,videos,music,speech}/generations` endpoints**: Rejected — duplicates job persistence, cancellation, PushHub progress, quota overflow, and asset playback across four parallel state machines (violates Standing Principle 4).
- **Keeping `reqwest` inside `tofu-media-studio`**: Rejected — `tofu-media-studio` is a pure-Rust domain crate shared by both async `tofu-front-host` (`reqwest`) and sync `tofu-core-rs` (`http_fetch`). Keeping `MediaGenerationAdapter` transport-agnostic (`PreparedHttpRequest` / `parse_submit` / `parse_poll`) guarantees one codec implementation across both processes with zero extra runtime dependencies.
- **Hardware-sized generation worker pools**: Rejected per Standing Principle 3 (`docs/RESOURCE_CONTROL.md`) — every accepted job runs immediately with OS-level scheduling and explicit user cancellation.

## Verification

```sh
make contracts-check
cargo test --locked --offline -p tofu-model-routing -p tofu-media-studio
cargo test --locked --offline -p tofu-front-host --lib routes::media_generations::
cargo test --locked --offline -p tofu-front-host --test contract_registration --test authz_census --test native_routes_wave7 --test native_routes_wave8
cargo test --locked --offline -p tofu-core-rs --lib engine::tools::media_provider_exec::
npm run typecheck && npm run check:styles && npm run check:runtime && npm run check:api-contract && npm run test:unit && npm run build:frontend
```
