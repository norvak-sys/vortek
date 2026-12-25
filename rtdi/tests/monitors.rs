//! Multi-monitor and mixed-DPI regression tests with mock monitor geometries.
//! Pure logic; no display hardware required.

use rtdi_perception::context::{build_context, ContextPolicy, DesktopContext, MonitorInfo};
use rtdi_perception::contract::{
    ForegroundWindow, PerceptionPolicy, PerceptionSnapshot, Rect, UiElement, UiSummary,
    SCHEMA_SNAPSHOT,
};
use rtdi_perception::monitors::{
    intersection_area, monitor_for_point, monitor_for_rect, monitors_overlap, scale_percent,
    validate_monitors,
};

fn mon(device: &str, l: i32, t: i32, r: i32, b: i32, dpi: u32, primary: bool) -> MonitorInfo {
    MonitorInfo {
        device: device.into(),
        bounds: Rect { left: l, top: t, right: r, bottom: b },
        work_area: Rect { left: l, top: t, right: r, bottom: b - 40 },
        dpi,
        scale_percent: scale_percent(dpi),
        primary,
    }
}

/// Primary 2560x1440 @96, right 3840x2160 @144 (150 %), left 1920x1080 @120 (125 %).
fn triple_layout() -> Vec<MonitorInfo> {
    vec![
        mon(r"\\.\DISPLAY1", 0, 0, 2560, 1440, 96, true),
        mon(r"\\.\DISPLAY2", 2560, 0, 6400, 2160, 144, false),
        mon(r"\\.\DISPLAY3", -1920, 0, 0, 1080, 120, false),
    ]
}

#[test]
fn dpi_scale_percent_values() {
    assert_eq!(scale_percent(0), 100);
    assert_eq!(scale_percent(96), 100);
    assert_eq!(scale_percent(120), 125);
    assert_eq!(scale_percent(144), 150);
    assert_eq!(scale_percent(168), 175);
    assert_eq!(scale_percent(192), 200);
    assert_eq!(scale_percent(288), 300);
}

#[test]
fn mixed_dpi_topology_is_valid() {
    let monitors = triple_layout();
    assert!(validate_monitors(&monitors).is_ok());
    assert_eq!(monitors[1].scale_percent, 150);
    assert_eq!(monitors[2].scale_percent, 125);
    assert_eq!(monitors.iter().filter(|m| m.primary).count(), 1);
    assert!(monitors_overlap(&monitors[0], &monitors[1]) == false);
    assert!(monitors_overlap(&monitors[0], &monitors[2]) == false);
}

#[test]
fn selector_picks_monitor_by_overlap_and_negative_coordinates() {
    let monitors = triple_layout();

    // Fully on the secondary 4K monitor.
    let on_right = Rect { left: 3000, top: 100, right: 4200, bottom: 700 };
    assert_eq!(monitor_for_rect(on_right, &monitors).unwrap().device, r"\\.\DISPLAY2");

    // Window mostly on the secondary, small overlap on primary.
    let straddle = Rect { left: 2400, top: 100, right: 3000, bottom: 600 };
    // 160 px on primary (2400..2560) vs 440 px on secondary (2560..3000).
    assert_eq!(monitor_for_rect(straddle, &monitors).unwrap().device, r"\\.\DISPLAY2");

    // Equal overlap ties prefer the primary monitor.
    let tie = Rect { left: 2460, top: 100, right: 2660, bottom: 400 };
    assert_eq!(monitor_for_rect(tie, &monitors).unwrap().device, r"\\.\DISPLAY1");

    // Left monitor with negative coordinates.
    let on_left = Rect { left: -1800, top: 50, right: -400, bottom: 900 };
    assert_eq!(monitor_for_rect(on_left, &monitors).unwrap().device, r"\\.\DISPLAY3");

    // No overlap: nearest monitor to the rectangle center wins.
    let far_right = Rect { left: 9000, top: 100, right: 9100, bottom: 300 };
    assert_eq!(monitor_for_rect(far_right, &monitors).unwrap().device, r"\\.\DISPLAY2");
    let far_left = Rect { left: -5000, top: 100, right: -4900, bottom: 300 };
    assert_eq!(monitor_for_rect(far_left, &monitors).unwrap().device, r"\\.\DISPLAY3");

    // Points.
    assert_eq!(monitor_for_point(100, 100, &monitors).unwrap().device, r"\\.\DISPLAY1");
    assert_eq!(monitor_for_point(-1, 100, &monitors).unwrap().device, r"\\.\DISPLAY3");
    assert_eq!(monitor_for_point(3000, 100, &monitors).unwrap().device, r"\\.\DISPLAY2");
    assert_eq!(monitor_for_rect(tie, &[]), None);
    assert_eq!(monitor_for_point(0, 0, &[]), None);
}

#[test]
fn intersection_area_and_adjacency() {
    let a = Rect { left: 0, top: 0, right: 100, bottom: 100 };
    let b = Rect { left: 50, top: 50, right: 150, bottom: 150 };
    assert_eq!(intersection_area(a, b), 2500);
    let disjoint = Rect { left: 100, top: 0, right: 200, bottom: 100 };
    assert_eq!(intersection_area(a, disjoint), 0);
    let mirrored_a = mon("A", 0, 0, 100, 100, 96, true);
    let mirrored_b = mon("B", 0, 0, 100, 100, 96, false);
    assert!(monitors_overlap(&mirrored_a, &mirrored_b));
}

#[test]
fn validation_rejects_broken_topologies() {
    assert!(validate_monitors(&[]).is_err());

    let mut inverted = triple_layout();
    inverted[0].bounds = Rect { left: 100, top: 0, right: 100, bottom: 500 };
    assert!(validate_monitors(&inverted).is_err());

    let mut work_outside = triple_layout();
    work_outside[0].work_area = Rect { left: -10, top: 0, right: 2560, bottom: 1400 };
    assert!(validate_monitors(&work_outside).is_err());

    let mut bad_scale = triple_layout();
    bad_scale[1].scale_percent = 100; // DPI 144 needs 150 %
    assert!(validate_monitors(&bad_scale).is_err());

    let mut bad_dpi = triple_layout();
    bad_dpi[1].dpi = 2000;
    bad_dpi[1].scale_percent = scale_percent(2000);
    assert!(validate_monitors(&bad_dpi).is_err());

    let mut no_primary = triple_layout();
    no_primary[0].primary = false;
    assert!(validate_monitors(&no_primary).is_err());

    let mut two_primaries = triple_layout();
    two_primaries[1].primary = true;
    assert!(validate_monitors(&two_primaries).is_err());

    let mut duplicate = triple_layout();
    duplicate[2].device = r"\\.\display1".into();
    assert!(validate_monitors(&duplicate).is_err());

    let mut empty_device = triple_layout();
    empty_device[0].device = "  ".into();
    assert!(validate_monitors(&empty_device).is_err());
}

#[test]
fn desktop_context_roundtrip_with_multimonitor_mixed_dpi() {
    let monitors = triple_layout();
    let window_rect = Rect { left: 3000, top: 100, right: 4200, bottom: 700 };
    let snapshot = PerceptionSnapshot {
        schema: SCHEMA_SNAPSHOT.into(),
        seq: 3,
        captured_at_unix_ms: 50_000,
        trigger: "manual".into(),
        phase: "semantic".into(),
        elapsed_ms: 4,
        policy: PerceptionPolicy::default(),
        foreground: Some(ForegroundWindow {
            hwnd: 77,
            title: "Mixed DPI App".into(),
            class_name: Some("TestClass".into()),
            pid: 1234,
            process_name: Some("app.exe".into()),
            bounds: Some(window_rect),
            visible: true,
        }),
        ui: UiSummary { element_count: 1, max_depth_reached: 0, truncated: false, password_elements: 0 },
        elements: vec![UiElement {
            index: 0,
            depth: 0,
            control_type: 50032,
            role: "Window".into(),
            name: "Mixed DPI App".into(),
            automation_id: None,
            class_name: None,
            bounds: Some(window_rect),
            enabled: true,
            offscreen: false,
            is_password: false,
            runtime_id: Some(vec![42, 77]),
            has_focus: true,
        }],
        capture: None,
        semantic_digest: String::new(),
        warnings: Vec::new(),
        ready_for_vision: true,
    };
    let selected_monitor = monitor_for_rect(window_rect, &monitors).unwrap();
    let context = build_context(
        &snapshot,
        monitors.clone(),
        Some(selected_monitor),
        &ContextPolicy::default(),
        50_100,
        None,
    );
    assert!(context.validate().is_ok());
    assert_eq!(context.monitors.len(), 3);
    let fg_monitor = context.monitor.as_ref().unwrap();
    assert_eq!(fg_monitor.device, r"\\.\DISPLAY2");
    assert_eq!(fg_monitor.dpi, 144);
    assert_eq!(fg_monitor.scale_percent, 150);
    assert_eq!(fg_monitor.bounds.width(), 3840);
    assert_eq!(fg_monitor.bounds.height(), 2160);

    let json = serde_json::to_string(&context).unwrap();
    let back: DesktopContext = serde_json::from_str(&json).unwrap();
    assert_eq!(back, context);
    assert_eq!(back.monitors[0].dpi, 96);
    assert_eq!(back.monitors[2].bounds.left, -1920);
    assert!(validate_monitors(&back.monitors).is_ok());
}
