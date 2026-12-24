//! One display transaction (v1 single action OR Skydive v2 micro-action burst).
//!
//! Features:
//! - Backward-compatible v1 single-action `stale_mode = "strict"` (exact raw-RGB
//!   + geometry + pointer SHA-256 fingerprint).
//! - Skydive v2 `stale_mode = "target_region"` (16x16 tile mean-luma ROI match
//!   around the target coordinates + exact display geometry match, so blinking
//!   carets or distant clock updates never spuriously cancel input).
//! - Skydive v2 `action = "burst"` executing up to 32 atomic GUI steps locally
//!   without network round-trips (~200-300 actions/min), guarded between every
//!   step by:
//!     1. Live `gui_enabled()` local switch & link stop;
//!     2. Hardware double-`Esc` (`Esc-Esc` within 1s) instant human takeover;
//!     3. Uncommanded human mouse jump (> 48px deviation from agent pointer).
//! - Optional click-through visual overlay indicator cleared before final capture.

use super::{apply_action, encode_screenshot, scaling, Desktop};
use image::RgbImage;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const GRID_DIM: usize = 16;
/// Average luma delta per tile (0..255) tolerated in `target_region` mode
/// (absorbs caret blink / subtle antialiasing while catching real layout shifts).
const ROI_TILE_LUMA_TOLERANCE: u8 = 18;
/// Pixel distance beyond which an uncommanded pointer movement signals human takeover.
const HUMAN_POINTER_TAKEOVER_PX: i32 = 48;
/// Double-Esc window for instant local hardware abort (1 second, matching Skydive).
const ESC_DOUBLE_TAP_WINDOW: Duration = Duration::from_secs(1);

#[derive(Clone)]
struct PerceptualGrid {
    frame_id: String,
    input: (i32, i32),
    image: (i64, i64),
    tiles: [u8; GRID_DIM * GRID_DIM],
}

const RECENT_GRID_CAPACITY: usize = 16;

fn last_grid_slot() -> &'static Mutex<VecDeque<PerceptualGrid>> {
    static SLOT: OnceLock<Mutex<VecDeque<PerceptualGrid>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(VecDeque::with_capacity(RECENT_GRID_CAPACITY)))
}

fn compute_luma_grid(pixels: &RgbImage) -> [u8; GRID_DIM * GRID_DIM] {
    let mut tiles = [0u8; GRID_DIM * GRID_DIM];
    let (w, h) = pixels.dimensions();
    if w == 0 || h == 0 {
        return tiles;
    }
    let raw = pixels.as_raw();
    let stride = (w as usize) * 3;
    for gy in 0..GRID_DIM {
        let y0 = (gy * h as usize) / GRID_DIM;
        let y1 = (((gy + 1) * h as usize) / GRID_DIM)
            .max(y0 + 1)
            .min(h as usize);
        for gx in 0..GRID_DIM {
            let x0 = (gx * w as usize) / GRID_DIM;
            let x1 = (((gx + 1) * w as usize) / GRID_DIM)
                .max(x0 + 1)
                .min(w as usize);
            let mut sum: u64 = 0;
            let mut count: u64 = 0;
            let step_y = ((y1 - y0) / 4).max(1);
            let step_x = ((x1 - x0) / 4).max(1);
            let mut y = y0;
            while y < y1 {
                let row = y * stride;
                let mut x = x0;
                while x < x1 {
                    let off = row + x * 3;
                    // Rec.601 luma integer approximation
                    let luma = (u64::from(raw[off]) * 77
                        + u64::from(raw[off + 1]) * 150
                        + u64::from(raw[off + 2]) * 29)
                        >> 8;
                    sum += luma;
                    count += 1;
                    x += step_x;
                }
                y += step_y;
            }
            tiles[gy * GRID_DIM + gx] = sum.checked_div(count).unwrap_or(0) as u8;
        }
    }
    tiles
}

fn roi_matches(prev: &PerceptualGrid, curr: &Frame, target_xy: Option<(i64, i64)>) -> bool {
    if prev.input != curr.input || prev.image != curr.image {
        return false;
    }
    let curr_tiles = compute_luma_grid(&curr.pixels);
    let Some((tx, ty)) = target_xy else {
        // Non-coordinate actions (type / hotkey): verify global display geometry matches
        // and fewer than half of the screen tiles shifted dramatically (window switch).
        let changed = prev
            .tiles
            .iter()
            .zip(curr_tiles.iter())
            .filter(|(a, b)| a.abs_diff(**b) > ROI_TILE_LUMA_TOLERANCE)
            .count();
        return changed < (GRID_DIM * GRID_DIM) / 2;
    };
    let gx = ((tx.clamp(0, curr.image.0.saturating_sub(1)) as usize) * GRID_DIM)
        / (curr.image.0.max(1) as usize);
    let gy = ((ty.clamp(0, curr.image.1.saturating_sub(1)) as usize) * GRID_DIM)
        / (curr.image.1.max(1) as usize);
    let x_min = gx.saturating_sub(1);
    let x_max = (gx + 1).min(GRID_DIM - 1);
    let y_min = gy.saturating_sub(1);
    let y_max = (gy + 1).min(GRID_DIM - 1);
    let mut diff_tiles = 0usize;
    let mut total = 0usize;
    for y in y_min..=y_max {
        for x in x_min..=x_max {
            total += 1;
            let idx = y * GRID_DIM + x;
            if prev.tiles[idx].abs_diff(curr_tiles[idx]) > ROI_TILE_LUMA_TOLERANCE {
                diff_tiles += 1;
            }
        }
    }
    // Allow 1 noisy edge tile (e.g. blinking caret beside target) out of a 3x3 neighborhood.
    diff_tiles <= (total / 3).min(1)
}

fn first_target_coords(params: &Value) -> Option<(i64, i64)> {
    let extract = |obj: &Value| -> Option<(i64, i64)> {
        if let (Some(x), Some(y)) = (obj["x"].as_i64(), obj["y"].as_i64()) {
            return Some((x, y));
        }
        if let (Some(x1), Some(y1)) = (obj["x1"].as_i64(), obj["y1"].as_i64()) {
            return Some((x1, y1));
        }
        None
    };
    if params["action"] == "burst" {
        params["steps"]
            .as_array()
            .and_then(|arr| arr.iter().find_map(extract))
    } else {
        extract(params)
    }
}

/// Hardware double-Esc (`Esc-Esc`) detector for immediate human takeover.
struct EscTakeoverDetector {
    was_pressed: bool,
    last_edge: Option<Instant>,
}

impl EscTakeoverDetector {
    fn new(initially_pressed: bool) -> Self {
        Self {
            was_pressed: initially_pressed,
            last_edge: None,
        }
    }

    fn poll(&mut self, desktop: &mut dyn Desktop) -> bool {
        let now_pressed = desktop.esc_pressed();
        let rising = now_pressed && !self.was_pressed;
        self.was_pressed = now_pressed;
        if rising {
            let now = Instant::now();
            if let Some(prev) = self.last_edge {
                if now.duration_since(prev) <= ESC_DOUBLE_TAP_WINDOW {
                    return true;
                }
            }
            self.last_edge = Some(now);
        }
        false
    }
}

struct Frame {
    pixels: RgbImage,
    input: (i32, i32),
    image: (i64, i64),
    id: String,
}

impl Frame {
    fn capture(desktop: &mut dyn Desktop) -> Result<Self, String> {
        let pixels = desktop.capture()?;
        let input = desktop.size()?;
        if pixels.width() == 0 || pixels.height() == 0 || input.0 <= 0 || input.1 <= 0 {
            return Err("gui_unavailable: invalid display geometry".into());
        }
        let (width, height, _) =
            scaling::scaled_dimensions(i64::from(pixels.width()), i64::from(pixels.height()));
        // Compare original RGB bytes, not lossy JPEGs. Bind both the logical
        // input space (e.g. Retina points) and the model's screenshot space.
        let mut hash = Sha256::new();
        hash.update(b"tofu.desktop_step/v1\0");
        hash.update(pixels.width().to_be_bytes());
        hash.update(pixels.height().to_be_bytes());
        hash.update(input.0.to_be_bytes());
        hash.update(input.1.to_be_bytes());
        hash.update(width.to_be_bytes());
        hash.update(height.to_be_bytes());
        hash.update(pixels.as_raw());
        let (x, y) = desktop.pointer()?;
        hash.update(x.to_be_bytes());
        hash.update(y.to_be_bytes());
        Ok(Self {
            pixels,
            input,
            image: (width, height),
            id: format!("{:x}", hash.finalize()),
        })
    }

    fn record_grid(&self) {
        let grid = PerceptualGrid {
            frame_id: self.id.clone(),
            input: self.input,
            image: self.image,
            tiles: compute_luma_grid(&self.pixels),
        };
        let mut slot = last_grid_slot().lock().unwrap_or_else(|e| e.into_inner());
        slot.retain(|g| g.frame_id != grid.frame_id);
        if slot.len() >= RECENT_GRID_CAPACITY {
            slot.pop_front();
        }
        slot.push_back(grid);
    }

    fn observation(self, action: &str, stale: bool) -> Result<Value, String> {
        self.record_grid();
        let mut shot = encode_screenshot(self.pixels, None)?;
        shot["frame_id"] = Value::String(self.id);
        shot["action"] = json!(action);
        shot["applied"] = json!(!stale && action != "observe");
        shot["stale"] = json!(stale);
        Ok(shot)
    }

    /// Convert each returned-image axis to logical input coordinates. The
    /// integer pixel extents can differ from the nominal scale after rounding.
    fn input_params_for(
        image: (i64, i64),
        input: (i32, i32),
        params: &Value,
    ) -> Result<Value, String> {
        let mut mapped = params.clone();
        for (axis, extent, logical) in [
            (["x", "x1", "x2"], image.0, input.0),
            (["y", "y1", "y2"], image.1, input.1),
        ] {
            for field in axis {
                if let Some(value) = mapped.get_mut(field) {
                    let pixel = value
                        .as_i64()
                        .filter(|v| (0..extent).contains(v))
                        .ok_or_else(|| format!("{field} outside desktop screenshot"))?;
                    *value = json!(pixel * i64::from(logical) / extent);
                }
            }
        }
        // Internal parameters only. The caller cannot override the scale,
        // request unbounded repeated clicks or introduce artificial delays.
        mapped["scale"] = json!(1);
        mapped["duration"] = json!(0);
        mapped["interval"] = json!(0);
        Ok(mapped)
    }
}

#[cfg(test)]
pub(super) fn execute(desktop: &mut dyn Desktop, params: &Value) -> Result<Value, String> {
    execute_guarded(desktop, params, &|| true)
}

pub(super) fn execute_guarded(
    desktop: &mut dyn Desktop,
    params: &Value,
    gui_enabled: &dyn Fn() -> bool,
) -> Result<Value, String> {
    let check_control = || {
        if gui_enabled() {
            Ok(())
        } else {
            Err("permission_denied: desktop control stopped".to_string())
        }
    };
    let action = tofu_contracts::desktop_step::validate(params)?;
    let observation = |frame: Frame, stale| -> Result<Value, String> {
        let shot = frame.observation(action, stale)?;
        check_control()?;
        Ok(shot)
    };
    check_control()?;
    let before = Frame::capture(desktop)?;
    check_control()?;
    if action == "observe" {
        return observation(before, false);
    }

    // Default stale mode: `"strict"` for v1 single actions (100% backward compatible),
    // `"target_region"` for Skydive `burst` (resilient to blinking carets & clocks).
    let stale_mode =
        params
            .get("stale_mode")
            .and_then(Value::as_str)
            .unwrap_or(if action == "burst" {
                "target_region"
            } else {
                "strict"
            });
    let frame_matches = match stale_mode {
        "none" => true,
        "target_region" => {
            if params["frame_id"] == before.id {
                true
            } else {
                let wanted = params["frame_id"].as_str().unwrap_or("");
                let prev = {
                    let ring = last_grid_slot().lock().unwrap_or_else(|e| e.into_inner());
                    ring.iter().rev().find(|g| g.frame_id == wanted).cloned()
                };
                prev.is_some_and(|g| roi_matches(&g, &before, first_target_coords(params)))
            }
        }
        _ => params["frame_id"] == before.id,
    };
    if !frame_matches {
        let mut shot = observation(before, true)?;
        shot["stale_mode"] = json!(stale_mode);
        return Ok(shot);
    }

    let overlay = params
        .get("overlay")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let image_dims = before.image;
    let input_dims = before.input;

    if action == "burst" {
        let steps = params["steps"]
            .as_array()
            .ok_or("burst requires non-empty steps")?;
        let mut mapped_steps = Vec::with_capacity(steps.len());
        for step in steps {
            if step["action"] == "wait_ms" {
                mapped_steps.push(step.clone());
            } else {
                mapped_steps.push(Frame::input_params_for(image_dims, input_dims, step)?);
            }
        }
        drop(before);

        let mut esc = EscTakeoverDetector::new(desktop.esc_pressed());
        let mut expected_pointer: Option<(i32, i32)> = None;
        let mut completed = 0usize;
        let mut takeover_reason: Option<&'static str> = None;

        for step in &mapped_steps {
            check_control()?;
            if esc.poll(desktop) {
                takeover_reason = Some("esc_double_tap");
                break;
            }
            if let Some((ex, ey)) = expected_pointer {
                if let Ok((px, py)) = desktop.pointer() {
                    if px.abs_diff(ex) > HUMAN_POINTER_TAKEOVER_PX as u32
                        || py.abs_diff(ey) > HUMAN_POINTER_TAKEOVER_PX as u32
                    {
                        takeover_reason = Some("pointer_moved");
                        break;
                    }
                }
            }
            let step_action = step["action"].as_str().unwrap_or("");
            if step_action == "wait_ms" {
                let mut remaining = step["ms"].as_u64().unwrap_or(1);
                while remaining > 0 {
                    check_control()?;
                    if esc.poll(desktop) {
                        takeover_reason = Some("esc_double_tap");
                        break;
                    }
                    let slice = remaining.min(10);
                    desktop.sleep(Duration::from_millis(slice));
                    remaining -= slice;
                }
                if takeover_reason.is_some() {
                    break;
                }
                completed += 1;
                continue;
            }
            if overlay {
                if let (Some(x), Some(y)) = (
                    step["x"].as_i64().or_else(|| step["x1"].as_i64()),
                    step["y"].as_i64().or_else(|| step["y1"].as_i64()),
                ) {
                    desktop.show_overlay(x as i32, y as i32, step_action);
                }
            }
            let res = apply_action(desktop, step_action, step, &check_control);
            if let Err(err) = res {
                if overlay {
                    desktop.clear_overlay();
                }
                let _ = desktop.finish();
                return Err(format!(
                    "Desktop burst input may be partial after {completed} step(s). Observe again before acting. {err}"
                ));
            }
            if let (Some(nx), Some(ny)) = (
                step["x2"].as_i64().or_else(|| step["x"].as_i64()),
                step["y2"].as_i64().or_else(|| step["y"].as_i64()),
            ) {
                expected_pointer = Some((nx as i32, ny as i32));
            }
            completed += 1;
        }
        if overlay {
            desktop.clear_overlay();
        }
        desktop.finish().map_err(|err| {
            format!("Desktop burst input may be partial after {completed} step(s). Observe again. {err}")
        })?;
        let mut shot = check_control()
            .and_then(|()| Frame::capture(desktop))
            .and_then(|after| observation(after, false))
            .map_err(|err| {
                format!("Desktop burst applied ({completed} steps). Observation failed. Do not repeat input. {err}")
            })?;
        shot["applied"] = json!(completed > 0);
        shot["completed_steps"] = json!(completed);
        shot["total_steps"] = json!(mapped_steps.len());
        shot["stale_mode"] = json!(stale_mode);
        shot["human_takeover"] = json!(takeover_reason.is_some());
        if let Some(reason) = takeover_reason {
            shot["takeover_reason"] = json!(reason);
        }
        return Ok(shot);
    }

    let mapped = Frame::input_params_for(image_dims, input_dims, params)?;
    drop(before);
    if overlay {
        if let (Some(x), Some(y)) = (
            mapped["x"].as_i64().or_else(|| mapped["x1"].as_i64()),
            mapped["y"].as_i64().or_else(|| mapped["y1"].as_i64()),
        ) {
            desktop.show_overlay(x as i32, y as i32, action);
        }
    }
    let result = apply_action(desktop, action, &mapped, &check_control);
    if overlay {
        desktop.clear_overlay();
    }
    let flush = desktop.finish();
    result.and(flush).map_err(|err| {
        format!("Desktop input may be partial. Observe again before acting. {err}")
    })?;
    let mut shot = check_control()
        .and_then(|()| Frame::capture(desktop))
        .and_then(|after| observation(after, false))
        .map_err(|err| {
            format!("Desktop input applied. Observation failed. Do not repeat input. {err}")
        })?;
    if stale_mode != "strict" {
        shot["stale_mode"] = json!(stale_mode);
    }
    Ok(shot)
}
