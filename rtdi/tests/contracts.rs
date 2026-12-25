//! Contract and policy tests that run without touching the desktop.

use rtdi_perception::{
    diff, CaptureInfo, CapturePolicy, ForegroundWindow, PerceptionPolicy, PerceptionSnapshot,
    PolicyLimits, Rect, UiElement, UiSummary, SCHEMA_SNAPSHOT,
};

fn snapshot_with(policy: PerceptionPolicy) -> PerceptionSnapshot {
    PerceptionSnapshot {
        schema: SCHEMA_SNAPSHOT.into(),
        seq: 1,
        captured_at_unix_ms: 1_700_000_000_000,
        trigger: "manual".into(),
        phase: "semantic".into(),
        elapsed_ms: 12,
        policy,
        foreground: Some(ForegroundWindow {
            hwnd: 42,
            title: "Testfenster".into(),
            class_name: Some("TestClass".into()),
            pid: 1000,
            process_name: Some("test.exe".into()),
            bounds: Some(Rect {
                left: 0,
                top: 0,
                right: 800,
                bottom: 600,
            }),
            visible: true,
        }),
        ui: UiSummary {
            element_count: 1,
            max_depth_reached: 0,
            truncated: false,
            password_elements: 0,
        },
        elements: vec![UiElement {
            index: 0,
            depth: 0,
            control_type: 50032,
            role: "Window".into(),
            name: "Testfenster".into(),
            automation_id: None,
            class_name: Some("TestClass".into()),
            bounds: None,
            enabled: true,
            offscreen: false,
            is_password: false,
            runtime_id: None,
            has_focus: false,
        }],
        capture: None,
        semantic_digest: String::new(),
        warnings: Vec::new(),
        ready_for_vision: true,
    }
}

#[test]
fn snapshot_roundtrip_and_validate() {
    let mut snap = snapshot_with(PerceptionPolicy::default());
    snap.refresh_digest();
    assert!(snap.validate().is_ok());
    let json = serde_json::to_string(&snap).unwrap();
    let back: PerceptionSnapshot = serde_json::from_str(&json).unwrap();
    assert_eq!(back, snap);
    assert_eq!(back.schema, "vortek.rtdi.snapshot.v1");
    assert_eq!(back.semantic_digest.len(), 16);
}

#[test]
fn validate_fails_closed_on_policy_violations() {
    let mut snap = snapshot_with(PerceptionPolicy::default());
    snap.policy.capture.persist_frames = true;
    assert!(snap.validate().is_err());

    let mut snap = snapshot_with(PerceptionPolicy::default());
    snap.policy.redact_passwords = false;
    assert!(snap.validate().is_err());

    let mut snap = snapshot_with(PerceptionPolicy::default());
    snap.elements[0].is_password = true;
    snap.elements[0].name = "sichtbar".into();
    assert!(snap.validate().is_err());
    snap.elements[0].name = "<redacted>".into();
    assert!(snap.validate().is_ok());

    // Capture metadata without opt-in is rejected.
    let mut snap = snapshot_with(PerceptionPolicy::default());
    snap.capture = Some(CaptureInfo {
        backend: "windows-graphics-capture".into(),
        width: 1,
        height: 1,
        first_frame_ms: 1,
        frame_digest: "0000000000000000".into(),
        mean_luma: 0,
        persisted: false,
    });
    assert!(snap.validate().is_err());

    // Capture metadata with opt-in and persisted=false is accepted.
    let mut policy = PerceptionPolicy::default();
    policy.capture = CapturePolicy {
        enabled: true,
        persist_frames: false,
    };
    let mut snap = snapshot_with(policy);
    snap.capture = Some(CaptureInfo {
        backend: "windows-graphics-capture".into(),
        width: 1,
        height: 1,
        first_frame_ms: 1,
        frame_digest: "0000000000000000".into(),
        mean_luma: 0,
        persisted: false,
    });
    assert!(snap.validate().is_ok());
}

#[test]
fn policy_validation_rejects_persistence() {
    let mut policy = PerceptionPolicy::default();
    policy.capture.persist_frames = true;
    assert!(rtdi_perception::policy::validate(&policy, &PolicyLimits::default()).is_err());
}

#[test]
fn digest_changes_with_foreground_and_elements() {
    let mut a = snapshot_with(PerceptionPolicy::default());
    a.refresh_digest();
    let mut b = a.clone();
    b.elements[0].name = "Anderes Fenster".into();
    b.refresh_digest();
    assert!(diff::semantic_changed(&a.semantic_digest, &b.semantic_digest));
    let mut c = a.clone();
    c.refresh_digest();
    assert_eq!(a.semantic_digest, c.semantic_digest);
}
