//! `rtdi-testapp` – controlled Windows test target for RTDI-02 interaction demos.
//!
//! A plain Win32 window with standard controls:
//! - Button "Aktion ausführen" (Invoke increments the counter label),
//! - Static counter label "Zähler: N",
//! - Edit field "Eingabefeld" (Value pattern),
//! - Password edit (ES_PASSWORD; must stay masked and blocked for actions),
//! - Disabled button "Deaktiviert".
//!
//! The window title is fixed so tests can find it. This application owns no data.

#![cfg_attr(not(windows), allow(dead_code))]

#[cfg(not(windows))]
fn main() {
    eprintln!("rtdi-testapp requires Windows");
    std::process::exit(2);
}

#[cfg(windows)]
fn main() {
    use std::ffi::c_void;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Gdi::UpdateWindow;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetDlgItem as WinGetDlgItem, GetMessageW,
        PostQuitMessage, RegisterClassW, SetWindowTextW, ShowWindow, TranslateMessage,
        BN_CLICKED, CW_USEDEFAULT, ES_AUTOHSCROLL, ES_PASSWORD, HMENU, MSG, SW_SHOW,
        WINDOW_EX_STYLE, WINDOW_STYLE, WM_COMMAND, WM_DESTROY, WNDCLASSW, WS_BORDER, WS_CHILD,
        WS_OVERLAPPEDWINDOW, WS_TABSTOP, WS_VISIBLE,
    };

    const ID_BUTTON: usize = 101;
    const ID_COUNTER: usize = 102;
    const ID_EDIT: usize = 103;
    const ID_PASSWORD: usize = 104;
    const ID_DISABLED: usize = 105;

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_COMMAND => {
                let id = (wparam.0 & 0xFFFF) as usize;
                let notification = ((wparam.0 >> 16) & 0xFFFF) as u32;
                if id == ID_BUTTON && notification == BN_CLICKED {
                    // State lives in a single global counter of this test app.
                    COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let value = COUNTER.load(std::sync::atomic::Ordering::SeqCst);
                    update_counter_label(get_dlg_item(hwnd, ID_COUNTER).unwrap_or_default(), value);
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    static COUNTER: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

    fn update_counter_label(hwnd: HWND, value: i32) {
        let text: Vec<u16> = format!("Zähler: {value}")
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            let _ = SetWindowTextW(hwnd, PCWSTR(text.as_ptr()));
        }
    }

    fn get_dlg_item(parent: HWND, id: usize) -> windows::core::Result<HWND> {
        unsafe { WinGetDlgItem(Some(parent), id as i32) }
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe {
        let hinstance = GetModuleHandleW(None).expect("module handle");
        let class_name = wide("RtdiTestAppWindow");
        let window_title = wide("RTDI Test App (Controlled Target)");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(window_title.as_ptr()),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            560,
            320,
            None,
            None,
            Some(hinstance.into()),
            None,
        )
        .expect("main window");

        let child = |class: &str, text: &str, style: WINDOW_STYLE, x: i32, y: i32, w: i32, h: i32, id: usize| -> HWND {
            let class_w = wide(class);
            let text_w = wide(text);
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class_w.as_ptr()),
                PCWSTR(text_w.as_ptr()),
                WS_CHILD | WS_VISIBLE | style,
                x,
                y,
                w,
                h,
                Some(hwnd),
                Some(HMENU(id as usize as *mut c_void)),
                Some(hinstance.into()),
                None,
            )
            .expect("child control")
        };

        let counter = child(
            "STATIC",
            "Zähler: 0",
            WINDOW_STYLE(0),
            24,
            24,
            220,
            28,
            ID_COUNTER,
        );
        update_counter_label(counter, 0);
        let _button = child(
            "BUTTON",
            "Aktion ausführen",
            WS_TABSTOP | WINDOW_STYLE(0x0000_0000),
            24,
            68,
            200,
            36,
            ID_BUTTON,
        );
        let _edit = child(
            "EDIT",
            "",
            WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            24,
            120,
            260,
            28,
            ID_EDIT,
        );
        let _password = child(
            "EDIT",
            "",
            WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_PASSWORD as u32 | ES_AUTOHSCROLL as u32),
            24,
            164,
            260,
            28,
            ID_PASSWORD,
        );
        let disabled = child(
            "BUTTON",
            "Deaktiviert",
            WS_TABSTOP | WINDOW_STYLE(0x0000_0000),
            300,
            68,
            180,
            36,
            ID_DISABLED,
        );
        let _ = EnableWindow(disabled, false);

        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = UpdateWindow(hwnd);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
