//! Twitch player or chat and inventory pages. All controllers and callbacks stay on the GUI STA.
use super::*;
use rand::RngExt;
use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_8;
use webview2_com::{
    AddScriptToExecuteOnDocumentCreatedCompletedHandler, ExecuteScriptCompletedHandler,
    NewWindowRequestedEventHandler,
};

const INVENTORY: &str = "https://www.twitch.tv/drops/inventory";
const STALL: Duration = Duration::from_secs(60);
const REFRESH: Duration = Duration::from_secs(5 * 60);

const KICK: &str = "https://kick.com/drops/rewards";

// A refresh opens only the rewards page and releases it as soon as data arrives.
#[derive(Default)]
pub(super) struct Inventory {
    session: Option<Rc<Session>>,
    next: Option<Instant>,
    cache: Value,
    scheduled: Option<(Value, Instant)>,
    claiming: Option<Value>,
    submitted: Option<Instant>,
    verify_at: Option<Instant>,
    retry_after: Vec<(Value, Instant)>,
    message: String,
}

impl Inventory {
    // The first balance establishes a baseline. Subsequent changes bring the
    // five-minute refresh forward, including while the main window is hidden.
    pub fn on_balance(&mut self, previous: Option<u32>, current: u32) {
        if previous.is_some_and(|old| old != current) && self.session.is_none() {
            self.next = None;
        }
    }

    pub fn refresh(&mut self, hwnd: HWND, platform: Platform) {
        if self.session.is_some() {
            return;
        }
        let url = if platform == Platform::Kick {
            KICK
        } else {
            INVENTORY
        };
        let now = Instant::now();
        self.next = Some(now + REFRESH);
        let session = Rc::new(Session::new(url.into(), false, now));
        self.message = "Refreshing…".into();
        if session.start(hwnd).is_ok() {
            self.session = Some(session);
        } else {
            self.message = "Inventory unavailable".into();
        }
    }

    fn ready(&self) -> impl Iterator<Item = &Value> {
        self.cache.as_array().into_iter().flatten().filter(|r| {
            r["claimable"] == true
                && r["percent"] == 100
                && r["claimed"] != true
                && r["name"].is_string()
        })
    }

    pub fn claim(&mut self, hwnd: HWND, platform: Platform, reward: &Value) {
        if self.claiming.is_some() || !self.ready().any(|r| r == reward) {
            return;
        }
        self.scheduled = None;
        self.session = None;
        self.refresh(hwnd, platform);
        if self.session.is_some() {
            self.claiming = Some(reward.clone());
            self.message = "Claiming drop...".into();
        }
    }

    fn schedule(&mut self, now: Instant) -> Option<Value> {
        self.retry_after.retain(|(_, until)| *until > now);
        if let Some((reward, due)) = &self.scheduled
            && self.ready().any(|r| r == reward)
        {
            return (now >= *due).then(|| reward.clone());
        }
        let reward = self
            .ready()
            .find(|r| !self.retry_after.iter().any(|(old, _)| old == *r))
            .cloned();
        self.scheduled = reward.map(|r| {
            (
                r,
                now + Duration::from_secs(rand::rng().random_range(15..=60)),
            )
        });
        None
    }

    pub fn tick(&mut self, hwnd: HWND, platform: Platform, enabled: bool, auto: bool) {
        let now = Instant::now();
        if !enabled || !auto {
            self.scheduled = None;
        }
        if let Some(at) = self.verify_at {
            if now >= at {
                self.verify_at = None;
                self.refresh(hwnd, platform);
                if self.session.is_none() {
                    self.claiming = None;
                    self.submitted = None;
                }
            }
            return;
        }
        if let Some(s) = &self.session {
            let result = s.inventory.borrow().clone();
            if result == true {
                // Keep the page alive for the site's request, then verify in a fresh inventory.
                let at = *self.submitted.get_or_insert(now);
                if now.duration_since(at) >= Duration::from_secs(5) {
                    self.session = None;
                    self.refresh(hwnd, platform);
                    if self.session.is_none() {
                        self.claiming = None;
                        self.submitted = None;
                    }
                }
                return;
            }
            if result.is_array() {
                self.cache = result;
                self.message.clear();
            } else if let Some(message) = result.as_str()
                && s.last_progress.get().elapsed() >= Duration::from_secs(12)
            {
                self.message = message.into();
            } else if s.last_progress.get().elapsed() < STALL {
                if now >= s.next_check.get() {
                    s.next_check.set(now + Duration::from_secs(3));
                    s.poll(self.claiming.as_ref().filter(|_| self.submitted.is_none()));
                }
                return;
            } else {
                self.message = "Refresh timed out".into();
            }
            if let Some(reward) = &self.claiming {
                let remaining = self
                    .ready()
                    .find(|r| r["name"] == reward["name"] && r["game"] == reward["game"])
                    .cloned();
                if let Some(ready) = remaining {
                    // Inventory can lag behind a click. Retry only the read.
                    if self.message.is_empty()
                        && let Some(at) = self.submitted
                        && let Some(next) = [15, 35]
                            .into_iter()
                            .map(|secs| at + Duration::from_secs(secs))
                            .find(|due| *due > now)
                    {
                        self.session = None;
                        self.verify_at = Some(next);
                        self.message = "Updating inventory...".into();
                        return;
                    }
                    self.retry_after.push((ready, now + REFRESH));
                    if self.submitted.is_none() && self.message == "Refresh timed out" {
                        self.message = "No matching Claim button found.".into();
                    }
                }
                self.claiming = None;
                self.submitted = None;
            }
            tracing::info!(%platform,rows=self.cache.as_array().map(Vec::len),message=%self.message,"Inventory refresh finished");
            self.session = None;
        } else if enabled
            && auto
            && let Some(reward) = self.schedule(now)
        {
            self.claim(hwnd, platform, &reward);
        } else if enabled && self.next.is_none_or(|t| now >= t) {
            self.refresh(hwnd, platform);
        }
    }

    pub fn status(&self) -> Value {
        json!({"rows":self.cache,"claiming":self.claiming,"message":self.message})
    }
}

#[derive(Default)]
pub(super) struct Player {
    session: Option<Rc<Session>>,
    needs_login: bool,
    bonus: Rc<RefCell<Bonus>>,
    last_status: String,
}

#[derive(Default)]
struct Bonus {
    channel: String,
    available: Option<String>,
    balance: u32,
    // Retain submitted IDs across page reloads, mode changes and channel switches.
    submitted: std::collections::VecDeque<(String, String)>,
    clicked: Option<Instant>,
    confirmed: Option<(Instant, String)>,
    missing_since: Option<Instant>,
    ready: bool,
    next_attempt: Option<Instant>,
    misses: u32,
}

impl Bonus {
    fn update(&mut self, channel: &str, id: Option<String>, balance: u32) -> Option<String> {
        let mut message = None;
        if self.channel != channel || self.available != id {
            if self.channel == channel
                && self
                    .clicked
                    .is_some_and(|at| at.elapsed() < Duration::from_secs(120))
                && balance > self.balance
            {
                let label = format!("Claimed +{}", balance - self.balance);
                message = Some(format!(
                    "[Twitch] {label} on {channel} (balance {} to {balance})",
                    self.balance
                ));
                self.confirmed = Some((Instant::now(), label));
            } else {
                self.confirmed = None;
            }
            self.clicked = None;
            self.missing_since = None;
            self.next_attempt = None;
            self.misses = 0;
            self.available = id;
            self.channel = channel.to_owned();
        }
        if self.clicked.is_none() {
            self.balance = balance;
        }
        message
    }

    fn submitted(&mut self, id: String) {
        self.submitted.push_front((self.channel.clone(), id));
        self.submitted.truncate(128);
        self.clicked = Some(Instant::now());
    }

    fn pending(&self) -> bool {
        self.available.as_ref().is_some_and(|id| {
            !self
                .submitted
                .iter()
                .any(|(ch, key)| ch == &self.channel && key == id)
        })
    }

    fn status(&self) -> &str {
        if let Some((at, label)) = &self.confirmed
            && at.elapsed().as_secs() < 45
        {
            return label;
        }
        if let Some(at) = self.clicked
            && at.elapsed().as_secs() < 60
        {
            return "Claiming";
        }
        if self.available.is_some() && !self.pending()
            || self
                .missing_since
                .is_some_and(|t| t.elapsed().as_secs() > 90)
        {
            return "Check bonus in Twitch";
        }
        if self.ready { "Active" } else { "Reconnecting" }
    }
}

struct Session {
    target: String,
    bonus: Rc<RefCell<Bonus>>,
    enabled: Cell<bool>,
    checking: Cell<bool>,
    chat: bool,
    playback: RefCell<String>,
    inventory: RefCell<Value>,
    controller: RefCell<Option<ICoreWebView2Controller>>,
    next_check: Cell<Instant>,
    last_progress: Cell<Instant>,
    position: Cell<Option<f64>>,
    script: String,
    login_since: Cell<Option<Instant>>,
}

impl Player {
    pub fn stop(&mut self) {
        self.bonus.borrow_mut().ready = false;
        self.session = None;
        self.needs_login = false;
    }

    pub fn sync(&mut self, hwnd: HWND, app: &mut AppState, desktop: bool, echo: bool) {
        let slot = &app.slots[&Platform::Twitch];
        let opts = &app.last_options;
        let playback = desktop && opts.twitch_drops;
        let enabled = opts.auto_claim_bonus;
        let target = if (playback || enabled)
            && opts.enable_twitch
            && !slot.paused
            && slot.health == crate::watchers::WatchHealth::Active
            && !app.pending_logins.contains_key(&Platform::Twitch)
            && auth::global().is_signed_in(Platform::Twitch)
        {
            twitch_channel_url(&slot.channel).map(|url| {
                if playback {
                    url
                } else {
                    format!("https://www.twitch.tv/popout/{}/chat", slot.channel)
                }
            })
        } else {
            None
        };
        if let Some((channel, id, balance)) = app.bonus.take()
            && slot.channel.eq_ignore_ascii_case(&channel)
            && let Some(message) = self.bonus.borrow_mut().update(&channel, id, balance)
        {
            tracing::info!("{message}");
            app.push_log(message, echo);
        }
        self.tick(hwnd, target, enabled);
        let status = self.status(app);
        if status != self.last_status {
            if status == "Sign-in required" {
                app.push_log(
                    "[Twitch] Sign-in required. Re-authenticate Twitch in Accounts.",
                    echo,
                );
            } else if status == "Check bonus in Twitch" {
                app.push_log(
                    "[Twitch] Warning: bonus not confirmed. Check the chest on Twitch.",
                    echo,
                );
            }
            self.last_status = status;
        }
    }

    pub fn status(&self, app: &AppState) -> String {
        let slot = &app.slots[&Platform::Twitch];
        if !app.last_options.auto_claim_bonus {
            return "Disabled".into();
        }
        if !auth::global().is_signed_in(Platform::Twitch)
            || slot.health == crate::watchers::WatchHealth::AuthError
        {
            return "Sign-in required".into();
        }
        if slot.paused || !app.last_options.enable_twitch {
            return "Paused".into();
        }
        if slot.health != crate::watchers::WatchHealth::Active {
            return "Waiting".into();
        }
        if self.needs_login {
            "Sign-in required".into()
        } else {
            self.bonus.borrow().status().into()
        }
    }

    pub fn playback(&self) -> String {
        if self.needs_login {
            return "Sign in again in Accounts".into();
        }
        match &self.session {
            None => "Waiting for an active channel".into(),
            Some(s) => s.playback.borrow().clone(),
        }
    }

    fn tick(&mut self, hwnd: HWND, target: Option<String>, enabled: bool) {
        let Some(target) = target else {
            self.stop();
            return;
        };
        if self.needs_login {
            return;
        }
        if self.session.as_ref().is_some_and(|s| {
            s.login_since
                .get()
                .is_some_and(|t| t.elapsed() >= Duration::from_secs(12))
        }) {
            self.stop();
            self.needs_login = true;
            return;
        }
        let now = Instant::now();
        if let Some(s) = &self.session
            && s.target == target
            && s.last_progress.get().elapsed() < STALL
        {
            s.enabled.set(enabled);
            if now >= s.next_check.get() {
                s.next_check.set(now + Duration::from_secs(4));
                s.poll(None);
            }
            return;
        }
        let retry = self.session.as_ref().is_some_and(|s| s.target == target);
        self.stop();
        let mut session = Session::new(target, retry, now);
        session.bonus = self.bonus.clone();
        let s = Rc::new(session);
        if s.start(hwnd).is_err() {
            s.failed(false);
        }
        self.session = Some(s);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(view) = self.controller.get_mut().take() {
            // SAFETY: The owning GUI thread stops the session before COM teardown.
            unsafe {
                let _ = view.Close();
            }
        }
    }
}

impl Session {
    fn new(target: String, retry: bool, now: Instant) -> Self {
        let path = target
            .trim_start_matches("https://www.twitch.tv")
            .to_ascii_lowercase();
        let chat = path.starts_with("/popout/");
        let script = if matches!(target.as_str(), INVENTORY | KICK) {
            String::new()
        } else {
            include_str!("bonus.js")
                .replace(
                    "PLAYER_SCRIPT",
                    if chat {
                        "{}"
                    } else {
                        include_str!("player.js")
                    },
                )
                .replace("CHANNEL_PATH", &json!(path).to_string())
        };
        Self {
            chat,
            bonus: Rc::default(),
            checking: Cell::new(false),
            enabled: Cell::new(false),
            login_since: Cell::new(None),
            target,
            playback: RefCell::new(
                if retry {
                    "Reconnecting…"
                } else {
                    "Starting muted player…"
                }
                .into(),
            ),
            inventory: RefCell::new(Value::Null),
            controller: RefCell::default(),
            next_check: Cell::new(now),
            last_progress: Cell::new(now),
            position: Cell::new(None),
            script,
        }
    }

    fn failed(&self, inventory: bool) {
        if inventory {
            *self.inventory.borrow_mut() = "Inventory unavailable".into();
        } else {
            *self.playback.borrow_mut() = "Player unavailable · retrying in 60s".into();
        }
    }

    fn start(self: &Rc<Self>, hwnd: HWND) -> Result<(), ()> {
        let dir = auth::webview_profile_dir(if self.target == KICK {
            Platform::Kick
        } else {
            Platform::Twitch
        })
        .ok_or(())?;
        std::fs::create_dir_all(&dir).map_err(|_| ())?;
        let profile = CoTaskMemPWSTR::from(dir.to_string_lossy().as_ref());
        let empty = CoTaskMemPWSTR::from("");
        let weak = Rc::downgrade(self);
        let handler =
            CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |result, env| {
                let Some(s) = weak.upgrade() else {
                    return Ok(());
                };
                if let Some(env) = env.filter(|_| result.is_ok()) {
                    s.create_view(&env, hwnd, matches!(s.target.as_str(), INVENTORY | KICK));
                } else {
                    s.failed(matches!(s.target.as_str(), INVENTORY | KICK));
                }
                Ok(())
            }));
        // SAFETY: Both paths live through the call on the initialized GUI STA.
        unsafe {
            CreateCoreWebView2EnvironmentWithOptions(
                *CoTaskMemRef::from(&empty).as_pcwstr(),
                *CoTaskMemRef::from(&profile).as_pcwstr(),
                None,
                &handler,
            )
        }
        .map_err(|_| ())
    }

    fn create_view(self: &Rc<Self>, env: &ICoreWebView2Environment, hwnd: HWND, inventory: bool) {
        let weak = Rc::downgrade(self);
        let handler =
            CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |result, ctrl| {
                let Some(s) = weak.upgrade() else {
                    if let Some(ctrl) = ctrl {
                        // SAFETY: This late callback still runs on the creating STA.
                        unsafe {
                            let _ = ctrl.Close();
                        }
                    }
                    return Ok(());
                };
                if let Some(ctrl) = ctrl.filter(|_| result.is_ok()) {
                    let url = &s.target;
                    if configure(&ctrl, url).is_ok() {
                        *s.controller.borrow_mut() = Some(ctrl);
                        return Ok(());
                    }
                    // SAFETY: Discard a partially configured controller on its STA.
                    unsafe {
                        let _ = ctrl.Close();
                    }
                }
                s.failed(inventory);
                Ok(())
            }));
        // SAFETY: The two Windows crate versions represent HWND as the same pointer.
        #[allow(clippy::missing_transmute_annotations)]
        let result =
            unsafe { env.CreateCoreWebView2Controller(std::mem::transmute(hwnd.0), &handler) };
        if result.is_err() {
            self.failed(inventory);
        }
    }

    fn channel(&self) -> Option<&str> {
        let path = self.target.strip_prefix("https://www.twitch.tv/")?;
        if self.chat {
            path.strip_prefix("popout/")?.strip_suffix("/chat")
        } else {
            Some(path)
        }
    }

    fn poll(self: &Rc<Self>, reward: Option<&Value>) {
        let inventory = matches!(self.target.as_str(), INVENTORY | KICK);
        if let Some(ctrl) = self.controller.borrow().as_ref() {
            // SAFETY: Controller is live on its creating STA.
            let Ok(view) = (unsafe { ctrl.CoreWebView2() }) else {
                return;
            };

            let mut attempt = None;
            let dynamic;
            let script: &str = if inventory {
                let reader = include_str!("inventory.js");
                dynamic = format!("((vigilTarget) => {reader})({})", json!(reward));
                &dynamic
            } else {
                if self.checking.replace(true) {
                    return;
                }
                let b = self.bonus.borrow();
                if self.enabled.get()
                    && b.pending()
                    && b.next_attempt.is_none_or(|at| Instant::now() >= at)
                    && self
                        .channel()
                        .is_some_and(|ch| ch.eq_ignore_ascii_case(&b.channel))
                {
                    attempt = b.available.clone();
                }
                dynamic = self
                    .script
                    .replace("ACTIVATE", if attempt.is_some() { "true" } else { "false" });
                &dynamic
            };
            let script = CoTaskMemPWSTR::from(script);
            let weak = Rc::downgrade(self);
            let handler = ExecuteScriptCompletedHandler::create(Box::new(move |result, raw| {
                let Some(s) = weak.upgrade() else {
                    return Ok(());
                };
                if !inventory {
                    s.checking.set(false);
                }
                if result.is_ok()
                    && let Ok(value) = serde_json::from_str::<Value>(&raw)
                {
                    if inventory {
                        // A login prompt may flash briefly while the profile loads.
                        if value == true || value.is_string() || value.is_array() || value.is_null()
                        {
                            *s.inventory.borrow_mut() = value;
                        }
                    } else {
                        s.observe(&value);
                        let mut b = s.bonus.borrow_mut();
                        if !b.ready && value["ready"] == true {
                            tracing::info!(chat_only = s.chat, "Twitch bonus controls ready");
                        }
                        b.ready = value["ready"] == true;
                        if s.chat && b.ready {
                            s.last_progress.set(Instant::now());
                        }
                        if let Some(id) = &attempt
                            && b.available.as_ref() == Some(id)
                        {
                            if value["clicked"] == true {
                                b.submitted(id.clone());
                                tracing::info!(channel=%b.channel,chat_only=s.chat,"Activated bonus button, awaiting Twitch poll");
                            } else {
                                b.missing_since.get_or_insert_with(Instant::now);
                                b.misses = (b.misses + 1).min(5);
                                b.next_attempt =
                                    Some(Instant::now() + Duration::from_secs(1 << b.misses));
                                if b.misses == 4 {
                                    s.last_progress.set(Instant::now() - STALL);
                                }
                            }
                        }
                    }
                }
                Ok(())
            }));
            // SAFETY: The script string lives through ExecuteScript on the GUI STA.
            unsafe {
                if view
                    .ExecuteScript(*CoTaskMemRef::from(&script).as_pcwstr(), &handler)
                    .is_err()
                {
                    self.checking.set(false);
                }
            }
        }
    }

    fn observe(&self, value: &Value) {
        if value["login"] == true {
            if self.login_since.get().is_none() {
                self.login_since.set(Some(Instant::now()));
            }
            *self.playback.borrow_mut() = "Checking Twitch sign-in...".into();
            return;
        }
        self.login_since.set(None);
        if self.chat {
            return;
        }
        let height = value["height"].as_u64().unwrap_or_default();
        if let Some(time) = value["time"].as_f64()
            && self
                .position
                .replace(Some(time))
                .is_some_and(|prev| time > prev)
            && height > 0
            && value["paused"] == false
        {
            self.last_progress.set(Instant::now());
            *self.playback.borrow_mut() = format!("Playing · {height}p · muted");
        } else if self.last_progress.get().elapsed() >= Duration::from_secs(16) {
            *self.playback.borrow_mut() = "Waiting for playback · retrying automatically".into();
        }
    }
}

fn configure(ctrl: &ICoreWebView2Controller, url: &str) -> windows_core::Result<()> {
    let popup = NewWindowRequestedEventHandler::create(Box::new(|_, args| {
        if let Some(args) = args {
            // SAFETY: Event arguments are valid for this synchronous callback.
            unsafe {
                args.SetHandled(true)?;
            }
        }
        Ok(())
    }));
    let inventory = matches!(url, INVENTORY | KICK);
    let chat = url.starts_with("https://www.twitch.tv/popout/");
    let page_url = url.to_owned();
    let url = CoTaskMemPWSTR::from(url);
    // Keep the browser outside the dashboard client area, including in tray mode.
    let bounds = RECT {
        left: -1100,
        top: 0,
        right: -76,
        bottom: 640,
    };
    let mut token = 0;
    // SAFETY: All WebView2 calls use the owning STA. RECT has identical C layout
    // in both bindings. Mute and disable the application bridge before navigation.
    #[allow(clippy::missing_transmute_annotations)]
    unsafe {
        ctrl.SetBounds(std::mem::transmute(bounds))?;
        let view = ctrl.CoreWebView2()?;
        view.cast::<ICoreWebView2_8>()?.SetIsMuted(true)?;
        view.Settings()?.SetIsWebMessageEnabled(false)?;
        view.add_NewWindowRequested(&popup, &mut token)?;
        if !inventory && !chat {
            return view.Navigate(*CoTaskMemRef::from(&url).as_pcwstr());
        }
        let script = CoTaskMemPWSTR::from(if chat {
            include_str!("no-media.js")
        } else {
            concat!(
                include_str!("no-media.js"),
                "\n",
                include_str!("inventory-start.js")
            )
        });
        let page_view = view.clone();
        let ready = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(
            move |result, _| {
                result?;
                // Register the media guard before loading any chat or inventory content.
                let page = CoTaskMemPWSTR::from(page_url.as_str());
                page_view.Navigate(*CoTaskMemRef::from(&page).as_pcwstr())
            },
        ));
        view.AddScriptToExecuteOnDocumentCreated(*CoTaskMemRef::from(&script).as_pcwstr(), &ready)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> Rc<Session> {
        Rc::new(Session::new(
            "https://www.twitch.tv/test".into(),
            false,
            Instant::now(),
        ))
    }

    #[test]
    fn only_a_removed_offer_with_a_balance_gain_confirms_a_click() {
        let mut bonus = Bonus::default();
        let offer = Some("chest".to_owned());
        assert!(bonus.update("one", offer.clone(), 100).is_none());
        assert!(bonus.pending());
        bonus.submitted("chest".into());
        assert!(!bonus.pending());
        assert!(bonus.update("one", offer.clone(), 100).is_none());
        assert_eq!(bonus.status(), "Claiming");
        assert!(bonus.update("one", None, 150).is_some());
        assert_eq!(bonus.status(), "Claimed +50");
        assert!(bonus.update("one", None, 150).is_none());
        bonus.update("one", offer.clone(), 150);
        assert!(!bonus.pending());
        bonus.update("two", offer, 150);
        assert!(bonus.pending());
        bonus.submitted("chest".into());
        assert!(bonus.update("two", None, 150).is_none());
        assert!(!bonus.status().starts_with("Claimed"));
    }

    #[test]
    fn chat_only_cannot_invoke_player_controls() {
        let chat = Session::new(
            "https://www.twitch.tv/popout/test/chat".into(),
            false,
            Instant::now(),
        );
        assert_eq!(chat.channel(), Some("test"));
        assert!(!chat.script.contains("video.play"));
        assert!(session().script.contains("video.play"));
    }

    #[test]
    fn auto_claim_delays_ready_rewards_and_skips_failed_attempts() {
        let now = Instant::now();
        let mut inv = Inventory {
            cache: json!([{"name":"A","percent":100},{"name":"B","percent":100,"claimed":true,"claimable":true},
                          {"name":"C","percent":100,"claimable":true},{"name":"D","percent":100,"claimable":true}]),
            ..Default::default()
        };
        assert_eq!(inv.schedule(now), None);
        assert_eq!(inv.schedule(now + Duration::from_secs(14)), None);
        assert_eq!(
            inv.schedule(now + Duration::from_secs(60)),
            Some(inv.cache[2].clone())
        );
        inv.tick(HWND::default(), Platform::Kick, false, true);
        assert!(inv.scheduled.is_none());
        inv.retry_after.push((inv.cache[2].clone(), now + REFRESH));
        assert_eq!(inv.schedule(now), None);
        assert_eq!(
            inv.schedule(now + Duration::from_secs(60)),
            Some(inv.cache[3].clone())
        );
    }

    #[test]
    fn stale_inventory_after_click_gets_a_read_only_recheck() {
        let reward = json!({"game":"Game","name":"Hat","percent":100,"claimable":true});
        let session = Rc::new(Session::new(KICK.into(), false, Instant::now()));
        let mut inv = Inventory {
            session: Some(session.clone()),
            claiming: Some(reward.clone()),
            submitted: Some(Instant::now()),
            ..Default::default()
        };
        *session.inventory.borrow_mut() = json!([reward]);
        inv.tick(HWND::default(), Platform::Kick, false, false);
        assert!(inv.verify_at.is_some() && inv.session.is_none());
        assert!(inv.submitted.is_some() && inv.claiming.is_some());
        assert!(inv.retry_after.is_empty());
        inv.verify_at = None;
        inv.session = Some(session.clone());
        *session.inventory.borrow_mut() =
            json!([{"game":"Game","name":"Hat","percent":100,"claimed":true}]);
        inv.tick(HWND::default(), Platform::Kick, false, false);
        assert!(inv.message.is_empty() && inv.claiming.is_none());
        assert!(inv.ready().next().is_none());
    }

    #[test]
    fn inventory_waits_for_the_page_and_releases_it_after_success() {
        let session = Rc::new(Session::new(KICK.into(), false, Instant::now()));
        let mut inv = Inventory {
            session: Some(session.clone()),
            ..Default::default()
        };
        inv.tick(HWND::default(), Platform::Kick, false, false);
        assert!(inv.session.is_some());
        *session.inventory.borrow_mut() = json!([{"game":"Game"}]);
        inv.tick(HWND::default(), Platform::Kick, false, false);
        assert!(inv.session.is_none());
        assert_eq!(inv.cache[0]["game"], "Game");
    }

    #[test]
    fn inventory_follows_balance_changes_without_restarting_pending_refreshes() {
        let deadline = Instant::now() + REFRESH;
        let mut inv = Inventory {
            next: Some(deadline),
            ..Default::default()
        };
        inv.on_balance(None, 260);
        inv.on_balance(Some(260), 260);
        assert_eq!(inv.next, Some(deadline));
        inv.on_balance(Some(260), 270);
        assert!(inv.next.is_none());
        inv.tick(HWND::default(), Platform::Twitch, false, false);
        assert!(inv.session.is_none());
        inv.next = Some(deadline);
        inv.session = Some(session());
        inv.on_balance(Some(270), 280);
        assert_eq!(inv.next, Some(deadline));
        assert_eq!(REFRESH.as_secs(), 300);
    }

    #[test]
    fn disabled_inventory_keeps_last_result() {
        let mut inv = Inventory {
            cache: json!([{"name":"Drop"}]),
            ..Default::default()
        };
        inv.tick(HWND::default(), Platform::Kick, false, false);
        assert!(inv.session.is_none());
        assert_eq!(inv.status()["rows"][0]["name"], "Drop");
    }

    #[test]
    fn playback_requires_advancing_video_and_does_not_imply_credit() {
        let s = session();
        let sample = json!({"time": 10, "height":160, "paused":false});
        s.observe(&sample);
        s.observe(&sample);
        assert!(!s.playback.borrow().contains("Playing"));
        s.observe(&json!({"time":14,"height":160,"paused":false}));
        assert!(s.playback.borrow().contains("160p"));
        assert!(!s.inventory.borrow().is_array());
        s.last_progress
            .set(Instant::now() - Duration::from_secs(20));
        s.observe(&Value::Null);
        assert!(s.playback.borrow().contains("Waiting"));
    }

    #[test]
    fn signed_out_player_stops_until_reset() {
        let s = session();
        s.observe(&json!({"login":true}));
        assert!(s.login_since.get().is_some());
        s.observe(&json!({"time": 0}));
        assert!(s.login_since.get().is_none());
        s.login_since
            .set(Some(Instant::now() - Duration::from_secs(15)));
        let mut player = Player {
            session: Some(s.clone()),
            needs_login: false,
            bonus: Rc::default(),
            last_status: String::new(),
        };
        player.tick(HWND::default(), Some(s.target.clone()), true);
        assert!(player.session.is_none() && player.needs_login);
        player.tick(HWND::default(), None, false);
        assert!(!player.needs_login);
    }
}
