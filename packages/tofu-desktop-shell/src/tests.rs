use super::*;

#[test]
fn win32_colorref_and_dpi_work_area_math_are_exact() {
    assert_eq!(rgb_to_win32_colorref(0xF1, 0xEA, 0xDC), 0x00DC_EAF1);
    assert_eq!(rgb_to_win32_colorref(0x22, 0x17, 0x0F), 0x000F_1722);
    // 1920x1080 @ 150% DPI (144) with 60px taskbar -> 1280x680 DIP work area.
    assert_eq!(
        work_area_from_rect_and_dpi(0, 0, 1920, 1020, 144),
        Some(WorkArea {
            x: 0,
            y: 0,
            width: 1280,
            height: 680,
        })
    );
    // DPI-unaware 96 DPI already returns logical DIPs unchanged.
    assert_eq!(
        work_area_from_rect_and_dpi(0, 0, 1536, 816, 96),
        Some(WorkArea {
            x: 0,
            y: 0,
            width: 1536,
            height: 816,
        })
    );
    assert_eq!(work_area_from_rect_and_dpi(0, 0, 0, 0, 96), None);
}

#[test]
fn surface_geometry_fits_common_windows_dpi_monitors_and_centers_cleanly() {
    let laptop_150 = WorkArea {
        x: 0,
        y: 0,
        width: 1280,
        height: 672,
    };
    let ws = compute_surface_geometry(SurfaceKind::Workspace, Some(laptop_150));
    assert!(ws.width <= laptop_150.width - 32, "width overflow: {ws:?}");
    assert!(
        ws.height <= laptop_150.height - 28,
        "height overflow: {ws:?}"
    );
    assert!(ws.x > 0 && ws.y > 0, "must center inside monitor: {ws:?}");

    let laptop_125 = WorkArea {
        x: 0,
        y: 0,
        width: 1536,
        height: 816,
    };
    let ws125 = compute_surface_geometry(SurfaceKind::Workspace, Some(laptop_125));
    assert!(ws125.width <= laptop_125.width - 32);
    assert!(ws125.height <= laptop_125.height - 28);
    assert!(ws125.width >= 1040 && ws125.height >= 660);

    let splash = compute_surface_geometry(SurfaceKind::Splash, Some(laptop_150));
    assert_eq!((splash.width, splash.height), (440, 380));
    assert_eq!(splash.x, (1280 - 440) / 2);

    let dialog = compute_surface_geometry(SurfaceKind::Dialog, Some(laptop_150));
    assert_eq!(dialog.width, 480);
    assert!(dialog.height <= laptop_150.height - 40);

    // Explicit geometry override wins (e.g. splash opening at workspace bounds).
    let options = DesktopSurfaceOptions {
        geometry: Some(ws),
        ..DesktopSurfaceOptions::default()
    };
    assert_eq!(resolved_surface_geometry(SurfaceKind::Splash, &options), ws);
}

#[test]
fn isolated_shell_profile_and_url_decoration_are_idempotent() {
    assert_eq!(
        decorate_desktop_app_url("http://127.0.0.1:15001"),
        "http://127.0.0.1:15001?desktop=1"
    );
    assert_eq!(
        decorate_desktop_app_url("http://127.0.0.1:15001/#/world"),
        "http://127.0.0.1:15001/?desktop=1#/world"
    );
    assert_eq!(
        decorate_desktop_app_url("http://127.0.0.1:15001/?desktop=1#/world"),
        "http://127.0.0.1:15001/?desktop=1#/world"
    );
    assert!(is_loopback_http_url("http://127.0.0.1:15000/"));
    assert!(is_loopback_http_url("http://localhost:15000"));
    assert!(!is_loopback_http_url("https://example.com"));

    let dir = tempfile::tempdir().expect("tempdir");
    prepare_isolated_shell_profile(dir.path()).expect("seed profile");
    assert!(dir.path().join("First Run").is_file());
    let prefs_path = dir.path().join("Default/Preferences");
    assert!(prefs_path.is_file());
    std::fs::write(&prefs_path, r#"{"custom":true}"#).expect("customize prefs");
    prepare_isolated_shell_profile(dir.path()).expect("idempotent re-seed");
    assert_eq!(
        std::fs::read_to_string(&prefs_path).expect("read prefs"),
        r#"{"custom":true}"#
    );

    let geom = compute_surface_geometry(SurfaceKind::Workspace, None);
    let args = build_chromium_app_args("http://127.0.0.1:15000?desktop=1", geom, Some(dir.path()));
    assert!(args.iter().any(|a| a == "--disable-extensions"));
    assert!(args.iter().any(|a| a.starts_with("--window-position=")));
    assert!(args.iter().any(|a| a.starts_with("--user-data-dir=")));
}

#[test]
fn locale_parsing_maps_chinese_and_english_tags() {
    assert_eq!(lang_of("zh-CN"), Some(DesktopLang::Zh));
    assert_eq!(lang_of("zh_TW.UTF-8"), Some(DesktopLang::Zh));
    assert_eq!(lang_of("Chinese (Simplified)"), Some(DesktopLang::Zh));
    assert_eq!(lang_of("en-US"), Some(DesktopLang::En));
    assert_eq!(lang_of("   "), None);
    assert_eq!(DesktopLang::Zh.html_lang(), "zh-CN");
    assert_eq!(DesktopLang::En.html_lang(), "en");
}
