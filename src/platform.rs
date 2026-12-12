//! Supported streaming platforms for Vigil (Twitch and Kick).

use std::fmt;
use std::str::FromStr;

use clap::ValueEnum;

/// Supported streaming platforms.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, ValueEnum)]
pub enum Platform {
    Twitch,
    Kick,
}

impl Platform {
    pub const ALL: [Self; 2] = [Self::Twitch, Self::Kick];

    pub const fn slug(self) -> &'static str {
        match self {
            Self::Twitch => "twitch",
            Self::Kick => "kick",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Twitch => "Twitch",
            Self::Kick => "Kick",
        }
    }

    /// Stable numeric ID matching Laterna's SQLite schema.
    pub const fn site_id(self) -> i32 {
        match self {
            Self::Twitch => 1,
            Self::Kick => 2,
        }
    }

    pub const fn from_site_id(id: i32) -> Option<Self> {
        match id {
            1 => Some(Self::Twitch),
            2 => Some(Self::Kick),
            _ => None,
        }
    }

    pub fn from_slug(slug: &str) -> Option<Self> {
        match slug.trim().to_ascii_lowercase().as_str() {
            "twitch" => Some(Self::Twitch),
            "kick" => Some(Self::Kick),
            _ => None,
        }
    }

    pub const fn login_url(self) -> &'static str {
        match self {
            Self::Twitch => "https://www.twitch.tv/login",
            Self::Kick => "https://kick.com/",
        }
    }

    pub const fn cookie_query_urls(self) -> &'static [&'static str] {
        match self {
            Self::Twitch => &["https://www.twitch.tv"],
            Self::Kick => &["https://kick.com"],
        }
    }
}

impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.display_name())
    }
}

impl FromStr for Platform {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_slug(s)
            .ok_or_else(|| format!("unknown platform '{s}' (expected twitch or kick)"))
    }
}
