//! DPAPI-encrypted account store for Twitch and Kick + Laterna session import.

pub mod cookies;
pub mod dpapi;
pub mod webview;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::RwLock;
use serde_json::{Value, json};
use tracing::{debug, info, warn};

use self::cookies::StoredCookie;
use crate::config;
use crate::http;
use crate::platform::Platform;

/// Persisted session state for one platform.
#[derive(Clone, Debug)]
pub struct StoredAccount {
    pub platform: Platform,
    pub username: Option<String>,
    pub cookies: Vec<StoredCookie>,
    pub user_agent: Option<String>,
    pub updated_at: i64,
}

impl StoredAccount {
    fn to_json_bytes(&self) -> Result<Vec<u8>, String> {
        let cookies: Vec<Value> = self
            .cookies
            .iter()
            .map(|c| {
                json!({
                    "domain": c.domain,
                    "include_subdomains": c.include_subdomains,
                    "path": c.path,
                    "secure": c.secure,
                    "expires": c.expires,
                    "name": c.name,
                    "value": c.value,
                })
            })
            .collect();
        let root = json!({
            "platform": self.platform.slug(),
            "username": self.username,
            "user_agent": self.user_agent,
            "updated_at": self.updated_at,
            "cookies": cookies,
        });
        serde_json::to_vec(&root).map_err(|err| format!("serialize account: {err}"))
    }

    fn from_json_bytes(bytes: &[u8]) -> Result<Self, String> {
        let root: Value =
            serde_json::from_slice(bytes).map_err(|err| format!("parse account JSON: {err}"))?;
        let slug = root
            .get("platform")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing platform field".to_owned())?;
        let platform = Platform::from_slug(slug)
            .ok_or_else(|| format!("unsupported platform slug: {slug}"))?;
        let username = root
            .get("username")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let user_agent = root
            .get("user_agent")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let updated_at = root.get("updated_at").and_then(Value::as_i64).unwrap_or(0);
        let cookies_arr = root
            .get("cookies")
            .and_then(Value::as_array)
            .ok_or_else(|| "missing cookies array".to_owned())?;
        let mut cookies = Vec::with_capacity(cookies_arr.len());
        for item in cookies_arr {
            let Some(domain) = item.get("domain").and_then(Value::as_str) else {
                continue;
            };
            let Some(name) = item.get("name").and_then(Value::as_str) else {
                continue;
            };
            let Some(value) = item.get("value").and_then(Value::as_str) else {
                continue;
            };
            cookies.push(StoredCookie {
                domain: domain.to_owned(),
                include_subdomains: item
                    .get("include_subdomains")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                path: item
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("/")
                    .to_owned(),
                secure: item.get("secure").and_then(Value::as_bool).unwrap_or(false),
                expires: item.get("expires").and_then(Value::as_i64).unwrap_or(0),
                name: name.to_owned(),
                value: value.to_owned(),
            });
        }
        Ok(Self {
            platform,
            username,
            cookies,
            user_agent,
            updated_at,
        })
    }
}

/// Thread-safe global credential store backed by DPAPI-encrypted files.
pub struct AuthStore {
    accounts: RwLock<HashMap<Platform, StoredAccount>>,
}

static GLOBAL_STORE: OnceLock<AuthStore> = OnceLock::new();

pub fn global() -> &'static AuthStore {
    GLOBAL_STORE.get_or_init(|| AuthStore {
        accounts: RwLock::new(HashMap::new()),
    })
}

impl AuthStore {
    /// Loads all saved DPAPI-encrypted account files from `%LOCALAPPDATA%\Vigil\auth`.
    pub fn load_all(&self) {
        let Some(dir) = auth_dir() else {
            return;
        };
        let mut loaded = HashMap::new();
        for platform in Platform::ALL {
            let path = dir.join(format!("{}.bin", platform.slug()));
            if let Some(account) = read_encrypted_account(&path, platform) {
                info!(
                    platform = platform.slug(),
                    user = account.username.as_deref().unwrap_or(""),
                    cookies = account.cookies.len(),
                    "loaded stored account"
                );
                loaded.insert(platform, account);
            }
        }
        *self.accounts.write() = loaded;
    }

    /// Imports Twitch and/or Kick sessions directly from `%LOCALAPPDATA%\Laterna\auth`.
    pub fn import_from_laterna(&self) -> Result<Vec<(Platform, Option<String>)>, String> {
        let laterna_auth = config::laterna_dir()
            .ok_or_else(|| "LOCALAPPDATA is not set".to_owned())?
            .join("auth");
        if !laterna_auth.is_dir() {
            return Err(format!(
                "Laterna auth directory not found at {}",
                laterna_auth.display()
            ));
        }
        let mut imported = Vec::new();
        for platform in Platform::ALL {
            let src = laterna_auth.join(format!("{}.bin", platform.slug()));
            if !src.is_file() {
                continue;
            }
            if let Some(account) = read_encrypted_account(&src, platform) {
                let user = account.username.clone();
                self.save_account(account)?;
                imported.push((platform, user));
            }
        }
        Ok(imported)
    }

    pub fn is_signed_in(&self, platform: Platform) -> bool {
        self.accounts.read().contains_key(&platform)
    }

    pub fn username(&self, platform: Platform) -> Option<String> {
        self.accounts
            .read()
            .get(&platform)
            .and_then(|a| a.username.clone())
    }

    pub fn cookie_header(&self, platform: Platform) -> Option<String> {
        let guard = self.accounts.read();
        let account = guard.get(&platform)?;
        let header = cookies::to_cookie_header(&account.cookies);
        (!header.is_empty()).then_some(header)
    }

    pub fn cookie_value(&self, platform: Platform, name: &str) -> Option<String> {
        let guard = self.accounts.read();
        let account = guard.get(&platform)?;
        account
            .cookies
            .iter()
            .find(|c| c.name == name)
            .map(|c| c.value.clone())
    }

    pub fn user_agent(&self, platform: Platform) -> Option<String> {
        self.accounts
            .read()
            .get(&platform)
            .and_then(|a| a.user_agent.clone())
    }

    pub fn save_account(&self, account: StoredAccount) -> Result<(), String> {
        let dir = auth_dir().ok_or_else(|| "LOCALAPPDATA is not set".to_owned())?;
        std::fs::create_dir_all(&dir)
            .map_err(|err| format!("could not create auth directory: {err}"))?;
        let plain = account.to_json_bytes()?;
        let cipher = dpapi::protect(&plain)?;
        let path = dir.join(format!("{}.bin", account.platform.slug()));
        std::fs::write(&path, cipher)
            .map_err(|err| format!("could not write account file: {err}"))?;
        let platform = account.platform;
        self.accounts.write().insert(platform, account);
        Ok(())
    }

    pub fn sign_out(&self, platform: Platform) -> Result<(), String> {
        self.accounts.write().remove(&platform);
        if let Some(dir) = auth_dir() {
            let path = dir.join(format!("{}.bin", platform.slug()));
            if path.exists() {
                let _ = std::fs::remove_file(&path);
            }
        }
        if let Some(wv_dir) = webview_profile_dir(platform)
            && wv_dir.exists()
            && let Err(err) = std::fs::remove_dir_all(&wv_dir)
        {
            debug!(platform = platform.slug(), %err, "could not remove webview2 profile dir");
        }
        Ok(())
    }

    /// Queries Twitch/Kick to verify the stored session and refresh the display username.
    pub fn verify_and_refresh_username(&self, platform: Platform) -> Option<String> {
        let fetched = fetch_platform_username(platform)?;
        let updated = {
            let mut guard = self.accounts.write();
            let acct = guard.get_mut(&platform)?;
            if acct.username.as_deref() != Some(fetched.as_str()) {
                acct.username = Some(fetched.clone());
                Some(acct.clone())
            } else {
                None
            }
        };
        if let Some(acct) = updated {
            let _ = self.save_account(acct);
        }
        Some(fetched)
    }
}

fn read_encrypted_account(path: &Path, platform: Platform) -> Option<StoredAccount> {
    let cipher = std::fs::read(path).ok()?;
    let plain = match dpapi::unprotect(&cipher) {
        Ok(plain) => plain,
        Err(err) => {
            warn!(platform = platform.slug(), %err, "could not decrypt stored account");
            return None;
        }
    };
    match StoredAccount::from_json_bytes(&plain) {
        Ok(account) => Some(account),
        Err(err) => {
            warn!(platform = platform.slug(), %err, "could not parse stored account");
            None
        }
    }
}

fn fetch_platform_username(platform: Platform) -> Option<String> {
    let store = global();
    match platform {
        Platform::Twitch => {
            let auth_token = store.cookie_value(Platform::Twitch, "auth-token")?;
            let auth_header = format!("OAuth {auth_token}");
            let body = json!({
                "query": "query { currentUser { login displayName } }"
            });
            let resp = http::post_json(
                "https://gql.twitch.tv/gql",
                &body,
                &[
                    ("Client-Id", "kimne78kx3ncx6brgo4mv6wki5h1ko"),
                    ("Authorization", auth_header.as_str()),
                ],
            )
            .ok()?;
            let user = resp.pointer("/data/currentUser")?;
            user.get("displayName")
                .or_else(|| user.get("login"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        }
        Platform::Kick => {
            let cookie = store.cookie_header(Platform::Kick)?;
            let bearer = store
                .cookie_value(Platform::Kick, "session_token")
                .filter(|v| !v.is_empty())
                .map(|v| format!("Bearer {}", http::urldecode(&v)))
                .unwrap_or_default();
            let mut headers = vec![("Accept", "application/json"), ("Cookie", cookie.as_str())];
            if !bearer.is_empty() {
                headers.push(("Authorization", bearer.as_str()));
            }
            let bytes =
                http::get_bytes_with_fallback("https://kick.com/api/v1/user", &headers).ok()?;
            let val: Value = serde_json::from_slice(&bytes).ok()?;
            val.get("username")
                .or_else(|| val.pointer("/data/username"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        }
    }
}

pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn auth_dir() -> Option<PathBuf> {
    Some(config::data_dir()?.join("auth"))
}

pub fn webview_profile_dir(platform: Platform) -> Option<PathBuf> {
    Some(config::data_dir()?.join("webview2").join(platform.slug()))
}
