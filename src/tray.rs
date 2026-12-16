//! Native Windows system tray icon (`Shell_NotifyIconW`) with Show / Quit menu
//! and console X-button close-to-tray handoff.

use std::cell::RefCell;
use std::os::windows::process::CommandExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, mpsc};
use std::thread::{self, JoinHandle};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AllocConsole, AttachConsole, CTRL_CLOSE_EVENT, GetConsoleWindow,
    SetConsoleCtrlHandler,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, LoadIconW, MF_STRING, MSG, PostMessageW,
    PostQuitMessage, RegisterClassW, SW_HIDE, SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WM_APP,
    WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_RBUTTONUP, WNDCLASSW,
};
use windows::core::{BOOL, PCWSTR, w};

const TRAY_CLASS: PCWSTR = w!("VigilTrayWindow");
const WM_TRAY_ICON: u32 = WM_APP + 1;
const WM_TRAY_UPDATE_TIP: u32 = WM_APP + 2;
const TRAY_UID: u32 = 1;
const MENU_SHOW: usize = 1001;
const MENU_QUIT: usize = 1002;

const DETACHED_PROCESS: u32 = 0x0000_0008;
const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static EXPLICIT_QUIT: AtomicBool = AtomicBool::new(false);
static HANDED_OFF: AtomicBool = AtomicBool::new(false);
static RELAUNCH_ARGS: OnceLock<Vec<String>> = OnceLock::new();

pub fn attach_parent_console() {
    // SAFETY: The special process ID requests the parent process's console.
    let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}

pub fn allocate_console() {
    // SAFETY: AllocConsole only affects the calling process.
    let _ = unsafe { AllocConsole() };
}

/// Opts the Vigil process out of Windows 11 EcoQoS / background power throttling
/// and timer-resolution throttling so watchers never stall when hidden in the tray.
pub fn disable_background_power_throttling() {
    use windows::Win32::System::Threading::{
        GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetProcessInformation,
    };

    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
            | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        StateMask: 0,
    };
    // SAFETY: `GetCurrentProcess` returns the current process pseudo-handle and `state`
    // is a valid `PROCESS_POWER_THROTTLING_STATE` with matching byte size.
    unsafe {
        let _ = SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            std::ptr::from_ref(&state).cast(),
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayAction {
    Show,
    Quit,
}

struct TrayThreadState {
    tx: mpsc::Sender<TrayAction>,
    wake_target: Option<(isize, u32)>,
    nid: RefCell<NOTIFYICONDATAW>,
    pending_tip: RefCell<Option<String>>,
}

impl TrayThreadState {
    fn emit(&self, action: TrayAction) {
        let _ = self.tx.send(action);
        if let Some((target_hwnd, wake_msg)) = self.wake_target
            && target_hwnd != 0
            && wake_msg != 0
        {
            let hwnd = HWND(target_hwnd as *mut std::ffi::c_void);
            // SAFETY: Posting the caller-registered custom wake message to its window.
            unsafe {
                let _ = PostMessageW(Some(hwnd), wake_msg, WPARAM(0), LPARAM(0));
            }
        }
    }
}

thread_local! {
    static TRAY_STATE: RefCell<Option<TrayThreadState>> = const { RefCell::new(None) };
}

/// Marks that the user explicitly chose Quit (so `CTRL_CLOSE_EVENT` will not respawn in tray).
pub fn mark_explicit_quit() {
    EXPLICIT_QUIT.store(true, Ordering::SeqCst);
}

/// Registers a Windows console control handler so clicking the window's X button
/// seamlessly hands off Vigil to a detached `--tray` background instance instead of quitting.
pub fn install_close_to_tray_handler(extra_watch_args: Vec<String>) {
    let _ = RELAUNCH_ARGS.set(extra_watch_args);
    // SAFETY: Standard Win32 console control handler registration.
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), true);
    }
}

unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> BOOL {
    if ctrl_type == CTRL_CLOSE_EVENT
        && crate::config::current_options().close_to_tray
        && !EXPLICIT_QUIT.load(Ordering::SeqCst)
        && !HANDED_OFF.swap(true, Ordering::SeqCst)
    {
        let _ = spawn_detached_tray(RELAUNCH_ARGS.get().map(Vec::as_slice).unwrap_or(&[]));
    }
    BOOL(0)
}

/// Spawns a detached, windowless `vigil.exe watch --tray` instance.
pub fn spawn_detached_tray(extra_watch_args: &[String]) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|err| format!("current_exe: {err}"))?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("watch").arg("--tray").args(extra_watch_args);
    cmd.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
    cmd.spawn()
        .map_err(|err| format!("failed to launch background tray instance: {err}"))?;
    Ok(())
}

/// Spawns a fresh visible console window running `vigil.exe watch` (used when restoring
/// from a headless `--tray` instance that has no attached console).
pub fn spawn_visible_console(extra_watch_args: &[String]) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|err| format!("current_exe: {err}"))?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("watch").args(extra_watch_args);
    cmd.creation_flags(CREATE_NEW_CONSOLE);
    cmd.spawn()
        .map_err(|err| format!("failed to open Vigil console window: {err}"))?;
    Ok(())
}

/// Returns true if this process currently has an attached console window.
pub fn has_console() -> bool {
    // SAFETY: `GetConsoleWindow` returns the attached console HWND or null.
    let hwnd = unsafe { GetConsoleWindow() };
    !hwnd.0.is_null()
}

/// Handle to a running Windows system tray icon thread.
pub struct TrayIcon {
    hwnd: isize,
    rx: mpsc::Receiver<TrayAction>,
    tip_tx: mpsc::Sender<String>,
    thread: Option<JoinHandle<()>>,
}

impl TrayIcon {
    pub fn start(initial_tip: &str) -> Result<Self, String> {
        Self::start_with_wake(initial_tip, None, 0)
    }

    pub fn start_with_wake(
        initial_tip: &str,
        wake_hwnd: Option<isize>,
        wake_msg: u32,
    ) -> Result<Self, String> {
        let (action_tx, action_rx) = mpsc::channel();
        let (tip_tx, tip_rx) = mpsc::channel::<String>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<isize, String>>();
        let tip = initial_tip.to_owned();
        let wake_target = wake_hwnd.map(|h| (h, wake_msg));

        let thread = thread::Builder::new()
            .name("vigil-tray".into())
            .spawn(move || {
                run_tray_thread(&tip, action_tx, wake_target, tip_rx, ready_tx);
            })
            .map_err(|err| format!("could not spawn tray thread: {err}"))?;

        let hwnd = ready_rx
            .recv()
            .map_err(|_| "tray thread exited before initializing".to_owned())??;

        Ok(Self {
            hwnd,
            rx: action_rx,
            tip_tx,
            thread: Some(thread),
        })
    }

    pub fn set_tooltip(&self, tip: String) {
        let _ = self.tip_tx.send(tip);
        if self.hwnd != 0 {
            let hwnd = HWND(self.hwnd as *mut std::ffi::c_void);
            // SAFETY: Posting our custom app message to the tray window we created.
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_TRAY_UPDATE_TIP, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn try_recv(&self) -> Option<TrayAction> {
        self.rx.try_recv().ok()
    }

    pub fn drain_actions(&self) -> Vec<TrayAction> {
        let mut out = Vec::new();
        while let Ok(action) = self.rx.try_recv() {
            out.push(action);
        }
        out
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        if self.hwnd != 0 {
            let hwnd = HWND(self.hwnd as *mut std::ffi::c_void);
            // SAFETY: Requesting the tray window to close cleanly on its owning thread.
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Hides the attached console window (when running in a standalone console).
pub fn hide_console() {
    // SAFETY: `GetConsoleWindow` returns the console HWND or null if none.
    let hwnd = unsafe { GetConsoleWindow() };
    if !hwnd.0.is_null() {
        // SAFETY: `hwnd` is non-null.
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

/// Restores and focuses the attached console window.
pub fn show_console() {
    // SAFETY: `GetConsoleWindow` returns the console HWND or null if none.
    let hwnd = unsafe { GetConsoleWindow() };
    if !hwnd.0.is_null() {
        // SAFETY: `hwnd` is non-null.
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

fn run_tray_thread(
    initial_tip: &str,
    action_tx: mpsc::Sender<TrayAction>,
    wake_target: Option<(isize, u32)>,
    tip_rx: mpsc::Receiver<String>,
    ready_tx: mpsc::Sender<Result<isize, String>>,
) {
    // SAFETY: `GetModuleHandleW(None)` returns the current executable's HINSTANCE.
    let hinstance = match unsafe { GetModuleHandleW(None) } {
        Ok(h) => h,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("GetModuleHandleW failed: {err}")));
            return;
        }
    };

    let wc = WNDCLASSW {
        lpfnWndProc: Some(tray_wnd_proc),
        hInstance: hinstance.into(),
        lpszClassName: TRAY_CLASS,
        ..Default::default()
    };
    // SAFETY: `wc` is valid for `RegisterClassW`.
    unsafe { RegisterClassW(&wc) };

    // SAFETY: Hidden message-only top-level window for receiving tray icon callbacks.
    let hwnd = match unsafe {
        CreateWindowExW(
            Default::default(),
            TRAY_CLASS,
            w!("Vigil Tray"),
            Default::default(),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance.into()),
            None,
        )
    } {
        Ok(h) => h,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("CreateWindowExW failed: {err}")));
            return;
        }
    };

    // SAFETY: Resource ID 1 (`MAKEINTRESOURCEW(1)`) is the icon embedded by build.rs.
    let icon = unsafe {
        LoadIconW(
            Some(hinstance.into()),
            windows::core::PCWSTR(std::ptr::without_provenance(1)),
        )
    }
    .unwrap_or_default();

    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_UID,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY_ICON,
        hIcon: icon,
        ..Default::default()
    };
    write_tip(&mut nid.szTip, initial_tip);

    // SAFETY: `nid` is fully initialized with a valid `hWnd` and `cbSize`.
    let added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) }.as_bool();
    if !added {
        // SAFETY: Clean up the window if tray registration failed.
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        let _ = ready_tx.send(Err("Shell_NotifyIconW(NIM_ADD) failed".to_owned()));
        return;
    }

    TRAY_STATE.with(|slot| {
        *slot.borrow_mut() = Some(TrayThreadState {
            tx: action_tx,
            wake_target,
            nid: RefCell::new(nid),
            pending_tip: RefCell::new(None),
        });
    });

    let _ = ready_tx.send(Ok(hwnd.0 as isize));

    let mut msg = MSG::default();
    // SAFETY: Standard Win32 message loop for the tray thread.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.message == WM_TRAY_UPDATE_TIP {
                let mut latest = None;
                while let Ok(t) = tip_rx.try_recv() {
                    latest = Some(t);
                }
                if let Some(tip) = latest {
                    TRAY_STATE.with(|slot| {
                        if let Some(st) = slot.borrow().as_ref() {
                            *st.pending_tip.borrow_mut() = Some(tip);
                        }
                    });
                }
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    TRAY_STATE.with(|slot| {
        if let Some(st) = slot.borrow_mut().take() {
            let nid = *st.nid.borrow();
            // SAFETY: Removing the tray icon before the thread exits.
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            }
        }
    });
}

fn write_tip(dst: &mut [u16], text: &str) {
    dst.fill(0);
    let max_units = dst.len().saturating_sub(1);
    for (i, unit) in text.encode_utf16().take(max_units).enumerate() {
        dst[i] = unit;
    }
}

fn show_context_menu(hwnd: HWND) {
    // SAFETY: Standard Win32 popup menu creation and tracking on the tray thread.
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        let _ = AppendMenuW(menu, MF_STRING, MENU_SHOW, w!("Show Vigil"));
        let _ = AppendMenuW(menu, MF_STRING, MENU_QUIT, w!("Quit"));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            None,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TRAY_ICON => {
            let event = (lparam.0 & 0xFFFF) as u32;
            match event {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                    TRAY_STATE.with(|slot| {
                        if let Some(st) = slot.borrow().as_ref() {
                            st.emit(TrayAction::Show);
                        }
                    });
                }
                WM_RBUTTONUP => {
                    show_context_menu(hwnd);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_TRAY_UPDATE_TIP => {
            TRAY_STATE.with(|slot| {
                if let Some(st) = slot.borrow().as_ref()
                    && let Some(tip) = st.pending_tip.borrow_mut().take()
                {
                    let mut nid = st.nid.borrow_mut();
                    write_tip(&mut nid.szTip, &tip);
                    // SAFETY: Updating the tooltip of our registered tray icon.
                    unsafe {
                        let _ = Shell_NotifyIconW(NIM_MODIFY, &*nid);
                    }
                }
            });
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd = wparam.0 & 0xFFFF;
            TRAY_STATE.with(|slot| {
                if let Some(st) = slot.borrow().as_ref() {
                    if cmd == MENU_SHOW {
                        st.emit(TrayAction::Show);
                    } else if cmd == MENU_QUIT {
                        st.emit(TrayAction::Quit);
                    }
                }
            });
            LRESULT(0)
        }
        WM_CLOSE => {
            // SAFETY: Destroying our tray window on close request.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: Ends the tray thread message loop.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: Standard default window procedure forwarding.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
