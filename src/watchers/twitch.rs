//! Twitch streamless HLS presence (zero-video HEAD), Spade `minute-watched` heartbeat,
//! and Channel Points bonus chest auto-claimer.

use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use rand::RngExt;
use serde_json::{Value, json};
use tracing::{debug, info, warn};

use super::{WatchEvent, WatchHealth, WatchStopReason};
use crate::auth;
use crate::config;
use crate::http;
use crate::platform::Platform;

const TWITCH_WEB_CLIENT_ID: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";
const TWITCH_ANDROID_CLIENT_ID: &str = "kd1unb4b3q4t58fwlpcbzcbnm76a8fp";
const TWITCH_TV_CLIENT_ID: &str = "ue6666qo983tsx6so1t0vnawi233wa";

const GQL_URL: &str = "https://gql.twitch.tv/gql";
const CHANNEL_POINTS_CONTEXT_HASH: &str =
    "1530a003a7d374b0380b79db0be0534f30ff46e61cffa2bc0e2468a909fbc024";
const CLAIM_COMMUNITY_POINTS_HASH: &str =
    "46aaeebe02c99afdf4fc97c7c0cba964124bf6b0af229395f1f6d1feed05b3d0";
const PLAYBACK_ACCESS_TOKEN_HASH: &str =
    "0828119ded1c13477966434e15800ff57ddacf13ba1911c129dc2200705b0712";
const DEFAULT_SPADE_URL: &str = "https://spade.twitch.tv/track";

const POLL_INTERVAL: Duration = Duration::from_secs(30);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug, PartialEq, Eq)]
pub struct ChannelContext {
    pub channel_id: String,
    pub broadcast_id: Option<String>,
    pub user_id: Option<String>,
    pub balance: Option<u32>,
    pub available_claim_id: Option<String>,
}

/// Maintains a zero-bandwidth authenticated HLS playlist session on `usher.ttvnw.net`
/// and `HEAD` pings on the lowest-bitrate/audio-only `.ts` segment so Twitch's backend
/// recognizes active media playback for watch time & channel points.
struct HlsPresence {
    channel: String,
    auth_token: String,
    device_id: String,
    variant_url: Option<String>,
}

impl HlsPresence {
    fn new(channel: String, auth_token: String, device_id: String) -> Self {
        Self {
            channel,
            auth_token,
            device_id,
            variant_url: None,
        }
    }

    /// Performs one lightweight HLS tick: resolves variant playlist if needed, fetches the
    /// tiny variant M3U8 text, and sends a `HEAD` (0 video bytes) to the latest segment.
    fn tick(&mut self) -> Result<(), String> {
        if self.variant_url.is_none() {
            self.variant_url = Some(fetch_lowest_hls_variant(
                &self.channel,
                &self.auth_token,
                &self.device_id,
            )?);
        }
        let variant = self.variant_url.clone().unwrap_or_default();
        match ping_latest_hls_segment(&variant) {
            Ok(()) => Ok(()),
            Err(err) => {
                // Playlist token may have expired — refresh once and retry.
                debug!(channel = %self.channel, %err, "HLS variant ping failed, refreshing master playlist");
                let fresh =
                    fetch_lowest_hls_variant(&self.channel, &self.auth_token, &self.device_id)?;
                let res = ping_latest_hls_segment(&fresh);
                self.variant_url = Some(fresh);
                res
            }
        }
    }
}

pub fn is_channel_live(channel: &str) -> Result<bool, String> {
    let channel_login = channel.to_ascii_lowercase();
    let Some(auth_token) = auth::global().cookie_value(Platform::Twitch, "auth-token") else {
        return Err("Twitch not signed in".to_owned());
    };
    let ctx = fetch_channel_points_context(&channel_login, &auth_token)?;
    Ok(ctx.broadcast_id.is_some())
}

pub async fn run_watch(
    channel: String,
    outbox: Sender<WatchEvent>,
    stop_when_offline: bool,
) -> WatchStopReason {
    let channel_login = channel.to_ascii_lowercase();
    let store = auth::global();
    let Some(auth_token) = store.cookie_value(Platform::Twitch, "auth-token") else {
        return WatchStopReason::AuthError;
    };
    let device_id = store
        .cookie_value(Platform::Twitch, "unique_id")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(random_hex_32);
    let play_session_id = random_hex_32();
    let ua = store
        .user_agent(Platform::Twitch)
        .unwrap_or_else(|| http::BROWSER_UA.to_owned());

    info!(channel = %channel_login, "started Twitch idle watcher");
    let _ = outbox.send(WatchEvent::Health {
        platform: Platform::Twitch,
        channel: channel_login.clone(),
        health: WatchHealth::Connecting,
        detail: None,
    });

    let ch_for_spade = channel_login.clone();
    let spade_url = tokio::task::spawn_blocking(move || resolve_spade_url(&ch_for_spade))
        .await
        .ok()
        .unwrap_or_else(|| DEFAULT_SPADE_URL.to_owned());
    debug!(channel = %channel_login, %spade_url, "resolved Twitch spade URL");

    let mut hls = HlsPresence::new(channel_login.clone(), auth_token.clone(), device_id.clone());
    let mut auth_token = auth_token;
    let mut last_balance: Option<u32> = None;
    let mut last_reported_balance: Option<u32> = None;
    let mut last_heartbeat: Option<Instant> = None;
    let mut active_sent = false;
    let mut consecutive_errors: u32 = 0;
    let mut offline_polls: u8 = 0;
    let mut last_claimed_id: Option<String> = None;
    let mut failed_claim_id: Option<String> = None;

    loop {
        if let Some(fresh_token) = auth::global().cookie_value(Platform::Twitch, "auth-token")
            && fresh_token != auth_token
        {
            auth_token = fresh_token;
            hls.auth_token = auth_token.clone();
        }
        let ch = channel_login.clone();
        let tok = auth_token.clone();
        let ctx_res = tokio::task::spawn_blocking(move || fetch_channel_points_context(&ch, &tok))
            .await
            .unwrap_or_else(|err| Err(format!("task failed: {err}")));

        let sleep_dur = match ctx_res {
            Ok(ctx) => {
                consecutive_errors = 0;
                if !active_sent {
                    active_sent = true;
                    let _ = outbox.send(WatchEvent::Health {
                        platform: Platform::Twitch,
                        channel: channel_login.clone(),
                        health: WatchHealth::Active,
                        detail: None,
                    });
                }
                if let Some(b) = ctx.balance
                    && last_reported_balance != Some(b)
                {
                    last_reported_balance = Some(b);
                    let _ = outbox.send(WatchEvent::Balance {
                        platform: Platform::Twitch,
                        channel: channel_login.clone(),
                        balance: b,
                    });
                }
                if config::current_options().auto_claim_bonus
                    && let Some(claim_id) = ctx.available_claim_id.clone()
                    && last_claimed_id.as_deref() != Some(claim_id.as_str())
                {
                    let ch = channel_login.clone();
                    let cid = ctx.channel_id.clone();
                    let tok = auth_token.clone();
                    let dev = device_id.clone();
                    let claim_id_for_call = claim_id.clone();
                    let claim_res = tokio::task::spawn_blocking(move || {
                        claim_community_points(&cid, &claim_id_for_call, &tok, &dev)
                    })
                    .await
                    .unwrap_or_else(|err| Err(format!("claim task failed: {err}")));

                    match claim_res {
                        Ok(outcome) => {
                            last_claimed_id = Some(claim_id);
                            failed_claim_id = None;
                            let (amount, total_balance) = match outcome {
                                ClaimOutcome::NewBalance(new_balance) => {
                                    let amt = match last_balance {
                                        Some(prev) if new_balance > prev => {
                                            Some(new_balance - prev)
                                        }
                                        _ => None,
                                    };
                                    last_balance = Some(new_balance);
                                    last_reported_balance = Some(new_balance);
                                    (amt, Some(new_balance))
                                }
                                ClaimOutcome::Earned(earned) => (earned, last_balance),
                            };
                            let _ = outbox.send(WatchEvent::Claimed {
                                platform: Platform::Twitch,
                                channel: ch,
                                amount,
                                total_balance,
                            });
                        }
                        Err(err) => {
                            warn!(channel = %channel_login, %err, "Twitch claim failed");
                            if failed_claim_id.as_deref() != Some(claim_id.as_str()) {
                                failed_claim_id = Some(claim_id);
                                let _ = outbox.send(WatchEvent::Log {
                                    platform: Platform::Twitch,
                                    message: format!("Bonus claim skipped on {ch}: {err}"),
                                });
                            }
                        }
                    }
                } else if let Some(b) = ctx.balance {
                    last_balance = Some(b);
                }

                // Zero-bandwidth HLS presence ping (every 30s while stream is live).
                if ctx.broadcast_id.is_some() {
                    let mut hls_local = HlsPresence {
                        channel: hls.channel.clone(),
                        auth_token: hls.auth_token.clone(),
                        device_id: hls.device_id.clone(),
                        variant_url: hls.variant_url.clone(),
                    };
                    if let Ok((res, next_variant)) = tokio::task::spawn_blocking(move || {
                        let r = hls_local.tick();
                        (r, hls_local.variant_url)
                    })
                    .await
                    {
                        hls.variant_url = next_variant;
                        if let Err(err) = res {
                            debug!(channel = %channel_login, %err, "Twitch HLS HEAD ping failed");
                        }
                    }
                }

                // Spade `minute-watched` heartbeat (every 60s).
                let should_beat = last_heartbeat
                    .map(|t| t.elapsed() >= HEARTBEAT_INTERVAL)
                    .unwrap_or(true);
                if should_beat
                    && let (Some(broadcast_id), Some(user_id)) =
                        (ctx.broadcast_id.clone(), ctx.user_id.clone())
                {
                    let spade = spade_url.clone();
                    let ch = channel_login.clone();
                    let cid = ctx.channel_id.clone();
                    let dev = device_id.clone();
                    let psid = play_session_id.clone();
                    let ua_c = ua.clone();
                    let hb_res = tokio::task::spawn_blocking(move || {
                        send_minute_watched(
                            &spade,
                            &broadcast_id,
                            &cid,
                            &ch,
                            &user_id,
                            &dev,
                            &psid,
                            &ua_c,
                        )
                    })
                    .await;
                    if let Ok(Ok(())) = hb_res {
                        last_heartbeat = Some(Instant::now());
                        let _ = outbox.send(WatchEvent::Heartbeat {
                            platform: Platform::Twitch,
                        });
                    }
                }

                if stop_when_offline {
                    if ctx.broadcast_id.is_none() {
                        offline_polls = offline_polls.saturating_add(1);
                        if offline_polls >= 2 {
                            return WatchStopReason::Offline;
                        }
                    } else {
                        offline_polls = 0;
                    }
                }

                POLL_INTERVAL
            }
            Err(err) => {
                debug!(channel = %channel_login, %err, "Twitch poll failed");
                if err.contains("HTTP 401") {
                    let _ = outbox.send(WatchEvent::Health {
                        platform: Platform::Twitch,
                        channel: channel_login.clone(),
                        health: WatchHealth::AuthError,
                        detail: Some(err),
                    });
                    return WatchStopReason::AuthError;
                }
                consecutive_errors = consecutive_errors.saturating_add(1);
                // Absorb a single transient error while active and retry quickly instead of
                // dropping to Reconnecting for a full 30s poll interval.
                if !active_sent || consecutive_errors >= 2 {
                    active_sent = false;
                    let _ = outbox.send(WatchEvent::Health {
                        platform: Platform::Twitch,
                        channel: channel_login.clone(),
                        health: WatchHealth::Reconnecting,
                        detail: Some(err),
                    });
                }
                error_retry_delay(consecutive_errors)
            }
        };

        tokio::time::sleep(sleep_dur).await;
    }
}

fn error_retry_delay(consecutive_errors: u32) -> Duration {
    match consecutive_errors {
        0 | 1 => Duration::from_secs(3),
        2 => Duration::from_secs(5),
        3 => Duration::from_secs(10),
        _ => Duration::from_secs(15),
    }
}

fn fetch_lowest_hls_variant(
    channel: &str,
    auth_token: &str,
    device_id: &str,
) -> Result<String, String> {
    let auth_header = format!("OAuth {auth_token}");
    let headers = [
        ("Client-Id", TWITCH_WEB_CLIENT_ID),
        ("Authorization", auth_header.as_str()),
        ("X-Device-Id", device_id),
        ("Origin", "https://www.twitch.tv"),
        ("Referer", "https://www.twitch.tv/"),
    ];
    let body = json!({
        "operationName": "PlaybackAccessToken",
        "variables": {
            "isLive": true,
            "login": channel,
            "isVod": false,
            "vodID": "",
            "playerType": "site",
            "platform": "web"
        },
        "extensions": {
            "persistedQuery": {
                "version": 1,
                "sha256Hash": PLAYBACK_ACCESS_TOKEN_HASH
            }
        }
    });
    let resp = http::post_json(GQL_URL, &body, &headers)?;
    let pat = resp
        .pointer("/data/streamPlaybackAccessToken")
        .ok_or_else(|| "missing streamPlaybackAccessToken".to_owned())?;
    let value = pat
        .get("value")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing playback token value".to_owned())?;
    let sig = pat
        .get("signature")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing playback token signature".to_owned())?;

    let p: u32 = rand::rng().random_range(100_000..9_999_999);
    let master_url = format!(
        "https://usher.ttvnw.net/api/channel/hls/{channel}.m3u8?allow_source=true&allow_audio_only=true&fast_bread=true&p={p}&player_backend=mediaplayer&playlist_include_framerate=true&reassignments_supported=true&sig={sig}&token={}",
        http::urlencode(value)
    );
    let master_text = http::get_text(&master_url)?;
    pick_lowest_variant_url(&master_text)
        .ok_or_else(|| "no media playlist URL in Twitch master M3U8".to_owned())
}

pub fn pick_lowest_variant_url(master_m3u8: &str) -> Option<String> {
    // Master M3U8 lists variants from highest quality down to lowest / audio_only.
    master_m3u8
        .lines()
        .map(str::trim)
        .rfind(|line| line.starts_with("https://"))
        .map(str::to_owned)
}

pub fn pick_latest_segment_url(variant_m3u8: &str) -> Option<String> {
    variant_m3u8
        .lines()
        .map(str::trim)
        .rfind(|line| line.starts_with("https://"))
        .map(str::to_owned)
}

fn ping_latest_hls_segment(variant_url: &str) -> Result<(), String> {
    let playlist = http::get_text(variant_url)?;
    let seg_url = pick_latest_segment_url(&playlist)
        .ok_or_else(|| "no segment URL in variant playlist".to_owned())?;
    let status = http::head(&seg_url, &[("Origin", "https://www.twitch.tv")])?;
    if status >= 400 {
        return Err(format!("HLS segment HEAD returned HTTP {status}"));
    }
    Ok(())
}

fn fetch_channel_points_context(channel: &str, auth_token: &str) -> Result<ChannelContext, String> {
    let auth_header = format!("OAuth {auth_token}");
    let headers = [
        ("Client-Id", TWITCH_WEB_CLIENT_ID),
        ("Authorization", auth_header.as_str()),
    ];

    let raw_body = json!({
        "query": "query($login: String!) { currentUser { id } user(login: $login) { id stream { id } channel { self { communityPoints { balance availableClaim { id } } } } } }",
        "variables": { "login": channel }
    });
    if let Ok(resp) = http::post_json(GQL_URL, &raw_body, &headers)
        && let Some(ctx) = parse_channel_points_context(&resp)
    {
        return Ok(ctx);
    }

    let persisted_body = json!({
        "operationName": "ChannelPointsContext",
        "variables": {
            "channelLogin": channel,
            "includeGoalTypes": ["CREATOR", "BOOST"]
        },
        "extensions": {
            "persistedQuery": {
                "version": 1,
                "sha256Hash": CHANNEL_POINTS_CONTEXT_HASH
            }
        }
    });

    let resp = http::post_json(GQL_URL, &persisted_body, &headers)?;
    let mut ctx = parse_channel_points_context(&resp)
        .ok_or_else(|| "missing channel data in Twitch GQL response".to_owned())?;
    if ctx.user_id.is_none() || ctx.broadcast_id.is_none() {
        let ids_body = json!({
            "query": "query($login: String!) { currentUser { id } user(login: $login) { stream { id } } }",
            "variables": { "login": channel }
        });
        if let Ok(id_resp) = http::post_json(GQL_URL, &ids_body, &headers) {
            if ctx.user_id.is_none() {
                ctx.user_id = id_resp
                    .pointer("/data/currentUser/id")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
            if ctx.broadcast_id.is_none() {
                ctx.broadcast_id = id_resp
                    .pointer("/data/user/stream/id")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
        }
    }
    Ok(ctx)
}

pub fn parse_channel_points_context(resp: &Value) -> Option<ChannelContext> {
    let data = resp.get("data")?;
    let user = data.get("community").or_else(|| data.get("user"))?;
    let channel_id = user.get("id").and_then(Value::as_str)?.to_owned();
    let broadcast_id = user
        .pointer("/stream/id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let user_id = data
        .pointer("/currentUser/id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let cp = user
        .pointer("/channel/self/communityPoints")
        .or_else(|| user.pointer("/self/communityPoints"));
    let balance = cp
        .and_then(|c| c.get("balance"))
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok());
    let available_claim_id = cp
        .and_then(|c| c.pointer("/availableClaim/id"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    Some(ChannelContext {
        channel_id,
        broadcast_id,
        user_id,
        balance,
        available_claim_id,
    })
}

enum ClaimOutcome {
    NewBalance(u32),
    Earned(Option<u32>),
}

fn claim_community_points(
    channel_id: &str,
    claim_id: &str,
    auth_token: &str,
    device_id: &str,
) -> Result<ClaimOutcome, String> {
    let auth_header = format!("OAuth {auth_token}");
    let persisted_body = json!({
        "operationName": "ClaimCommunityPoints",
        "variables": {
            "input": {
                "channelID": channel_id,
                "claimID": claim_id
            }
        },
        "extensions": {
            "persistedQuery": {
                "version": 1,
                "sha256Hash": CLAIM_COMMUNITY_POINTS_HASH
            }
        }
    });

    // Try Android & TV client IDs first (which don't enforce Kasada web integrity checks),
    // falling back to Web client ID.
    let mut last_err = String::from("claim failed");
    for client_id in [
        TWITCH_ANDROID_CLIENT_ID,
        TWITCH_TV_CLIENT_ID,
        TWITCH_WEB_CLIENT_ID,
    ] {
        let headers = [
            ("Client-Id", client_id),
            ("Authorization", auth_header.as_str()),
            ("X-Device-Id", device_id),
            ("Origin", "https://www.twitch.tv"),
            ("Referer", "https://www.twitch.tv/"),
        ];
        let resp = match http::post_json(GQL_URL, &persisted_body, &headers) {
            Ok(r) => r,
            Err(err) => {
                last_err = err;
                continue;
            }
        };
        if let Some(err) = resp
            .pointer("/data/claimCommunityPoints/error/code")
            .and_then(Value::as_str)
        {
            return Err(format!("Twitch claim error: {err}"));
        }
        if let Some(pts) = resp
            .pointer("/data/claimCommunityPoints/currentPoints")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
        {
            return Ok(ClaimOutcome::NewBalance(pts));
        }
        if resp
            .pointer("/data/claimCommunityPoints/claim/id")
            .is_some()
        {
            let earned = resp
                .pointer("/data/claimCommunityPoints/claim/pointsEarnedTotal")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok());
            return Ok(ClaimOutcome::Earned(earned));
        }
        if let Some(msg) = resp.pointer("/errors/0/message").and_then(Value::as_str) {
            last_err = format!("GQL error: {msg}");
            continue;
        }
    }
    Err(last_err)
}

fn resolve_spade_url(channel: &str) -> String {
    let page_url = format!("https://www.twitch.tv/{channel}");
    let Ok(html) = http::get_text_with_fallback(&page_url, &[("Accept", "text/html")]) else {
        return DEFAULT_SPADE_URL.to_owned();
    };
    let Some(settings_url) = extract_settings_js_url(&html) else {
        return DEFAULT_SPADE_URL.to_owned();
    };
    let Ok(js) = http::get_text(&settings_url) else {
        return DEFAULT_SPADE_URL.to_owned();
    };
    extract_spade_url_from_js(&js).unwrap_or_else(|| DEFAULT_SPADE_URL.to_owned())
}

fn extract_settings_js_url(html: &str) -> Option<String> {
    let marker = "settings.";
    let mut pos = 0;
    while let Some(rel) = html[pos..].find(marker) {
        let idx = pos + rel;
        let prefix = &html[..idx];
        if let Some(start) = prefix.rfind("https://") {
            let rest = &html[idx..];
            if let Some(end) = rest.find(".js") {
                let candidate = &html[start..idx + end + 3];
                if candidate.len() < 200 && !candidate.contains('"') {
                    return Some(candidate.to_owned());
                }
            }
        }
        pos = idx + marker.len();
    }
    None
}

fn extract_spade_url_from_js(js: &str) -> Option<String> {
    for key in ["\"spade_url\":\"", "\"spade_url\": \""] {
        if let Some(idx) = js.find(key) {
            let rest = &js[idx + key.len()..];
            if let Some(end) = rest.find('"') {
                let url = &rest[..end];
                if url.starts_with("https://") {
                    return Some(url.to_owned());
                }
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub fn build_minute_watched_form(
    broadcast_id: &str,
    channel_id: &str,
    channel: &str,
    user_id: &str,
    device_id: &str,
    play_session_id: &str,
) -> String {
    let payload = json!([{
        "event": "minute-watched",
        "properties": {
            "broadcast_id": broadcast_id,
            "channel_id": channel_id,
            "channel": channel,
            "client_id": TWITCH_WEB_CLIENT_ID,
            "device_id": device_id,
            "hidden": false,
            "live": true,
            "location": "channel",
            "logged_in": true,
            "muted": false,
            "play_session_id": play_session_id,
            "player": "site",
            "player_type": "site",
            "user_id": user_id,
        }
    }]);
    let json_bytes = serde_json::to_vec(&payload).unwrap_or_default();
    let encoded = base64_encode(&json_bytes);
    format!("data={}", http::urlencode(&encoded))
}

#[allow(clippy::too_many_arguments)]
fn send_minute_watched(
    spade_url: &str,
    broadcast_id: &str,
    channel_id: &str,
    channel: &str,
    user_id: &str,
    device_id: &str,
    play_session_id: &str,
    user_agent: &str,
) -> Result<(), String> {
    let form = build_minute_watched_form(
        broadcast_id,
        channel_id,
        channel,
        user_id,
        device_id,
        play_session_id,
    );
    let referer = format!("https://www.twitch.tv/{channel}");
    let status = http::post_raw_with_headers(
        spade_url,
        form.as_bytes(),
        "application/x-www-form-urlencoded",
        &[
            ("Origin", "https://www.twitch.tv"),
            ("Referer", referer.as_str()),
            ("User-Agent", user_agent),
        ],
    )?;
    if status >= 400 {
        return Err(format!("spade returned HTTP {status}"));
    }
    Ok(())
}

fn random_hex_32() -> String {
    let mut rng = rand::rng();
    let a: u64 = rng.random();
    let b: u64 = rng.random();
    format!("{a:016x}{b:016x}")
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_twitch_gql_context_with_claim() {
        let json = json!({
            "data": {
                "currentUser": { "id": "999" },
                "community": {
                    "id": "12345",
                    "stream": { "id": "777888" },
                    "channel": {
                        "self": {
                            "communityPoints": {
                                "balance": 1450,
                                "availableClaim": { "id": "claim-abc" }
                            }
                        }
                    }
                }
            }
        });
        let Some(ctx) = parse_channel_points_context(&json) else {
            panic!("should parse Twitch GQL context");
        };
        assert_eq!(
            ctx,
            ChannelContext {
                channel_id: "12345".into(),
                broadcast_id: Some("777888".into()),
                user_id: Some("999".into()),
                balance: Some(1450),
                available_claim_id: Some("claim-abc".into()),
            }
        );
    }

    #[test]
    fn encodes_minute_watched_form() {
        let form = build_minute_watched_form("11", "22", "shroud", "33", "dev1", "sess1");
        assert!(form.starts_with("data="));
        assert_eq!(base64_encode(b"Man"), "TWFu");
        assert_eq!(base64_encode(b"Ma"), "TWE=");
        assert_eq!(base64_encode(b"M"), "TQ==");
    }

    #[test]
    fn picks_lowest_hls_variant() {
        let m3u8 = "\
#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=6000000,VIDEO=\"chunked\"
https://video-weaver.example/1080p.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=160000,VIDEO=\"audio_only\"
https://video-weaver.example/audio_only.m3u8
";
        assert_eq!(
            pick_lowest_variant_url(m3u8).as_deref(),
            Some("https://video-weaver.example/audio_only.m3u8")
        );
    }

    #[test]
    fn escalates_and_caps_error_retry_delay() {
        assert_eq!(error_retry_delay(1), Duration::from_secs(3));
        assert_eq!(error_retry_delay(2), Duration::from_secs(5));
        assert_eq!(error_retry_delay(3), Duration::from_secs(10));
        assert_eq!(error_retry_delay(4), Duration::from_secs(15));
        assert_eq!(error_retry_delay(99), Duration::from_secs(15));
    }
}
