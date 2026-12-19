//! Tidal OAuth 2.0 device flow, token refresh and session lookup.
//!
//! Tokens and credentials never get logged from this module.
//!
//! Error classification is deliberately conservative: only a real
//! authorization rejection from the server becomes [`AuthError::Rejected`];
//! anything that looks like a transport problem (send/read failure, 5xx, 429)
//! becomes [`AuthError::Transport`] so callers never sign the user out on a
//! flaky network.

use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::Value;

use crate::config::Config;

pub const AUTH_BASE: &str = "https://auth.tidal.com/v1/oauth2";
pub const API_V1_BASE: &str = "https://api.tidal.com/v1";
pub const DEFAULT_CLIENT_ID: &str = "4N3n6Q1x95LL5K7p";
pub const DEFAULT_CLIENT_SECRET: &str = "oKOXfJW371cX6xaZ0PyhgGNBdNLlBZd4AKKYougMjik=";
pub const SCOPE: &str = "r_usr w_usr w_sub";

/// User agent of the Android Tidal webview client, required by the TV/device
/// OAuth endpoints.
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 12; wv) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/91.0.4472.114 Safari/537.36";
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const DEVICE_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:device_code";
const DEFAULT_POLL_INTERVAL_SECS: u64 = 5;
/// Conservative fallback when `/device_authorization` omits `expiresIn`.
const DEFAULT_DEVICE_EXPIRES_IN_SECS: u64 = 300;
const ERROR_SNIPPET_MAX_CHARS: usize = 200;

#[derive(Clone, Debug, PartialEq)]
pub struct DeviceAuthStart {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri_complete: String,
    pub interval: u64,
    /// Lifetime of the device code in seconds (`expiresIn`).
    pub expires_in: u64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in: u64,
    pub user: Option<TokenUser>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TokenUser {
    #[serde(rename = "userId")]
    pub user_id: u64,
    #[serde(rename = "countryCode", default)]
    pub country_code: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SessionInfo {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    #[serde(rename = "userId")]
    pub user_id: u64,
    #[serde(rename = "countryCode")]
    pub country_code: String,
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum AuthError {
    /// Send/read failure, 5xx or 429: never signs the user out.
    #[error("network error: {0}")]
    Transport(String),
    /// 400/401 on the token endpoint, 401 on sessions, other 4xx.
    #[error("authorization rejected: {0}")]
    Rejected(String),
}

#[derive(Debug)]
pub enum DevicePoll {
    Authorized(TokenResponse),
    Pending,
    /// RFC 8628 `slow_down`: `Some(interval)` when the server supplied a new
    /// interval, `None` when the caller must apply the default +5 s backoff.
    SlowDown(Option<u64>),
    Expired,
    AccessDenied,
    Failed(String),
}

/// Wire shape of `POST /device_authorization`; `interval` is parsed leniently
/// because the server may omit it or send it as a number/string.
#[derive(Deserialize)]
struct DeviceAuthWire {
    #[serde(rename = "deviceCode")]
    device_code: String,
    #[serde(rename = "userCode")]
    user_code: String,
    #[serde(rename = "verificationUriComplete")]
    verification_uri_complete: String,
    #[serde(default)]
    interval: Option<Value>,
    #[serde(rename = "expiresIn", default)]
    expires_in: Option<Value>,
}

/// Client id override from config, or the built-in TV client id.
pub fn client_id(cfg: &Config) -> &str {
    override_or_default(cfg.client_id.as_deref(), DEFAULT_CLIENT_ID)
}

/// Client secret override from config, or the built-in TV client secret.
pub fn client_secret(cfg: &Config) -> &str {
    override_or_default(cfg.client_secret.as_deref(), DEFAULT_CLIENT_SECRET)
}

fn override_or_default<'a>(value: Option<&'a str>, default: &'a str) -> &'a str {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(default)
}

/// Shared HTTP client with the Android webview user agent and a 30 s timeout.
pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(HTTP_TIMEOUT)
        .build()
        .expect("failed to build HTTP client")
}

/// HTTP client that never follows redirects, used for non-idempotent writes:
/// a 3xx response is surfaced to the caller as an unknown outcome instead of
/// automatically replaying the request against the redirect target.
pub fn http_client_no_redirect() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(HTTP_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("failed to build HTTP client")
}

/// Starts the OAuth device flow: requests a device/user code pair that the
/// user enters at `verificationUriComplete`.
///
/// Non-2xx responses produce an error containing the status and the server's
/// `error_description`/`error` (or a body snippet).
pub async fn start_device_flow(
    http: &reqwest::Client,
    auth_base: &str,
    client_id: &str,
) -> anyhow::Result<DeviceAuthStart> {
    let response = http
        .post(endpoint(auth_base, "device_authorization"))
        .form(&[("client_id", client_id), ("scope", SCOPE)])
        .send()
        .await
        .map_err(|err| anyhow::anyhow!("device authorization request failed: {err}"))?;

    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|err| anyhow::anyhow!("could not read device authorization response: {err}"))?;

    if !status.is_success() {
        anyhow::bail!(
            "device authorization failed: {}",
            http_failure(status, &body)
        );
    }

    let wire: DeviceAuthWire = serde_json::from_str(&body).map_err(|err| {
        anyhow::anyhow!("invalid device authorization response ({status}): {err}")
    })?;
    Ok(DeviceAuthStart {
        device_code: wire.device_code,
        user_code: wire.user_code,
        verification_uri_complete: wire.verification_uri_complete,
        interval: wire
            .interval
            .as_ref()
            .and_then(json_u64)
            .unwrap_or(DEFAULT_POLL_INTERVAL_SECS),
        expires_in: wire
            .expires_in
            .as_ref()
            .and_then(json_u64)
            .unwrap_or(DEFAULT_DEVICE_EXPIRES_IN_SECS),
    })
}

/// Polls the token endpoint once for a pending device authorization.
///
/// The client credentials travel in the `Authorization: Basic` header (a form
/// `client_secret` would yield AAC-only tokens). OAuth polling errors are
/// mapped to [`DevicePoll`] variants; anything unexpected becomes
/// [`DevicePoll::Failed`] with a diagnostic message.
pub async fn poll_device_token(
    http: &reqwest::Client,
    auth_base: &str,
    client_id: &str,
    client_secret: &str,
    device_code: &str,
) -> DevicePoll {
    let response = match http
        .post(endpoint(auth_base, "token"))
        .basic_auth(client_id, Some(client_secret))
        .form(&[
            ("client_id", client_id),
            ("grant_type", DEVICE_GRANT_TYPE),
            ("device_code", device_code),
            ("scope", SCOPE),
        ])
        .send()
        .await
    {
        Ok(response) => response,
        Err(err) => return DevicePoll::Failed(format!("request failed: {err}")),
    };

    let status = response.status();
    let body = match response.text().await {
        Ok(body) => body,
        Err(err) => return DevicePoll::Failed(format!("could not read response: {err}")),
    };

    if status.is_success() {
        return match serde_json::from_str::<TokenResponse>(&body) {
            Ok(token) => DevicePoll::Authorized(token),
            Err(err) => DevicePoll::Failed(format!("invalid token response: {err}")),
        };
    }

    if status == StatusCode::BAD_REQUEST {
        if let Ok(value) = serde_json::from_str::<Value>(&body) {
            match value.get("error").and_then(Value::as_str).map(str::trim) {
                Some("authorization_pending") => return DevicePoll::Pending,
                Some("slow_down") => {
                    let interval = value.get("interval").and_then(json_u64);
                    return DevicePoll::SlowDown(interval);
                }
                Some("expired_token") => return DevicePoll::Expired,
                Some("access_denied") => return DevicePoll::AccessDenied,
                _ => {}
            }
        }
    }

    DevicePoll::Failed(http_failure(status, &body))
}

/// Exchanges a refresh token for a fresh access token.
///
/// Client credentials travel in `Authorization: Basic`. 400/401 (and other
/// 4xx) are reported as [`AuthError::Rejected`]; send/read failures, 5xx and
/// 429 as [`AuthError::Transport`] so the caller keeps the session.
pub async fn refresh_access_token(
    http: &reqwest::Client,
    auth_base: &str,
    client_id: &str,
    client_secret: &str,
    refresh_token: &str,
) -> Result<TokenResponse, AuthError> {
    let response = http
        .post(endpoint(auth_base, "token"))
        .basic_auth(client_id, Some(client_secret))
        .form(&[
            ("client_id", client_id),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ])
        .send()
        .await
        .map_err(|err| AuthError::Transport(err.to_string()))?;

    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|err| AuthError::Transport(err.to_string()))?;

    if status.is_success() {
        return serde_json::from_str::<TokenResponse>(&body)
            .map_err(|err| AuthError::Transport(format!("invalid token response: {err}")));
    }
    // Request Timeout is transient (like 5xx/429): never treat it as an
    // authorization rejection, or automatic retries would drop credentials.
    if status == StatusCode::REQUEST_TIMEOUT {
        return Err(AuthError::Transport(format!("request timeout {status}")));
    }
    if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
        return Err(AuthError::Transport(format!("server error {status}")));
    }
    if status.is_client_error() {
        let detail = redact_sensitive_detail(
            &rejection_detail(status, &body),
            &[refresh_token, client_secret],
        );
        return Err(AuthError::Rejected(detail));
    }
    Err(AuthError::Transport(format!("unexpected HTTP {status}")))
}

/// Fetches the current Tidal session (`GET /sessions`) for an access token.
///
/// 401 and other 4xx are [`AuthError::Rejected`]; send/read failures, 5xx and
/// 429 are [`AuthError::Transport`].
pub async fn fetch_session(
    http: &reqwest::Client,
    api_base: &str,
    access_token: &str,
) -> Result<SessionInfo, AuthError> {
    let response = http
        .get(endpoint(api_base, "sessions"))
        .bearer_auth(access_token)
        .send()
        .await
        .map_err(|err| AuthError::Transport(err.to_string()))?;

    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|err| AuthError::Transport(err.to_string()))?;

    if status.is_success() {
        return serde_json::from_str::<SessionInfo>(&body)
            .map_err(|err| AuthError::Transport(format!("invalid session response: {err}")));
    }
    // 408 Request Timeout is transient, like 5xx/429: never a rejection.
    if status == StatusCode::REQUEST_TIMEOUT {
        return Err(AuthError::Transport(format!("request timeout {status}")));
    }
    if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
        return Err(AuthError::Transport(format!("server error {status}")));
    }
    if status.is_client_error() {
        let detail = redact_sensitive_detail(&rejection_detail(status, &body), &[access_token]);
        return Err(AuthError::Rejected(detail));
    }
    Err(AuthError::Transport(format!("unexpected HTTP {status}")))
}

/// Stores the tokens, RFC 3339 expiry (`now + expires_in`) and user identity
/// from `token` into `cfg`.
///
/// A missing `refresh_token` keeps the previous one, and an absent or empty
/// country code never overwrites the existing [`Config::country_code`].
pub fn apply_token(cfg: &mut Config, token: TokenResponse, now: DateTime<Utc>) {
    cfg.access_token = Some(token.access_token);
    if let Some(refresh_token) = token.refresh_token {
        cfg.refresh_token = Some(refresh_token);
    }
    let expiry = i64::try_from(token.expires_in)
        .ok()
        .and_then(TimeDelta::try_seconds)
        .and_then(|delta| now.checked_add_signed(delta))
        .unwrap_or(DateTime::<Utc>::MAX_UTC);
    cfg.expires_at = Some(expiry.to_rfc3339());

    if let Some(user) = token.user {
        cfg.user_id = Some(user.user_id);
        if !user.country_code.trim().is_empty() {
            cfg.country_code = user.country_code;
        }
    }
}

/// Stores the session id, user id and country code from `session` into `cfg`.
pub fn apply_session(cfg: &mut Config, session: &SessionInfo) {
    cfg.session_id = Some(session.session_id.clone());
    cfg.user_id = Some(session.user_id);
    cfg.country_code = session.country_code.clone();
}

fn endpoint(base: &str, path: &str) -> String {
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}

/// Extracts a non-negative integer from a JSON number or numeric string.
fn json_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number.as_u64().or_else(|| {
            number
                .as_f64()
                .filter(|float| float.is_finite() && *float >= 0.0)
                .map(|float| float as u64)
        }),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

/// Prefers `error`/`error_description` from a JSON body, falling back to a
/// truncated snippet of the raw body.
fn oauth_error_detail(body: &str) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(body) {
        let error = value
            .get("error")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty());
        let description = value
            .get("error_description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty());
        match (error, description) {
            (Some(error), Some(description)) => return format!("{error}: {description}"),
            (Some(error), None) => return error.to_owned(),
            (None, Some(description)) => return description.to_owned(),
            (None, None) => {}
        }
    }
    snippet(body)
}

fn rejection_detail(status: StatusCode, body: &str) -> String {
    let detail = oauth_error_detail(body);
    if detail.is_empty() {
        format!("HTTP {status}")
    } else {
        detail
    }
}

fn http_failure(status: StatusCode, body: &str) -> String {
    let detail = oauth_error_detail(body);
    if detail.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {detail}")
    }
}

fn snippet(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.chars().count() <= ERROR_SNIPPET_MAX_CHARS {
        trimmed.to_owned()
    } else {
        let mut out: String = trimmed.chars().take(ERROR_SNIPPET_MAX_CHARS).collect();
        out.push('…');
        out
    }
}

/// Redacts every occurrence of the supplied credentials (raw and
/// form-url-encoded) from a server-provided diagnostic before it can reach
/// logs, events or UI error states. OAuth rejection bodies are untrusted and
/// may echo the submitted refresh/access token or client secret.
pub(crate) fn redact_sensitive_detail(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_owned();
    for secret in secrets {
        let secret = secret.trim();
        // Real tokens/secrets are long; ignoring tiny values avoids mangling
        // normal error words (e.g. a one-character token "r" inside "grant").
        if secret.chars().count() < 3 {
            continue;
        }
        let mut variants = vec![secret.to_owned()];
        let encoded = form_urlencode(secret);
        if encoded != secret {
            variants.push(encoded);
        }
        for variant in variants {
            if !variant.is_empty() && out.contains(&variant) {
                out = out.replace(&variant, "[redacted]");
            }
        }
    }
    out
}

fn form_urlencode(value: &str) -> String {
    fn push_hex(out: &mut String, byte: u8) {
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        out.push('%');
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'*' => {
                out.push(byte as char);
            }
            b' ' => out.push('+'),
            _ => push_hex(&mut out, byte),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use chrono::{TimeDelta, TimeZone, Utc};
    use serde_json::{Value, json};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    const EXPECTED_UA: &str = "Mozilla/5.0 (Linux; Android 12; wv) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/91.0.4472.114 Safari/537.36";

    fn percent_decode(input: &str) -> String {
        let bytes = input.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            match bytes[index] {
                b'+' => {
                    out.push(b' ');
                    index += 1;
                }
                b'%' if index + 2 < bytes.len() => {
                    let hex = std::str::from_utf8(&bytes[index + 1..index + 3])
                        .ok()
                        .and_then(|hex| u8::from_str_radix(hex, 16).ok());
                    if let Some(byte) = hex {
                        out.push(byte);
                        index += 3;
                    } else {
                        out.push(bytes[index]);
                        index += 1;
                    }
                }
                byte => {
                    out.push(byte);
                    index += 1;
                }
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    fn form_pairs(body: &str) -> Vec<(String, String)> {
        body.split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                (percent_decode(key), percent_decode(value))
            })
            .collect()
    }

    fn form_value(body: &str, key: &str) -> Option<String> {
        form_pairs(body)
            .into_iter()
            .find(|(field, _)| field == key)
            .map(|(_, value)| value)
    }

    fn basic_header(user: &str, password: &str) -> String {
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"))
        )
    }

    fn request_body(request: &Request) -> String {
        String::from_utf8_lossy(&request.body).into_owned()
    }

    async fn recorded(server: &MockServer) -> Vec<Request> {
        server
            .received_requests()
            .await
            .expect("wiremock records requests by default")
    }

    /// Base URL of a loopback port that was just released: connections are
    /// refused immediately without ever leaving the machine.
    fn unreachable_base() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let address = listener.local_addr().expect("local address");
        drop(listener);
        format!("http://{address}")
    }

    fn public_token_json() -> Value {
        json!({
            "access_token": "access-1",
            "refresh_token": "refresh-1",
            "expires_in": 3600,
            "user": {"userId": 777, "countryCode": "AR"}
        })
    }

    #[tokio::test]
    async fn device_flow_start_parses_code_and_url() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/device_authorization"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "deviceCode": "dev-code-123",
                "userCode": "ABCDEF",
                "verificationUri": "https://link.tidal.com",
                "verificationUriComplete": "https://link.tidal.com/ABCDEF",
                "expiresIn": 300,
                "interval": 5
            })))
            .expect(1)
            .mount(&server)
            .await;

        let http = http_client();
        let start = start_device_flow(&http, &server.uri(), "client-abc")
            .await
            .expect("device flow start should succeed");

        assert_eq!(
            start,
            DeviceAuthStart {
                device_code: "dev-code-123".into(),
                user_code: "ABCDEF".into(),
                verification_uri_complete: "https://link.tidal.com/ABCDEF".into(),
                interval: 5,
                expires_in: 300,
            }
        );

        let requests = recorded(&server).await;
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(
            request
                .headers
                .get("user-agent")
                .expect("user-agent header")
                .to_str()
                .unwrap(),
            EXPECTED_UA
        );
        let body = request_body(request);
        assert_eq!(
            form_value(&body, "client_id").as_deref(),
            Some("client-abc")
        );
        assert_eq!(form_value(&body, "scope").as_deref(), Some(SCOPE));
        assert!(
            !body.contains("client_secret"),
            "no secret in device start form"
        );
    }

    #[tokio::test]
    async fn device_flow_start_errors_include_status_and_detail() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/device_authorization"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": "invalid_client",
                "error_description": "Unknown client id"
            })))
            .mount(&server)
            .await;

        let err = start_device_flow(&http_client(), &server.uri(), "bad-client")
            .await
            .expect_err("non-2xx must fail")
            .to_string();
        assert!(err.contains("400"), "status missing from error: {err}");
        assert!(err.contains("invalid_client"), "error missing: {err}");
        assert!(
            err.contains("Unknown client id"),
            "description missing: {err}"
        );

        let plain = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/device_authorization"))
            .respond_with(ResponseTemplate::new(502).set_body_string("upstream gateway exploded"))
            .mount(&plain)
            .await;

        let err = start_device_flow(&http_client(), &plain.uri(), "client")
            .await
            .expect_err("non-2xx must fail")
            .to_string();
        assert!(err.contains("502"), "status missing from error: {err}");
        assert!(
            err.contains("upstream gateway exploded"),
            "body snippet missing: {err}"
        );
    }

    #[tokio::test]
    async fn poll_authorized_uses_basic_auth() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(public_token_json()))
            .expect(1)
            .mount(&server)
            .await;

        let poll =
            poll_device_token(&http_client(), &server.uri(), "id", "secret", "device-xyz").await;
        let DevicePoll::Authorized(token) = poll else {
            panic!("expected Authorized, got {poll:?}");
        };
        assert_eq!(token.access_token, "access-1");
        assert_eq!(token.refresh_token.as_deref(), Some("refresh-1"));
        assert_eq!(token.expires_in, 3600);
        let user = token.user.expect("token user present");
        assert_eq!(user.user_id, 777);
        assert_eq!(user.country_code, "AR");

        let requests = recorded(&server).await;
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(
            request
                .headers
                .get("authorization")
                .expect("authorization header")
                .to_str()
                .unwrap(),
            basic_header("id", "secret")
        );
        assert_eq!(basic_header("id", "secret"), "Basic aWQ6c2VjcmV0");
        let body = request_body(request);
        assert_eq!(
            form_value(&body, "grant_type").as_deref(),
            Some("urn:ietf:params:oauth:grant-type:device_code")
        );
        assert_eq!(form_value(&body, "client_id").as_deref(), Some("id"));
        assert_eq!(
            form_value(&body, "device_code").as_deref(),
            Some("device-xyz")
        );
        assert_eq!(form_value(&body, "scope").as_deref(), Some(SCOPE));
        assert!(
            !body.contains("secret"),
            "client secret must travel only in the Authorization header"
        );
    }

    async fn poll_case(status: u16, body: Value) -> DevicePoll {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(&server)
            .await;
        poll_device_token(&http_client(), &server.uri(), "id", "secret", "dev").await
    }

    #[tokio::test]
    async fn poll_maps_pending_slow_down_expired_denied_and_unknown() {
        assert!(matches!(
            poll_case(400, json!({"error": "authorization_pending"})).await,
            DevicePoll::Pending
        ));
        assert!(matches!(
            poll_case(400, json!({"error": "slow_down", "interval": 12})).await,
            DevicePoll::SlowDown(Some(12))
        ));
        assert!(matches!(
            poll_case(400, json!({"error": "slow_down"})).await,
            DevicePoll::SlowDown(None)
        ));
        assert!(matches!(
            poll_case(400, json!({"error": "expired_token"})).await,
            DevicePoll::Expired
        ));
        assert!(matches!(
            poll_case(400, json!({"error": "access_denied"})).await,
            DevicePoll::AccessDenied
        ));

        let DevicePoll::Failed(msg) = poll_case(
            400,
            json!({"error": "invalid_client", "error_description": "bad client"}),
        )
        .await
        else {
            panic!("unknown OAuth error must map to Failed");
        };
        assert!(msg.contains("invalid_client"), "{msg}");
        assert!(msg.contains("bad client"), "{msg}");

        let DevicePoll::Failed(msg) = poll_case(500, json!({"error": "server_error"})).await else {
            panic!("HTTP 500 must map to Failed");
        };
        assert!(msg.contains("500"), "{msg}");
    }

    #[tokio::test]
    async fn refresh_parses_token_and_classifies_errors() {
        // 200 -> TokenResponse, credentials in Basic auth and form fields as specified.
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "new-access",
                "refresh_token": "new-refresh",
                "expires_in": 7200,
                "user": {"userId": 55, "countryCode": "ES"}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let token = refresh_access_token(
            &http_client(),
            &server.uri(),
            "cid",
            "csecret",
            "old-refresh",
        )
        .await
        .expect("refresh should succeed");
        assert_eq!(token.access_token, "new-access");
        assert_eq!(token.refresh_token.as_deref(), Some("new-refresh"));
        assert_eq!(token.expires_in, 7200);
        let user = token.user.expect("token user present");
        assert_eq!(user.user_id, 55);
        assert_eq!(user.country_code, "ES");

        let requests = recorded(&server).await;
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(
            request
                .headers
                .get("authorization")
                .expect("authorization header")
                .to_str()
                .unwrap(),
            basic_header("cid", "csecret")
        );
        let body = request_body(request);
        assert_eq!(
            form_value(&body, "grant_type").as_deref(),
            Some("refresh_token")
        );
        assert_eq!(
            form_value(&body, "refresh_token").as_deref(),
            Some("old-refresh")
        );
        assert_eq!(form_value(&body, "client_id").as_deref(), Some("cid"));
        assert!(!body.contains("csecret"), "secret must not appear in form");

        // 401 {"error":"invalid_grant"} -> Rejected.
        let unauthorized = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(
                ResponseTemplate::new(401).set_body_json(json!({"error": "invalid_grant"})),
            )
            .mount(&unauthorized)
            .await;
        let err = refresh_access_token(&http_client(), &unauthorized.uri(), "cid", "csecret", "r")
            .await
            .unwrap_err();
        assert_eq!(err, AuthError::Rejected("invalid_grant".into()));

        // 400 -> Rejected as well.
        let bad_request = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": "invalid_request",
                "error_description": "missing refresh token"
            })))
            .mount(&bad_request)
            .await;
        let err = refresh_access_token(&http_client(), &bad_request.uri(), "cid", "csecret", "r")
            .await
            .unwrap_err();
        assert_eq!(
            err,
            AuthError::Rejected("invalid_request: missing refresh token".into())
        );

        // 503 -> Transport("server error <status>").
        let unavailable = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(503).set_body_string("upstream down"))
            .mount(&unavailable)
            .await;
        let err = refresh_access_token(&http_client(), &unavailable.uri(), "cid", "csecret", "r")
            .await
            .unwrap_err();
        assert_eq!(
            err,
            AuthError::Transport("server error 503 Service Unavailable".into())
        );

        // 429 -> Transport as well (rate limiting never signs the user out).
        let throttled = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(429).set_body_string("slow down"))
            .mount(&throttled)
            .await;
        let err = refresh_access_token(&http_client(), &throttled.uri(), "cid", "csecret", "r")
            .await
            .unwrap_err();
        assert!(
            matches!(err, AuthError::Transport(_)),
            "429 must be Transport, got {err:?}"
        );

        // 408 Request Timeout -> Transport as well (a timeout must never sign
        // the user out; automatic retries keep the stored credentials).
        let timed_out = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(408).set_body_string("request timeout"))
            .mount(&timed_out)
            .await;
        let err = refresh_access_token(&http_client(), &timed_out.uri(), "cid", "csecret", "r")
            .await
            .unwrap_err();
        assert!(
            matches!(err, AuthError::Transport(_)),
            "408 must be Transport, got {err:?}"
        );

        // Closed server -> Transport. Dropping a `wiremock::MockServer` only
        // signals its background thread, which can still answer with a 404
        // before shutting down, so use a loopback port that was just released.
        let err = refresh_access_token(&http_client(), &unreachable_base(), "cid", "csecret", "r")
            .await
            .unwrap_err();
        assert!(
            matches!(err, AuthError::Transport(_)),
            "closed server must be Transport, got {err:?}"
        );
    }

    #[tokio::test]
    async fn fetch_session_parses_and_classifies_401_vs_503() {
        // 200 -> SessionInfo with Bearer auth.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sessions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sessionId": "sess-1",
                "userId": 4242,
                "countryCode": "AR"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let session = fetch_session(&http_client(), &server.uri(), "bearer-token")
            .await
            .expect("session fetch should succeed");
        assert_eq!(session.session_id, "sess-1");
        assert_eq!(session.user_id, 4242);
        assert_eq!(session.country_code, "AR");

        let requests = recorded(&server).await;
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.method.as_str(), "GET");
        assert_eq!(
            request
                .headers
                .get("authorization")
                .expect("authorization header")
                .to_str()
                .unwrap(),
            "Bearer bearer-token"
        );
        assert!(request.body.is_empty(), "session GET must not send a body");

        // 401 -> Rejected.
        let unauthorized = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sessions"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "status": 401,
                "userMessage": "Session does not exist"
            })))
            .mount(&unauthorized)
            .await;
        let err = fetch_session(&http_client(), &unauthorized.uri(), "expired")
            .await
            .unwrap_err();
        match &err {
            AuthError::Rejected(msg) => assert!(msg.contains("Session does not exist"), "{msg}"),
            other => panic!("401 must be Rejected, got {other:?}"),
        }

        // Other 4xx (403) -> Rejected.
        let forbidden = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sessions"))
            .respond_with(ResponseTemplate::new(403).set_body_string("forbidden"))
            .mount(&forbidden)
            .await;
        let err = fetch_session(&http_client(), &forbidden.uri(), "token")
            .await
            .unwrap_err();
        assert!(
            matches!(err, AuthError::Rejected(_)),
            "403 must be Rejected, got {err:?}"
        );

        // 408 Request Timeout -> Transport (transient; 401 stays Rejected).
        let timed_out = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sessions"))
            .respond_with(ResponseTemplate::new(408).set_body_string("request timeout"))
            .mount(&timed_out)
            .await;
        let err = fetch_session(&http_client(), &timed_out.uri(), "token")
            .await
            .unwrap_err();
        assert!(
            matches!(err, AuthError::Transport(_)),
            "408 on /sessions must be Transport, got {err:?}"
        );

        // 503 -> Transport.
        let unavailable = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sessions"))
            .respond_with(ResponseTemplate::new(503).set_body_string("down"))
            .mount(&unavailable)
            .await;
        let err = fetch_session(&http_client(), &unavailable.uri(), "token")
            .await
            .unwrap_err();
        assert_eq!(
            err,
            AuthError::Transport("server error 503 Service Unavailable".into())
        );
    }

    #[test]
    fn apply_token_sets_expiry_and_user_and_keeps_existing_country_when_empty() {
        let now = Utc.with_ymd_and_hms(2026, 12, 17, 12, 0, 0).unwrap();
        let mut cfg = Config {
            access_token: Some("old-access".into()),
            refresh_token: Some("old-refresh".into()),
            country_code: "AR".into(),
            ..Config::default()
        };

        apply_token(
            &mut cfg,
            TokenResponse {
                access_token: "new-access".into(),
                refresh_token: Some("new-refresh".into()),
                expires_in: 3600,
                user: Some(TokenUser {
                    user_id: 99,
                    country_code: String::new(),
                }),
            },
            now,
        );

        assert_eq!(cfg.access_token.as_deref(), Some("new-access"));
        assert_eq!(cfg.refresh_token.as_deref(), Some("new-refresh"));
        let expected_expiry = (now + TimeDelta::seconds(3600)).to_rfc3339();
        assert_eq!(cfg.expires_at.as_deref(), Some(expected_expiry.as_str()));
        assert_eq!(cfg.user_id, Some(99));
        assert_eq!(
            cfg.country_code, "AR",
            "empty country in token must keep the existing country"
        );

        // Non-empty country replaces it; missing refresh_token keeps the previous one.
        apply_token(
            &mut cfg,
            TokenResponse {
                access_token: "another-access".into(),
                refresh_token: None,
                expires_in: 60,
                user: Some(TokenUser {
                    user_id: 100,
                    country_code: "ES".into(),
                }),
            },
            now,
        );
        assert_eq!(cfg.access_token.as_deref(), Some("another-access"));
        assert_eq!(cfg.refresh_token.as_deref(), Some("new-refresh"));
        let expected_expiry = (now + TimeDelta::seconds(60)).to_rfc3339();
        assert_eq!(cfg.expires_at.as_deref(), Some(expected_expiry.as_str()));
        assert_eq!(cfg.user_id, Some(100));
        assert_eq!(cfg.country_code, "ES");

        // Token without user leaves user_id/country untouched.
        apply_token(
            &mut cfg,
            TokenResponse {
                access_token: "third-access".into(),
                refresh_token: None,
                expires_in: 30,
                user: None,
            },
            now,
        );
        assert_eq!(cfg.user_id, Some(100));
        assert_eq!(cfg.country_code, "ES");
        assert_eq!(cfg.refresh_token.as_deref(), Some("new-refresh"));
    }

    #[test]
    fn apply_session_sets_session_user_and_country() {
        let mut cfg = Config {
            session_id: Some("old-session".into()),
            user_id: Some(1),
            country_code: "US".into(),
            ..Config::default()
        };
        apply_session(
            &mut cfg,
            &SessionInfo {
                session_id: "new-session".into(),
                user_id: 4242,
                country_code: "AR".into(),
            },
        );
        assert_eq!(cfg.session_id.as_deref(), Some("new-session"));
        assert_eq!(cfg.user_id, Some(4242));
        assert_eq!(cfg.country_code, "AR");
    }

    #[test]
    fn client_overrides_replace_builtin_credentials() {
        assert_eq!(AUTH_BASE, "https://auth.tidal.com/v1/oauth2");
        assert_eq!(API_V1_BASE, "https://api.tidal.com/v1");
        assert_eq!(DEFAULT_CLIENT_ID, "4N3n6Q1x95LL5K7p");
        assert_eq!(
            DEFAULT_CLIENT_SECRET,
            "oKOXfJW371cX6xaZ0PyhgGNBdNLlBZd4AKKYougMjik="
        );
        assert_eq!(SCOPE, "r_usr w_usr w_sub");

        let defaults = Config::default();
        assert_eq!(client_id(&defaults), DEFAULT_CLIENT_ID);
        assert_eq!(client_secret(&defaults), DEFAULT_CLIENT_SECRET);

        let custom = Config {
            client_id: Some("custom-id".into()),
            client_secret: Some("custom-secret".into()),
            ..Config::default()
        };
        assert_eq!(client_id(&custom), "custom-id");
        assert_eq!(client_secret(&custom), "custom-secret");

        let blank = Config {
            client_id: Some("   ".into()),
            client_secret: Some(String::new()),
            ..Config::default()
        };
        assert_eq!(client_id(&blank), DEFAULT_CLIENT_ID);
        assert_eq!(client_secret(&blank), DEFAULT_CLIENT_SECRET);
    }

    #[tokio::test]
    async fn auth_wire_fixtures_tolerate_missing_optional_fields() {
        // Refresh token response without user and without refresh_token.
        let refresh_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "only-access",
                "expires_in": 1800
            })))
            .mount(&refresh_server)
            .await;
        let token =
            refresh_access_token(&http_client(), &refresh_server.uri(), "cid", "csecret", "r")
                .await
                .expect("token without optional fields must parse");
        assert_eq!(token.access_token, "only-access");
        assert!(token.refresh_token.is_none());
        assert_eq!(token.expires_in, 1800);
        assert!(token.user.is_none());

        // Poll token response without user/refresh_token and with a user missing countryCode.
        let poll_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "poll-access",
                "expires_in": 900,
                "user": {"userId": 321}
            })))
            .mount(&poll_server)
            .await;
        let DevicePoll::Authorized(token) =
            poll_device_token(&http_client(), &poll_server.uri(), "id", "secret", "dev").await
        else {
            panic!("expected Authorized token without optional fields");
        };
        assert_eq!(token.access_token, "poll-access");
        assert!(token.refresh_token.is_none());
        let user = token.user.expect("user present");
        assert_eq!(user.user_id, 321);
        assert_eq!(user.country_code, "");

        // Device start without interval falls back to 5 seconds.
        let start_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/device_authorization"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "deviceCode": "dc",
                "userCode": "UC",
                "verificationUriComplete": "https://link.tidal.com/UC"
            })))
            .mount(&start_server)
            .await;
        let start = start_device_flow(&http_client(), &start_server.uri(), "cid")
            .await
            .expect("device start without interval must parse");
        assert_eq!(
            start,
            DeviceAuthStart {
                device_code: "dc".into(),
                user_code: "UC".into(),
                verification_uri_complete: "https://link.tidal.com/UC".into(),
                interval: 5,
                expires_in: 300,
            }
        );

        // String-encoded expires_in is parsed leniently.
        let expires_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/device_authorization"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "deviceCode": "dc2",
                "userCode": "UC2",
                "verificationUriComplete": "https://link.tidal.com/UC2",
                "interval": "2",
                "expiresIn": "120"
            })))
            .mount(&expires_server)
            .await;
        let start = start_device_flow(&http_client(), &expires_server.uri(), "cid")
            .await
            .expect("string lifetimes must parse");
        assert_eq!(start.interval, 2);
        assert_eq!(start.expires_in, 120);
    }

    #[tokio::test]
    async fn refresh_rejection_redacts_echoed_refresh_token_and_secret() {
        let http = http_client();
        let refresh_token = "refresh-echo-secret-123";
        let client_secret = "client-echo-secret-456";

        // JSON OAuth error fields echoing the submitted credentials.
        let json_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": "invalid_grant",
                "error_description": format!("rejected {refresh_token} with {client_secret}")
            })))
            .mount(&json_server)
            .await;
        match refresh_access_token(
            &http,
            &json_server.uri(),
            "cid",
            client_secret,
            refresh_token,
        )
        .await
        {
            Err(AuthError::Rejected(detail)) => {
                assert!(
                    !detail.contains(refresh_token),
                    "leaked refresh token: {detail}"
                );
                assert!(
                    !detail.contains(client_secret),
                    "leaked client secret: {detail}"
                );
                assert!(detail.contains("invalid_grant"), "{detail}");
            }
            other => panic!("expected Rejected, got {other:?}"),
        }

        // Raw body echoing a credential (no JSON error fields).
        let raw_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(
                ResponseTemplate::new(401).set_body_string(format!("bad token {refresh_token}")),
            )
            .mount(&raw_server)
            .await;
        match refresh_access_token(
            &http,
            &raw_server.uri(),
            "cid",
            client_secret,
            refresh_token,
        )
        .await
        {
            Err(AuthError::Rejected(detail)) => {
                assert!(
                    !detail.contains(refresh_token),
                    "leaked raw refresh token: {detail}"
                );
                assert!(
                    !detail.contains(client_secret),
                    "leaked raw secret: {detail}"
                );
            }
            other => panic!("expected Rejected, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn fetch_session_rejection_redacts_echoed_access_token() {
        let http = http_client();
        let access_token = "access-echo-secret-789";
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sessions"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "error": "invalid_token",
                "error_description": format!("invalid bearer {access_token}")
            })))
            .mount(&server)
            .await;
        match fetch_session(&http, &server.uri(), access_token).await {
            Err(AuthError::Rejected(detail)) => {
                assert!(
                    !detail.contains(access_token),
                    "leaked access token: {detail}"
                );
                assert!(detail.contains("invalid_token"), "{detail}");
            }
            other => panic!("expected Rejected, got {other:?}"),
        }
    }
}
