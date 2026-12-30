//! Shared in-memory cache of public channel and account profiles.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::thread;

use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::http;
use crate::platform::Platform;

const TWITCH_WEB_CLIENT_ID: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";

#[derive(Clone, Default)]
pub struct Profile {
    pub display_name: Option<String>,
    pub image: Option<String>,
}

enum Entry {
    Pending,
    Ready(Profile),
}

fn cache() -> &'static Mutex<HashMap<String, Entry>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Entry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn key(platform: Platform, channel: &str) -> String {
    format!("{}:{}", platform.slug(), channel.to_ascii_lowercase())
}

/// Returns the cached avatar URL (if known) and kicks off a background fetch on first request.
pub fn get_or_request(platform: Platform, channel: &str) -> Option<String> {
    profile(platform, channel).image
}

pub fn profile(platform: Platform, channel: &str) -> Profile {
    if channel.is_empty() {
        return Profile::default();
    }
    let k = key(platform, channel);
    {
        let mut map = cache().lock();
        match map.get(&k) {
            Some(Entry::Ready(profile)) => return profile.clone(),
            Some(Entry::Pending) => return Profile::default(),
            None => {
                map.insert(k.clone(), Entry::Pending);
            }
        }
    }
    let ch = channel.to_ascii_lowercase();
    let spawned = thread::Builder::new()
        .name("vigil-avatar".into())
        .spawn(move || {
            let profile = fetch(platform, &ch).unwrap_or_default();
            cache().lock().insert(k, Entry::Ready(profile));
        });
    if spawned.is_err() {
        cache()
            .lock()
            .insert(key(platform, channel), Entry::Ready(Profile::default()));
    }
    Profile::default()
}

fn fetch(platform: Platform, channel: &str) -> Result<Profile, String> {
    match platform {
        Platform::Twitch => fetch_twitch(channel),
        Platform::Kick => fetch_kick(channel),
    }
}

fn fetch_twitch(channel: &str) -> Result<Profile, String> {
    let body = json!({
        "query": "query($login:String!){user(login:$login){displayName profileImageURL(width:150)}}",
        "variables": { "login": channel },
    });
    let resp = http::post_json(
        "https://gql.twitch.tv/gql",
        &body,
        &[("Client-Id", TWITCH_WEB_CLIENT_ID)],
    )?;
    let user = &resp["data"]["user"];
    Ok(Profile {
        display_name: user["displayName"].as_str().map(str::to_owned),
        image: user["profileImageURL"].as_str().map(str::to_owned),
    })
}

fn fetch_kick(channel: &str) -> Result<Profile, String> {
    let url = format!("https://kick.com/api/v2/channels/{channel}");
    let bytes = http::get_bytes_with_fallback(&url, &[("Accept", "application/json")])?;
    let val: Value = serde_json::from_slice(&bytes).map_err(|err| format!("Kick JSON: {err}"))?;
    Ok(Profile {
        display_name: val
            .pointer("/user/username")
            .and_then(Value::as_str)
            .map(str::to_owned),
        image: val
            .pointer("/user/profile_pic")
            .or_else(|| val.get("profile_pic"))
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}
