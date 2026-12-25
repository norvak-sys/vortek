//! Global abort hotkey test: registers the real Win32 hotkey on a loopback
//! desktop session, posts the WM_HOTKEY message the OS would send and checks
//! that the CancelToken is cancelled and the registration is cleaned up.
//! No key is injected and no other application is touched.

#![cfg(windows)]

use std::time::{Duration, Instant};

use rtdi_perception::action::CancelToken;
use rtdi_perception::hotkey::HotkeySpec;
use rtdi_perception::platform::register_abort_hotkey;

#[test]
fn abort_hotkey_cancels_token_and_unregisters() {
    let spec = HotkeySpec::parse("ctrl+alt+shift+f12").expect("parse default abort hotkey");
    let token = CancelToken::new();
    let handle = register_abort_hotkey(&spec, token.clone()).expect("register abort hotkey");
    assert!(!handle.fired());
    assert!(!token.is_cancelled());

    // A second registration of the same combination must fail while active.
    let second = register_abort_hotkey(&spec, CancelToken::new());
    assert!(second.is_err());

    // Post the WM_HOTKEY message to the hotkey thread (same message the OS sends).
    assert!(handle.post_hotkey_message(), "post WM_HOTKEY to hotkey thread");
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !token.is_cancelled() {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(token.is_cancelled(), "hotkey must cancel the token");
    assert!(handle.fired(), "hotkey handle must record the press");

    // Shutdown removes the registration; registering again must succeed.
    handle.shutdown();
    let again = register_abort_hotkey(&spec, CancelToken::new()).expect("re-register after shutdown");
    again.shutdown();
}
