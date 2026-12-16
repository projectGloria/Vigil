//! Pooled HTTP client helpers with Windows `curl.exe` (Schannel TLS) fallback.

use std::io::Read;
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::Value;
use ureq::config::IpFamily;

pub const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_IDLE_AGE: Duration = Duration::from_secs(15);
const RETRY_DELAY: Duration = Duration::from_millis(150);
const MAX_BODY_BYTES: u64 = 16 * 1024 * 1024;

fn ipv4_only() -> bool {
    std::env::var_os("VIGIL_IPV4_ONLY").is_some_and(|v| !v.is_empty() && v != "0")
}

fn ip_family() -> IpFamily {
    if ipv4_only() {
        IpFamily::Ipv4Only
    } else {
        IpFamily::Any
    }
}

pub fn api_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .ip_family(ip_family())
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_global(Some(REQUEST_TIMEOUT))
            .max_idle_age(MAX_IDLE_AGE)
            .max_idle_connections_per_host(4)
            .http_status_as_error(false)
            .user_agent(BROWSER_UA)
            .build()
            .new_agent()
    })
}

fn send_with_stale_socket_retry<T>(
    mut attempt: impl FnMut(bool) -> Result<T, ureq::Error>,
) -> Result<T, ureq::Error> {
    match attempt(false) {
        Ok(val) => Ok(val),
        Err(first_err) => {
            std::thread::sleep(RETRY_DELAY);
            attempt(true).or(Err(first_err))
        }
    }
}

pub fn get_bytes(url: &str, headers: &[(&str, &str)]) -> Result<Vec<u8>, String> {
    let mut resp = send_with_stale_socket_retry(|force_fresh| {
        let mut req = api_agent().get(url);
        if force_fresh {
            req = req.header("Connection", "close");
        }
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        req.call()
    })
    .map_err(|err| format!("GET {url}: {err}"))?;
    let status = resp.status().as_u16();
    let mut buf = Vec::new();
    resp.body_mut()
        .with_config()
        .limit(MAX_BODY_BYTES)
        .reader()
        .read_to_end(&mut buf)
        .map_err(|err| format!("GET {url} body: {err}"))?;
    if status >= 400 {
        return Err(format!("HTTP {status} for {url}"));
    }
    Ok(buf)
}

pub fn get_text(url: &str) -> Result<String, String> {
    let bytes = get_bytes(url, &[])?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Sends an HTTP `HEAD` request (zero body downloaded), returning the HTTP status code.
pub fn head(url: &str, headers: &[(&str, &str)]) -> Result<u16, String> {
    let resp = send_with_stale_socket_retry(|force_fresh| {
        let mut req = api_agent().head(url);
        if force_fresh {
            req = req.header("Connection", "close");
        }
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        req.call()
    })
    .map_err(|err| format!("HEAD {url}: {err}"))?;
    Ok(resp.status().as_u16())
}

/// Runs Windows' built-in `curl.exe` (Schannel TLS) and returns `(http_status, body_bytes)`.
pub fn curl_get_with_status(url: &str, headers: &[(&str, &str)]) -> Result<(u16, Vec<u8>), String> {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    use std::os::windows::process::CommandExt;
    let mut cmd = std::process::Command::new("curl.exe");
    cmd.creation_flags(CREATE_NO_WINDOW).args([
        "-sS",
        "-L",
        "--max-time",
        "12",
        "-w",
        "\n%{http_code}",
    ]);
    let has_ua = headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("user-agent"));
    if !has_ua {
        cmd.args(["-A", BROWSER_UA]);
    }
    for (k, v) in headers {
        cmd.arg("-H").arg(format!("{k}: {v}"));
    }
    cmd.arg(url);
    let output = cmd
        .output()
        .map_err(|err| format!("curl.exe failed: {err}"))?;
    if !output.status.success() {
        return Err(format!("curl.exe exited with {}", output.status));
    }
    parse_curl_status_output(&output.stdout)
        .ok_or_else(|| "could not parse HTTP status from curl.exe".to_owned())
}

fn parse_curl_status_output(raw: &[u8]) -> Option<(u16, Vec<u8>)> {
    let split = raw.iter().rposition(|&b| b == b'\n')?;
    let code_str = std::str::from_utf8(&raw[split + 1..]).ok()?.trim();
    let status: u16 = code_str.parse().ok()?;
    if status == 0 {
        return None;
    }
    Some((status, raw[..split].to_vec()))
}

/// Fetches a URL using `ureq`, falling back to Windows' built-in `curl.exe` (Schannel TLS)
/// when `ureq` (rustls) is rejected (e.g. Cloudflare 403 on Kick).
pub fn get_bytes_with_fallback(url: &str, headers: &[(&str, &str)]) -> Result<Vec<u8>, String> {
    let ureq_err = match get_bytes(url, headers) {
        Ok(bytes) => return Ok(bytes),
        Err(err) => err,
    };
    if let Ok((status, bytes)) = curl_get_with_status(url, headers)
        && (200..400).contains(&status)
        && !bytes.is_empty()
    {
        return Ok(bytes);
    }
    Err(ureq_err)
}

pub fn get_text_with_fallback(url: &str, headers: &[(&str, &str)]) -> Result<String, String> {
    let bytes = get_bytes_with_fallback(url, headers)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub fn post_json(url: &str, body: &Value, headers: &[(&str, &str)]) -> Result<Value, String> {
    let payload = serde_json::to_vec(body).map_err(|err| format!("serialize JSON: {err}"))?;
    let mut resp = send_with_stale_socket_retry(|force_fresh| {
        let mut req = api_agent()
            .post(url)
            .header("Content-Type", "application/json");
        if force_fresh {
            req = req.header("Connection", "close");
        }
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        req.send(payload.as_slice())
    })
    .map_err(|err| format!("POST {url}: {err}"))?;
    let status = resp.status().as_u16();
    let text = resp
        .body_mut()
        .with_config()
        .limit(MAX_BODY_BYTES)
        .read_to_string()
        .map_err(|err| format!("POST {url} body: {err}"))?;
    if status >= 400 {
        let preview: String = text.chars().take(300).collect();
        return Err(format!("HTTP {status}: {preview}"));
    }
    serde_json::from_str(&text).map_err(|err| format!("invalid JSON from {url}: {err}"))
}

/// Posts raw bytes with custom `Content-Type` and headers, returning the HTTP status code.
pub fn post_raw_with_headers(
    url: &str,
    body: &[u8],
    content_type: &str,
    headers: &[(&str, &str)],
) -> Result<u16, String> {
    let resp = send_with_stale_socket_retry(|force_fresh| {
        let mut req = api_agent().post(url).header("Content-Type", content_type);
        if force_fresh {
            req = req.header("Connection", "close");
        }
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        req.send(body)
    })
    .map_err(|err| format!("POST {url}: {err}"))?;
    Ok(resp.status().as_u16())
}

pub fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

pub fn urldecode(s: &str) -> String {
    url::form_urlencoded::parse(s.as_bytes())
        .map(|(k, v)| {
            if v.is_empty() {
                k.into_owned()
            } else {
                format!("{k}={v}")
            }
        })
        .collect::<Vec<_>>()
        .join("&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_round_trip() {
        let raw = "English (original)";
        let enc = urlencode(raw);
        assert_eq!(urldecode(&enc), raw);
    }

    #[test]
    fn parses_curl_status_footer() {
        let raw = b"{\"data\":{\"token\":\"abc\"}}\n200";
        let Some((status, body)) = parse_curl_status_output(raw) else {
            panic!("expected valid curl output");
        };
        assert_eq!(status, 200);
        assert_eq!(body, br#"{"data":{"token":"abc"}}"#);
        assert!(parse_curl_status_output(b"\n000").is_none());
        assert!(parse_curl_status_output(b"no-newline").is_none());
    }
}
