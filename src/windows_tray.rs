mod menu;
mod win32;

use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::{mpsc, Arc, OnceLock, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tokio::sync::oneshot;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::UI::Shell::{Shell_NotifyIconW, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindowLongPtrW, PostQuitMessage,
    RegisterClassExW, RegisterWindowMessageW, SetWindowLongPtrW, GWLP_USERDATA, WM_COMMAND,
    WM_DESTROY, WM_ENDSESSION, WM_LBUTTONDBLCLK, WM_QUERYENDSESSION, WM_RBUTTONUP, WNDCLASSEXW,
    WS_POPUP,
};

use crate::config::AppConfig;
use crate::startup::start_server;
use crate::ServerError;

use self::menu::{
    build_notify_icon, run_message_loop, show_context_menu, CMD_COPY_ADDRESS, CMD_EXIT,
    CMD_OPEN_DATA_DIR, CMD_OPEN_PANEL, CMD_TOGGLE_AUTOSTART, WM_TRAY,
};
pub use self::win32::attach_parent_console;
use self::win32::{
    acquire_singleton, copy_text_to_clipboard, current_hinstance, is_autostart_enabled,
    open_shell_target, set_autostart_enabled, show_error_box, to_wide, InstanceLock,
};
pub(crate) use self::win32::{host_ram_mb, host_system_memory_mb};

const WM_CONTEXTMENU_ALT: u32 = 0x007B;
/// How long Exit waits for the server (engine drain + stop) after the window is gone.
const SERVER_JOIN_TIMEOUT: Duration = Duration::from_secs(15);

struct StartedServer {
    port: u16,
    /// The server's live candidate URLs: a certificate issued after start shows up here.
    candidate_urls: Arc<RwLock<Vec<String>>>,
}

struct TrayState {
    server: StartedServer,
    data_dir: PathBuf,
    shutdown_tx: Option<oneshot::Sender<()>>,
    server_thread: Option<JoinHandle<()>>,
    nid: NOTIFYICONDATAW,
}

impl TrayState {
    fn control_panel_url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.server.port)
    }

    fn shareable_address(&self) -> String {
        let urls = self
            .server
            .candidate_urls
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();
        let find = |scheme: &str| urls.iter().find(|u| u.starts_with(scheme)).cloned();
        find("https://")
            .or_else(|| find("http://"))
            .unwrap_or_else(|| self.control_panel_url())
    }

    /// Asks the server to stop without waiting, so the UI thread stays responsive.
    fn request_stop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }

    /// Waits up to `timeout` for the server thread; a thread still running then ends with
    /// the process.
    fn join_server(&mut self, timeout: Duration) {
        let Some(handle) = self.server_thread.take() else {
            return;
        };
        let deadline = Instant::now() + timeout;
        while !handle.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        if handle.is_finished() {
            let _ = handle.join();
        }
    }
}

fn spawn_server_thread(
    cfg: AppConfig,
) -> Result<(StartedServer, oneshot::Sender<()>, JoinHandle<()>), String> {
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<StartedServer, String>>(1);
    let (stop_tx, stop_rx) = oneshot::channel::<()>();

    let handle = std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(err) => {
                let _ = ready_tx.send(Err(format!("runtime init failed: {err}")));
                return;
            }
        };

        rt.block_on(async move {
            let running = match start_server(&cfg).await {
                Ok(srv) => srv,
                Err(err) => {
                    let _ = ready_tx.send(Err(err.0));
                    return;
                }
            };
            let info = StartedServer {
                port: running.port,
                candidate_urls: running.state.candidate_urls.clone(),
            };
            let _ = ready_tx.send(Ok(info));
            let _ = stop_rx.await;
            running.shutdown().await;
        });
    });

    match ready_rx.recv() {
        Ok(Ok(info)) => Ok((info, stop_tx, handle)),
        Ok(Err(msg)) => {
            let _ = handle.join();
            Err(msg)
        }
        Err(_) => {
            let _ = handle.join();
            Err("server thread exited unexpectedly".to_string())
        }
    }
}

fn handle_command(hwnd: HWND, cmd_id: usize, state: &mut TrayState) {
    match cmd_id {
        CMD_OPEN_PANEL => open_shell_target(&state.control_panel_url()),
        CMD_COPY_ADDRESS => {
            let addr = state.shareable_address();
            let _ = copy_text_to_clipboard(hwnd, &addr);
        }
        CMD_TOGGLE_AUTOSTART => {
            if let Ok(exe_path) = std::env::current_exe() {
                let next = !is_autostart_enabled();
                let _ = set_autostart_enabled(next, &exe_path);
            }
        }
        CMD_OPEN_DATA_DIR => {
            let dir = state.data_dir.to_string_lossy().into_owned();
            open_shell_target(&dir);
        }
        CMD_EXIT => {
            // SAFETY: Removes the tray icon first, so Exit looks immediate.
            unsafe { Shell_NotifyIconW(NIM_DELETE, &state.nid) };
            // The join runs after the message loop, off this window procedure.
            state.request_stop();
            // SAFETY: Destroys hidden message window and exits the Win32 message loop.
            unsafe {
                DestroyWindow(hwnd);
                PostQuitMessage(0);
            }
        }
        _ => {}
    }
}

fn taskbar_created_msg() -> u32 {
    static MSG_ID: OnceLock<u32> = OnceLock::new();
    *MSG_ID.get_or_init(|| {
        let name = to_wide("TaskbarCreated");
        // SAFETY: `name` is a NUL-terminated UTF-16 string alive for this call.
        unsafe { RegisterWindowMessageW(name.as_ptr()) }
    })
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: `GWLP_USERDATA` stores `*mut TrayState` set immediately after window creation.
    let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut TrayState;

    let taskbar_msg = taskbar_created_msg();
    if taskbar_msg != 0 && msg == taskbar_msg {
        // SAFETY: `state_ptr` is valid while the message loop runs on this thread.
        if let Some(state) = unsafe { state_ptr.as_ref() } {
            // SAFETY: Re-adds the tray icon when Explorer restarts and broadcasts `TaskbarCreated`.
            unsafe { Shell_NotifyIconW(NIM_ADD, &state.nid) };
        }
        return 0;
    }

    match msg {
        WM_TRAY => {
            let event = (lparam as u32) & 0xffff;
            if event == WM_LBUTTONDBLCLK {
                // SAFETY: `state_ptr` is valid while the message loop runs on this thread.
                if let Some(state) = unsafe { state_ptr.as_ref() } {
                    open_shell_target(&state.control_panel_url());
                }
            } else if event == WM_RBUTTONUP || event == WM_CONTEXTMENU_ALT {
                show_context_menu(hwnd);
            }
            0
        }
        WM_COMMAND => {
            let cmd_id = wparam & 0xffff;
            // SAFETY: `state_ptr` is valid while the message loop runs on this same thread.
            if let Some(state) = unsafe { state_ptr.as_mut() } {
                handle_command(hwnd, cmd_id, state);
            }
            0
        }
        WM_QUERYENDSESSION => 1,
        WM_ENDSESSION => {
            if wparam != 0 {
                // SAFETY: `state_ptr` is valid while the message loop runs on this same thread.
                if let Some(state) = unsafe { state_ptr.as_mut() } {
                    // SAFETY: Removes the tray icon cleanly before Windows terminates the session.
                    unsafe { Shell_NotifyIconW(NIM_DELETE, &state.nid) };
                    state.request_stop();
                    state.join_server(SERVER_JOIN_TIMEOUT);
                }
                // SAFETY: Destroys our hidden window so `WM_DESTROY` exits the message loop.
                unsafe { DestroyWindow(hwnd) };
            }
            0
        }
        WM_DESTROY => {
            // SAFETY: Clears user data pointer and posts quit if not already posted.
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                PostQuitMessage(0);
            }
            0
        }
        _ => {
            // SAFETY: Default Win32 message processing for unhandled messages.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

pub fn run(cfg: AppConfig) -> Result<(), ServerError> {
    let _singleton = match acquire_singleton() {
        InstanceLock::Acquired(guard) => guard,
        InstanceLock::AlreadyRunning => {
            open_shell_target(&format!("http://127.0.0.1:{}/", cfg.port));
            return Ok(());
        }
    };

    let configured_port = cfg.port;
    let data_dir = cfg.data_dir.clone();
    let (server, shutdown_tx, server_thread) = match spawn_server_thread(cfg) {
        Ok(res) => res,
        Err(err) => {
            show_error_box(
                "BitLumen",
                &format!("BitLumen failed to start on port {configured_port}:\n{err}"),
            );
            return Err(ServerError(err));
        }
    };

    let hinstance = current_hinstance();
    let class_name = to_wide("BitLumenTrayWindow");
    let wnd_class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        lpfnWndProc: Some(wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: null_mut(),
        hCursor: null_mut(),
        hbrBackground: null_mut(),
        lpszMenuName: null(),
        lpszClassName: class_name.as_ptr(),
        hIconSm: null_mut(),
    };
    // SAFETY: `wnd_class` has valid `cbSize` and NUL-terminated `lpszClassName`.
    unsafe { RegisterClassExW(&wnd_class) };

    let win_title = to_wide("BitLumen");
    // SAFETY: Creates a hidden top-level popup window so it receives `TaskbarCreated` and session-end broadcasts.
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            win_title.as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            hinstance,
            null(),
        )
    };
    if hwnd.is_null() {
        let mut fallback = TrayState {
            server,
            data_dir,
            shutdown_tx: Some(shutdown_tx),
            server_thread: Some(server_thread),
            // SAFETY: Zeroed placeholder; never passed to `Shell_NotifyIconW`.
            nid: unsafe { std::mem::zeroed() },
        };
        fallback.request_stop();
        fallback.join_server(SERVER_JOIN_TIMEOUT);
        return Err(ServerError("CreateWindowExW failed".to_string()));
    }

    let mut state = Box::new(TrayState {
        server,
        data_dir,
        shutdown_tx: Some(shutdown_tx),
        server_thread: Some(server_thread),
        nid: build_notify_icon(hwnd, hinstance),
    });

    // SAFETY: `state` lives on the heap for the entire duration of `run_message_loop`.
    unsafe {
        SetWindowLongPtrW(
            hwnd,
            GWLP_USERDATA,
            (&mut *state as *mut TrayState) as isize,
        );
        Shell_NotifyIconW(NIM_ADD, &state.nid);
    }

    run_message_loop();

    // SAFETY: Ensures tray icon is removed if the loop exits without `CMD_EXIT`.
    unsafe { Shell_NotifyIconW(NIM_DELETE, &state.nid) };
    state.request_stop();
    state.join_server(SERVER_JOIN_TIMEOUT);
    Ok(())
}
