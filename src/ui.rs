//! Live `ratatui` TUI dashboard, plain-log (`--no-tui`) runner, and tray integration.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table};
use ratatui::{Frame, Terminal};

use crate::auth;
use crate::auth::webview::{self, LoginOutcome};
use crate::config;
use crate::platform::Platform;
use crate::storage::Storage;
use crate::tray::{self, TrayAction, TrayIcon};
use crate::watchers::{WatchEvent, WatchHealth, WatcherManager};

const MAX_LOG_LINES: usize = 120;
const FILE_RELOAD_INTERVAL: Duration = Duration::from_secs(2);
const WATCH_TIME_FLUSH_SECS: u64 = 30;

pub struct WatchOptions {
    pub no_tui: bool,
    pub start_in_tray: bool,
    pub twitch_override: Option<Vec<String>>,
    pub kick_override: Option<Vec<String>>,
    pub twitch_file: Option<PathBuf>,
    pub kick_file: Option<PathBuf>,
}

pub(crate) struct PlatformSlot {
    pub(crate) channel: String,
    pub(crate) health: WatchHealth,
    pub(crate) detail: Option<String>,
    pub(crate) balance: Option<u32>,
    pub(crate) initial_balance: Option<u32>,
    pub(crate) session_earned: u32,
    pub(crate) persisted_earned: u32,
    pub(crate) started_at: Option<Instant>,
    pub(crate) persisted_watch_secs: u64,
    pub(crate) heartbeats: u32,
    pub(crate) channels_order: Vec<String>,
    pub(crate) file_path: Option<PathBuf>,
    pub(crate) last_mtime: Option<SystemTime>,
    pub(crate) using_cli_override: bool,
    pub(crate) paused: bool,
}

impl PlatformSlot {
    fn new() -> Self {
        Self {
            channel: String::new(),
            health: WatchHealth::Idle,
            detail: None,
            balance: None,
            initial_balance: None,
            session_earned: 0,
            persisted_earned: 0,
            started_at: None,
            persisted_watch_secs: 0,
            heartbeats: 0,
            channels_order: Vec::new(),
            file_path: None,
            last_mtime: None,
            using_cli_override: false,
            paused: false,
        }
    }

    pub(crate) fn elapsed_secs(&self) -> u64 {
        if self.health == WatchHealth::Active {
            self.started_at.map(|t| t.elapsed().as_secs()).unwrap_or(0)
        } else {
            0
        }
    }
}

pub(crate) struct AppState {
    pub(crate) slots: HashMap<Platform, PlatformSlot>,
    pub(crate) logs: VecDeque<String>,
    pub(crate) storage: Option<Storage>,
    pub(crate) pending_logins: HashMap<Platform, mpsc::Receiver<LoginOutcome>>,
    pub(crate) in_tray: bool,
    pub(crate) tray: Option<TrayIcon>,
    pub(crate) relaunch_args: Vec<String>,
    pub(crate) options_path: Option<PathBuf>,
    pub(crate) options_mtime: Option<SystemTime>,
    pub(crate) last_options: config::VigilOptions,
    last_file_check: Instant,
    last_tip_update: Instant,
}

impl WatchOptions {
    fn to_relaunch_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if self.no_tui {
            args.push("--no-tui".to_owned());
        } else {
            args.push("--tui".to_owned());
        }
        if let Some(list) = self.twitch_override.as_ref() {
            args.push("--twitch".to_owned());
            args.push(list.join(","));
        }
        if let Some(list) = self.kick_override.as_ref() {
            args.push("--kick".to_owned());
            args.push(list.join(","));
        }
        if let Some(path) = self.twitch_file.as_ref() {
            args.push("--twitch-file".to_owned());
            args.push(path.to_string_lossy().into_owned());
        }
        if let Some(path) = self.kick_file.as_ref() {
            args.push("--kick-file".to_owned());
            args.push(path.to_string_lossy().into_owned());
        }
        args
    }
}

impl AppState {
    pub(crate) fn new(opts: &WatchOptions, storage: Option<Storage>) -> Self {
        let mut slots = HashMap::new();
        for platform in Platform::ALL {
            let mut slot = PlatformSlot::new();
            let cli_override = match platform {
                Platform::Twitch => opts.twitch_override.clone(),
                Platform::Kick => opts.kick_override.clone(),
            };
            let custom_file = match platform {
                Platform::Twitch => opts.twitch_file.clone(),
                Platform::Kick => opts.kick_file.clone(),
            };

            if let Some(list) = cli_override {
                slot.channels_order = list;
                slot.using_cli_override = true;
            } else if let Some(path) = custom_file {
                slot.channels_order = config::load_channels_from_path(&path).unwrap_or_default();
                slot.last_mtime = config::file_mtime(&path);
                slot.file_path = Some(path);
            } else {
                if let Ok(path) = config::ensure_channels_file(platform) {
                    slot.channels_order =
                        config::load_channels_from_path(&path).unwrap_or_default();
                    slot.last_mtime = config::file_mtime(&path);
                    slot.file_path = Some(path);
                }
            }
            slots.insert(platform, slot);
        }

        let options_path = config::ensure_options_file().ok();
        let options_mtime = options_path.as_deref().and_then(config::file_mtime);
        let last_options = config::load_options();

        Self {
            slots,
            logs: VecDeque::with_capacity(MAX_LOG_LINES),
            storage,
            pending_logins: HashMap::new(),
            in_tray: false,
            tray: None,
            relaunch_args: opts.to_relaunch_args(),
            options_path,
            options_mtime,
            last_options,
            last_file_check: Instant::now(),
            last_tip_update: Instant::now(),
        }
    }

    pub(crate) fn push_log(&mut self, msg: impl Into<String>, echo_stdout: bool) {
        let line = format!("[{}] {}", local_hms(), msg.into());
        if echo_stdout {
            println!("{line}");
        }
        if self.logs.len() >= MAX_LOG_LINES {
            self.logs.pop_front();
        }
        self.logs.push_back(line);
    }

    pub(crate) fn apply_event(&mut self, ev: WatchEvent, echo_stdout: bool) {
        match ev {
            WatchEvent::ChannelStarted { platform, channel } => {
                self.flush_watch_time(platform);
                if let Some(slot) = self.slots.get_mut(&platform) {
                    slot.channel = channel.clone();
                    slot.health = WatchHealth::Connecting;
                    slot.detail = None;
                    slot.balance = None;
                    slot.initial_balance = None;
                    slot.session_earned = 0;
                    slot.persisted_earned = 0;
                    slot.started_at = Some(Instant::now());
                    slot.persisted_watch_secs = 0;
                    slot.heartbeats = 0;
                }
                self.push_log(format!("[{platform}] Watching {channel}"), echo_stdout);
            }
            WatchEvent::Health {
                platform,
                channel,
                health,
                detail,
            } => {
                let mut should_log = false;
                if let Some(slot) = self.slots.get_mut(&platform) {
                    let changed = slot.health != health || slot.detail != detail;
                    if !channel.is_empty() {
                        slot.channel = channel.clone();
                    }
                    if health == WatchHealth::Active && slot.started_at.is_none() {
                        slot.started_at = Some(Instant::now());
                    }
                    slot.health = health;
                    slot.detail = detail.clone();
                    should_log = changed;
                }
                if should_log {
                    let ch = if channel.is_empty() {
                        String::new()
                    } else {
                        format!(" ({channel})")
                    };
                    let extra = detail.map(|d| format!(" — {d}")).unwrap_or_default();
                    self.push_log(
                        format!("[{platform}]{ch} {}{extra}", health.label()),
                        echo_stdout,
                    );
                }
            }
            WatchEvent::Balance {
                platform,
                channel,
                balance,
            } => {
                let mut gained_delta = 0u32;
                let mut session_total = 0u32;
                if let Some(slot) = self.slots.get_mut(&platform) {
                    if !channel.is_empty() {
                        slot.channel = channel.clone();
                    }
                    if slot.initial_balance.is_none() {
                        slot.initial_balance = Some(balance);
                    }
                    slot.balance = Some(balance);
                    if let Some(init) = slot.initial_balance {
                        slot.session_earned = slot.session_earned.max(balance.saturating_sub(init));
                    }
                    if slot.session_earned > slot.persisted_earned {
                        gained_delta = slot.session_earned - slot.persisted_earned;
                        slot.persisted_earned = slot.session_earned;
                    }
                    session_total = slot.session_earned;
                }
                if gained_delta > 0
                    && let Some(storage) = self.storage.as_ref()
                {
                    storage.add_points(platform, &channel, gained_delta);
                }
                let suffix = if session_total > 0 {
                    format!(" (+{session_total} session)")
                } else {
                    String::new()
                };
                self.push_log(
                    format!("[{platform}] {channel} balance: {balance}{suffix}"),
                    echo_stdout,
                );
            }
            WatchEvent::Claimed {
                platform,
                channel,
                amount,
                total_balance,
            } => {
                let mut gained_delta = 0u32;
                if let Some(slot) = self.slots.get_mut(&platform) {
                    if let Some(bal) = total_balance {
                        if slot.initial_balance.is_none() {
                            slot.initial_balance = Some(bal);
                        }
                        slot.balance = Some(bal);
                        if let Some(init) = slot.initial_balance {
                            slot.session_earned = slot.session_earned.max(bal.saturating_sub(init));
                        }
                    } else if let Some(add) = amount {
                        slot.session_earned = slot.session_earned.saturating_add(add);
                    }
                    if slot.session_earned > slot.persisted_earned {
                        gained_delta = slot.session_earned - slot.persisted_earned;
                        slot.persisted_earned = slot.session_earned;
                    }
                }
                if gained_delta > 0
                    && let Some(storage) = self.storage.as_ref()
                {
                    storage.add_points(platform, &channel, gained_delta);
                }
                let amt = amount
                    .map(|a| format!("+{a}"))
                    .unwrap_or_else(|| "bonus".into());
                let bal = total_balance
                    .map(|b| format!(" (total: {b})"))
                    .unwrap_or_default();
                self.push_log(
                    format!("[{platform}] Claimed {amt} chest on {channel}{bal}"),
                    echo_stdout,
                );
            }
            WatchEvent::Heartbeat { platform, .. } => {
                if let Some(slot) = self.slots.get_mut(&platform) {
                    slot.heartbeats = slot.heartbeats.saturating_add(1);
                }
            }
            WatchEvent::Log { platform, message } => {
                self.push_log(format!("[{platform}] {message}"), echo_stdout);
            }
        }
    }

    pub(crate) fn flush_watch_time(&mut self, platform: Platform) {
        let Some(slot) = self.slots.get_mut(&platform) else {
            return;
        };
        let elapsed = slot.elapsed_secs();
        if elapsed > slot.persisted_watch_secs
            && !slot.channel.is_empty()
            && let Some(storage) = self.storage.as_ref()
        {
            let delta = elapsed - slot.persisted_watch_secs;
            slot.persisted_watch_secs = elapsed;
            storage.add_watch_secs(platform, &slot.channel, delta);
        }
    }

    pub(crate) fn flush_all_watch_times(&mut self) {
        for platform in Platform::ALL {
            let should_flush = self.slots.get(&platform).is_some_and(|s| {
                s.elapsed_secs().saturating_sub(s.persisted_watch_secs) >= WATCH_TIME_FLUSH_SECS
            });
            if should_flush {
                self.flush_watch_time(platform);
            }
        }
    }

    pub(crate) fn check_channel_files(&mut self, watchers: &WatcherManager, echo_stdout: bool) {
        if self.last_file_check.elapsed() < FILE_RELOAD_INTERVAL {
            return;
        }
        self.last_file_check = Instant::now();

        for platform in Platform::ALL {
            let reloaded = {
                let Some(slot) = self.slots.get_mut(&platform) else {
                    continue;
                };
                if slot.using_cli_override {
                    continue;
                }
                let Some(path) = slot.file_path.as_ref() else {
                    continue;
                };
                let mtime = config::file_mtime(path);
                if mtime == slot.last_mtime {
                    continue;
                }
                slot.last_mtime = mtime;
                match config::load_channels_from_path(path) {
                    Ok(list) if list != slot.channels_order => {
                        slot.channels_order = list.clone();
                        Some(list)
                    }
                    _ => None,
                }
            };
            if let Some(list) = reloaded {
                self.push_log(
                    format!(
                        "[{platform}] Reloaded channel list ({} channel(s))",
                        list.len()
                    ),
                    echo_stdout,
                );
                watchers.set_order(platform, list);
            }
        }

        if let Some(path) = self.options_path.as_ref() {
            let mtime = config::file_mtime(path);
            if mtime != self.options_mtime {
                self.options_mtime = mtime;
                let updated = config::load_options();
                if updated != self.last_options {
                    let enabled_changed = updated.enable_twitch != self.last_options.enable_twitch
                        || updated.enable_kick != self.last_options.enable_kick;
                    self.last_options = updated;
                    self.push_log("Reloaded options.cfg", echo_stdout);
                    if enabled_changed {
                        watchers.rescan_all();
                    }
                }
            }
        }
    }

    pub(crate) fn poll_pending_logins(&mut self, watchers: &WatcherManager, echo_stdout: bool) {
        let platforms: Vec<Platform> = self.pending_logins.keys().copied().collect();
        for platform in platforms {
            let outcome = self
                .pending_logins
                .get(&platform)
                .and_then(|rx| rx.try_recv().ok());
            if let Some(outcome) = outcome {
                self.pending_logins.remove(&platform);
                match outcome {
                    LoginOutcome::SignedIn(user) => {
                        let name = user.unwrap_or_else(|| "signed in".into());
                        self.push_log(format!("[{platform}] Signed in as {name}"), echo_stdout);
                        let list = self
                            .slots
                            .get(&platform)
                            .map(|s| s.channels_order.clone())
                            .unwrap_or_default();
                        watchers.set_order(platform, list);
                    }
                    LoginOutcome::Cancelled => {
                        self.push_log(format!("[{platform}] Sign-in cancelled"), echo_stdout);
                    }
                    LoginOutcome::Failed(err) => {
                        self.push_log(format!("[{platform}] Sign-in failed: {err}"), echo_stdout);
                    }
                }
            }
        }
    }

    pub(crate) fn tray_tooltip(&self) -> String {
        let mut parts = Vec::new();
        for platform in Platform::ALL {
            if let Some(slot) = self.slots.get(&platform) {
                if slot.health == WatchHealth::Active && !slot.channel.is_empty() {
                    parts.push(format!(
                        "{}: {} (+{})",
                        platform.display_name(),
                        slot.channel,
                        slot.session_earned
                    ));
                } else {
                    parts.push(format!(
                        "{}: {}",
                        platform.display_name(),
                        slot.health.label()
                    ));
                }
            }
        }
        format!("Vigil — {}", parts.join(" | "))
    }

    pub(crate) fn maybe_update_tray_tooltip(&mut self) {
        if self.last_tip_update.elapsed() < Duration::from_secs(5) {
            return;
        }
        self.last_tip_update = Instant::now();
        if let Some(tray) = self.tray.as_ref() {
            tray.set_tooltip(self.tray_tooltip());
        }
    }
}

pub fn run_watch(opts: WatchOptions) -> Result<(), String> {
    tray::disable_background_power_throttling();
    let storage = Storage::open().ok();
    let mut state = AppState::new(&opts, storage);
    let mut watchers =
        WatcherManager::spawn().map_err(|err| format!("could not start watchers: {err}"))?;

    for platform in Platform::ALL {
        let order = state
            .slots
            .get(&platform)
            .map(|s| s.channels_order.clone())
            .unwrap_or_default();
        watchers.set_order(platform, order);
    }

    let cfg = config::current_options();
    tray::install_close_to_tray_handler(state.relaunch_args.clone());
    let start_hidden = opts.start_in_tray || cfg.start_in_tray;
    if cfg.tray_enabled || start_hidden {
        match TrayIcon::start(&state.tray_tooltip()) {
            Ok(icon) => {
                state.tray = Some(icon);
            }
            Err(err) => {
                if start_hidden {
                    eprintln!("Warning: could not start system tray ({err}); running in terminal.");
                }
            }
        }
    }

    if start_hidden {
        state.in_tray = true;
        tray::hide_console();
    }

    let result = if opts.no_tui {
        run_plain_loop(&mut state, &watchers)
    } else {
        run_tui_loop(&mut state, &watchers)
    };

    tray::mark_explicit_quit();
    for platform in Platform::ALL {
        state.flush_watch_time(platform);
    }
    watchers.shutdown();
    if state.in_tray && tray::has_console() {
        tray::show_console();
    }
    result
}

fn run_plain_loop(state: &mut AppState, watchers: &WatcherManager) -> Result<(), String> {
    if !state.in_tray {
        println!("Vigil watching (plain mode). Press Ctrl+C to stop.");
    }
    loop {
        for ev in watchers.drain_events() {
            state.apply_event(ev, !state.in_tray);
        }
        state.check_channel_files(watchers, !state.in_tray);
        state.flush_all_watch_times();
        state.maybe_update_tray_tooltip();

        if let Some(tray) = state.tray.as_ref()
            && let Some(action) = tray.try_recv()
        {
            match action {
                TrayAction::Show => {
                    if tray::has_console() {
                        tray::show_console();
                        state.in_tray = false;
                    } else if tray::spawn_visible_console(&state.relaunch_args).is_ok() {
                        break;
                    }
                }
                TrayAction::Quit => break,
            }
        }

        if event::poll(Duration::from_millis(250)).unwrap_or(false)
            && let Ok(Event::Key(key)) = event::read()
            && key.kind == KeyEventKind::Press
            && key.code == KeyCode::Char('c')
            && key.modifiers.contains(KeyModifiers::CONTROL)
        {
            break;
        }
    }
    Ok(())
}

fn run_tui_loop(state: &mut AppState, watchers: &WatcherManager) -> Result<(), String> {
    let mut terminal: Option<Terminal<CrosstermBackend<io::Stdout>>> = if !state.in_tray {
        Some(enter_tui().map_err(|err| format!("could not start TUI: {err}"))?)
    } else {
        None
    };

    state.push_log(
        "Vigil started. Edit twitch.txt / kick.txt anytime — auto-reloads live.",
        false,
    );

    let loop_res = loop {
        for ev in watchers.drain_events() {
            state.apply_event(ev, false);
        }
        state.check_channel_files(watchers, false);
        state.poll_pending_logins(watchers, false);
        state.flush_all_watch_times();
        state.maybe_update_tray_tooltip();

        if let Some(tray) = state.tray.as_ref()
            && let Some(action) = tray.try_recv()
        {
            match action {
                TrayAction::Show => {
                    if tray::has_console() {
                        tray::show_console();
                        state.in_tray = false;
                        if terminal.is_none() {
                            terminal = enter_tui().ok();
                        }
                    } else if tray::spawn_visible_console(&state.relaunch_args).is_ok() {
                        break Ok(());
                    }
                }
                TrayAction::Quit => break Ok(()),
            }
        }

        if state.in_tray {
            std::thread::sleep(Duration::from_millis(250));
            continue;
        }

        if let Some(term) = terminal.as_mut()
            && let Err(err) = term.draw(|f| draw_ui(f, state))
        {
            break Err(format!("TUI draw error: {err}"));
        }

        if event::poll(Duration::from_millis(250)).unwrap_or(false)
            && let Ok(Event::Key(key)) = event::read()
            && key.kind == KeyEventKind::Press
        {
            match key.code {
                KeyCode::Char('q') | KeyCode::Esc => break Ok(()),
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => break Ok(()),
                KeyCode::Char('r') => {
                    state.push_log("Re-scanning priority channel lists...", false);
                    watchers.rescan_all();
                }
                KeyCode::Char('t') => {
                    if let Some(term) = terminal.take() {
                        leave_tui(term);
                    }
                    // Inside Windows Terminal, hiding the ConPTY console HWND won't hide the WT
                    // window, so hand off to a detached background tray instance cleanly.
                    if std::env::var_os("WT_SESSION").is_some() {
                        state.tray = None;
                        if let Err(err) = tray::spawn_detached_tray(&state.relaunch_args) {
                            terminal = enter_tui().ok();
                            state.push_log(format!("Tray handoff failed: {err}"), false);
                            continue;
                        }
                        break Ok(());
                    }
                    if state.tray.is_none() {
                        match TrayIcon::start(&state.tray_tooltip()) {
                            Ok(icon) => state.tray = Some(icon),
                            Err(err) => {
                                terminal = enter_tui().ok();
                                state.push_log(format!("Tray unavailable: {err}"), false);
                                continue;
                            }
                        }
                    }
                    state.in_tray = true;
                    tray::hide_console();
                }
                KeyCode::Char('e') => {
                    open_list_in_editor(state, Platform::Twitch);
                }
                KeyCode::Char('k') => {
                    open_list_in_editor(state, Platform::Kick);
                }
                KeyCode::Char('o') => {
                    if let Ok(path) = config::ensure_options_file() {
                        match config::open_in_editor(&path) {
                            Ok(()) => state
                                .push_log(format!("Opened {} in Notepad", path.display()), false),
                            Err(err) => state.push_log(err, false),
                        }
                    }
                }
                KeyCode::Char('1') => {
                    start_tui_login(state, Platform::Twitch);
                }
                KeyCode::Char('2') => {
                    start_tui_login(state, Platform::Kick);
                }
                _ => {}
            }
        }
    };

    if let Some(term) = terminal {
        leave_tui(term);
    }
    loop_res
}

fn open_list_in_editor(state: &mut AppState, platform: Platform) {
    let path = state
        .slots
        .get(&platform)
        .and_then(|s| s.file_path.clone())
        .or_else(|| config::ensure_channels_file(platform).ok());
    if let Some(p) = path {
        match config::open_in_editor(&p) {
            Ok(()) => state.push_log(format!("Opened {} in Notepad", p.display()), false),
            Err(err) => state.push_log(err, false),
        }
    }
}

fn start_tui_login(state: &mut AppState, platform: Platform) {
    if state.pending_logins.contains_key(&platform) {
        return;
    }
    state.push_log(
        format!("[{platform}] Opening WebView2 sign-in window..."),
        false,
    );
    let rx = webview::spawn_login(platform);
    state.pending_logins.insert(platform, rx);
}

fn enter_tui() -> io::Result<Terminal<CrosstermBackend<io::Stdout>>> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    Terminal::new(backend)
}

fn leave_tui(mut terminal: Terminal<CrosstermBackend<io::Stdout>>) {
    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen);
    let _ = terminal.show_cursor();
}

fn draw_ui(f: &mut Frame, state: &AppState) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(6),
            Constraint::Min(6),
            Constraint::Length(3),
        ])
        .split(f.area());

    // Top status table
    let header = Row::new(vec![
        "Platform", "Account", "Channel", "Status", "Balance", "Earned", "Time", "Queue",
    ])
    .style(
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    );

    let store = auth::global();
    let rows: Vec<Row> = Platform::ALL
        .iter()
        .map(|&platform| {
            let slot = &state.slots[&platform];
            let acct = if store.is_signed_in(platform) {
                store
                    .username(platform)
                    .unwrap_or_else(|| "Signed in".into())
            } else {
                "Not signed in".into()
            };
            let ch = if slot.channel.is_empty() {
                "-".to_owned()
            } else {
                slot.channel.clone()
            };
            let (status_str, status_color) = match slot.health {
                WatchHealth::Active => ("● Active", Color::Green),
                WatchHealth::Connecting | WatchHealth::Scanning => {
                    (slot.health.label(), Color::Cyan)
                }
                WatchHealth::Waiting => ("Waiting", Color::Blue),
                WatchHealth::Reconnecting => ("Reconnecting", Color::Yellow),
                WatchHealth::AuthError => ("Auth Error", Color::Red),
                WatchHealth::Offline => ("Offline", Color::DarkGray),
                WatchHealth::Idle => ("Idle", Color::DarkGray),
            };
            let balance = slot
                .balance
                .map(format_number)
                .unwrap_or_else(|| "-".into());
            let earned = if slot.session_earned > 0 {
                format!("+{}", format_number(slot.session_earned))
            } else {
                "0".into()
            };
            let elapsed = if slot.health == WatchHealth::Active {
                format_duration(slot.elapsed_secs())
            } else {
                "-".into()
            };
            let queue = format!("{} ch", slot.channels_order.len());

            Row::new(vec![
                Cell::from(platform.display_name()).style(Style::default().fg(match platform {
                    Platform::Twitch => Color::Magenta,
                    Platform::Kick => Color::Green,
                })),
                Cell::from(acct),
                Cell::from(ch).style(Style::default().add_modifier(Modifier::BOLD)),
                Cell::from(status_str).style(Style::default().fg(status_color)),
                Cell::from(balance),
                Cell::from(earned).style(Style::default().fg(Color::LightGreen)),
                Cell::from(elapsed),
                Cell::from(queue).style(Style::default().fg(Color::DarkGray)),
            ])
        })
        .collect();

    let table = Table::new(
        rows,
        [
            Constraint::Length(10),
            Constraint::Length(16),
            Constraint::Length(18),
            Constraint::Length(14),
            Constraint::Length(11),
            Constraint::Length(9),
            Constraint::Length(9),
            Constraint::Min(8),
        ],
    )
    .header(header)
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Vigil — Idle Watcher & Auto-Claim "),
    );
    f.render_widget(table, chunks[0]);

    // Middle event log
    let visible_lines = chunks[1].height.saturating_sub(2) as usize;
    let start = state.logs.len().saturating_sub(visible_lines);
    let log_lines: Vec<Line> = state
        .logs
        .iter()
        .skip(start)
        .map(|s| Line::from(Span::raw(s.as_str())))
        .collect();
    let log_widget = Paragraph::new(log_lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Activity Log "),
    );
    f.render_widget(log_widget, chunks[1]);

    // Bottom keybind footer
    let footer = Paragraph::new(Line::from(vec![
        Span::styled(" [q] ", Style::default().fg(Color::Yellow)),
        Span::raw("Quit  "),
        Span::styled("[t] ", Style::default().fg(Color::Yellow)),
        Span::raw("Tray  "),
        Span::styled("[r] ", Style::default().fg(Color::Yellow)),
        Span::raw("Re-scan  "),
        Span::styled("[e/k] ", Style::default().fg(Color::Yellow)),
        Span::raw("Channels  "),
        Span::styled("[o] ", Style::default().fg(Color::Yellow)),
        Span::raw("Options  "),
        Span::styled("[1/2] ", Style::default().fg(Color::Yellow)),
        Span::raw("Login"),
    ]))
    .block(Block::default().borders(Borders::ALL));
    f.render_widget(footer, chunks[2]);
}

pub fn format_number(n: u32) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

pub fn format_duration(total_secs: u64) -> String {
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours}h{mins:02}m")
    } else if mins > 0 {
        format!("{mins}m{secs:02}s")
    } else {
        format!("{secs}s")
    }
}

fn local_hms() -> String {
    // SAFETY: `GetLocalTime` returns the current Windows local system time by value.
    let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!("{:02}:{:02}:{:02}", st.wHour, st.wMinute, st.wSecond)
}
