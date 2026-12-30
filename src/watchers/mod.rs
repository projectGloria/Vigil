//! Multi-platform idle-watch & auto-claim coordinator for Twitch and Kick.

pub mod kick;
pub mod twitch;

use std::collections::{HashMap, HashSet};
use std::pin::pin;
use std::sync::mpsc as std_mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rand::RngExt;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle as TaskHandle;
use tracing::{debug, error};

use crate::auth;
use crate::config;
use crate::platform::Platform;

/// Live connection/presence state for one platform slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchHealth {
    Idle,
    Scanning,
    Waiting,
    Connecting,
    Active,
    Reconnecting,
    AuthError,
    Offline,
}

impl WatchHealth {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Scanning => "Scanning",
            Self::Waiting => "Waiting",
            Self::Connecting => "Connecting",
            Self::Active => "Active",
            Self::Reconnecting => "Reconnecting",
            Self::AuthError => "Auth Error",
            Self::Offline => "Offline",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchStopReason {
    Offline,
    AuthError,
}

/// Events emitted by background watchers to the TUI / CLI logger.
#[derive(Clone, Debug)]
pub enum WatchEvent {
    ChannelStarted {
        platform: Platform,
        channel: String,
    },
    Health {
        platform: Platform,
        channel: String,
        health: WatchHealth,
        detail: Option<String>,
    },
    Balance {
        platform: Platform,
        channel: String,
        balance: u32,
    },
    Category {
        platform: Platform,
        channel: String,
        game: Option<String>,
        cover: Option<String>,
    },
    Bonus {
        channel: String,
        id: Option<String>,
        balance: u32,
    },
    Heartbeat {
        platform: Platform,
    },
    Log {
        platform: Platform,
        message: String,
    },
}

enum Cmd {
    SetOrder {
        platform: Platform,
        candidates: Vec<String>,
    },
    RescanAll,
    SetPaused {
        platform: Platform,
        paused: bool,
    },
    SetPausedAll {
        paused: bool,
    },
}

/// Owns the background tokio thread driving Twitch and Kick idle watchers.
pub struct WatcherManager {
    cmds: Option<UnboundedSender<Cmd>>,
    events: std_mpsc::Receiver<WatchEvent>,
    thread: Option<JoinHandle<()>>,
}

impl WatcherManager {
    pub fn spawn() -> std::io::Result<Self> {
        let (cmds, cmd_rx) = unbounded_channel();
        let (ev_tx, ev_rx) = std_mpsc::channel();
        let thread = thread::Builder::new()
            .name("vigil-watchers".into())
            .spawn(move || watcher_thread(cmd_rx, ev_tx))?;
        Ok(Self {
            cmds: Some(cmds),
            events: ev_rx,
            thread: Some(thread),
        })
    }

    pub fn set_order(&self, platform: Platform, candidates: Vec<String>) {
        if let Some(cmds) = self.cmds.as_ref() {
            let _ = cmds.send(Cmd::SetOrder {
                platform,
                candidates,
            });
        }
    }

    pub fn rescan_all(&self) {
        if let Some(cmds) = self.cmds.as_ref() {
            let _ = cmds.send(Cmd::RescanAll);
        }
    }

    pub fn set_paused(&self, platform: Platform, paused: bool) {
        if let Some(cmds) = self.cmds.as_ref() {
            let _ = cmds.send(Cmd::SetPaused { platform, paused });
        }
    }

    pub fn set_paused_all(&self, paused: bool) {
        if let Some(cmds) = self.cmds.as_ref() {
            let _ = cmds.send(Cmd::SetPausedAll { paused });
        }
    }

    pub fn drain_events(&self) -> Vec<WatchEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.events.try_recv() {
            out.push(ev);
        }
        out
    }

    pub fn shutdown(&mut self) {
        self.cmds = None;
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            error!("watcher thread panicked");
        }
    }
}

impl Drop for WatcherManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn watcher_thread(cmds: UnboundedReceiver<Cmd>, outbox: std_mpsc::Sender<WatchEvent>) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            error!(%err, "could not start watcher runtime");
            return;
        }
    };
    runtime.block_on(serve(cmds, outbox));
}

fn refresh_platform(
    platform: Platform,
    orders: &HashMap<Platform, Vec<String>>,
    running: &mut HashMap<Platform, TaskHandle<()>>,
    paused: &HashSet<Platform>,
    outbox: &std_mpsc::Sender<WatchEvent>,
) {
    if let Some(old) = running.remove(&platform) {
        old.abort();
    }
    if paused.contains(&platform) {
        let _ = outbox.send(WatchEvent::Health {
            platform,
            channel: String::new(),
            health: WatchHealth::Idle,
            detail: Some("Stopped".to_owned()),
        });
        return;
    }
    let opts = config::current_options();
    if !opts.is_platform_enabled(platform) {
        let _ = outbox.send(WatchEvent::Health {
            platform,
            channel: String::new(),
            health: WatchHealth::Idle,
            detail: Some("Disabled in options.cfg".to_owned()),
        });
        return;
    }
    let candidates = orders.get(&platform).cloned().unwrap_or_default();
    if !candidates.is_empty() && auth::global().is_signed_in(platform) {
        let tx = outbox.clone();
        running.insert(
            platform,
            tokio::task::spawn_local(async move {
                run_priority_watch(platform, candidates, tx).await;
            }),
        );
    } else {
        let detail = if !auth::global().is_signed_in(platform) {
            Some("Not signed in".to_owned())
        } else {
            Some("No channels configured".to_owned())
        };
        let _ = outbox.send(WatchEvent::Health {
            platform,
            channel: String::new(),
            health: WatchHealth::Idle,
            detail,
        });
    }
}

async fn serve(mut cmds: UnboundedReceiver<Cmd>, outbox: std_mpsc::Sender<WatchEvent>) {
    let tasks = tokio::task::LocalSet::new();
    tasks
        .run_until(async move {
            let mut orders: HashMap<Platform, Vec<String>> = HashMap::new();
            let mut running: HashMap<Platform, TaskHandle<()>> = HashMap::new();
            let mut paused: HashSet<Platform> = HashSet::new();

            while let Some(cmd) = cmds.recv().await {
                match cmd {
                    Cmd::SetOrder {
                        platform,
                        candidates,
                    } => {
                        orders.insert(platform, candidates);
                        refresh_platform(platform, &orders, &mut running, &paused, &outbox);
                    }
                    Cmd::RescanAll => {
                        for platform in Platform::ALL {
                            refresh_platform(platform, &orders, &mut running, &paused, &outbox);
                        }
                    }
                    Cmd::SetPaused {
                        platform,
                        paused: is_paused,
                    } => {
                        if is_paused {
                            paused.insert(platform);
                        } else {
                            paused.remove(&platform);
                        }
                        refresh_platform(platform, &orders, &mut running, &paused, &outbox);
                    }
                    Cmd::SetPausedAll { paused: is_paused } => {
                        for platform in Platform::ALL {
                            if is_paused {
                                paused.insert(platform);
                            } else {
                                paused.remove(&platform);
                            }
                            refresh_platform(platform, &orders, &mut running, &paused, &outbox);
                        }
                    }
                }
            }

            for (_, handle) in running {
                handle.abort();
            }
        })
        .await;
}

async fn probe_live(platform: Platform, channel: &str) -> Result<bool, String> {
    let ch = channel.to_owned();
    tokio::task::spawn_blocking(move || match platform {
        Platform::Twitch => twitch::is_channel_live(&ch),
        Platform::Kick => kick::is_channel_live(&ch),
    })
    .await
    .unwrap_or_else(|err| Err(format!("probe failed: {err}")))
}

async fn find_other_live_channel(
    platform: Platform,
    candidates: &[String],
    exclude: &str,
) -> Option<String> {
    let mut live_others = Vec::new();
    for candidate in candidates {
        if candidate.eq_ignore_ascii_case(exclude) {
            continue;
        }
        if matches!(probe_live(platform, candidate).await, Ok(true)) {
            live_others.push(candidate.clone());
        }
    }
    if live_others.is_empty() {
        return None;
    }
    let idx = rand::rng().random_range(0..live_others.len());
    Some(live_others.swap_remove(idx))
}

fn rand_range_secs(min_secs: u64, max_secs: u64) -> Duration {
    let hi = max_secs.max(min_secs);
    if hi == min_secs {
        return Duration::from_secs(min_secs);
    }
    Duration::from_secs(rand::rng().random_range(min_secs..=hi))
}

async fn run_priority_watch(
    platform: Platform,
    candidates: Vec<String>,
    outbox: std_mpsc::Sender<WatchEvent>,
) {
    let mut preselected: Option<String> = None;

    loop {
        let picked = if let Some(ch) = preselected.take() {
            Some(ch)
        } else {
            let _ = outbox.send(WatchEvent::Health {
                platform,
                channel: String::new(),
                health: WatchHealth::Scanning,
                detail: Some(format!("Scanning {} channel(s)...", candidates.len())),
            });

            let mut found = None;
            for candidate in &candidates {
                match probe_live(platform, candidate).await {
                    Ok(true) => {
                        found = Some(candidate.clone());
                        break;
                    }
                    Ok(false) => {
                        debug!(?platform, channel = %candidate, "candidate is offline");
                    }
                    Err(err) => {
                        debug!(?platform, channel = %candidate, %err, "candidate probe error");
                        if err.contains("HTTP 401") || err.contains("not signed in") {
                            let _ = outbox.send(WatchEvent::Health {
                                platform,
                                channel: String::new(),
                                health: WatchHealth::AuthError,
                                detail: Some(err),
                            });
                            return;
                        }
                    }
                }
            }
            found
        };

        if let Some(channel) = picked {
            let _ = outbox.send(WatchEvent::ChannelStarted {
                platform,
                channel: channel.clone(),
            });

            let outcome = watch_with_rotation(platform, &channel, &candidates, &outbox).await;
            let opts = config::current_options();
            match outcome {
                SessionOutcome::AuthError => return,
                SessionOutcome::Offline => {
                    let delay =
                        rand_range_secs(opts.offline_delay_min_secs, opts.offline_delay_max_secs);
                    let secs = delay.as_secs();
                    if secs > 0 {
                        let _ = outbox.send(WatchEvent::Log {
                            platform,
                            message: format!(
                                "{channel} went offline — waiting {secs}s before switching"
                            ),
                        });
                        let _ = outbox.send(WatchEvent::Health {
                            platform,
                            channel: String::new(),
                            health: WatchHealth::Waiting,
                            detail: Some(format!("Switching in {secs}s")),
                        });
                        tokio::time::sleep(delay).await;
                    }
                    continue;
                }
                SessionOutcome::RotateTo(next_ch) => {
                    let delay =
                        rand_range_secs(opts.rotate_delay_min_secs, opts.rotate_delay_max_secs);
                    let secs = delay.as_secs();
                    if secs > 0 {
                        let _ = outbox.send(WatchEvent::Log {
                            platform,
                            message: format!(
                                "Rotating from {channel} -> {next_ch} (waiting {secs}s)"
                            ),
                        });
                        let _ = outbox.send(WatchEvent::Health {
                            platform,
                            channel: String::new(),
                            health: WatchHealth::Waiting,
                            detail: Some(format!("Rotating to {next_ch} in {secs}s")),
                        });
                        tokio::time::sleep(delay).await;
                    } else {
                        let _ = outbox.send(WatchEvent::Log {
                            platform,
                            message: format!("Rotating from {channel} -> {next_ch}"),
                        });
                    }
                    preselected = Some(next_ch);
                    continue;
                }
            }
        }

        let opts = config::current_options();
        let retry = rand_range_secs(opts.offline_retry_min_secs, opts.offline_retry_max_secs);
        let _ = outbox.send(WatchEvent::Health {
            platform,
            channel: String::new(),
            health: WatchHealth::Offline,
            detail: Some(format!(
                "No live channels (retrying in {}s)",
                retry.as_secs()
            )),
        });
        tokio::time::sleep(retry).await;
    }
}

enum SessionOutcome {
    Offline,
    AuthError,
    RotateTo(String),
}

async fn watch_with_rotation(
    platform: Platform,
    channel: &str,
    candidates: &[String],
    outbox: &std_mpsc::Sender<WatchEvent>,
) -> SessionOutcome {
    let ch_owned = channel.to_owned();
    let tx = outbox.clone();
    let mut watch_fut = pin!(async move {
        match platform {
            Platform::Twitch => twitch::run_watch(ch_owned, tx, true).await,
            Platform::Kick => kick::run_watch(ch_owned, tx, true).await,
        }
    });

    if candidates.len() < 2 {
        return match watch_fut.await {
            WatchStopReason::Offline => SessionOutcome::Offline,
            WatchStopReason::AuthError => SessionOutcome::AuthError,
        };
    }

    loop {
        let opts = config::current_options();
        let rotate_after = if opts.random_channel_switch {
            rand_range_secs(
                opts.rotate_min_minutes.saturating_mul(60),
                opts.rotate_max_minutes.saturating_mul(60),
            )
        } else {
            // Re-check options.cfg periodically in case the user enables rotation live.
            Duration::from_secs(60)
        };
        tokio::select! {
            reason = &mut watch_fut => {
                return match reason {
                    WatchStopReason::Offline => SessionOutcome::Offline,
                    WatchStopReason::AuthError => SessionOutcome::AuthError,
                };
            }
            _ = tokio::time::sleep(rotate_after) => {
                if !config::current_options().random_channel_switch {
                    continue;
                }
                if let Some(next_ch) = find_other_live_channel(platform, candidates, channel).await {
                    return SessionOutcome::RotateTo(next_ch);
                }
                debug!(?platform, %channel, "rotation timer fired, no other live channel; staying");
            }
        }
    }
}
