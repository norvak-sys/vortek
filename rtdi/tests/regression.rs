//! RTDI-02 regression tests for context, references, actions, adapter and vision contracts.
//! Pure logic; no desktop interaction.

use rtdi_perception::action::{
    diff_elements, element_identity, precheck, precheck_request, verify_invoke,
    verify_invoke_elements, verify_set_value, ActionKind, ActionPolicy, ActionRequest,
    BlockReason, CancelToken, Gate,
};
use rtdi_perception::hotkey::{HotkeyError, HotkeyKey, HotkeySpec, DEFAULT_ABORT_HOTKEY};
use rtdi_perception::cognitive::{build_context_packet, IsolatedCognitiveAdapter};
use rtdi_perception::context::{
    build_context, freshness_for, ContextPolicy, DesktopContext, MonitorInfo,
};
use rtdi_perception::contract::{
    ForegroundWindow, PerceptionPolicy, PerceptionSnapshot, Rect, UiElement, UiSummary,
    SCHEMA_SNAPSHOT,
};
use rtdi_perception::reference::{resolve_reference, RefError, UiRef};
use rtdi_perception::vision::build_vision_request;

fn fg(hwnd: u64, title: &str, process: &str) -> ForegroundWindow {
    ForegroundWindow {
        hwnd,
        title: title.into(),
        class_name: Some("TestClass".into()),
        pid: 4242,
        process_name: Some(process.into()),
        bounds: Some(Rect { left: 0, top: 0, right: 1000, bottom: 700 }),
        visible: true,
    }
}

fn el(index: u32, depth: u8, role: &str, name: &str, runtime: &[i32]) -> UiElement {
    UiElement {
        index,
        depth,
        control_type: 0,
        role: role.into(),
        name: name.into(),
        automation_id: None,
        class_name: None,
        bounds: Some(Rect { left: 10, top: 10, right: 110, bottom: 40 }),
        enabled: true,
        offscreen: false,
        is_password: false,
        runtime_id: Some(runtime.to_vec()),
        has_focus: false,
    }
}

fn snapshot(elements: Vec<UiElement>) -> PerceptionSnapshot {
    let mut snap = PerceptionSnapshot {
        schema: SCHEMA_SNAPSHOT.into(),
        seq: 1,
        captured_at_unix_ms: 10_000,
        trigger: "manual".into(),
        phase: "semantic".into(),
        elapsed_ms: 5,
        policy: PerceptionPolicy::default(),
        foreground: Some(fg(100, "RTDI Test App", "rtdi-testapp.exe")),
        ui: UiSummary {
            element_count: elements.len() as u32,
            max_depth_reached: elements.iter().map(|e| e.depth).max().unwrap_or(0),
            truncated: false,
            password_elements: elements.iter().filter(|e| e.is_password).count() as u32,
        },
        elements,
        capture: None,
        semantic_digest: String::new(),
        warnings: Vec::new(),
        ready_for_vision: true,
    };
    snap.refresh_digest();
    snap
}

fn sample_elements() -> Vec<UiElement> {
    let mut button = el(0, 1, "Button", "Aktion ausführen", &[42, 100, 101]);
    button.automation_id = Some("rtdi.action.button".into());
    let mut input = el(1, 1, "Edit", "Eingabefeld", &[42, 100, 103]);
    input.automation_id = Some("rtdi.input.edit".into());
    let mut password = el(2, 1, "Edit", "Geheimes Passwort", &[42, 100, 104]);
    password.is_password = true;
    password.automation_id = Some("rtdi.password.edit".into());
    let mut disabled = el(3, 1, "Button", "Deaktiviert", &[42, 100, 105]);
    disabled.enabled = false;
    let mut focused = el(4, 2, "Text", "Fokussierter Text", &[42, 100, 106]);
    focused.has_focus = true;
    let mut offscreen = el(5, 2, "Button", "Unsichtbar", &[42, 100, 107]);
    offscreen.offscreen = true;
    vec![
        el(0, 0, "Window", "RTDI Test App", &[42, 100]),
        button,
        input,
        password,
        disabled,
        focused,
        offscreen,
    ]
}

fn monitor() -> MonitorInfo {
    MonitorInfo {
        device: r"\\.\DISPLAY1".into(),
        bounds: Rect { left: 0, top: 0, right: 2560, bottom: 1440 },
        work_area: Rect { left: 0, top: 0, right: 2560, bottom: 1400 },
        dpi: 144,
        scale_percent: 150,
        primary: true,
    }
}

#[test]
fn context_selection_respects_budget_and_excludes_sensitive_elements() {
    let snap = snapshot(sample_elements());
    let policy = ContextPolicy { budget_elements: 4, stale_after_ms: 3000, local_only: true };
    let ctx = build_context(&snap, vec![monitor()], Some(monitor()), &policy, 10_050, None);
    assert!(ctx.validate().is_ok());
    assert_eq!(ctx.schema, "vortek.rtdi.desktop-context.v1");
    assert_eq!(ctx.selected.len(), 4);
    assert_eq!(ctx.summary.total_elements, 7);
    assert_eq!(ctx.summary.omitted_elements, 3);
    // Password and offscreen elements never enter the context.
    assert!(ctx.selected.iter().all(|c| !c.reference.name.contains("Geheim")));
    assert!(ctx.selected.iter().all(|c| c.reference.name != "Unsichtbar"));
    // Focused element and the interactive button are selected before the disabled one.
    let names: Vec<&str> = ctx.selected.iter().map(|c| c.reference.name.as_str()).collect();
    assert!(names.contains(&"Fokussierter Text"));
    assert!(names.contains(&"Aktion ausführen"));
    assert_eq!(ctx.freshness, "fresh");
    assert_eq!(ctx.age_ms, 50);
    assert!(ctx.policy.local_only);
}

#[test]
fn context_marks_stale_and_window_change() {
    let snap = snapshot(sample_elements());
    let policy = ContextPolicy::default();
    let first = build_context(&snap, vec![monitor()], Some(monitor()), &policy, 10_000, None);
    assert_eq!(first.freshness, "fresh");
    let stale = build_context(&snap, vec![monitor()], Some(monitor()), &policy, 20_000, None);
    assert_eq!(stale.freshness, "stale");
    assert_eq!(stale.age_ms, 10_000);

    let mut next_snap = snap.clone();
    next_snap.foreground = Some(fg(999, "Anderes Fenster", "other.exe"));
    let moved = build_context(&next_snap, vec![monitor()], Some(monitor()), &policy, 10_100, Some(&snap));
    assert!(moved.changes.iter().any(|c| c.kind == "window_change"));
    assert_eq!(freshness_for(2999, 3000), "fresh");
    assert_eq!(freshness_for(3000, 3000), "stale");
}

#[test]
fn context_detects_element_changes_between_snapshots() {
    let before = snapshot(sample_elements());
    let mut after_elements = before.elements.clone();
    after_elements[1].name = "Aktion ausführen (neu)".into();
    after_elements.retain(|e| e.index != 4);
    let after = snapshot(after_elements);
    let ctx = build_context(
        &after,
        vec![monitor()],
        Some(monitor()),
        &ContextPolicy::default(),
        10_100,
        Some(&before),
    );
    let kinds: Vec<&str> = ctx.changes.iter().map(|c| c.kind.as_str()).collect();
    assert!(kinds.contains(&"element_removed"));
    assert!(kinds.iter().any(|k| *k == "element_renamed" || *k == "element_added"));
    assert!(ctx.changes.len() <= 24);
}

#[test]
fn reference_resolution_revalidates_identity_and_state() {
    let elements = sample_elements();
    let window = fg(100, "RTDI Test App", "rtdi-testapp.exe");
    let reference = UiRef::from_element(&window, &elements[1]);
    assert_eq!(reference.runtime_id.as_deref(), Some(&[42, 100, 101][..]));
    assert_eq!(resolve_reference(100, &reference, &elements), Ok(1));
    assert_eq!(resolve_reference(200, &reference, &elements), Err(RefError::WindowChanged));
    assert_eq!(resolve_reference(0, &reference, &elements), Err(RefError::WindowGone));

    // Runtime id gone: element is stale.
    let mut changed = elements.clone();
    changed[1].runtime_id = Some(vec![42, 100, 999]);
    assert_eq!(resolve_reference(100, &reference, &changed), Err(RefError::ElementGone));

    // Same runtime id, renamed element: stale.
    let mut renamed = elements.clone();
    renamed[1].name = "Andere Aktion".into();
    assert_eq!(resolve_reference(100, &reference, &renamed), Err(RefError::ElementChanged));

    // Password target is blocked during resolution.
    let pw_ref = UiRef::from_element(&window, &elements[3]);
    assert_eq!(resolve_reference(100, &pw_ref, &elements), Err(RefError::SensitiveElement));

    // Disabled target and offscreen target.
    let disabled_ref = UiRef::from_element(&window, &elements[4]);
    assert_eq!(resolve_reference(100, &disabled_ref, &elements), Err(RefError::Disabled));
    let offscreen_ref = UiRef::from_element(&window, &elements[6]);
    assert_eq!(resolve_reference(100, &offscreen_ref, &elements), Err(RefError::Offscreen));
}

#[test]
fn reference_fallback_without_runtime_id_requires_uniqueness() {
    let window = fg(100, "RTDI Test App", "rtdi-testapp.exe");
    let mut a = el(0, 1, "Button", "OK", &[1]);
    a.runtime_id = None;
    let mut b = el(1, 1, "Button", "OK", &[2]);
    b.runtime_id = None;
    let reference = UiRef::from_element(&window, &a);
    assert_eq!(reference.runtime_id, None);
    assert_eq!(resolve_reference(100, &reference, &[a.clone()]), Ok(0));
    assert_eq!(
        resolve_reference(100, &reference, &[a.clone(), b.clone()]),
        Err(RefError::Ambiguous)
    );
    let other = el(2, 1, "Button", "Abbrechen", &[3]);
    assert_eq!(resolve_reference(100, &reference, &[other]), Err(RefError::ElementGone));
}

fn request_for(target: UiRef, action: ActionKind, value: Option<&str>, dry_run: bool, confirmed: bool) -> ActionRequest {
    ActionRequest {
        schema: "vortek.rtdi.action-request.v1".into(),
        request_id: "req-1".into(),
        target,
        action,
        value: value.map(str::to_string),
        dry_run,
        confirmed,
        reason: None,
    }
}

fn button_ref(elements: &[UiElement]) -> UiRef {
    let window = fg(100, "RTDI Test App", "rtdi-testapp.exe");
    UiRef::from_element(&window, &elements[1])
}

#[test]
fn action_policy_is_fail_closed() {
    let elements = sample_elements();
    let target = button_ref(&elements);
    let element = &elements[1];
    let req = request_for(target.clone(), ActionKind::Invoke, None, false, true);

    // Empty allowlist denies everything.
    let mut policy = ActionPolicy::default();
    assert_eq!(precheck_request(&req, &policy), Err(BlockReason::ProcessNotAllowed));
    policy.allowed_processes = vec!["rtdi-testapp.exe".into()];
    assert_eq!(precheck(&req, element, &policy), Ok(Gate::Execute));

    // Confirmation required unless confirmed.
    let unconfirmed = request_for(target.clone(), ActionKind::Invoke, None, false, false);
    assert_eq!(
        precheck(&unconfirmed, element, &policy),
        Err(BlockReason::ConfirmationRequired)
    );

    // Dry-run needs no confirmation but never executes.
    let dry = request_for(target.clone(), ActionKind::Invoke, None, true, false);
    assert_eq!(precheck(&dry, element, &policy), Ok(Gate::DryRun));

    // Wrong process is denied.
    let mut other = target.clone();
    other.process_name = Some("notepad.exe".into());
    let req_other = request_for(other, ActionKind::Invoke, None, false, true);
    assert_eq!(precheck_request(&req_other, &policy), Err(BlockReason::ProcessNotAllowed));

    // Action kind can be disabled explicitly.
    let mut no_invoke = policy.clone();
    no_invoke.allow_invoke = false;
    assert_eq!(precheck_request(&req, &no_invoke), Err(BlockReason::ActionNotAllowed));

    // SetValue requires a value and enforces length.
    let set_req = request_for(target.clone(), ActionKind::SetValue, None, true, false);
    assert_eq!(precheck_request(&set_req, &policy), Err(BlockReason::InvalidRequest));
    let too_long = request_for(target.clone(), ActionKind::SetValue, Some(&"x".repeat(300)), true, false);
    assert_eq!(precheck_request(&too_long, &policy), Err(BlockReason::InvalidRequest));

    // Password, disabled and offscreen targets are blocked even when confirmed.
    let mut password = element.clone();
    password.is_password = true;
    assert_eq!(
        precheck(&req, &password, &policy),
        Err(BlockReason::SensitiveElement)
    );
    let mut disabled = element.clone();
    disabled.enabled = false;
    assert_eq!(precheck(&req, &disabled, &policy), Err(BlockReason::ElementDisabled));
    let mut offscreen = element.clone();
    offscreen.offscreen = true;
    assert_eq!(precheck(&req, &offscreen, &policy), Err(BlockReason::ElementOffscreen));
}

#[test]
fn action_verification_detects_changes() {
    let changed = verify_invoke("aaaa", "bbbb", "Zähler: 0", "Zähler: 1");
    assert!(changed.verified && changed.change_detected);
    let unchanged = verify_invoke("aaaa", "aaaa", "Zähler: 0", "Zähler: 0");
    assert!(!unchanged.verified);
    let value_ok = verify_set_value("Hallo", Some("Hallo"));
    assert!(value_ok.verified);
    let value_bad = verify_set_value("Hallo", Some("Anders"));
    assert!(!value_bad.verified);
}

#[test]
fn cancel_token_is_observable() {
    let token = CancelToken::new();
    assert!(!token.is_cancelled());
    token.cancel();
    assert!(token.is_cancelled());
}

#[test]
fn context_packet_respects_byte_budget_and_local_only() {
    let snap = snapshot(sample_elements());
    let policy = ContextPolicy { budget_elements: 16, stale_after_ms: 3000, local_only: true };
    let ctx = build_context(&snap, vec![monitor()], Some(monitor()), &policy, 10_050, None);
    let packet = build_context_packet(&ctx, "Welche Schaltflächen hat das Fenster?", 700);
    assert_eq!(packet.schema, "vortek.rtdi.context-packet.v1");
    assert!(packet.bytes_used <= 700);
    assert!(!packet.cloud_allowed);
    assert_eq!(packet.privacy, "local_only");
    assert!(packet.facts.iter().any(|f| f.contains("RTDI Test App")));
    assert!(packet.facts.iter().all(|f| !f.contains("Geheim")));

    let tiny = build_context_packet(&ctx, "Welche Schaltflächen hat das Fenster?", 120);
    assert!(tiny.bytes_used <= 120);
    assert!(tiny.omitted_elements > 0);
}

#[test]
fn isolated_adapter_answers_questions_from_context_only() {
    let snap = snapshot(sample_elements());
    let policy = ContextPolicy { budget_elements: 16, stale_after_ms: 3000, local_only: true };
    let ctx = build_context(&snap, vec![monitor()], Some(monitor()), &policy, 10_050, None);

    let active = IsolatedCognitiveAdapter::answer("Welches Programm ist aktiv?", &ctx, 1200);
    assert!(active.answered);
    assert!(!active.cloud_used);
    assert!(active.answer.contains("rtdi-testapp.exe"));
    assert_eq!(active.mode, "isolated_test_adapter");

    let buttons = IsolatedCognitiveAdapter::answer("Welche Schaltflächen hat das Fenster?", &ctx, 1200);
    assert!(buttons.answered);
    assert!(buttons.answer.contains("Aktion ausführen"));

    let find = IsolatedCognitiveAdapter::answer("Wo ist die Schaltfläche Aktion ausführen?", &ctx, 1200);
    assert!(find.answered);
    assert!(find.answer.contains("Button"));

    let mon = IsolatedCognitiveAdapter::answer("Welcher Monitor und welche DPI-Skalierung?", &ctx, 1200);
    assert!(mon.answered);
    assert!(mon.answer.contains("150"));

    let unknown = IsolatedCognitiveAdapter::answer("Backe einen Kuchen.", &ctx, 1200);
    assert!(!unknown.answered);
    assert!(unknown.answer.contains("RTDI Test App"));
}

#[test]
fn stale_context_is_marked_for_the_adapter() {
    let snap = snapshot(sample_elements());
    let policy = ContextPolicy { budget_elements: 16, stale_after_ms: 3000, local_only: true };
    let ctx = build_context(&snap, vec![monitor()], Some(monitor()), &policy, 99_000, None);
    let response = IsolatedCognitiveAdapter::answer("Welches Programm ist aktiv?", &ctx, 1200);
    assert!(response.context_freshness == "stale");
    assert!(response.answer.contains("veraltet"));
}

#[test]
fn vision_requests_need_explicit_capture_opt_in() {
    let snap = snapshot(sample_elements());
    assert!(build_vision_request(&snap, "element_lookup").is_none());
    let mut opted_in = snap.clone();
    opted_in.policy.capture.enabled = true;
    let request = build_vision_request(&opted_in, "element_lookup").expect("opt-in request");
    assert_eq!(request.schema, "vortek.rtdi.vision-request.v1");
    assert!(request.capture_opt_in);
    assert!(!request.persistence);
    assert_eq!(request.window_hwnd, 100);
}

#[test]
fn desktop_context_roundtrip_and_validate() {
    let snap = snapshot(sample_elements());
    let ctx = build_context(
        &snap,
        vec![monitor()],
        Some(monitor()),
        &ContextPolicy::default(),
        10_050,
        None,
    );
    let json = serde_json::to_string(&ctx).unwrap();
    let back: DesktopContext = serde_json::from_str(&json).unwrap();
    assert_eq!(back, ctx);
    assert!(back.validate().is_ok());

    let mut bad = ctx.clone();
    bad.policy.local_only = false;
    assert!(bad.validate().is_err());

    let mut over_budget = ctx.clone();
    over_budget.policy.budget_elements = 1;
    assert!(over_budget.validate().is_err());

    let mut huge_budget = ctx.clone();
    huge_budget.policy.budget_elements = 1000;
    assert!(huge_budget.validate().is_err());
}

#[test]
fn invoke_verification_is_element_precise() {
    let before = sample_elements();

    // Relayout and focus changes alone are not an effect of the action.
    let mut moved = before.clone();
    moved[1].bounds = Some(Rect { left: 500, top: 600, right: 700, bottom: 640 });
    moved[1].index = 99;
    moved[1].has_focus = true;
    let target = element_identity(&before[1]);
    let relayout = verify_invoke_elements(&before, &moved, &target, "Aktion ausführen", "Aktion ausführen");
    assert!(!relayout.verified, "relayout/focus must not verify: {relayout:?}");
    assert!(relayout.changed_elements.is_empty());
    assert!(diff_elements(&before, &moved).is_empty());

    // A changed label (counter) is detected and named precisely.
    let mut counted = before.clone();
    counted.push(el(6, 1, "Text", "Zähler: 1", &[42, 100, 200]));
    let added = verify_invoke_elements(&before, &counted, &target, "Aktion ausführen", "Aktion ausführen");
    assert!(added.verified);
    assert!(added.detail.contains("Zähler: 1"));
    assert!(added.changed_elements.iter().any(|c| c.contains("Zähler: 1")));

    let mut before_counter = before.clone();
    before_counter.push(el(7, 1, "Text", "Zähler: 0", &[42, 100, 200]));
    let mut after_counter = before_counter.clone();
    let counter_index = after_counter.len() - 1;
    after_counter[counter_index].name = "Zähler: 1".into();
    let changed = verify_invoke_elements(&before_counter, &after_counter, &target, "Aktion ausführen", "Aktion ausführen");
    assert!(changed.verified);
    assert!(
        changed.changed_elements.iter().any(|c| c.contains("Text 'Zähler: 0' -> 'Zähler: 1'")),
        "{:?}",
        changed.changed_elements
    );

    // Target rename alone is verified.
    let mut renamed = before.clone();
    renamed[1].name = "Aktion ausgeführt".into();
    let tr = verify_invoke_elements(&before, &renamed, &target, "Aktion ausführen", "Aktion ausgeführt");
    assert!(tr.verified);
    assert!(tr.detail.contains("Aktion ausgeführt"));

    // Removed element and enabled-state change are detected.
    let mut removed = before.clone();
    removed.retain(|e| e.index != 3);
    let rm = verify_invoke_elements(&before, &removed, &target, "Aktion ausführen", "Aktion ausführen");
    assert!(rm.verified);
    assert!(rm.changed_elements.iter().any(|c| c.contains("Deaktiviert")));

    let mut enabled = before.clone();
    enabled[1].enabled = false;
    let en = verify_invoke_elements(&before, &enabled, &target, "Aktion ausführen", "Aktion ausführen");
    assert!(en.verified);
    assert!(en.changed_elements.iter().any(|c| c.contains("enabled=true") && c.contains("enabled=false")));

    // Password elements are never part of the verification diff.
    let mut pw_before = before.clone();
    let mut pw_after = before.clone();
    pw_before[3].name = "<redacted>".into();
    pw_after[3].name = "<changed>".into();
    assert!(diff_elements(&pw_before, &pw_after).is_empty());
    let pw = verify_invoke_elements(&pw_before, &pw_after, &target, "Aktion ausführen", "Aktion ausführen");
    assert!(!pw.verified);
    assert!(pw.changed_elements.iter().all(|c| !c.contains("Geheim") && !c.contains("<redacted>")));
}

#[test]
fn invoke_verification_keeps_coarse_digest_api() {
    let changed = verify_invoke("aaaa", "bbbb", "Zähler: 0", "Zähler: 0");
    assert!(changed.verified);
    assert!(changed.detail.contains("window semantic digest changed"));
    let same = verify_invoke("aaaa", "aaaa", "Zähler: 0", "Zähler: 1");
    assert!(same.verified);
    assert!(same.detail.contains("Zähler: 1"));
    assert!(!verify_invoke("aaaa", "aaaa", "Zähler: 0", "Zähler: 0").verified);
}

#[test]
fn abort_hotkey_spec_parsing_is_strict() {
    let spec = HotkeySpec::parse(DEFAULT_ABORT_HOTKEY).unwrap();
    assert!(spec.modifiers.ctrl && spec.modifiers.alt && spec.modifiers.shift && !spec.modifiers.win);
    assert_eq!(spec.key, HotkeyKey::Function(12));
    assert_eq!(spec.win32_codes(), (0x0002 | 0x0001 | 0x0004, 0x7B));
    assert_eq!(spec.to_string(), "ctrl+alt+shift+f12");

    // Order, case and aliases do not matter.
    let other = HotkeySpec::parse(" F10 + Shift + Win + Ctrl ").unwrap();
    assert_eq!(other.key, HotkeyKey::Function(10));
    assert!(other.modifiers.win && other.modifiers.ctrl && other.modifiers.shift && !other.modifiers.alt);
    assert_eq!(other.win32_codes(), (0x0002 | 0x0004 | 0x0008, 0x79));
    assert_eq!(other.to_string(), "ctrl+shift+win+f10");

    let esc = HotkeySpec::parse("ctrl+alt+escape").unwrap();
    assert_eq!(esc.win32_codes(), (0x0002 | 0x0001, 0x1B));
    let letter = HotkeySpec::parse("alt+shift+a").unwrap();
    assert_eq!(letter.win32_codes(), (0x0001 | 0x0004, 0x41));
    let digit = HotkeySpec::parse("ctrl+alt+9").unwrap();
    assert_eq!(digit.win32_codes(), (0x0002 | 0x0001, 0x39));

    // Too few modifiers, missing or multiple keys, duplicates and unknown tokens fail closed.
    assert_eq!(HotkeySpec::parse("ctrl+f12"), Err(HotkeyError::InsufficientModifiers));
    assert_eq!(HotkeySpec::parse("shift+a"), Err(HotkeyError::InsufficientModifiers));
    assert_eq!(HotkeySpec::parse("ctrl+alt+shift"), Err(HotkeyError::MissingKey));
    assert_eq!(HotkeySpec::parse("ctrl+alt+a+b"), Err(HotkeyError::MultipleKeys));
    assert_eq!(HotkeySpec::parse("ctrl+ctrl+alt+a"), Err(HotkeyError::DuplicateModifier("ctrl".into())));
    assert_eq!(HotkeySpec::parse("ctrl+alt+f25"), Err(HotkeyError::UnknownToken("f25".into())));
    assert_eq!(HotkeySpec::parse("ctrl+alt+ä"), Err(HotkeyError::UnknownToken("ä".into())));
    assert_eq!(HotkeySpec::parse("   "), Err(HotkeyError::Empty));
}
