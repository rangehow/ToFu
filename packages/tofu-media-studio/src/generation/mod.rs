//! Unified multimodal generation engine (`contracts/media_generation_v1.schema.json`).
//!
//! Single-authority Rust core shared by `tofu-front-host` (`/api/v4/media/*`)
//! and `tofu-core-rs` (`generate_image`, `generate_video`, `generate_music`,
//! `generate_speech`):
//! - [`adapters`]: transport-agnostic `MediaGenerationAdapter` trait & codecs
//!   for OpenAI, Google Gemini/Imagen/Veo/Lyria/TTS, MiniMax, DashScope,
//!   Volcengine Ark, Kling, Suno, Runway, PixVerse, xAI, and OpenRouter.
//! - [`state_machine`]: persistent async lifecycle state machine
//!   (`queued -> submitting -> rendering -> downloading -> ready/failed/cancelled`),
//!   crash-consistent owner-scoped job & asset store, and spend ledger bridge.

pub mod adapters;
pub mod state_machine;
