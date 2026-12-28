use std::ffi::c_void;
use std::path::Path;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, GlobalFree, ERROR_ALREADY_EXISTS, ERROR_SUCCESS, HANDLE, HGLOBAL,
    HINSTANCE, HWND,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_SZ,
};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    LoadIconW, LoadImageW, MessageBoxW, IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTSIZE, MB_ICONERROR,
    MB_OK, SW_SHOWNORMAL,
};

const CF_UNICODETEXT: u32 = 13;
const RUN_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN_VALUE_NAME: &str = "BitLumen";
const SINGLETON_MUTEX: &str = "Local\\BitLumenServerSingleton";

extern "system" {
    fn GetModuleHandleW(lp_module_name: *const u16) -> HINSTANCE;
    fn CreateMutexW(
        lp_mutex_attributes: *const c_void,
        b_initial_owner: i32,
        lp_name: *const u16,
    ) -> HANDLE;
}

pub(crate) struct SingletonGuard(HANDLE);

impl Drop for SingletonGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is a valid mutex handle returned by `CreateMutexW`.
            unsafe { CloseHandle(self.0) };
        }
    }
}

pub(crate) enum InstanceLock {
    Acquired(SingletonGuard),
    AlreadyRunning,
}

pub(crate) fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub(crate) fn current_hinstance() -> HINSTANCE {
    // SAFETY: Passing null returns the module handle for the current executable.
    unsafe { GetModuleHandleW(null()) }
}

pub(crate) fn acquire_singleton() -> InstanceLock {
    let name = to_wide(SINGLETON_MUTEX);
    // SAFETY: `name` is a valid NUL-terminated UTF-16 string.
    let handle = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
    if handle.is_null() {
        return InstanceLock::Acquired(SingletonGuard(null_mut()));
    }
    // SAFETY: `GetLastError` reads the calling thread's last-error code.
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        // SAFETY: `handle` is valid and owned here; close before exiting.
        unsafe { CloseHandle(handle) };
        return InstanceLock::AlreadyRunning;
    }
    InstanceLock::Acquired(SingletonGuard(handle))
}

pub(crate) fn open_shell_target(target: &str) {
    let verb = to_wide("open");
    let file = to_wide(target);
    // SAFETY: `verb` and `file` are NUL-terminated UTF-16 strings.
    unsafe {
        ShellExecuteW(
            null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        );
    }
}

pub(crate) fn show_error_box(title: &str, message: &str) {
    let w_title = to_wide(title);
    let w_msg = to_wide(message);
    // SAFETY: `w_title` and `w_msg` are valid NUL-terminated UTF-16 strings.
    unsafe {
        MessageBoxW(
            null_mut(),
            w_msg.as_ptr(),
            w_title.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

pub(crate) fn load_app_icon(hinstance: HINSTANCE) -> *mut c_void {
    // An integer resource ID, not an address: `dangling()` would give the alignment (2), a different ID.
    let res_id = std::ptr::without_provenance::<u16>(1);
    // SAFETY: `res_id` is an integer resource ID (`MAKEINTRESOURCEW(1)`) in `hinstance`.
    let icon = unsafe { LoadImageW(hinstance, res_id, IMAGE_ICON, 0, 0, LR_DEFAULTSIZE) };
    if !icon.is_null() {
        return icon;
    }
    // SAFETY: Fallback to standard system application icon.
    unsafe { LoadIconW(null_mut(), IDI_APPLICATION) }
}

pub(crate) fn copy_text_to_clipboard(hwnd: HWND, text: &str) -> bool {
    let wide = to_wide(text);
    let byte_len = wide.len() * size_of::<u16>();
    // SAFETY: Allocates moveable global memory for Win32 clipboard transfer.
    let hmem: HGLOBAL = unsafe { GlobalAlloc(GMEM_MOVEABLE, byte_len) };
    if hmem.is_null() {
        return false;
    }
    // SAFETY: `hmem` is valid; lock to copy UTF-16 buffer then unlock before ownership transfer.
    let ptr = unsafe { GlobalLock(hmem) }.cast::<u16>();
    if ptr.is_null() {
        // SAFETY: Free unowned `hmem` on lock failure.
        unsafe { GlobalFree(hmem) };
        return false;
    }
    // SAFETY: `ptr` points to `byte_len` bytes, matching `wide.len()` `u16` elements.
    unsafe {
        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
        GlobalUnlock(hmem);
    }

    // SAFETY: Standard Win32 clipboard open -> empty -> set -> close sequence.
    if unsafe { OpenClipboard(hwnd) } == 0 {
        // SAFETY: `SetClipboardData` was not called, so we still own `hmem`.
        unsafe { GlobalFree(hmem) };
        return false;
    }
    // SAFETY: Clipboard is open on this thread.
    unsafe { EmptyClipboard() };
    // SAFETY: On success, the system owns `hmem`; on failure, free it ourselves.
    let ok = unsafe { !SetClipboardData(CF_UNICODETEXT, hmem).is_null() };
    if !ok {
        // SAFETY: `SetClipboardData` failed, so ownership remains with caller.
        unsafe { GlobalFree(hmem) };
    }
    // SAFETY: Balance `OpenClipboard`.
    unsafe { CloseClipboard() };
    ok
}

fn open_run_key(sam: u32) -> Option<HKEY> {
    let subkey = to_wide(RUN_SUBKEY);
    let mut hkey: HKEY = null_mut();
    // SAFETY: `subkey` is NUL-terminated UTF-16 and `hkey` receives the opened handle.
    let status = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, sam, &mut hkey) };
    if status == ERROR_SUCCESS {
        Some(hkey)
    } else {
        None
    }
}

pub(crate) fn is_autostart_enabled() -> bool {
    let Some(hkey) = open_run_key(KEY_READ) else {
        return false;
    };
    let val_name = to_wide(RUN_VALUE_NAME);
    let mut size: u32 = 0;
    // SAFETY: Querying existence and byte length with null data pointer.
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            val_name.as_ptr(),
            null_mut(),
            null_mut(),
            null_mut(),
            &mut size,
        )
    };
    // SAFETY: `hkey` was opened by `RegOpenKeyExW`.
    unsafe { RegCloseKey(hkey) };
    status == ERROR_SUCCESS && size > 0
}

pub(crate) fn set_autostart_enabled(enable: bool, exe_path: &Path) -> bool {
    let Some(hkey) = open_run_key(KEY_WRITE) else {
        return false;
    };
    let val_name = to_wide(RUN_VALUE_NAME);
    let ok = if enable {
        let quoted = format!("\"{}\"", exe_path.display());
        let wide = to_wide(&quoted);
        let byte_len = (wide.len() * size_of::<u16>()) as u32;
        // SAFETY: `wide` is NUL-terminated UTF-16 with exact byte length `byte_len`.
        let status = unsafe {
            RegSetValueExW(
                hkey,
                val_name.as_ptr(),
                0,
                REG_SZ,
                wide.as_ptr().cast::<u8>(),
                byte_len,
            )
        };
        status == ERROR_SUCCESS
    } else {
        // SAFETY: Deletes `"BitLumen"` from `HKCU\...\Run` if present.
        let status = unsafe { RegDeleteValueW(hkey, val_name.as_ptr()) };
        status == ERROR_SUCCESS
    };
    // SAFETY: `hkey` was opened by `RegOpenKeyExW`.
    unsafe { RegCloseKey(hkey) };
    ok
}

pub(crate) fn host_system_memory_mb() -> Option<(u64, u64)> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: `MEMORYSTATUSEX` is plain integers; all-zero is a valid value.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: `status` is properly initialized with `dwLength` set to its size.
    if unsafe { GlobalMemoryStatusEx(&mut status) } != 0 && status.ullTotalPhys > 0 {
        let total_mb = status.ullTotalPhys >> 20;
        let avail_mb = (status.ullAvailPhys >> 20).min(total_mb);
        return (total_mb > 0).then_some((total_mb, avail_mb));
    }
    None
}

pub fn attach_parent_console() {
    use windows_sys::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
    // SAFETY: attaching to the parent console has no preconditions; failing simply leaves stdout detached.
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

pub(crate) fn host_ram_mb() -> Option<u64> {
    host_system_memory_mb().map(|(total, _)| total)
}
