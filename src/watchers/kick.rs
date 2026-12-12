//! Kick watch presence and channel points watcher via pure-Rust viewer WebSocket.

use std::io::ErrorKind;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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
const HANDSHAKE_INTERVAL: Duration = Duration::from_secs(120);
const USER_EVENT_INTERVAL: Duration = Duration::from_secs(60);
const POINTS_POLL_INTERVAL: Duration = Duration::from_secs(60);
const SOCKET_READ_TIMEOUT: Duration = Duration::from_secs(1);

struct KickChannelMeta {
    channel_id: u64,
    livestream_id: Option<u64>,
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

pub fn is_channel_live(slug: &str) -> Result<bool, String> {
    let slug = slug.to_ascii_lowercase();
    let store = auth::global();
    if !store.is_signed_in(Platform::Kick) {
        return Err("Kick not signed in".to_owned());
    }
    let cookie = store.cookie_header(Platform::Kick).unwrap_or_default();
    let bearer = store
        .cookie_value(Platform::Kick, "session_token")
        .filter(|v| !v.is_empty())
        .map(|v| format!("Bearer {}", http::urldecode(&v)))
        .unwrap_or_default();
    let meta = fetch_channel_meta(&slug, &cookie, &bearer)?;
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

fn run_ws_loop(
    slug: &str,
    outbox: Sender<WatchEvent>,
    stop: &AtomicBool,
    stop_when_offline: bool,
) -> WatchStopReason {
    let _ = outbox.send(WatchEvent::Health {
        platform: Platform::Kick,
        channel: slug.to_owned(),
        health: WatchHealth::Connecting,
        detail: None,
    });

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

    let meta = match fetch_channel_meta(slug, &cookie, &bearer) {
        Ok(m) => m,
        Err(err) => {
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
    let channel_id = meta.channel_id;
    let livestream_id = meta.livestream_id;

    let mut backoff_secs = 5u64;
    let mut last_balance: Option<u32> = None;

    while !stop.load(Ordering::Relaxed) {
        let token = match fetch_viewer_token(&cookie, &bearer, &ua) {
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
                let _ = outbox.send(WatchEvent::Health {
                    platform: Platform::Kick,
                    channel: slug.to_owned(),
                    health: WatchHealth::Reconnecting,
                    detail: Some(msg),
                });
                sleep_interruptible(Duration::from_secs(backoff_secs), stop);
                backoff_secs = (backoff_secs * 2).min(30);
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
        if let Ok(val) = HeaderValue::from_str(&ua) {
            req.headers_mut().insert("User-Agent", val);
        }
        if !cookie.is_empty()
            && let Ok(val) = HeaderValue::from_str(&cookie)
        {
            req.headers_mut().insert("Cookie", val);
        }
        if !bearer.is_empty()
            && let Ok(val) = HeaderValue::from_str(&bearer)
        {
            req.headers_mut().insert("Authorization", val);
        }

        let mut socket = match tungstenite::connect(req) {
            Ok((ws, _)) => ws,
            Err(err) => {
                let _ = outbox.send(WatchEvent::Health {
                    platform: Platform::Kick,
                    channel: slug.to_owned(),
                    health: WatchHealth::Reconnecting,
                    detail: Some(err.to_string()),
                });
                sleep_interruptible(Duration::from_secs(backoff_secs), stop);
                backoff_secs = (backoff_secs * 2).min(30);
                continue;
            }
        };

        set_read_timeout(socket.get_mut(), Some(SOCKET_READ_TIMEOUT));
        backoff_secs = 5;

        let handshake = build_channel_handshake(channel_id);
        let user_event = livestream_id.map(|ls_id| build_watch_user_event(channel_id, ls_id));
        if socket
            .send(Message::Text(handshake.clone().into()))
            .is_err()
            || socket
                .send(Message::Text(r#"{"type":"ping"}"#.into()))
                .is_err()
            || user_event
                .as_ref()
                .is_some_and(|ev| socket.send(Message::Text(ev.clone().into())).is_err())
        {
            let _ = outbox.send(WatchEvent::Health {
                platform: Platform::Kick,
                channel: slug.to_owned(),
                health: WatchHealth::Reconnecting,
                detail: None,
            });
            sleep_interruptible(Duration::from_secs(5), stop);
            continue;
        }

        let mut confirmed_active = false;
        let mut last_ping = Instant::now();
        let mut last_handshake = Instant::now();
        let mut last_user_event = Instant::now();
        let mut last_points_poll: Option<Instant> = None;
        let mut last_live_check = Instant::now();
        let mut went_offline = false;

        while !stop.load(Ordering::Relaxed) {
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
                if let Some(ev) = user_event.as_ref() {
                    if socket.send(Message::Text(ev.clone().into())).is_err() {
                        break;
                    }
                    let _ = outbox.send(WatchEvent::Heartbeat {
                        platform: Platform::Kick,
                    });
                }
                last_user_event = Instant::now();
            }
            if last_points_poll
                .map(|t| t.elapsed() >= POINTS_POLL_INTERVAL)
                .unwrap_or(true)
            {
                last_points_poll = Some(Instant::now());
                if let Some(bal) = poll_kick_balance(slug, &cookie, &bearer, &xsrf)
                    && last_balance != Some(bal)
                {
                    last_balance = Some(bal);
                    let _ = outbox.send(WatchEvent::Balance {
                        platform: Platform::Kick,
                        channel: slug.to_owned(),
                        balance: bal,
                    });
                }
            }
            if stop_when_offline && last_live_check.elapsed() >= Duration::from_secs(180) {
                last_live_check = Instant::now();
                if let Ok(m) = fetch_channel_meta(slug, &cookie, &bearer)
                    && m.livestream_id.is_none()
                {
                    went_offline = true;
                    break;
                }
            }

            match socket.read() {
                Ok(Message::Text(txt)) => {
                    if is_pong_message(&txt) && !confirmed_active {
                        confirmed_active = true;
                        let _ = outbox.send(WatchEvent::Health {
                            platform: Platform::Kick,
                            channel: slug.to_owned(),
                            health: WatchHealth::Active,
                            detail: None,
                        });
                    }
                }
                Ok(Message::Pong(_)) => {
                    if !confirmed_active {
                        confirmed_active = true;
                        let _ = outbox.send(WatchEvent::Health {
                            platform: Platform::Kick,
                            channel: slug.to_owned(),
                            health: WatchHealth::Active,
                            detail: None,
                        });
                    }
                }
                Ok(Message::Ping(payload)) => {
                    let _ = socket.send(Message::Pong(payload));
                }
                Ok(Message::Close(_)) => break,
                Ok(_) => {}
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
        if went_offline {
            let _ = socket.close(None);
            return WatchStopReason::Offline;
        }

        let _ = outbox.send(WatchEvent::Health {
            platform: Platform::Kick,
            channel: slug.to_owned(),
            health: WatchHealth::Reconnecting,
            detail: None,
        });
        sleep_interruptible(Duration::from_secs(backoff_secs), stop);
        backoff_secs = (backoff_secs * 2).min(30);
    }

    WatchStopReason::Offline
}

fn set_read_timeout<S>(stream: &mut MaybeTlsStream<S>, timeout: Option<Duration>)
where
    S: std::io::Read + std::io::Write + 'static,
{
    match stream {
        MaybeTlsStream::Plain(tcp) => {
            if let Some(sock) = (tcp as &dyn std::any::Any).downcast_ref::<std::net::TcpStream>() {
                let _ = sock.set_read_timeout(timeout);
            }
        }
        MaybeTlsStream::Rustls(tls) => {
            if let Some(sock) =
                (tls.get_ref() as &dyn std::any::Any).downcast_ref::<std::net::TcpStream>()
            {
                let _ = sock.set_read_timeout(timeout);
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
    Ok(KickChannelMeta {
        channel_id,
        livestream_id,
    })
}

enum TokenError {
    Auth(String),
    Transient(String),
}

fn fetch_viewer_token(cookie: &str, bearer: &str, ua: &str) -> Result<String, TokenError> {
    let mut req = http::api_agent()
        .get("https://websockets.kick.com/viewer/v1/token")
        .header("X-CLIENT-TOKEN", KICK_CLIENT_TOKEN)
        .header("Origin", "https://kick.com")
        .header("Referer", "https://kick.com/")
        .header("Accept", "application/json")
        .header("User-Agent", ua);
    if !cookie.is_empty() {
        req = req.header("Cookie", cookie);
    }
    if !bearer.is_empty() {
        req = req.header("Authorization", bearer);
    }
    let mut resp = req
        .call()
        .map_err(|err| TokenError::Transient(format!("token request: {err}")))?;
    let status = resp.status().as_u16();
    let text = resp
        .body_mut()
        .read_to_string()
        .map_err(|err| TokenError::Transient(format!("token body: {err}")))?;
    if status == 401 || status == 403 {
        return Err(TokenError::Auth(format!("HTTP {status} from viewer token")));
    }
    if status >= 400 {
        return Err(TokenError::Transient(format!("HTTP {status}")));
    }
    parse_viewer_token(&text).ok_or_else(|| TokenError::Transient("missing token in JSON".into()))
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
}
