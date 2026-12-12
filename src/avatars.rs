//! Background-fetched, in-memory cache of channel profile picture URLs.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::thread;

use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::http;
use crate::platform::Platform;

const TWITCH_WEB_CLIENT_ID: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";

#[derive(Clone)]
enum Entry {
    Pending,
    Ready(Option<String>),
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
    if channel.is_empty() {
        return None;
    }
    let k = key(platform, channel);
    {
        let mut map = cache().lock();
        match map.get(&k) {
            Some(Entry::Ready(url)) => return url.clone(),
            Some(Entry::Pending) => return None,
            None => {
                map.insert(k.clone(), Entry::Pending);
            }
        }
    }
    let ch = channel.to_ascii_lowercase();
    let spawned = thread::Builder::new()
        .name("vigil-avatar".into())
        .spawn(move || {
            let url = fetch(platform, &ch).ok().flatten();
            cache().lock().insert(k, Entry::Ready(url));
        });
    if spawned.is_err() {
        cache()
            .lock()
            .insert(key(platform, channel), Entry::Ready(None));
    }
    None
}

fn fetch(platform: Platform, channel: &str) -> Result<Option<String>, String> {
    match platform {
        Platform::Twitch => fetch_twitch(channel),
        Platform::Kick => fetch_kick(channel),
    }
}

fn fetch_twitch(channel: &str) -> Result<Option<String>, String> {
    let body = json!({
        "query": "query($login:String!){user(login:$login){profileImageURL(width:150)}}",
        "variables": { "login": channel },
    });
    let resp = http::post_json(
        "https://gql.twitch.tv/gql",
        &body,
        &[("Client-Id", TWITCH_WEB_CLIENT_ID)],
    )?;
    Ok(resp
        .pointer("/data/user/profileImageURL")
        .and_then(Value::as_str)
        .map(str::to_owned))
}

fn fetch_kick(channel: &str) -> Result<Option<String>, String> {
    let url = format!("https://kick.com/api/v2/channels/{channel}");
    let bytes = http::get_bytes_with_fallback(&url, &[("Accept", "application/json")])?;
    let val: Value = serde_json::from_slice(&bytes).map_err(|err| format!("Kick JSON: {err}"))?;
    Ok(val
        .pointer("/user/profile_pic")
        .or_else(|| val.get("profile_pic"))
        .and_then(Value::as_str)
        .map(str::to_owned))
}
