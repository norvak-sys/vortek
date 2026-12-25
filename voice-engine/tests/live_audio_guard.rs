//! Automated runs must never open the physical microphone.

use ferrum_voice::audio_io::{build_platform_input, live_capture_forbidden, FORBID_LIVE_AUDIO_ENV};

#[test]
fn cargo_runs_forbid_live_capture() {
    assert!(live_capture_forbidden(std::env::var(FORBID_LIVE_AUDIO_ENV).ok().as_deref()));
    for value in [None, Some(""), Some("0"), Some(" 0 ")] {
        assert!(!live_capture_forbidden(value), "{value:?}");
    }
}

#[cfg(windows)]
#[tokio::test]
async fn capture_start_is_refused_before_any_device_is_opened() {
    // A device name that matches nothing: even without the guard this cannot
    // fall back to the default microphone.
    let input = build_platform_input("__no_such_device__").unwrap();
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let error = input.start(tx).expect_err("capture must be refused");
    assert!(error.to_string().contains("FERRUM_FORBID_LIVE_AUDIO"), "{error}");
}
