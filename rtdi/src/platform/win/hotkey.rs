//! Global abort hotkey via Win32 `RegisterHotKey` on a dedicated message thread.
//!
//! The hotkey is registered only when the caller asks for it. When it fires,
//! the shared [`CancelToken`] is cancelled. The registration is removed when
//! the handle is shut down or dropped.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::JoinHandle;

use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS};
use windows::Win32::UI::WindowsAndMessaging::{
    GetMessageW, PostThreadMessageW, MSG, WM_HOTKEY, WM_QUIT,
};

use crate::action::CancelToken;
use crate::hotkey::HotkeySpec;

/// `MOD_NOREPEAT`: holding the key does not repeat the hotkey message.
const MOD_NOREPEAT_RAW: u32 = 0x4000;
/// Hotkey identifier for this process (any value in 0x0000..=0xBFFF).
const HOTKEY_ID: i32 = 0x5254;

/// Handle for a registered abort hotkey. Shuts down on drop.
pub struct HotkeyHandle {
    thread: Option<JoinHandle<()>>,
    thread_id: u32,
    id: i32,
    fired: Arc<AtomicBool>,
}

impl HotkeyHandle {
    /// True if the hotkey message has been received.
    pub fn fired(&self) -> bool {
        self.fired.load(Ordering::SeqCst)
    }

    /// Post a `WM_HOTKEY` message to the hotkey thread, as the OS would do when
    /// the key combination is pressed. Used by tests; no key is injected.
    pub fn post_hotkey_message(&self) -> bool {
        unsafe {
            PostThreadMessageW(self.thread_id, WM_HOTKEY, WPARAM(self.id as usize), LPARAM(0))
                .is_ok()
        }
    }

    /// Remove the hotkey registration and stop the message thread.
    pub fn shutdown(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        if let Some(thread) = self.thread.take() {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            let _ = thread.join();
        }
    }
}

impl Drop for HotkeyHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Register a global abort hotkey. The returned handle cancels `token` when
/// the hotkey fires. At least two modifiers are required by [`HotkeySpec`].
pub fn register_abort_hotkey(
    spec: &HotkeySpec,
    token: CancelToken,
) -> Result<HotkeyHandle, String> {
    let (mods_raw, vk) = spec.win32_codes();
    let mods = HOT_KEY_MODIFIERS(mods_raw | MOD_NOREPEAT_RAW);
    let (tx, rx) = mpsc::channel::<Result<u32, ()>>();
    let fired = Arc::new(AtomicBool::new(false));
    let fired_thread = fired.clone();
    let thread = std::thread::spawn(move || {
        let thread_id = unsafe { GetCurrentThreadId() };
        let registered = unsafe { RegisterHotKey(None, HOTKEY_ID, mods, vk) }.is_ok();
        if !registered {
            let _ = tx.send(Err(()));
            return;
        }
        if tx.send(Ok(thread_id)).is_err() {
            let _ = unsafe { UnregisterHotKey(None, HOTKEY_ID) };
            return;
        }
        let mut msg = MSG::default();
        loop {
            let result = unsafe { GetMessageW(&mut msg, None, 0, 0) };
            if result.0 == 0 || result.0 == -1 {
                break;
            }
            if msg.message == WM_HOTKEY && msg.wParam.0 == HOTKEY_ID as usize {
                fired_thread.store(true, Ordering::SeqCst);
                token.cancel();
            }
        }
        let _ = unsafe { UnregisterHotKey(None, HOTKEY_ID) };
    });
    match rx.recv() {
        Ok(Ok(thread_id)) => Ok(HotkeyHandle {
            thread: Some(thread),
            thread_id,
            id: HOTKEY_ID,
            fired,
        }),
        Ok(Err(())) => {
            let _ = thread.join();
            Err(format!(
                "register_hotkey_failed for '{spec}': the key combination is already in use or blocked"
            ))
        }
        Err(_) => {
            let _ = thread.join();
            Err(format!("register_hotkey_failed for '{spec}': hotkey thread ended"))
        }
    }
}
