//! DPI-aware monitor work area and centered desktop surface geometry.

/// Usable desktop monitor work area in logical DIP pixels (excluding taskbar/docks).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkArea {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Kind of native desktop surface to position on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceKind {
    Splash,
    Dialog,
    Workspace,
}

/// Centered window bounds in logical DIPs (compatible with Chromium `--window-size`
/// and `--window-position`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowGeometry {
    pub width: i32,
    pub height: i32,
    pub x: i32,
    pub y: i32,
}

/// Convert a physical or virtualized Win32 work-area rectangle and DPI to logical
/// 96-DPI DIP coordinates (matching Chromium `--window-size` / `--window-position`).
pub fn work_area_from_rect_and_dpi(
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    dpi: i32,
) -> Option<WorkArea> {
    let raw_w = right.saturating_sub(left);
    let raw_h = bottom.saturating_sub(top);
    if raw_w <= 0 || raw_h <= 0 {
        return None;
    }
    let effective_dpi = if (72..=480).contains(&dpi) { dpi } else { 96 };
    let scale_down =
        |val: i32| -> i32 { ((i64::from(val) * 96) / i64::from(effective_dpi)) as i32 };
    let width = scale_down(raw_w);
    let height = scale_down(raw_h);
    if width < 320 || height < 240 {
        return None;
    }
    Some(WorkArea {
        x: scale_down(left),
        y: scale_down(top),
        width,
        height,
    })
}

/// Compute harmonious, DPI-aware centered window proportions for `kind` given
/// an optional monitor work area (excluding taskbar/dock).
///
/// Never overflows standard 1080p@125% (1536x816) or 1080p@150% (1280x672)
/// Windows laptop displays while keeping an editorial ~16:10 workspace ratio.
pub fn compute_surface_geometry(kind: SurfaceKind, work_area: Option<WorkArea>) -> WindowGeometry {
    let area = work_area.unwrap_or(WorkArea {
        x: 0,
        y: 0,
        width: 1536,
        height: 864,
    });
    match kind {
        SurfaceKind::Splash => {
            let max_w = (area.width - 32).max(360);
            let max_h = (area.height - 32).max(320);
            let width = 440.min(max_w);
            let height = 380.min(max_h);
            let x = area.x + (area.width - width) / 2;
            let y = area.y + ((area.height - height) * 44) / 100;
            WindowGeometry {
                width,
                height,
                x: x.max(area.x),
                y: y.max(area.y),
            }
        }
        SurfaceKind::Dialog => {
            let max_w = (area.width - 32).max(400);
            let max_h = (area.height - 40).max(460);
            let width = 480.min(max_w);
            let height = 620.min(max_h);
            let x = area.x + (area.width - width) / 2;
            let y = area.y + ((area.height - height) * 45) / 100;
            WindowGeometry {
                width,
                height,
                x: x.max(area.x),
                y: y.max(area.y),
            }
        }
        SurfaceKind::Workspace => {
            let max_w = (area.width - 32).max(760);
            let max_h = (area.height - 28).max(540);
            let target_w = ((i64::from(area.width) * 84) / 100) as i32;
            let target_h = ((i64::from(area.height) * 88) / 100) as i32;
            let mut width = target_w.clamp(1040.min(max_w), 1480.min(max_w));
            let mut height = target_h.clamp(660.min(max_h), 920.min(max_h));
            // Maintain a balanced desktop aspect ratio (~1.42 .. 1.72) without
            // clipping against the monitor work area.
            let max_ratio_w = ((i64::from(height) * 172) / 100) as i32;
            if width > max_ratio_w {
                width = max_ratio_w.max(960.min(max_w));
            }
            let max_ratio_h = ((i64::from(width) * 100) / 142) as i32;
            if height > max_ratio_h && max_ratio_h >= 600.min(max_h) {
                height = max_ratio_h;
            }
            let x = area.x + (area.width - width) / 2;
            let y = area.y + ((area.height - height) * 46) / 100;
            WindowGeometry {
                width,
                height,
                x: x.max(area.x),
                y: y.max(area.y),
            }
        }
    }
}
