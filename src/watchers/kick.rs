//! Kick watch presence and channel points watcher via pure-Rust viewer WebSocket.

use std::io::ErrorKind;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tracing::{debug, info, warn};
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Error as WsError, Message};

use super::{WatchEvent, WatchHealth, WatchStopReason};
use crate::auth;
use crate::http;
use crate::platform::Platform;

const KICK_CLIENT_TOKEN: &str = "e1393935a959b4020a4491574f6490129f678acdaa92760471263db43487f823";
const PING_INTERVAL: Duration = Duration::from_secs(15);
const PONG_TIMEOUT: Duration = Duration::from_secs(50);
const HANDSHAKE_INTERVAL: Duration = Duration::from_secs(120);
const USER_EVENT_INTERVAL: Duration = Duration::from_secs(60);
const POINTS_POLL_INTERVAL: Duration = Duration::from_secs(60);
const LIVE_CHECK_INTERVAL: Duration = Duration::from_secs(180);
const SOCKET_READ_TIMEOUT: Duration = Duration::from_secs(1);
const SOCKET_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const RECONNECT_MAX_BACKOFF_SECS: u64 = 15;

struct KickChannelMeta {
    game: Option<String>,
    cover: Option<String>,
    channel_id: u64,
    livestream_id: Option<u64>,
}

struct KickAuthHeaders {
    cookie: String,
    bearer: String,
    xsrf: String,
    ua: String,
}

fn load_kick_auth() -> KickAuthHeaders {
    let store = auth::global();
    let cookie = store.cookie_header(Platform::Kick).unwrap_or_default();
    let bearer = store
        .cookie_value(Platform::Kick, "session_token")
        .filter(|v| !v.is_empty())
        .map(|v| format!("Bearer {}", http::urldecode(&v)))
        .unwrap_or_default();
    let xsrf = store
        .cookie_value(Platform::Kick, "XSRF-TOKEN")
        .map(|v| http::urldecode(&v))
        .unwrap_or_default();
    let ua = store
        .user_agent(Platform::Kick)
        .unwrap_or_else(|| http::BROWSER_UA.to_owned());
    KickAuthHeaders {
        cookie,
        bearer,
        xsrf,
        ua,
    }
}

struct KickWsGuard {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for KickWsGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct AuxPollGuard {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for AuxPollGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub fn is_channel_live(slug: &str) -> Result<bool, String> {
    let slug = slug.to_ascii_lowercase();
    if !auth::global().is_signed_in(Platform::Kick) {
        return Err("Kick not signed in".to_owned());
    }
    let creds = load_kick_auth();
    let meta = fetch_channel_meta(&slug, &creds.cookie, &creds.bearer)?;
    Ok(meta.livestream_id.is_some())
}

pub async fn run_watch(
    channel: String,
    outbox: Sender<WatchEvent>,
    stop_when_offline: bool,
) -> WatchStopReason {
    let slug = channel.to_ascii_lowercase();
    if !auth::global().is_signed_in(Platform::Kick) {
        return WatchStopReason::AuthError;
    }

    info!(channel = %slug, "started pure-Rust Kick idle watcher");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_worker = Arc::clone(&stop);
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let thread = thread::Builder::new()
        .name(format!("kick-ws-{slug}"))
        .spawn(move || {
            let reason = run_ws_loop(&slug, outbox, &stop_worker, stop_when_offline);
            let _ = done_tx.send(reason);
        })
        .ok();
    let _guard = KickWsGuard { stop, thread };

    if stop_when_offline {
        done_rx.await.unwrap_or(WatchStopReason::Offline)
    } else {
        std::future::pending::<WatchStopReason>().await
    }
}

fn fetch_initial_channel_meta(slug: &str, stop: &AtomicBool) -> Result<KickChannelMeta, String> {
    let mut last_err = String::from("could not resolve Kick channel metadata");
    for attempt in 0..3u64 {
        if stop.load(Ordering::Relaxed) {
            return Err("stopped".to_owned());
        }
        let creds = load_kick_auth();
        match fetch_channel_meta(slug, &creds.cookie, &creds.bearer) {
            Ok(meta) => return Ok(meta),
            Err(err) => {
                last_err = err;
                if attempt < 2 {
                    sleep_interruptible(Duration::from_secs(2 * (attempt + 1)), stop);
                }
            }
        }
    }
    Err(last_err)
}

fn spawn_aux_poller(
    slug: String,
    outbox: Sender<WatchEvent>,
    ws_stop: Arc<AtomicBool>,
    livestream_id: Arc<AtomicU64>,
    went_offline: Arc<AtomicBool>,
    stop_when_offline: bool,
) -> AuxPollGuard {
    let poll_stop = Arc::new(AtomicBool::new(false));
    let poll_stop_worker = Arc::clone(&poll_stop);
    let thread = thread::Builder::new()
        .name(format!("kick-poll-{slug}"))
        .spawn(move || {
            let mut last_balance: Option<u32> = None;
            let mut last_points_poll: Option<Instant> = None;
            let mut last_live_check = Instant::now();

            while !poll_stop_worker.load(Ordering::Relaxed) && !ws_stop.load(Ordering::Relaxed) {
                if last_points_poll
                    .map(|t| t.elapsed() >= POINTS_POLL_INTERVAL)
                    .unwrap_or(true)
                {
                    last_points_poll = Some(Instant::now());
                    let creds = load_kick_auth();
                    if let Some(bal) =
                        poll_kick_balance(&slug, &creds.cookie, &creds.bearer, &creds.xsrf)
                        && last_balance != Some(bal)
                    {
                        last_balance = Some(bal);
                        let _ = outbox.send(WatchEvent::Balance {
                            platform: Platform::Kick,
                            channel: slug.clone(),
                            balance: bal,
                        });
                    }
                }

                if last_live_check.elapsed() >= LIVE_CHECK_INTERVAL {
                    last_live_check = Instant::now();
                    let creds = load_kick_auth();
                    if let Ok(meta) = fetch_channel_meta(&slug, &creds.cookie, &creds.bearer) {
                        let _ = outbox.send(WatchEvent::Category {
                            platform: Platform::Kick,
                            channel: slug.clone(),
                            game: meta.game,
                            cover: meta.cover,
                        });
                        if !stop_when_offline {
                            continue;
                        }
                        match meta.livestream_id {
                            Some(id) => livestream_id.store(id, Ordering::Relaxed),
                            None => {
                                went_offline.store(true, Ordering::Relaxed);
                                break;
                            }
                        }
                    }
                }

                sleep_interruptible_dual(Duration::from_secs(1), &poll_stop_worker, &ws_stop);
            }
        })
        .ok();
    AuxPollGuard {
        stop: poll_stop,
        thread,
    }
}

fn next_reconnect_backoff_secs(current: u64) -> u64 {
    (current.max(1) * 2).min(RECONNECT_MAX_BACKOFF_SECS)
}

fn run_ws_loop(
    slug: &str,
    outbox: Sender<WatchEvent>,
    stop: &Arc<AtomicBool>,
    stop_when_offline: bool,
) -> WatchStopReason {
    let _ = outbox.send(WatchEvent::Health {
        platform: Platform::Kick,
        channel: slug.to_owned(),
        health: WatchHealth::Connecting,
        detail: None,
    });

    let meta = match fetch_initial_channel_meta(slug, stop) {
        Ok(m) => m,
        Err(err) => {
            if stop.load(Ordering::Relaxed) {
                return WatchStopReason::Offline;
            }
            warn!(channel = %slug, %err, "could not resolve Kick channel metadata");
            let _ = outbox.send(WatchEvent::Health {
                platform: Platform::Kick,
                channel: slug.to_owned(),
                health: WatchHealth::Reconnecting,
                detail: Some(err),
            });
            return WatchStopReason::Offline;
        }
    };
    if stop_when_offline && meta.livestream_id.is_none() {
        return WatchStopReason::Offline;
    }
    let _ = outbox.send(WatchEvent::Category {
        platform: Platform::Kick,
        channel: slug.into(),
        game: meta.game,
        cover: meta.cover,
    });
    let channel_id = meta.channel_id;
    let livestream_id = Arc::new(AtomicU64::new(meta.livestream_id.unwrap_or(0)));
    let went_offline = Arc::new(AtomicBool::new(false));

    // Run HTTP points/live polling on a dedicated thread so slow HTTP/curl calls
    // never block WebSocket pings or frame reads.
    let _aux_guard = spawn_aux_poller(
        slug.to_owned(),
        outbox.clone(),
        Arc::clone(stop),
        Arc::clone(&livestream_id),
        Arc::clone(&went_offline),
        stop_when_offline,
    );

    let mut backoff_secs = 1u64;
    let mut was_active = false;
    let mut silent_retry_pending = false;

    while !stop.load(Ordering::Relaxed) {
        if went_offline.load(Ordering::Relaxed) {
            return WatchStopReason::Offline;
        }

        let creds = load_kick_auth();
        let token = match fetch_viewer_token(&creds.cookie, &creds.bearer, &creds.ua) {
            Ok(tok) => tok,
            Err(TokenError::Auth(msg)) => {
                let _ = outbox.send(WatchEvent::Health {
                    platform: Platform::Kick,
                    channel: slug.to_owned(),
                    health: WatchHealth::AuthError,
                    detail: Some(msg),
                });
                return WatchStopReason::AuthError;
            }
            Err(TokenError::Transient(msg)) => {
                silent_retry_pending = false;
                let _ = outbox.send(WatchEvent::Health {
                    platform: Platform::Kick,
                    channel: slug.to_owned(),
                    health: WatchHealth::Reconnecting,
                    detail: Some(msg),
                });
                sleep_interruptible(Duration::from_secs(backoff_secs), stop);
                backoff_secs = next_reconnect_backoff_secs(backoff_secs);
                continue;
            }
        };

        let ws_url = format!("wss://websockets.kick.com/viewer/v1/connect?token={token}");
        let mut req = match ws_url.into_client_request() {
            Ok(r) => r,
            Err(_) => return WatchStopReason::Offline,
        };
        if let Ok(val) = HeaderValue::from_str("https://kick.com") {
            req.headers_mut().insert("Origin", val);
        }
        if let Ok(val) = HeaderValue::from_str(&creds.ua) {
            req.headers_mut().insert("User-Agent", val);
        }
        if !creds.cookie.is_empty()
            && let Ok(val) = HeaderValue::from_str(&creds.cookie)
        {
            req.headers_mut().insert("Cookie", val);
        }
        if !creds.bearer.is_empty()
            && let Ok(val) = HeaderValue::from_str(&creds.bearer)
        {
            req.headers_mut().insert("Authorization", val);
        }

        let mut socket = match tungstenite::connect(req) {
            Ok((ws, _)) => ws,
            Err(err) => {
                silent_retry_pending = false;
                let _ = outbox.send(WatchEvent::Health {
                    platform: Platform::Kick,
                    channel: slug.to_owned(),
                    health: WatchHealth::Reconnecting,
                    detail: Some(err.to_string()),
                });
                sleep_interruptible(Duration::from_secs(backoff_secs), stop);
                backoff_secs = next_reconnect_backoff_secs(backoff_secs);
                continue;
            }
        };

        configure_socket(
            socket.get_mut(),
            Some(SOCKET_READ_TIMEOUT),
            Some(SOCKET_WRITE_TIMEOUT),
        );

        let handshake = build_channel_handshake(channel_id);
        let initial_ls_id = livestream_id.load(Ordering::Relaxed);
        let initial_user_event =
            (initial_ls_id != 0).then(|| build_watch_user_event(channel_id, initial_ls_id));
        if socket
            .send(Message::Text(handshake.clone().into()))
            .is_err()
            || socket
                .send(Message::Text(r#"{"type":"ping"}"#.into()))
                .is_err()
            || initial_user_event
                .as_ref()
                .is_some_and(|ev| socket.send(Message::Text(ev.clone().into())).is_err())
        {
            silent_retry_pending = false;
            let _ = outbox.send(WatchEvent::Health {
                platform: Platform::Kick,
                channel: slug.to_owned(),
                health: WatchHealth::Reconnecting,
                detail: None,
            });
            sleep_interruptible(Duration::from_secs(backoff_secs), stop);
            backoff_secs = next_reconnect_backoff_secs(backoff_secs);
            continue;
        }

        let mut confirmed_active = false;
        let mut last_ping = Instant::now();
        let mut last_inbound = Instant::now();
        let mut last_handshake = Instant::now();
        let mut last_user_event = Instant::now();

        while !stop.load(Ordering::Relaxed) && !went_offline.load(Ordering::Relaxed) {
            if last_inbound.elapsed() >= PONG_TIMEOUT {
                debug!(
                    channel = %slug,
                    elapsed_secs = last_inbound.elapsed().as_secs(),
                    "Kick WS pong watchdog timed out; reconnecting"
                );
                break;
            }
            if last_ping.elapsed() >= PING_INTERVAL {
                if socket
                    .send(Message::Text(r#"{"type":"ping"}"#.into()))
                    .is_err()
                {
                    break;
                }
                last_ping = Instant::now();
            }
            if last_handshake.elapsed() >= HANDSHAKE_INTERVAL {
                if socket
                    .send(Message::Text(handshake.clone().into()))
                    .is_err()
                {
                    break;
                }
                last_handshake = Instant::now();
            }
            if last_user_event.elapsed() >= USER_EVENT_INTERVAL {
                let current_ls_id = livestream_id.load(Ordering::Relaxed);
                if current_ls_id != 0 {
                    let ev = build_watch_user_event(channel_id, current_ls_id);
                    if socket.send(Message::Text(ev.into())).is_err() {
                        break;
                    }
                    let _ = outbox.send(WatchEvent::Heartbeat {
                        platform: Platform::Kick,
                    });
                }
                last_user_event = Instant::now();
            }

            match socket.read() {
                Ok(Message::Text(txt)) => {
                    last_inbound = Instant::now();
                    if is_pong_message(&txt) && !confirmed_active {
                        confirmed_active = true;
                        was_active = true;
                        silent_retry_pending = false;
                        backoff_secs = 1;
                        let _ = outbox.send(WatchEvent::Health {
                            platform: Platform::Kick,
                            channel: slug.to_owned(),
                            health: WatchHealth::Active,
                            detail: None,
                        });
                    }
                }
                Ok(Message::Pong(_)) => {
                    last_inbound = Instant::now();
                    if !confirmed_active {
                        confirmed_active = true;
                        was_active = true;
                        silent_retry_pending = false;
                        backoff_secs = 1;
                        let _ = outbox.send(WatchEvent::Health {
                            platform: Platform::Kick,
                            channel: slug.to_owned(),
                            health: WatchHealth::Active,
                            detail: None,
                        });
                    }
                }
                Ok(Message::Ping(payload)) => {
                    last_inbound = Instant::now();
                    if socket.send(Message::Pong(payload)).is_err() {
                        break;
                    }
                }
                Ok(Message::Close(_)) => break,
                Ok(_) => {
                    last_inbound = Instant::now();
                }
                Err(WsError::Io(ref io_err))
                    if matches!(io_err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(err) => {
                    debug!(channel = %slug, %err, "Kick WS read error");
                    break;
                }
            }
        }

        if stop.load(Ordering::Relaxed) {
            let _ = socket.close(None);
            break;
        }
        if went_offline.load(Ordering::Relaxed) {
            let _ = socket.close(None);
            return WatchStopReason::Offline;
        }

        // If an active connection dropped (e.g. Kick server-side WS rotation), immediately
        // attempt one fast seamless reconnect before showing Reconnecting or backing off.
        if (confirmed_active || was_active) && !silent_retry_pending {
            silent_retry_pending = true;
            backoff_secs = 1;
            sleep_interruptible(Duration::from_millis(250), stop);
            continue;
        }

        silent_retry_pending = false;
        let _ = outbox.send(WatchEvent::Health {
            platform: Platform::Kick,
            channel: slug.to_owned(),
            health: WatchHealth::Reconnecting,
            detail: None,
        });
        sleep_interruptible(Duration::from_secs(backoff_secs), stop);
        backoff_secs = next_reconnect_backoff_secs(backoff_secs);
    }

    WatchStopReason::Offline
}

fn configure_socket<S>(
    stream: &mut MaybeTlsStream<S>,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
) where
    S: std::io::Read + std::io::Write + 'static,
{
    let apply = |sock: &std::net::TcpStream| {
        let _ = sock.set_read_timeout(read_timeout);
        let _ = sock.set_write_timeout(write_timeout);
        let _ = sock.set_nodelay(true);
    };
    match stream {
        MaybeTlsStream::Plain(tcp) => {
            if let Some(sock) = (tcp as &dyn std::any::Any).downcast_ref::<std::net::TcpStream>() {
                apply(sock);
            }
        }
        MaybeTlsStream::Rustls(tls) => {
            if let Some(sock) =
                (tls.get_ref() as &dyn std::any::Any).downcast_ref::<std::net::TcpStream>()
            {
                apply(sock);
            }
        }
        _ => {}
    }
}

fn sleep_interruptible(dur: Duration, stop: &AtomicBool) {
    let deadline = Instant::now() + dur;
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        thread::sleep((deadline - now).min(Duration::from_millis(250)));
    }
}

fn sleep_interruptible_dual(dur: Duration, stop_a: &AtomicBool, stop_b: &AtomicBool) {
    let deadline = Instant::now() + dur;
    while !stop_a.load(Ordering::Relaxed) && !stop_b.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        thread::sleep((deadline - now).min(Duration::from_millis(250)));
    }
}

fn fetch_channel_meta(slug: &str, cookie: &str, bearer: &str) -> Result<KickChannelMeta, String> {
    let url = format!("https://kick.com/api/v2/channels/{slug}");
    let mut headers = vec![("Accept", "application/json")];
    if !cookie.is_empty() {
        headers.push(("Cookie", cookie));
    }
    if !bearer.is_empty() {
        headers.push(("Authorization", bearer));
    }
    let bytes = http::get_bytes_with_fallback(&url, &headers)?;
    let val: Value = serde_json::from_slice(&bytes)
        .map_err(|err| format!("invalid Kick channel JSON: {err}"))?;
    let channel_id = val
        .get("id")
        .and_then(Value::as_u64)
        .ok_or_else(|| "missing channel id in Kick response".to_owned())?;
    let livestream_id = val.pointer("/livestream/id").and_then(Value::as_u64);
    let category = val
        .pointer("/livestream/categories/0")
        .unwrap_or(&val["recent_categories"][0]);
    Ok(KickChannelMeta {
        game: category["name"].as_str().map(str::to_owned),
        cover: category["banner"]["url"]
            .as_str()
            .or_else(|| category["banner"].as_str())
            .map(str::to_owned),
        channel_id,
        livestream_id,
    })
}

enum TokenError {
    Auth(String),
    Transient(String),
}

fn fetch_viewer_token(cookie: &str, bearer: &str, ua: &str) -> Result<String, TokenError> {
    const TOKEN_URL: &str = "https://websockets.kick.com/viewer/v1/token";
    let mut headers = vec![
        ("X-CLIENT-TOKEN", KICK_CLIENT_TOKEN),
        ("Origin", "https://kick.com"),
        ("Referer", "https://kick.com/"),
        ("Accept", "application/json"),
        ("User-Agent", ua),
    ];
    if !cookie.is_empty() {
        headers.push(("Cookie", cookie));
    }
    if !bearer.is_empty() {
        headers.push(("Authorization", bearer));
    }

    let mut req = http::api_agent().get(TOKEN_URL);
    for (k, v) in &headers {
        req = req.header(*k, *v);
    }

    let ureq_err = match req.call() {
        Ok(mut resp) => {
            let status = resp.status().as_u16();
            match resp.body_mut().read_to_string() {
                Ok(text) if status < 400 => {
                    return parse_viewer_token(&text)
                        .ok_or_else(|| TokenError::Transient("missing token in JSON".into()));
                }
                Ok(_) if status == 401 => {
                    return Err(TokenError::Auth("HTTP 401 from viewer token".into()));
                }
                Ok(_) => format!("HTTP {status}"),
                Err(err) => format!("token body: {err}"),
            }
        }
        Err(err) => format!("token request: {err}"),
    };

    // Fallback to Windows curl.exe (Schannel TLS) if ureq hit Cloudflare 403 or a transport blip.
    match http::curl_get_with_status(TOKEN_URL, &headers) {
        Ok((status, bytes)) if (200..400).contains(&status) => {
            let text = String::from_utf8_lossy(&bytes);
            parse_viewer_token(&text)
                .ok_or_else(|| TokenError::Transient("missing token in JSON".into()))
        }
        Ok((status @ (401 | 403), _)) => {
            Err(TokenError::Auth(format!("HTTP {status} from viewer token")))
        }
        Ok((status, _)) => Err(TokenError::Transient(format!("HTTP {status}"))),
        Err(_) => Err(TokenError::Transient(ureq_err)),
    }
}

fn poll_kick_balance(slug: &str, cookie: &str, bearer: &str, xsrf: &str) -> Option<u32> {
    let url = format!("https://kick.com/api/v2/channels/{slug}/points");
    let mut headers = vec![("Accept", "application/json")];
    if !cookie.is_empty() {
        headers.push(("Cookie", cookie));
    }
    if !bearer.is_empty() {
        headers.push(("Authorization", bearer));
    }
    if !xsrf.is_empty() {
        headers.push(("X-XSRF-TOKEN", xsrf));
    }
    let bytes = http::get_bytes_with_fallback(&url, &headers).ok()?;
    let val: Value = serde_json::from_slice(&bytes).ok()?;
    val.pointer("/data/points")
        .or_else(|| val.get("points"))
        .or_else(|| val.pointer("/data/balance"))
        .or_else(|| val.get("balance"))
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
}

pub fn parse_viewer_token(text: &str) -> Option<String> {
    let val: Value = serde_json::from_str(text).ok()?;
    val.pointer("/data/token")
        .or_else(|| val.get("token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub fn build_channel_handshake(channel_id: u64) -> String {
    json!({
        "type": "channel_handshake",
        "data": {
            "message": {
                "channelId": channel_id
            }
        }
    })
    .to_string()
}

pub fn build_watch_user_event(channel_id: u64, livestream_id: u64) -> String {
    json!({
        "type": "user_event",
        "data": {
            "message": {
                "name": "tracking.user.watch.livestream",
                "channel_id": channel_id,
                "livestream_id": livestream_id
            }
        }
    })
    .to_string()
}

pub fn is_pong_message(raw: &str) -> bool {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return false;
    };
    val.get("type").and_then(Value::as_str) == Some("pong")
        || val.get("event").and_then(Value::as_str) == Some("pusher:pong")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_viewer_token_json() {
        let json = r#"{"data":{"token":"01M9A933RES1Z8F1D8XCJYCH7R"},"message":"OK"}"#;
        assert_eq!(
            parse_viewer_token(json).as_deref(),
            Some("01M9A933RES1Z8F1D8XCJYCH7R")
        );
    }

    #[test]
    fn detects_pong_message() {
        assert!(is_pong_message(r#"{"type":"pong"}"#));
        assert!(is_pong_message(r#"{"event":"pusher:pong","data":{}}"#));
        assert!(!is_pong_message(r#"{"type":"ping"}"#));
    }

    #[test]
    fn caps_reconnect_backoff() {
        assert_eq!(next_reconnect_backoff_secs(1), 2);
        assert_eq!(next_reconnect_backoff_secs(2), 4);
        assert_eq!(next_reconnect_backoff_secs(4), 8);
        assert_eq!(next_reconnect_backoff_secs(8), 15);
        assert_eq!(next_reconnect_backoff_secs(15), 15);
    }
}
