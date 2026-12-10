use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Mutex, OnceCell};

use crate::error::{Error, Result};
use crate::google::{
    backoff_duration, extract_api_error_message, is_retryable_reqwest_error, is_retryable_status,
    Endpoints, GoogleClient,
};

const MAX_REFRESH_ATTEMPTS: usize = 3;
const EXPIRY_BUFFER_MS: i64 = 60_000;
const OAUTH_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const OAUTH_CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
const REAUTH_CMD: &str = "gworkspace-mcp auth";
const GOOGLE_AUTH_ENDPOINT: &str = "https://accounts.google.com/o/oauth2/v2/auth";

pub(crate) const OAUTH_SCOPES: [&str; 7] = [
    "https://www.googleapis.com/auth/documents",
    "https://www.googleapis.com/auth/drive",
    "https://www.googleapis.com/auth/spreadsheets",
    "https://www.googleapis.com/auth/script.external_request",
    "https://www.googleapis.com/auth/script.projects",
    "https://www.googleapis.com/auth/gmail.modify",
    "https://www.googleapis.com/auth/calendar.events",
];

#[derive(Debug)]
struct TokenState {
    access_token: Option<String>,
    expires_at: Option<SystemTime>,
    refresh_token: Option<String>,
}

#[derive(Debug)]
pub struct Auth {
    http: reqwest::Client,
    token_endpoint: String,
    client_id: Option<String>,
    client_secret: Option<String>,
    credentials_path_hint: PathBuf,
    state: Mutex<TokenState>,
}

struct AuthEnv<'a> {
    xdg_config_home: Option<&'a str>,
    home_dir: Option<&'a str>,
    appdata: Option<&'a str>,
    profile: Option<&'a str>,
    env_client_id: Option<&'a str>,
    env_client_secret: Option<&'a str>,
    credentials_path: &'a Path,
    token_endpoint: String,
}

impl Auth {
    pub fn from_env() -> Result<Self> {
        let xdg = std::env::var("XDG_CONFIG_HOME").ok();
        let home = std::env::var("HOME").ok();
        let appdata = std::env::var("APPDATA").ok();
        let profile = std::env::var("GOOGLE_MCP_PROFILE").ok();
        let env_id = std::env::var("GOOGLE_CLIENT_ID").ok();
        let env_secret = std::env::var("GOOGLE_CLIENT_SECRET").ok();
        let creds_path = std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join("credentials.json");

        Self::load_from_env(AuthEnv {
            xdg_config_home: xdg.as_deref(),
            home_dir: home.as_deref(),
            appdata: appdata.as_deref(),
            profile: profile.as_deref(),
            env_client_id: env_id.as_deref(),
            env_client_secret: env_secret.as_deref(),
            credentials_path: &creds_path,
            token_endpoint: Endpoints::from_env().oauth_token,
        })
    }

    pub fn static_token(token: impl Into<String>) -> Self {
        Self {
            http: build_http_client(),
            token_endpoint: Endpoints::google().oauth_token,
            client_id: None,
            client_secret: None,
            credentials_path_hint: PathBuf::from("credentials.json"),
            state: Mutex::new(TokenState {
                access_token: Some(token.into()),
                expires_at: None,
                refresh_token: None,
            }),
        }
    }

    pub fn from_refresh_credentials(
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
        refresh_token: impl Into<String>,
        token_endpoint: impl Into<String>,
    ) -> Self {
        Self {
            http: build_http_client(),
            token_endpoint: token_endpoint.into(),
            client_id: Some(client_id.into()),
            client_secret: Some(client_secret.into()),
            credentials_path_hint: PathBuf::from("credentials.json"),
            state: Mutex::new(TokenState {
                access_token: None,
                expires_at: None,
                refresh_token: Some(refresh_token.into()),
            }),
        }
    }

    pub fn with_token_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.token_endpoint = endpoint.into();
        self
    }

    fn load_from_env(env: AuthEnv<'_>) -> Result<Self> {
        let config_dir = resolve_config_dir(
            env.xdg_config_home,
            env.home_dir,
            env.appdata,
            env.profile,
            cfg!(windows),
        )?;
        let base_config_dir = resolve_config_dir(
            env.xdg_config_home,
            env.home_dir,
            env.appdata,
            None,
            cfg!(windows),
        )?;
        let token_path = resolve_token_path(
            env.xdg_config_home,
            env.home_dir,
            env.appdata,
            env.profile,
            cfg!(windows),
        )?;
        let creds_candidates =
            credentials_candidates(&config_dir, &base_config_dir, Some(env.credentials_path));
        let hint_path = base_config_dir.join("credentials.json");

        let content = match std::fs::read_to_string(&token_path) {
            Ok(c) => c,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::User(format!(
                    "No saved OAuth token found at {}. Run `{REAUTH_CMD}` to authorize.",
                    token_path.display()
                )));
            }
            Err(err) => {
                return Err(Error::User(format!(
                    "Cannot read saved OAuth token at {}: {err}. Run `{REAUTH_CMD}` to re-authorize.",
                    token_path.display()
                )));
            }
        };

        let raw: Value = serde_json::from_str(&content).map_err(|_| {
            Error::User(format!(
                "Invalid saved token format at {}. Run `{REAUTH_CMD}` to re-authorize.",
                token_path.display()
            ))
        })?;

        let obj = raw.as_object().ok_or_else(|| {
            Error::User(format!(
                "Invalid saved token format at {}. Run `{REAUTH_CMD}` to re-authorize.",
                token_path.display()
            ))
        })?;

        let mut access_token = obj
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let refresh_token = obj
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        if access_token.is_none() && refresh_token.is_none() {
            return Err(Error::User(format!(
                "Saved token does not contain OAuth token credentials. Run `{REAUTH_CMD}` to authorize."
            )));
        }

        let expiry_date_ms = obj
            .get("expiry_date")
            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)));

        let expires_at = resolve_token_expiry_with(
            &mut access_token,
            expiry_date_ms,
            refresh_token.is_some(),
            now_epoch_ms(),
            |ms| UNIX_EPOCH.checked_add(Duration::from_millis(ms)),
        );

        let env_id = env.env_client_id.filter(|s| !s.is_empty());
        let env_secret = env.env_client_secret.filter(|s| !s.is_empty());

        let (client_id, client_secret) = if refresh_token.is_some() {
            let (id, secret) =
                load_client_secrets(env_id, env_secret, &creds_candidates, &hint_path)?;
            (Some(id), Some(secret))
        } else {
            match load_client_secrets(env_id, env_secret, &creds_candidates, &hint_path) {
                Ok((id, secret)) => (Some(id), Some(secret)),
                Err(_) => (None, None),
            }
        };

        Ok(Self {
            http: build_http_client(),
            token_endpoint: env.token_endpoint,
            client_id,
            client_secret,
            credentials_path_hint: hint_path,
            state: Mutex::new(TokenState {
                access_token,
                expires_at,
                refresh_token,
            }),
        })
    }

    pub async fn access_token(&self) -> Result<String> {
        self.access_token_at(&self.token_endpoint).await
    }

    pub async fn invalidate_access_token(&self, failed_token: &str) -> bool {
        let mut guard = self.state.lock().await;
        if guard.refresh_token.is_none() {
            return false;
        }
        if guard.access_token.as_deref() == Some(failed_token) {
            guard.access_token = None;
            guard.expires_at = None;
        }
        true
    }

    pub async fn access_token_at(&self, token_endpoint: &str) -> Result<String> {
        let mut guard = self.state.lock().await;
        if let Some(tok) = &guard.access_token {
            let valid = match guard.expires_at {
                Some(exp) => SystemTime::now() < exp,
                None => true,
            };
            if valid {
                return Ok(tok.clone());
            }
        }

        let refresh_token = guard.refresh_token.clone().ok_or_else(|| {
            Error::User(format!(
                "Saved OAuth token has expired and has no refresh token. Run `{REAUTH_CMD}` to re-authorize."
            ))
        })?;

        let (Some(client_id), Some(client_secret)) = (&self.client_id, &self.client_secret) else {
            return Err(Error::User(describe_missing_credentials(
                &self.credentials_path_hint,
                self.client_id.as_deref(),
                self.client_secret.as_deref(),
            )));
        };

        let refreshed = refresh_token_request(
            &self.http,
            token_endpoint,
            client_id,
            client_secret,
            &refresh_token,
        )
        .await?;

        guard.access_token = Some(refreshed.access_token.clone());
        guard.expires_at = Some(refreshed.expires_at);
        if let Some(new_rt) = refreshed.refresh_token {
            guard.refresh_token = Some(new_rt);
        }

        Ok(refreshed.access_token)
    }
}

struct RefreshedToken {
    access_token: String,
    expires_at: SystemTime,
    refresh_token: Option<String>,
}

async fn refresh_token_request(
    http: &reqwest::Client,
    token_endpoint: &str,
    client_id: &str,
    client_secret: &str,
    refresh_token: &str,
) -> Result<RefreshedToken> {
    let params = [
        ("client_id", client_id),
        ("client_secret", client_secret),
        ("refresh_token", refresh_token),
        ("grant_type", "refresh_token"),
    ];

    let mut attempt = 0usize;
    loop {
        match http
            .post(token_endpoint)
            .form(&params)
            .timeout(OAUTH_REQUEST_TIMEOUT)
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();

                if status.is_success() {
                    let val: Value = serde_json::from_str(&body).map_err(|e| {
                        Error::Auth(format!("Invalid JSON from OAuth token endpoint: {e}"))
                    })?;
                    let access_token = val
                        .get("access_token")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            Error::Auth("OAuth token response missing access_token".to_string())
                        })?
                        .to_string();
                    let expires_in = val
                        .get("expires_in")
                        .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.max(0.0) as u64)))
                        .unwrap_or(3600);
                    let buffer = if expires_in > 60 { 60 } else { expires_in / 2 };
                    let valid_secs = expires_in.saturating_sub(buffer);
                    let expires_at = SystemTime::now() + Duration::from_secs(valid_secs);
                    let new_rt = val
                        .get("refresh_token")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);

                    return Ok(RefreshedToken {
                        access_token,
                        expires_at,
                        refresh_token: new_rt,
                    });
                }

                if is_retryable_status(status) && attempt + 1 < MAX_REFRESH_ATTEMPTS {
                    tokio::time::sleep(backoff_duration(attempt)).await;
                    attempt += 1;
                    continue;
                }

                let detail = extract_api_error_message(status, &body);
                let is_revoked_or_invalid = status.as_u16() == 400
                    || status.as_u16() == 401
                    || serde_json::from_str::<Value>(&body)
                        .ok()
                        .and_then(|v| {
                            v.get("error")
                                .and_then(Value::as_str)
                                .map(|s| s == "invalid_grant")
                        })
                        .unwrap_or(false);

                if is_revoked_or_invalid {
                    return Err(Error::User(format!(
                        "Google OAuth token refresh failed ({detail}). Your authorization may have expired or been revoked. Run `{REAUTH_CMD}` to re-authorize."
                    )));
                }

                return Err(Error::Auth(format!(
                    "Google OAuth token refresh failed ({}): {detail}",
                    status.as_u16()
                )));
            }
            Err(err) => {
                if is_retryable_reqwest_error(&err) && attempt + 1 < MAX_REFRESH_ATTEMPTS {
                    tokio::time::sleep(backoff_duration(attempt)).await;
                    attempt += 1;
                    continue;
                }
                return Err(Error::Auth(format!(
                    "OAuth token refresh request failed: {err}"
                )));
            }
        }
    }
}

fn build_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(60))
        .tcp_keepalive(Duration::from_secs(30))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// Result of exchanging an authorization code for tokens.
pub(crate) struct CodeExchange {
    pub refresh_token: String,
    pub scope: Option<String>,
}

/// Exchanges an OAuth authorization code (with its PKCE verifier) for a refresh token.
pub(crate) async fn exchange_authorization_code(
    token_endpoint: &str,
    client_id: &str,
    client_secret: &str,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
) -> Result<CodeExchange> {
    let params = [
        ("code", code),
        ("client_id", client_id),
        ("client_secret", client_secret),
        ("redirect_uri", redirect_uri),
        ("grant_type", "authorization_code"),
        ("code_verifier", code_verifier),
    ];

    let response = build_http_client()
        .post(token_endpoint)
        .form(&params)
        .timeout(OAUTH_REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|err| Error::Auth(format!("OAuth code exchange request failed: {err}")))?;

    let status = response.status();
    let body = response.text().await.unwrap_or_default();

    if !status.is_success() {
        let detail = extract_api_error_message(status, &body);
        return Err(Error::User(format!(
            "Google OAuth code exchange failed ({detail}). Run `{REAUTH_CMD}` to try again."
        )));
    }

    let val: Value = serde_json::from_str(&body)
        .map_err(|e| Error::Auth(format!("Invalid JSON from OAuth token endpoint: {e}")))?;

    let refresh_token = val
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            Error::User(
                "Google returned no refresh token, so nothing was saved and the previous authorization \
                 (with whatever scopes it had) is still in force. Revoke this app at \
                 https://myaccount.google.com/permissions and run the auth flow again."
                    .to_string(),
            )
        })?
        .to_string();

    let scope = val
        .get("scope")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    Ok(CodeExchange {
        refresh_token,
        scope,
    })
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn resolve_token_expiry_with(
    access_token: &mut Option<String>,
    expiry_date_ms: Option<i64>,
    has_refresh_token: bool,
    now_ms: i64,
    checked_add_ms: impl FnOnce(u64) -> Option<SystemTime>,
) -> Option<SystemTime> {
    match (access_token.is_some(), expiry_date_ms) {
        (true, Some(exp_ms)) => {
            if exp_ms > now_ms.saturating_add(EXPIRY_BUFFER_MS) {
                let valid_ms = u64::try_from(exp_ms.saturating_sub(EXPIRY_BUFFER_MS)).unwrap_or(0);
                if let Some(exp) = checked_add_ms(valid_ms) {
                    Some(exp)
                } else {
                    *access_token = None;
                    None
                }
            } else {
                *access_token = None;
                None
            }
        }
        (true, None) if has_refresh_token => {
            // Without expiry_date we cannot tell if the saved access_token is still
            // valid; discard it so the first call refreshes via refresh_token.
            *access_token = None;
            None
        }
        _ => None,
    }
}

pub(crate) fn is_valid_profile(profile: &str) -> bool {
    !profile.is_empty()
        && profile
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Resolves the directory that holds `token.json`.
///
/// On Windows the base directory is `%APPDATA%`; everywhere else it is
/// `$XDG_CONFIG_HOME` when set and `~/.config` otherwise. A profile adds a subdirectory.
pub(crate) fn resolve_config_dir(
    xdg_config_home: Option<&str>,
    home_dir: Option<&str>,
    appdata: Option<&str>,
    profile: Option<&str>,
    windows: bool,
) -> Result<PathBuf> {
    let active_profile = profile.filter(|s| !s.is_empty());
    if let Some(p) = active_profile {
        if !is_valid_profile(p) {
            return Err(Error::User(
                "GOOGLE_MCP_PROFILE must contain only alphanumeric characters, hyphens, or underscores."
                    .to_string(),
            ));
        }
    }

    let config_base = if windows {
        let appdata = appdata.filter(|s| !s.is_empty()).ok_or_else(|| {
            Error::User("Cannot locate the OAuth token directory: APPDATA is not set.".to_string())
        })?;
        PathBuf::from(appdata)
    } else {
        match xdg_config_home.filter(|s| !s.is_empty()) {
            Some(xdg) => PathBuf::from(xdg),
            None => {
                let home = home_dir.filter(|s| !s.is_empty()).ok_or_else(|| {
                    Error::User(
                        "Cannot locate OAuth token: neither XDG_CONFIG_HOME nor HOME is set."
                            .to_string(),
                    )
                })?;
                PathBuf::from(home).join(".config")
            }
        }
    };

    let mut dir = config_base.join("google-docs-mcp");
    if let Some(p) = active_profile {
        dir = dir.join(p);
    }
    Ok(dir)
}

/// Resolves the path to `token.json` inside the configuration directory.
pub(crate) fn resolve_token_path(
    xdg_config_home: Option<&str>,
    home_dir: Option<&str>,
    appdata: Option<&str>,
    profile: Option<&str>,
    windows: bool,
) -> Result<PathBuf> {
    let dir = resolve_config_dir(xdg_config_home, home_dir, appdata, profile, windows)?;
    Ok(dir.join("token.json"))
}

fn credentials_candidates(
    config_dir: &Path,
    base_config_dir: &Path,
    fallback_path: Option<&Path>,
) -> Vec<PathBuf> {
    let mut candidates = vec![config_dir.join("credentials.json")];
    let base_creds = base_config_dir.join("credentials.json");
    if base_creds != candidates[0] {
        candidates.push(base_creds);
    }
    if let Some(extra) = fallback_path {
        let extra_buf = extra.to_path_buf();
        if !candidates.contains(&extra_buf) {
            candidates.push(extra_buf);
        }
    }
    candidates
}

fn describe_missing_credentials(
    credentials_path: &Path,
    env_id: Option<&str>,
    env_secret: Option<&str>,
) -> String {
    let creds = credentials_path.display();
    match (
        env_id.filter(|s| !s.is_empty()),
        env_secret.filter(|s| !s.is_empty()),
    ) {
        (Some(_), None) => format!(
            "GOOGLE_CLIENT_ID is set but GOOGLE_CLIENT_SECRET is not, so OAuth cannot start. Set GOOGLE_CLIENT_SECRET as well, or remove GOOGLE_CLIENT_ID and place a credentials.json file at {creds} instead."
        ),
        (None, Some(_)) => format!(
            "GOOGLE_CLIENT_SECRET is set but GOOGLE_CLIENT_ID is not, so OAuth cannot start. Set GOOGLE_CLIENT_ID as well, or remove GOOGLE_CLIENT_SECRET and place a credentials.json file at {creds} instead."
        ),
        _ => format!(
            "No OAuth credentials found. Either set GOOGLE_CLIENT_ID and GOOGLE_CLIENT_SECRET, or download your OAuth client JSON from the Google Cloud Console and save it as {creds}. Then run `{REAUTH_CMD}` to authorize."
        ),
    }
}

pub(crate) fn load_client_secrets(
    env_id: Option<&str>,
    env_secret: Option<&str>,
    candidates: &[PathBuf],
    hint_path: &Path,
) -> Result<(String, String)> {
    let clean_id = env_id.filter(|s| !s.is_empty());
    let clean_secret = env_secret.filter(|s| !s.is_empty());
    match (clean_id, clean_secret) {
        (Some(id), Some(secret)) => return Ok((id.to_string(), secret.to_string())),
        (Some(_), None) | (None, Some(_)) => {
            return Err(Error::User(describe_missing_credentials(
                hint_path,
                clean_id,
                clean_secret,
            )));
        }
        (None, None) => {}
    }

    for candidate in candidates {
        match std::fs::read_to_string(candidate) {
            Ok(content) => {
                let keys: Value = serde_json::from_str(&content).map_err(|_| {
                    Error::User(format!(
                        "{} is not valid JSON. Re-download the OAuth client JSON from the Google Cloud Console (APIs & Services -> Credentials -> your OAuth client -> Download JSON) and save it unmodified.",
                        candidate.display()
                    ))
                })?;
                return extract_client_secrets(&keys, candidate);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                return Err(Error::User(format!(
                    "credentials.json exists at {} but is not readable (EACCES). Fix its permissions, or set GOOGLE_CLIENT_ID and GOOGLE_CLIENT_SECRET instead.",
                    candidate.display()
                )));
            }
            Err(err) => return Err(Error::Io(err)),
        }
    }

    Err(Error::User(describe_missing_credentials(
        hint_path,
        clean_id,
        clean_secret,
    )))
}

fn extract_client_secrets(keys: &Value, credentials_path: &Path) -> Result<(String, String)> {
    let (section_name, key) = if let Some(installed) = keys.get("installed") {
        ("installed", installed)
    } else if let Some(web) = keys.get("web") {
        ("web", web)
    } else {
        let shape = keys
            .as_object()
            .map(|m| {
                let keys: Vec<&str> = m.keys().take(5).map(String::as_str).collect();
                if keys.is_empty() {
                    "no top-level keys".to_string()
                } else {
                    keys.join(", ")
                }
            })
            .unwrap_or_else(|| "no top-level keys".to_string());
        return Err(Error::User(format!(
            "{} has no \"installed\" or \"web\" section, so it is not an OAuth client file (found: {shape}). Download an OAuth 2.0 Client ID of type \"Desktop app\" from the Google Cloud Console; a service-account key will not work.",
            credentials_path.display()
        )));
    };

    let client_id = key
        .get("client_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let client_secret = key
        .get("client_secret")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    match (client_id, client_secret) {
        (Some(id), Some(secret)) => Ok((id.to_string(), secret.to_string())),
        _ => {
            let mut missing = Vec::new();
            if client_id.is_none() {
                missing.push("client_id");
            }
            if client_secret.is_none() {
                missing.push("client_secret");
            }
            Err(Error::User(format!(
                "{} is missing {} inside its \"{section_name}\" section. Re-download the OAuth client JSON from the Google Cloud Console and save it unmodified.",
                credentials_path.display(),
                missing.join(" and ")
            )))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PkcePair {
    pub verifier: String,
    pub challenge: String,
}

pub(crate) fn pkce_s256_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

fn random_hex_bytes(num_bytes: usize) -> Result<String> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut buf = vec![0u8; num_bytes];
    getrandom::getrandom(&mut buf)
        .map_err(|e| Error::Auth(format!("OS random generator unavailable: {e}")))?;
    let mut out = String::with_capacity(num_bytes * 2);
    for b in buf {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    Ok(out)
}

pub(crate) fn generate_pkce_pair() -> Result<PkcePair> {
    let mut buf = [0u8; 32];
    getrandom::getrandom(&mut buf)
        .map_err(|e| Error::Auth(format!("OS random generator unavailable: {e}")))?;
    let verifier = URL_SAFE_NO_PAD.encode(buf);
    let challenge = pkce_s256_challenge(&verifier);
    Ok(PkcePair {
        verifier,
        challenge,
    })
}

pub(crate) fn generate_oauth_state() -> Result<String> {
    random_hex_bytes(32)
}

fn append_query_param(url: &mut String, first: &mut bool, key: &str, value: &str) {
    url.push(if *first { '?' } else { '&' });
    *first = false;
    url.push_str(&crate::util::seg(key));
    url.push('=');
    url.push_str(&crate::util::seg(value));
}

pub(crate) fn build_authorization_url(
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    code_challenge: &str,
) -> String {
    build_authorization_url_at(
        GOOGLE_AUTH_ENDPOINT,
        client_id,
        redirect_uri,
        state,
        code_challenge,
    )
}

pub(crate) fn build_authorization_url_at(
    auth_endpoint: &str,
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    code_challenge: &str,
) -> String {
    let scopes = OAUTH_SCOPES.join(" ");
    let mut url = auth_endpoint.to_string();
    let mut first = !auth_endpoint.contains('?');
    for (key, value) in [
        ("client_id", client_id),
        ("redirect_uri", redirect_uri),
        ("response_type", "code"),
        ("scope", scopes.as_str()),
        ("access_type", "offline"),
        ("prompt", "consent"),
        ("state", state),
        ("code_challenge", code_challenge),
        ("code_challenge_method", "S256"),
    ] {
        append_query_param(&mut url, &mut first, key, value);
    }
    url
}

#[derive(Debug)]
enum CallbackAction {
    RespondAndContinue {
        status: &'static str,
        html: &'static str,
    },
    RespondAndFinish {
        status: &'static str,
        html: &'static str,
        outcome: Result<String>,
    },
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_oauth_callback_request(request_bytes: &[u8], expected_state: &str) -> CallbackAction {
    let text = String::from_utf8_lossy(request_bytes);
    let Some(request_line) = text.lines().next() else {
        return CallbackAction::RespondAndContinue {
            status: "400 Bad Request",
            html: "<h1>Bad Request</h1><p>Empty HTTP request.</p>",
        };
    };

    let mut parts = request_line.split_ascii_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");

    if method != "GET" {
        return CallbackAction::RespondAndContinue {
            status: "405 Method Not Allowed",
            html: "<h1>Method Not Allowed</h1>",
        };
    }

    let (req_path, query) = target.split_once('?').unwrap_or((target, ""));
    if req_path != "/" {
        return CallbackAction::RespondAndContinue {
            status: "404 Not Found",
            html: "<h1>Not Found</h1>",
        };
    }

    let mut code: Option<String> = None;
    let mut error: Option<String> = None;
    let mut state: Option<String> = None;

    for pair in query.split('&').filter(|s| !s.is_empty()) {
        let (raw_k, raw_v) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode(raw_k);
        let value = percent_decode(raw_v);
        match key.as_str() {
            "code" => code = Some(value),
            "error" => error = Some(value),
            "state" => state = Some(value),
            _ => {}
        }
    }

    if code.is_none() && error.is_none() {
        return CallbackAction::RespondAndContinue {
            status: "400 Bad Request",
            html: "<h1>Missing authorization code</h1><p>Return to the terminal and try again.</p>",
        };
    }

    if state.as_deref() != Some(expected_state) {
        return CallbackAction::RespondAndContinue {
            status: "400 Bad Request",
            html: "<h1>Invalid state parameter</h1><p>Possible CSRF attack. Please try again.</p>",
        };
    }

    if let Some(err) = error {
        return CallbackAction::RespondAndFinish {
            status: "200 OK",
            html: "<h1>Authorization failed</h1><p>You can close this tab.</p>",
            outcome: Err(Error::User(format!("Authorization error: {err}"))),
        };
    }

    match code.filter(|c| !c.is_empty()) {
        Some(auth_code) => CallbackAction::RespondAndFinish {
            status: "200 OK",
            html: "<h1>Authorization successful!</h1><p>You can close this tab.</p>",
            outcome: Ok(auth_code),
        },
        None => CallbackAction::RespondAndContinue {
            status: "400 Bad Request",
            html: "<h1>Missing authorization code</h1><p>Return to the terminal and try again.</p>",
        },
    }
}

async fn read_http_request(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 1024];
    loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= 16_384 {
            break;
        }
    }
    Ok(buf)
}

async fn write_http_response(stream: &mut TcpStream, status: &str, html_body: &str) {
    let full_html = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Google Workspace MCP</title></head><body>{html_body}</body></html>"
    );
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n{full_html}",
        full_html.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

async fn wait_for_oauth_callback(listener: TcpListener, expected_state: &str) -> Result<String> {
    let (tx, mut rx) = mpsc::channel::<Result<String>>(1);
    let wait_future = async {
        loop {
            tokio::select! {
                res = rx.recv() => {
                    return res.unwrap_or_else(|| {
                        Err(Error::Auth("OAuth callback listener closed unexpectedly.".to_string()))
                    });
                }
                accepted = listener.accept() => {
                    let (mut stream, _) = accepted?;
                    let state_copy = expected_state.to_string();
                    let tx_copy = tx.clone();
                    tokio::spawn(async move {
                        let read_res = tokio::time::timeout(
                            Duration::from_secs(10),
                            read_http_request(&mut stream),
                        )
                        .await;
                        let Ok(Ok(req_bytes)) = read_res else {
                            return;
                        };
                        if req_bytes.is_empty() {
                            return;
                        }
                        match parse_oauth_callback_request(&req_bytes, &state_copy) {
                            CallbackAction::RespondAndContinue { status, html } => {
                                write_http_response(&mut stream, status, html).await;
                            }
                            CallbackAction::RespondAndFinish {
                                status,
                                html,
                                outcome,
                            } => {
                                write_http_response(&mut stream, status, html).await;
                                let _ = tx_copy.send(outcome).await;
                            }
                        }
                    });
                }
            }
        }
    };

    tokio::time::timeout(OAUTH_CALLBACK_TIMEOUT, wait_future)
        .await
        .map_err(|_| {
            Error::User(
                "Timed out waiting for OAuth authorization callback after 5 minutes.".to_string(),
            )
        })?
}

fn create_private_dir_all(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)?;
    }
    Ok(())
}

fn write_private_file(dest: &Path, data: &[u8]) -> Result<()> {
    let parent = dest.parent().ok_or_else(|| {
        Error::User(format!(
            "Invalid token path without parent: {}",
            dest.display()
        ))
    })?;
    let rand_suffix = random_hex_bytes(8)?;
    let base_name = dest.file_name().and_then(|s| s.to_str()).unwrap_or("token");
    let tmp_path = parent.join(format!(".{base_name}.{rand_suffix}.tmp"));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }

    let write_res = (|| -> std::io::Result<()> {
        let mut file = opts.open(&tmp_path)?;
        file.write_all(data)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp_path, dest)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(Error::Io(err));
    }
    Ok(())
}

/// Saves the refresh token to `token_path` with mode `0600` on Unix.
///
/// If `token_path` already exists, prints a notice and keeps a `.bak` copy before overwriting.
pub(crate) fn save_refresh_token(
    token_path: &Path,
    refresh_token: &str,
) -> Result<Option<PathBuf>> {
    if let Some(parent) = token_path.parent() {
        create_private_dir_all(parent)?;
    }

    if std::fs::symlink_metadata(token_path).is_ok_and(|meta| meta.is_dir()) {
        return Err(Error::User(format!(
            "Cannot write token file because {} is a directory.",
            token_path.display()
        )));
    }

    let backup_path = match std::fs::read(token_path) {
        Ok(existing) => {
            let bak_path = PathBuf::from(format!("{}.bak", token_path.display()));
            println!(
                "Existing token found at {}; keeping backup at {} before overwriting.",
                token_path.display(),
                bak_path.display()
            );
            write_private_file(&bak_path, &existing)?;
            Some(bak_path)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(Error::Io(err)),
    };

    let mut payload = serde_json::to_string_pretty(&serde_json::json!({
        "refresh_token": refresh_token,
    }))
    .map_err(|e| Error::Auth(format!("Failed to serialize OAuth token: {e}")))?;
    payload.push('\n');

    write_private_file(token_path, payload.as_bytes())?;
    Ok(backup_path)
}

fn open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open")
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        let _ = std::process::Command::new("cmd")
            .raw_arg(format!("/c start \"\" \"{url}\""))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}

/// Runs the interactive OAuth 2.0 loopback login flow and stores `token.json`.
pub(crate) async fn run_oauth_login(profile: Option<&str>, no_browser: bool) -> Result<()> {
    if let Some(p) = profile {
        if !is_valid_profile(p) {
            return Err(Error::User(
                "GOOGLE_MCP_PROFILE must contain only alphanumeric characters, hyphens, or underscores."
                    .to_string(),
            ));
        }
    }

    let xdg = std::env::var("XDG_CONFIG_HOME").ok();
    let home = std::env::var("HOME").ok();
    let appdata = std::env::var("APPDATA").ok();
    let env_profile = std::env::var("GOOGLE_MCP_PROFILE").ok();
    let env_id = std::env::var("GOOGLE_CLIENT_ID").ok();
    let env_secret = std::env::var("GOOGLE_CLIENT_SECRET").ok();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

    let effective_profile = profile.or(env_profile.as_deref().filter(|s| !s.is_empty()));
    let config_dir = resolve_config_dir(
        xdg.as_deref(),
        home.as_deref(),
        appdata.as_deref(),
        effective_profile,
        cfg!(windows),
    )?;
    let base_config_dir = resolve_config_dir(
        xdg.as_deref(),
        home.as_deref(),
        appdata.as_deref(),
        None,
        cfg!(windows),
    )?;
    let token_path = resolve_token_path(
        xdg.as_deref(),
        home.as_deref(),
        appdata.as_deref(),
        effective_profile,
        cfg!(windows),
    )?;

    let cwd_creds = cwd.join("credentials.json");
    let candidates = credentials_candidates(&config_dir, &base_config_dir, Some(&cwd_creds));
    let hint_path = base_config_dir.join("credentials.json");
    let (client_id, client_secret) = load_client_secrets(
        env_id.as_deref().filter(|s| !s.is_empty()),
        env_secret.as_deref().filter(|s| !s.is_empty()),
        &candidates,
        &hint_path,
    )?;

    let pkce = generate_pkce_pair()?;
    let state = generate_oauth_state()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}");
    let auth_url = build_authorization_url(&client_id, &redirect_uri, &state, &pkce.challenge);

    if std::fs::symlink_metadata(&token_path).is_ok() {
        println!(
            "Existing token found at {}; it will be backed up to {}.bak before overwriting.",
            token_path.display(),
            token_path.display()
        );
    }

    println!("Authorize this application by visiting this URL:\n\n{auth_url}\n");
    let _ = std::io::stdout().flush();

    if !no_browser {
        open_browser(&auth_url);
    }

    let code = wait_for_oauth_callback(listener, &state).await?;
    let token_endpoint = Endpoints::from_env().oauth_token;
    let exchange = exchange_authorization_code(
        &token_endpoint,
        &client_id,
        &client_secret,
        &code,
        &redirect_uri,
        &pkce.verifier,
    )
    .await?;

    let _ = save_refresh_token(&token_path, &exchange.refresh_token)?;
    println!("Token saved to {}", token_path.display());
    let scopes_display = exchange.scope.as_deref().unwrap_or("(not reported)");
    println!("Authorization complete. Granted scopes: {scopes_display}");
    Ok(())
}

#[derive(Debug)]
pub struct Ctx {
    pub client: OnceCell<GoogleClient>,
    pub endpoints: Endpoints,
}

impl Ctx {
    pub fn new(endpoints: Endpoints) -> Self {
        Self {
            client: OnceCell::new(),
            endpoints,
        }
    }

    pub fn with_token(endpoints: Endpoints, token: impl Into<String>) -> Self {
        let cell = OnceCell::new();
        let _ = cell.set(GoogleClient::new(
            Arc::new(Auth::static_token(token)),
            endpoints.clone(),
        ));
        Self {
            client: cell,
            endpoints,
        }
    }

    pub async fn client(&self) -> Result<&GoogleClient> {
        self.client
            .get_or_try_init(|| async {
                let auth = Arc::new(
                    Auth::from_env()?.with_token_endpoint(self.endpoints.oauth_token.clone()),
                );
                Ok(GoogleClient::new(auth, self.endpoints.clone()))
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn profile_validation_matches_regex() {
        assert!(is_valid_profile("work_1-prod"));
        assert!(is_valid_profile("A0_z-9"));
        assert!(!is_valid_profile(""));
        assert!(!is_valid_profile("../escape"));
        assert!(!is_valid_profile("bad/slash"));
        assert!(!is_valid_profile("bad.dot"));
        assert!(!is_valid_profile("bad space"));
    }

    #[test]
    fn resolve_token_path_xdg_and_profile() {
        let p1 =
            resolve_token_path(Some("/tmp/xdg"), Some("/tmp/home"), None, None, false).unwrap();
        assert_eq!(p1, PathBuf::from("/tmp/xdg/google-docs-mcp/token.json"));

        let p2 =
            resolve_token_path(None, Some("/tmp/home"), None, Some("profile-1"), false).unwrap();
        assert_eq!(
            p2,
            PathBuf::from("/tmp/home/.config/google-docs-mcp/profile-1/token.json")
        );

        let err =
            resolve_token_path(None, Some("/tmp/home"), None, Some("../evil"), false).unwrap_err();
        assert!(matches!(err, Error::User(_)));
        assert!(err.to_string().contains("GOOGLE_MCP_PROFILE"));
    }

    #[test]
    fn resolve_token_path_windows_and_unix_portability() {
        let win_appdata = r"C:\Users\example\AppData\Roaming";
        let win_default =
            resolve_token_path(Some("/ignored/xdg"), None, Some(win_appdata), None, true).unwrap();
        assert_eq!(
            win_default,
            PathBuf::from(win_appdata)
                .join("google-docs-mcp")
                .join("token.json")
        );

        let win_profile =
            resolve_token_path(None, None, Some(win_appdata), Some("work_1"), true).unwrap();
        assert_eq!(
            win_profile,
            PathBuf::from(win_appdata)
                .join("google-docs-mcp")
                .join("work_1")
                .join("token.json")
        );

        let win_missing =
            resolve_token_path(None, Some("/home/ignored"), None, None, true).unwrap_err();
        assert!(matches!(win_missing, Error::User(_)));
        assert!(win_missing.to_string().contains("APPDATA"));

        let mac_default =
            resolve_token_path(None, Some("/Users/example"), Some(win_appdata), None, false)
                .unwrap();
        assert_eq!(
            mac_default,
            PathBuf::from("/Users/example/.config/google-docs-mcp/token.json")
        );

        let unix_missing =
            resolve_token_path(None, None, Some(win_appdata), None, false).unwrap_err();
        assert!(matches!(unix_missing, Error::User(_)));
    }

    #[test]
    fn missing_token_returns_user_error_without_creating_file() {
        let tmp = TempDir::new().unwrap();
        let creds = tmp.path().join("credentials.json");
        let err = Auth::load_from_env(AuthEnv {
            xdg_config_home: Some(tmp.path().to_str().unwrap()),
            home_dir: None,
            appdata: Some(tmp.path().to_str().unwrap()),
            profile: None,
            env_client_id: Some("cid"),
            env_client_secret: Some("csec"),
            credentials_path: &creds,
            token_endpoint: Endpoints::google().oauth_token,
        })
        .unwrap_err();

        assert!(matches!(err, Error::User(_)));
        assert!(err.to_string().contains("gworkspace-mcp auth"));
        assert!(!tmp
            .path()
            .join("google-docs-mcp")
            .join("token.json")
            .exists());
    }

    #[test]
    fn loads_token_and_credentials_json_fallback() {
        let tmp = TempDir::new().unwrap();
        let token_dir = tmp.path().join("google-docs-mcp").join("prof_1");
        std::fs::create_dir_all(&token_dir).unwrap();
        let token_path = token_dir.join("token.json");
        std::fs::write(&token_path, r#"{"refresh_token":"rt-123"}"#).unwrap();

        let creds_path = tmp.path().join("credentials.json");
        std::fs::write(
            &creds_path,
            r#"{"installed":{"client_id":"cid-json","client_secret":"csec-json"}}"#,
        )
        .unwrap();

        let auth = Auth::load_from_env(AuthEnv {
            xdg_config_home: Some(tmp.path().to_str().unwrap()),
            home_dir: None,
            appdata: Some(tmp.path().to_str().unwrap()),
            profile: Some("prof_1"),
            env_client_id: None,
            env_client_secret: None,
            credentials_path: &creds_path,
            token_endpoint: Endpoints::google().oauth_token,
        })
        .unwrap();

        assert_eq!(auth.client_id.as_deref(), Some("cid-json"));
        assert_eq!(auth.client_secret.as_deref(), Some("csec-json"));
    }

    #[test]
    fn loads_credentials_json_from_config_dir() {
        let tmp = TempDir::new().unwrap();
        let base_dir = tmp.path().join("google-docs-mcp");
        let token_dir = base_dir.join("work");
        std::fs::create_dir_all(&token_dir).unwrap();
        std::fs::write(token_dir.join("token.json"), r#"{"refresh_token":"rt-1"}"#).unwrap();
        std::fs::write(
            base_dir.join("credentials.json"),
            r#"{"installed":{"client_id":"cid-cfg","client_secret":"csec-cfg"}}"#,
        )
        .unwrap();

        let missing_cwd_creds = tmp.path().join("nonexistent-credentials.json");
        let auth = Auth::load_from_env(AuthEnv {
            xdg_config_home: Some(tmp.path().to_str().unwrap()),
            home_dir: None,
            appdata: Some(tmp.path().to_str().unwrap()),
            profile: Some("work"),
            env_client_id: None,
            env_client_secret: None,
            credentials_path: &missing_cwd_creds,
            token_endpoint: Endpoints::google().oauth_token,
        })
        .unwrap();

        assert_eq!(auth.client_id.as_deref(), Some("cid-cfg"));
        assert_eq!(auth.client_secret.as_deref(), Some("csec-cfg"));
    }

    #[tokio::test]
    async fn lazy_refresh_caches_token_and_coalesces_concurrent_calls() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .and(body_string_contains("grant_type=refresh_token"))
            .and(body_string_contains("refresh_token=rt-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "fresh-tok-1",
                "expires_in": 3600,
                "token_type": "Bearer"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let endpoints = Endpoints::mock(&server.uri());
        let auth = Arc::new(Auth::from_refresh_credentials(
            "cid",
            "csec",
            "rt-1",
            endpoints.oauth_token,
        ));

        let (r1, r2, r3) = tokio::join!(
            auth.access_token(),
            auth.access_token(),
            auth.access_token()
        );
        assert_eq!(r1.unwrap(), "fresh-tok-1");
        assert_eq!(r2.unwrap(), "fresh-tok-1");
        assert_eq!(r3.unwrap(), "fresh-tok-1");
    }

    #[tokio::test]
    async fn refresh_retries_on_503_and_maps_invalid_grant_to_user_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(503).set_body_string("temporarily unavailable"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "recovered-tok",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;

        let endpoints = Endpoints::mock(&server.uri());
        let auth = Auth::from_refresh_credentials("cid", "csec", "rt-retry", endpoints.oauth_token);
        let tok = auth.access_token().await.expect("refresh retries on 503");
        assert_eq!(tok, "recovered-tok");

        let server2 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": "invalid_grant",
                "error_description": "Token has been expired or revoked."
            })))
            .expect(1)
            .mount(&server2)
            .await;

        let endpoints2 = Endpoints::mock(&server2.uri());
        let auth2 =
            Auth::from_refresh_credentials("cid", "csec", "rt-revoked", endpoints2.oauth_token);
        let err = auth2
            .access_token()
            .await
            .expect_err("invalid_grant returns UserError");
        assert!(matches!(err, Error::User(_)));
        assert!(err.to_string().contains("gworkspace-mcp auth"));
    }

    #[tokio::test]
    async fn ctx_with_token_provides_ready_client_without_disk() {
        let server = MockServer::start().await;
        let ctx = Ctx::with_token(Endpoints::mock(&server.uri()), "tok-abc");
        let client = ctx.client().await.expect("client initializes");
        assert_eq!(client.endpoints().docs, format!("{}/docs/v1", server.uri()));
    }

    #[tokio::test]
    async fn token_without_expiry_date_and_with_refresh_token_triggers_refresh() {
        let tmp = TempDir::new().unwrap();
        let token_dir = tmp.path().join("google-docs-mcp");
        std::fs::create_dir_all(&token_dir).unwrap();
        std::fs::write(
            token_dir.join("token.json"),
            r#"{"access_token":"stale-tok","refresh_token":"rt-fresh"}"#,
        )
        .unwrap();

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .and(body_string_contains("refresh_token=rt-fresh"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "refreshed-tok",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;

        let creds_path = tmp.path().join("credentials.json");
        let auth = Auth::load_from_env(AuthEnv {
            xdg_config_home: Some(tmp.path().to_str().unwrap()),
            home_dir: None,
            appdata: Some(tmp.path().to_str().unwrap()),
            profile: None,
            env_client_id: Some("cid"),
            env_client_secret: Some("csec"),
            credentials_path: &creds_path,
            token_endpoint: Endpoints::mock(&server.uri()).oauth_token,
        })
        .unwrap();

        let tok = auth.access_token().await.expect("refreshes stale token");
        assert_eq!(tok, "refreshed-tok");
    }

    #[tokio::test]
    async fn invalidate_access_token_clears_matching_token_when_refreshable() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "tok-1",
                "expires_in": 3600
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "tok-2",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;

        let auth = Auth::from_refresh_credentials(
            "cid",
            "csec",
            "rt-1",
            Endpoints::mock(&server.uri()).oauth_token,
        );
        assert_eq!(auth.access_token().await.unwrap(), "tok-1");
        assert!(auth.invalidate_access_token("tok-1").await);
        assert_eq!(auth.access_token().await.unwrap(), "tok-2");

        let static_auth = Auth::static_token("fixed");
        assert!(!static_auth.invalidate_access_token("fixed").await);
    }

    #[test]
    fn system_time_expiry_past_time_is_expired() {
        let tmp = TempDir::new().unwrap();
        let token_dir = tmp.path().join("google-docs-mcp");
        std::fs::create_dir_all(&token_dir).unwrap();
        std::fs::write(
            token_dir.join("token.json"),
            r#"{"access_token":"old-tok","refresh_token":"rt-1","expiry_date":1000}"#,
        )
        .unwrap();

        let creds_path = tmp.path().join("credentials.json");
        let auth = Auth::load_from_env(AuthEnv {
            xdg_config_home: Some(tmp.path().to_str().unwrap()),
            home_dir: None,
            appdata: Some(tmp.path().to_str().unwrap()),
            profile: None,
            env_client_id: Some("cid"),
            env_client_secret: Some("csec"),
            credentials_path: &creds_path,
            token_endpoint: Endpoints::google().oauth_token,
        })
        .unwrap();

        let state = auth.state.try_lock().unwrap();
        assert!(state.access_token.is_none());
        assert!(state.expires_at.is_none());
    }

    #[test]
    fn build_authorization_url_and_pkce_include_required_params() {
        let pkce = generate_pkce_pair().unwrap();
        assert_eq!(pkce.verifier.len(), 43);
        let is_rfc7636 = pkce
            .verifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'));
        assert!(is_rfc7636);
        assert_eq!(pkce_s256_challenge(&pkce.verifier), pkce.challenge);
        assert_eq!(
            pkce_s256_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );

        let url = build_authorization_url(
            "cid-test",
            "http://127.0.0.1:54321",
            "state-xyz",
            &pkce.challenge,
        );
        assert!(url.starts_with("https://accounts.google.com/o/oauth2/v2/auth?"));
        assert!(url.contains("client_id=cid-test"));
        assert!(url.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A54321"));
        assert!(url.contains("response_type=code"));
        assert!(url.contains("access_type=offline"));
        assert!(url.contains("prompt=consent"));
        assert!(url.contains("state=state-xyz"));
        assert!(url.contains(&format!("code_challenge={}", pkce.challenge)));
        assert!(url.contains("code_challenge_method=S256"));
        for scope in OAUTH_SCOPES {
            assert!(
                url.contains(&crate::util::seg(scope)),
                "missing scope {scope} in {url}"
            );
        }
    }

    #[tokio::test]
    async fn exchange_authorization_code_sends_pkce_and_handles_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .and(body_string_contains("grant_type=authorization_code"))
            .and(body_string_contains("code=auth-code-1"))
            .and(body_string_contains("client_id=cid-1"))
            .and(body_string_contains("client_secret=csec-1"))
            .and(body_string_contains(
                "redirect_uri=http%3A%2F%2F127.0.0.1%3A51234",
            ))
            .and(body_string_contains("code_verifier=verifier-abc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "at-1",
                "refresh_token": "rt-issued",
                "scope": "https://www.googleapis.com/auth/drive",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;

        let endpoints = Endpoints::mock(&server.uri());
        let exchanged = exchange_authorization_code(
            &endpoints.oauth_token,
            "cid-1",
            "csec-1",
            "auth-code-1",
            "http://127.0.0.1:51234",
            "verifier-abc",
        )
        .await
        .expect("code exchange succeeds");
        assert_eq!(exchanged.refresh_token, "rt-issued");
        assert_eq!(
            exchanged.scope.as_deref(),
            Some("https://www.googleapis.com/auth/drive")
        );

        let no_rt_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "at-only",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&no_rt_server)
            .await;

        let no_rt_endpoint = Endpoints::mock(&no_rt_server.uri()).oauth_token;
        let no_rt_res = exchange_authorization_code(
            &no_rt_endpoint,
            "cid-1",
            "csec-1",
            "auth-code-2",
            "http://127.0.0.1:51234",
            "verifier-abc",
        )
        .await;
        let err_no_rt = no_rt_res.err().expect("missing refresh token must fail");
        assert!(matches!(err_no_rt, Error::User(_)));
        assert!(err_no_rt
            .to_string()
            .contains("myaccount.google.com/permissions"));

        let err_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": "invalid_grant",
                "error_description": "Malformed auth code."
            })))
            .expect(1)
            .mount(&err_server)
            .await;

        let err_endpoint = Endpoints::mock(&err_server.uri()).oauth_token;
        let bad_res = exchange_authorization_code(
            &err_endpoint,
            "cid-1",
            "csec-1",
            "bad-code",
            "http://127.0.0.1:51234",
            "verifier-abc",
        )
        .await;
        let err_bad = bad_res.err().expect("400 response must fail");
        assert!(matches!(err_bad, Error::User(_)));
        assert!(err_bad.to_string().contains("Malformed auth code."));
    }

    #[test]
    fn parse_oauth_callback_request_handles_success_csrf_error_and_favicon() {
        let favicon = b"GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
        assert!(matches!(
            parse_oauth_callback_request(favicon, "good-state"),
            CallbackAction::RespondAndContinue {
                status: "404 Not Found",
                ..
            }
        ));

        let bad_state = b"GET /?code=abc&state=wrong HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
        assert!(matches!(
            parse_oauth_callback_request(bad_state, "good-state"),
            CallbackAction::RespondAndContinue {
                status: "400 Bad Request",
                ..
            }
        ));

        let oauth_err =
            b"GET /?error=access_denied&state=good-state HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
        match parse_oauth_callback_request(oauth_err, "good-state") {
            CallbackAction::RespondAndFinish {
                outcome: Err(e), ..
            } => {
                assert!(e.to_string().contains("access_denied"));
            }
            other => panic!("unexpected action: {other:?}"),
        }

        let ok_req = b"GET /?code=4%2F0AfJohX&state=good-state HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
        match parse_oauth_callback_request(ok_req, "good-state") {
            CallbackAction::RespondAndFinish {
                status: "200 OK",
                outcome: Ok(code),
                ..
            } => assert_eq!(code, "4/0AfJohX"),
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn save_refresh_token_writes_private_file_and_creates_bak_on_overwrite() {
        let tmp = TempDir::new().unwrap();
        let token_path = tmp.path().join("google-docs-mcp").join("token.json");

        let first_bak = save_refresh_token(&token_path, "rt-first").unwrap();
        assert!(first_bak.is_none());
        let first_json: Value =
            serde_json::from_str(&std::fs::read_to_string(&token_path).unwrap()).unwrap();
        assert_eq!(first_json, json!({ "refresh_token": "rt-first" }));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&token_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let second_bak = save_refresh_token(&token_path, "rt-second").unwrap();
        let bak_path = second_bak.expect("overwrite creates .bak");
        assert_eq!(
            bak_path,
            tmp.path().join("google-docs-mcp").join("token.json.bak")
        );
        let bak_json: Value =
            serde_json::from_str(&std::fs::read_to_string(&bak_path).unwrap()).unwrap();
        assert_eq!(bak_json, json!({ "refresh_token": "rt-first" }));

        let second_json: Value =
            serde_json::from_str(&std::fs::read_to_string(&token_path).unwrap()).unwrap();
        assert_eq!(second_json, json!({ "refresh_token": "rt-second" }));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let bak_mode = std::fs::metadata(&bak_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(bak_mode, 0o600);
        }
    }

    #[tokio::test]
    async fn wait_for_oauth_callback_ignores_favicon_and_bad_state_then_accepts_code() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server_task =
            tokio::spawn(async move { wait_for_oauth_callback(listener, "expected-state").await });

        let mut s1 = TcpStream::connect(addr).await.unwrap();
        let req1 = b"GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
        s1.write_all(req1).await.unwrap();
        let mut resp1 = String::new();
        s1.read_to_string(&mut resp1).await.unwrap();
        assert!(resp1.starts_with("HTTP/1.1 404 Not Found"));

        let mut s2 = TcpStream::connect(addr).await.unwrap();
        let req2 = b"GET /?code=bad&state=wrong HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
        s2.write_all(req2).await.unwrap();
        let mut resp2 = String::new();
        s2.read_to_string(&mut resp2).await.unwrap();
        assert!(resp2.starts_with("HTTP/1.1 400 Bad Request"));

        let mut s3 = TcpStream::connect(addr).await.unwrap();
        let req3 =
            b"GET /?code=good%2Dcode&state=expected-state HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
        s3.write_all(req3).await.unwrap();
        let mut resp3 = String::new();
        s3.read_to_string(&mut resp3).await.unwrap();
        assert!(resp3.starts_with("HTTP/1.1 200 OK"));
        assert!(resp3.contains("Authorization successful!"));

        let code = server_task.await.unwrap().unwrap();
        assert_eq!(code, "good-code");
    }

    #[test]
    fn extract_client_secrets_recommends_desktop_app_only_and_accepts_web() {
        let err = extract_client_secrets(&json!({}), Path::new("/tmp/credentials.json"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("\"Desktop app\""));
        assert!(!err.contains("Web application"));

        let web_creds = json!({
            "web": {
                "client_id": "web-cid",
                "client_secret": "web-csec"
            }
        });
        assert_eq!(
            extract_client_secrets(&web_creds, Path::new("/tmp/credentials.json")).unwrap(),
            ("web-cid".to_string(), "web-csec".to_string())
        );
    }

    #[test]
    fn huge_expiry_date_never_panics_and_overflow_discards_access_token() {
        let tmp = TempDir::new().unwrap();
        let token_dir = tmp.path().join("google-docs-mcp");
        std::fs::create_dir_all(&token_dir).unwrap();
        std::fs::write(
            token_dir.join("token.json"),
            r#"{"access_token":"x","refresh_token":"r","expiry_date":9223372036854775807}"#,
        )
        .unwrap();

        let creds_path = tmp.path().join("credentials.json");
        let auth = Auth::load_from_env(AuthEnv {
            xdg_config_home: Some(tmp.path().to_str().unwrap()),
            home_dir: None,
            appdata: Some(tmp.path().to_str().unwrap()),
            profile: None,
            env_client_id: Some("cid"),
            env_client_secret: Some("csec"),
            credentials_path: &creds_path,
            token_endpoint: Endpoints::google().oauth_token,
        })
        .expect("out-of-range expiry_date must not panic");
        assert_eq!(auth.client_id.as_deref(), Some("cid"));

        // Simulate a platform where checked_add overflows SystemTime (e.g. Windows FILETIME).
        let mut token = Some("x".to_string());
        let exp = resolve_token_expiry_with(&mut token, Some(i64::MAX), true, 1_000, |_| None);
        assert!(exp.is_none());
        assert!(token.is_none());
    }

    #[test]
    fn partial_env_credentials_rejected_even_when_credentials_json_exists() {
        let tmp = TempDir::new().unwrap();
        let token_dir = tmp.path().join("google-docs-mcp");
        std::fs::create_dir_all(&token_dir).unwrap();
        std::fs::write(token_dir.join("token.json"), r#"{"refresh_token":"rt-1"}"#).unwrap();

        let creds_path = tmp.path().join("credentials.json");
        std::fs::write(
            &creds_path,
            r#"{"installed":{"client_id":"cid-json","client_secret":"csec-json"}}"#,
        )
        .unwrap();

        for (env_id, env_secret, expected_msg) in [
            (
                Some("only-id"),
                None,
                "GOOGLE_CLIENT_ID is set but GOOGLE_CLIENT_SECRET is not",
            ),
            (
                None,
                Some("only-sec"),
                "GOOGLE_CLIENT_SECRET is set but GOOGLE_CLIENT_ID is not",
            ),
            (
                Some("only-id"),
                Some(""),
                "GOOGLE_CLIENT_ID is set but GOOGLE_CLIENT_SECRET is not",
            ),
        ] {
            let err = load_client_secrets(
                env_id,
                env_secret,
                std::slice::from_ref(&creds_path),
                &creds_path,
            )
            .unwrap_err();
            assert!(matches!(err, Error::User(_)));
            assert!(err.to_string().contains(expected_msg));
        }

        let err = Auth::load_from_env(AuthEnv {
            xdg_config_home: Some(tmp.path().to_str().unwrap()),
            home_dir: None,
            appdata: Some(tmp.path().to_str().unwrap()),
            profile: None,
            env_client_id: Some("only-id"),
            env_client_secret: None,
            credentials_path: &creds_path,
            token_endpoint: Endpoints::google().oauth_token,
        })
        .unwrap_err();
        assert!(matches!(err, Error::User(_)));
        assert!(err
            .to_string()
            .contains("GOOGLE_CLIENT_ID is set but GOOGLE_CLIENT_SECRET is not"));
    }
}
