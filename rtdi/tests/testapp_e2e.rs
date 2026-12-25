//! Automated end-to-end regression against the controlled RTDI test application.
//!
//! Spawns `rtdi-testapp.exe`, targets only that process/window, and verifies
//! dry-run, confirmation gate, confirmed Invoke with post-action verification,
//! password blocking, allowlist denial, SetValue and stale-reference handling.
//! No other desktop application is touched.

#![cfg(windows)]

use std::process::{Child, Command};
use std::time::{Duration, Instant};

use rtdi_perception::action::{ActionKind, ActionPolicy, ActionRequest, CancelToken};
use rtdi_perception::platform::{
    execute_action_default, find_visible_windows_for_pid, init_dpi_awareness, UiaSession,
};
use rtdi_perception::{ActionKind as Kind, PerceptionPolicy, UiRef};

struct TestApp {
    child: Child,
    hwnd: u64,
    process_name: String,
}

impl TestApp {
    fn start() -> Self {
        init_dpi_awareness();
        let exe = env!("CARGO_BIN_EXE_rtdi-testapp");
        let child = Command::new(exe).spawn().expect("spawn rtdi-testapp");
        let pid = child.id();
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            if let Some(hwnd) = find_visible_windows_for_pid(pid).into_iter().next() {
                return Self {
                    child,
                    hwnd,
                    process_name: "rtdi-testapp.exe".into(),
                };
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("test app window did not appear");
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        std::thread::sleep(Duration::from_millis(150));
    }
}

impl Drop for TestApp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn semantic_policy() -> PerceptionPolicy {
    PerceptionPolicy {
        max_elements: 200,
        max_depth: 12,
        include_offscreen: false,
        redact_passwords: true,
        capture: Default::default(),
    }
}

#[test]
fn controlled_interaction_against_testapp() {
    let mut app = TestApp::start();
    let session = UiaSession::new().expect("UIA session");
    let (fg, _, elements, warnings) = session.snapshot_window(app.hwnd, &semantic_policy());
    let fg = fg.expect("window info");
    assert!(warnings.is_empty() || warnings.iter().all(|w| w != "no_window"));

    let button = elements
        .iter()
        .find(|e| e.name == "Aktion ausführen")
        .expect("invoke button");
    let edit = elements
        .iter()
        .find(|e| e.role == "Edit" && !e.is_password && e.enabled)
        .expect("editable field");
    let password = elements
        .iter()
        .find(|e| e.is_password)
        .expect("password field");
    assert_eq!(password.name, "<redacted>");
    let disabled = elements
        .iter()
        .find(|e| e.name == "Deaktiviert")
        .expect("disabled button");
    assert!(!disabled.enabled);

    let button_ref = UiRef::from_element(&fg, button);
    let edit_ref = UiRef::from_element(&fg, edit);
    let password_ref = UiRef::from_element(&fg, password);
    let disabled_ref = UiRef::from_element(&fg, disabled);

    let mut policy = ActionPolicy::default();
    policy.allowed_processes = vec![app.process_name.clone()];
    let token = CancelToken::new();

    let counter = |session: &UiaSession, hwnd: u64| -> String {
        let (_, _, els, _) = session.snapshot_window(hwnd, &semantic_policy());
        els.iter()
            .find(|e| e.name.starts_with("Zähler:"))
            .map(|e| e.name.clone())
            .unwrap_or_default()
    };
    assert_eq!(counter(&session, app.hwnd), "Zähler: 0");

    // Dry run changes nothing.
    let dry = ActionRequest::new(button_ref.clone(), Kind::Invoke, None, true, false);
    let dry_res = execute_action_default(&session, &dry, &policy, &token);
    assert_eq!(dry_res.status, "dry_run");
    assert_eq!(counter(&session, app.hwnd), "Zähler: 0");

    // Unconfirmed action is blocked.
    let unconfirmed = ActionRequest::new(button_ref.clone(), Kind::Invoke, None, false, false);
    let blocked = execute_action_default(&session, &unconfirmed, &policy, &token);
    assert_eq!(blocked.status, "blocked");
    assert_eq!(blocked.block_reason.as_deref(), Some("confirmation_required"));
    assert_eq!(counter(&session, app.hwnd), "Zähler: 0");

    // Empty allowlist denies even a confirmed request.
    let deny_all = ActionPolicy::default();
    let denied = execute_action_default(&session, &ActionRequest::new(button_ref.clone(), Kind::Invoke, None, false, true), &deny_all, &token);
    assert_eq!(denied.block_reason.as_deref(), Some("process_not_allowed"));
    assert_eq!(counter(&session, app.hwnd), "Zähler: 0");

    // Confirmed invoke executes and the counter label changes (post-verification).
    let confirmed = ActionRequest::new(button_ref.clone(), Kind::Invoke, None, false, true);
    let executed = execute_action_default(&session, &confirmed, &policy, &token);
    assert_eq!(executed.status, "executed", "result: {executed:?}");
    assert!(executed.verification.verified);
    assert!(
        executed.verification.detail.contains("Zähler"),
        "precise verification must name the changed element: {}",
        executed.verification.detail
    );
    assert!(executed
        .verification
        .changed_elements
        .iter()
        .any(|c| c.contains("Zähler: 0") && c.contains("Zähler: 1")));
    assert_eq!(counter(&session, app.hwnd), "Zähler: 1");

    // SetValue executes and is verified by value read-back.
    let set_req = ActionRequest::new(edit_ref.clone(), Kind::SetValue, Some("RTDI-02".into()), false, true);
    let set_res = execute_action_default(&session, &set_req, &policy, &token);
    assert_eq!(set_res.status, "executed", "result: {set_res:?}");
    assert!(set_res.verification.verified);

    // Password field is always blocked.
    let pw_req = ActionRequest::new(password_ref, Kind::SetValue, Some("secret".into()), false, true);
    let pw_res = execute_action_default(&session, &pw_req, &policy, &token);
    assert_eq!(pw_res.block_reason.as_deref(), Some("sensitive_element"));

    // Disabled control is blocked.
    let disabled_req = ActionRequest::new(disabled_ref, Kind::Invoke, None, false, true);
    let disabled_res = execute_action_default(&session, &disabled_req, &policy, &token);
    assert_eq!(disabled_res.block_reason.as_deref(), Some("element_disabled"));

    // Cancelled token aborts without touching the app.
    let cancelled = CancelToken::new();
    cancelled.cancel();
    let cancel_res = execute_action_default(&session, &confirmed, &policy, &cancelled);
    assert_eq!(cancel_res.status, "cancelled");
    assert_eq!(counter(&session, app.hwnd), "Zähler: 1");

    // User input after baseline aborts before execution.
    let tick = std::sync::atomic::AtomicU32::new(10);
    let input = || tick.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    let takeover = rtdi_perception::platform::execute_action(&session, &confirmed, &policy, &token, &input);
    assert_eq!(takeover.block_reason.as_deref(), Some("user_took_over"));
    assert!(takeover.user_priority);
    assert_eq!(counter(&session, app.hwnd), "Zähler: 1");

    // After the window closes the old reference is stale and blocked.
    app.stop();
    let stale = execute_action_default(&session, &confirmed, &policy, &token);
    assert_eq!(stale.status, "blocked");
    assert!(matches!(
        stale.block_reason.as_deref(),
        Some("window_gone") | Some("uia_unavailable") | Some("element_gone")
    ));

    // Unsupported action kind is rejected by the parser.
    assert!(ActionKind::parse("delete_file").is_none());
    assert_eq!(ActionKind::parse("invoke"), Some(ActionKind::Invoke));
}
