//! Branded Tofu system-tray icon decoder shared by Windows, macOS, and Linux.
//!
//! Decodes the compile-time embedded `static/icons/pwa-192.png` artwork via the
//! workspace `image` crate into crisp Lanczos3-downsampled RGBA (for `tray-icon`
//! on Windows/macOS) and network-order ARGB32 (for `ksni` StatusNotifierItem on
//! Linux), replacing the legacy solid-gold square fallback across every OS.

use image::imageops::FilterType;
use image::ImageFormat;

const EMBEDDED_TRAY_PNG: &[u8] = include_bytes!("../../../../static/icons/pwa-192.png");

fn fallback_rgba(size: u32) -> Vec<u8> {
    let total = (size as usize).saturating_mul(size as usize);
    let mut out = Vec::with_capacity(total * 4);
    for _ in 0..total {
        // Warm Tofu cream fallback (never crashes even if decoding fails).
        out.extend_from_slice(&[251, 240, 214, 255]);
    }
    out
}

/// Decoded RGBA8888 pixels `(bytes, width, height)` for Windows & macOS trays.
pub fn rgba_icon(size: u32) -> (Vec<u8>, u32, u32) {
    let side = size.max(16);
    if let Ok(decoded) = image::load_from_memory_with_format(EMBEDDED_TRAY_PNG, ImageFormat::Png) {
        let rgba = decoded.to_rgba8();
        let resized = if rgba.width() == side && rgba.height() == side {
            rgba
        } else {
            image::imageops::resize(&rgba, side, side, FilterType::Lanczos3)
        };
        return (resized.into_raw(), side, side);
    }
    (fallback_rgba(side), side, side)
}

/// Decoded ARGB32 (big-endian / network byte order) pixels `(bytes, w, h)` for
/// Linux `StatusNotifierItem` (`ksni::Icon`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn argb32_icon(size: u32) -> (Vec<u8>, i32, i32) {
    let (rgba, w, h) = rgba_icon(size);
    let mut argb = Vec::with_capacity(rgba.len());
    for px in rgba.as_chunks::<4>().0 {
        argb.push(px[3]); // A
        argb.push(px[0]); // R
        argb.push(px[1]); // G
        argb.push(px[2]); // B
    }
    (argb, w as i32, h as i32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn embedded_tray_icon_decodes_crisp_non_monochrome_brand_artwork() {
        let (rgba, w, h) = rgba_icon(32);
        assert_eq!((w, h), (32, 32));
        assert_eq!(rgba.len(), 32 * 32 * 4);

        let mut distinct = HashSet::new();
        for px in rgba.as_chunks::<4>().0 {
            distinct.insert(*px);
        }
        assert!(
            distinct.len() > 24,
            "expected rich branded Tofu artwork, got only {} distinct RGBA colors",
            distinct.len()
        );

        let (argb, aw, ah) = argb32_icon(64);
        assert_eq!((aw, ah), (64, 64));
        assert_eq!(argb.len(), 64 * 64 * 4);
    }
}
