//! Native Windows Desktop GUI for Vigil powered by WebView2.

mod console;
mod drops;
pub use console::run_console;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tracing::error;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_COLOR, CreateCoreWebView2EnvironmentWithOptions, ICoreWebView2,
    ICoreWebView2Controller, ICoreWebView2Controller2, ICoreWebView2Environment,
};
use webview2_com::{
    CoTaskMemPWSTR, CoTaskMemRef, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, WebMessageReceivedEventHandler,
};
use windows::Win32::Foundation::{
    COLORREF, CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, LRESULT,
    POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    CreateSolidBrush, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, GetSystemMetricsForDpi,
    SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW,
    GetClientRect, GetMessageW, HTCAPTION, IDC_ARROW, IsIconic, IsZoomed, KillTimer, LoadCursorW,
    LoadIconW, MINMAXINFO, MSG, NCCALCSIZE_PARAMS, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND,
    PostMessageW, PostQuitMessage, RegisterClassW, SM_CXPADDEDBORDER, SM_CXSIZEFRAME,
    SM_CYSIZEFRAME, SW_HIDE, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOW, SWP_FRAMECHANGED,
    SWP_NOZORDER, SendMessageW, SetForegroundWindow, SetTimer, SetWindowPos, ShowWindow,
    TranslateMessage, WM_APP, WM_CLOSE, WM_DESTROY, WM_DPICHANGED, WM_GETMINMAXINFO, WM_NCCALCSIZE,
    WM_NCLBUTTONDOWN, WM_POWERBROADCAST, WM_SIZE, WM_TIMER, WNDCLASSW, WS_MAXIMIZEBOX,
    WS_MINIMIZEBOX, WS_SYSMENU, WS_THICKFRAME,
};
use windows::core::{BOOL, HSTRING, PCWSTR, w};
use windows_core::Interface as WvInterface;

use crate::auth;
use crate::auth::webview as auth_webview;
use crate::config::{self, VigilOptions};
use crate::platform::Platform;
use crate::storage::Storage;
use crate::tray::{self, TrayAction, TrayIcon};
use crate::ui::{AppState, WatchOptions};
use crate::watchers::WatcherManager;

const MAIN_CLASS: PCWSTR = w!("VigilMainWindow");
const SINGLE_INSTANCE_MUTEX: PCWSTR = w!("Local\\VigilDesktopGuiSingleInstance");
const WM_SHOW_MAIN: u32 = WM_APP + 10;
const WM_TRAY_ACTION: u32 = WM_APP + 11;
const TICK_TIMER_ID: usize = 1;
const TICK_INTERVAL_MS: u32 = 250;
const STATE_PUSH_INTERVAL: Duration = Duration::from_secs(1);
const POWER_RESUME_DEBOUNCE: Duration = Duration::from_secs(5);

const WINDOW_WIDTH_DIP: i32 = 1120;
const WINDOW_HEIGHT_DIP: i32 = 740;
const MIN_WIDTH_DIP: i32 = 560;
const MIN_HEIGHT_DIP: i32 = 370;

fn minimum_track_size(dpi: i32) -> POINT {
    POINT {
        x: (MIN_WIDTH_DIP * dpi + 95) / 96,
        y: (MIN_HEIGHT_DIP * dpi + 95) / 96,
    }
}

const INDEX_HTML: &str = include_str!("index.html");
const VIGIL_ICON: &[u8] = include_bytes!("../../Vigil.ico");

struct SingleInstanceGuard(HANDLE);

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is a valid mutex handle owned by this guard.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Ensures only one desktop GUI instance runs at a time so multiple Vigil processes
/// do not compete over Twitch/Kick sessions or the shared WebView2 profile.
/// If another instance is already running, wakes its window and returns `None`.
fn acquire_gui_single_instance() -> Option<SingleInstanceGuard> {
    // SAFETY: Standard named mutex creation in the local user session namespace.
    let Ok(handle) = (unsafe { CreateMutexW(None, false, SINGLE_INSTANCE_MUTEX) }) else {
        return Some(SingleInstanceGuard(HANDLE::default()));
    };
    // SAFETY: `GetLastError` immediately follows `CreateMutexW` on this thread.
    let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if already_exists {
        // SAFETY: `MAIN_CLASS` is a valid null-terminated UTF-16 class name.
        if let Ok(existing) = unsafe { FindWindowW(MAIN_CLASS, None) }
            && !existing.0.is_null()
        {
            // SAFETY: Posting our custom show message to the existing Vigil GUI window.
            unsafe {
                let _ = PostMessageW(Some(existing), WM_SHOW_MAIN, WPARAM(0), LPARAM(0));
            }
        }
        // SAFETY: Closing the duplicate mutex handle before exiting.
        unsafe {
            let _ = CloseHandle(handle);
        }
        return None;
    }
    Some(SingleInstanceGuard(handle))
}

struct GuiState {
    hwnd: HWND,
    app: RefCell<AppState>,
    watchers: WatcherManager,
    drops: RefCell<drops::Player>,
    inventories: std::collections::HashMap<Platform, RefCell<drops::Inventory>>,
    controller: RefCell<Option<ICoreWebView2Controller>>,
    webview: RefCell<Option<ICoreWebView2>>,
    explicit_quit: Cell<bool>,
    dirty: Cell<bool>,
    last_push: Cell<Instant>,
    last_power_resume: Cell<Option<Instant>>,
}

thread_local! {
    static GUI_STATE: RefCell<Option<Rc<GuiState>>> = const { RefCell::new(None) };
}

/// Launches the native Windows WebView2 desktop GUI and runs the watch loop until exit.
pub fn run_gui(opts: WatchOptions) -> Result<(), String> {
    let Some(_instance_guard) = acquire_gui_single_instance() else {
        return Ok(());
    };

    tray::disable_background_power_throttling();

    // SAFETY: Standard per-monitor DPI awareness setup before any window creation.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    // SAFETY: Standard STA COM initialization for the main UI thread; paired with `CoUninitialize`.
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
    let com_initialized = hr.is_ok();

    crate::watchers::twitch::set_desktop_player_available(true);
    let result = run_gui_inner(opts);
    crate::watchers::twitch::set_desktop_player_available(false);

    GUI_STATE.with(|slot| {
        *slot.borrow_mut() = None;
    });

    if com_initialized {
        // SAFETY: `CoInitializeEx` succeeded on this thread.
        unsafe { CoUninitialize() };
    }

    result
}

fn run_gui_inner(opts: WatchOptions) -> Result<(), String> {
    let storage = Storage::open().ok();
    let mut app = AppState::new(&opts, storage);
    let watchers =
        WatcherManager::spawn().map_err(|err| format!("could not start watchers: {err}"))?;

    for platform in Platform::ALL {
        let order = app
            .slots
            .get(&platform)
            .map(|s| s.channels_order.clone())
            .unwrap_or_default();
        watchers.set_order(platform, order);
    }

    let cfg = config::current_options();
    let start_hidden = opts.start_in_tray || cfg.start_in_tray;

    app.push_log(
        "Vigil started. Edit twitch.txt / kick.txt anytime — auto-reloads live.",
        false,
    );

    // SAFETY: `GetModuleHandleW(None)` returns the current executable's HINSTANCE.
    let hinstance = unsafe { GetModuleHandleW(None) }
        .map_err(|err| format!("GetModuleHandleW failed: {err}"))?;

    // SAFETY: Loading the standard arrow cursor and creating a dark background brush.
    let cursor = unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default();
    // Dark background (#0d0f13 -> BGR 0x00130F0D) prevents white flash before WebView2 paints.
    // SAFETY: `CreateSolidBrush` creates a valid GDI brush handle.
    let bg_brush = unsafe { CreateSolidBrush(COLORREF(0x0013_0F0D)) };

    // SAFETY: Resource ID 1 (`MAKEINTRESOURCEW(1)`) is the icon embedded by build.rs.
    let icon = unsafe {
        LoadIconW(
            Some(hinstance.into()),
            windows::core::PCWSTR(std::ptr::without_provenance(1)),
        )
    }
    .unwrap_or_default();
    let wc = WNDCLASSW {
        hIcon: icon,
        lpfnWndProc: Some(main_wnd_proc),
        hInstance: hinstance.into(),
        hCursor: cursor,
        hbrBackground: bg_brush,
        lpszClassName: MAIN_CLASS,
        ..Default::default()
    };
    // SAFETY: `wc` is valid for the duration of `RegisterClassW`.
    unsafe { RegisterClassW(&wc) };

    let title = HSTRING::from("Vigil — Idle Watcher & Auto-Claim");

    // SAFETY: `MAIN_CLASS` is registered and `title` is a valid null-terminated UTF-16 string.
    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            MAIN_CLASS,
            &title,
            WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX | WS_SYSMENU,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            WINDOW_WIDTH_DIP,
            WINDOW_HEIGHT_DIP,
            None,
            None,
            Some(hinstance.into()),
            None,
        )
    }
    .map_err(|err| format!("CreateWindowExW failed: {err}"))?;

    enable_dark_titlebar(hwnd);
    center_window(hwnd);

    if cfg.tray_enabled || start_hidden {
        if let Ok(icon) =
            TrayIcon::start_with_wake(&app.tray_tooltip(), Some(hwnd.0 as isize), WM_TRAY_ACTION)
        {
            app.tray = Some(icon);
        } else if start_hidden {
            app.push_log(
                "Warning: could not start system tray; showing window instead.",
                false,
            );
        }
    }

    if start_hidden && app.tray.is_some() {
        app.in_tray = true;
    }

    let show_on_start = !app.in_tray;
    if show_on_start {
        // SAFETY: `hwnd` is a valid window handle we just created.
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
        }
    }

    // SAFETY: `hwnd` is valid; starting periodic 250ms timer on this UI thread.
    unsafe {
        SetTimer(Some(hwnd), TICK_TIMER_ID, TICK_INTERVAL_MS, None);
    }

    let state = Rc::new(GuiState {
        hwnd,
        app: RefCell::new(app),
        watchers,
        drops: RefCell::default(),
        inventories: Platform::ALL
            .into_iter()
            .map(|p| (p, RefCell::default()))
            .collect(),
        controller: RefCell::new(None),
        webview: RefCell::new(None),
        explicit_quit: Cell::new(false),
        dirty: Cell::new(true),
        last_push: Cell::new(Instant::now()),
        last_power_resume: Cell::new(None),
    });

    GUI_STATE.with(|slot| {
        *slot.borrow_mut() = Some(Rc::clone(&state));
    });

    if let Err(err) = init_webview2(Rc::clone(&state)) {
        // SAFETY: Clean up the window if WebView2 initialization fails synchronously.
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return Err(err);
    }

    let mut msg = MSG::default();
    // SAFETY: Standard Win32 message loop for the main GUI window on this STA thread.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    tray::mark_explicit_quit();
    {
        let mut app = state.app.borrow_mut();
        for platform in Platform::ALL {
            app.flush_watch_time(platform);
        }
        app.tray = None;
    }

    // Move WatcherManager out? We can't move out of Rc if other refs exist, so drop GUI_STATE first.
    GUI_STATE.with(|slot| {
        *slot.borrow_mut() = None;
    });
    if let Ok(mut owned) = Rc::try_unwrap(state) {
        owned.watchers.shutdown();
    }

    Ok(())
}

fn enable_dark_titlebar(hwnd: HWND) {
    let dark: BOOL = BOOL(1);
    // SAFETY: `DwmSetWindowAttribute` with `DWMWA_USE_IMMERSIVE_DARK_MODE` expects a `BOOL`
    // pointer and its byte size. Failure on older Windows builds is harmlessly ignored.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            std::ptr::from_ref(&dark).cast(),
            std::mem::size_of::<BOOL>() as u32,
        );
    }
}

fn center_window(hwnd: HWND) {
    // SAFETY: `GetDpiForWindow` returns the DPI for `hwnd` (96 if unavailable).
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as i32;
    let w = (WINDOW_WIDTH_DIP * dpi) / 96;
    let h = (WINDOW_HEIGHT_DIP * dpi) / 96;

    let mut target_rect = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    };
    // SAFETY: `MonitorFromWindow` with `MONITOR_DEFAULTTONEAREST` always returns a monitor.
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `mi.cbSize` is initialized to `size_of::<MONITORINFO>()`.
    if unsafe { GetMonitorInfoW(monitor, &mut mi) }.as_bool() {
        target_rect = mi.rcWork;
    }

    let x = target_rect.left + ((target_rect.right - target_rect.left - w) / 2);
    let y = target_rect.top + ((target_rect.bottom - target_rect.top - h) / 2);
    // SAFETY: `hwnd` is a valid window handle.
    unsafe {
        let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_FRAMECHANGED);
    }
}

fn init_webview2(state: Rc<GuiState>) -> Result<(), String> {
    let profile_dir = config::data_dir()
        .ok_or_else(|| "LOCALAPPDATA is not set".to_owned())?
        .join("webview_ui");
    std::fs::create_dir_all(&profile_dir)
        .map_err(|err| format!("could not create WebView2 UI profile dir: {err}"))?;

    let user_data_str = profile_dir.to_string_lossy();
    let user_data = CoTaskMemPWSTR::from(user_data_str.as_ref());
    let user_data_ref = CoTaskMemRef::from(&user_data);

    let state_for_env = Rc::clone(&state);
    let env_handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
        move |res, env: Option<ICoreWebView2Environment>| {
            if let Err(err) = res {
                error!(%err, "WebView2 runtime unavailable");
                // SAFETY: `state_for_env.hwnd` is valid on this STA thread.
                unsafe {
                    let _ = DestroyWindow(state_for_env.hwnd);
                }
                return Ok(());
            }
            let Some(env) = env else {
                return Ok(());
            };
            let state_for_ctrl = Rc::clone(&state_for_env);
            let hwnd_ptr = state_for_env.hwnd.0;
            let ctrl_handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
                move |res, controller: Option<ICoreWebView2Controller>| {
                    if let Err(err) = res {
                        error!(%err, "WebView2 controller creation failed");
                        // SAFETY: `state_for_ctrl.hwnd` is valid on this STA thread.
                        unsafe {
                            let _ = DestroyWindow(state_for_ctrl.hwnd);
                        }
                        return Ok(());
                    }
                    let Some(controller) = controller else {
                        return Ok(());
                    };
                    on_controller_created(Rc::clone(&state_for_ctrl), controller);
                    Ok(())
                },
            ));
            // SAFETY: `hwnd_ptr` is the valid HWND created on this STA thread, and `webview2-com`'s
            // `HWND` is `#[repr(transparent)]` over `*mut c_void`.
            #[allow(clippy::missing_transmute_annotations)]
            let _ = unsafe {
                env.CreateCoreWebView2Controller(std::mem::transmute(hwnd_ptr), &ctrl_handler)
            };
            Ok(())
        },
    ));

    let empty_browser_dir = CoTaskMemPWSTR::from("");
    let empty_ref = CoTaskMemRef::from(&empty_browser_dir);

    // SAFETY: `empty_ref` and `user_data_ref` are valid PCWSTRs for this call.
    unsafe {
        CreateCoreWebView2EnvironmentWithOptions(
            *empty_ref.as_pcwstr(),
            *user_data_ref.as_pcwstr(),
            None,
            &env_handler,
        )
    }
    .map_err(|err| {
        format!(
            "WebView2 failed to start ({err}). Ensure Microsoft Edge WebView2 Runtime is installed."
        )
    })?;

    Ok(())
}

fn on_controller_created(state: Rc<GuiState>, controller: ICoreWebView2Controller) {
    resize_controller(&controller, state.hwnd);

    if let Ok(controller2) = controller.cast::<ICoreWebView2Controller2>() {
        let bg = COREWEBVIEW2_COLOR {
            A: 255,
            R: 13,
            G: 15,
            B: 19,
        };
        // SAFETY: `controller2` is a valid ICoreWebView2Controller2 on this STA thread.
        let _ = unsafe { controller2.SetDefaultBackgroundColor(bg) };
    }

    // SAFETY: `controller` is a valid ICoreWebView2Controller on this STA thread.
    let Ok(webview) = (unsafe { controller.CoreWebView2() }) else {
        return;
    };

    // SAFETY: `webview` is a valid ICoreWebView2 on this STA thread.
    if let Ok(settings) = unsafe { webview.Settings() } {
        // SAFETY: Configuring WebView2 settings on the STA thread.
        unsafe {
            let _ = settings.SetIsScriptEnabled(true);
            let _ = settings.SetIsWebMessageEnabled(true);
            let _ = settings.SetAreDefaultContextMenusEnabled(false);
            let _ = settings.SetIsStatusBarEnabled(false);
            let _ = settings.SetAreDevToolsEnabled(cfg!(debug_assertions));
        }
    }

    let state_for_msg = Rc::clone(&state);
    let mut token = 0i64;
    let msg_handler = WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
        if let Some(args) = args {
            let mut raw = webview2_com::pwstr_from_str("");
            // SAFETY: `TryGetWebMessageAsString` writes a CoTaskMemAlloc PWSTR.
            if unsafe { args.TryGetWebMessageAsString(&mut raw) }.is_ok() {
                let text = webview2_com::take_pwstr(raw);
                handle_web_message(&state_for_msg, &text);
            }
        }
        Ok(())
    }));
    // SAFETY: `webview` is valid on this STA thread.
    let _ = unsafe { webview.add_WebMessageReceived(&msg_handler, &mut token) };

    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let html = INDEX_HTML.replace("{{VIGIL_ICON}}", &STANDARD.encode(VIGIL_ICON));
    let html = CoTaskMemPWSTR::from(html.as_str());
    let html_ref = CoTaskMemRef::from(&html);
    // SAFETY: `html_ref` is a valid PCWSTR and `webview` is initialized.
    let _ = unsafe { webview.NavigateToString(*html_ref.as_pcwstr()) };

    *state.controller.borrow_mut() = Some(controller);
    *state.webview.borrow_mut() = Some(webview);
}

fn resize_controller(controller: &ICoreWebView2Controller, hwnd: HWND) {
    let mut rc = RECT::default();
    // SAFETY: `hwnd` is valid; `GetClientRect` populates `rc`.
    if unsafe { GetClientRect(hwnd, &mut rc) }.is_ok() {
        // SAFETY: `windows::Win32::Foundation::RECT` and `webview2-com`'s `RECT` are both
        // `#[repr(C)]` with identical `{ left, top, right, bottom: i32 }` layout.
        #[allow(clippy::missing_transmute_annotations)]
        let _ = unsafe { controller.SetBounds(std::mem::transmute(rc)) };
    }
}

fn post_json(state: &GuiState, payload: &Value) {
    let webview = state.webview.borrow().clone();
    let Some(webview) = webview else {
        return;
    };
    let text = payload.to_string();
    let msg = CoTaskMemPWSTR::from(text.as_str());
    let msg_ref = CoTaskMemRef::from(&msg);
    // SAFETY: `webview` and `msg_ref` are valid on this STA thread.
    let _ = unsafe { webview.PostWebMessageAsJson(*msg_ref.as_pcwstr()) };
}

fn push_state_to_js(state: &GuiState) {
    let app = state.app.borrow();
    let store = auth::global();

    let mut platforms_obj = serde_json::Map::new();
    for platform in Platform::ALL {
        let slot = &app.slots[&platform];
        let signed_in = store.is_signed_in(platform);
        let username = if signed_in {
            store.username(platform)
        } else {
            None
        };
        let profile = username
            .as_deref()
            .map(|name| {
                let login = if platform == Platform::Twitch {
                    store.cookie_value(platform, "login")
                } else {
                    None
                };
                crate::avatars::profile(platform, login.as_deref().unwrap_or(name))
            })
            .unwrap_or_default();
        let login_pending = app.pending_logins.contains_key(&platform);
        let enabled = app.last_options.is_platform_enabled(platform);

        let mut avatars_map = serde_json::Map::new();
        for ch in slot
            .channels_order
            .iter()
            .chain(std::iter::once(&slot.channel))
        {
            if let Some(url) = crate::avatars::get_or_request(platform, ch) {
                avatars_map.insert(ch.clone(), Value::String(url));
            }
        }

        platforms_obj.insert(
            platform.slug().to_owned(),
            json!({
                "inventory":state.inventories[&platform].borrow().status(),
                "game":slot.game,"cover":slot.cover,
                "avatars": Value::Object(avatars_map),
                "enabled": enabled,
                "signedIn": signed_in,
                "username": username,
                "displayName": profile.display_name,
                "profileImage": profile.image,
                "loginPending": login_pending,
                "channel": slot.channel,
                "health": slot.health.label(),
                "detail": slot.detail,
                "balance": slot.balance,
                "sessionEarned": slot.session_earned,
                "elapsedSecs": slot.elapsed_secs(),
                "heartbeats": slot.heartbeats,
                "channels": slot.channels_order,
                "usingCliOverride": slot.using_cli_override,
                "paused": slot.paused,
            }),
        );
    }

    let logs: Vec<&str> = app.logs.iter().map(String::as_str).collect();
    let opts = &app.last_options;
    let options_json = json!({
        "random_channel_switch": opts.random_channel_switch,
        "rotate_min_minutes": opts.rotate_min_minutes,
        "rotate_max_minutes": opts.rotate_max_minutes,
        "rotate_delay_min_secs": opts.rotate_delay_min_secs,
        "rotate_delay_max_secs": opts.rotate_delay_max_secs,
        "offline_delay_min_secs": opts.offline_delay_min_secs,
        "offline_delay_max_secs": opts.offline_delay_max_secs,
        "offline_retry_min_secs": opts.offline_retry_min_secs,
        "offline_retry_max_secs": opts.offline_retry_max_secs,
        "auto_claim_bonus": opts.auto_claim_bonus,
        "auto_claim_drops": opts.auto_claim_drops,
        "kick_drops": opts.kick_drops,
        "twitch_drops": opts.twitch_drops,
        "enable_twitch": opts.enable_twitch,
        "enable_kick": opts.enable_kick,
        "tray_enabled": opts.tray_enabled,
        "start_in_tray": opts.start_in_tray,
        "close_to_tray": opts.close_to_tray,
    });

    let payload = json!({
        "type": "state",
        "data": {
            "platforms": Value::Object(platforms_obj),
            "logs": logs,
            "options": options_json,
            "claim": state.drops.borrow().status(&app),
            "playback": state.drops.borrow().playback(),
            "maximized": unsafe_is_zoomed(state.hwnd),
        }
    });
    drop(app);

    post_json(state, &payload);
    state.dirty.set(false);
    state.last_push.set(Instant::now());
}

fn push_stats_to_js(state: &GuiState) {
    let rows = {
        let app = state.app.borrow();
        app.storage
            .as_ref()
            .map(Storage::all_stats)
            .unwrap_or_default()
    };
    let data: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            json!({
                "platform": row.platform.slug(),
                "platformName": row.platform.display_name(),
                "avatar": crate::avatars::get_or_request(row.platform, &row.channel),
                "channel": row.channel,
                "totalPoints": row.total_points,
                "watchSecs": row.watch_secs,
            })
        })
        .collect();
    post_json(state, &json!({ "type": "stats", "data": data }));
}

fn push_toast(state: &GuiState, level: &str, message: impl AsRef<str>) {
    post_json(
        state,
        &json!({
            "type": "toast",
            "level": level,
            "message": message.as_ref(),
        }),
    );
}

fn show_main_window(state: &GuiState) {
    state.app.borrow_mut().in_tray = false;
    push_state_to_js(state);
    // SAFETY: `state.hwnd` is valid on this UI thread.
    unsafe {
        let _ = ShowWindow(state.hwnd, SW_SHOW);
        if IsIconic(state.hwnd).as_bool() {
            let _ = ShowWindow(state.hwnd, SW_RESTORE);
        }
        let _ = SetForegroundWindow(state.hwnd);
    }
}

/// Drains all pending tray icon actions; returns `true` if Quit was requested.
fn process_tray_actions(state: &GuiState) -> bool {
    let actions = {
        let app = state.app.borrow();
        app.tray
            .as_ref()
            .map(TrayIcon::drain_actions)
            .unwrap_or_default()
    };
    let mut should_show = false;
    for action in actions {
        match action {
            TrayAction::Show => should_show = true,
            TrayAction::Quit => {
                state.explicit_quit.set(true);
                // SAFETY: `state.hwnd` is valid on this UI thread.
                unsafe {
                    let _ = DestroyWindow(state.hwnd);
                }
                return true;
            }
        }
    }
    if should_show {
        show_main_window(state);
    }
    false
}

fn handle_tick(state: &GuiState) {
    let events = state.watchers.drain_events();
    let had_events = !events.is_empty();

    {
        let mut app = state.app.borrow_mut();
        for ev in events {
            if let crate::watchers::WatchEvent::Balance {
                platform, balance, ..
            } = &ev
            {
                state.inventories[platform]
                    .borrow_mut()
                    .on_balance(app.slots[platform].balance, *balance);
            }
            app.apply_event(ev, false);
        }
        let prev_logs = app.logs.len();
        app.check_channel_files(&state.watchers, false);
        app.poll_pending_logins(&state.watchers, false);
        app.flush_all_watch_times();
        app.maybe_update_tray_tooltip();

        if app.logs.len() != prev_logs {
            state.dirty.set(true);
        }
    }

    if had_events {
        state.dirty.set(true);
    }

    if process_tray_actions(state) {
        return;
    }

    state
        .drops
        .borrow_mut()
        .sync(state.hwnd, &mut state.app.borrow_mut(), true, false);
    for platform in Platform::ALL {
        let app = state.app.borrow();
        let opts = &app.last_options;
        let mut inv = state.inventories[&platform].borrow_mut();
        if app.pending_logins.contains_key(&platform) || !auth::global().is_signed_in(platform) {
            *inv = drops::Inventory::default();
        } else {
            inv.tick(
                state.hwnd,
                platform,
                if platform == Platform::Twitch {
                    opts.twitch_drops
                } else {
                    opts.kick_drops
                },
                opts.auto_claim_drops,
            );
        }
    }
    let in_tray = state.app.borrow().in_tray;
    if !in_tray && (state.dirty.get() || state.last_push.get().elapsed() >= STATE_PUSH_INTERVAL) {
        push_state_to_js(state);
    }
}

fn unsafe_is_zoomed(hwnd: HWND) -> bool {
    // SAFETY: `hwnd` is a valid window handle owned by this thread.
    unsafe { IsZoomed(hwnd) }.as_bool()
}

fn handle_window_command(state: &GuiState, cmd: &str, msg: &Value) -> bool {
    match cmd {
        "window_min" => {
            // SAFETY: `state.hwnd` is valid on this UI thread.
            unsafe {
                let _ = ShowWindow(state.hwnd, SW_MINIMIZE);
            }
        }
        "window_max" => {
            let flag = if unsafe_is_zoomed(state.hwnd) {
                SW_RESTORE
            } else {
                SW_MAXIMIZE
            };
            // SAFETY: `state.hwnd` is valid on this UI thread.
            unsafe {
                let _ = ShowWindow(state.hwnd, flag);
            }
            state.dirty.set(true);
        }
        "window_close" => {
            // SAFETY: Posts WM_CLOSE to our own window (handles close-to-tray).
            unsafe {
                let _ = PostMessageW(Some(state.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        "window_drag" | "window_resize" => {
            let hit: usize = if cmd == "window_drag" {
                HTCAPTION as usize
            } else {
                match msg.get("edge").and_then(Value::as_str) {
                    Some("left") => 10,
                    Some("right") => 11,
                    Some("top") => 12,
                    Some("topleft") => 13,
                    Some("topright") => 14,
                    Some("bottom") => 15,
                    Some("bottomleft") => 16,
                    Some("bottomright") => 17,
                    _ => return true,
                }
            };
            // SAFETY: Hands the active mouse press over to the system move/size loop.
            unsafe {
                let _ = ReleaseCapture();
                SendMessageW(
                    state.hwnd,
                    WM_NCLBUTTONDOWN,
                    Some(WPARAM(hit)),
                    Some(LPARAM(0)),
                );
            }
        }
        _ => return false,
    }
    true
}

fn twitch_channel_url(channel: &str) -> Option<String> {
    (!channel.is_empty()
        && channel
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    .then(|| format!("https://www.twitch.tv/{channel}"))
}

fn handle_web_message(state: &GuiState, raw: &str) {
    let Ok(msg) = serde_json::from_str::<Value>(raw) else {
        return;
    };
    let Some(cmd) = msg.get("cmd").and_then(Value::as_str) else {
        return;
    };
    if handle_window_command(state, cmd, &msg) {
        return;
    }

    match cmd {
        "init" => {
            push_state_to_js(state);
            push_stats_to_js(state);
            if let Some(path) = config::data_dir()
                && let Ok(raw) = std::fs::read(path.join("navigation.json"))
                && let Ok(data) = serde_json::from_slice::<Value>(&raw)
            {
                post_json(state, &json!({"type":"navigation","data":data}));
            }
        }
        "rescan" => {
            state
                .app
                .borrow_mut()
                .push_log("Re-scanning priority channel lists...", false);
            state.watchers.rescan_all();
            push_state_to_js(state);
        }
        "navigation" => {
            if let Some(path) = config::data_dir()
                && let Some(platform) = parse_platform_field(&msg)
            {
                let data = json!({"platform":platform.slug(),"collapsed":msg["collapsed"]==true});
                if let Err(err) = std::fs::write(path.join("navigation.json"), data.to_string()) {
                    push_toast(state, "error", err.to_string());
                }
            }
        }
        "claim_drop" => {
            if let Some(platform) = parse_platform_field(&msg)
                && auth::global().is_signed_in(platform)
                && !state.app.borrow().pending_logins.contains_key(&platform)
            {
                state.inventories[&platform].borrow_mut().claim(
                    state.hwnd,
                    platform,
                    &msg["reward"],
                );
                push_state_to_js(state);
            }
        }
        "refresh_inventory" => {
            if let Some(platform) = parse_platform_field(&msg)
                && auth::global().is_signed_in(platform)
            {
                state.inventories[&platform]
                    .borrow_mut()
                    .refresh(state.hwnd, platform);
                push_state_to_js(state);
            }
        }
        "open_stream" => {
            let Some(platform) = parse_platform_field(&msg) else {
                return;
            };
            let url = {
                let app = state.app.borrow();
                let ch = &app.slots[&platform].channel;
                match platform {
                    Platform::Kick
                        if !ch.is_empty()
                            && ch
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) =>
                    {
                        format!("https://kick.com/{ch}")
                    }
                    Platform::Twitch => {
                        let Some(url) = twitch_channel_url(ch) else {
                            return;
                        };
                        url
                    }
                    _ => return,
                }
            };
            // SAFETY: The UI owns the window and the validated URL lives through the call.
            let result = unsafe {
                ShellExecuteW(
                    Some(state.hwnd),
                    w!("open"),
                    &HSTRING::from(url),
                    None,
                    None,
                    SW_SHOW,
                )
            };
            if result.0 as isize <= 32 {
                push_toast(
                    state,
                    "error",
                    "Could not open the page in your default browser.",
                );
            }
        }
        "watch_toggle" => {
            let Some(platform) = parse_platform_field(&msg) else {
                return;
            };
            let paused = msg.get("paused").and_then(Value::as_bool).unwrap_or(true);
            {
                let mut app = state.app.borrow_mut();
                if paused {
                    app.flush_watch_time(platform);
                }
                if let Some(slot) = app.slots.get_mut(&platform) {
                    slot.paused = paused;
                    if paused {
                        slot.channel.clear();
                        slot.started_at = None;
                        slot.health = crate::watchers::WatchHealth::Idle;
                        slot.detail = Some("Stopped".to_owned());
                    }
                }
                let action = if paused { "Stopped" } else { "Resumed" };
                app.push_log(format!("[{platform}] {action} watching"), false);
            }
            state.watchers.set_paused(platform, paused);
            push_state_to_js(state);
        }
        "watch_toggle_all" => {
            let paused = msg.get("paused").and_then(Value::as_bool).unwrap_or(true);
            {
                let mut app = state.app.borrow_mut();
                for platform in Platform::ALL {
                    if paused {
                        app.flush_watch_time(platform);
                    }
                    if let Some(slot) = app.slots.get_mut(&platform) {
                        slot.paused = paused;
                        if paused {
                            slot.channel.clear();
                            slot.started_at = None;
                            slot.health = crate::watchers::WatchHealth::Idle;
                            slot.detail = Some("Stopped".to_owned());
                        }
                    }
                }
                let action = if paused {
                    "Stopped all watchers."
                } else {
                    "Started all watchers."
                };
                for platform in Platform::ALL {
                    app.push_log(format!("[{platform}] {action}"), false);
                }
            }
            state.watchers.set_paused_all(paused);
            push_state_to_js(state);
        }
        "hide_to_tray" => {
            let mut app = state.app.borrow_mut();
            if app.tray.is_none() {
                match TrayIcon::start_with_wake(
                    &app.tray_tooltip(),
                    Some(state.hwnd.0 as isize),
                    WM_TRAY_ACTION,
                ) {
                    Ok(icon) => app.tray = Some(icon),
                    Err(err) => {
                        drop(app);
                        push_toast(state, "error", format!("Tray unavailable: {err}"));
                        return;
                    }
                }
            }
            app.in_tray = true;
            drop(app);
            // SAFETY: `state.hwnd` is valid on this UI thread.
            unsafe {
                let _ = ShowWindow(state.hwnd, SW_HIDE);
            }
        }
        "quit" => {
            state.explicit_quit.set(true);
            // SAFETY: `state.hwnd` is valid on this UI thread.
            unsafe {
                let _ = DestroyWindow(state.hwnd);
            }
        }
        "auth_login" => {
            let Some(platform) = parse_platform_field(&msg) else {
                return;
            };
            let started = {
                let mut app = state.app.borrow_mut();
                if app.pending_logins.contains_key(&platform) {
                    false
                } else {
                    app.push_log(
                        format!("[{platform}] Opening WebView2 sign-in window..."),
                        false,
                    );
                    let rx = auth_webview::spawn_login(platform);
                    app.pending_logins.insert(platform, rx);
                    true
                }
            };
            if started {
                push_state_to_js(state);
            }
        }
        "auth_logout" => {
            let Some(platform) = parse_platform_field(&msg) else {
                return;
            };
            *state.inventories[&platform].borrow_mut() = drops::Inventory::default();
            if platform == Platform::Twitch {
                *state.drops.borrow_mut() = drops::Player::default();
            }
            match auth::global().sign_out(platform) {
                Ok(()) => {
                    state
                        .app
                        .borrow_mut()
                        .push_log(format!("[{platform}] Signed out."), false);
                    state.watchers.rescan_all();
                    push_toast(
                        state,
                        "info",
                        format!("Signed out of {}.", platform.display_name()),
                    );
                    push_state_to_js(state);
                }
                Err(err) => push_toast(state, "error", err),
            }
        }
        "auth_import_laterna" => {
            let store = auth::global();
            match store.import_from_laterna() {
                Ok(imported) if imported.is_empty() => {
                    push_toast(
                        state,
                        "info",
                        "No Twitch or Kick sessions found in Laterna.",
                    );
                }
                Ok(imported) => {
                    let mut names = Vec::new();
                    for (platform, user) in imported {
                        let name = store
                            .verify_and_refresh_username(platform)
                            .or(user)
                            .unwrap_or_else(|| "signed in".into());
                        names.push(format!("{} ({name})", platform.display_name()));
                        state.app.borrow_mut().push_log(
                            format!("[{platform}] Imported from Laterna ({name})"),
                            false,
                        );
                    }
                    state.watchers.rescan_all();
                    push_toast(state, "success", format!("Imported: {}", names.join(", ")));
                    push_state_to_js(state);
                }
                Err(err) => push_toast(state, "error", err),
            }
        }
        "channel_add" => {
            let Some(platform) = parse_platform_field(&msg) else {
                return;
            };
            let raw_channel = msg.get("channel").and_then(Value::as_str).unwrap_or("");
            match config::add_channel(platform, raw_channel, None) {
                Ok((ch, list)) => {
                    {
                        let mut app = state.app.borrow_mut();
                        if let Some(slot) = app.slots.get_mut(&platform) {
                            slot.channels_order = list.clone();
                            slot.last_mtime =
                                slot.file_path.as_deref().and_then(config::file_mtime);
                        }
                        app.push_log(
                            format!("[{platform}] Added '{ch}' ({} total)", list.len()),
                            false,
                        );
                    }
                    state.watchers.set_order(platform, list);
                    push_toast(
                        state,
                        "success",
                        format!("Added '{ch}' to {}.", platform.display_name()),
                    );
                    push_state_to_js(state);
                }
                Err(err) => push_toast(state, "error", err),
            }
        }
        "channel_remove" => {
            let Some(platform) = parse_platform_field(&msg) else {
                return;
            };
            let raw_channel = msg.get("channel").and_then(Value::as_str).unwrap_or("");
            match config::remove_channel(platform, raw_channel) {
                Ok((removed, list)) => {
                    if removed {
                        {
                            let mut app = state.app.borrow_mut();
                            if let Some(slot) = app.slots.get_mut(&platform) {
                                slot.channels_order = list.clone();
                                slot.last_mtime =
                                    slot.file_path.as_deref().and_then(config::file_mtime);
                            }
                            app.push_log(format!("[{platform}] Removed '{raw_channel}'"), false);
                        }
                        state.watchers.set_order(platform, list);
                    }
                    push_state_to_js(state);
                }
                Err(err) => push_toast(state, "error", err),
            }
        }
        "channel_reorder" => {
            let Some(platform) = parse_platform_field(&msg) else {
                return;
            };
            let Some(arr) = msg.get("channels").and_then(Value::as_array) else {
                return;
            };
            let mut list = Vec::with_capacity(arr.len());
            for item in arr {
                if let Some(s) = item.as_str().and_then(config::normalize_channel)
                    && !list.iter().any(|existing| existing == &s)
                {
                    list.push(s);
                }
            }
            match config::save_channels(platform, &list) {
                Ok(_) => {
                    {
                        let mut app = state.app.borrow_mut();
                        if let Some(slot) = app.slots.get_mut(&platform) {
                            slot.channels_order = list.clone();
                            slot.last_mtime =
                                slot.file_path.as_deref().and_then(config::file_mtime);
                        }
                    }
                    state.watchers.set_order(platform, list);
                    push_state_to_js(state);
                }
                Err(err) => push_toast(state, "error", err),
            }
        }
        "channel_open_file" => {
            let Some(platform) = parse_platform_field(&msg) else {
                return;
            };
            let path = {
                let app = state.app.borrow();
                app.slots
                    .get(&platform)
                    .and_then(|s| s.file_path.clone())
                    .or_else(|| config::ensure_channels_file(platform).ok())
            };
            if let Some(p) = path
                && let Err(err) = config::open_in_editor(&p)
            {
                push_toast(state, "error", err);
            }
        }
        "options_save" => {
            let Some(obj) = msg.get("options").and_then(Value::as_object) else {
                return;
            };
            let current = config::current_options();
            let updated = parse_options_json(obj, &current);
            match config::save_options(&updated) {
                Ok(_) => {
                    let saved = config::current_options();
                    let (enabled_changed, tray_changed) = {
                        let mut app = state.app.borrow_mut();
                        let ec = saved.enable_twitch != app.last_options.enable_twitch
                            || saved.enable_kick != app.last_options.enable_kick;
                        let tc = saved.tray_enabled != app.last_options.tray_enabled;
                        app.last_options = saved.clone();
                        app.options_mtime =
                            app.options_path.as_deref().and_then(config::file_mtime);
                        app.push_log("Saved options.cfg", false);
                        if tc {
                            if saved.tray_enabled && app.tray.is_none() {
                                if let Ok(icon) = TrayIcon::start_with_wake(
                                    &app.tray_tooltip(),
                                    Some(state.hwnd.0 as isize),
                                    WM_TRAY_ACTION,
                                ) {
                                    app.tray = Some(icon);
                                }
                            } else if !saved.tray_enabled && !app.in_tray {
                                app.tray = None;
                            }
                        }
                        (ec, tc)
                    };
                    let _ = tray_changed;
                    if enabled_changed {
                        state.watchers.rescan_all();
                    }
                    push_toast(state, "success", "Settings saved.");
                    push_state_to_js(state);
                }
                Err(err) => push_toast(state, "error", err),
            }
        }
        "options_reset" => match config::reset_options() {
            Ok(_) => {
                let saved = config::load_options();
                {
                    let mut app = state.app.borrow_mut();
                    app.last_options = saved;
                    app.options_mtime = app.options_path.as_deref().and_then(config::file_mtime);
                    app.push_log("Reset options.cfg to defaults", false);
                }
                state.watchers.rescan_all();
                push_toast(state, "info", "Settings reset to defaults.");
                push_state_to_js(state);
            }
            Err(err) => push_toast(state, "error", err),
        },
        "options_open_file" => match config::ensure_options_file() {
            Ok(path) => {
                if let Err(err) = config::open_in_editor(&path) {
                    push_toast(state, "error", err);
                }
            }
            Err(err) => push_toast(state, "error", err),
        },
        "stats_refresh" => {
            push_stats_to_js(state);
        }
        "logs_clear" => {
            {
                let mut app = state.app.borrow_mut();
                match parse_platform_field(&msg) {
                    Some(platform) => {
                        let tag = format!("[{platform}]");
                        app.logs.retain(|line| !line.contains(&tag));
                    }
                    None => app.logs.clear(),
                }
            }
            push_state_to_js(state);
        }
        _ => {}
    }
}

fn parse_platform_field(msg: &Value) -> Option<Platform> {
    msg.get("platform")
        .and_then(Value::as_str)
        .and_then(Platform::from_slug)
}

fn parse_options_json(
    obj: &serde_json::Map<String, Value>,
    fallback: &VigilOptions,
) -> VigilOptions {
    let get_bool = |k: &str, d: bool| obj.get(k).and_then(Value::as_bool).unwrap_or(d);
    let get_u64 = |k: &str, d: u64| obj.get(k).and_then(Value::as_u64).unwrap_or(d);

    VigilOptions {
        random_channel_switch: get_bool("random_channel_switch", fallback.random_channel_switch),
        rotate_min_minutes: get_u64("rotate_min_minutes", fallback.rotate_min_minutes),
        rotate_max_minutes: get_u64("rotate_max_minutes", fallback.rotate_max_minutes),
        rotate_delay_min_secs: get_u64("rotate_delay_min_secs", fallback.rotate_delay_min_secs),
        rotate_delay_max_secs: get_u64("rotate_delay_max_secs", fallback.rotate_delay_max_secs),
        offline_delay_min_secs: get_u64("offline_delay_min_secs", fallback.offline_delay_min_secs),
        offline_delay_max_secs: get_u64("offline_delay_max_secs", fallback.offline_delay_max_secs),
        offline_retry_min_secs: get_u64("offline_retry_min_secs", fallback.offline_retry_min_secs),
        offline_retry_max_secs: get_u64("offline_retry_max_secs", fallback.offline_retry_max_secs),
        auto_claim_drops: get_bool("auto_claim_drops", fallback.auto_claim_drops),
        kick_drops: get_bool("kick_drops", fallback.kick_drops),
        twitch_drops: get_bool("twitch_drops", fallback.twitch_drops),
        auto_claim_bonus: get_bool("auto_claim_bonus", fallback.auto_claim_bonus),
        enable_twitch: get_bool("enable_twitch", fallback.enable_twitch),
        enable_kick: get_bool("enable_kick", fallback.enable_kick),
        tray_enabled: get_bool("tray_enabled", fallback.tray_enabled),
        start_in_tray: get_bool("start_in_tray", fallback.start_in_tray),
        close_to_tray: get_bool("close_to_tray", fallback.close_to_tray),
    }
}

unsafe extern "system" fn main_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCCALCSIZE => {
            // Remove the native frame/title bar entirely; the HTML UI draws its own.
            if wparam.0 != 0 {
                if unsafe_is_zoomed(hwnd) && lparam.0 != 0 {
                    // SAFETY: For WM_NCCALCSIZE with wparam=TRUE, lparam points to NCCALCSIZE_PARAMS.
                    let params = unsafe { &mut *(lparam.0 as *mut NCCALCSIZE_PARAMS) };
                    // SAFETY: Plain metric queries for this window's DPI.
                    let (fx, fy) = unsafe {
                        let dpi = GetDpiForWindow(hwnd).max(96);
                        let pad = GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
                        (
                            GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi) + pad,
                            GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi) + pad,
                        )
                    };
                    params.rgrc[0].left += fx;
                    params.rgrc[0].right -= fx;
                    params.rgrc[0].top += fy;
                    params.rgrc[0].bottom -= fy;
                }
                return LRESULT(0);
            }
            // SAFETY: Standard default window procedure forwarding.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        // Keep the last real viewport while minimized so responsive panels retain their state.
        WM_SIZE if wparam.0 == windows::Win32::UI::WindowsAndMessaging::SIZE_MINIMIZED as usize => {
            LRESULT(0)
        }
        WM_SIZE => {
            let state = GUI_STATE.with(|slot| slot.borrow().clone());
            if let Some(state) = state {
                if let Some(ctrl) = state.controller.borrow().as_ref() {
                    resize_controller(ctrl, hwnd);
                }
                state.dirty.set(true);
            }
            LRESULT(0)
        }
        WM_DPICHANGED if lparam.0 != 0 => {
            // SAFETY: Windows supplies a suggested RECT for this window during WM_DPICHANGED.
            unsafe {
                let r = *(lparam.0 as *const RECT);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER,
                );
            }
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            if lparam.0 != 0 {
                // SAFETY: `GetDpiForWindow` returns the DPI for `hwnd`.
                let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as i32;
                // SAFETY: Win32 passes a valid `MINMAXINFO*` in `lparam` for `WM_GETMINMAXINFO`.
                let mmi = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
                mmi.ptMinTrackSize = minimum_track_size(dpi);
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TICK_TIMER_ID {
                let state = GUI_STATE.with(|slot| slot.borrow().clone());
                if let Some(state) = state {
                    handle_tick(&state);
                }
            }
            LRESULT(0)
        }
        WM_SHOW_MAIN => {
            let state = GUI_STATE.with(|slot| slot.borrow().clone());
            if let Some(state) = state {
                show_main_window(&state);
            }
            LRESULT(0)
        }
        WM_TRAY_ACTION => {
            let state = GUI_STATE.with(|slot| slot.borrow().clone());
            if let Some(state) = state {
                process_tray_actions(&state);
            }
            LRESULT(0)
        }
        WM_POWERBROADCAST => {
            let event = wparam.0 as u32;
            if event == PBT_APMRESUMEAUTOMATIC || event == PBT_APMRESUMESUSPEND {
                let state = GUI_STATE.with(|slot| slot.borrow().clone());
                if let Some(state) = state {
                    let should_recover = state
                        .last_power_resume
                        .get()
                        .is_none_or(|t| t.elapsed() >= POWER_RESUME_DEBOUNCE);
                    if should_recover {
                        state.last_power_resume.set(Some(Instant::now()));
                        state.app.borrow_mut().push_log(
                            "System resumed from sleep — refreshing watcher connections.",
                            false,
                        );
                        state.watchers.rescan_all();
                        state.dirty.set(true);
                    }
                }
            }
            LRESULT(1)
        }
        WM_CLOSE => {
            let state = GUI_STATE.with(|slot| slot.borrow().clone());
            if let Some(state) = state {
                let hide_to_tray = !state.explicit_quit.get()
                    && config::current_options().close_to_tray
                    && state.app.borrow().tray.is_some();
                if hide_to_tray {
                    state.app.borrow_mut().in_tray = true;
                    // SAFETY: `hwnd` is a valid window handle.
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                    return LRESULT(0);
                }
            }
            // SAFETY: `hwnd` is a valid window handle.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: Killing the periodic timer on this window.
            unsafe {
                let _ = KillTimer(Some(hwnd), TICK_TIMER_ID);
            }
            let state = GUI_STATE.with(|slot| slot.borrow().clone());
            if let Some(state) = state {
                state.drops.borrow_mut().stop();
                for inv in state.inventories.values() {
                    *inv.borrow_mut() = drops::Inventory::default();
                }
                *state.webview.borrow_mut() = None;
                *state.controller.borrow_mut() = None;
            }
            // SAFETY: Exits the main GUI message loop.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: Standard default window procedure forwarding.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::twitch_channel_url;

    #[test]
    fn minimum_size_tracks_windows_scaling() {
        for (dpi, width, height) in [(96, 560, 370), (120, 700, 463), (144, 840, 555)] {
            let size = super::minimum_track_size(dpi);
            assert_eq!((size.x, size.y), (width, height));
        }
    }

    // Run explicitly on an interactive Windows desktop. This briefly shows a test window.
    #[test]
    #[ignore = "requires an interactive Windows desktop"]
    fn native_resize_maximize_restore() -> windows::core::Result<()> {
        use super::*;
        // SAFETY: The test owns the window on this thread and uses no GUI_STATE or WebView.
        unsafe {
            let class = w!("VigilWindowSizingTest");
            let instance = GetModuleHandleW(None)?;
            let wc = WNDCLASSW {
                lpfnWndProc: Some(main_wnd_proc),
                hInstance: instance.into(),
                lpszClassName: class,
                ..Default::default()
            };
            assert_ne!(RegisterClassW(&wc), 0);
            let hwnd = CreateWindowExW(
                Default::default(),
                class,
                w!("Vigil sizing test"),
                WS_THICKFRAME | WS_MAXIMIZEBOX | WS_MINIMIZEBOX | WS_SYSMENU,
                0,
                0,
                1120,
                740,
                None,
                None,
                Some(instance.into()),
                None,
            )?;
            let dpi = GetDpiForWindow(hwnd).max(96) as i32;
            let min = minimum_track_size(dpi);
            let mut rect = RECT::default();
            SetWindowPos(hwnd, None, 0, 0, min.x, min.y, SWP_NOZORDER)?;
            GetClientRect(hwnd, &mut rect)?;
            assert_eq!((rect.right, rect.bottom), (min.x, min.y));
            let _ = ShowWindow(hwnd, SW_MAXIMIZE);
            assert!(unsafe_is_zoomed(hwnd));
            GetClientRect(hwnd, &mut rect)?;
            assert!(rect.right >= min.x && rect.bottom >= min.y);
            let _ = ShowWindow(hwnd, SW_RESTORE);
            assert!(!unsafe_is_zoomed(hwnd));
            GetClientRect(hwnd, &mut rect)?;
            DestroyWindow(hwnd)?;
            assert_eq!((rect.right, rect.bottom), (min.x, min.y));
        }
        Ok(())
    }

    #[test]
    fn twitch_browser_link_only_accepts_channel_names() {
        assert_eq!(
            twitch_channel_url("live_123").as_deref(),
            Some("https://www.twitch.tv/live_123")
        );
        for invalid in ["", "../settings", "name?x", "https://example.org", "a\0b"] {
            assert!(twitch_channel_url(invalid).is_none());
        }
    }
}
