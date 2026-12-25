//! Tidal API client core: models, token renewal, retry and error mapping.

pub mod models;
pub use models::*;

pub mod worker;
pub use worker::*;

mod albums;
mod artists;
mod mixes;
mod playlists;
mod radio;
mod search;
mod streaming;
mod tracks;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};

use chrono::{DateTime, TimeDelta, Utc};
use reqwest::Method;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::RwLock;
use tokio::sync::mpsc::UnboundedSender;

use crate::auth::{self, API_V1_BASE, AUTH_BASE, AuthError};
use crate::config::Config;

#[derive(Clone, Debug)]
pub struct Endpoints {
    pub auth: String,
    pub v1: String,
    pub v2: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            auth: AUTH_BASE.to_owned(),
            v1: API_V1_BASE.to_owned(),
            v2: OPENAPI_BASE_V2.to_owned(),
        }
    }
}

#[derive(Clone, PartialEq)]
pub struct TokenUpdate {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: String,
    pub session_id: Option<String>,
    pub user_id: Option<u64>,
    pub country_code: Option<String>,
}

impl std::fmt::Debug for TokenUpdate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenUpdate")
            .field("access_token", &"<redacted>")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "<redacted>"),
            )
            .field("expires_at", &self.expires_at)
            .field("session_id", &self.session_id)
            .field("user_id", &self.user_id)
            .field("country_code", &self.country_code)
            .finish()
    }
}

/// Synchronization boundary for token publications: closing it under its
/// mutex guarantees that every update committed before the close was sent to
/// the client→worker token channel, and no update can be sent afterwards.
#[derive(Default)]
pub(crate) struct TokenPublicationGate {
    closed: StdMutex<bool>,
}

impl TokenPublicationGate {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn close(&self) {
        *self
            .closed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
    }

    fn send_if_open(&self, tx: &UnboundedSender<TokenUpdate>, update: TokenUpdate) {
        let closed = self
            .closed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !*closed {
            let _ = tx.send(update);
        }
    }
}

/// Token + matching session metadata snapshot selected for ONE request attempt.
#[derive(Clone)]
pub(crate) struct RequestAuth {
    pub token: String,
    pub country_code: String,
    pub session_id: Option<String>,
}

impl RequestAuth {
    pub(crate) fn openapi_query(&self, params: &[(&str, String)]) -> Vec<(String, String)> {
        let mut query = Vec::with_capacity(params.len() + 1);
        query.push(("countryCode".to_owned(), self.country_code.clone()));
        query.extend(owned_params(params));
        query
    }
}

impl std::fmt::Debug for RequestAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestAuth")
            .field("token", &"<redacted>")
            .field("country_code", &self.country_code)
            .field("session_id", &self.session_id)
            .finish()
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum ApiError {
    #[error("network error: {0}")]
    Transport(String),
    #[error("session rejected: {0}")]
    Unauthorized(String),
    #[error("Tidal API error {status}: {message}")]
    Api { status: u16, message: String },
}

/// Detailed outcome of the startup/retry session synchronization, preserving
/// which step failed: a rejected refresh grant expires the session, a lookup
/// rejection retains it, and transport failures stay offline and retry.
#[derive(Debug)]
pub(crate) enum SessionSyncError {
    /// The refresh-token grant was rejected (`invalid_grant` etc.).
    GrantRejected(ApiError),
    /// The refresh-token grant failed transiently (transport/timeout).
    GrantTransport(ApiError),
    /// `/sessions` failed after a usable access token was obtained.
    LookupFailed(ApiError),
    /// `/sessions` succeeded but its result was discarded because a newer
    /// token replaced the one the lookup ran for; the current token still needs
    /// its own session synchronization, so callers must retry instead of
    /// reporting success/online.
    Superseded,
}

/// Transport failure of a checked request, split by whether the request may
/// already have reached the server. Endpoints whose replay could duplicate a
/// side effect (like creating a playlist) use this to tell a connect-phase
/// failure apart from an unknown outcome after the request was sent.
pub(crate) enum SendFailure {
    /// The request was definitely not delivered or definitely rejected
    /// (connect failure, token refresh failure, or a mapped HTTP error).
    NotSent(ApiError),
    /// Token acquisition / the forced refresh grant itself failed. An
    /// `Unauthorized` here means the session credentials were rejected, not
    /// merely that one resource endpoint answered 401.
    RefreshFailed(ApiError),
    /// The request may have reached Tidal without a usable response arriving.
    OutcomeUnknown(String),
}

/// Failure classification for optional endpoints (lyrics): an ordinary resource
/// 401 after a successful refresh is non-fatal for the session, while a
/// rejected auth refresh still identifies invalid credentials.
#[derive(Debug)]
pub(crate) enum OptionalApiError {
    /// Token selection/refresh failed before the resource call.
    RefreshFailed(ApiError),
    /// The resource request failed (including a direct 401 after refresh).
    Request(ApiError),
}

/// Refresh margin: tokens expiring within 60 s are renewed proactively.
const REFRESH_MARGIN_SECS: i64 = 60;
/// Maximum length of an error detail/snippet kept in [`ApiError`].
const ERROR_DETAIL_MAX_CHARS: usize = 200;

/// Injectable clock used by `ApiClient` token-expiry checks (tests advance it
/// deterministically instead of relying on wall-clock sleeps).
pub(crate) type ClockFn = std::sync::Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

pub(crate) fn system_clock() -> ClockFn {
    std::sync::Arc::new(Utc::now)
}

struct TokenState {
    access_token: Option<String>,
    expires_at: Option<DateTime<Utc>>,
    /// Access token whose post-grant `/sessions` lookup is still pending.
    /// Publication of the credentials is already done at grant commit; this
    /// only gates *readiness* of concurrent metadata-dependent requests until
    /// the lookup settles (success or best-effort failure).
    pending_lookup_token: Option<String>,
}

/// Result of `GET /sessions` after the staleness guard.
enum LookupOutcome {
    /// The token was still current; metadata committed (and emitted if asked).
    Committed,
    /// A newer token replaced the looked-up token; the result was discarded.
    Superseded,
}

enum AuthSelection {
    Ready(RequestAuth),
    Wait(String),
    Refresh,
}

impl TokenState {
    /// Returns the stored token only when it exists and its expiry lies more
    /// than [`REFRESH_MARGIN_SECS`] in the future.
    fn valid_access_token(&self, now: DateTime<Utc>) -> Option<String> {
        let token = self.access_token.as_deref()?;
        let expires_at = self.expires_at?;
        (expires_at > now + TimeDelta::seconds(REFRESH_MARGIN_SECS)).then(|| token.to_owned())
    }
}

struct RuntimeAuth {
    refresh_token: Option<String>,
    session_id: Option<String>,
    user_id: Option<u64>,
    country_code: String,
    client_id: String,
    client_secret: String,
}

pub struct ApiClient {
    http: reqwest::Client,
    endpoints: Endpoints,
    tokens: RwLock<TokenState>,
    /// Synchronous lock: `session_id()`/`country_code()` are sync accessors
    /// and this state is never held across an `.await`.
    auth: StdRwLock<RuntimeAuth>,
    token_tx: UnboundedSender<TokenUpdate>,
    publication: Arc<TokenPublicationGate>,
    session_sync_notify: tokio::sync::Notify,
    clock: ClockFn,
}

impl ApiClient {
    #[allow(dead_code)] // Public constructor kept for tests; the worker injects its clock explicitly.
    pub fn new(cfg: &Config, endpoints: Endpoints, token_tx: UnboundedSender<TokenUpdate>) -> Self {
        Self::new_with_clock(cfg, endpoints, token_tx, system_clock())
    }

    pub(crate) fn new_with_clock(
        cfg: &Config,
        endpoints: Endpoints,
        token_tx: UnboundedSender<TokenUpdate>,
        clock: ClockFn,
    ) -> Self {
        let expires_at = cfg
            .expires_at
            .as_deref()
            .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
            .map(|parsed| parsed.with_timezone(&Utc));
        let access_token = cfg
            .access_token
            .clone()
            .filter(|token| !token.trim().is_empty());
        let refresh_token = cfg
            .refresh_token
            .clone()
            .filter(|token| !token.trim().is_empty());
        let runtime = RuntimeAuth {
            refresh_token,
            session_id: cfg.session_id.clone(),
            user_id: cfg.user_id,
            country_code: cfg.country_code.clone(),
            client_id: auth::client_id(cfg).to_owned(),
            client_secret: auth::client_secret(cfg).to_owned(),
        };
        Self {
            http: auth::http_client(),
            endpoints,
            tokens: RwLock::new(TokenState {
                access_token,
                expires_at,
                pending_lookup_token: None,
            }),
            auth: StdRwLock::new(runtime),
            token_tx,
            publication: TokenPublicationGate::new(),
            session_sync_notify: tokio::sync::Notify::new(),
            clock,
        }
    }

    fn now(&self) -> DateTime<Utc> {
        (self.clock)()
    }

    /// Atomically stops accepting new token publications (shutdown cutoff).
    /// Every publication committed before this call was already sent to the
    /// token channel; later publications are discarded.
    pub(crate) fn close_token_publication(&self) {
        self.publication.close();
    }

    fn request_auth_locked(&self, token: String) -> RequestAuth {
        let auth = self.auth_read();
        RequestAuth {
            token,
            country_code: auth.country_code.clone(),
            session_id: auth.session_id.clone(),
        }
    }

    /// Selects one usable token together with its matching metadata snapshot.
    /// A token that is inside the 60 s margin is refreshed once; the freshly
    /// granted token is returned directly without a second freshness check so
    /// short-lived (<60 s) grants are reused for the first request. On a 401,
    /// the sender calls this again after refreshing for the retry attempt.
    async fn select_request_auth(&self) -> Result<RequestAuth, ApiError> {
        loop {
            let selection = {
                let tokens = self.tokens.read().await;
                match tokens.valid_access_token(self.now()) {
                    Some(token)
                        if tokens.pending_lookup_token.as_deref() == Some(token.as_str()) =>
                    {
                        AuthSelection::Wait(token)
                    }
                    Some(token) => AuthSelection::Ready(self.request_auth_locked(token)),
                    None => AuthSelection::Refresh,
                }
            };
            match selection {
                AuthSelection::Ready(auth) => return Ok(auth),
                AuthSelection::Wait(token) => self.wait_for_session_sync(&token).await,
                AuthSelection::Refresh => {
                    let returned = self.refresh_token(None).await?;
                    // No second freshness check: use the token+metadata now
                    // current after the grant/sync completed.
                    let tokens = self.tokens.read().await;
                    let token = tokens.access_token.clone().unwrap_or(returned);
                    return Ok(self.request_auth_locked(token));
                }
            }
        }
    }

    async fn snapshot_after_refresh(&self, fallback_token: String) -> RequestAuth {
        let tokens = self.tokens.read().await;
        let token = tokens.access_token.clone().unwrap_or(fallback_token);
        self.request_auth_locked(token)
    }

    /// Returns a usable access token, refreshing it proactively when the
    /// stored expiry is missing or within the 60 s margin. If a refreshed token
    /// is published while its `/sessions` lookup is still pending, concurrent
    /// metadata-dependent requests wait for that lookup to settle before using
    /// the new token (success uses updated metadata; failure keeps the
    /// best-effort cached metadata).
    pub async fn access_token(&self) -> Result<String, ApiError> {
        Ok(self.select_request_auth().await?.token)
    }

    /// Startup/retry synchronization: ensure a usable access token (cached or
    /// via one refresh grant) and synchronize `GET {v1}/sessions` exactly once,
    /// distinguishing grant failures from lookup failures.
    ///
    /// - Cached valid token: only the session lookup runs; a lookup failure is
    ///   `LookupFailed` (session metadata preserved).
    /// - Expired/missing token: the grant runs first. Grant rejection is
    ///   `GrantRejected`, grant transport failure `GrantTransport`. If the
    ///   grant succeeds but the lookup fails, the renewed credentials are
    ///   published with the cached metadata (so the new refresh token can be
    ///   persisted) and `LookupFailed` is returned; the next call with the
    ///   fresh cached token retries only the lookup without repeating the grant.
    pub(crate) async fn sync_session_startup(&self) -> Result<(), SessionSyncError> {
        let cached = {
            let tokens = self.tokens.read().await;
            tokens.valid_access_token(self.now())
        };
        match cached {
            Some(access_token) => match self.fetch_and_commit_session(&access_token, true).await {
                Ok(LookupOutcome::Committed) => Ok(()),
                Ok(LookupOutcome::Superseded) => Err(SessionSyncError::Superseded),
                Err(err) => Err(SessionSyncError::LookupFailed(err)),
            },
            None => self.grant_then_sync_lookup().await,
        }
    }

    async fn grant_then_sync_lookup(&self) -> Result<(), SessionSyncError> {
        let (access_token, refreshed) = match self.grant_access_token(None).await {
            Ok(result) => result,
            Err(ApiError::Unauthorized(detail)) => {
                return Err(SessionSyncError::GrantRejected(ApiError::Unauthorized(
                    detail,
                )));
            }
            Err(err) => return Err(SessionSyncError::GrantTransport(err)),
        };
        // The renewed credential pair was already published as part of the
        // grant commit (before this lookup). On success the commit publishes a
        // follow-up metadata update; on failure the grant publication still
        // carries the cached metadata and the lookup outcome stays independent.
        let lookup = self.fetch_and_commit_session(&access_token, true).await;
        if refreshed {
            self.finish_session_sync(&access_token).await;
        }
        match lookup {
            Ok(LookupOutcome::Committed) => Ok(()),
            Ok(LookupOutcome::Superseded) => Err(SessionSyncError::Superseded),
            Err(err) => Err(SessionSyncError::LookupFailed(err)),
        }
    }

    /// Re-reads `GET {v1}/sessions` with the current access token and updates
    /// session id/user/country, emitting one [`TokenUpdate`].
    ///
    /// Returns the outcome (transport failure vs authorization rejection) while
    /// preserving the previous session metadata on any error.
    #[allow(dead_code)] // Kept as the simple public wrapper; the worker uses `sync_session_startup`.
    pub async fn refresh_session_best_effort(&self) -> Result<(), ApiError> {
        match self.sync_session_startup().await {
            Ok(()) => Ok(()),
            Err(
                SessionSyncError::GrantRejected(err)
                | SessionSyncError::GrantTransport(err)
                | SessionSyncError::LookupFailed(err),
            ) => Err(err),
            Err(SessionSyncError::Superseded) => Err(ApiError::Transport(
                "session lookup superseded by a newer token".to_owned(),
            )),
        }
    }

    pub fn session_id(&self) -> Option<String> {
        self.auth_read().session_id.clone()
    }

    pub fn country_code(&self) -> String {
        self.auth_read().country_code.clone()
    }

    pub(crate) async fn get_openapi<T: DeserializeOwned>(
        &self,
        path: &str,
        params: &[(&str, String)],
    ) -> Result<T, ApiError> {
        self.get_openapi_with_query(path, |auth| auth.openapi_query(params))
            .await
    }

    /// GETs a v2 path where the query is rebuilt for every send attempt from
    /// the selected token's matching metadata snapshot (and again after a 401
    /// refresh). No preflight token check is performed, so a short-lived grant
    /// token is reused for the first request.
    pub(crate) async fn get_openapi_with_query<T, F>(
        &self,
        path: &str,
        build_query: F,
    ) -> Result<T, ApiError>
    where
        T: DeserializeOwned,
        F: Fn(&RequestAuth) -> Vec<(String, String)>,
    {
        let base = reqwest::Url::parse(&join_url(&self.endpoints.v2, path))
            .map_err(|err| ApiError::Transport(format!("invalid API URL: {err}")))?;
        let base_url = base.as_str().to_owned();
        let text = match self
            .send_checked_detailed_with(
                &self.http,
                false,
                Method::GET,
                &base_url,
                None,
                build_query,
            )
            .await
        {
            Ok((_, text)) => text,
            Err(SendFailure::NotSent(err) | SendFailure::RefreshFailed(err)) => return Err(err),
            Err(SendFailure::OutcomeUnknown(detail)) => {
                return Err(ApiError::Transport(detail));
            }
        };
        parse_json(&text)
    }

    /// Like [`get_openapi`], but keeps the auth-refresh failure separate from
    /// resource failures so optional callers (lyrics) can avoid expiring a
    /// valid session on a resource-only 401.
    pub(crate) async fn get_openapi_optional<T: DeserializeOwned>(
        &self,
        path: &str,
        params: &[(&str, String)],
    ) -> Result<T, OptionalApiError> {
        let base = reqwest::Url::parse(&join_url(&self.endpoints.v2, path)).map_err(|err| {
            OptionalApiError::Request(ApiError::Transport(format!("invalid API URL: {err}")))
        })?;
        let base_url = base.as_str().to_owned();
        let text = match self
            .send_checked_detailed_with(&self.http, false, Method::GET, &base_url, None, |auth| {
                auth.openapi_query(params)
            })
            .await
        {
            Ok((_, text)) => text,
            Err(SendFailure::RefreshFailed(err)) => {
                return Err(OptionalApiError::RefreshFailed(err));
            }
            Err(SendFailure::NotSent(err)) => return Err(OptionalApiError::Request(err)),
            Err(SendFailure::OutcomeUnknown(detail)) => {
                return Err(OptionalApiError::Request(ApiError::Transport(detail)));
            }
        };
        parse_json(&text).map_err(OptionalApiError::Request)
    }

    pub(crate) async fn get_v1<T: DeserializeOwned>(
        &self,
        path: &str,
        params: &[(&str, String)],
    ) -> Result<T, ApiError> {
        let url = join_url(&self.endpoints.v1, path);
        let query = owned_params(params);
        let text = self.send_checked(Method::GET, &url, &query, None).await?;
        parse_json(&text)
    }

    #[allow(dead_code)]
    pub(crate) async fn post_openapi_json(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<(), ApiError> {
        self.send_openapi_json(Method::POST, path, Some(body))
            .await
            .map(|_| ())
    }

    #[allow(dead_code)]
    pub(crate) async fn delete_openapi_json(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<(), ApiError> {
        self.send_openapi_json(Method::DELETE, path, Some(body))
            .await
            .map(|_| ())
    }

    /// Sends `method` to `{v2}{path}` with a `countryCode` query built from the
    /// current auth state on every attempt (so proactive/401 refreshes update
    /// it) and an optional JSON body. Returns the parsed JSON body on 2xx (or
    /// `Value::Null` for an empty 2xx body).
    #[allow(dead_code)]
    pub(crate) async fn send_openapi_json(
        &self,
        method: Method,
        path: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<serde_json::Value, ApiError> {
        let url = join_url(&self.endpoints.v2, path);
        let text = match self
            .send_checked_detailed_with(&self.http, false, method, &url, body, |auth| {
                auth.openapi_query(&[])
            })
            .await
        {
            Ok((_, text)) => text,
            Err(SendFailure::NotSent(err) | SendFailure::RefreshFailed(err)) => return Err(err),
            Err(SendFailure::OutcomeUnknown(detail)) => {
                return Err(ApiError::Transport(detail));
            }
        };
        if text.trim().is_empty() {
            Ok(Value::Null)
        } else {
            parse_json(&text)
        }
    }

    /// Like [`send_openapi_json`], but returns the 2xx status code and raw
    /// body text so callers can classify an empty, invalid or incomplete
    /// success response themselves. Transport failures after the request may
    /// have been delivered come back as [`SendFailure::OutcomeUnknown`].
    ///
    /// Redirects are never followed on this mutation path (no-redirect
    /// client): a 3xx response is surfaced as
    /// [`SendFailure::OutcomeUnknown`] with its status and reconciliation
    /// guidance instead of replaying the request against the Location target.
    /// A direct 401 keeps the single refresh and retry (query rebuilt from the
    /// refreshed auth state); a direct connect failure stays
    /// [`SendFailure::NotSent`].
    pub(crate) async fn send_openapi_raw(
        &self,
        method: Method,
        path: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<(u16, String), SendFailure> {
        let http = auth::http_client_no_redirect();
        let url = join_url(&self.endpoints.v2, path);
        self.send_checked_detailed_with(&http, true, method, &url, body, |auth| {
            auth.openapi_query(&[])
        })
        .await
        .map(|(status, text)| (status.as_u16(), text))
    }

    /// Sends a one-shot mutation through the outcome-aware raw sender.
    ///
    /// Unknown outcomes (post-send/lost or truncated response, 3xx redirect
    /// that is not replayed) become a transport error with reconciliation
    /// guidance. 5xx/429 answers get the same unknown-outcome guidance while
    /// preserving their status; definitive 4xx rejections and pre-send connect
    /// failures (no redirect followed) stay unchanged.
    pub(crate) async fn send_mutation_raw(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        guidance: (&str, &str),
    ) -> Result<(), ApiError> {
        let (operation, recovery) = guidance;
        match self.send_openapi_raw(method, path, body).await {
            Ok(_) => Ok(()),
            Err(SendFailure::NotSent(err) | SendFailure::RefreshFailed(err)) => {
                Err(maybe_committed_http_failure(operation, recovery, err))
            }
            Err(SendFailure::OutcomeUnknown(detail)) => {
                Err(outcome_unknown_transport(operation, recovery, &detail))
            }
        }
    }

    /// Like [`send_checked`] for a GET whose query must follow the current
    /// auth state: the query is rebuilt before the first attempt and again
    /// after a 401 refresh, so the retry carries the refreshed session id and
    /// country code (falling back to the old values if the refresh kept them).
    pub(crate) async fn get_checked_rebuilding_query<F>(
        &self,
        url: &str,
        build_query: F,
    ) -> Result<String, ApiError>
    where
        F: Fn(&RequestAuth) -> Vec<(String, String)>,
    {
        match self
            .send_checked_detailed_with(&self.http, false, Method::GET, url, None, build_query)
            .await
        {
            Ok((_, text)) => Ok(text),
            Err(SendFailure::NotSent(err) | SendFailure::RefreshFailed(err)) => Err(err),
            Err(SendFailure::OutcomeUnknown(detail)) => Err(ApiError::Transport(detail)),
        }
    }

    fn auth_read(&self) -> std::sync::RwLockReadGuard<'_, RuntimeAuth> {
        self.auth
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn auth_write(&self) -> std::sync::RwLockWriteGuard<'_, RuntimeAuth> {
        self.auth
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Performs the refresh-token grant under the tokens write lock.
    ///
    /// `rejected` carries the token the server just answered 401 to: a forced
    /// refresh, unless another task already replaced it with a valid token.
    /// `None` is the proactive path, which re-checks freshness inside the lock
    /// so concurrent callers only refresh once. Returns `(access_token,
    /// performed_grant)`; `performed_grant == false` means a concurrent caller
    /// already installed a valid token.
    async fn grant_access_token(&self, rejected: Option<&str>) -> Result<(String, bool), ApiError> {
        let mut tokens = self.tokens.write().await;
        let now = self.now();
        match rejected {
            None => {
                if let Some(token) = tokens.valid_access_token(now) {
                    return Ok((token, false));
                }
            }
            Some(stale) => {
                if let Some(current) = tokens.access_token.as_deref() {
                    if current != stale && tokens.valid_access_token(now).is_some() {
                        return Ok((current.to_owned(), false));
                    }
                }
            }
        }

        let (refresh_token, client_id, client_secret) = {
            let auth_state = self.auth_read();
            (
                auth_state.refresh_token.clone(),
                auth_state.client_id.clone(),
                auth_state.client_secret.clone(),
            )
        };
        let Some(refresh_token) = refresh_token else {
            return Err(ApiError::Unauthorized("no refresh token stored".to_owned()));
        };

        let response = auth::refresh_access_token(
            &self.http,
            &self.endpoints.auth,
            &client_id,
            &client_secret,
            &refresh_token,
        )
        .await
        .map_err(|err| match err {
            AuthError::Rejected(detail) => ApiError::Unauthorized(detail),
            AuthError::Transport(detail) => ApiError::Transport(detail),
        })?;

        let access_token = response.access_token;
        let refresh = response.refresh_token.or(Some(refresh_token));
        let expiry = expiry_from(self.now(), response.expires_in);

        {
            let mut auth_state = self.auth_write();
            auth_state.refresh_token = refresh;
            if let Some(user) = response.user {
                auth_state.user_id = Some(user.user_id);
                if !user.country_code.trim().is_empty() {
                    auth_state.country_code = user.country_code;
                }
            }
        }

        tokens.access_token = Some(access_token.clone());
        tokens.expires_at = Some(expiry);
        // Credential publication is part of the grant commit: emit the renewed
        // pair BEFORE any caller awaits `/sessions`, so shutdown during a
        // pending lookup still hands the new credentials to the App. The
        // pending marker keeps concurrent metadata-dependent requests waiting
        // until the lookup settles (see wait_for_session_sync).
        tokens.pending_lookup_token = Some(access_token.clone());
        self.emit_token_update_locked(&tokens);
        Ok((access_token, true))
    }

    /// Refreshes the access token for a request (proactive or 401 retry).
    ///
    /// Credentials are published as part of the grant commit inside
    /// `grant_access_token`. The session lookup stays best effort on this path:
    /// a hiccup keeps the previous session metadata and never fails the token
    /// refresh; success publishes a follow-up metadata [`TokenUpdate`]. Other
    /// requests wait for the pending lookup before using the new token so they
    /// never attach stale session metadata to it.
    async fn refresh_token(&self, rejected: Option<&str>) -> Result<String, ApiError> {
        let (access_token, refreshed) = self.grant_access_token(rejected).await?;
        if !refreshed {
            self.wait_for_session_sync(&access_token).await;
            return Ok(access_token);
        }
        let lookup = self.fetch_and_commit_session(&access_token, true).await;
        self.finish_session_sync(&access_token).await;
        match lookup {
            Ok(LookupOutcome::Committed) => {}
            Ok(LookupOutcome::Superseded) => {
                tracing::debug!("consulta de sesión obsoleta tras renovar el token; se descarta");
                let tokens = self.tokens.read().await;
                if let Some(current) = tokens.valid_access_token(self.now()) {
                    return Ok(current);
                }
            }
            Err(err) => {
                tracing::debug!(
                    reason = %err,
                    "no se pudo actualizar la sesión tras renovar el token; se conserva la anterior"
                );
            }
        }
        Ok(access_token)
    }

    /// Fetches `GET /sessions` for `access_token` and, when the token is still
    /// current, commits the session metadata and optionally publishes one
    /// [`TokenUpdate`].
    ///
    /// The tokens read guard is held from the staleness check through the
    /// metadata commit and publish, so a lookup result for an already-replaced
    /// token is discarded and can never be paired with a newer token. A
    /// discarded lookup returns [`LookupOutcome::Superseded`] instead of a fake
    /// success so callers do not report the current token as synchronized.
    async fn fetch_and_commit_session(
        &self,
        access_token: &str,
        emit: bool,
    ) -> Result<LookupOutcome, ApiError> {
        let lookup = auth::fetch_session(&self.http, &self.endpoints.v1, access_token).await;
        // Ownership check happens BEFORE interpreting either success or failure:
        // a 401/transport error for an obsolete token must not be reported as a
        // current-token rejection (or mark the session online/stop retrying).
        let tokens = self.tokens.read().await;
        if tokens.access_token.as_deref() != Some(access_token) {
            tracing::debug!("consulta de sesión obsoleta tras renovar el token; se descarta");
            return Ok(LookupOutcome::Superseded);
        }
        match lookup {
            Ok(session) => {
                {
                    let mut auth_state = self.auth_write();
                    auth_state.session_id = Some(session.session_id);
                    auth_state.user_id = Some(session.user_id);
                    auth_state.country_code = session.country_code;
                }
                if emit {
                    self.emit_token_update_locked(&tokens);
                }
                drop(tokens);
                Ok(LookupOutcome::Committed)
            }
            Err(auth::AuthError::Rejected(detail)) => {
                tracing::debug!(
                    reason = %detail,
                    "sesión rechazada al actualizar; se conserva la anterior"
                );
                Err(ApiError::Unauthorized(detail))
            }
            Err(auth::AuthError::Transport(detail)) => {
                tracing::debug!(
                    reason = %detail,
                    "no se pudo actualizar la sesión; se conserva la anterior"
                );
                Err(ApiError::Transport(detail))
            }
        }
    }

    /// Publishes one [`TokenUpdate`] using an already-held tokens read guard
    /// (never re-acquires `tokens`, so it cannot deadlock with a waiting
    /// refresh writer). Publication goes through the token publication gate so
    /// worker shutdown can atomically cut off new publications while capturing
    /// every update committed before the cutoff.
    fn emit_token_update_locked(&self, tokens: &TokenState) {
        let auth_state = self.auth_read();
        let (Some(access_token), Some(expires_at)) =
            (tokens.access_token.clone(), tokens.expires_at)
        else {
            return;
        };
        let update = TokenUpdate {
            access_token,
            refresh_token: auth_state.refresh_token.clone(),
            expires_at: expires_at.to_rfc3339(),
            session_id: auth_state.session_id.clone(),
            user_id: auth_state.user_id,
            country_code: (!auth_state.country_code.trim().is_empty())
                .then(|| auth_state.country_code.clone()),
        };
        // No receiver means the app is shutting down or does not persist tokens.
        self.publication.send_if_open(&self.token_tx, update);
    }

    /// Clears the pending-lookup marker for `access_token` and wakes requests
    /// waiting for the outcome. Only the token that owns the current marker can
    /// clear it, so a newer grant's pending lookup is never released early.
    async fn finish_session_sync(&self, access_token: &str) {
        let mut tokens = self.tokens.write().await;
        if tokens.pending_lookup_token.as_deref() == Some(access_token) {
            tokens.pending_lookup_token = None;
            self.session_sync_notify.notify_waiters();
        }
    }

    /// Waits until the post-grant `/sessions` lookup for `access_token` settles
    /// (success or best-effort failure). Registers interest before checking the
    /// state so a concurrent `finish_session_sync` wakeup cannot be missed.
    async fn wait_for_session_sync(&self, access_token: &str) {
        loop {
            let notified = self.session_sync_notify.notified();
            tokio::pin!(notified);
            let _ = notified.as_mut().enable();
            {
                let tokens = self.tokens.read().await;
                if tokens.pending_lookup_token.as_deref() != Some(access_token) {
                    return;
                }
            }
            notified.as_mut().await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_once(
        &self,
        http: &reqwest::Client,
        method: Method,
        url: &str,
        query: &[(String, String)],
        body: Option<&Value>,
        token: &str,
    ) -> Result<reqwest::Response, SendFailure> {
        let mut request = http.request(method, url).bearer_auth(token);
        if !query.is_empty() {
            request = request.query(query);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        request.send().await.map_err(|err| {
            let is_connect = err.is_connect();
            // Never leak request URLs (track ids, session ids) into error text.
            let detail = err.without_url().to_string();
            if is_connect {
                SendFailure::NotSent(ApiError::Transport(detail))
            } else {
                SendFailure::OutcomeUnknown(detail)
            }
        })
    }

    /// Sends a request with Bearer auth, forcing one refresh and retry on 401.
    /// Returns the 2xx status and raw body text; non-2xx responses map to
    /// [`ApiError::Unauthorized`] (401) or [`ApiError::Api`] (everything else,
    /// including 403 passthrough and 429/5xx), while transport failures are
    /// classified as [`SendFailure`].
    async fn send_checked_detailed(
        &self,
        method: Method,
        url: &str,
        query: &[(String, String)],
        body: Option<&Value>,
    ) -> Result<(reqwest::StatusCode, String), SendFailure> {
        self.send_checked_detailed_with(&self.http, false, method, url, body, |_| query.to_vec())
            .await
    }

    /// Core checked sender. Selects one token+metadata snapshot, builds the
    /// query from it for the first send, and on an actual 401 refreshes once
    /// and rebuilds the query from the refreshed token+metadata snapshot.
    /// When `reject_redirects_as_unknown` is set (mutation sends that never
    /// follow redirects), a 3xx response becomes an unknown mutation outcome
    /// instead of an ordinary HTTP rejection.
    async fn send_checked_detailed_with<F>(
        &self,
        http: &reqwest::Client,
        reject_redirects_as_unknown: bool,
        method: Method,
        url: &str,
        body: Option<&Value>,
        build_query: F,
    ) -> Result<(reqwest::StatusCode, String), SendFailure>
    where
        F: Fn(&RequestAuth) -> Vec<(String, String)>,
    {
        let auth = self
            .select_request_auth()
            .await
            .map_err(SendFailure::RefreshFailed)?;
        self.send_checked_detailed_after_auth(
            http,
            reject_redirects_as_unknown,
            method,
            url,
            body,
            &auth,
            &build_query,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_checked_detailed_after_auth<F>(
        &self,
        http: &reqwest::Client,
        reject_redirects_as_unknown: bool,
        method: Method,
        url: &str,
        body: Option<&Value>,
        first_auth: &RequestAuth,
        build_query: &F,
    ) -> Result<(reqwest::StatusCode, String), SendFailure>
    where
        F: Fn(&RequestAuth) -> Vec<(String, String)>,
    {
        let mut active_token = first_auth.token.clone();
        let mut sensitive = vec![active_token.clone()];
        let mut query = build_query(first_auth);
        let response = self
            .send_once(http, method.clone(), url, &query, body, &active_token)
            .await?;

        let response = if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            let _ = response.bytes().await;
            let refreshed = self
                .refresh_token(Some(&active_token))
                .await
                .map_err(SendFailure::RefreshFailed)?;
            let retry_auth = self.snapshot_after_refresh(refreshed).await;
            active_token = retry_auth.token.clone();
            if !sensitive.iter().any(|token| token == &active_token) {
                sensitive.push(active_token.clone());
            }
            query = build_query(&retry_auth);
            let retried = self
                .send_once(http, method, url, &query, body, &active_token)
                .await?;
            if retried.status() == reqwest::StatusCode::UNAUTHORIZED {
                // The retried request was definitively rejected with 401, so
                // it cannot have caused a side effect. A truncated diagnostic
                // body falls back to a status-only Unauthorized error; echoed
                // bearer tokens are redacted before the error leaves the client.
                let text = retried.text().await.unwrap_or_default();
                let raw = error_detail(reqwest::StatusCode::UNAUTHORIZED, &text);
                let secrets: Vec<&str> = sensitive.iter().map(String::as_str).collect();
                let message = auth::redact_sensitive_detail(&raw, &secrets);
                return Err(SendFailure::NotSent(ApiError::Unauthorized(message)));
            }
            retried
        } else {
            response
        };

        let status = response.status();
        // Non-2xx bodies are optional diagnostics: when reading one fails,
        // keep the known HTTP error with a status-only message. A 2xx body is
        // the payload itself, so its read failure stays an unknown outcome.
        let text = match response.text().await {
            Ok(text) => text,
            Err(err) if status.is_success() => {
                return Err(SendFailure::OutcomeUnknown(err.without_url().to_string()));
            }
            Err(_) => String::new(),
        };
        if status.is_success() {
            return Ok((status, text));
        }
        // Mutation sends never auto-follow redirects: a 3xx answer is surfaced
        // as an unknown outcome without replaying or refreshing.
        if reject_redirects_as_unknown && status.is_redirection() {
            return Err(SendFailure::OutcomeUnknown(redirect_not_replayed_detail(
                status,
            )));
        }
        let raw = error_detail(status, &text);
        let secrets: Vec<&str> = sensitive.iter().map(String::as_str).collect();
        let message = auth::redact_sensitive_detail(&raw, &secrets);
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(SendFailure::NotSent(ApiError::Unauthorized(message)));
        }
        Err(SendFailure::NotSent(ApiError::Api {
            status: status.as_u16(),
            message,
        }))
    }

    /// Sends a request with Bearer auth, forcing one refresh and retry on 401.
    /// Returns the response body text on 2xx; non-2xx responses map to
    /// [`ApiError::Unauthorized`] (401) or [`ApiError::Api`] (everything else,
    /// including 403 passthrough and 429/5xx).
    async fn send_checked(
        &self,
        method: Method,
        url: &str,
        query: &[(String, String)],
        body: Option<&Value>,
    ) -> Result<String, ApiError> {
        match self.send_checked_detailed(method, url, query, body).await {
            Ok((_, text)) => Ok(text),
            Err(SendFailure::NotSent(err) | SendFailure::RefreshFailed(err)) => Err(err),
            Err(SendFailure::OutcomeUnknown(detail)) => Err(ApiError::Transport(detail)),
        }
    }
}

fn join_url(base: &str, path: &str) -> String {
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}

fn owned_params(params: &[(&str, String)]) -> Vec<(String, String)> {
    params
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

fn expiry_from(now: DateTime<Utc>, expires_in: u64) -> DateTime<Utc> {
    i64::try_from(expires_in)
        .ok()
        .and_then(TimeDelta::try_seconds)
        .and_then(|delta| now.checked_add_signed(delta))
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
}

fn parse_json<T: DeserializeOwned>(text: &str) -> Result<T, ApiError> {
    serde_json::from_str(text)
        .map_err(|err| ApiError::Transport(format!("invalid response: {err}")))
}

/// Detail for a 3xx response to a one-shot mutation whose client never
/// follows redirects: the original request was not replayed, but Tidal may
/// already have acted on it before answering with the redirect.
fn redirect_not_replayed_detail(status: reqwest::StatusCode) -> String {
    format!(
        "mutation got HTTP {} redirect — not replayed; refresh/reconcile before retrying",
        status.as_u16()
    )
}

/// Classifies an HTTP error returned by a mutation that may have committed on
/// Tidal. A 5xx or 429 answer can arrive after Tidal committed (or from an
/// intermediary), so it gets unknown-outcome guidance; definitive 4xx
/// rejections (with 401 handled by the core) stay ordinary errors without
/// retry guidance.
fn maybe_committed_http_failure(operation: &str, recovery: &str, err: ApiError) -> ApiError {
    match err {
        ApiError::Api { status, message } if status >= 500 || status == 429 => ApiError::Api {
            status,
            message: format!("{operation}: outcome unknown — {recovery}: {message}"),
        },
        other => other,
    }
}

fn outcome_unknown_transport(operation: &str, recovery: &str, detail: &str) -> ApiError {
    ApiError::Transport(format!(
        "{operation}: outcome unknown — {recovery}: {detail}"
    ))
}

fn unconfirmed_success(operation: &str, recovery: &str, status: u16, outcome: &str) -> ApiError {
    ApiError::Api {
        status,
        message: format!("{operation}: Tidal may have {outcome} — {recovery}"),
    }
}

/// Error message for a non-2xx response: Tidal's `errors[0].detail`, then
/// `error_description`/`error`, then a truncated body snippet.
fn error_detail(status: reqwest::StatusCode, body: &str) -> String {
    let detail = extract_detail(body);
    if detail.is_empty() {
        format!("HTTP {status}")
    } else {
        detail
    }
}

fn extract_detail(body: &str) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(body) {
        let tidal_detail = value
            .get("errors")
            .and_then(Value::as_array)
            .and_then(|errors| errors.first())
            .and_then(|error| error.get("detail"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty());
        if let Some(detail) = tidal_detail {
            return truncate_chars(detail, ERROR_DETAIL_MAX_CHARS);
        }
        for key in ["error_description", "error"] {
            let text = value
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty());
            if let Some(text) = text {
                return truncate_chars(text, ERROR_DETAIL_MAX_CHARS);
            }
        }
    }
    truncate_chars(body.trim(), ERROR_DETAIL_MAX_CHARS)
}

/// Caps `text` at `max_chars` characters including the trailing ellipsis.
fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

// ── Shared helpers for the catalog read modules ─────────────────────────────

/// Next-page reference found in a JSON:API response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NextPage {
    /// `links.next`: a v2 path (usually carrying its own query) or absolute URL.
    Link(String),
    /// `links.meta.nextCursor`: opaque cursor sent back as `page[cursor]`.
    Cursor(String),
}

impl NextPage {
    fn is_empty(&self) -> bool {
        match self {
            NextPage::Link(link) => link.trim().is_empty(),
            NextPage::Cursor(cursor) => cursor.trim().is_empty(),
        }
    }
}

#[derive(Clone, Debug)]
enum PageSource {
    Initial,
    Cursor(String),
    Link(String),
}

enum OpenapiPlan {
    Path {
        base: reqwest::Url,
        params: Vec<(String, String)>,
    },
    Link {
        base: reqwest::Url,
        include_missing: Option<String>,
        country_missing: bool,
    },
}

impl OpenapiPlan {
    fn base_url(&self) -> &str {
        match self {
            OpenapiPlan::Path { base, .. } | OpenapiPlan::Link { base, .. } => base.as_str(),
        }
    }

    fn query(&self, auth: &RequestAuth) -> Vec<(String, String)> {
        match self {
            OpenapiPlan::Path { params, .. } => {
                let mut query = Vec::with_capacity(params.len() + 1);
                query.push(("countryCode".to_owned(), auth.country_code.clone()));
                query.extend(params.iter().cloned());
                query
            }
            OpenapiPlan::Link {
                include_missing,
                country_missing,
                ..
            } => {
                let mut query = Vec::new();
                if let Some(include) = include_missing {
                    query.push(("include".to_owned(), include.clone()));
                }
                if *country_missing {
                    query.push(("countryCode".to_owned(), auth.country_code.clone()));
                }
                query
            }
        }
    }

    fn url_for(&self, auth: &RequestAuth) -> reqwest::Url {
        let mut url = match self {
            OpenapiPlan::Path { base, .. } | OpenapiPlan::Link { base, .. } => base.clone(),
        };
        let query = self.query(auth);
        if !query.is_empty() {
            let mut pairs = url.query_pairs_mut();
            for (key, value) in query {
                pairs.append_pair(&key, &value);
            }
        }
        url
    }
}

impl ApiClient {
    fn openapi_path_plan(
        &self,
        path: &str,
        params: &[(&str, String)],
    ) -> Result<OpenapiPlan, ApiError> {
        let raw = join_url(&self.endpoints.v2, path);
        let base = reqwest::Url::parse(&raw)
            .map_err(|err| ApiError::Transport(format!("invalid API URL: {err}")))?;
        Ok(OpenapiPlan::Path {
            base,
            params: owned_params(params),
        })
    }

    /// Resolves and validates a continuation link against the configured v2
    /// base BEFORE any token selection/refresh. Rejects destinations outside
    /// the configured API origin (scheme, host and effective port must match;
    /// embedded credentials are refused) so the bearer token is never attached
    /// to an arbitrary link. Missing client-supplied `include`/`countryCode`
    /// params are appended per send attempt from that attempt's metadata
    /// snapshot, preserving server-supplied query parameters.
    ///
    /// A malformed link or a policy refusal (foreign origin / embedded
    /// credentials) is a page-local rejection reported as a non-transport
    /// `ApiError::Api { status: 400 }`, so callers keep the signed-in shell
    /// and their page-level Retry instead of treating it as lost connectivity.
    /// Only a misconfigured API base URL remains `ApiError::Transport`.
    fn openapi_link_plan(
        &self,
        link: &str,
        ensure_include: Option<&str>,
    ) -> Result<OpenapiPlan, ApiError> {
        let base = reqwest::Url::parse(&self.endpoints.v2)
            .map_err(|err| ApiError::Transport(format!("invalid API base URL: {err}")))?;
        if !matches!(base.scheme(), "http" | "https") {
            return Err(ApiError::Transport(
                "unsupported API base URL scheme".to_owned(),
            ));
        }
        let invalid_link = || ApiError::Api {
            status: 400,
            message: "invalid continuation URL".to_owned(),
        };
        let trimmed = link.trim();
        let url = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            reqwest::Url::parse(trimmed).map_err(|_| invalid_link())?
        } else {
            let base_str = base.as_str().trim_end_matches('/');
            let joined = if let Some(rest) = trimmed.strip_prefix("/v2/") {
                format!("{base_str}/{rest}")
            } else {
                format!("{base_str}/{}", trimmed.trim_start_matches('/'))
            };
            reqwest::Url::parse(&joined).map_err(|_| invalid_link())?
        };
        let same_origin = url.scheme() == base.scheme()
            && url.host_str() == base.host_str()
            && url.port_or_known_default() == base.port_or_known_default()
            && url.username().is_empty()
            && url.password().is_none();
        if !same_origin {
            return Err(ApiError::Api {
                status: 400,
                message: format!(
                    "refusing authenticated continuation outside the configured API origin: {}",
                    url.origin().ascii_serialization()
                ),
            });
        }
        let has_include = url.query_pairs().any(|(key, _)| key == "include");
        let has_country = url.query_pairs().any(|(key, _)| key == "countryCode");
        let include_missing = ensure_include
            .map(str::trim)
            .filter(|include| !include.is_empty())
            .filter(|_| !has_include)
            .map(str::to_owned);
        Ok(OpenapiPlan::Link {
            base: url,
            include_missing,
            country_missing: !has_country,
        })
    }

    /// GETs an arbitrary v2 link (`links.next` path or same-origin URL), adding
    /// `include` and `countryCode` when the link does not carry them already.
    /// The origin is validated before any credential refresh/API work, and a
    /// 401 retry rebuilds only the client-supplied missing metadata.
    pub(crate) async fn get_openapi_link(
        &self,
        link: &str,
        ensure_include: Option<&str>,
    ) -> Result<Value, ApiError> {
        let plan = self.openapi_link_plan(link, ensure_include)?;
        let base_url = plan.base_url().to_owned();
        let text = match self
            .send_checked_detailed_with(&self.http, false, Method::GET, &base_url, None, |auth| {
                plan.query(auth)
            })
            .await
        {
            Ok((_, text)) => text,
            Err(SendFailure::NotSent(err) | SendFailure::RefreshFailed(err)) => return Err(err),
            Err(SendFailure::OutcomeUnknown(detail)) => {
                return Err(ApiError::Transport(detail));
            }
        };
        parse_json(&text)
    }

    /// Drains every page of a paginated v2 endpoint, following `links.next`
    /// and `links.meta.nextCursor` from `parse` until a page has no next page.
    ///
    /// Every request (initial, cursor or link; normalized as origin + path +
    /// query pairs) is checked against the previously requested pages before
    /// being fetched. A repeated request means pagination looped, so the drain
    /// fails with `ApiError::Api { status: 508, .. }` instead of returning the
    /// partial rows collected so far as if the list were complete.
    pub(crate) async fn fetch_openapi_all<T>(
        &self,
        path: &str,
        params: &[(&str, String)],
        include_hint: Option<&str>,
        parse: impl Fn(&Value) -> (Vec<T>, Option<NextPage>),
    ) -> Result<Vec<T>, ApiError> {
        let items = self
            .fetch_openapi_pages(path, params, include_hint, Vec::new(), |resp, items| {
                let (mut page, next) = parse(resp);
                items.append(&mut page);
                next
            })
            .await?;
        Ok(items)
    }

    /// Paginates an OpenAPI relationship/collection endpoint while folding
    /// every page into `state` via `parse`. Used by favorites/follows to
    /// accumulate authoritative membership ids and renderable rows together.
    pub(crate) async fn fetch_openapi_pages<A>(
        &self,
        path: &str,
        params: &[(&str, String)],
        include_hint: Option<&str>,
        mut state: A,
        mut parse: impl FnMut(&Value, &mut A) -> Option<NextPage>,
    ) -> Result<A, ApiError> {
        let mut seen = HashSet::new();
        let mut source = PageSource::Initial;
        loop {
            // Build/validate the page plan BEFORE selecting/refreshing a token:
            // a rejected continuation link starts no auth or API work.
            let plan = match &source {
                PageSource::Initial => self.openapi_path_plan(path, params)?,
                PageSource::Cursor(cursor) => {
                    let mut all: Vec<(&str, String)> = params.to_vec();
                    all.push(("page[cursor]", cursor.clone()));
                    self.openapi_path_plan(path, &all)?
                }
                PageSource::Link(link) => self.openapi_link_plan(link, include_hint)?,
            };
            let auth = self.select_request_auth().await?;
            let identity_url = plan.url_for(&auth);
            if !seen.insert(request_identity(&identity_url)) {
                return Err(ApiError::Api {
                    status: 508,
                    message: format!(
                        "pagination loop detected: repeated request to {}",
                        identity_url.path()
                    ),
                });
            }
            let base_url = plan.base_url().to_owned();
            let text = match self
                .send_checked_detailed_after_auth(
                    &self.http,
                    false,
                    Method::GET,
                    &base_url,
                    None,
                    &auth,
                    &|snapshot: &RequestAuth| plan.query(snapshot),
                )
                .await
            {
                Ok((_, text)) => text,
                Err(SendFailure::NotSent(err) | SendFailure::RefreshFailed(err)) => {
                    return Err(err);
                }
                Err(SendFailure::OutcomeUnknown(detail)) => {
                    return Err(ApiError::Transport(detail));
                }
            };
            let resp: Value = parse_json(&text)?;
            let next = parse(&resp, &mut state);
            let Some(next) = next.filter(|next| !next.is_empty()) else {
                break;
            };
            source = match next {
                NextPage::Link(link) => PageSource::Link(link),
                NextPage::Cursor(cursor) => PageSource::Cursor(cursor),
            };
        }
        Ok(state)
    }
}

/// Normalized identity of an authenticated GET (origin + path + sorted query
/// pairs) used to detect pagination loops across cursor and link forms.
fn request_identity(url: &reqwest::Url) -> String {
    let mut pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    pairs.sort();
    let mut identity = format!(
        "{}://{}:{}{}",
        url.scheme(),
        url.host_str().unwrap_or_default(),
        url.port_or_known_default().unwrap_or_default(),
        url.path().trim_end_matches('/')
    );
    for (key, value) in pairs {
        identity.push('\u{1f}');
        identity.push_str(&key);
        identity.push('=');
        identity.push_str(&value);
    }
    identity
}

fn non_empty_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn next_from_links(links: &Value) -> Option<NextPage> {
    if let Some(link) = non_empty_string(links.get("next")) {
        return Some(NextPage::Link(link));
    }
    if let Some(cursor) = non_empty_string(links.pointer("/meta/nextCursor"))
        .or_else(|| non_empty_string(links.get("nextCursor")))
    {
        return Some(NextPage::Cursor(cursor));
    }
    None
}

/// Extracts the next-page reference from a JSON:API response: first the
/// named relationship's links (collection responses), then top-level links,
/// `data.links` and finally a top-level `meta.nextCursor`.
pub(crate) fn parse_next_page(resp: &Value, relationship: Option<&str>) -> Option<NextPage> {
    if let Some(rel) = relationship {
        let rel_obj = resp.pointer(&format!("/data/relationships/{rel}"));
        if let Some(next) = rel_obj
            .and_then(|rel| rel.get("links"))
            .and_then(next_from_links)
        {
            return Some(next);
        }
        if let Some(cursor) =
            rel_obj.and_then(|rel| non_empty_string(rel.pointer("/meta/nextCursor")))
        {
            return Some(NextPage::Cursor(cursor));
        }
    }
    if let Some(next) = resp.get("links").and_then(next_from_links) {
        return Some(next);
    }
    if let Some(next) = resp.pointer("/data/links").and_then(next_from_links) {
        return Some(next);
    }
    non_empty_string(resp.pointer("/meta/nextCursor")).map(NextPage::Cursor)
}

/// `PT5M10S` → 310, `PT1M2.5S` → 62, `PT2.05M` → 123. Components are scaled
/// with exact integer decimal arithmetic and truncated to whole seconds only
/// once at the end (no binary floating point). Clamped to `u32::MAX` so absurd
/// inputs never overflow.
pub(crate) fn parse_iso_duration(raw: &str) -> u32 {
    // Fractional digits beyond this are truncated: they can only shrink the
    // value and 18 digits is far beyond anything Tidal emits.
    const MAX_FRACTION_DIGITS: usize = 18;

    let trimmed = raw.trim();
    let body = trimmed.strip_prefix('P').unwrap_or(trimmed);
    let body = body.strip_prefix('T').unwrap_or(body);

    // (whole, fraction numerator, fraction digit count, multiplier in seconds)
    let mut components: Vec<(u128, u128, usize, u128)> = Vec::new();
    let mut digits = String::new();
    let mut fraction_digits = String::new();
    let mut after_point = false;
    for ch in body.chars() {
        match ch {
            '0'..='9' => {
                if after_point {
                    if fraction_digits.len() < MAX_FRACTION_DIGITS {
                        fraction_digits.push(ch);
                    }
                } else {
                    digits.push(ch);
                }
            }
            '.' | ',' => {
                if !after_point {
                    after_point = true;
                }
            }
            'H' | 'M' | 'S' => {
                let multiplier = match ch {
                    'H' => 3600,
                    'M' => 60,
                    _ => 1,
                };
                let whole = digits.parse::<u128>().unwrap_or(0);
                let (fraction, fraction_len) = if fraction_digits.is_empty() {
                    (0, 0)
                } else {
                    (
                        fraction_digits.parse::<u128>().unwrap_or(0),
                        fraction_digits.len(),
                    )
                };
                components.push((whole, fraction, fraction_len, multiplier));
                digits.clear();
                fraction_digits.clear();
                after_point = false;
            }
            'T' | 'D' => {
                digits.clear();
                fraction_digits.clear();
                after_point = false;
            }
            _ => {}
        }
    }
    let Some(max_fraction_len) = components.iter().map(|component| component.2).max() else {
        return 0;
    };
    let scale = 10_u128.saturating_pow(max_fraction_len as u32);
    let mut total_scaled = 0_u128;
    for (whole, fraction, fraction_len, multiplier) in components {
        let fraction_scale = 10_u128.saturating_pow((max_fraction_len - fraction_len) as u32);
        let component_scaled = whole
            .saturating_mul(scale)
            .saturating_add(fraction.saturating_mul(fraction_scale));
        total_scaled = total_scaled.saturating_add(component_scaled.saturating_mul(multiplier));
    }
    let seconds = total_scaled / scale;
    u32::try_from(seconds).unwrap_or(u32::MAX)
}

/// Duration from track attributes: ISO-8601 strings (`PT3M58S`) or plain
/// seconds (numeric or numeric string). Missing/null → 0.
pub(crate) fn parse_track_duration(attrs: &serde_json::Map<String, Value>) -> u32 {
    match attrs.get("duration") {
        Some(Value::Number(number)) => number
            .as_u64()
            .and_then(|secs| u32::try_from(secs).ok())
            .unwrap_or(0),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            trimmed
                .parse::<u32>()
                .unwrap_or_else(|_| parse_iso_duration(trimmed))
        }
        _ => 0,
    }
}

fn value_u64(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
}

pub(crate) fn value_u32(value: Option<&Value>) -> Option<u32> {
    value_u64(value).and_then(|value| u32::try_from(value).ok())
}

/// Track count for a playlist object. V2 `numberOfTrackItems` counts tracks
/// only, while `numberOfItems` also includes videos; fall back to
/// `numberOfItems` and then `numberOfTracks` when the track count is absent.
pub(crate) fn playlist_track_count(attrs: &serde_json::Map<String, Value>) -> Option<u32> {
    value_u32(attrs.get("numberOfTrackItems"))
        .or_else(|| value_u32(attrs.get("numberOfItems")))
        .or_else(|| value_u32(attrs.get("numberOfTracks")))
}

pub(crate) fn extract_media_metadata(
    attrs: &serde_json::Map<String, Value>,
) -> Option<MediaMetadata> {
    attrs
        .get("mediaTags")
        .and_then(Value::as_array)
        .map(|tags| MediaMetadata {
            tags: tags
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
        })
}

/// True when a JSON:API resource or reference declares the given `type`.
pub(crate) fn is_resource_type(obj: &Value, ty: &str) -> bool {
    obj.get("type").and_then(Value::as_str) == Some(ty)
}

/// Indexes one `type` out of `included` by id, for relationships that only
/// carry ids. A missing or null `included` yields an empty map.
pub(crate) fn build_included_map(resp: &Value, ty: &str) -> HashMap<String, Value> {
    let mut map = HashMap::new();
    if let Some(included) = resp.get("included").and_then(Value::as_array) {
        for item in included {
            if item.get("type").and_then(Value::as_str) == Some(ty)
                && let Some(id) = item.get("id").and_then(Value::as_str)
            {
                map.insert(id.to_owned(), item.clone());
            }
        }
    }
    map
}

pub(crate) fn build_artist_map(resp: &Value) -> HashMap<String, Value> {
    build_included_map(resp, "artists")
}

/// Every artist credited on a track, in relationship order. Ids absent from
/// `included` are skipped rather than rendered blank; the numeric Tidal artist
/// id is parsed from the relationship reference and kept on the [`ArtistRef`].
pub(crate) fn extract_artists_from_track(
    track_obj: &Value,
    artist_map: &HashMap<String, Value>,
) -> Vec<ArtistRef> {
    let Some(refs) = track_obj
        .pointer("/relationships/artists/data")
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    refs.iter()
        .filter_map(|artist_ref| {
            let raw_id = artist_ref.get("id").and_then(Value::as_str)?;
            let id = raw_id.parse::<u64>().ok().filter(|parsed| *parsed != 0);
            let name = artist_map
                .get(raw_id)?
                .pointer("/attributes/name")
                .and_then(Value::as_str)?;
            Some(ArtistRef {
                id,
                name: name.to_owned(),
            })
        })
        .collect()
}

/// Primary artist credited on an album: display name plus the numeric Tidal id
/// parsed from the relationship reference when it is valid.
pub(crate) fn extract_artist_from_album(
    album_obj: &Value,
    artist_map: &HashMap<String, Value>,
) -> Option<ArtistRef> {
    let raw_id = album_obj
        .pointer("/relationships/artists/data/0/id")
        .and_then(Value::as_str)?;
    let id = raw_id.parse::<u64>().ok().filter(|parsed| *parsed != 0);
    let name = artist_map
        .get(raw_id)
        .and_then(|artist_obj| artist_obj.pointer("/attributes/name"))
        .and_then(Value::as_str)?;
    Some(ArtistRef {
        id,
        name: name.to_owned(),
    })
}

pub(crate) fn extract_album_id_from_track(track_obj: &Value) -> u64 {
    track_obj
        .pointer("/relationships/albums/data/0/id")
        .and_then(Value::as_str)
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(0)
}

fn parse_track_numbers(attrs: &serde_json::Map<String, Value>) -> (Option<u32>, Option<u32>) {
    let track_number = value_u32(attrs.get("trackNumber"));
    let disc_number =
        value_u32(attrs.get("discNumber")).or_else(|| value_u32(attrs.get("volumeNumber")));
    (track_number, disc_number)
}

/// Largest artwork width worth resolving (Tidal serves identical bytes for
/// 160/320/480; 1080 is a genuinely bigger download).
const COVER_MAX_WIDTH: u64 = 480;

fn artwork_is_still(artwork: &Value) -> bool {
    !matches!(
        artwork
            .pointer("/attributes/mediaType")
            .and_then(Value::as_str),
        Some("VIDEO")
    )
}

fn pick_artwork_file_href(files: &[Value]) -> Option<String> {
    let candidates: Vec<(u64, &str)> = files
        .iter()
        .filter_map(|file| {
            let href = file.get("href").and_then(Value::as_str)?;
            let width = file
                .pointer("/meta/width")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            Some((width, href))
        })
        .collect();
    if let Some((_, href)) = candidates.iter().find(|(width, _)| *width == 320) {
        return Some((*href).to_owned());
    }
    let mut best: Option<(u64, &str)> = None;
    for &(width, href) in &candidates {
        let better = match best {
            None => true,
            Some((best_width, _)) => {
                let width_under = width <= COVER_MAX_WIDTH;
                let best_under = best_width <= COVER_MAX_WIDTH;
                if width_under && best_under {
                    width > best_width
                } else if !width_under && !best_under {
                    width < best_width
                } else {
                    width_under
                }
            }
        };
        if better {
            best = Some((width, href));
        }
    }
    best.map(|(_, href)| href.to_owned())
}

fn artwork_href(artwork: &Value) -> Option<String> {
    if !artwork_is_still(artwork) {
        return None;
    }
    let files = artwork.pointer("/attributes/files")?.as_array()?;
    pick_artwork_file_href(files)
}

fn relationship_ids(obj: &Value, rel: &str) -> Vec<String> {
    let mut ids = Vec::new();
    if let Some(refs) = obj
        .pointer(&format!("/relationships/{rel}/data"))
        .and_then(Value::as_array)
    {
        for item_ref in refs {
            if let Some(id) = item_ref.get("id").and_then(Value::as_str) {
                ids.push(id.to_owned());
            }
        }
    } else if let Some(id) = obj
        .pointer(&format!("/relationships/{rel}/data/id"))
        .and_then(Value::as_str)
    {
        ids.push(id.to_owned());
    }
    ids
}

/// Resolves an artwork relationship to a still-image href. Referenced still
/// artworks always win over animated (VIDEO) ones; if only a video artwork is
/// referenced its first file is returned as a last resort.
fn resolve_relationship_artwork(
    obj: &Value,
    rel: &str,
    artwork_map: &HashMap<String, Value>,
) -> Option<String> {
    let ids = relationship_ids(obj, rel);
    for id in &ids {
        if let Some(artwork) = artwork_map.get(id)
            && let Some(href) = artwork_href(artwork)
        {
            return Some(href);
        }
    }
    for id in &ids {
        if let Some(artwork) = artwork_map.get(id)
            && let Some(href) = artwork
                .pointer("/attributes/files/0/href")
                .and_then(Value::as_str)
        {
            return Some(href.to_owned());
        }
    }
    None
}

pub(crate) fn resolve_cover_art(
    obj: &Value,
    artwork_map: &HashMap<String, Value>,
) -> Option<String> {
    resolve_relationship_artwork(obj, "coverArt", artwork_map)
}

pub(crate) fn resolve_profile_art(
    obj: &Value,
    artwork_map: &HashMap<String, Value>,
) -> Option<String> {
    resolve_relationship_artwork(obj, "profileArt", artwork_map)
}

/// Enriches a track's album metadata from included `albums`/`artworks` maps:
/// title, release date, track count and the resolved still `coverArt` URL.
/// Listings that request album covers through nested includes (for example
/// `items.albums.coverArt`) use this so every track row can show its real
/// artwork without a per-track detail request.
pub(crate) fn fill_track_album_metadata(
    track: &mut Track,
    album_map: &HashMap<String, Value>,
    artwork_map: &HashMap<String, Value>,
) {
    let Some(album) = track.album.as_mut() else {
        return;
    };
    let Some(album_obj) = album_map.get(&album.id.to_string()) else {
        return;
    };
    if album.title.trim().is_empty()
        && let Some(title) = album_obj
            .pointer("/attributes/title")
            .and_then(Value::as_str)
    {
        album.title = title.to_owned();
    }
    if album.cover.is_none() {
        album.cover = resolve_cover_art(album_obj, artwork_map);
    }
    if album.release_date.is_none() {
        album.release_date = album_obj
            .pointer("/attributes/releaseDate")
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    if album.number_of_tracks.is_none() {
        album.number_of_tracks = value_u32(album_obj.pointer("/attributes/numberOfTracks"))
            .or_else(|| value_u32(album_obj.pointer("/attributes/numberOfTrackItems")))
            .or_else(|| value_u32(album_obj.pointer("/attributes/numberOfItems")));
    }
}

/// Riptide-style fallback: scans `included` artworks for a still image when
/// the object did not carry a resolvable artwork relationship. Keys are sorted
/// so the choice is deterministic.
pub(crate) fn first_still_artwork_href(artwork_map: &HashMap<String, Value>) -> Option<String> {
    let mut keys: Vec<&String> = artwork_map.keys().collect();
    keys.sort();
    let mut fallback = None;
    for key in keys {
        let artwork = &artwork_map[key];
        if artwork_is_still(artwork) {
            if let Some(href) = artwork_href(artwork) {
                return Some(href);
            }
        } else if fallback.is_none() {
            fallback = artwork
                .pointer("/attributes/files/0/href")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
    }
    fallback
}

/// Builds a [`Track`] from an `included` `tracks` object. Returns `None` only
/// when `track_id` is not numeric. Missing/null attributes take defaults.
pub(crate) fn build_track(
    track_id: &str,
    track_obj: &Value,
    artist_map: &HashMap<String, Value>,
) -> Option<Track> {
    let id = track_id.parse::<u64>().ok()?;
    let empty = serde_json::Map::new();
    let attrs = track_obj
        .get("attributes")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let artists = extract_artists_from_track(track_obj, artist_map);
    let attr_album = attrs.get("album").and_then(Value::as_object);
    let attr_album_id = attr_album
        .and_then(|album| value_u64(album.get("id")))
        .unwrap_or(0);
    let rel_album_id = extract_album_id_from_track(track_obj);
    let album_id = if rel_album_id != 0 {
        rel_album_id
    } else {
        attr_album_id
    };
    let album_title = attr_album
        .and_then(|album| album.get("title"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let album = (album_id != 0 || !album_title.is_empty() || attr_album.is_some()).then(|| Album {
        id: album_id,
        title: album_title,
        artist: artists.first().cloned(),
        ..Album::default()
    });
    let (track_number, disc_number) = parse_track_numbers(attrs);
    Some(Track {
        id,
        title: attrs
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        duration: parse_track_duration(attrs),
        artist: artists.first().cloned(),
        artists,
        album,
        media_metadata: extract_media_metadata(attrs),
        added_at: None,
        playlist_item_id: None,
        track_number,
        disc_number,
    })
}

/// Builds an [`Album`] from an `included` `albums` object. `album_id` defaults
/// to the object's own `id`. The cover is the resolved still-artwork href from
/// the included artwork (the `coverArt` relationship id alone is opaque and
/// must not be stored: `cover_art_url` would turn it into a broken CDN URL).
pub(crate) fn build_album(
    album_id: Option<&str>,
    album_obj: &Value,
    artist_map: &HashMap<String, Value>,
    artwork_map: &HashMap<String, Value>,
) -> Option<Album> {
    let id = match album_id {
        Some(raw) => raw.parse::<u64>().ok()?,
        None => album_obj
            .get("id")
            .and_then(Value::as_str)
            .and_then(|raw| raw.parse::<u64>().ok())?,
    };
    let empty = serde_json::Map::new();
    let attrs = album_obj
        .get("attributes")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let cover = resolve_cover_art(album_obj, artwork_map);
    Some(Album {
        id,
        title: attrs
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        number_of_tracks: value_u32(attrs.get("numberOfTrackItems"))
            .or_else(|| value_u32(attrs.get("numberOfTracks")))
            .or_else(|| value_u32(attrs.get("numberOfItems"))),
        release_date: attrs
            .get("releaseDate")
            .and_then(Value::as_str)
            .map(str::to_owned),
        cover,
        artist: extract_artist_from_album(album_obj, artist_map),
        media_metadata: extract_media_metadata(attrs),
        added_at: None,
        album_type: attrs
            .get("albumType")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

/// Percent-encodes a query value (used when synthesising a `links.next` path
/// from an opaque `meta.nextCursor`).
pub(crate) fn encode_query_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Shared helpers for the domain modules' wiremock tests.
#[cfg(test)]
pub(crate) mod test_support {
    use super::{ApiClient, Endpoints, TokenUpdate};
    use crate::config::Config;
    use chrono::{TimeDelta, Utc};
    use serde_json::Value;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
    use wiremock::MockServer;

    pub fn fixture(raw: &str) -> Value {
        serde_json::from_str(raw).expect("valid fixture JSON")
    }

    pub fn endpoints_for(server: &MockServer) -> Endpoints {
        Endpoints {
            auth: format!("{}/oauth2", server.uri()),
            v1: format!("{}/v1", server.uri()),
            v2: format!("{}/v2", server.uri()),
        }
    }

    pub fn test_config() -> Config {
        Config {
            access_token: Some("test-token".to_owned()),
            refresh_token: Some("refresh-1".to_owned()),
            expires_at: Some((Utc::now() + TimeDelta::seconds(3600)).to_rfc3339()),
            session_id: Some("sess".to_owned()),
            user_id: Some(7),
            country_code: "US".to_owned(),
            client_id: Some("cid".to_owned()),
            client_secret: Some("csecret".to_owned()),
            ..Config::default()
        }
    }

    pub fn test_client(server: &MockServer) -> (ApiClient, UnboundedReceiver<TokenUpdate>) {
        let (tx, rx) = unbounded_channel();
        let client = ApiClient::new(&test_config(), endpoints_for(server), tx);
        (client, rx)
    }

    pub async fn recorded(server: &MockServer) -> Vec<wiremock::Request> {
        server
            .received_requests()
            .await
            .expect("wiremock records requests")
    }

    pub async fn requests_to(server: &MockServer, path: &str) -> Vec<wiremock::Request> {
        recorded(server)
            .await
            .into_iter()
            .filter(|request| request.url.path() == path)
            .collect()
    }

    pub fn query_pairs(request: &wiremock::Request) -> Vec<(String, String)> {
        request
            .url
            .query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect()
    }

    pub fn query_values(request: &wiremock::Request, key: &str) -> Vec<String> {
        query_pairs(request)
            .into_iter()
            .filter(|(candidate, _)| candidate == key)
            .map(|(_, value)| value)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::test_support::query_values;
    use crate::config::Config;
    use base64::Engine as _;
    use chrono::{DateTime, TimeDelta, Utc};
    use serde_json::{Value, json};
    use std::collections::HashSet;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
    use wiremock::matchers::{
        basic_auth, bearer_token, body_json, body_string_contains, method, path, query_param,
    };
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    fn endpoints_for(server: &MockServer) -> Endpoints {
        Endpoints {
            auth: format!("{}/oauth2", server.uri()),
            v1: format!("{}/v1", server.uri()),
            v2: format!("{}/v2", server.uri()),
        }
    }

    fn fresh_config(token: &str) -> Config {
        Config {
            access_token: Some(token.to_owned()),
            refresh_token: Some("refresh-1".to_owned()),
            expires_at: Some((Utc::now() + TimeDelta::seconds(3600)).to_rfc3339()),
            session_id: Some("sess-old".to_owned()),
            user_id: Some(7),
            country_code: "AR".to_owned(),
            client_id: Some("cid".to_owned()),
            client_secret: Some("csecret".to_owned()),
            ..Config::default()
        }
    }

    fn client_for(
        cfg: &Config,
        server: &MockServer,
    ) -> (ApiClient, UnboundedReceiver<TokenUpdate>) {
        let (tx, rx) = unbounded_channel();
        let client = ApiClient::new(cfg, endpoints_for(server), tx);
        (client, rx)
    }

    fn basic_header(user: &str, password: &str) -> String {
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"))
        )
    }

    async fn recorded(server: &MockServer) -> Vec<Request> {
        server
            .received_requests()
            .await
            .expect("wiremock records requests")
    }

    async fn requests_to(server: &MockServer, path: &str) -> Vec<Request> {
        recorded(server)
            .await
            .into_iter()
            .filter(|request| request.url.path() == path)
            .collect()
    }

    /// Loopback port that was just released: connections are refused without
    /// leaving the machine.
    fn unreachable_base() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let address = listener.local_addr().expect("local address");
        drop(listener);
        format!("http://{address}")
    }

    #[derive(Clone)]
    struct TestGate {
        inner: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    }

    /// Releases a gate on drop so a panic/timeout before explicit release
    /// still unblocks responders before their MockServer drops.
    struct TestGateRelease(TestGate);

    impl Drop for TestGateRelease {
        fn drop(&mut self) {
            self.0.release();
        }
    }

    impl TestGate {
        fn new() -> Self {
            Self {
                inner: std::sync::Arc::new((
                    std::sync::Mutex::new(false),
                    std::sync::Condvar::new(),
                )),
            }
        }

        fn wait(&self) {
            let (lock, cv) = &*self.inner;
            let mut open = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            while !*open {
                open = cv
                    .wait(open)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        }

        fn release(&self) {
            let (lock, cv) = &*self.inner;
            let mut open = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            *open = true;
            cv.notify_all();
        }
    }

    #[tokio::test]
    async fn sync_session_startup_distinguishes_grant_and_lookup_outcomes() {
        // Cached fresh token + lookup transport failure -> LookupFailed(Transport).
        let lookup_down = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(ResponseTemplate::new(503).set_body_string("down"))
            .mount(&lookup_down)
            .await;
        let cfg = fresh_config("fresh-token");
        let (client, mut rx) = client_for(&cfg, &lookup_down);
        let err = client.sync_session_startup().await.unwrap_err();
        assert!(
            matches!(err, SessionSyncError::LookupFailed(ApiError::Transport(_))),
            "expected LookupFailed(Transport), got {err:?}"
        );
        assert_eq!(client.session_id().as_deref(), Some("sess-old"));
        assert!(rx.try_recv().is_err());
        assert!(
            requests_to(&lookup_down, "/oauth2/token").await.is_empty(),
            "cached token lookup must not trigger a grant"
        );

        // Cached fresh token + lookup 401 -> LookupFailed(Unauthorized), session kept.
        let lookup_rejected = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(
                ResponseTemplate::new(401).set_body_json(json!({"error": "invalid_token"})),
            )
            .mount(&lookup_rejected)
            .await;
        let (client, mut rx) = client_for(&cfg, &lookup_rejected);
        let err = client.sync_session_startup().await.unwrap_err();
        assert!(
            matches!(
                err,
                SessionSyncError::LookupFailed(ApiError::Unauthorized(_))
            ),
            "expected LookupFailed(Unauthorized), got {err:?}"
        );
        assert_eq!(
            client.session_id().as_deref(),
            Some("sess-old"),
            "rejection retains session"
        );
        assert!(rx.try_recv().is_err());
        assert!(
            requests_to(&lookup_rejected, "/oauth2/token")
                .await
                .is_empty()
        );

        // Expired token + grant transport failure -> GrantTransport, no lookup.
        let mut expired_cfg = fresh_config("old-access");
        expired_cfg.expires_at = Some((Utc::now() - TimeDelta::seconds(5)).to_rfc3339());
        let grant_down = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(ResponseTemplate::new(503).set_body_string("down"))
            .mount(&grant_down)
            .await;
        let (client, _rx) = client_for(&expired_cfg, &grant_down);
        let err = client.sync_session_startup().await.unwrap_err();
        assert!(
            matches!(
                err,
                SessionSyncError::GrantTransport(ApiError::Transport(_))
            ),
            "expected GrantTransport, got {err:?}"
        );
        assert!(requests_to(&grant_down, "/v1/sessions").await.is_empty());

        // Expired token + rejected grant -> GrantRejected, no lookup.
        let grant_rejected = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(
                ResponseTemplate::new(400).set_body_json(json!({"error": "invalid_grant"})),
            )
            .mount(&grant_rejected)
            .await;
        let (client, _rx) = client_for(&expired_cfg, &grant_rejected);
        let err = client.sync_session_startup().await.unwrap_err();
        assert!(
            matches!(
                err,
                SessionSyncError::GrantRejected(ApiError::Unauthorized(_))
            ),
            "expected GrantRejected, got {err:?}"
        );
        assert!(
            requests_to(&grant_rejected, "/v1/sessions")
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn sync_session_startup_grant_success_lookup_failure_retries_without_regrant() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "fresh-access",
                "refresh_token": "fresh-refresh",
                "expires_in": 3600,
                "user": {"userId": 99, "countryCode": "UY"}
            })))
            .mount(&server)
            .await;
        let lookup_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let calls = lookup_calls.clone();
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(move |_request: &wiremock::Request| {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    ResponseTemplate::new(503).set_body_string("lookup down")
                } else {
                    ResponseTemplate::new(200).set_body_json(json!({
                        "sessionId": "sess-recovered",
                        "userId": 4242,
                        "countryCode": "AR"
                    }))
                }
            })
            .mount(&server)
            .await;

        let mut cfg = fresh_config("old-access");
        cfg.expires_at = Some((Utc::now() - TimeDelta::seconds(5)).to_rfc3339());
        let (client, mut rx) = client_for(&cfg, &server);

        // First sync: grant succeeds, lookup fails -> LookupFailed(Transport),
        // renewed credentials published with cached metadata.
        let err = client.sync_session_startup().await.unwrap_err();
        assert!(
            matches!(err, SessionSyncError::LookupFailed(ApiError::Transport(_))),
            "expected LookupFailed(Transport), got {err:?}"
        );
        let first_update = rx
            .try_recv()
            .expect("granted credentials must be published");
        assert_eq!(first_update.access_token, "fresh-access");
        assert_eq!(first_update.refresh_token.as_deref(), Some("fresh-refresh"));
        assert_eq!(first_update.session_id.as_deref(), Some("sess-old"));
        assert_eq!(requests_to(&server, "/oauth2/token").await.len(), 1);

        // Second sync: cached fresh token -> retries ONLY the lookup (no regrant).
        assert!(client.sync_session_startup().await.is_ok());
        assert_eq!(client.session_id().as_deref(), Some("sess-recovered"));
        let second_update = rx.try_recv().expect("recovered session metadata published");
        assert_eq!(second_update.access_token, "fresh-access");
        assert_eq!(second_update.session_id.as_deref(), Some("sess-recovered"));
        assert!(
            rx.try_recv().is_err(),
            "exactly one update per sync attempt"
        );
        assert_eq!(
            requests_to(&server, "/oauth2/token").await.len(),
            1,
            "a successful grant must not be repeated to retry the lookup"
        );
        assert_eq!(requests_to(&server, "/v1/sessions").await.len(), 2);
    }

    #[tokio::test]
    async fn sync_session_startup_in_margin_grant_rejection_is_not_a_lookup_rejection() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(ResponseTemplate::new(503).set_body_string("down"))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(
                ResponseTemplate::new(400).set_body_json(json!({"error": "invalid_grant"})),
            )
            .mount(&server)
            .await;

        let cfg = fresh_config("fresh-token");
        let (client, _rx) = client_for(&cfg, &server);
        // Lookup fails while token is still fresh.
        assert!(matches!(
            client.sync_session_startup().await.unwrap_err(),
            SessionSyncError::LookupFailed(ApiError::Transport(_))
        ));
        // Token enters the refresh margin; the next lookup attempt triggers a
        // token grant, whose rejection must be classified as GrantRejected.
        {
            let mut tokens = client.tokens.write().await;
            tokens.expires_at = Some(Utc::now() - TimeDelta::seconds(5));
        }
        let err = client.sync_session_startup().await.unwrap_err();
        assert!(
            matches!(
                err,
                SessionSyncError::GrantRejected(ApiError::Unauthorized(_))
            ),
            "grant rejection must not be misclassified as lookup rejection, got {err:?}"
        );
        assert_eq!(requests_to(&server, "/oauth2/token").await.len(), 1);
        assert_eq!(
            requests_to(&server, "/v1/sessions").await.len(),
            1,
            "rejected grant must not issue another lookup"
        );
    }

    /// Gated `/sessions` responder fixture. `Drop` releases the gate BEFORE
    /// the inner `MockServer` drops, including during unwinding/timeout, so a
    /// still-blocked responder can never deadlock `MockServer::drop`.
    struct GatedSessionsFixture {
        server: MockServer,
        gate: TestGate,
        arrived_rx: Option<std::sync::mpsc::Receiver<()>>,
    }

    impl GatedSessionsFixture {
        async fn start_with_response(response: ResponseTemplate) -> Self {
            let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
            let gate = TestGate::new();
            let handler_gate = gate.clone();
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/v1/sessions"))
                .respond_with(move |_request: &wiremock::Request| {
                    let _ = arrived_tx.send(());
                    handler_gate.wait();
                    response.clone()
                })
                .mount(&server)
                .await;
            Self {
                server,
                gate,
                arrived_rx: Some(arrived_rx),
            }
        }

        async fn start(session_id: &'static str, user_id: u64, country: &'static str) -> Self {
            Self::start_with_response(ResponseTemplate::new(200).set_body_json(json!({
                "sessionId": session_id,
                "userId": user_id,
                "countryCode": country
            })))
            .await
        }

        async fn start_failure() -> Self {
            Self::start_with_response(ResponseTemplate::new(503).set_body_string("lookup down"))
                .await
        }

        async fn start_401() -> Self {
            Self::start_with_response(ResponseTemplate::new(401).set_body_json(json!({
                "error": "invalid_token",
                "error_description": "stale"
            })))
            .await
        }

        fn release(&self) {
            self.gate.release();
        }

        async fn wait_arrived(&mut self) -> Result<(), String> {
            let rx = self
                .arrived_rx
                .take()
                .ok_or_else(|| "lookup arrival was already awaited".to_owned())?;
            tokio::task::spawn_blocking(move || {
                rx.recv_timeout(std::time::Duration::from_secs(5))
                    .map_err(|_| "timed out waiting for lookup request arrival".to_owned())
            })
            .await
            .map_err(|err| format!("lookup arrival wait task failed: {err}"))?
        }
    }

    impl Drop for GatedSessionsFixture {
        fn drop(&mut self) {
            // Runs before the inner MockServer field is dropped.
            self.gate.release();
        }
    }

    async fn start_token_refresh_server() -> MockServer {
        let auth_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "refreshed-access",
                "refresh_token": "refreshed-refresh",
                "expires_in": 3600
            })))
            .mount(&auth_server)
            .await;
        auth_server
    }

    fn expired_refresh_config() -> Config {
        let mut cfg = fresh_config("old-access");
        cfg.expires_at = Some((Utc::now() - TimeDelta::seconds(5)).to_rfc3339());
        cfg
    }

    fn endpoints_with(auth_server: &MockServer, lookup_server: &MockServer) -> Endpoints {
        Endpoints {
            auth: format!("{}/oauth2", auth_server.uri()),
            v1: format!("{}/v1", lookup_server.uri()),
            v2: format!("{}/v2", lookup_server.uri()),
        }
    }

    #[tokio::test]
    async fn renewed_credentials_are_published_before_pending_session_lookup() {
        use std::sync::Arc;

        // Path 1: request refresh (`access_token` -> `refresh_token`).
        {
            let mut lookup = GatedSessionsFixture::start("sess-new", 4242, "UY").await;
            let auth_server = start_token_refresh_server().await;
            let cfg = expired_refresh_config();
            let (tx, mut rx) = unbounded_channel();
            let client = Arc::new(ApiClient::new(
                &cfg,
                endpoints_with(&auth_server, &lookup.server),
                tx,
            ));
            let refresh_client = client.clone();
            let refresh_task = tokio::spawn(async move { refresh_client.access_token().await });
            lookup.wait_arrived().await.expect("lookup request arrived");

            // While /sessions is still blocked, the grant commit must already
            // have published the renewed credential pair.
            let early = rx.try_recv().ok();
            lookup.release();
            let token = refresh_task.await.unwrap().expect("refresh succeeds");
            let follow_up = rx.try_recv().ok();
            assert_eq!(token, "refreshed-access");
            let early = early.expect("grant must publish credentials before the lookup settles");
            assert_eq!(early.access_token, "refreshed-access");
            assert_eq!(early.refresh_token.as_deref(), Some("refreshed-refresh"));
            assert_eq!(
                early.session_id.as_deref(),
                Some("sess-old"),
                "grant publication carries the cached session metadata"
            );
            assert_eq!(early.country_code.as_deref(), Some("AR"));
            let follow_up = follow_up.expect("lookup success publishes a metadata update");
            assert_eq!(follow_up.access_token, "refreshed-access");
            assert_eq!(
                follow_up.refresh_token.as_deref(),
                Some("refreshed-refresh")
            );
            assert_eq!(follow_up.session_id.as_deref(), Some("sess-new"));
            assert_eq!(follow_up.user_id, Some(4242));
            assert_eq!(follow_up.country_code.as_deref(), Some("UY"));
            assert!(
                rx.try_recv().is_err(),
                "credential commit + metadata follow-up are the only updates"
            );
        }

        // Path 2: startup/retry sync grant (`grant_then_sync_lookup`).
        {
            let mut lookup = GatedSessionsFixture::start("sess-startup", 4242, "UY").await;
            let auth_server = start_token_refresh_server().await;
            let cfg = expired_refresh_config();
            let (tx, mut rx) = unbounded_channel();
            let client = Arc::new(ApiClient::new(
                &cfg,
                endpoints_with(&auth_server, &lookup.server),
                tx,
            ));
            let sync_client = client.clone();
            let sync_task = tokio::spawn(async move { sync_client.sync_session_startup().await });
            lookup.wait_arrived().await.expect("lookup request arrived");

            let early = rx.try_recv().ok();
            lookup.release();
            let sync_result = sync_task.await.unwrap();
            let follow_up = rx.try_recv().ok();
            sync_result.expect("startup sync succeeds");
            let early = early.expect("grant must publish credentials before the lookup settles");
            assert_eq!(early.access_token, "refreshed-access");
            assert_eq!(early.refresh_token.as_deref(), Some("refreshed-refresh"));
            assert_eq!(early.session_id.as_deref(), Some("sess-old"));
            let follow_up = follow_up.expect("lookup success publishes a metadata update");
            assert_eq!(follow_up.access_token, "refreshed-access");
            assert_eq!(follow_up.session_id.as_deref(), Some("sess-startup"));
            assert_eq!(follow_up.country_code.as_deref(), Some("UY"));
            assert!(rx.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn concurrent_request_waits_for_pending_lookup_and_uses_updated_metadata() {
        use std::sync::Arc;

        let mut lookup = GatedSessionsFixture::start("sess-new", 4242, "UY").await;
        let auth_server = start_token_refresh_server().await;
        Mock::given(method("GET"))
            .and(path("/v2/tracks/1"))
            .and(bearer_token("refreshed-access"))
            .and(query_param("countryCode", "UY"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": 1,
                "title": "After lookup"
            })))
            .expect(1)
            .mount(&lookup.server)
            .await;

        let cfg = expired_refresh_config();
        let (tx, _rx) = unbounded_channel();
        let client = Arc::new(ApiClient::new(
            &cfg,
            endpoints_with(&auth_server, &lookup.server),
            tx,
        ));
        let refresh_client = client.clone();
        let refresh_task = tokio::spawn(async move { refresh_client.access_token().await });
        lookup.wait_arrived().await.expect("lookup request arrived");

        // A concurrent request starts while the refreshed token's /sessions
        // lookup is still pending; it must wait instead of reusing the new
        // token with the previous country/session metadata.
        let request_client = client.clone();
        let mut request_task =
            tokio::spawn(
                async move { request_client.get_openapi::<Value>("/tracks/1", &[]).await },
            );
        let early_completion =
            tokio::time::timeout(std::time::Duration::from_millis(120), &mut request_task)
                .await
                .ok();
        let completed_early = early_completion.is_some();
        lookup.release();
        let refreshed = refresh_task.await.unwrap();
        let request_result = match early_completion {
            Some(joined) => joined.unwrap(),
            None => request_task.await.unwrap(),
        };
        refreshed.expect("refresh succeeds");
        assert!(
            !completed_early,
            "concurrent request must wait for the pending session lookup"
        );
        let value = request_result.expect("request uses refreshed token + updated metadata");
        assert_eq!(value["title"], "After lookup");
        assert_eq!(client.session_id().as_deref(), Some("sess-new"));
    }

    #[tokio::test]
    async fn concurrent_request_proceeds_with_best_effort_metadata_when_lookup_fails() {
        use std::sync::Arc;

        let mut lookup = GatedSessionsFixture::start_failure().await;
        let auth_server = start_token_refresh_server().await;
        Mock::given(method("GET"))
            .and(path("/v2/tracks/2"))
            .and(bearer_token("refreshed-access"))
            .and(query_param("countryCode", "AR"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": 2,
                "title": "Best effort"
            })))
            .expect(1)
            .mount(&lookup.server)
            .await;

        let cfg = expired_refresh_config();
        let (tx, mut rx) = unbounded_channel();
        let client = Arc::new(ApiClient::new(
            &cfg,
            endpoints_with(&auth_server, &lookup.server),
            tx,
        ));
        let refresh_client = client.clone();
        let refresh_task = tokio::spawn(async move { refresh_client.access_token().await });
        lookup.wait_arrived().await.expect("lookup request arrived");

        let request_client = client.clone();
        let mut request_task =
            tokio::spawn(
                async move { request_client.get_openapi::<Value>("/tracks/2", &[]).await },
            );
        let early_completion =
            tokio::time::timeout(std::time::Duration::from_millis(120), &mut request_task)
                .await
                .ok();
        let completed_early = early_completion.is_some();
        lookup.release();
        let refreshed = refresh_task.await.unwrap();
        let request_result = match early_completion {
            Some(joined) => joined.unwrap(),
            None => request_task.await.unwrap(),
        };
        refreshed.expect("refresh succeeds even when lookup fails");
        assert!(
            !completed_early,
            "concurrent request waits for the lookup outcome before using the new token"
        );
        let value = request_result.expect("lookup failure keeps best-effort old metadata");
        assert_eq!(value["title"], "Best effort");
        assert_eq!(client.session_id().as_deref(), Some("sess-old"));
        let only_update = rx
            .try_recv()
            .expect("grant commit publishes credentials even though lookup failed");
        assert_eq!(only_update.access_token, "refreshed-access");
        assert!(
            rx.try_recv().is_err(),
            "failed lookup must not publish a metadata follow-up"
        );
    }

    #[tokio::test]
    async fn late_session_lookup_with_stale_token_is_discarded() {
        use std::sync::Arc;

        let mut lookup = GatedSessionsFixture::start("sess-stale-A", 1, "AR").await;

        let auth_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "token-b",
                "refresh_token": "refresh-b",
                "expires_in": 3600
            })))
            .mount(&auth_server)
            .await;

        let endpoints = endpoints_with(&auth_server, &lookup.server);
        let cfg = fresh_config("token-a");
        let (tx, mut rx) = unbounded_channel();
        let client = Arc::new(ApiClient::new(&cfg, endpoints, tx));

        let lookup_client = client.clone();
        let lookup_task = tokio::spawn(async move { lookup_client.sync_session_startup().await });

        // Wait until the lookup for token A is in flight.
        lookup.wait_arrived().await.expect("lookup request arrived");

        // A token refresh installs token B while A's lookup is still pending.
        {
            let mut tokens = client.tokens.write().await;
            tokens.expires_at = Some(Utc::now() - TimeDelta::seconds(5));
        }
        let grant = client.grant_access_token(None).await;
        // Always release the handler gate before asserting so a failed grant
        // cannot make MockServer::drop hang on the blocked responder.
        lookup.release();
        let (token_b, refreshed) = grant.unwrap();
        assert!(refreshed);
        assert_eq!(token_b, "token-b");

        assert!(
            matches!(
                lookup_task.await.unwrap(),
                Err(SessionSyncError::Superseded)
            ),
            "stale lookup must return the distinct Superseded outcome"
        );

        // A's metadata must not be committed/published against token B; only
        // the grant commit update carries token B with the cached metadata.
        assert_eq!(client.session_id().as_deref(), Some("sess-old"));
        assert_eq!(client.country_code(), "AR");
        let only_update = rx
            .try_recv()
            .expect("grant commit publishes token B with cached metadata");
        assert_eq!(only_update.access_token, "token-b");
        assert_eq!(only_update.session_id.as_deref(), Some("sess-old"));
        assert!(
            rx.try_recv().is_err(),
            "stale lookup must not publish a token update"
        );
        assert_eq!(
            client.tokens.read().await.access_token.as_deref(),
            Some("token-b")
        );
    }

    #[tokio::test]
    async fn refresh_session_best_effort_maps_superseded_lookup_to_transport() {
        use std::sync::Arc;

        let mut lookup = GatedSessionsFixture::start("sess-stale-A", 1, "AR").await;
        let auth_server = start_token_refresh_server().await;
        let cfg = fresh_config("token-a");
        let (tx, _rx) = unbounded_channel();
        let client = Arc::new(ApiClient::new(
            &cfg,
            endpoints_with(&auth_server, &lookup.server),
            tx,
        ));
        let refresh_client = client.clone();
        let lookup_task =
            tokio::spawn(async move { refresh_client.refresh_session_best_effort().await });
        lookup.wait_arrived().await.expect("lookup request arrived");
        {
            let mut tokens = client.tokens.write().await;
            tokens.expires_at = Some(Utc::now() - TimeDelta::seconds(5));
        }
        let grant = client.grant_access_token(None).await;
        lookup.release();
        assert!(grant.is_ok());
        let outcome = lookup_task.await.unwrap();
        assert!(
            matches!(outcome, Err(ApiError::Transport(_))),
            "superseded lookup must map to a retryable Transport on the best-effort wrapper, got {outcome:?}"
        );
        assert_eq!(client.session_id().as_deref(), Some("sess-old"));
    }

    #[tokio::test]
    async fn fresh_token_is_used_without_refresh() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/tracks/1"))
            .and(bearer_token("fresh-token"))
            .and(query_param("countryCode", "AR"))
            .and(query_param("limit", "5"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"id": 1, "title": "Uno"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let cfg = fresh_config("fresh-token");
        let (client, mut rx) = client_for(&cfg, &server);

        let value: Value = client
            .get_openapi("/tracks/1", &[("limit", "5".to_owned())])
            .await
            .expect("fresh token request should succeed");
        assert_eq!(value["title"], "Uno");

        let all = recorded(&server).await;
        assert_eq!(all.len(), 1);
        assert_eq!(
            all[0].url.query(),
            Some("countryCode=AR&limit=5"),
            "countryCode goes first, then caller params"
        );
        assert!(
            requests_to(&server, "/oauth2/token").await.is_empty(),
            "no refresh call for a fresh token"
        );
        assert!(rx.try_recv().is_err(), "no token update expected");
    }

    #[tokio::test]
    async fn expiring_token_is_refreshed_proactively_and_emits_token_update() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .and(basic_auth("cid", "csecret"))
            .and(body_string_contains("grant_type=refresh_token"))
            .and(body_string_contains("refresh_token=refresh-1"))
            .and(body_string_contains("client_id=cid"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "new-access",
                "refresh_token": "new-refresh",
                "expires_in": 3600,
                "user": {"userId": 99, "countryCode": "UY"}
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(ResponseTemplate::new(503).set_body_string("down"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/tracks/42"))
            .and(bearer_token("new-access"))
            .and(query_param("countryCode", "UY"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"id": 42, "title": "Nuevo"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let mut cfg = fresh_config("old-access");
        cfg.expires_at = Some((Utc::now() + TimeDelta::seconds(10)).to_rfc3339());
        let (client, mut rx) = client_for(&cfg, &server);

        let before = Utc::now();
        let token = client
            .access_token()
            .await
            .expect("proactive refresh should succeed");
        assert_eq!(token, "new-access");

        let update = rx.try_recv().expect("one token update emitted");
        assert_eq!(update.access_token, "new-access");
        assert_eq!(update.refresh_token.as_deref(), Some("new-refresh"));
        let expiry = DateTime::parse_from_rfc3339(&update.expires_at)
            .expect("rfc3339 expiry")
            .with_timezone(&Utc);
        let expected = before + TimeDelta::seconds(3600);
        assert!(
            (expiry - expected).num_seconds().abs() <= 30,
            "expiry {expiry} should be near now + expires_in ({expected})"
        );
        assert_eq!(
            update.session_id.as_deref(),
            Some("sess-old"),
            "old session kept when /sessions returns 503"
        );
        assert_eq!(update.user_id, Some(99));
        assert_eq!(update.country_code.as_deref(), Some("UY"));
        assert!(rx.try_recv().is_err(), "exactly one token update");

        let value: Value = client
            .get_openapi("/tracks/42", &[])
            .await
            .expect("request should use the refreshed token");
        assert_eq!(value["title"], "Nuevo");

        let token_requests = requests_to(&server, "/oauth2/token").await;
        assert_eq!(token_requests.len(), 1);
        let request = &token_requests[0];
        assert_eq!(
            request
                .headers
                .get("authorization")
                .expect("authorization header")
                .to_str()
                .unwrap(),
            basic_header("cid", "csecret")
        );
        let body = String::from_utf8_lossy(&request.body);
        assert!(body.contains("grant_type=refresh_token"), "{body}");
        assert!(body.contains("refresh_token=refresh-1"), "{body}");
        assert!(!body.contains("csecret"), "secret only in Basic auth");
    }

    #[tokio::test]
    async fn refresh_transport_failure_is_not_a_rejection() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(ResponseTemplate::new(503).set_body_string("upstream down"))
            .mount(&server)
            .await;
        let mut cfg = fresh_config("old-access");
        cfg.expires_at = Some((Utc::now() - TimeDelta::seconds(5)).to_rfc3339());
        let (client, mut rx) = client_for(&cfg, &server);

        let err = client
            .access_token()
            .await
            .expect_err("503 must not produce a token");
        assert!(
            matches!(&err, ApiError::Transport(_)),
            "503 must be Transport, got {err:?}"
        );
        assert!(rx.try_recv().is_err(), "failed refresh emits nothing");

        // 429 is a transport-class failure too.
        let throttled = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(ResponseTemplate::new(429).set_body_string("slow down"))
            .mount(&throttled)
            .await;
        let (client, _rx) = client_for(&cfg, &throttled);
        let err = client
            .access_token()
            .await
            .expect_err("429 must not produce a token");
        assert!(
            matches!(&err, ApiError::Transport(_)),
            "429 must be Transport, got {err:?}"
        );

        // Unreachable server: send failure is Transport.
        let base = unreachable_base();
        let endpoints = Endpoints {
            auth: format!("{base}/oauth2"),
            v1: format!("{base}/v1"),
            v2: format!("{base}/v2"),
        };
        let (tx, _rx) = unbounded_channel();
        let client = ApiClient::new(&cfg, endpoints, tx);
        let err = client
            .access_token()
            .await
            .expect_err("closed port must not produce a token");
        assert!(
            matches!(&err, ApiError::Transport(_)),
            "send failure must be Transport, got {err:?}"
        );
    }

    #[tokio::test]
    async fn refresh_rejection_maps_to_unauthorized() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": "invalid_grant",
                "error_description": "Refresh token is invalid"
            })))
            .mount(&server)
            .await;
        let mut cfg = fresh_config("old-access");
        cfg.expires_at = Some((Utc::now() - TimeDelta::seconds(5)).to_rfc3339());
        let (client, _rx) = client_for(&cfg, &server);

        let err = client
            .access_token()
            .await
            .expect_err("rejected refresh must fail");
        match &err {
            ApiError::Unauthorized(message) => {
                assert!(message.contains("invalid_grant"), "{message}");
            }
            other => panic!("expected Unauthorized, got {other:?}"),
        }

        // No stored refresh token: Unauthorized without any network call.
        let quiet = MockServer::start().await;
        let mut cfg = fresh_config("old-access");
        cfg.expires_at = Some((Utc::now() - TimeDelta::seconds(5)).to_rfc3339());
        cfg.refresh_token = None;
        let (client, _rx) = client_for(&cfg, &quiet);
        let err = client
            .access_token()
            .await
            .expect_err("missing refresh token must fail");
        match err {
            ApiError::Unauthorized(message) => {
                assert!(message.contains("no refresh token"), "{message}")
            }
            other => panic!("expected Unauthorized, got {other:?}"),
        }
        assert!(
            recorded(&quiet).await.is_empty(),
            "no refresh request without a refresh token"
        );
    }

    #[tokio::test]
    async fn unauthorized_response_triggers_single_refresh_and_retry() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/tracks/7"))
            .and(bearer_token("stale-access"))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_json(json!({"errors": [{"detail": "Token expired"}]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .and(basic_auth("cid", "csecret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "retry-access",
                "refresh_token": "retry-refresh",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sessionId": "sess-retry",
                "userId": 7,
                "countryCode": "AR"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/tracks/7"))
            .and(bearer_token("retry-access"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"id": 7, "title": "Reintento"})),
            )
            .expect(2)
            .mount(&server)
            .await;

        // Token is not near expiry: the 401 itself forces the refresh.
        let cfg = fresh_config("stale-access");
        let (client, mut rx) = client_for(&cfg, &server);

        let value: Value = client
            .get_openapi("/tracks/7", &[])
            .await
            .expect("retry after refresh should succeed");
        assert_eq!(value["title"], "Reintento");

        assert_eq!(
            requests_to(&server, "/oauth2/token").await.len(),
            1,
            "exactly one refresh"
        );
        assert_eq!(
            requests_to(&server, "/v2/tracks/7").await.len(),
            2,
            "original call + one retry"
        );

        let grant_update = rx
            .try_recv()
            .expect("grant commit publishes the refreshed credentials");
        assert_eq!(grant_update.access_token, "retry-access");
        assert_eq!(grant_update.refresh_token.as_deref(), Some("retry-refresh"));
        assert_eq!(grant_update.session_id.as_deref(), Some("sess-old"));
        assert_eq!(grant_update.user_id, Some(7));
        assert_eq!(grant_update.country_code.as_deref(), Some("AR"));
        let metadata_update = rx
            .try_recv()
            .expect("successful /sessions publishes a follow-up metadata update");
        assert_eq!(metadata_update.access_token, "retry-access");
        assert_eq!(
            metadata_update.refresh_token.as_deref(),
            Some("retry-refresh")
        );
        assert_eq!(metadata_update.session_id.as_deref(), Some("sess-retry"));
        assert_eq!(metadata_update.user_id, Some(7));
        assert_eq!(metadata_update.country_code.as_deref(), Some("AR"));
        assert!(rx.try_recv().is_err(), "exactly two token updates");

        // The next call reuses the refreshed token with no extra refresh.
        let _: Value = client
            .get_openapi("/tracks/7", &[])
            .await
            .expect("second call with refreshed token");
        assert_eq!(requests_to(&server, "/oauth2/token").await.len(), 1);
    }

    #[tokio::test]
    async fn retry_still_unauthorized_maps_to_unauthorized() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/tracks/7"))
            .and(bearer_token("stale-access"))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_json(json!({"errors": [{"detail": "Expired"}]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "still-bad",
                "refresh_token": "refresh-2",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_json(json!({"errors": [{"detail": "no session"}]})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/tracks/7"))
            .and(bearer_token("still-bad"))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_json(json!({"errors": [{"detail": "Still rejected"}]})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let cfg = fresh_config("stale-access");
        let (client, _rx) = client_for(&cfg, &server);
        let err = client
            .get_openapi::<Value>("/tracks/7", &[])
            .await
            .expect_err("a second 401 must fail");

        match err {
            ApiError::Unauthorized(message) => {
                assert!(message.contains("Still rejected"), "{message}")
            }
            other => panic!("expected Unauthorized, got {other:?}"),
        }
        assert_eq!(
            requests_to(&server, "/oauth2/token").await.len(),
            1,
            "only one forced refresh"
        );
        assert_eq!(requests_to(&server, "/v2/tracks/7").await.len(), 2);
    }

    #[tokio::test]
    async fn refresh_session_best_effort_updates_session_id_and_keeps_old_on_transport_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .and(bearer_token("fresh-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sessionId": "sess-new",
                "userId": 4242,
                "countryCode": "UY"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let cfg = fresh_config("fresh-token");
        let expected_expiry = cfg.expires_at.clone().unwrap();
        let (client, mut rx) = client_for(&cfg, &server);
        assert_eq!(client.session_id().as_deref(), Some("sess-old"));
        assert_eq!(client.country_code(), "AR");

        assert!(matches!(client.refresh_session_best_effort().await, Ok(())));

        assert_eq!(client.session_id().as_deref(), Some("sess-new"));
        assert_eq!(client.country_code(), "UY");
        let update = rx.try_recv().expect("session refresh emits a token update");
        assert_eq!(update.access_token, "fresh-token");
        assert_eq!(update.refresh_token.as_deref(), Some("refresh-1"));
        assert_eq!(update.expires_at, expected_expiry);
        assert_eq!(update.session_id.as_deref(), Some("sess-new"));
        assert_eq!(update.user_id, Some(4242));
        assert_eq!(update.country_code.as_deref(), Some("UY"));
        assert!(requests_to(&server, "/oauth2/token").await.is_empty());

        // Transport error: old session stays and nothing is emitted.
        let failing = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(ResponseTemplate::new(503).set_body_string("down"))
            .mount(&failing)
            .await;
        let (client, mut rx) = client_for(&cfg, &failing);
        let outcome = client.refresh_session_best_effort().await;
        assert!(
            matches!(outcome, Err(ApiError::Transport(_))),
            "503 on /sessions must surface as Transport, got {outcome:?}"
        );
        assert_eq!(client.session_id().as_deref(), Some("sess-old"));
        assert_eq!(client.country_code(), "AR");
        assert!(
            rx.try_recv().is_err(),
            "transport error must not emit a token update"
        );

        // Authorization rejection: old session stays, outcome is Unauthorized.
        let rejected = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(
                ResponseTemplate::new(401).set_body_json(json!({"error": "invalid_token"})),
            )
            .mount(&rejected)
            .await;
        let (client, mut rx) = client_for(&cfg, &rejected);
        let outcome = client.refresh_session_best_effort().await;
        assert!(
            matches!(outcome, Err(ApiError::Unauthorized(_))),
            "401 on /sessions must surface as Unauthorized, got {outcome:?}"
        );
        assert_eq!(client.session_id().as_deref(), Some("sess-old"));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn forbidden_passes_through_as_api_error_and_errors_use_tidal_detail() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/tracks/9"))
            .respond_with(
                ResponseTemplate::new(403)
                    .set_body_json(json!({"errors": [{"detail": "Not entitled to this track"}]})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/tracks/10"))
            .respond_with(ResponseTemplate::new(429).set_body_string("slow down"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/tracks/11"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": "not_found",
                "error_description": "Track missing"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/tracks/12"))
            .respond_with(ResponseTemplate::new(500).set_body_string("x".repeat(300)))
            .mount(&server)
            .await;

        let cfg = fresh_config("fresh-token");
        let (client, _rx) = client_for(&cfg, &server);

        match client.get_openapi::<Value>("/tracks/9", &[]).await {
            Err(ApiError::Api {
                status: 403,
                message,
            }) => {
                assert!(message.contains("Not entitled"), "{message}")
            }
            other => panic!("403 must pass through as Api, got {other:?}"),
        }
        match client.get_openapi::<Value>("/tracks/10", &[]).await {
            Err(ApiError::Api {
                status: 429,
                message,
            }) => {
                assert!(message.contains("slow down"), "{message}")
            }
            other => panic!("429 on normal request must be Api, got {other:?}"),
        }
        match client.get_openapi::<Value>("/tracks/11", &[]).await {
            Err(ApiError::Api {
                status: 404,
                message,
            }) => {
                assert!(message.contains("Track missing"), "{message}")
            }
            other => panic!("404 must be Api, got {other:?}"),
        }
        match client.get_openapi::<Value>("/tracks/12", &[]).await {
            Err(ApiError::Api {
                status: 500,
                message,
            }) => {
                assert_eq!(message.chars().count(), 200, "snippet capped at 200 chars");
            }
            other => panic!("500 must be Api, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn post_delete_and_send_openapi_json_send_body_and_country_code() {
        let server = MockServer::start().await;
        let body = json!({"data": [{"id": "item-1"}]});

        // POST via send_openapi_json: JSON body + countryCode, parsed response.
        Mock::given(method("POST"))
            .and(path("/v2/userCollections/send"))
            .and(bearer_token("fresh-token"))
            .and(query_param("countryCode", "AR"))
            .and(body_json(body.clone()))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"ok": true})))
            .expect(1)
            .mount(&server)
            .await;
        // POST via post_openapi_json: () on 2xx even with a JSON body.
        Mock::given(method("POST"))
            .and(path("/v2/userCollections/post"))
            .and(bearer_token("fresh-token"))
            .and(query_param("countryCode", "AR"))
            .and(body_json(body.clone()))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"added": "item-1"})))
            .expect(1)
            .mount(&server)
            .await;
        // DELETE via delete_openapi_json: JSON body allowed, empty 204.
        Mock::given(method("DELETE"))
            .and(path("/v2/userCollections/delete"))
            .and(bearer_token("fresh-token"))
            .and(query_param("countryCode", "AR"))
            .and(body_json(body.clone()))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        // DELETE via send_openapi_json: empty 2xx body parses as Null.
        Mock::given(method("DELETE"))
            .and(path("/v2/userCollections/send"))
            .and(bearer_token("fresh-token"))
            .and(query_param("countryCode", "AR"))
            .and(body_json(body.clone()))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let cfg = fresh_config("fresh-token");
        let (client, _rx) = client_for(&cfg, &server);

        let sent = client
            .send_openapi_json(Method::POST, "/userCollections/send", Some(&body))
            .await
            .expect("POST via send_openapi_json should succeed");
        assert_eq!(sent, json!({"ok": true}));

        client
            .post_openapi_json("/userCollections/post", &body)
            .await
            .expect("post_openapi_json should succeed");

        client
            .delete_openapi_json("/userCollections/delete", &body)
            .await
            .expect("delete_openapi_json with body should succeed");

        let deleted = client
            .send_openapi_json(Method::DELETE, "/userCollections/send", Some(&body))
            .await
            .expect("empty 2xx DELETE body parses as Null");
        assert_eq!(deleted, Value::Null);

        let all = recorded(&server).await;
        assert_eq!(all.len(), 4);
        assert!(
            all.iter()
                .all(|request| request.url.query() == Some("countryCode=AR")),
            "every openapi write carries only countryCode in the query"
        );
    }

    #[tokio::test]
    async fn get_v1_sends_given_params_without_country_code() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/tracks/5"))
            .and(bearer_token("fresh-token"))
            .and(query_param("quality", "LOSSLESS"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 5})))
            .expect(1)
            .mount(&server)
            .await;

        let cfg = fresh_config("fresh-token");
        let (client, _rx) = client_for(&cfg, &server);
        let value: Value = client
            .get_v1("/tracks/5", &[("quality", "LOSSLESS".to_owned())])
            .await
            .expect("v1 GET should succeed");
        assert_eq!(value["id"], 5);

        let all = recorded(&server).await;
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].url.query(), Some("quality=LOSSLESS"));
    }

    #[test]
    fn endpoints_default_match_tidal_bases() {
        let endpoints = Endpoints::default();
        assert_eq!(endpoints.auth, crate::auth::AUTH_BASE);
        assert_eq!(endpoints.v1, crate::auth::API_V1_BASE);
        assert_eq!(endpoints.v2, OPENAPI_BASE_V2);
        assert_eq!(OPENAPI_BASE_V2, "https://openapi.tidal.com/v2");
        assert_eq!(
            crate::auth::AUTH_BASE,
            "https://auth.tidal.com/v1/oauth2",
            "auth base carries the /v1 segment used by the oauth endpoints"
        );
    }

    #[test]
    fn models_helpers_format_artists_duration_badge_and_share_url() {
        let track: Track = serde_json::from_value(json!({
            "id": 123,
            "title": "Song",
            "duration": 245,
            "artists": [{"id": 77, "name": "A"}, {"name": "B"}],
            "album": {
                "id": 55,
                "title": "Album",
                "artist": {"id": 99, "name": "Album Artist"},
                "cover": "abc-def",
                "mediaMetadata": {"tags": ["LOSSLESS"]}
            },
            "mediaMetadata": {"tags": ["HIRES_LOSSLESS", "LOSSLESS"]},
            "added_at": "2026-01-01",
            "playlist_item_id": "item-9",
            "track_number": 3,
            "disc_number": 1
        }))
        .expect("track parses");

        assert_eq!(track.id, 123);
        assert_eq!(track.artist_name(), "A");
        assert_eq!(track.artist_names(), "A, B");
        assert_eq!(track.artists[0].id, Some(77));
        assert_eq!(track.artists[0].artist_id(), Some(77));
        assert_eq!(track.artists[1].id, None, "older payloads omit the id");
        assert_eq!(
            track
                .album
                .as_ref()
                .and_then(|album| album.artist.as_ref())
                .and_then(|artist| artist.id),
            Some(99)
        );
        assert_eq!(track.album_title(), "Album");
        assert_eq!(track.album_id(), Some(55));
        assert_eq!(track.cover(), Some("abc-def"));
        assert_eq!(track.duration_display(), "4:05");
        assert_eq!(track.quality_badge(), Some("MAX"));
        assert_eq!(track.share_url(), "https://tidal.com/browse/track/123");
        assert_eq!(track.track_number, Some(3));
        assert_eq!(track.disc_number, Some(1));
        assert_eq!(track.playlist_item_id.as_deref(), Some("item-9"));

        // Single artist field, no artists list, no album metadata.
        let single: Track = serde_json::from_value(json!({
            "id": 1,
            "title": "Solo",
            "duration": 5,
            "artist": {"name": "Solo Artist"}
        }))
        .expect("single-artist track parses");
        assert_eq!(single.artist_name(), "Solo Artist");
        assert_eq!(single.artist_names(), "Solo Artist");
        assert_eq!(single.album_title(), "");
        assert_eq!(single.album_id(), None);
        assert_eq!(single.cover(), None);
        assert_eq!(single.duration_display(), "0:05");
        assert_eq!(single.quality_badge(), None);
        assert_eq!(single.share_url(), "https://tidal.com/browse/track/1");

        // Defaults tolerate an empty object; lossless-only -> HI-FI.
        let empty: Track = serde_json::from_value(json!({})).expect("empty track parses");
        assert_eq!(empty.id, 0);
        assert_eq!(empty.artist_name(), "");
        assert_eq!(empty.artist_names(), "");
        assert_eq!(empty.album_title(), "");
        assert_eq!(empty.album_id(), None);
        assert_eq!(empty.cover(), None);
        assert_eq!(empty.duration_display(), "0:00");
        assert_eq!(empty.quality_badge(), None);
        assert_eq!(empty.share_url(), "https://tidal.com/browse/track/0");

        let lossless: Track = serde_json::from_value(json!({
            "id": 2,
            "duration": 600,
            "mediaMetadata": {"tags": ["LOSSLESS"]}
        }))
        .unwrap();
        assert_eq!(lossless.quality_badge(), Some("HI-FI"));
        assert_eq!(lossless.duration_display(), "10:00");

        let album: Album = serde_json::from_value(json!({
            "id": 55,
            "title": "Album",
            "numberOfTracks": 10,
            "releaseDate": "2020-01-02",
            "cover": "abc-def",
            "artist": {"name": "Artist"},
            "mediaMetadata": {"tags": ["HIRES_LOSSLESS"]},
            "added_at": "2026-01-01",
            "album_type": "ALBUM"
        }))
        .expect("album parses");
        assert_eq!(album.id, 55);
        assert_eq!(album.title, "Album");
        assert_eq!(album.number_of_tracks, Some(10));
        assert_eq!(album.release_date.as_deref(), Some("2020-01-02"));
        assert_eq!(album.added_at.as_deref(), Some("2026-01-01"));
        assert_eq!(album.album_type.as_deref(), Some("ALBUM"));
        assert_eq!(album.artist_name(), "Artist");
        assert_eq!(album.quality_badge(), Some("MAX"));
        assert_eq!(album.share_url(), "https://tidal.com/browse/album/55");

        let plain = Album::default();
        assert_eq!(plain.artist_name(), "");
        assert_eq!(plain.quality_badge(), None);
        assert_eq!(plain.share_url(), "https://tidal.com/browse/album/0");

        let hi_fi_album: Album = serde_json::from_value(json!({
            "id": 1, "title": "X", "mediaMetadata": {"tags": ["LOSSLESS"]}
        }))
        .unwrap();
        assert_eq!(hi_fi_album.quality_badge(), Some("HI-FI"));
    }

    #[test]
    fn playlist_kind_and_stream_codec_helpers() {
        let owned: HashSet<String> = ["mine".to_owned()].into_iter().collect();
        let playlist = |uuid: &str, ty: Option<&str>| Playlist {
            uuid: uuid.to_owned(),
            title: String::new(),
            number_of_tracks: None,
            description: None,
            cover: None,
            added_at: None,
            playlist_type: ty.map(str::to_owned),
        };
        let cases = [
            (playlist("mine", Some("USER")), PlaylistKind::Yours),
            (playlist("mine", None), PlaylistKind::Yours),
            (playlist("other", Some("EDITORIAL")), PlaylistKind::Tidal),
            (playlist("other", Some("TIDAL")), PlaylistKind::Tidal),
            (playlist("other", Some("USER")), PlaylistKind::User),
            (playlist("other", Some("MIX")), PlaylistKind::Mix),
            (playlist("other", Some("ARTIST")), PlaylistKind::Other),
            (playlist("other", None), PlaylistKind::Other),
        ];
        for (playlist, want) in cases {
            assert_eq!(
                playlist.kind(&owned),
                want,
                "{} / {:?}",
                playlist.uuid,
                playlist.playlist_type
            );
        }

        let parsed: Playlist = serde_json::from_value(json!({
            "uuid": "u-1",
            "title": "Mix",
            "numberOfTracks": 12,
            "playlistType": "MIX",
            "cover": "c-d",
            "description": "desc"
        }))
        .expect("playlist parses");
        assert_eq!(parsed.number_of_tracks, Some(12));
        assert_eq!(parsed.playlist_type.as_deref(), Some("MIX"));
        assert_eq!(parsed.kind(&owned), PlaylistKind::Mix);

        assert_eq!(StreamCodec::Flac.ext(), "flac");
        assert_eq!(StreamCodec::Aac.ext(), "m4a");
        assert_eq!(
            serde_json::to_string(&StreamCodec::Flac).unwrap(),
            "\"flac\""
        );
        assert_eq!(serde_json::to_string(&StreamCodec::Aac).unwrap(), "\"aac\"");
        assert_eq!(
            serde_json::from_str::<StreamCodec>("\"aac\"").unwrap(),
            StreamCodec::Aac
        );
        assert_eq!(
            serde_json::to_string(&StreamTier::Lossless).unwrap(),
            "\"lossless\""
        );
        assert_eq!(
            serde_json::to_string(&StreamTier::High).unwrap(),
            "\"high\""
        );
        assert_eq!(
            serde_json::from_str::<StreamTier>("\"high\"").unwrap(),
            StreamTier::High
        );

        assert_eq!(
            quality_badge_for_tags(&["HIRES_LOSSLESS".to_owned(), "LOSSLESS".to_owned()]),
            Some("MAX")
        );
        assert_eq!(
            quality_badge_for_tags(&["LOSSLESS".to_owned()]),
            Some("HI-FI")
        );
        assert_eq!(quality_badge_for_tags(&["DOLBY_ATMOS".to_owned()]), None);
        assert_eq!(quality_badge_for_tags(&[]), None);

        let lyrics: LyricsResponse =
            serde_json::from_value(json!({"lyrics": "la la"})).expect("lyrics parse");
        assert_eq!(lyrics.lyrics.as_deref(), Some("la la"));
        assert!(lyrics.subtitles.is_none());
    }

    #[test]
    fn cover_art_url_handles_dashed_ids_and_full_urls() {
        assert_eq!(
            cover_art_url("33fd4c9b-5673-4c1e-bbd4-5346d397b8e0", 320),
            "https://resources.tidal.com/images/33fd4c9b/5673/4c1e/bbd4/5346d397b8e0/320x320.jpg"
        );
        assert_eq!(
            cover_art_url("abc-def", 640),
            "https://resources.tidal.com/images/abc/def/640x640.jpg"
        );
        let full =
            "https://resources.tidal.com/images/33fd4c9b/5673/4c1e/bbd4/5346d397b8e0/320x320.jpg";
        assert_eq!(cover_art_url(full, 320), full);
        let plain_http = "http://example.com/custom-cover.png";
        assert_eq!(cover_art_url(plain_http, 640), plain_http);
    }

    #[tokio::test]
    async fn continuation_links_must_stay_on_configured_origin() {
        let server = MockServer::start().await;
        let foreign = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
            .mount(&foreign)
            .await;

        let cfg = fresh_config("fresh-token");
        let (client, _rx) = client_for(&cfg, &server);

        // (a) An absolute link on another origin is rejected before any bearer token is sent.
        let off_origin = format!(
            "{}/v2/searchResults/abc/relationships/albums?countryCode=AR&page%5Bcursor%5D=x",
            foreign.uri()
        );
        let err = client
            .search_albums("q", Some(&off_origin))
            .await
            .expect_err("off-origin continuation must be rejected");
        assert!(
            matches!(&err, ApiError::Api { status: 400, message } if message.contains("origin")),
            "unexpected error: {err:?}"
        );
        assert!(
            foreign
                .received_requests()
                .await
                .unwrap_or_default()
                .is_empty(),
            "foreign origin must never receive the authenticated request"
        );
        assert!(
            recorded(&server).await.is_empty(),
            "a rejected continuation must not trigger auth or API requests"
        );

        // (b) An HTTPS base with a plain-HTTP continuation on the same host:port is a
        // downgrade and must be rejected before sending the token.
        let foreign_port = foreign.uri().rsplit(':').next().expect("port").to_owned();
        let https_endpoints = Endpoints {
            auth: format!("https://127.0.0.1:{foreign_port}/oauth2"),
            v1: format!("https://127.0.0.1:{foreign_port}/v1"),
            v2: format!("https://127.0.0.1:{foreign_port}/v2"),
        };
        let (tx, _rx2) = unbounded_channel();
        let https_client = ApiClient::new(&cfg, https_endpoints, tx);
        let downgrade = format!("http://127.0.0.1:{foreign_port}/v2/steal");
        let err = https_client
            .search_albums("q", Some(&downgrade))
            .await
            .expect_err("scheme downgrade must be rejected");
        assert!(
            matches!(&err, ApiError::Api { status: 400, message } if message.contains("origin")),
            "unexpected error: {err:?}"
        );
        assert!(
            foreign
                .received_requests()
                .await
                .unwrap_or_default()
                .is_empty(),
            "downgraded continuation must never be sent"
        );

        // (c) A same-origin absolute link is still followed and gets the missing
        // include/countryCode params appended.
        Mock::given(method("GET"))
            .and(path("/v2/searchResults/2Lem3lJg/relationships/albums"))
            .and(bearer_token("fresh-token"))
            .and(query_param("countryCode", "AR"))
            .and(query_param("page[cursor]", "c1"))
            .and(query_param("include", "albums.artists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"id": "60258234", "type": "albums"}],
                "included": [{"id": "60258234", "type": "albums", "attributes": {"title": "Discovery"}}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let same_origin = format!(
            "{}/v2/searchResults/2Lem3lJg/relationships/albums?countryCode=AR&page%5Bcursor%5D=c1",
            server.uri()
        );
        let page = client
            .search_albums("q", Some(&same_origin))
            .await
            .expect("same-origin absolute link must be followed");
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].title, "Discovery");
        assert!(
            foreign
                .received_requests()
                .await
                .unwrap_or_default()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn malformed_or_credentialed_continuation_is_api_400_while_invalid_base_stays_transport()
    {
        let server = MockServer::start().await;
        let cfg = fresh_config("fresh-token");
        let (client, _rx) = client_for(&cfg, &server);

        // Malformed continuation URL: page-local refusal, never Transport.
        let err = client
            .search_albums("q", Some("https://[::1"))
            .await
            .expect_err("malformed continuation URL must be rejected");
        assert!(
            matches!(&err, ApiError::Api { status: 400, .. }),
            "malformed continuation must be a page-level 4xx: {err:?}"
        );

        // Embedded credentials on the configured origin (same scheme, host and
        // port as the mock server) are refused by the credential checks, not by
        // a scheme mismatch; the secret must never leak into the message.
        let base = server.uri();
        let authority = base
            .strip_prefix("http://")
            .expect("mock server base must be http");
        let credentialed =
            format!("http://user:topsecret@{authority}/v2/searchResults/abc/relationships/albums");
        let err = client
            .search_albums("q", Some(&credentialed))
            .await
            .expect_err("credentialed continuation must be rejected");
        match &err {
            ApiError::Api {
                status: 400,
                message,
            } => {
                assert!(message.contains("origin"), "unexpected message: {message}");
                assert!(
                    !message.contains("topsecret") && !message.contains("user"),
                    "embedded credentials must not be echoed: {message}"
                );
            }
            other => panic!("expected Api 400 for credentialed link, got {other:?}"),
        }
        assert!(
            recorded(&server).await.is_empty(),
            "refused continuations must not send requests or refresh credentials"
        );

        // Control: the same URL without embedded credentials is followed as a
        // normal same-origin continuation (proves the rejection above came from
        // the credential checks rather than a scheme/host/port mismatch).
        Mock::given(method("GET"))
            .and(path("/v2/searchResults/abc/relationships/albums"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [
                    {"id": "20115556", "type": "albums"}
                ],
                "included": [
                    {"id": "20115556", "type": "albums", "attributes": {"title": "Discovery"}}
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let control = format!("{base}/v2/searchResults/abc/relationships/albums");
        let page = client
            .search_albums("q", Some(&control))
            .await
            .expect("credential-free same-origin continuation must be followed");
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].title, "Discovery");
        assert_eq!(
            recorded(&server).await.len(),
            1,
            "only the credential-free control link may reach the API"
        );

        // A misconfigured API base URL is an environment error and stays
        // Transport so it is handled as such.
        let (tx, _rx2) = unbounded_channel();
        let bad_endpoints = Endpoints {
            auth: format!("{}/oauth2", server.uri()),
            v1: format!("{}/v1", server.uri()),
            v2: "://not a url".to_owned(),
        };
        let bad_client = ApiClient::new(&cfg, bad_endpoints, tx);
        let err = bad_client
            .search_albums("q", Some("https://evil.example/v2/searchResults/x"))
            .await
            .expect_err("invalid configured base URL must fail");
        assert!(
            matches!(&err, ApiError::Transport(message) if message.contains("invalid API base URL")),
            "invalid configured base URL must stay Transport: {err:?}"
        );
    }

    #[test]
    fn iso_duration_parses_whole_and_fractional_seconds() {
        assert_eq!(parse_iso_duration("PT3M58S"), 238);
        assert_eq!(parse_iso_duration("PT1M2S"), 62);
        assert_eq!(
            parse_iso_duration("PT1M2.5S"),
            62,
            "fractional seconds must not be concatenated into the whole part"
        );
        assert_eq!(parse_iso_duration("PT0.5S"), 0);
        assert_eq!(
            parse_iso_duration("PT2.05M"),
            123,
            "exact decimal scaling must not lose a second to binary floating point"
        );
        assert_eq!(parse_iso_duration("PT2M3S"), 123);
        assert_eq!(parse_iso_duration("PT1.5M"), 90);
        assert_eq!(parse_iso_duration("PT1.5H"), 5400);
        assert_eq!(parse_iso_duration("PT1H2M3.9S"), 3723);
        assert_eq!(parse_iso_duration("PT5M"), 300);
        assert_eq!(parse_iso_duration("PT45S"), 45);
        assert_eq!(parse_iso_duration("P0DT1H"), 3600);
        assert_eq!(parse_iso_duration(""), 0);
        let attrs = serde_json::from_value::<serde_json::Map<String, Value>>(
            json!({"duration": "PT1M2.5S"}),
        )
        .unwrap();
        assert_eq!(parse_track_duration(&attrs), 62);
        let attrs = serde_json::from_value::<serde_json::Map<String, Value>>(
            json!({"duration": "PT2.05M"}),
        )
        .unwrap();
        assert_eq!(parse_track_duration(&attrs), 123);
    }

    #[tokio::test]
    async fn post_openapi_json_rebuilds_country_query_after_refresh() {
        let server = MockServer::start().await;
        let body = json!({"data": {"probe": true}});
        Mock::given(method("POST"))
            .and(path("/v2/probe"))
            .and(bearer_token("stale-token"))
            .and(query_param("countryCode", "AR"))
            .and(body_json(body.clone()))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_json(json!({"errors": [{"detail": "Token expired"}]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .and(basic_auth("cid", "csecret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "fresh-token",
                "refresh_token": "refresh-2",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .and(bearer_token("fresh-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sessionId": "sess-new",
                "userId": 7,
                "countryCode": "UY"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v2/probe"))
            .and(bearer_token("fresh-token"))
            .and(query_param("countryCode", "UY"))
            .and(body_json(body.clone()))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
            .expect(1)
            .mount(&server)
            .await;

        let cfg = fresh_config("stale-token");
        let (client, _rx) = client_for(&cfg, &server);
        let out = client
            .send_openapi_json(Method::POST, "/probe", Some(&body))
            .await
            .expect("retry after refresh should succeed");
        assert_eq!(out["ok"], true);

        assert_eq!(requests_to(&server, "/oauth2/token").await.len(), 1);
        let probes = requests_to(&server, "/v2/probe").await;
        assert_eq!(probes.len(), 2);
        assert_eq!(probes[0].url.query(), Some("countryCode=AR"));
        assert_eq!(
            probes[1].url.query(),
            Some("countryCode=UY"),
            "the retried JSON mutation must rebuild countryCode from refreshed auth"
        );
    }

    #[test]
    fn token_update_debug_redacts_access_and_refresh_tokens() {
        let update = TokenUpdate {
            access_token: "access-visible-secret".to_owned(),
            refresh_token: Some("refresh-visible-secret".to_owned()),
            expires_at: "2035-01-01T00:00:00Z".to_owned(),
            session_id: Some("sess-debug".to_owned()),
            user_id: Some(7),
            country_code: Some("AR".to_owned()),
        };
        let direct = format!("{update:?}");
        assert!(!direct.contains("access-visible-secret"), "{direct}");
        assert!(!direct.contains("refresh-visible-secret"), "{direct}");
        assert!(direct.contains("sess-debug"), "{direct}");
        let event = crate::api::worker::ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: None,
            update: update.clone(),
        };
        let nested = format!("{event:?}");
        assert!(!nested.contains("access-visible-secret"), "{nested}");
        assert!(!nested.contains("refresh-visible-secret"), "{nested}");
        // The persistence consumer still sees the real token values.
        assert_eq!(update.access_token, "access-visible-secret");
        assert_eq!(
            update.refresh_token.as_deref(),
            Some("refresh-visible-secret")
        );
    }

    #[tokio::test]
    async fn short_lived_refresh_grant_is_reused_for_first_request() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "short-access",
                "refresh_token": "short-refresh",
                "expires_in": 45,
                "user": {"userId": 9, "countryCode": "UY"}
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sessionId": "sess-short",
                "userId": 9,
                "countryCode": "UY"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/tracks/9"))
            .and(bearer_token("short-access"))
            .and(query_param("countryCode", "UY"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": 9,
                "title": "Short lived"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let mut cfg = fresh_config("old-access");
        cfg.expires_at = Some((Utc::now() - TimeDelta::seconds(5)).to_rfc3339());
        let (client, _rx) = client_for(&cfg, &server);
        let value: Value = client
            .get_openapi("/tracks/9", &[])
            .await
            .expect("request must reuse the fresh grant even inside the 60s margin");
        assert_eq!(value["title"], "Short lived");
        assert_eq!(
            requests_to(&server, "/oauth2/token").await.len(),
            1,
            "a 45s-lifetime grant must not trigger a second proactive grant"
        );
    }

    #[tokio::test]
    async fn search_initial_request_uses_short_lived_grant_once() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "short-search",
                "refresh_token": "short-search-refresh",
                "expires_in": 45,
                "user": {"userId": 9, "countryCode": "UY"}
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sessionId": "sess-short-search",
                "userId": 9,
                "countryCode": "UY"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/searchResults"))
            .and(bearer_token("short-search"))
            .and(query_param("countryCode", "UY"))
            .and(query_param("sessionId", "sess-short-search"))
            .and(query_param(
                "include",
                "tracks.albums.coverArt,tracks.artists",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
            .expect(1)
            .mount(&server)
            .await;

        let mut cfg = fresh_config("old-access");
        cfg.expires_at = Some((Utc::now() - TimeDelta::seconds(5)).to_rfc3339());
        let (client, _rx) = client_for(&cfg, &server);
        let page = client
            .search_tracks("q", None)
            .await
            .expect("initial search must reuse the single refreshed token");
        assert!(page.items.is_empty());
        assert_eq!(
            requests_to(&server, "/oauth2/token").await.len(),
            1,
            "initial search must perform exactly one token refresh"
        );
    }

    #[tokio::test]
    async fn search_initial_request_rebuilds_session_and_country_after_401() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/searchResults"))
            .and(bearer_token("stale-token"))
            .and(query_param("countryCode", "AR"))
            .and(query_param("sessionId", "sess-old"))
            .and(query_param("filter[query]", "q"))
            .and(query_param(
                "include",
                "tracks.albums.coverArt,tracks.artists",
            ))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_json(json!({"errors": [{"detail": "Token expired"}]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "fresh-search",
                "refresh_token": "fresh-search-refresh",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sessionId": "sess-new",
                "userId": 9,
                "countryCode": "UY"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/searchResults"))
            .and(bearer_token("fresh-search"))
            .and(query_param("countryCode", "UY"))
            .and(query_param("sessionId", "sess-new"))
            .and(query_param("filter[query]", "q"))
            .and(query_param(
                "include",
                "tracks.albums.coverArt,tracks.artists",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
            .expect(1)
            .mount(&server)
            .await;

        let mut cfg = fresh_config("stale-token");
        cfg.session_id = Some("sess-old".to_owned());
        cfg.country_code = "AR".to_owned();
        let (client, _rx) = client_for(&cfg, &server);
        let page = client
            .search_tracks("q", None)
            .await
            .expect("search retry after 401 must rebuild sessionId and countryCode");
        assert!(page.items.is_empty());
        let searches = requests_to(&server, "/v2/searchResults").await;
        assert_eq!(searches.len(), 2);
        assert_eq!(query_values(&searches[0], "sessionId"), ["sess-old"]);
        assert_eq!(query_values(&searches[0], "countryCode"), ["AR"]);
        assert_eq!(query_values(&searches[1], "sessionId"), ["sess-new"]);
        assert_eq!(query_values(&searches[1], "countryCode"), ["UY"]);
    }

    #[tokio::test]
    async fn link_retry_rebuilds_missing_client_metadata_and_preserves_server_params() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/searchResults/abc/relationships/albums"))
            .and(bearer_token("stale-link"))
            .and(query_param("page[cursor]", "c1"))
            .and(query_param("include", "albums.artists"))
            .and(query_param("countryCode", "AR"))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_json(json!({"errors": [{"detail": "Token expired"}]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "fresh-link",
                "refresh_token": "fresh-link-refresh",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sessionId": "sess-link",
                "userId": 9,
                "countryCode": "UY"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/searchResults/abc/relationships/albums"))
            .and(bearer_token("fresh-link"))
            .and(query_param("page[cursor]", "c1"))
            .and(query_param("include", "albums.artists"))
            .and(query_param("countryCode", "UY"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
            .expect(1)
            .mount(&server)
            .await;

        let cfg = fresh_config("stale-link");
        let (client, _rx) = client_for(&cfg, &server);
        let link = format!(
            "{}/v2/searchResults/abc/relationships/albums?page%5Bcursor%5D=c1&include=albums.artists",
            server.uri()
        );
        let _ = client
            .get_openapi_link(&link, Some("albums.artists"))
            .await
            .expect("link retry must rebuild missing client metadata");
        let requests = requests_to(&server, "/v2/searchResults/abc/relationships/albums").await;
        assert_eq!(requests.len(), 2);
        for request in &requests {
            assert_eq!(query_values(request, "page[cursor]"), ["c1"]);
            assert_eq!(query_values(request, "include"), ["albums.artists"]);
        }
        assert_eq!(query_values(&requests[1], "countryCode"), ["UY"]);
    }

    #[tokio::test]
    async fn link_retry_preserves_server_supplied_country_code() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/searchResults/abc/relationships/albums"))
            .and(bearer_token("stale-link"))
            .and(query_param("page[cursor]", "c2"))
            .and(query_param("countryCode", "US"))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_json(json!({"errors": [{"detail": "Token expired"}]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "fresh-link-country",
                "refresh_token": "fresh-link-country-refresh",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sessionId": "sess-link-country",
                "userId": 9,
                "countryCode": "UY"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/searchResults/abc/relationships/albums"))
            .and(bearer_token("fresh-link-country"))
            .and(query_param("page[cursor]", "c2"))
            .and(query_param("countryCode", "US"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
            .expect(1)
            .mount(&server)
            .await;

        let cfg = fresh_config("stale-link");
        let (client, _rx) = client_for(&cfg, &server);
        let link = format!(
            "{}/v2/searchResults/abc/relationships/albums?page%5Bcursor%5D=c2&countryCode=US",
            server.uri()
        );
        let _ = client
            .get_openapi_link(&link, None)
            .await
            .expect("server-supplied countryCode must be preserved on retry");
        let requests = requests_to(&server, "/v2/searchResults/abc/relationships/albums").await;
        assert_eq!(requests.len(), 2);
        assert_eq!(query_values(&requests[1], "countryCode"), ["US"]);
    }

    #[tokio::test]
    async fn foreign_continuation_is_rejected_before_refreshing_expired_credentials() {
        let server = MockServer::start().await;
        let foreign = MockServer::start().await;
        let cfg = expired_refresh_config();
        let (client, _rx) = client_for(&cfg, &server);
        let off_origin = format!(
            "{}/v2/searchResults/abc/relationships/albums?countryCode=AR&page%5Bcursor%5D=x",
            foreign.uri()
        );
        let err = client
            .search_albums("q", Some(&off_origin))
            .await
            .expect_err("foreign continuation must be rejected");
        assert!(
            matches!(&err, ApiError::Api { status: 400, message } if message.contains("origin")),
            "unexpected error: {err:?}"
        );
        assert!(
            recorded(&server).await.is_empty(),
            "rejected continuation must not refresh credentials or hit the API"
        );
        let err = client
            .get_openapi_link(&off_origin, None)
            .await
            .expect_err("direct foreign link must be rejected");
        assert!(
            matches!(&err, ApiError::Api { status: 400, message } if message.contains("origin"))
        );
        assert!(recorded(&server).await.is_empty());
        assert!(
            foreign
                .received_requests()
                .await
                .unwrap_or_default()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn pagination_link_is_validated_before_refreshing_for_next_page() {
        use std::sync::{Arc, Mutex as StdMutex};

        let start = Utc::now();
        let clock_now = Arc::new(StdMutex::new(start));
        let clock_value = clock_now.clone();
        let clock: ClockFn = Arc::new(move || {
            *clock_value
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        });
        let server = MockServer::start().await;
        let foreign = MockServer::start().await;
        let next_link = format!("{}/v2/steal?page%5Bcursor%5D=x", foreign.uri());
        let body = json!({"links": {"next": next_link}});
        Mock::given(method("GET"))
            .and(path("/v2/probe"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(&server)
            .await;

        let mut cfg = fresh_config("fresh-token");
        cfg.expires_at = Some((start + TimeDelta::hours(1)).to_rfc3339());
        let (tx, _rx) = unbounded_channel();
        let client = ApiClient::new_with_clock(&cfg, endpoints_for(&server), tx, clock);
        let parse_clock = clock_now.clone();
        let err = client
            .fetch_openapi_all::<Value>("/probe", &[], None, move |resp| {
                *parse_clock
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = start + TimeDelta::hours(3);
                (Vec::<Value>::new(), parse_next_page(resp, None))
            })
            .await
            .expect_err("foreign next link must be rejected before token refresh");
        assert!(
            matches!(&err, ApiError::Api { status: 400, message } if message.contains("origin")),
            "unexpected error: {err:?}"
        );
        let requests = recorded(&server).await;
        assert_eq!(
            requests.len(),
            1,
            "only the first page may be fetched: {requests:?}"
        );
        assert!(
            requests_to(&server, "/oauth2/token").await.is_empty(),
            "foreign link must be rejected before refreshing the expired token"
        );
        assert!(
            foreign
                .received_requests()
                .await
                .unwrap_or_default()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn stale_session_lookup_401_is_superseded_not_a_lookup_rejection() {
        use std::sync::Arc;

        let mut lookup = GatedSessionsFixture::start_401().await;
        let auth_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "token-b",
                "refresh_token": "refresh-b",
                "expires_in": 3600
            })))
            .mount(&auth_server)
            .await;

        let cfg = fresh_config("token-a");
        let (tx, _rx) = unbounded_channel();
        let client = Arc::new(ApiClient::new(
            &cfg,
            endpoints_with(&auth_server, &lookup.server),
            tx,
        ));
        let lookup_client = client.clone();
        let lookup_task = tokio::spawn(async move { lookup_client.sync_session_startup().await });
        lookup.wait_arrived().await.expect("lookup request arrived");

        {
            let mut tokens = client.tokens.write().await;
            tokens.expires_at = Some(Utc::now() - TimeDelta::seconds(5));
        }
        let grant = client.grant_access_token(None).await;
        lookup.release();
        assert!(grant.is_ok());
        let outcome = lookup_task.await.unwrap();
        assert!(
            matches!(outcome, Err(SessionSyncError::Superseded)),
            "obsolete 401 lookup must be Superseded, got {outcome:?}"
        );
        assert_eq!(client.session_id().as_deref(), Some("sess-old"));
        assert_eq!(client.country_code(), "AR");
    }

    #[tokio::test]
    async fn closing_publication_gate_discards_a_later_grant_update() {
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let gate = TestGate::new();
        let handler_gate = gate.clone();
        let auth_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(move |_request: &wiremock::Request| {
                let _ = arrived_tx.send(());
                handler_gate.wait();
                ResponseTemplate::new(200).set_body_json(json!({
                    "access_token": "late-access",
                    "refresh_token": "late-refresh",
                    "expires_in": 3600
                }))
            })
            .mount(&auth_server)
            .await;
        // Declared after auth_server so unwinding releases the responder gate
        // before MockServer::drop verifies/closes the server.
        let _release_guard = TestGateRelease(gate.clone());
        let cfg = expired_refresh_config();
        let (tx, mut rx) = unbounded_channel();
        let client = std::sync::Arc::new(ApiClient::new(&cfg, endpoints_for(&auth_server), tx));
        let refresh_client = client.clone();
        let grant_task = tokio::spawn(async move { refresh_client.refresh_token(None).await });
        tokio::task::spawn_blocking(move || {
            arrived_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("grant request arrived")
        })
        .await
        .unwrap();

        // Cut off publications before the grant commits; the grant still
        // finishes in memory but its TokenUpdate must be discarded.
        client.close_token_publication();
        gate.release();
        let token = grant_task
            .await
            .unwrap()
            .expect("grant itself still completes for the local request");
        assert_eq!(token, "late-access");
        assert!(
            rx.try_recv().is_err(),
            "a grant committing after the cutoff must not publish a TokenUpdate"
        );
    }
}
