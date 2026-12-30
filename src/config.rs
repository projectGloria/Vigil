//! Data directory paths and plain-text priority channel lists (`twitch.txt`, `kick.txt`).

use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

use parking_lot::RwLock;

use crate::platform::Platform;

/// All user-configurable Vigil settings loaded from `%LOCALAPPDATA%\Vigil\options.cfg`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VigilOptions {
    pub random_channel_switch: bool,
    pub rotate_min_minutes: u64,
    pub rotate_max_minutes: u64,
    pub rotate_delay_min_secs: u64,
    pub rotate_delay_max_secs: u64,
    pub offline_delay_min_secs: u64,
    pub offline_delay_max_secs: u64,
    pub offline_retry_min_secs: u64,
    pub offline_retry_max_secs: u64,
    pub auto_claim_bonus: bool,
    pub twitch_drops: bool,
    pub auto_claim_drops: bool,
    pub kick_drops: bool,
    pub enable_twitch: bool,
    pub enable_kick: bool,
    pub tray_enabled: bool,
    pub start_in_tray: bool,
    pub close_to_tray: bool,
}

impl Default for VigilOptions {
    fn default() -> Self {
        Self {
            random_channel_switch: true,
            rotate_min_minutes: 45,
            rotate_max_minutes: 120,
            rotate_delay_min_secs: 15,
            rotate_delay_max_secs: 60,
            offline_delay_min_secs: 20,
            offline_delay_max_secs: 90,
            offline_retry_min_secs: 150,
            offline_retry_max_secs: 210,
            auto_claim_bonus: true,
            twitch_drops: false,
            auto_claim_drops: false,
            kick_drops: false,
            enable_twitch: true,
            enable_kick: true,
            tray_enabled: true,
            start_in_tray: false,
            close_to_tray: true,
        }
    }
}

impl VigilOptions {
    pub fn is_platform_enabled(&self, platform: Platform) -> bool {
        match platform {
            Platform::Twitch => self.enable_twitch,
            Platform::Kick => self.enable_kick,
        }
    }

    pub fn parse(text: &str) -> Self {
        let mut opts = Self::default();
        for raw_line in text.lines() {
            let line = match raw_line.split_once('#') {
                Some((before, _)) => before.trim(),
                None => raw_line.trim(),
            };
            if line.is_empty() {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match key.as_str() {
                "random_channel_switch" => {
                    if let Some(b) = parse_bool(val) {
                        opts.random_channel_switch = b;
                    }
                }
                "rotate_min_minutes" => {
                    if let Ok(n) = val.parse::<u64>() {
                        opts.rotate_min_minutes = n.max(1);
                    }
                }
                "rotate_max_minutes" => {
                    if let Ok(n) = val.parse::<u64>() {
                        opts.rotate_max_minutes = n.max(1);
                    }
                }
                "rotate_delay_min_secs" => {
                    if let Ok(n) = val.parse::<u64>() {
                        opts.rotate_delay_min_secs = n;
                    }
                }
                "rotate_delay_max_secs" => {
                    if let Ok(n) = val.parse::<u64>() {
                        opts.rotate_delay_max_secs = n;
                    }
                }
                "offline_delay_min_secs" => {
                    if let Ok(n) = val.parse::<u64>() {
                        opts.offline_delay_min_secs = n;
                    }
                }
                "offline_delay_max_secs" => {
                    if let Ok(n) = val.parse::<u64>() {
                        opts.offline_delay_max_secs = n;
                    }
                }
                "offline_retry_min_secs" => {
                    if let Ok(n) = val.parse::<u64>() {
                        opts.offline_retry_min_secs = n.max(10);
                    }
                }
                "offline_retry_max_secs" => {
                    if let Ok(n) = val.parse::<u64>() {
                        opts.offline_retry_max_secs = n.max(10);
                    }
                }
                "twitch_drops" => {
                    if let Some(b) = parse_bool(val) {
                        opts.twitch_drops = b;
                    }
                }
                "auto_claim_drops" => {
                    if let Some(b) = parse_bool(val) {
                        opts.auto_claim_drops = b;
                    }
                }
                "kick_drops" => {
                    if let Some(b) = parse_bool(val) {
                        opts.kick_drops = b;
                    }
                }
                "auto_claim_bonus" => {
                    if let Some(b) = parse_bool(val) {
                        opts.auto_claim_bonus = b;
                    }
                }
                "enable_twitch" => {
                    if let Some(b) = parse_bool(val) {
                        opts.enable_twitch = b;
                    }
                }
                "enable_kick" => {
                    if let Some(b) = parse_bool(val) {
                        opts.enable_kick = b;
                    }
                }
                "tray_enabled" => {
                    if let Some(b) = parse_bool(val) {
                        opts.tray_enabled = b;
                    }
                }
                "start_in_tray" => {
                    if let Some(b) = parse_bool(val) {
                        opts.start_in_tray = b;
                    }
                }
                "close_to_tray" => {
                    if let Some(b) = parse_bool(val) {
                        opts.close_to_tray = b;
                    }
                }
                _ => {}
            }
        }
        // Keep min <= max for all ranges.
        if opts.rotate_max_minutes < opts.rotate_min_minutes {
            opts.rotate_max_minutes = opts.rotate_min_minutes;
        }
        if opts.rotate_delay_max_secs < opts.rotate_delay_min_secs {
            opts.rotate_delay_max_secs = opts.rotate_delay_min_secs;
        }
        if opts.offline_delay_max_secs < opts.offline_delay_min_secs {
            opts.offline_delay_max_secs = opts.offline_delay_min_secs;
        }
        if opts.offline_retry_max_secs < opts.offline_retry_min_secs {
            opts.offline_retry_max_secs = opts.offline_retry_min_secs;
        }
        opts
    }

    pub fn to_cfg_text(&self) -> String {
        format!(
            "# Vigil — Options Configuration\n\
             # Edit any value and save — Vigil reloads this file automatically while running.\n\
             #\n\
             # Boolean values accept: true / false (or 1 / 0, yes / no)\n\
             \n\
             # --- Channel Rotation (anti-suspicion) ---\n\
             # Randomly switch to another live channel in your list after a random duration.\n\
             # Set to false to stay on your highest-priority live streamer until they go offline.\n\
             random_channel_switch = {}\n\
             rotate_min_minutes = {}\n\
             rotate_max_minutes = {}\n\
             # Random pause (seconds) while switching from one live channel to another.\n\
             rotate_delay_min_secs = {}\n\
             rotate_delay_max_secs = {}\n\
             \n\
             # --- Offline / Rescan Delays ---\n\
             # Random pause (seconds) after a stream goes offline before joining the next one.\n\
             offline_delay_min_secs = {}\n\
             offline_delay_max_secs = {}\n\
             # Random pause (seconds) between scans when no channels in your list are live.\n\
             offline_retry_min_secs = {}\n\
             offline_retry_max_secs = {}\n\
             \n\
             # --- Auto-Claim & Platforms ---\n\
             # Automatically claim Twitch Channel Points bonus chests.\n\
             auto_claim_bonus = {}\n\
             # GUI only. Play Twitch muted in WebView2 for Drops (uses video bandwidth).\n\
             twitch_drops = {}\n\
             auto_claim_drops = {}\n\
             # GUI only. Monitor Kick Rewards without video playback.\n\
             kick_drops = {}\n\
             enable_twitch = {}\n\
             enable_kick = {}\n\
             \n\
             # --- System Tray & Window ---\n\
             # Keep Vigil in the Windows system tray by default.\n\
             tray_enabled = {}\n\
             # Start minimized directly in the system tray when launching Vigil.\n\
             start_in_tray = {}\n\
             # Clicking the window X button sends Vigil to the system tray instead of quitting.\n\
             close_to_tray = {}\n",
            self.random_channel_switch,
            self.rotate_min_minutes,
            self.rotate_max_minutes,
            self.rotate_delay_min_secs,
            self.rotate_delay_max_secs,
            self.offline_delay_min_secs,
            self.offline_delay_max_secs,
            self.offline_retry_min_secs,
            self.offline_retry_max_secs,
            self.auto_claim_bonus,
            self.twitch_drops,
            self.auto_claim_drops,
            self.kick_drops,
            self.enable_twitch,
            self.enable_kick,
            self.tray_enabled,
            self.start_in_tray,
            self.close_to_tray,
        )
    }
}

fn parse_bool(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

static GLOBAL_OPTIONS: OnceLock<RwLock<VigilOptions>> = OnceLock::new();

fn options_lock() -> &'static RwLock<VigilOptions> {
    GLOBAL_OPTIONS.get_or_init(|| RwLock::new(VigilOptions::default()))
}

/// Returns a snapshot of the currently loaded `options.cfg` settings.
pub fn current_options() -> VigilOptions {
    options_lock().read().clone()
}

/// Path to `%LOCALAPPDATA%\Vigil\options.cfg`.
pub fn options_file() -> Option<PathBuf> {
    Some(data_dir()?.join("options.cfg"))
}

/// Ensures `options.cfg` exists (writing defaults if missing) and returns its path.
pub fn ensure_options_file() -> Result<PathBuf, String> {
    let path = options_file().ok_or_else(|| "LOCALAPPDATA is not set".to_owned())?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("could not create config directory: {err}"))?;
    }
    if !path.exists() {
        std::fs::write(&path, VigilOptions::default().to_cfg_text())
            .map_err(|err| format!("could not create {}: {err}", path.display()))?;
    }
    Ok(path)
}

/// Loads `options.cfg` from disk into the global live options store and returns it.
pub fn load_options() -> VigilOptions {
    let Ok(path) = ensure_options_file() else {
        return current_options();
    };
    let parsed = match std::fs::read_to_string(&path) {
        Ok(text) => VigilOptions::parse(&text),
        Err(_) => VigilOptions::default(),
    };
    *options_lock().write() = parsed.clone();
    parsed
}

/// Saves `opts` to `options.cfg`, normalizing ranges, and updates the global live options store.
pub fn save_options(opts: &VigilOptions) -> Result<PathBuf, String> {
    let mut normalized = opts.clone();
    normalized.rotate_min_minutes = normalized.rotate_min_minutes.max(1);
    normalized.rotate_max_minutes = normalized
        .rotate_max_minutes
        .max(normalized.rotate_min_minutes);
    normalized.rotate_delay_max_secs = normalized
        .rotate_delay_max_secs
        .max(normalized.rotate_delay_min_secs);
    normalized.offline_delay_max_secs = normalized
        .offline_delay_max_secs
        .max(normalized.offline_delay_min_secs);
    normalized.offline_retry_min_secs = normalized.offline_retry_min_secs.max(10);
    normalized.offline_retry_max_secs = normalized
        .offline_retry_max_secs
        .max(normalized.offline_retry_min_secs);

    let path = options_file().ok_or_else(|| "LOCALAPPDATA is not set".to_owned())?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("could not create config directory: {err}"))?;
    }
    std::fs::write(&path, normalized.to_cfg_text())
        .map_err(|err| format!("could not write {}: {err}", path.display()))?;
    *options_lock().write() = normalized;
    Ok(path)
}

/// Resets `options.cfg` back to defaults.
pub fn reset_options() -> Result<PathBuf, String> {
    let path = options_file().ok_or_else(|| "LOCALAPPDATA is not set".to_owned())?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("could not create config directory: {err}"))?;
    }
    let defaults = VigilOptions::default();
    std::fs::write(&path, defaults.to_cfg_text())
        .map_err(|err| format!("could not write {}: {err}", path.display()))?;
    *options_lock().write() = defaults;
    Ok(path)
}

/// Root local data directory: `%LOCALAPPDATA%\Vigil`.
pub fn data_dir() -> Option<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA")?;
    Some(PathBuf::from(local).join("Vigil"))
}

/// Laterna's local data directory (for one-click session/channel import).
pub fn laterna_dir() -> Option<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA")?;
    Some(PathBuf::from(local).join("Laterna"))
}

/// Default `.txt` file holding a platform's priority watch order.
pub fn channels_file(platform: Platform) -> Option<PathBuf> {
    Some(data_dir()?.join(format!("{}.txt", platform.slug())))
}

/// Ensures the default `.txt` file exists with a friendly commented template.
pub fn ensure_channels_file(platform: Platform) -> Result<PathBuf, String> {
    let path = channels_file(platform).ok_or_else(|| "LOCALAPPDATA is not set".to_owned())?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("could not create config directory: {err}"))?;
    }
    if !path.exists() {
        let template = format!(
            "# Vigil — {} priority watch order\n\
             # Put one channel per line (top = highest priority).\n\
             # You can write plain usernames (shroud) or full URLs (https://{}/shroud).\n\
             # Lines starting with # are ignored. Save this file and Vigil picks it up automatically.\n\n",
            platform.display_name(),
            match platform {
                Platform::Twitch => "twitch.tv",
                Platform::Kick => "kick.com",
            }
        );
        std::fs::write(&path, template)
            .map_err(|err| format!("could not create {}: {err}", path.display()))?;
    }
    Ok(path)
}

/// Normalizes a raw user entry (username, `@handle`, or full URL) into a lowercase channel slug.
pub fn normalize_channel(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    if s.is_empty() || s.starts_with('#') {
        return None;
    }
    // Strip inline comments (`shroud # favorite`).
    if let Some((before, _)) = s.split_once('#') {
        s = before.trim();
    }
    for prefix in ["https://", "http://", "www.", "twitch.tv/", "kick.com/"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest;
        }
    }
    let s = s.trim_start_matches('@').trim_start_matches('/');
    let handle = s.split(['/', '?', '#']).next().unwrap_or("").trim();
    if handle.is_empty()
        || !handle
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    {
        return None;
    }
    Some(handle.to_ascii_lowercase())
}

/// Parses a plain-text channel list (one channel per line, `#` comments ignored, deduplicated).
pub fn parse_channels_text(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        if let Some(ch) = normalize_channel(line)
            && !out.iter().any(|existing| existing == &ch)
        {
            out.push(ch);
        }
    }
    out
}

/// Loads channels from an arbitrary `.txt` path.
pub fn load_channels_from_path(path: &Path) -> Result<Vec<String>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| format!("could not read {}: {err}", path.display()))?;
    Ok(parse_channels_text(&text))
}

/// Loads the default priority list for `platform` (creates template file if missing).
pub fn load_channels(platform: Platform) -> Vec<String> {
    let Ok(path) = ensure_channels_file(platform) else {
        return Vec::new();
    };
    load_channels_from_path(&path).unwrap_or_default()
}

/// Writes `channels` back to `platform`'s default `.txt` file, preserving a clean header.
pub fn save_channels(platform: Platform, channels: &[String]) -> Result<PathBuf, String> {
    let path = ensure_channels_file(platform)?;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# Vigil — {} priority watch order (top = highest priority)",
        platform.display_name()
    );
    let _ = writeln!(
        out,
        "# One channel per line. Lines starting with # are ignored."
    );
    out.push('\n');
    for ch in channels {
        let _ = writeln!(out, "{ch}");
    }
    std::fs::write(&path, out)
        .map_err(|err| format!("could not write {}: {err}", path.display()))?;
    Ok(path)
}

/// Adds a channel to `platform`'s `.txt` file (optionally at a 1-based position).
pub fn add_channel(
    platform: Platform,
    raw: &str,
    position: Option<usize>,
) -> Result<(String, Vec<String>), String> {
    let ch = normalize_channel(raw).ok_or_else(|| format!("invalid channel name: '{raw}'"))?;
    let mut list = load_channels(platform);
    list.retain(|existing| existing != &ch);
    match position {
        Some(pos) => {
            let idx = pos.saturating_sub(1).min(list.len());
            list.insert(idx, ch.clone());
        }
        None => list.push(ch.clone()),
    }
    save_channels(platform, &list)?;
    Ok((ch, list))
}

/// Removes a channel from `platform`'s `.txt` file.
pub fn remove_channel(platform: Platform, raw: &str) -> Result<(bool, Vec<String>), String> {
    let ch = normalize_channel(raw).ok_or_else(|| format!("invalid channel name: '{raw}'"))?;
    let mut list = load_channels(platform);
    let before = list.len();
    list.retain(|existing| existing != &ch);
    let removed = list.len() < before;
    if removed {
        save_channels(platform, &list)?;
    }
    Ok((removed, list))
}

/// Returns the modification timestamp of a path, if readable.
pub fn file_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

/// Opens a file in Windows Notepad / default text editor.
pub fn open_in_editor(path: &Path) -> Result<(), String> {
    std::process::Command::new("notepad.exe")
        .arg(path)
        .spawn()
        .map_err(|err| format!("could not launch notepad.exe: {err}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_handles_and_urls() {
        assert_eq!(normalize_channel("Shroud"), Some("shroud".into()));
        assert_eq!(normalize_channel("@xQc"), Some("xqc".into()));
        assert_eq!(
            normalize_channel("https://www.twitch.tv/Summit1g?ref=1"),
            Some("summit1g".into())
        );
        assert_eq!(
            normalize_channel("https://kick.com/trainwreckstv # main"),
            Some("trainwreckstv".into())
        );
        assert_eq!(normalize_channel("# comment line"), None);
        assert_eq!(normalize_channel("   "), None);
    }

    #[test]
    fn parses_deduplicated_priority_list() {
        let input = "\
# My priority list
https://www.twitch.tv/Shroud
summit1g
shroud
@tarik # fps
";
        assert_eq!(
            parse_channels_text(input),
            vec!["shroud", "summit1g", "tarik"]
        );
    }

    #[test]
    fn twitch_drops_requires_opt_in() {
        assert!(!VigilOptions::parse("").auto_claim_drops);
        let auto = VigilOptions::parse("auto_claim_drops = yes");
        assert!(VigilOptions::parse(&auto.to_cfg_text()).auto_claim_drops);
        assert!(!VigilOptions::parse("").kick_drops);
        let kick = VigilOptions::parse("kick_drops = true");
        assert!(VigilOptions::parse(&kick.to_cfg_text()).kick_drops);
        assert!(!kick.twitch_drops);
        assert!(!VigilOptions::parse("").twitch_drops);
        let enabled = VigilOptions::parse("twitch_drops = yes");
        assert!(VigilOptions::parse(&enabled.to_cfg_text()).twitch_drops);
    }

    #[test]
    fn parses_options_cfg_and_clamps_ranges() {
        let cfg = "\
# custom test
random_channel_switch = false
rotate_min_minutes = 90
rotate_max_minutes = 30 # smaller than min -> clamped to 90
offline_delay_min_secs = 5
offline_delay_max_secs = 15
auto_claim_bonus = no
close_to_tray = 0
";
        let opts = VigilOptions::parse(cfg);
        assert!(!opts.random_channel_switch);
        assert_eq!(opts.rotate_min_minutes, 90);
        assert_eq!(opts.rotate_max_minutes, 90);
        assert_eq!(opts.offline_delay_min_secs, 5);
        assert_eq!(opts.offline_delay_max_secs, 15);
        assert!(!opts.auto_claim_bonus);
        assert!(!opts.close_to_tray);
        assert!(opts.tray_enabled);
    }
}
