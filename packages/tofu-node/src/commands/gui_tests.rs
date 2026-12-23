use super::*;

/// A 1920x1080 screen recording the input it receives (the Python
/// `_FakePyAutoGUI`).
struct FakeDesktop {
    size: (i32, i32),
    pointer: (i32, i32),
    events: Vec<String>,
    pixels: Option<RgbImage>,
    captures: usize,
    fail_key: Option<(Key, bool)>,
    fail_after_input: bool,
    flushed: bool,
    stop_on_char: Option<crate::util::Stop>,
    esc_polls: std::collections::VecDeque<bool>,
    human_jump_on_event_count: Option<(usize, (i32, i32))>,
    overlays: Vec<String>,
    overlay_cleared: usize,
}

impl FakeDesktop {
    fn new() -> Self {
        Self {
            size: (1920, 1080),
            pointer: (100, 100),
            events: Vec::new(),
            pixels: None,
            captures: 0,
            fail_key: None,
            fail_after_input: false,
            flushed: false,
            stop_on_char: None,
            esc_polls: std::collections::VecDeque::new(),
            human_jump_on_event_count: None,
            overlays: Vec::new(),
            overlay_cleared: 0,
        }
    }

    fn small() -> Self {
        Self {
            size: (100, 80),
            pointer: (5, 7),
            // A display with two physical pixels per logical point.
            pixels: Some(RgbImage::new(200, 160)),
            ..Self::new()
        }
    }
}

impl Desktop for FakeDesktop {
    fn size(&mut self) -> Result<(i32, i32), String> {
        Ok(self.size)
    }
    fn capture(&mut self) -> Result<RgbImage, String> {
        self.captures += 1;
        if self.fail_after_input && self.flushed {
            return Err("display disappeared".into());
        }
        if let Some(img) = &self.pixels {
            return Ok(img.clone());
        }
        let mut img = RgbImage::from_pixel(
            self.size.0 as u32,
            self.size.1 as u32,
            image::Rgb([10, 20, 30]),
        );
        for y in 500..540 {
            for x in 700..760 {
                img.put_pixel(
                    x,
                    y,
                    image::Rgb([
                        ((x * 7 + y * 3) % 256) as u8,
                        (x % 256) as u8,
                        (y * 5 % 256) as u8,
                    ]),
                );
            }
        }
        Ok(img)
    }
    fn pointer(&mut self) -> Result<(i32, i32), String> {
        if let Some((threshold, jump_to)) = self.human_jump_on_event_count {
            if self.events.len() >= threshold {
                self.pointer = jump_to;
                self.human_jump_on_event_count = None;
            }
        }
        Ok(self.pointer)
    }
    fn move_to(&mut self, x: i32, y: i32) -> Result<(), String> {
        self.pointer = (x, y);
        self.events.push(format!("move {x},{y}"));
        Ok(())
    }
    fn button(&mut self, button: Button, down: bool) -> Result<(), String> {
        self.events
            .push(format!("{button:?} {}", if down { "down" } else { "up" }));
        Ok(())
    }
    fn scroll(&mut self, clicks: i64) -> Result<(), String> {
        self.events.push(format!("scroll {clicks}"));
        Ok(())
    }
    fn key(&mut self, key: &Key, down: bool) -> Result<(), String> {
        self.events
            .push(format!("{key:?} {}", if down { "down" } else { "up" }));
        if self.fail_key == Some((*key, down)) {
            return Err("key event failed".into());
        }
        Ok(())
    }
    fn type_char(&mut self, c: char) -> Result<(), String> {
        self.events.push(format!("type {c}"));
        if let Some(stop) = &self.stop_on_char {
            stop.set();
        }
        Ok(())
    }
    fn sleep(&mut self, _duration: Duration) {}

    fn finish(&mut self) -> Result<(), String> {
        self.flushed = true;
        Ok(())
    }

    fn esc_pressed(&mut self) -> bool {
        self.esc_polls.pop_front().unwrap_or(false)
    }

    fn show_overlay(&mut self, _x: i32, _y: i32, label: &str) {
        self.overlays.push(label.to_string());
    }

    fn clear_overlay(&mut self) {
        self.overlay_cleared += 1;
    }
}

fn observe(desktop: &mut FakeDesktop) -> Value {
    step::execute(desktop, &json!({"action":"observe"})).unwrap()
}

#[test]
fn desktop_step_observe_click_and_immediate_observation_share_display_geometry() {
    let mut desktop = FakeDesktop::small();
    let first = observe(&mut desktop);
    assert_eq!(first["applied"], false);
    assert_eq!(first["stale"], false);
    assert_eq!(first["action"], "observe");
    assert_eq!(first["frame_id"].as_str().unwrap().len(), 64);
    assert_eq!(first["width"], 200);
    assert_eq!(first["height"], 160);
    assert_eq!(first["format"], "jpeg");
    assert!(first["base64"].is_string());
    assert!(desktop.events.is_empty());
    let clicked = step::execute(
        &mut desktop,
        &json!({
            "action":"click", "frame_id":first["frame_id"], "x":120, "y":159
        }),
    )
    .unwrap();
    assert!(desktop.flushed);
    assert_eq!(desktop.events, ["move 60,79", "Left down", "Left up"]);
    assert_eq!(clicked["action"], "click");
    assert_eq!(clicked["applied"], true);
    assert_eq!(clicked["stale"], false);
    assert_ne!(clicked["frame_id"], first["frame_id"]);
    assert_eq!(desktop.captures, 3);
    assert_eq!(clicked["frame_id"], observe(&mut desktop)["frame_id"]);
}

#[test]
fn desktop_step_stale_frame_returns_the_current_capture_without_input() {
    for change in ["pixel", "pointer", "geometry"] {
        let mut desktop = FakeDesktop::small();
        let first = observe(&mut desktop);
        match change {
            "pixel" => desktop
                .pixels
                .as_mut()
                .unwrap()
                .put_pixel(0, 0, image::Rgb([0, 0, 1])),
            "pointer" => desktop.pointer.1 += 1,
            _ => desktop.size.0 += 1,
        }
        let result = step::execute(
            &mut desktop,
            &json!({
                "action":"type", "text":"private", "frame_id":first["frame_id"]
            }),
        )
        .unwrap();
        assert_eq!(result["applied"], false);
        assert_eq!(result["stale"], true);
        assert!(!result.to_string().contains("private"));
        assert_ne!(result["frame_id"], first["frame_id"]);
        assert!(desktop.events.is_empty());
        assert_eq!(desktop.captures, 2);
        assert_eq!(result["frame_id"], observe(&mut desktop)["frame_id"]);
    }
}

#[test]
fn desktop_step_refuses_invalid_requests_and_corner_abort_before_injecting() {
    let mut desktop = FakeDesktop::small();
    let first = observe(&mut desktop);
    for mut args in [
        json!({"action":"click","x":0}),
        json!({"action":"click","x":0,"y":0,"scale":1}),
        json!({"action":"click","x":0,"y":0,"button":3}),
        json!({"action":"doubleclick","x":200,"y":10}),
        json!({"action":"moveto","x":2,"y":-1}),
        json!({"action":"drag","x1":20,"y1":0,"x2":12,"y2":160}),
        json!({"action":"scroll","x":0,"y":0,"amount":32768}),
        json!({"action":"scroll","x":0,"y":0,"amount":0}),
        json!({"action":"type","text":""}),
        json!({"action":"hotkey","keys":[]}),
        json!({"action":"hotkey","keys":["ctrl","bogus"]}),
        json!({"action":"observe"}),
        json!({"action":"locate"}),
    ] {
        args["frame_id"] = first["frame_id"].clone();
        assert!(step::execute(&mut desktop, &args).is_err(), "{args}");
    }
    for args in [
        json!({"action":"click","x":0,"y":0}),
        json!({"action":"type","text":"hi","frame_id":"bad"}),
    ] {
        assert!(step::execute(&mut desktop, &args).is_err());
    }
    desktop.pointer = (0, 0);
    let corner = observe(&mut desktop);
    let error = step::execute(
        &mut desktop,
        &json!({"action":"click","x":10,"y":5,"frame_id":corner["frame_id"]}),
    )
    .unwrap_err();
    assert!(error.contains(FAIL_SAFE));
    assert!(desktop.events.is_empty());
}

#[test]
fn desktop_step_rechecks_local_control_while_typing_and_before_returning_pixels() {
    let mut desktop = FakeDesktop::small();
    let first = observe(&mut desktop);
    let request = json!({"action":"type", "text":"don't continue", "frame_id":first["frame_id"]});
    let stop = crate::util::Stop::new();
    desktop.stop_on_char = Some(stop.clone());
    let result = step::execute_guarded(&mut desktop, &request, &|| !stop.is_set());
    assert!(result.unwrap_err().contains("partial"));
    assert_eq!(desktop.events, ["type d"]);
    assert!(desktop.flushed);
    let active = std::cell::Cell::new(true);
    let err = step::execute_guarded(&mut desktop, &json!({"action":"observe"}), &|| {
        active.replace(false)
    })
    .unwrap_err();
    assert!(err.contains("permission_denied"));
}

#[test]
fn desktop_step_never_hides_partial_input_on_capture_or_key_failure() {
    let mut desktop = FakeDesktop::small();
    let first = observe(&mut desktop);
    desktop.fail_after_input = true;
    let err = step::execute(
        &mut desktop,
        &json!({
            "action":"type", "text":"你好", "frame_id":first["frame_id"]
        }),
    )
    .unwrap_err();
    assert!(err.contains("applied"), "{err}");
    assert_eq!(desktop.events, ["type 你", "type 好"]);
    for down in [true, false] {
        let mut desktop = FakeDesktop::small();
        desktop.fail_key = Some((keys::parse("t").unwrap(), down));
        let err = step::execute(
            &mut desktop,
            &json!({
                "action":"hotkey", "keys":["ctrl","t"], "frame_id":first["frame_id"]
            }),
        )
        .unwrap_err();
        assert!(err.contains("partial"), "{err}");
        assert_eq!(desktop.events.last().unwrap(), "Named(Ctrl) up");
        assert!(desktop.flushed);
    }
}

fn act(desktop: &mut FakeDesktop, params: Value) -> Value {
    let action = params["action"].as_str().unwrap().to_string();
    outcome(gui_action_with(desktop, &action, &params))
}

#[test]
fn screenshot_click_coordinate_loop_end_to_end() {
    let mut desktop = FakeDesktop::new();
    let shot = screenshot_with(&mut desktop, &json!({})).unwrap();
    assert_eq!(
        (shot["real_width"].as_i64(), shot["real_height"].as_i64()),
        (Some(1920), Some(1080))
    );
    assert_eq!(
        (shot["width"].as_i64(), shot["height"].as_i64()),
        (Some(1024), Some(576))
    );
    assert_eq!(shot["format"], "jpeg");
    assert_eq!(shot["scale"], json!(0.533333));
    let jpeg = base64::engine::general_purpose::STANDARD
        .decode(shot["base64"].as_str().unwrap())
        .unwrap();
    assert_eq!(shot["size_bytes"].as_u64(), Some(jpeg.len() as u64));
    let decoded = image::load_from_memory(&jpeg).unwrap();
    assert_eq!((decoded.width(), decoded.height()), (1024, 576));

    let (x, y) = (
        shot["width"].as_i64().unwrap() / 2,
        shot["height"].as_i64().unwrap() / 2,
    );
    let clicked = act(&mut desktop, json!({"action": "click", "x": x, "y": y}));
    assert_eq!(
        clicked,
        json!({"action": "click", "x": 960, "y": 540, "success": true})
    );
    assert_eq!(desktop.events, ["move 960,540", "Left down", "Left up"]);
}

#[test]
fn screenshot_region_and_max_dimension() {
    let mut desktop = FakeDesktop::new();
    let shot = screenshot_with(&mut desktop, &json!({"region": [10, 20, 300, 200]})).unwrap();
    assert_eq!(
        (shot["width"].as_i64(), shot["height"].as_i64()),
        (Some(300), Some(200))
    );
    assert_eq!(shot["scale"], json!(1.0));
    let capped = screenshot_with(&mut desktop, &json!({"maxDimension": 512})).unwrap();
    assert_eq!(
        (capped["width"].as_i64(), capped["height"].as_i64()),
        (Some(512), Some(288))
    );
    assert_eq!(capped["scale"], json!(0.266667));
    let edge = screenshot_with(&mut desktop, &json!({"region": [1900, 1060, 40, 40]})).unwrap();
    assert_eq!(
        (edge["width"].as_i64(), edge["real_height"].as_i64()),
        (Some(40), Some(40))
    );
    assert!(screenshot_with(&mut desktop, &json!({"region": [0, 0, 0, 10]})).is_err());
    assert!(screenshot_with(&mut desktop, &json!({"maxDimension": "big"})).is_err());
}

#[test]
fn scale_override_sends_real_coordinates() {
    let mut desktop = FakeDesktop::new();
    let moved = act(
        &mut desktop,
        json!({"action": "moveto", "x": 333, "y": 444, "scale": 1, "duration": 0}),
    );
    assert_eq!(
        moved,
        json!({"action": "moveto", "x": 333, "y": 444, "success": true})
    );
    let halved = act(
        &mut desktop,
        json!({"action": "doubleclick", "x": 10, "y": 20, "scale": "0.5"}),
    );
    assert_eq!(halved["x"], 20);
    assert_eq!(halved["y"], 40);
    assert_eq!(
        desktop.events[desktop.events.len() - 4..],
        ["Left down", "Left up", "Left down", "Left up"]
    );
    let bogus = act(
        &mut desktop,
        json!({"action": "moveto", "x": 7, "y": 8, "scale": "x", "duration": 0}),
    );
    assert_eq!(
        (bogus["x"].as_i64(), bogus["y"].as_i64()),
        (Some(7), Some(8))
    );
}

#[test]
fn moveto_tweens_like_pyautogui() {
    let mut desktop = FakeDesktop::new();
    act(
        &mut desktop,
        json!({"action": "moveto", "x": 512, "y": 288, "duration": 0.3}),
    );
    // 0.3 s over 860 px would sleep < 0.05 s per step: int(0.3 / 0.05) == 5 steps, then the target.
    assert_eq!(desktop.events.len(), 6);
    assert_eq!(desktop.events[0], "move 100,100");
    assert_eq!(desktop.events.last().unwrap(), "move 960,540");
}

#[test]
fn drag_scroll_type_and_hotkey() {
    let mut desktop = FakeDesktop::new();
    let drag = act(
        &mut desktop,
        json!({"action": "drag", "x1": 10, "y1": 10, "x2": 20, "y2": 10, "duration": 0, "scale": 1}),
    );
    assert_eq!(drag["from"], json!([10, 10]));
    assert_eq!(drag["to"], json!([20, 10]));
    assert_eq!(
        desktop.events,
        ["move 10,10", "Left down", "move 20,10", "Left up"]
    );

    desktop.events.clear();
    let scroll = act(
        &mut desktop,
        json!({"action": "scroll", "amount": 5, "x": 100, "y": 100, "scale": 1}),
    );
    assert_eq!(
        scroll,
        json!({"action": "scroll", "amount": 5, "success": true})
    );
    assert_eq!(desktop.events, ["move 100,100", "scroll 5"]);

    let typed = act(&mut desktop, json!({"action": "type", "text": "hé!"}));
    assert_eq!(typed["chars"], 3);
    let hotkey = act(
        &mut desktop,
        json!({"action": "hotkey", "keys": ["ctrl", "Shift", "t"]}),
    );
    assert_eq!(hotkey["keys"], json!(["ctrl", "Shift", "t"]));
    let tail = &desktop.events[desktop.events.len() - 6..];
    assert!(
        tail[0].contains("Ctrl") && tail[0].ends_with("down"),
        "{tail:?}"
    );
    assert!(
        tail[5].contains("Ctrl") && tail[5].ends_with("up"),
        "{tail:?}"
    );
    let unknown = act(
        &mut desktop,
        json!({"action": "hotkey", "keys": ["ctrl", "hyperdrive"]}),
    );
    assert_eq!(unknown["error"], "Unknown key: hyperdrive");
    let button = act(&mut desktop, json!({"action": "click", "button": "thumb"}));
    assert!(button["error"]
        .as_str()
        .unwrap()
        .starts_with("button argument must be one of"));
}

#[test]
fn fail_safe_refuses_when_the_pointer_is_in_a_corner() {
    let mut desktop = FakeDesktop::new();
    desktop.pointer = (1919, 0);
    let refused = act(&mut desktop, json!({"action": "click", "x": 5, "y": 5}));
    assert_eq!(refused["error"], FAIL_SAFE);
    assert!(desktop.events.is_empty());
}

#[test]
fn locate_reports_scaled_and_real_centres() {
    let mut desktop = FakeDesktop::new();
    let screen = desktop.capture().unwrap();
    let needle = image::imageops::crop_imm(&screen, 700, 500, 60, 40).to_image();
    let mut png = Vec::new();
    image::DynamicImage::ImageRgb8(needle)
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    let encoded = base64::engine::general_purpose::STANDARD.encode(&png);
    let found = act(&mut desktop, json!({"action": "locate", "image": encoded}));
    assert_eq!(found["found"], true, "{found}");
    assert_eq!(found["region"], json!([700, 500, 60, 40]));
    assert_eq!(
        (found["real_x"].as_i64(), found["real_y"].as_i64()),
        (Some(730), Some(520))
    );
    assert_eq!(
        (found["x"].as_i64(), found["y"].as_i64()),
        (Some(389), Some(277))
    );
    let missing = act(&mut desktop, json!({"action": "locate"}));
    assert_eq!(
        missing["error"],
        "image (base64) required for locate action"
    );
    let garbage = act(&mut desktop, json!({"action": "locate", "image": "!!!"}));
    assert!(garbage["error"]
        .as_str()
        .unwrap()
        .starts_with("invalid base64 image"));
}

#[test]
fn unknown_actions_are_refused_before_touching_the_display() {
    assert_eq!(
        gui_action(&json!({"action": "teleport"}))["error"],
        "Unknown GUI action: teleport"
    );
    assert_eq!(gui_action(&json!({}))["error"], "Unknown GUI action: None");
    assert_eq!(
        clipboard(&json!({"action": "cut"}))["error"],
        "Unknown clipboard action: cut"
    );
    assert!(
        clipboard(&json!({"action": "write", "content": [1]}))["error"]
            .as_str()
            .unwrap()
            .ends_with("not list")
    );
}

#[test]
fn skydive_burst_tolerates_distant_noise_under_target_region_and_catches_roi_shift() {
    let mut desktop = FakeDesktop::small();
    // Make a non-zero uniform background so local edits have clear luma delta.
    desktop.pixels = Some(RgbImage::from_pixel(200, 160, image::Rgb([30, 30, 30])));
    let first = observe(&mut desktop);
    let fid = first["frame_id"].as_str().unwrap().to_string();

    // Mutate a distant corner (bottom-right) while targeting top-left (20, 20).
    // Strict mode would reject; target_region absorbs distant noise (clock/caret)!
    {
        let img = desktop.pixels.as_mut().unwrap();
        for y in 140..160 {
            for x in 180..200 {
                img.put_pixel(x, y, image::Rgb([240, 240, 240]));
            }
        }
    }
    let burst_ok = step::execute(
        &mut desktop,
        &json!({
            "action": "burst",
            "frame_id": fid,
            "stale_mode": "target_region",
            "overlay": true,
            "steps": [
                {"action": "click", "x": 20, "y": 20},
                {"action": "wait_ms", "ms": 1},
                {"action": "type", "text": "go"}
            ]
        }),
    )
    .unwrap();
    assert_eq!(burst_ok["applied"], true);
    assert_eq!(burst_ok["stale"], false);
    assert_eq!(burst_ok["completed_steps"], 3);
    assert_eq!(burst_ok["total_steps"], 3);
    assert_eq!(burst_ok["human_takeover"], false);
    assert_eq!(desktop.overlays.len(), 1);
    assert!(desktop.overlay_cleared >= 1);
    assert!(desktop.events.iter().any(|e| e == "type g"));
    assert!(desktop.events.iter().any(|e| e == "type o"));

    // Now mutate the target ROI itself -> target_region MUST refuse as stale!
    let second = observe(&mut desktop);
    desktop.events.clear();
    {
        let img = desktop.pixels.as_mut().unwrap();
        for y in 0..60 {
            for x in 0..80 {
                img.put_pixel(x, y, image::Rgb([250, 250, 250]));
            }
        }
    }
    let burst_stale = step::execute(
        &mut desktop,
        &json!({
            "action": "burst",
            "frame_id": second["frame_id"],
            "stale_mode": "target_region",
            "steps": [{"action": "click", "x": 20, "y": 20}]
        }),
    )
    .unwrap();
    assert_eq!(burst_stale["applied"], false);
    assert_eq!(burst_stale["stale"], true);
    assert!(desktop.events.is_empty());
}

#[test]
fn skydive_burst_aborts_on_esc_double_tap_and_human_pointer_jump() {
    // 1. Hardware Esc-Esc double-tap aborts mid-burst immediately.
    let mut desktop = FakeDesktop::small();
    let first = observe(&mut desktop);
    // Initial poll -> false; step 0 entry -> true (tap 1); step 0 wait_ms -> false (release); step 1 entry -> true (tap 2 -> ABORT!)
    desktop.esc_polls = std::collections::VecDeque::from([false, true, false, true]);
    let res = step::execute(
        &mut desktop,
        &json!({
            "action": "burst",
            "frame_id": first["frame_id"],
            "overlay": true,
            "steps": [
                {"action": "wait_ms", "ms": 1},
                {"action": "wait_ms", "ms": 1},
                {"action": "type", "text": "must_not_type"}
            ]
        }),
    )
    .unwrap();
    assert_eq!(res["human_takeover"], true);
    assert_eq!(res["takeover_reason"], "esc_double_tap");
    assert_eq!(res["completed_steps"], 1);
    assert_eq!(res["total_steps"], 3);
    assert!(desktop.events.is_empty());
    assert!(desktop.overlay_cleared >= 1);

    // 2. Uncommanded human pointer jump (> 48px) aborts mid-burst immediately.
    let mut desktop2 = FakeDesktop::new();
    let obs2 = observe(&mut desktop2);
    // After the first click (3 events: move, down, up), simulate human yanking mouse to (1600, 900).
    desktop2.human_jump_on_event_count = Some((3, (1600, 900)));
    let res2 = step::execute(
        &mut desktop2,
        &json!({
            "action": "burst",
            "frame_id": obs2["frame_id"],
            "steps": [
                {"action": "click", "x": 100, "y": 100},
                {"action": "type", "text": "aborted_after_jump"}
            ]
        }),
    )
    .unwrap();
    assert_eq!(res2["human_takeover"], true);
    assert_eq!(res2["takeover_reason"], "pointer_moved");
    assert_eq!(res2["completed_steps"], 1);
    assert!(!desktop2.events.iter().any(|e| e.starts_with("type ")));
}

#[test]
fn skydive_stream_control_zero_bytes_static_and_dirty_patch_on_local_change() {
    let mut desktop = FakeDesktop::small();
    desktop.pixels = Some(RgbImage::from_pixel(200, 160, image::Rgb([15, 25, 35])));
    let started = stream::control(&mut desktop, &json!({"action": "start"}), &|| true).unwrap();
    assert_eq!(started["ok"], true);
    assert_eq!(started["active"], true);
    assert_eq!(started["keyframe"], true);
    assert!(started["base64"].is_string());

    // Static screen -> unchanged = true, zero base64 payload!
    let same =
        stream::control(&mut desktop, &json!({"action": "snapshot_delta"}), &|| true).unwrap();
    assert_eq!(same["unchanged"], true);
    assert!(same.get("base64").is_none());

    // Local small change -> cropped dirty_rect patch (not full keyframe)!
    {
        let img = desktop.pixels.as_mut().unwrap();
        for y in 40..56 {
            for x in 68..84 {
                img.put_pixel(x, y, image::Rgb([220, 40, 20]));
            }
        }
    }
    let delta =
        stream::control(&mut desktop, &json!({"action": "snapshot_delta"}), &|| true).unwrap();
    assert_eq!(delta["unchanged"], false);
    assert_eq!(delta["keyframe"], false);
    assert!(delta["dirty_rect"]["width"].as_u64().unwrap() < 200);
    assert!(delta["base64"].is_string());

    let stopped = stream::control(&mut desktop, &json!({"action": "stop"}), &|| true).unwrap();
    assert_eq!(stopped["active"], false);

    // High-DPI / 1080p stream delta scales dirty_rect into keyframe space.
    let mut hd = FakeDesktop::new();
    let base = RgbImage::from_pixel(1920, 1080, image::Rgb([10, 20, 30]));
    hd.pixels = Some(base.clone());
    let hd_start = stream::control(&mut hd, &json!({"action": "start"}), &|| true).unwrap();
    assert_eq!(hd_start["width"], 1024);
    assert_eq!(hd_start["height"], 576);

    let mut mutated = base;
    for y in 160..320 {
        for x in 320..480 {
            mutated.put_pixel(x, y, image::Rgb([240, 200, 100]));
        }
    }
    hd.pixels = Some(mutated);
    let hd_delta =
        stream::control(&mut hd, &json!({"action": "snapshot_delta"}), &|| true).unwrap();
    assert_eq!(hd_delta["keyframe"], false);
    assert_eq!(hd_delta["full_width"], 1024);
    assert_eq!(hd_delta["full_height"], 576);
    assert_eq!(hd_delta["real_full_width"], 1920);
    assert_eq!(hd_delta["real_full_height"], 1080);
    assert_eq!(hd_delta["dirty_rect"]["width"], hd_delta["width"]);
    assert_eq!(hd_delta["dirty_rect"]["height"], hd_delta["height"]);
    assert!(hd_delta["dirty_rect"]["x"].as_i64().unwrap() < 320);
    let _ = stream::control(&mut hd, &json!({"action": "stop"}), &|| true);
}

#[test]
fn gui_rejects_negative_max_dimension_oversized_region_and_unbounded_action_params() {
    let mut desktop = FakeDesktop::new();
    assert!(screenshot_with(&mut desktop, &json!({"maxDimension": -100})).is_err());
    assert!(screenshot_with(&mut desktop, &json!({"region": [0, 0, 100_000, 100_000]})).is_err());
    assert!(screenshot_with(&mut desktop, &json!({"region": [0, 0, 1e20, 10]})).is_err());

    assert!(gui_action_with(
        &mut desktop,
        "click",
        &json!({"x": 10, "y": 10, "clicks": 10_000})
    )
    .is_err());
    assert!(gui_action_with(
        &mut desktop,
        "click",
        &json!({"x": 10, "y": 10, "clicks": -1})
    )
    .is_err());
    assert!(gui_action_with(
        &mut desktop,
        "moveto",
        &json!({"x": 10, "y": 10, "duration": -1.0})
    )
    .is_err());
    assert!(gui_action_with(
        &mut desktop,
        "moveto",
        &json!({"x": 10, "y": 10, "duration": 1e30})
    )
    .is_err());
    assert!(gui_action_with(
        &mut desktop,
        "type",
        &json!({"text": "abc", "interval": 999.0})
    )
    .is_err());
    assert!(gui_action_with(&mut desktop, "scroll", &json!({"amount": 1_000_000})).is_err());
}
