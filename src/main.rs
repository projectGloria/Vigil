//! Vigil — Lightweight CLI/TUI idle-watcher and channel points auto-claimer for Twitch & Kick.

#![windows_subsystem = "windows"]

mod auth;
mod avatars;
mod config;
mod gui;
mod http;
mod platform;
mod storage;
mod tray;
mod ui;
mod watchers;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use crate::auth::webview::LoginOutcome;
use crate::platform::Platform;
use crate::storage::Storage;
use crate::ui::{WatchOptions, format_duration, format_number};

#[derive(Parser)]
#[command(
    name = "vigil",
    version,
    about = "Lightweight Desktop GUI, TUI, and CLI idle-watcher & channel points auto-claimer for Twitch and Kick"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Start idle-watching Twitch and Kick in priority order (default command)
    Watch {
        /// Use the interactive terminal TUI instead of the desktop GUI
        #[arg(long)]
        tui: bool,
        /// Plain timestamped log output instead of the desktop GUI or TUI
        #[arg(long)]
        no_tui: bool,
        /// Start minimized directly in the Windows system tray
        #[arg(long)]
        tray: bool,
        /// Override Twitch channel(s) for this run (comma-separated, highest priority first)
        #[arg(long, value_delimiter = ',')]
        twitch: Option<Vec<String>>,
        /// Override Kick channel(s) for this run (comma-separated, highest priority first)
        #[arg(long, value_delimiter = ',')]
        kick: Option<Vec<String>>,
        /// Read Twitch priority watch order from a custom .txt file
        #[arg(long)]
        twitch_file: Option<PathBuf>,
        /// Read Kick priority watch order from a custom .txt file
        #[arg(long)]
        kick_file: Option<PathBuf>,
    },
    /// Manage Twitch and Kick account sign-in
    Auth {
        #[command(subcommand)]
        action: AuthAction,
    },
    /// Manage plain-text priority channel lists (twitch.txt / kick.txt)
    Channels {
        #[command(subcommand)]
        action: ChannelsAction,
    },
    /// View or edit options.cfg
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Show lifetime points earned and watch time per channel
    Stats,
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Open options.cfg in Notepad
    Edit,
    /// Print the path to options.cfg
    Path,
    /// Show current parsed options
    Show,
    /// Reset options.cfg back to default values
    Reset,
}

#[derive(Subcommand)]
enum AuthAction {
    /// Sign in to Twitch or Kick via a lightweight WebView2 popup
    Login { platform: Platform },
    /// Import existing signed-in Twitch/Kick accounts from Laterna
    ImportLaterna,
    /// Show current sign-in status
    Status,
    /// Sign out and delete stored DPAPI credentials
    Logout { platform: Platform },
}

#[derive(Subcommand)]
enum ChannelsAction {
    /// Print configured priority channel list(s)
    List { platform: Option<Platform> },
    /// Add a channel (username or full URL) to the priority list
    Add {
        platform: Platform,
        channel: String,
        /// Optional 1-based priority position (1 = highest priority)
        #[arg(long)]
        pos: Option<usize>,
    },
    /// Remove a channel from the priority list
    Remove { platform: Platform, channel: String },
    /// Open twitch.txt or kick.txt in Notepad for easy editing
    Edit { platform: Platform },
    /// Import channels from a .txt file (one channel per line)
    Import { platform: Platform, file: PathBuf },
    /// Print the paths to twitch.txt and kick.txt
    Path,
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            tray::attach_parent_console();
            err.exit();
        }
    };
    match &cli.command {
        None => {}
        Some(Commands::Watch {
            tui, no_tui, tray, ..
        }) => {
            if (*tui || *no_tui) && !tray {
                tray::attach_parent_console();
                if !tray::has_console() {
                    tray::allocate_console();
                }
            }
        }
        Some(_) => tray::attach_parent_console(),
    }

    let filter = EnvFilter::try_from_env("VIGIL_LOG").unwrap_or_else(|_| EnvFilter::new("warn"));
    if let Some(log_path) = config::data_dir().map(|d| {
        let _ = std::fs::create_dir_all(&d);
        d.join("vigil.log")
    }) && let Ok(file) = std::fs::File::create(&log_path)
    {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(file))
            .try_init();
    }

    auth::global().load_all();
    config::load_options();

    let result = match cli.command {
        None => gui::run_gui(WatchOptions {
            no_tui: false,
            start_in_tray: false,
            twitch_override: None,
            kick_override: None,
            twitch_file: None,
            kick_file: None,
        }),
        Some(Commands::Watch {
            tui,
            no_tui,
            tray,
            twitch,
            kick,
            twitch_file,
            kick_file,
        }) => {
            let opts = WatchOptions {
                no_tui,
                start_in_tray: tray,
                twitch_override: twitch.map(|v| {
                    v.iter()
                        .filter_map(|s| config::normalize_channel(s))
                        .collect()
                }),
                kick_override: kick.map(|v| {
                    v.iter()
                        .filter_map(|s| config::normalize_channel(s))
                        .collect()
                }),
                twitch_file,
                kick_file,
            };
            if tui || no_tui {
                gui::run_console(opts)
            } else {
                gui::run_gui(opts)
            }
        }
        Some(Commands::Auth { action }) => handle_auth(action),
        Some(Commands::Channels { action }) => handle_channels(action),
        Some(Commands::Config { action }) => handle_config(action),
        Some(Commands::Stats) => handle_stats(),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!("{err}");
            eprintln!("Error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn handle_auth(action: AuthAction) -> Result<(), String> {
    let store = auth::global();
    match action {
        AuthAction::Login { platform } => {
            println!("Opening {} sign-in window...", platform.display_name());
            match auth::webview::login_blocking(platform) {
                LoginOutcome::SignedIn(user) => {
                    let verified = store.verify_and_refresh_username(platform).or(user);
                    match verified {
                        Some(name) => {
                            println!("Signed in to {} as {name}.", platform.display_name())
                        }
                        None => println!("Signed in to {}.", platform.display_name()),
                    }
                    Ok(())
                }
                LoginOutcome::Cancelled => {
                    println!("Sign-in cancelled.");
                    Ok(())
                }
                LoginOutcome::Failed(err) => Err(err),
            }
        }
        AuthAction::ImportLaterna => {
            let imported = store.import_from_laterna()?;
            if imported.is_empty() {
                println!("No Twitch or Kick sessions found in Laterna.");
            } else {
                for (platform, user) in imported {
                    let name = store
                        .verify_and_refresh_username(platform)
                        .or(user)
                        .unwrap_or_else(|| "signed in".into());
                    println!("Imported {} ({name}).", platform.display_name());
                }
            }
            Ok(())
        }
        AuthAction::Status => {
            for platform in Platform::ALL {
                if store.is_signed_in(platform) {
                    let name = store
                        .username(platform)
                        .unwrap_or_else(|| "Signed in".into());
                    println!("{:<8} Signed in ({name})", platform.display_name());
                } else {
                    println!("{:<8} Not signed in", platform.display_name());
                }
            }
            Ok(())
        }
        AuthAction::Logout { platform } => {
            store.sign_out(platform)?;
            println!("Signed out of {}.", platform.display_name());
            Ok(())
        }
    }
}

fn handle_channels(action: ChannelsAction) -> Result<(), String> {
    match action {
        ChannelsAction::List { platform } => {
            let targets: Vec<Platform> = match platform {
                Some(p) => vec![p],
                None => Platform::ALL.to_vec(),
            };
            for p in targets {
                let path = config::ensure_channels_file(p)?;
                let list = config::load_channels(p);
                println!("{} ({}):", p.display_name(), path.display());
                if list.is_empty() {
                    println!(
                        "  (empty — add channels with `vigil channels add {} <name>` or edit the .txt file)",
                        p.slug()
                    );
                } else {
                    for (i, ch) in list.iter().enumerate() {
                        println!("  {}. {ch}", i + 1);
                    }
                }
            }
            Ok(())
        }
        ChannelsAction::Add {
            platform,
            channel,
            pos,
        } => {
            let (ch, list) = config::add_channel(platform, &channel, pos)?;
            println!(
                "Added '{ch}' to {} ({} channel(s) total).",
                platform.display_name(),
                list.len()
            );
            Ok(())
        }
        ChannelsAction::Remove { platform, channel } => {
            let (removed, list) = config::remove_channel(platform, &channel)?;
            if removed {
                println!(
                    "Removed '{channel}' from {} ({} remaining).",
                    platform.display_name(),
                    list.len()
                );
            } else {
                println!("'{channel}' was not in {}'s list.", platform.display_name());
            }
            Ok(())
        }
        ChannelsAction::Edit { platform } => {
            let path = config::ensure_channels_file(platform)?;
            println!("Opening {}...", path.display());
            config::open_in_editor(&path)
        }
        ChannelsAction::Import { platform, file } => {
            let imported = config::load_channels_from_path(&file)?;
            let dest = config::save_channels(platform, &imported)?;
            println!(
                "Imported {} channel(s) into {} ({}).",
                imported.len(),
                platform.display_name(),
                dest.display()
            );
            Ok(())
        }
        ChannelsAction::Path => {
            for p in Platform::ALL {
                let path = config::ensure_channels_file(p)?;
                println!("{:<8} {}", p.display_name(), path.display());
            }
            Ok(())
        }
    }
}

fn handle_config(action: ConfigAction) -> Result<(), String> {
    match action {
        ConfigAction::Edit => {
            let path = config::ensure_options_file()?;
            println!("Opening {}...", path.display());
            config::open_in_editor(&path)
        }
        ConfigAction::Path => {
            let path = config::ensure_options_file()?;
            println!("{}", path.display());
            Ok(())
        }
        ConfigAction::Show => {
            let path = config::ensure_options_file()?;
            let opts = config::load_options();
            println!("Config file: {}\n", path.display());
            print!("{}", opts.to_cfg_text());
            Ok(())
        }
        ConfigAction::Reset => {
            let path = config::reset_options()?;
            println!("Reset {} to default options.", path.display());
            Ok(())
        }
    }
}

fn handle_stats() -> Result<(), String> {
    let storage = Storage::open()?;
    let stats = storage.all_stats();
    if stats.is_empty() {
        println!("No watch stats recorded yet. Run `vigil watch` to start earning points.");
        return Ok(());
    }
    println!(
        "{:<8} {:<20} {:>12} {:>12}",
        "Platform", "Channel", "Points", "Watch Time"
    );
    println!("{}", "-".repeat(56));
    let mut total_pts: u64 = 0;
    let mut total_secs: u64 = 0;
    for row in &stats {
        total_pts += u64::from(row.total_points);
        total_secs += row.watch_secs;
        println!(
            "{:<8} {:<20} {:>12} {:>12}",
            row.platform.display_name(),
            row.channel,
            format_number(row.total_points),
            format_duration(row.watch_secs)
        );
    }
    println!("{}", "-".repeat(56));
    println!(
        "{:<29} {:>12} {:>12}",
        "Total",
        format_number(u32::try_from(total_pts).unwrap_or(u32::MAX)),
        format_duration(total_secs)
    );
    Ok(())
}
