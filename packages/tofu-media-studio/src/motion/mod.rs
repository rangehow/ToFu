//! Pure-Rust motion-video domain modules (1:1 port of `lib/motion_video/`).

pub mod assets;
pub mod audio;
pub mod audio_cues;
pub mod concat;
pub mod continuity;
pub mod craft;
pub mod creative_plan;
pub mod engine_helpers;
pub mod fill;
pub mod fonts;
pub mod gates;
pub mod quality;
pub mod recipe;
pub mod render;
pub mod runtime_assets;
pub mod scene_author;
mod scene_publication;
pub mod scene_revision;
pub mod shot_recipes;
pub mod srt;
pub mod storyboard;
pub mod subtitle;
mod subtitle_frames;
pub mod subtitle_publication;
pub mod subtitle_revision;
pub mod template;
pub mod timeline;
