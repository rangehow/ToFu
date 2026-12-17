//! One display transaction. The caller owns the physical input lock across
//! validation, observation, input, flush and observation. No frame cache.

use super::{apply_action, encode_screenshot, scaling, Desktop};
use image::RgbImage;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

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

    fn observation(self, action: &str, stale: bool) -> Result<Value, String> {
        let mut shot = encode_screenshot(self.pixels, None)?;
        shot["frame_id"] = Value::String(self.id);
        shot["action"] = json!(action);
        shot["applied"] = json!(!stale && action != "observe");
        shot["stale"] = json!(stale);
        Ok(shot)
    }

    /// Convert each returned-image axis to logical input coordinates. The
    /// integer pixel extents can differ from the nominal scale after rounding.
    fn input_params(&self, params: &Value) -> Result<Value, String> {
        let mut mapped = params.clone();
        for (axis, extent, logical) in [
            (["x", "x1", "x2"], self.image.0, self.input.0),
            (["y", "y1", "y2"], self.image.1, self.input.1),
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
    if params["frame_id"] != before.id {
        return observation(before, true);
    }
    let mapped = before.input_params(params)?;
    drop(before);
    let result = apply_action(desktop, action, &mapped, &check_control);
    let flush = desktop.finish();
    result.and(flush).map_err(|err| {
        format!("Desktop input may be partial. Observe again before acting. {err}")
    })?;
    check_control()
        .and_then(|()| Frame::capture(desktop))
        .and_then(|after| observation(after, false))
        .map_err(|err| {
            format!("Desktop input applied. Observation failed. Do not repeat input. {err}")
        })
}
