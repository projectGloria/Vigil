//! The terminal entry point pumps chat-only WebView2 callbacks on its own STA.
//! Terminal rendering and the watcher runtime never receive window handles.
use super::*;
use windows::Win32::UI::WindowsAndMessaging::{PM_REMOVE, PeekMessageW, WS_POPUP};

struct ChatHost(HWND);

impl ChatHost {
    fn create() -> windows::core::Result<Self> {
        // SAFETY: Initialization and teardown are paired on the terminal main thread.
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).ok()?;
            // A non-visible top-level window owns the offscreen controller.
            let window = CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                w!("Vigil Chat"),
                WS_POPUP,
                0,
                0,
                1024,
                640,
                None,
                None,
                None,
                None,
            );
            if window.is_err() {
                CoUninitialize();
            }
            window.map(Self)
        }
    }

    fn pump(&self) {
        let mut msg = MSG::default();
        // SAFETY: Dispatch only pending messages belonging to this STA.
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

impl Drop for ChatHost {
    fn drop(&mut self) {
        // SAFETY: The player is dropped before its host on the creating thread.
        unsafe {
            let _ = DestroyWindow(self.0);
            CoUninitialize();
        }
    }
}

pub fn run_console(opts: WatchOptions) -> Result<(), String> {
    let mut host = None;
    let mut player = drops::Player::default();
    crate::ui::run_watch(opts, |app, echo| {
        if host.is_none() && app.last_options.auto_claim_bonus && app.last_options.enable_twitch {
            host = Some(ChatHost::create());
            if let Some(Err(err)) = &host {
                app.push_log(
                    format!("[Twitch] Cannot start auto-claim chat: {err}"),
                    echo,
                );
            }
        }
        if let Some(Ok(host)) = &host {
            host.pump();
            player.sync(host.0, app, false, echo);
        }
    })
}

#[test]
#[ignore = "requires a signed-in Twitch profile with active Drops"]
fn live_reward_names() -> windows::core::Result<()> {
    let host = ChatHost::create()?;
    let mut inventory = drops::Inventory::default();
    inventory.refresh(host.0, Platform::Twitch);
    let start = Instant::now();
    loop {
        host.pump();
        inventory.tick(host.0, Platform::Twitch, false, false);
        let status = inventory.status();
        if let Some(rows) = status["rows"].as_array() {
            assert!(!rows.is_empty());
            for row in rows {
                println!(
                    "{} {}% ({} / {} min) claimed={} claimable={}",
                    row["name"],
                    row["percent"],
                    row["minutes"],
                    row["required"],
                    row["claimed"],
                    row["claimable"]
                );
                assert!(row["name"].as_str().is_some_and(|name| !name.is_empty()
                    && name != "Drop"
                    && name != "Reward Image Icon"));
            }
            break;
        }
        assert!(
            status["message"] == "Refreshing…" && start.elapsed().as_secs() < 25,
            "{}",
            status["message"]
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}
