use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{HINSTANCE, HWND, POINT};
use windows_sys::Win32::UI::Shell::{NIF_ICON, NIF_MESSAGE, NIF_TIP, NOTIFYICONDATAW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, DispatchMessageW, GetCursorPos, GetMessageW,
    PostMessageW, SetForegroundWindow, TrackPopupMenu, TranslateMessage, MF_CHECKED, MF_SEPARATOR,
    MF_STRING, MF_UNCHECKED, MSG, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTBUTTON, WM_APP, WM_NULL,
};

use super::win32::{is_autostart_enabled, load_app_icon, to_wide};

pub(super) const WM_TRAY: u32 = WM_APP + 1;
pub(super) const TRAY_ICON_ID: u32 = 1;

pub(super) const CMD_OPEN_PANEL: usize = 1001;
pub(super) const CMD_COPY_ADDRESS: usize = 1002;
pub(super) const CMD_TOGGLE_AUTOSTART: usize = 1003;
pub(super) const CMD_OPEN_DATA_DIR: usize = 1004;
pub(super) const CMD_EXIT: usize = 1005;

pub(super) fn build_notify_icon(hwnd: HWND, hinstance: HINSTANCE) -> NOTIFYICONDATAW {
    // SAFETY: Zero-initializing `NOTIFYICONDATAW` sets all unused union/padding fields cleanly.
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_ID;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = load_app_icon(hinstance);

    let tip = to_wide("BitLumen");
    let copy_len = tip.len().min(nid.szTip.len());
    nid.szTip[..copy_len].copy_from_slice(&tip[..copy_len]);
    nid
}

pub(super) fn show_context_menu(hwnd: HWND) {
    // SAFETY: Creates a temporary Win32 popup menu destroyed at the end of this function.
    let menu = unsafe { CreatePopupMenu() };
    if menu.is_null() {
        return;
    }

    let autostart_flag = if is_autostart_enabled() {
        MF_CHECKED
    } else {
        MF_UNCHECKED
    };

    let open_label = to_wide("Open Control Panel");
    let copy_label = to_wide("Copy Server Address");
    let auto_label = to_wide("Start with Windows");
    let data_label = to_wide("Open Data Folder");
    let exit_label = to_wide("Exit");

    // SAFETY: All label pointers are NUL-terminated UTF-16 buffers alive for this call.
    unsafe {
        AppendMenuW(menu, MF_STRING, CMD_OPEN_PANEL, open_label.as_ptr());
        AppendMenuW(menu, MF_STRING, CMD_COPY_ADDRESS, copy_label.as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(
            menu,
            MF_STRING | autostart_flag,
            CMD_TOGGLE_AUTOSTART,
            auto_label.as_ptr(),
        );
        AppendMenuW(menu, MF_STRING, CMD_OPEN_DATA_DIR, data_label.as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(menu, MF_STRING, CMD_EXIT, exit_label.as_ptr());
    }

    let mut pt = POINT { x: 0, y: 0 };
    // SAFETY: `pt` is a valid out-pointer; `SetForegroundWindow` ensures menu dismissal on blur.
    unsafe {
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        TrackPopupMenu(
            menu,
            TPM_BOTTOMALIGN | TPM_LEFTALIGN | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            0,
            hwnd,
            null(),
        );
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
    }
}

pub(super) fn run_message_loop() {
    // SAFETY: `MSG` is a POD Win32 struct initialized before `GetMessageW` writes to it.
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    // SAFETY: Standard Win32 message pump for this thread's hidden window.
    while unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } > 0 {
        // SAFETY: Translates and dispatches `msg` to `wnd_proc`.
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
