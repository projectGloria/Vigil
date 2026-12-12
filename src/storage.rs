//! Lightweight SQLite storage for lifetime channel points and watch time.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use rusqlite::{Connection, params};

use crate::config;
use crate::platform::Platform;

/// Lifetime stats for one `(platform, channel)` pair.
#[derive(Clone, Debug)]
pub struct ChannelStats {
    pub platform: Platform,
    pub channel: String,
    pub total_points: u32,
    pub watch_secs: u64,
}

pub struct Storage {
    conn: Mutex<Connection>,
}

impl Storage {
    pub fn open() -> Result<Self, String> {
        let dir = config::data_dir().ok_or_else(|| "LOCALAPPDATA is not set".to_owned())?;
        std::fs::create_dir_all(&dir)
            .map_err(|err| format!("could not create Vigil data dir: {err}"))?;
        let path: PathBuf = dir.join("vigil.db");
        let conn = Connection::open(&path)
            .map_err(|err| format!("could not open {}: {err}", path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS channel_stats (
                 site_id INTEGER NOT NULL,
                 channel TEXT NOT NULL,
                 total_points INTEGER NOT NULL DEFAULT 0,
                 watch_secs INTEGER NOT NULL DEFAULT 0,
                 last_updated INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY (site_id, channel)
             );",
        )
        .map_err(|err| format!("could not initialize database: {err}"))?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn add_points(&self, platform: Platform, channel: &str, delta: u32) {
        if delta == 0 || channel.is_empty() {
            return;
        }
        let ch = channel.to_ascii_lowercase();
        let now = now_unix_secs();
        let conn = self.conn.lock();
        let _ = conn.execute(
            "INSERT INTO channel_stats (site_id, channel, total_points, watch_secs, last_updated)
             VALUES (?1, ?2, ?3, 0, ?4)
             ON CONFLICT(site_id, channel) DO UPDATE SET
                 total_points = channel_stats.total_points + excluded.total_points,
                 last_updated = excluded.last_updated",
            params![platform.site_id(), ch, i64::from(delta), now],
        );
    }

    pub fn add_watch_secs(&self, platform: Platform, channel: &str, delta_secs: u64) {
        if delta_secs == 0 || channel.is_empty() {
            return;
        }
        let ch = channel.to_ascii_lowercase();
        let now = now_unix_secs();
        let conn = self.conn.lock();
        let _ = conn.execute(
            "INSERT INTO channel_stats (site_id, channel, total_points, watch_secs, last_updated)
             VALUES (?1, ?2, 0, ?3, ?4)
             ON CONFLICT(site_id, channel) DO UPDATE SET
                 watch_secs = channel_stats.watch_secs + excluded.watch_secs,
                 last_updated = excluded.last_updated",
            params![platform.site_id(), ch, delta_secs as i64, now],
        );
    }

    pub fn all_stats(&self) -> Vec<ChannelStats> {
        let conn = self.conn.lock();
        let Ok(mut stmt) = conn.prepare(
            "SELECT site_id, channel, total_points, watch_secs
             FROM channel_stats
             ORDER BY total_points DESC, watch_secs DESC",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map([], |row| {
            let site_id: i32 = row.get(0)?;
            let channel: String = row.get(1)?;
            let total_points: i64 = row.get(2)?;
            let watch_secs: i64 = row.get(3)?;
            Ok((site_id, channel, total_points, watch_secs))
        }) else {
            return Vec::new();
        };
        rows.filter_map(Result::ok)
            .filter_map(|(site_id, channel, pts, secs)| {
                let platform = Platform::from_site_id(site_id)?;
                Some(ChannelStats {
                    platform,
                    channel,
                    total_points: u32::try_from(pts.max(0)).unwrap_or(u32::MAX),
                    watch_secs: u64::try_from(secs.max(0)).unwrap_or(0),
                })
            })
            .collect()
    }
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
