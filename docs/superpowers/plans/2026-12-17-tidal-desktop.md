# Tidal Desktop (Rust) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build «Tidal Desktop», a native Windows desktop Tidal client written entirely in Rust (egui UI + mpv playback), bilingual ES/EN, with login, library, search, lossless playback/queue, synced lyrics, editable playlists, offline downloads and Windows media controls.

**Architecture:** One eframe/egui window driven by event channels. Dedicated worker threads own the network (`api/worker`, tokio + reqwest), audio (`player`, `mpv.exe` over a Windows named pipe) and downloads (`downloads`, tokio + filesystem). The UI thread only renders state and sends commands. Pure logic (queue, parsers, paths, lyrics, config) lives in testable modules.

**Tech Stack:** Rust 2024 (`x86_64-pc-windows-gnu` + MinGW-w64 linker, no admin), eframe/egui 0.38, egui_extras 0.38, tokio 1, reqwest 0.13 (rustls), serde, lofty 0.26, rfd 0.18, souvlaki 0.9, tracing, wiremock + tempfile for tests, external `mpv.exe`.

**Spec:** `docs/superpowers/specs/2026-12-17-tidal-desktop-design.md`

## Global Constraints

- Platform: Windows 10/11 x64 only; single native window; UI 100 % Rust with eframe/egui 0.38 (`glow` renderer, `wgpu` fallback); no webview/Electron/JS.
- Rust edition 2024, Rust ≥ 1.85; toolchain `x86_64-pc-windows-gnu` with a MinGW‑w64 linker; everything must install and build without administrator rights.
- HTTP: `reqwest` 0.13 (`default-features = false`, features `rustls`, `json`, `stream`, `form`, `query`) + `tokio` 1; no OpenSSL or native C dependencies except the external `mpv.exe` binary.
- Audio: separate `mpv.exe` process controlled through named pipe `\\.\pipe\tidal-desktop-mpv-<pid>`; never embed libmpv.
- Tidal plan TIDAL: quality chain `LOSSLESS` → `HIGH` only; `immersiveaudio=false` always; no hi-res login, no Atmos, no DASH/CENC/DRM support.
- Auth: OAuth device flow with the built-in TV client credentials copied verbatim from the spec §3; tokens stored in `%APPDATA%\tidal-desktop\config.json`; password never enters the app; tokens never logged.
- Error classification: transport errors (no network/DNS/timeout/TLS/5xx/429) never sign the user out; only a real authorization rejection (400/401 from token endpoint, `invalid_grant`) emits `SessionExpired`. Login is a view inside the shell, not a full-screen gate: Descargas and Ajustes stay reachable without a session.
- Sessions: `GET /v1/sessions` is re-fetched on every signed-in startup and after token refresh (background; network failure keeps stored `session_id`/`user_id`/`country_code`).
- Paths: `%APPDATA%\tidal-desktop\` for `config.json`, `session.json`, `downloads.json`; `%LOCALAPPDATA%\tidal-desktop\` for `cache\covers`, `cache\manifests`, `logs`. Every persisted state write is atomic (temp file in same dir + rename). Corrupt files are quarantined (`<name>.corrupt`) and replaced by defaults, never crash startup.
- Downloads: per-entry `root` + `rel_path` in `downloads.json`; changing `download_dir` affects only new downloads; in-memory job queue (no resume after restart); clean orphan `.part` at startup; FLAC preferred, AAC (`HIGH`) fallback; default folder `%USERPROFILE%\Music\Tidal Desktop`.
- i18n: UI bilingual Spanish/English; every user-facing string lives in the typed `Strings` struct in `src/i18n.rs` (both locales must be filled — no hardcoded UI copy in widgets); default follows Windows locale (`es*` → `Es`, anything else → `En`); live switch in Ajustes; persisted in `prefs.language`.
- Threading: no network or heavy disk I/O on the UI thread; workers report through `tokio::sync::mpsc` channels and call `ctx.request_repaint()`; idle app must not poll mpv (poll only while a track is active and not paused).
- App/crate/binary name `tidal-desktop`; license GPL-3.0; UI copy via i18n; logs daily in `%LOCALAPPDATA%\tidal-desktop\logs`, `TIDAL_DESKTOP_LOG` default `warn`, no tokens in logs.
- Unit tests (`cargo test`) never touch the real network (wiremock/fixtures); integration tests needing `mpv.exe` skip when it is absent. Commit after every task.

## Review Focus

1. **Unexpected or partial Tidal JSON** (missing/null optional fields, empty items, unknown playlist types, cursor links absent) — parsers must return defaults/skip bad entries, never panic. Pinned by `parsers_tolerate_missing_and_null_fields` in Task 5.
2. **Network dies mid-request, mid-refresh or mid-prefetch** — never logs out, never crashes; playback shows an error and moves on or stops cleanly. Pinned by Task 4 `refresh_transport_failure_is_not_a_rejection`, Task 6 `stream_transport_error_is_transport`, Task 8 `failure_advances_without_replay_or_wrap`, Task 10 `stream_failures_advance_then_stop_after_five`.
3. **Windows path edges for downloads** (reserved device names `CON`/`PRN`/`AUX`/`NUL`/`COM1`/`LPT9`, trailing dots/spaces, illegal chars `<>:"/\|?*`, Unicode/emoji, 80-char limit, collisions) — files must land safely and resolve through the index. Pinned by Task 18 sanitizer/path tests.
4. **Truncated or corrupt local state** (`config.json`, `session.json`, `downloads.json` half-written or garbage) — startup recovers with defaults/quarantine and never loses the download index or crashes. Pinned by Task 2, Task 10 (`session.rs`) and Task 18 tests.
5. **mpv missing, pipe never appearing, or mpv dying mid-track** — `Unavailable`/`Error` surfaces in UI, no hang, no orphan `mpv.exe`, next `Play` retries launching mpv. Pinned by Task 9 tests (`find_mpv_in_prefers_exe_dir_then_localappdata_then_path`, `connect_pipe_times_out_when_pipe_absent`, `spawn_with_missing_binary_emits_unavailable`).

---

## Shared conventions

- Views live in `src/ui/<name>.rs` and expose `pub fn show(ui: &mut egui::Ui, app: &mut crate::app::App)`. The root layout lives in `src/ui/mod.rs` (`pub fn show(ctx: &egui::Context, app: &mut App)`), with `theme.rs` colors.
- All copy comes from `i18n::strings(app.lang).<field>`; each UI task adds any new keys to **both** `STRINGS_ES` and `STRINGS_EN` (the compiler enforces completeness).
- Errors shown to the user go through `app.toast(ToastLevel, text)`; failed view loads keep an inline `error: Option<String>` plus a Retry button.
- `PendingKind` (Task 7) maps an in-flight `RequestId` to what the UI should do with the response; every task that sends requests extends it and handles its variants in `App::handle_api_event`.
- `ApiError` variants: `Transport(String)`, `Unauthorized(String)`, `Api { status: u16, message: String }`. Any `Transport` error sets `app.offline = true` (banner «Sin conexión»); any successful response clears it.

---

### Task 1: Toolchain, eframe skeleton, dark theme, i18n base, mpv fetch script

**Files:**
- Create: `Cargo.toml`, `.gitignore`, `scripts/setup-toolchain.ps1`, `scripts/fetch-mpv.ps1`, `assets/fonts/Inter-Regular.ttf`, `assets/fonts/Inter-SemiBold.ttf`, `src/main.rs`, `src/app.rs`, `src/i18n.rs`, `src/ui/mod.rs`, `src/ui/theme.rs`

**Interfaces:**
- Produces:
```rust
// src/i18n.rs
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language { Es, En }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LanguagePref { #[default] System, Es, En }

pub fn resolve_language(pref: LanguagePref, system_locale: Option<&str>) -> Language;
pub struct Strings {
    pub app_name: &'static str,
    pub nav_home: &'static str, pub nav_search: &'static str, pub nav_library: &'static str,
    pub nav_playlists: &'static str, pub nav_downloads: &'static str, pub nav_settings: &'static str,
    pub login_title: &'static str, pub login_open_browser: &'static str, pub login_waiting: &'static str,
    pub login_cancel: &'static str, pub login_expired: &'static str, pub login_retry: &'static str,
    pub settings_title: &'static str, pub settings_language: &'static str,
    pub language_system: &'static str, pub language_es: &'static str, pub language_en: &'static str,
    pub common_loading: &'static str, pub common_retry: &'static str, pub common_cancel: &'static str,
    pub offline_banner: &'static str, pub mpv_missing_title: &'static str, pub mpv_missing_body: &'static str,
    pub toast_added_to_queue: &'static str, pub toast_error: &'static str,
}
pub fn strings(lang: Language) -> &'static Strings;

// src/ui/theme.rs
pub const BG: egui::Color32;            // #0A0A0C
pub const SURFACE: egui::Color32;       // #141418
pub const SURFACE_ELEVATED: egui::Color32; // #1C1C22
pub const TEXT: egui::Color32;          // #F2F2F5
pub const TEXT_SECONDARY: egui::Color32;// #9A9AA8
pub const ACCENT: egui::Color32;        // #3DD6F5
pub const ERROR: egui::Color32;         // #FF5C6C
pub const SUCCESS: egui::Color32;       // #4ADE80
pub fn apply(ctx: &egui::Context);      // dark visuals + spacing/rounding + Inter font family

// src/app.rs
pub struct App { pub lang: Language, /* grows every task */ }
impl App { pub fn new(cc: &eframe::CreationContext<'_>) -> Self; }
impl eframe::App for App { fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame); }
```
- `Cargo.toml` dependencies (exact):
```toml
[package]
name = "tidal-desktop"
version = "0.1.0"
edition = "2024"
license = "GPL-3.0-or-later"

[dependencies]
eframe = "0.38"
egui = "0.38"
egui_extras = { version = "0.38", features = ["image"] }
image = { version = "0.25", default-features = false, features = ["jpeg", "png", "webp"] }
tokio = { version = "1", features = ["rt-multi-thread", "macros", "net", "fs", "process", "sync", "time", "io-util"] }
reqwest = { version = "0.13", default-features = false, features = ["rustls", "json", "stream", "form", "query"] }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
anyhow = "1"
thiserror = "2"
futures = "0.3"
base64 = "0.23"
chrono = { version = "0.4", features = ["serde"] }
dirs = "7"
open = "5"
lofty = "0.26"
rfd = "0.18"
souvlaki = "0.9"
sys-locale = "0.3"
tracing = "0.1"
tracing-subscriber = { version = "0.3", features = ["env-filter"] }
tracing-appender = "0.2"

[dev-dependencies]
wiremock = "0.6"
tempfile = "3"
```
- `scripts/setup-toolchain.ps1`: if `cargo` is absent, downloads `rustup-init.exe` and installs with `--default-host x86_64-pc-windows-gnu --default-toolchain stable --profile minimal -y`, then runs `rustup component add rustfmt clippy`; downloads a portable MinGW‑w64 GCC (winlibs zip) into `%LOCALAPPDATA%\tidal-desktop\toolchain\mingw64`; writes `CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=<gcc.exe>` into a git-ignored `.cargo/config.toml` `[target.x86_64-pc-windows-gnu] linker = "..."`. Idempotent.
- `scripts/fetch-mpv.ps1`: fetches latest `mpv-x86_64-*.7z` from `shinchiro/mpv-winbuild-cmake` releases, extracts with Windows `tar.exe` (fallback: `winget install shinchiro.mpv` and copy the exe) into `vendor\mpv\mpv.exe`; fails loudly if `vendor\mpv\mpv.exe --version` does not run.
- `.cargo/`, `vendor/`, `dist/`, `target/` are in `.gitignore`.
- `main.rs` builds `NativeOptions` with viewport inner size 1280×800, min 1024×680, title «Tidal Desktop», runs `App`.

- [ ] **Step 1: Bootstrap toolchain and write the failing i18n tests**

Run `scripts/setup-toolchain.ps1` (creates toolchain, `.cargo/config.toml`), then create `Cargo.toml` and `src/i18n.rs` containing only the types plus tests:
```rust
#[test] fn resolves_pref_and_system_locale() {
    assert_eq!(resolve_language(LanguagePref::System, Some("es-AR")), Language::Es);
    assert_eq!(resolve_language(LanguagePref::System, Some("en-US")), Language::En);
    assert_eq!(resolve_language(LanguagePref::System, Some("fr-FR")), Language::En);
    assert_eq!(resolve_language(LanguagePref::System, None), Language::En);
    assert_eq!(resolve_language(LanguagePref::Es, Some("en-US")), Language::Es);
    assert_eq!(resolve_language(LanguagePref::En, Some("es-ES")), Language::En);
}
#[test] fn both_languages_are_complete_and_distinct() {
    // every initial Strings field non-empty in Es and En; representative fields differ
}
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --bin tidal-desktop i18n` — Expected: compile error (`resolve_language`/`strings` not implemented).

- [ ] **Step 3: Implement skeleton, theme, i18n, font and mpv scripts**

Implement `resolve_language` (pref beats system; system starting with `"es"` case-insensitive → `Es`, else `En`), both `Strings` tables, `theme::apply` (loads Inter via `include_bytes!("../../assets/fonts/Inter-Regular.ttf")` and `Inter-SemiBold.ttf` into `FontDefinitions`, inserts before default proportional family, sets dark `Visuals` with the exact color constants, rounding 8–12 px). Build the initial shell in `App::update`: left sidebar (logo + nav labels from `strings(self.lang)`), placeholder content area, placeholder now-playing bar; `App::new` resolves `lang` with `sys_locale::get_locale()` and `LanguagePref::System`. Download Inter 4.x static TTFs (OFL) into `assets/fonts/`. Write both PowerShell scripts as specified.

- [ ] **Step 4: Verify**

Run: `cargo test` — Expected: i18n tests PASS.
Run: `cargo build --release` — Expected: `target\x86_64-pc-windows-gnu\release\tidal-desktop.exe` exists.
Run: `target\x86_64-pc-windows-gnu\release\tidal-desktop.exe` (close after checking) — Expected: dark window 1280×800 with sidebar labels in Spanish or English per system locale.
Run: `powershell -ExecutionPolicy Bypass -File scripts\fetch-mpv.ps1; .\vendor\mpv\mpv.exe --version` — Expected: prints `mpv` version.

- [ ] **Step 5: Commit**

```bash
git add -A && git commit -m "feat: esqueleto eframe, tema oscuro, base i18n y scripts de toolchain/mpv"
```

---

### Task 2: Config, preferences, paths, atomic writes and logging

**Files:**
- Create: `src/config.rs`
- Modify: `src/main.rs` (declare module, init logging via `Paths::detect().log_dir()`), `src/app.rs` (load config, pick language via `config.prefs.language`)

**Interfaces:**
- Produces (`src/config.rs`):
```rust
pub const APP_DIR: &str = "tidal-desktop";

#[derive(Clone, Debug, PartialEq)]
pub struct Paths { pub config_dir: PathBuf, pub cache_dir: PathBuf }
impl Paths {
    pub fn detect() -> Self;                                   // dirs::config_dir()/APP_DIR, dirs::cache_dir()/APP_DIR
    pub fn at(config_dir: PathBuf, cache_dir: PathBuf) -> Self; // tests
    pub fn config_file(&self) -> PathBuf;                      // config.json
    pub fn session_file(&self) -> PathBuf;                     // session.json
    pub fn downloads_file(&self) -> PathBuf;                   // downloads.json
    pub fn covers_dir(&self) -> PathBuf;                       // cache/covers
    pub fn manifests_dir(&self) -> PathBuf;                    // cache/manifests
    pub fn log_dir(&self) -> PathBuf;                          // cache/logs
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum RepeatMode { #[default] Off, Queue, Track }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum RightPanelTab { #[default] Queue, Lyrics }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum QualityPref { #[default] LosslessPreferred, High }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SortKey { #[default] Alpha, Date, Artist }

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SortsPrefs { pub tracks: SortKey, pub albums: SortKey, pub artists: SortKey, pub playlists: SortKey }

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    pub volume: u8, pub shuffle: bool, pub repeat: RepeatMode, pub queue_panel_open: bool,
    pub right_panel_tab: RightPanelTab, pub theme: String, pub language: LanguagePref,
    pub download_dir: Option<PathBuf>, pub quality_pref: QualityPref,
    pub concurrent_downloads: u8, pub window_size: Option<[f32; 2]>, pub sorts: SortsPrefs,
}
impl Prefs { pub fn download_dir_or_default(&self) -> PathBuf; }
impl Default for Prefs; // volume 80, shuffle false, repeat Off, queue_panel_open false, right_panel_tab Queue,
                        // theme "dark", language System, download_dir None, quality_pref LosslessPreferred,
                        // concurrent_downloads 2, window_size None, sorts all Alpha

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub access_token: Option<String>, pub refresh_token: Option<String>, pub expires_at: Option<String>,
    pub session_id: Option<String>, pub user_id: Option<u64>, pub country_code: String,
    pub client_id: Option<String>, pub client_secret: Option<String>, pub prefs: Prefs,
}
impl Default for Config; // country_code "US", prefs default, rest None
impl Config {
    pub fn token_valid_at(&self, now: chrono::DateTime<chrono::Utc>) -> bool; // non-empty token and expiry > now + 60s
    pub fn clear_auth(&mut self);                                             // clears tokens/expiry/session/user/country
}

pub fn default_download_dir() -> PathBuf; // dirs::audio_dir().or(home/Music).join("Tidal Desktop")
pub fn atomic_write(path: &Path, bytes: &[u8]) -> anyhow::Result<()>; // create parents; write `<file>.tmp` then rename over target
pub fn load_config(paths: &Paths) -> Config;      // missing → default; invalid JSON/read error → rename to config.json.corrupt (best effort) + default
pub fn save_config(paths: &Paths, cfg: &Config) -> anyhow::Result<()>;
pub fn quarantine(path: &Path) -> Option<PathBuf>; // rename to `<name>.corrupt` (overwrite old quarantine), returns new path
```

- [ ] **Step 1: Write failing tests** in `src/config.rs`:
  - `defaults_match_spec` (volume 80, concurrent_downloads 2, country US, language System, download_dir_or_default ends with `Tidal Desktop`)
  - `roundtrip_preserves_all_fields` (save then load equals original; file path is `config.json`; no `config.json.tmp` left)
  - `missing_file_returns_defaults`
  - `corrupt_config_is_quarantined_and_returns_defaults` (write `"{not json"`, load → defaults, `config.json.corrupt` exists with original bytes)
  - `token_validity_uses_sixty_second_margin` (expiry now+59s → false, now+61s → true, garbage expiry → false, empty token → false)
  - `clear_auth_keeps_prefs`
- [ ] **Step 2: Run** `cargo test config` — Expected: FAIL (module/functions missing).
- [ ] **Step 3: Implement `src/config.rs`**, declare `mod config;` and `mod api;`-free wiring in `src/main.rs`; initialize tracing in `main()` writing to `paths.log_dir()` via `tracing_appender::rolling::daily` with `EnvFilter` from `TIDAL_DESKTOP_LOG` default `warn`; in `App::new`, load `Paths::detect()` + `load_config`, set `lang = resolve_language(cfg.prefs.language, sys_locale::get_locale().as_deref())`.
- [ ] **Step 4: Run** `cargo test config` and `cargo test` — Expected: PASS.
- [ ] **Step 5: Commit** — `git add -A && git commit -m "feat: config, prefs, rutas, escritura atómica y logging"`.

---

### Task 3: OAuth device flow, token refresh and session fetch (`auth.rs`)

**Files:**
- Create: `src/auth.rs`
- Modify: `src/main.rs` (`mod auth;`)

**Interfaces:**
- Consumes: `Config`, `save/load` not needed here.
- Produces (`src/auth.rs`):
```rust
pub const AUTH_BASE: &str = "https://auth.tidal.com/v1/oauth2";
pub const API_V1_BASE: &str = "https://api.tidal.com/v1";
pub const DEFAULT_CLIENT_ID: &str = "4N3n6Q1x95LL5K7p";
pub const DEFAULT_CLIENT_SECRET: &str = "oKOXfJW371cX6xaZ0PyhgGNBdNLlBZd4AKKYougMjik=";
pub const SCOPE: &str = "r_usr w_usr w_sub";

pub fn client_id(cfg: &Config) -> &str;        // override or DEFAULT_CLIENT_ID
pub fn client_secret(cfg: &Config) -> &str;    // override or DEFAULT_CLIENT_SECRET
pub fn http_client() -> reqwest::Client;       // UA: "Mozilla/5.0 (Linux; Android 12; wv) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/91.0.4472.114 Safari/537.36", timeout 30s

#[derive(Clone, Debug, PartialEq)] pub struct DeviceAuthStart { pub device_code: String, pub user_code: String, pub verification_uri_complete: String, pub interval: u64 }
#[derive(Clone, Debug, Deserialize)] pub struct TokenResponse { pub access_token: String, pub refresh_token: Option<String>, pub expires_in: u64, pub user: Option<TokenUser> }
#[derive(Clone, Debug, Deserialize)] pub struct TokenUser { #[serde(rename = "userId")] pub user_id: u64, #[serde(rename = "countryCode", default)] pub country_code: String }
#[derive(Clone, Debug, Deserialize)] pub struct SessionInfo { #[serde(rename = "sessionId")] pub session_id: String, #[serde(rename = "userId")] pub user_id: u64, #[serde(rename = "countryCode")] pub country_code: String }

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum AuthError {
    #[error("network error: {0}")] Transport(String),   // send/read failure, 5xx, 429
    #[error("authorization rejected: {0}")] Rejected(String), // 400/401 on token endpoint, 401 on sessions, other 4xx
}
pub enum DevicePoll { Authorized(TokenResponse), Pending, SlowDown(u64), Expired, AccessDenied, Failed(String) }

pub async fn start_device_flow(http: &reqwest::Client, auth_base: &str, client_id: &str) -> anyhow::Result<DeviceAuthStart>;
pub async fn poll_device_token(http: &reqwest::Client, auth_base: &str, client_id: &str, client_secret: &str, device_code: &str) -> DevicePoll;
pub async fn refresh_access_token(http: &reqwest::Client, auth_base: &str, client_id: &str, client_secret: &str, refresh_token: &str) -> Result<TokenResponse, AuthError>;
pub async fn fetch_session(http: &reqwest::Client, api_base: &str, access_token: &str) -> Result<SessionInfo, AuthError>;
pub fn apply_token(cfg: &mut Config, token: TokenResponse, now: chrono::DateTime<chrono::Utc>); // tokens, expires_at RFC3339 (now + expires_in), user_id/country from token.user (country only if non-empty)
pub fn apply_session(cfg: &mut Config, session: &SessionInfo); // session_id, user_id, country_code
```
- Wire behavior (port from Riptide `src/api/auth.rs`): `device_authorization` = form POST `client_id`, `scope`; token poll & refresh = POST form **with `.basic_auth(client_id, Some(client_secret))`** (form secret would yield AAC-only tokens); poll form fields `client_id`, `grant_type=urn:ietf:params:oauth:grant-type:device_code`, `device_code`, `scope`; refresh form `client_id`, `grant_type=refresh_token`, `refresh_token`. Poll error JSON `error`: `authorization_pending` → `Pending`; `slow_down` → `SlowDown(body.interval or device interval + 5)`; `expired_token` → `Expired`; `access_denied` → `AccessDenied`; other/HTTP weirdness → `Failed(msg)`. `start_device_flow` maps non-2xx to an error containing status + `error_description`/`error` or body snippet. `TokenResponse` fields are snake_case (`access_token`, `refresh_token`, `expires_in`) as returned by Tidal.
- [ ] **Step 1: Write failing wiremock tests** (in `src/auth.rs`, each starts `wiremock::MockServer::start().await`):
  - `device_flow_start_parses_code_and_url` (mocks `POST /device_authorization`, asserts form contains client_id+scope, returns `deviceCode/userCode/verificationUriComplete/interval`)
  - `poll_authorized_uses_basic_auth` (expect header `Authorization: Basic base64("id:secret")`; form has `grant_type=urn:ietf:params:oauth:grant-type:device_code`; returns 200 token JSON → `DevicePoll::Authorized` with parsed fields)
  - `poll_maps_pending_slow_down_expired_denied_and_unknown`
  - `refresh_parses_token_and_classifies_errors` (200 → TokenResponse; 401 `{"error":"invalid_grant"}` → `AuthError::Rejected`; 503 → `AuthError::Transport`; unmounted/closed server → `AuthError::Transport`)
  - `fetch_session_parses_and_classifies_401_vs_503`
  - `apply_token_sets_expiry_and_user_and_keeps_existing_country_when_empty`
  - `client_overrides_replace_builtin_credentials`
  - `auth_wire_fixtures_tolerate_missing_optional_fields` (token without `user`, without `refresh_token`)
- [ ] **Step 2: Run** `cargo test auth` — Expected: FAIL.
- [ ] **Step 3: Implement `src/auth.rs`** per interfaces.
- [ ] **Step 4: Run** `cargo test auth` — Expected: PASS.
- [ ] **Step 5: Commit** — `git commit -am "feat: flujo device OAuth, refresh y sesión con clasificación de errores"`.

---

### Task 4: Models and API client core (token renewal, retry, error mapping)

**Files:**
- Create: `src/api/mod.rs`, `src/api/models.rs`
- Modify: `src/main.rs` (`mod api;`)

**Interfaces:**
- Consumes: `auth::{refresh_access_token, fetch_session, apply_session, client_id, client_secret, http_client, AuthError, AUTH_BASE, API_V1_BASE, TokenResponse}`, `config::{Config, QualityPref}`.
- Produces:
```rust
// src/api/models.rs
pub const OPENAPI_BASE_V2: &str = "https://openapi.tidal.com/v2";

#[derive(Clone, Debug, Default, Serialize, Deserialize)] pub struct ArtistRef { pub name: String }
#[derive(Clone, Debug, Default, Serialize, Deserialize)] pub struct MediaMetadata { #[serde(default)] pub tags: Vec<String> }
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Album {
    #[serde(default)] pub id: u64, #[serde(default)] pub title: String,
    #[serde(rename = "numberOfTracks", default)] pub number_of_tracks: Option<u32>,
    #[serde(rename = "releaseDate", default)] pub release_date: Option<String>,
    #[serde(default)] pub cover: Option<String>, #[serde(default)] pub artist: Option<ArtistRef>,
    #[serde(rename = "mediaMetadata", default)] pub media_metadata: Option<MediaMetadata>,
    #[serde(default)] pub added_at: Option<String>, #[serde(default)] pub album_type: Option<String>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Track {
    #[serde(default)] pub id: u64, #[serde(default)] pub title: String, #[serde(default)] pub duration: u32,
    #[serde(default)] pub artist: Option<ArtistRef>, #[serde(default)] pub artists: Vec<ArtistRef>,
    #[serde(default)] pub album: Option<Album>,
    #[serde(rename = "mediaMetadata", default)] pub media_metadata: Option<MediaMetadata>,
    #[serde(default)] pub added_at: Option<String>, #[serde(default)] pub playlist_item_id: Option<String>,
    #[serde(default)] pub track_number: Option<u32>, #[serde(default)] pub disc_number: Option<u32>,
}
impl Track {
    pub fn artist_name(&self) -> &str;        // first artist or artist.name or ""
    pub fn artist_names(&self) -> String;     // artists joined ", " else artist_name()
    pub fn album_title(&self) -> &str;
    pub fn album_id(&self) -> Option<u64>;
    pub fn cover(&self) -> Option<&str>;      // album.cover
    pub fn duration_display(&self) -> String; // m:ss
    pub fn quality_badge(&self) -> Option<&'static str>; // HIRES_LOSSLESS→"MAX", LOSSLESS→"HI-FI", else None
    pub fn share_url(&self) -> String;        // https://tidal.com/browse/track/{id}
}
impl Album { pub fn artist_name(&self) -> &str; pub fn quality_badge(&self) -> Option<&'static str>; pub fn share_url(&self) -> String; }

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Artist { #[serde(default)] pub id: u64, #[serde(default)] pub name: String, #[serde(default)] pub added_at: Option<String>, #[serde(default)] pub picture: Option<String> }
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ArtistProfile { pub id: u64, pub name: String, pub picture: Option<String> }
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Playlist {
    #[serde(default)] pub uuid: String, #[serde(default)] pub title: String,
    #[serde(rename = "numberOfTracks", default)] pub number_of_tracks: Option<u32>,
    #[serde(default)] pub description: Option<String>, #[serde(default)] pub cover: Option<String>,
    #[serde(default)] pub added_at: Option<String>, #[serde(rename = "playlistType", default)] pub playlist_type: Option<String>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaylistKind { Yours, Tidal, User, Mix, Other }
impl Playlist { pub fn kind(&self, owned_ids: &std::collections::HashSet<String>) -> PlaylistKind; } // owned→Yours; "TIDAL"/"EDITORIAL"→Tidal; "MIX"→Mix; "USER"→User; else Other (port rules from Riptide models.rs)
#[derive(Clone, Debug, PartialEq)]
pub enum AddOutcome { Added { item_id: String }, Skipped { reason: String } }
#[derive(Clone, Debug, Default, Deserialize)]
pub struct LyricsResponse { pub lyrics: Option<String>, pub subtitles: Option<String> }
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DeliveredQuality { pub bit_depth: Option<i32>, pub sample_rate: Option<i32> }
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamCodec { Flac, Aac }
impl StreamCodec { pub fn ext(self) -> &'static str; /* "flac" | "m4a" */ }
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamTier { Lossless, High }
#[derive(Clone, Debug, PartialEq)]
pub struct StreamInfo { pub urls: Vec<String>, pub codec: StreamCodec, pub tier: StreamTier, pub delivered: DeliveredQuality }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchKind { Tracks, Albums, Artists, Playlists }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlbumKind { Albums, Eps, Singles }
#[derive(Clone, Debug, Default)]
pub struct SearchPage<T> { pub items: Vec<T>, pub next: Option<String>, pub total: Option<u32> }
#[derive(Clone, Debug, Default)]
pub struct PlaylistPage { pub tracks: Vec<Track>, pub total: u32, pub next: Option<String>, pub description: Option<String>, pub cover: Option<String> }
pub fn cover_art_url(cover: &str, px: u32) -> String; // http(s) URLs unchanged; otherwise https://resources.tidal.com/images/<dashes→slashes>/<px>x<px>.jpg
pub fn quality_badge_for_tags(tags: &[String]) -> Option<&'static str>;

// src/api/mod.rs
#[derive(Clone, Debug)]
pub struct Endpoints { pub auth: String, pub v1: String, pub v2: String }
impl Default for Endpoints; // AUTH_BASE, API_V1_BASE, OPENAPI_BASE_V2

#[derive(Clone, Debug, PartialEq)]
pub struct TokenUpdate { pub access_token: String, pub refresh_token: Option<String>, pub expires_at: String, pub session_id: Option<String>, pub user_id: Option<u64>, pub country_code: Option<String> }

#[derive(Debug, Clone, thiserror::Error)]
pub enum ApiError {
    #[error("network error: {0}")] Transport(String),
    #[error("session rejected: {0}")] Unauthorized(String),
    #[error("Tidal API error {status}: {message}")] Api { status: u16, message: String },
}

pub struct ApiClient { /* http, endpoints, RwLock<TokenState>, RwLock<RuntimeAuth>, country_code, token_tx */ }
impl ApiClient {
    pub fn new(cfg: &Config, endpoints: Endpoints, token_tx: tokio::sync::mpsc::UnboundedSender<TokenUpdate>) -> Self;
    pub async fn access_token(&self) -> Result<String, ApiError>;
    pub async fn refresh_session_best_effort(&self); // GET {v1}/sessions; on success update session_id/user/country + emit TokenUpdate; errors ignored
    pub fn session_id(&self) -> Option<String>;
    pub fn country_code(&self) -> String;
    pub(crate) async fn get_openapi<T: DeserializeOwned>(&self, path: &str, params: &[(&str, String)]) -> Result<T, ApiError>;
    pub(crate) async fn get_v1<T: DeserializeOwned>(&self, path: &str, params: &[(&str, String)]) -> Result<T, ApiError>;
    pub(crate) async fn post_openapi_json(&self, path: &str, body: &serde_json::Value) -> Result<(), ApiError>;
    pub(crate) async fn delete_openapi_json(&self, path: &str, body: &serde_json::Value) -> Result<(), ApiError>;
    pub(crate) async fn send_openapi_json(&self, method: reqwest::Method, path: &str, body: Option<&serde_json::Value>) -> Result<serde_json::Value, ApiError>;
}
```
- Core behavior: `access_token()` refreshes when expiry ≤ now+60s, serialized under write lock; refresh via `auth::refresh_access_token` with `apply` credentials; after a successful refresh call `fetch_session` best-effort (keep old session id on transport failure) and emit one `TokenUpdate` (expiry RFC3339, tokens, optional refresh_token kept from previous if response omits it). `AuthError::Rejected` → `Unauthorized`; `AuthError::Transport` → `Transport`. Every request helper sends Bearer token + `countryCode` (v2) or given params (v1); on HTTP 401 it forces one refresh + retry; on failure maps 401→`Unauthorized`, other non-2xx (except 403 passthrough as `Api` with status 403, which streaming uses) to `Api { status, message }` using Tidal `errors[0].detail`/`error_description`/body snippet. `get_openapi` path is appended to `endpoints.v2`; params include `countryCode` first.
- [ ] **Step 1: Write failing tests** in `src/api/mod.rs` using wiremock + `Config` overrides:
  - `fresh_token_is_used_without_refresh` (Bearer sent; no auth call)
  - `expiring_token_is_refreshed_proactively_and_emits_token_update` (mock `/oauth2/token` asserts Basic auth + `grant_type=refresh_token`; mock `/v2/...` asserts new Bearer; assert `TokenUpdate` received with new expiry ~ now+expires_in; mock `/sessions` optional — call `refresh_session_best_effort` separately or make session call optional in test by also mocking `/sessions` returning 503 so old session stays)
  - `refresh_transport_failure_is_not_a_rejection` (auth mock returns 503 → `ApiError::Transport`; unmounted server → `Transport`)
  - `refresh_rejection_maps_to_unauthorized` (400 `invalid_grant` → `ApiError::Unauthorized`)
  - `unauthorized_response_triggers_single_refresh_and_retry` (first v2 call 401, refresh 200, retry 200 succeeds; count auth requests == 1)
  - `retry_still_unauthorized_maps_to_unauthorized`
  - `refresh_session_best_effort_updates_session_id_and_keeps_old_on_transport_error`
  - `models_helpers_format_artists_duration_badge_and_share_url`
  - `cover_art_url_handles_dashed_ids_and_full_urls`
- [ ] **Step 2: Run** `cargo test api::` — Expected: FAIL.
- [ ] **Step 3: Implement `src/api/models.rs` and `src/api/mod.rs`.**
- [ ] **Step 4: Run** `cargo test api::` — Expected: PASS.
- [ ] **Step 5: Commit** — `git commit -am "feat: modelos Tidal y núcleo del ApiClient con renovación y reintento"`.

---

### Task 5: Catalog read endpoints + parsers with fixtures

**Files:**
- Create: `src/api/tracks.rs`, `src/api/albums.rs`, `src/api/artists.rs`, `src/api/playlists.rs`, `src/api/mixes.rs`, `src/api/search.rs`, `src/api/radio.rs`
- Modify: `src/api/mod.rs` (module declarations + `pub use`)

**Interfaces:**
- Consumes: `ApiClient` core helpers, `models::*`.
- Produces (all `impl ApiClient`, all return `Result<T, ApiError>`):
```rust
// tracks.rs
pub async fn get_favorite_tracks(&self) -> Result<Vec<Track>, ApiError>;
pub async fn get_track_details(&self, track_id: u64) -> Result<(Track, Option<String>), ApiError>; // (track, cover_url)
pub async fn get_track_lyrics(&self, track_id: u64) -> Result<LyricsResponse, ApiError>;             // 404 → empty LyricsResponse
// albums.rs
pub async fn get_favorite_albums(&self) -> Result<Vec<Album>, ApiError>;
pub async fn get_album(&self, album_id: u64) -> Result<(Album, Option<String>), ApiError>;            // (album, cover_url)
pub async fn get_album_tracks(&self, album_id: u64) -> Result<Vec<Track>, ApiError>;
// artists.rs
pub async fn get_favorite_artists(&self) -> Result<Vec<Artist>, ApiError>;
pub async fn get_artist_profile(&self, artist_id: u64) -> Result<ArtistProfile, ApiError>;
pub async fn get_artist_top_tracks(&self, artist_id: u64) -> Result<Vec<Track>, ApiError>;
pub async fn get_artist_albums(&self, artist_id: u64, kind: AlbumKind) -> Result<Vec<Album>, ApiError>;
pub async fn get_artist_bio(&self, artist_id: u64) -> Result<String, ApiError>;                      // empty string when absent
// playlists.rs
pub async fn get_user_playlists(&self) -> Result<Vec<Playlist>, ApiError>;                           // paginates all pages
pub async fn get_owned_playlist_ids(&self) -> Result<HashSet<String>, ApiError>;
pub async fn get_playlist(&self, uuid: &str) -> Result<Playlist, ApiError>;
pub async fn get_playlist_tracks(&self, uuid: &str, next: Option<&str>) -> Result<PlaylistPage, ApiError>;
// mixes.rs
pub async fn get_daily_mixes(&self) -> Result<Vec<Playlist>, ApiError>;
pub async fn get_discovery_mixes(&self) -> Result<Vec<Playlist>, ApiError>;
pub async fn get_new_release_mixes(&self) -> Result<Vec<Playlist>, ApiError>;
pub async fn get_mix_tracks(&self, mix_id: &str) -> Result<PlaylistPage, ApiError>;
// search.rs
pub async fn search_tracks(&self, query: &str, next: Option<&str>) -> Result<SearchPage<Track>, ApiError>;
pub async fn search_albums(&self, query: &str, next: Option<&str>) -> Result<SearchPage<Album>, ApiError>;
pub async fn search_artists(&self, query: &str, next: Option<&str>) -> Result<SearchPage<Artist>, ApiError>;
pub async fn search_playlists(&self, query: &str, next: Option<&str>) -> Result<SearchPage<Playlist>, ApiError>;
// radio.rs
pub async fn get_track_radio(&self, track_id: u64) -> Result<Vec<Track>, ApiError>;
pub async fn get_artist_radio(&self, artist_id: u64) -> Result<Vec<Track>, ApiError>;
```
- Endpoints/parsers: port from Riptide `src/api/client/{tracks,albums,artists,playlists,mixes,search,radio}.rs` (see spec §5.7 table): v2 JSON:API `data`/`included`/`links.meta.nextCursor`; populate `added_at` from `meta.addedAt`, `playlist_item_id` from `meta.itemId`, `track_number`/`disc_number` from `attributes.trackNumber`/`discNumber` (or `volumeNumber`), cover ids from included `artworks`/`coverArt` (prefer still image over animated video), `Album.album_type` from attributes/type filters for artist EPs/singles. Pagination helper follows `links` next cursor until exhausted for favorites/playlists/owned ids.
- [ ] **Step 1: Write failing fixture tests** for each module using trimmed JSON string fixtures (copy shapes from Riptide tests/scripts or captured responses):
  - tracks: `favorite_tracks_parses_items_added_at_and_item_ids`, `favorite_tracks_follows_next_cursor_pages`, `track_details_picks_still_cover_over_animated`, `lyrics_parses_subtitles_and_plain_and_404_is_empty`, `parsers_tolerate_missing_and_null_fields` (null `mediaMetadata`, missing `duration`, missing `artists`, null `included`) — Review Focus #1
  - albums: `favorite_albums_parses`, `album_details_and_tracks_parse_with_numbers`
  - artists: `favorite_artists_parse`, `artist_profile_parses_picture`, `artist_albums_filters_kind`, `artist_bio_extracts_text_and_missing_is_empty`
  - playlists: `user_playlists_paginate_and_parse_types`, `owned_ids_parse`, `playlist_and_tracks_parse_with_next_and_description`
  - mixes: `daily_discovery_and_new_release_mixes_parse`, `mix_tracks_parse_as_playlist_page`
  - search: `search_tracks_albums_artists_playlists_parse_with_next_cursor`
  - radio: `track_and_artist_radio_parse_tracks`
- [ ] **Step 2: Run** `cargo test api::` — Expected: FAIL (unimplemented methods).
- [ ] **Step 3: Implement the read modules** (wiremock tests assert method, path, key query params like `countryCode`, `include`, `locale=en-US` where relevant).
- [ ] **Step 4: Run** `cargo test api::` — Expected: PASS.
- [ ] **Step 5: Commit** — `git commit -am "feat: endpoints de lectura de catálogo, búsqueda, mixes y radio con fixtures"`.

---

### Task 6: Catalog mutations + streaming resolver

**Files:**
- Modify: `src/api/{tracks,albums,artists,playlists}.rs`
- Create: `src/api/streaming.rs`
- Modify: `src/api/mod.rs` (`mod streaming;`)

**Interfaces:**
- Produces:
```rust
// tracks.rs
pub async fn set_favorite_track(&self, track_id: u64, favorite: bool) -> Result<(), ApiError>;
// albums.rs
pub async fn set_favorite_album(&self, album_id: u64, favorite: bool) -> Result<(), ApiError>;
// artists.rs
pub async fn set_follow_artist(&self, artist_id: u64, follow: bool) -> Result<(), ApiError>;
// playlists.rs
pub async fn create_playlist(&self, name: &str) -> Result<Playlist, ApiError>;
pub async fn rename_playlist(&self, uuid: &str, name: &str) -> Result<(), ApiError>;
pub async fn delete_playlist(&self, uuid: &str) -> Result<(), ApiError>;
pub async fn add_to_playlist(&self, uuid: &str, track_id: u64) -> Result<AddOutcome, ApiError>;
pub async fn remove_from_playlist(&self, uuid: &str, track_id: u64, item_id: &str) -> Result<(), ApiError>;
pub async fn move_in_playlist(&self, uuid: &str, track_id: u64, item_id: &str, before_item_id: Option<&str>) -> Result<(), ApiError>;
pub async fn set_playlist_saved(&self, uuid: &str, saved: bool) -> Result<(), ApiError>;
// streaming.rs
pub async fn resolve_stream(&self, track_id: u64, quality: QualityPref) -> Result<StreamInfo, ApiError>;
```
- Mutation requests/body shapes ported from Riptide `src/api/client/{tracks,albums,artists,playlists}.rs` (favorites: `POST/DELETE userCollectionTracks/me/relationships/items` style JSON:API bodies; follow: `userCollectionArtists/me/relationships/items`; playlists: `POST /playlists` body `{"data":{"type":"playlists","attributes":{"name":name,"description":"","accessType":"UNLISTED"}}}`; add: `POST /playlists/{uuid}/relationships/items` `{"data":[{"id":"<track_id>","type":"tracks"}]}` response parsed into `AddOutcome`; remove: `DELETE` same path with body built from track id + item id; move: `PATCH` same path with `before_item_id`; rename: `PATCH /playlists/{uuid}`; delete: `DELETE /playlists/{uuid}`; save/remove: `POST/DELETE userCollectionPlaylists/me/relationships/items`).
- `resolve_stream` behavior (spec §5.5, reference Riptide `streaming.rs`):
  - Tiers: `LosslessPreferred` → try `LOSSLESS` then `HIGH`; `High` → `HIGH` only.
  - Request `GET {v1}/tracks/{id}/playbackinfopostpaywall` with Bearer + query `countryCode`, `audioquality=<tier>`, `playbackmode=STREAM`, `assetpresentation=FULL`, `immersiveaudio=false`, plus `sessionId` when present.
  - 403 → next tier; 401 → one refresh+retry (reuse core helper behavior); other non-2xx → `Api` error; transport → `Transport`.
  - Response JSON: `manifest` (base64), `manifestMimeType`, optional `bitDepth`, `sampleRate`. Decode base64; require `manifestMimeType == "application/vnd.tidal.bts"`; parse `{ "codecs": String, "encryptionType"?: String, "urls": [String] }`.
  - `LOSSLESS` tier accepts only `codecs == "flac"` with non-empty urls and `encryptionType` absent or `"NONE"` → `StreamInfo { urls, codec: Flac, tier: Lossless, delivered { bit_depth, sample_rate } }`; otherwise skip tier.
  - `HIGH` tier accepts `codecs` starting with `mp4a` (AAC) with non-empty urls → `StreamInfo { urls: vec![urls[0]], codec: Aac, tier: High, delivered }`; otherwise skip/error.
  - `application/dash+xml` or any other MIME → skip tier (never decoded). If no tier yields a stream → `ApiError::Api { status: 403, message: "no stream available for track <id>" }` (or last error status).
- [ ] **Step 1: Write failing tests**:
  - mutations (wiremock): `favorite_track_album_follow_add_and_remove_request_shapes`, `playlist_create_rename_delete_request_shapes`, `add_to_playlist_returns_added_and_skipped`, `remove_and_move_playlist_item_include_item_ids`, `save_and_unsave_playlist_request_shapes`
  - streaming (wiremock): `lossless_bts_flac_single_url_returns_stream_info_with_query_params` (assert `audioquality=LOSSLESS`, `immersiveaudio=false`, `assetpresentation=FULL`, `playbackmode=STREAM`, `sessionId`), `lossless_multi_url_flac_keeps_all_urls_in_order`, `lossless_403_falls_back_to_high_aac`, `high_accepts_mp4a_and_keeps_first_url`, `dash_or_unknown_mime_skips_to_next_tier`, `lossless_non_flac_bts_skips_to_high`, `all_tiers_403_is_api_error_not_panic`, `pref_high_only_requests_high`, `stream_401_refreshes_once_and_retries`, `stream_transport_error_is_transport`
- [ ] **Step 2: Run** `cargo test api::` — Expected: FAIL.
- [ ] **Step 3: Implement mutations and `src/api/streaming.rs`** (helper `decode_bts_manifest(manifest_b64: &str) -> Result<BtsManifest, ApiError>` private + unit-testable).
- [ ] **Step 4: Run** `cargo test api::` — Expected: PASS.
- [ ] **Step 5: Commit** — `git commit -am "feat: mutaciones de catálogo y resolvedor de streams lossless/AAC"`.

---

### Task 7: API worker thread, login view and app shell

**Files:**
- Create: `src/api/worker.rs`, `src/ui/login.rs`, `src/ui/shell.rs` (sidebar + topbar + routing)
- Modify: `src/api/mod.rs` (`pub mod worker; pub use worker::*;`), `src/app.rs` (full App state skeleton), `src/ui/mod.rs`, `src/i18n.rs` (new keys), `src/main.rs`

**Interfaces:**
- Consumes: `ApiClient` methods (Tasks 4–6), `auth::*`, `config::*`, `i18n::*`.
- Produces:
```rust
// src/api/worker.rs
pub type RequestId = u64;

#[derive(Clone, Debug)]
pub enum ApiRequest {
    DailyMixes, DiscoveryMixes, NewReleaseMixes,
    Search { kind: SearchKind, query: String, next: Option<String> },
    FavoriteTracks, FavoriteAlbums, FavoriteArtists, UserPlaylists, OwnedPlaylistIds,
    Album { id: u64 }, AlbumTracks { id: u64 },
    Artist { id: u64 }, ArtistTopTracks { id: u64 }, ArtistAlbums { id: u64, kind: AlbumKind }, ArtistBio { id: u64 },
    Playlist { uuid: String }, PlaylistTracks { uuid: String, next: Option<String> }, MixTracks { mix_id: String },
    Lyrics { track_id: u64 },
    ResolveStream { track_id: u64, quality: QualityPref },
    RadioTrack { track_id: u64 }, RadioArtist { artist_id: u64 },
    SetFavoriteTrack { track_id: u64, favorite: bool },
    SetFavoriteAlbum { album_id: u64, favorite: bool },
    SetFollowArtist { artist_id: u64, follow: bool },
    CreatePlaylist { name: String }, RenamePlaylist { uuid: String, name: String }, DeletePlaylist { uuid: String },
    AddToPlaylist { uuid: String, track_id: u64 },
    RemoveFromPlaylist { uuid: String, track_id: u64, item_id: String },
    MovePlaylistItem { uuid: String, track_id: u64, item_id: String, before_item_id: Option<String> },
    SetPlaylistSaved { uuid: String, saved: bool },
}

#[derive(Clone, Debug)]
pub enum ApiPayload {
    Unit,
    Playlists(Vec<Playlist>), Tracks(Vec<Track>), Albums(Vec<Album>), Artists(Vec<Artist>),
    SearchTracks(SearchPage<Track>), SearchAlbums(SearchPage<Album>), SearchArtists(SearchPage<Artist>), SearchPlaylists(SearchPage<Playlist>),
    OwnedPlaylistIds(HashSet<String>),
    AlbumDetail { album: Album, cover: Option<String> },
    TrackDetail { track: Track, cover: Option<String> },
    ArtistProfile(ArtistProfile), Playlist(Playlist), PlaylistPage(PlaylistPage),
    Lyrics(LyricsResponse), Stream(StreamInfo), AddOutcome(AddOutcome),
}

#[derive(Debug)]
pub enum ApiEvent {
    LoginCode { user_code: String, url: String },
    LoginFinished(Result<(), String>), // Ok = authorized & client ready; Err = expired/denied/failed message
    TokensUpdated(TokenUpdate),
    SessionExpired(String),
    Response { id: RequestId, result: Result<ApiPayload, ApiError> },
}

#[derive(Clone, Debug)]
pub enum WorkerCmd {
    StartLogin, CancelLogin, SignOut,
    Request { id: RequestId, req: ApiRequest },
    Shutdown,
}

#[derive(Clone)]
pub struct ApiHandle { pub cmds: tokio::sync::mpsc::UnboundedSender<WorkerCmd> }
impl ApiHandle {
    pub fn request(&self, id: RequestId, req: ApiRequest);
    pub fn start_login(&self); pub fn cancel_login(&self); pub fn sign_out(&self); pub fn shutdown(&self);
}

pub fn spawn_api_worker(cfg: Config, ctx: egui::Context) -> (ApiHandle, tokio::sync::mpsc::UnboundedReceiver<ApiEvent>);
pub fn spawn_api_worker_with(cfg: Config, endpoints: Endpoints, ctx: egui::Context) -> (ApiHandle, tokio::sync::mpsc::UnboundedReceiver<ApiEvent>); // tests
```
- Worker behavior: dedicated OS thread with a multi-thread tokio runtime. Startup: if `cfg.refresh_token.is_some()` or `cfg.access_token.is_some()` → build `ApiClient` (token channel → forward `TokensUpdated`), call `access_token()` best-effort: `Rejected` → emit `SessionExpired`; `Transport` → leave client (offline) and continue; on success call `refresh_session_best_effort()`. On `StartLogin` (spawned task, cancellable via `CancelLogin` which aborts the task): `start_device_flow` → emit `LoginCode` → loop `poll_device_token` with interval sleep (`Pending` continue, `SlowDown(s)` update sleep, `Expired`/`AccessDenied`/`Failed` → `LoginFinished(Err(msg))`); `Authorized(tok)` → `apply_token` on stored cfg, `fetch_session`, `apply_session`, emit `TokensUpdated`, rebuild client, emit `LoginFinished(Ok(()))`. On `SignOut`: stop login task, drop client, emit no event (UI clears config). On `Request`: if no client → respond `Err(Unauthorized("not signed in"))`; spawn task per request calling the matching `ApiClient` method and mapping result into `ApiPayload`. Mapping rule: methods returning `()` → `Unit`; `create_playlist` → `Playlist`; `add_to_playlist` → `AddOutcome`; `get_playlist` → `Playlist`; `get_playlist_tracks`/`get_mix_tracks` → `PlaylistPage`; `get_track_details` → `TrackDetail`; `get_album` → `AlbumDetail`; `get_artist_profile` → `ArtistProfile`; `resolve_stream` → `Stream`; `get_track_lyrics` → `Lyrics`; the remaining reads map to their obvious `Tracks/Albums/Artists/Playlists/Search*/OwnedPlaylistIds(OwnedPlaylistIds)` variant. After every event send, call `ctx.request_repaint()`.

- App additions (in `src/app.rs`):
```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)] pub enum LibraryTab { Tracks, Albums, Artists, Playlists }
#[derive(Clone, Debug, PartialEq)]
pub enum View {
    Home, Search, Library(LibraryTab), Playlists, Downloads, Settings,
    Album(u64), Artist { id: u64, name: String }, Playlist { uuid: String, kind: PlaylistKind, title: String },
}
#[derive(Clone, Debug, PartialEq)]
pub enum LoginUiState { Idle, Requesting, Waiting { user_code: String, url: String }, Expired(String), Failed(String) }
pub enum PendingKind { /* extended by later tasks */ }

pub struct App {
    pub paths: Paths, pub config: Config, pub lang: Language, pub offline: bool,
    pub view: View, pub nav_stack: Vec<View>,
    pub api: ApiHandle, pub api_rx: tokio::sync::mpsc::UnboundedReceiver<ApiEvent>,
    pub next_request_id: RequestId, pub pending: HashMap<RequestId, PendingKind>,
    pub login: LoginUiState,
}
impl App {
    pub fn signed_in(&self) -> bool; // self.config.access_token.is_some() && self.config.refresh_token.is_some()
    pub fn send(&mut self, req: ApiRequest, kind: PendingKind) -> RequestId; // allocates id, inserts pending, sends via api.request
    pub fn open_view(&mut self, view: View); // pushes current view to nav_stack, sets view, triggers view-specific loads (stubs now)
    pub fn back(&mut self);                  // pops nav_stack
    pub fn save_config(&mut self);           // save_config(&paths, &config) + log error on failure
    pub fn set_language(&mut self, pref: LanguagePref); // updates config.prefs.language, lang, saves config
    pub fn handle_api_event(&mut self, ev: ApiEvent);   // central event handler, extended per task
    pub fn show_login(&mut self, ui: &mut egui::Ui);    // delegates to ui::login::show
}
```
- On `TokensUpdated(t)` merge non-None fields into `config`, save config. On `SessionExpired(msg)`: `config.clear_auth()`, save, clear `pending`, `login = Idle`, navigate Login area (logout path: `view` stays but shell shows login content when `!signed_in()` unless view is Downloads/Settings). On `LoginCode`: set `login = Waiting`, call `open::that(&url)` once. On `LoginFinished(Ok(()))`: `login = Idle`, `open_view(View::Home)` (replace, not push); triggers Home load later. On `LoginFinished(Err(msg))`: `login = Expired(msg)`.
- Shell (`src/ui/shell.rs`): left sidebar with logo + nav buttons (Inicio, Buscar, Biblioteca, Playlists, Descargas, Ajustes) using i18n; when `!signed_in()`: Home/Search/Library/Playlists buttons disabled, content shows Login view for any of those views, Descargas and Ajustes remain clickable with placeholder headings; top bar with Back button (if nav_stack non-empty) + view title; right placeholder panel; bottom placeholder bar. Login view (`src/ui/login.rs`): title, big `user_code`, URL text, button «Abrir en navegador» (`open::that(url)`), spinner + «Esperando autorización…», Cancel button (`api.cancel_login()`), on Expired/Failed shows message + «Reintentar» (`api.start_login()`), on Idle starts login automatically when Login view first shown (`api.start_login()`, state Requesting).
- [ ] **Step 1: Write failing worker tests** in `src/api/worker.rs` (wiremock):
  - `request_without_session_returns_unauthorized` (spawn with default Config, send `ApiRequest::FavoriteTracks`, expect `Response Err(Unauthorized)`)
  - `login_flow_emits_code_tokens_and_serves_requests` (mock device_authorization, token 200, sessions, then mock a GET for `FavoriteArtists`/`AlbumTracks`; send `StartLogin`, collect events until `LoginFinished(Ok)`, assert `TokensUpdated` and that a subsequent request returns `Ok`; uses `spawn_api_worker_with` pointing at mock server bases via `Endpoints { auth: server.uri()+"/oauth2", v1: server.uri()+"/v1", v2: server.uri()+"/v2" }` — wiremock paths configured accordingly)
  - `login_expired_reports_error_and_can_restart`
  - `sign_out_clears_client_and_requests_fail_unauthorized`
  - `startup_with_expired_access_token_refreshes_and_emits_tokens` (mock token + sessions; unexpired vs expired config cases)
- [ ] **Step 2: Run** `cargo test api::worker` — Expected: FAIL.
- [ ] **Step 3: Implement worker, app state, shell and login view**; add i18n keys for login/shell labels; in `main.rs` nothing extra (App::new spawns worker with `cc.egui_ctx.clone()`).
- [ ] **Step 4: Verify**: `cargo test` PASS; `cargo run --release` shows Login view when no config exists (use a temporary config dir if needed via env override? Not in spec: test by observing default `%APPDATA%` state) and sidebar enables Descargas/Ajustes.
- [ ] **Step 5: Commit** — `git commit -am "feat: worker de API, shell de la app y vista de login por dispositivo"`.

---

### Task 8: Playback queue state machine

**Files:**
- Create: `src/queue.rs`
- Modify: `src/main.rs` (`mod queue;`)

**Interfaces:**
- Consumes: `crate::config::RepeatMode`, `crate::api::models::Track`.
- Produces:
```rust
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct QueueTrack {
    pub id: u64, pub title: String, pub artists: String, pub album: String, pub album_id: Option<u64>,
    pub cover: Option<String>, pub duration: u32, pub quality_badge: Option<String>, pub playlist_item_id: Option<String>,
}
impl Default for QueueTrack;
impl From<&Track> for QueueTrack; // copies fields; artists = artist_names(); album = album_title(); album_id/cover; quality_badge = quality_badge().map(str::to_owned)

#[derive(Clone, Debug, PartialEq)]
pub enum NextAction { Play(QueueTrack), ReplayCurrent, Stop }
#[derive(Clone, Debug, PartialEq)]
pub enum PeekNext { Track(QueueTrack), ReplayCurrent, Stop }
#[derive(Clone, Debug, PartialEq)]
pub enum RemoveResult { Removed, CurrentAdvanced(QueueTrack), CurrentStopped }

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct QueueSnapshot { pub tracks: Vec<QueueTrack>, pub order: Vec<usize>, pub cursor: Option<usize>, pub shuffle: bool, pub repeat: RepeatMode }
impl Default for QueueSnapshot;

pub struct Queue { /* items, order, cursor, shuffle, repeat, rng */ }
impl Queue {
    pub fn new(shuffle: bool, repeat: RepeatMode) -> Self;
    pub fn with_rng(shuffle: bool, repeat: RepeatMode, rng: rand::rngs::StdRng) -> Self; // deterministic tests (add rand = "0.8" to Cargo.toml)
    pub fn play_now(&mut self, tracks: &[QueueTrack], start: usize) -> Option<QueueTrack>;
    pub fn enqueue(&mut self, tracks: &[QueueTrack]);
    pub fn play_next(&mut self, track: QueueTrack);
    pub fn toggle_shuffle(&mut self);
    pub fn set_repeat(&mut self, mode: RepeatMode);
    pub fn peek_next(&self, auto: bool) -> PeekNext;
    pub fn advance(&mut self, auto: bool) -> NextAction;
    pub fn previous(&mut self, position_secs: f64) -> NextAction;
    pub fn jump_to(&mut self, order_pos: usize) -> Option<QueueTrack>;
    pub fn remove_at(&mut self, order_pos: usize) -> RemoveResult;
    pub fn clear_upcoming(&mut self);
    pub fn move_order(&mut self, from: usize, to: usize);
    pub fn on_playback_failure(&mut self) -> NextAction; // like manual next, but Repeat Track advances and Repeat Queue does NOT wrap (never replays the failed track)
    pub fn snapshot(&self) -> QueueSnapshot;
    pub fn restore(snap: QueueSnapshot) -> Self; // invalid permutation/cursor/out-of-range → empty queue, never panic
    pub fn current(&self) -> Option<&QueueTrack>;
    pub fn current_order_index(&self) -> Option<usize>;
    pub fn playback_order(&self) -> Vec<&QueueTrack>; // current order of all entries
    pub fn upcoming(&self) -> Vec<&QueueTrack>;       // entries after cursor in playback order
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn shuffle_enabled(&self) -> bool;
    pub fn repeat_mode(&self) -> RepeatMode;
}
```
- Exact semantics (normative):
  - `order` is a permutation of `0..items.len()`; `cursor` is an index into `order` (`None` = stopped/no current).
  - `play_now(tracks, start)`: replaces queue; empty or `start >= len` clears and returns `None`. Identity order → `cursor = Some(start)`. Shuffle on → `order[0] = start` and the rest is a shuffled permutation of the remaining canonical indices; `cursor = Some(0)`; returns current clone.
  - `enqueue`: appends canonical items; identity appends to `order`; shuffle appends the new indices shuffled among themselves at the end. Does not change cursor.
  - `play_next(track)`: appends canonical item and inserts its index at `cursor+1` in `order` (if cursor `None`: inserts at `order[0]`, cursor stays `None`).
  - `toggle_shuffle`: off→on keeps `order[..=cursor]` fixed and shuffles `order[cursor+1..]` (cursor `None` shuffles whole order); on→off restores `order = 0..len` and sets `cursor = Some(canonical_index_of_current)` if there was a current.
  - `peek_next(auto)` / `advance(auto)`: auto && repeat==Track → ReplayCurrent (cursor unchanged); else if next exists in `order` → play it (cursor+1); else if repeat==Queue and non-empty → wrap to `order[0]`; else Stop (advance sets cursor `None`); `peek_next` never mutates.
  - `previous(pos)`: `pos > 3.0` → ReplayCurrent; else cursor>0 → previous item; else → ReplayCurrent (restart current) or Stop if no current.
  - `on_playback_failure()`: if repeat==Track treat as Off for this call; advance to next if exists; at end → Stop (even with Repeat Queue); never returns ReplayCurrent.
  - `jump_to(order_pos)`: valid → sets cursor and returns clone; invalid → `None`, cursor unchanged.
  - `remove_at(order_pos)`: removes canonical item + fixes order/cursor. Removing the current entry: if a next entry exists at the same position → `CurrentAdvanced(next track)`; else if repeat==Queue and queue non-empty → cursor `Some(0)` → `CurrentAdvanced(first)`; else cursor `None` → `CurrentStopped`. Removing non-current → `Removed` with cursor adjusted if removal was before it.
  - `clear_upcoming()`: removes all entries after cursor from `order` and `items`; no-op when cursor `None`.
  - `move_order(from, to)`: permutes `order`; cursor follows the same canonical item it pointed at. Out-of-range indices → no-op.
  - `restore`: if `order` is not a valid permutation of `0..tracks.len()` or `cursor >= Some(order.len())` or `cursor.is_some()` with empty order → empty queue (shuffle/repeat preserved).
- [ ] **Step 1: Write failing tests** in `src/queue.rs` covering every semantic above:
  `play_now_replaces_and_selects_start`, `advance_walks_order_and_stops_at_end_without_repeat`, `repeat_track_replays_on_auto_only_manual_advances`, `repeat_queue_wraps_at_end`, `previous_restarts_after_three_seconds_and_goes_back_before`, `play_next_inserts_right_after_current`, `enqueue_appends_without_changing_current`, `shuffle_keeps_current_shuffles_future_and_toggle_off_restores_order` (seeded rng), `move_order_keeps_current_attached`, `remove_at_before_after_current_and_wrap_cases`, `clear_upcoming_drops_only_future`, `peek_next_matches_advance_for_all_modes`, `failure_advances_without_replay_or_wrap` (Review Focus #2), `snapshot_roundtrip_and_invalid_snapshot_is_empty`, `jump_to_out_of_range_is_none`, `on_playback_failure_at_last_track_stops`.
- [ ] **Step 2: Run** `cargo test queue` — Expected: FAIL.
- [ ] **Step 3: Implement `src/queue.rs`** (`rand = "0.8"` added to Cargo.toml).
- [ ] **Step 4: Run** `cargo test queue` — Expected: PASS.
- [ ] **Step 5: Commit** — `git commit -am "feat: máquina de estados de cola con shuffle, repeat, fallos y snapshot"`.

---

### Task 9: mpv player worker + local manifest server

**Files:**
- Create: `src/player/mod.rs`, `src/player/mpv.rs`, `src/player/manifest.rs`
- Modify: `src/main.rs` (`mod player;`)

**Interfaces:**
- Consumes: `api::models::{StreamInfo, StreamCodec}`.
- Produces:
```rust
// src/player/mod.rs
#[derive(Clone, Debug)]
pub enum PlaySource { Stream(StreamInfo), Local(std::path::PathBuf) }

#[derive(Debug)]
pub enum PlayerCmd {
    Play { track_id: u64, source: PlaySource },
    SetNext { track_id: u64, source: PlaySource },
    ClearNext,
    TogglePause, SetPaused(bool), Seek(f64), ChangeVolume(i8), SetVolume(u8), Stop, Shutdown,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PlayerEvent {
    Unavailable(String),   // mpv missing / failed to launch / pipe never appeared
    Started,               // file-loaded
    TrackEnded,            // end-file with reason == "eof"
    Position(f64), Duration(f64), Paused(bool), SampleRate(u32), Codec(String), Volume(u8),
    Error(String),         // mpv died / IPC broke
}

#[derive(Clone)]
pub struct PlayerHandle { pub cmds: tokio::sync::mpsc::UnboundedSender<PlayerCmd> }
impl PlayerHandle {
    pub fn shutdown_blocking(&self, timeout: std::time::Duration); // sends Shutdown and waits for ack (worker kills mpv, removes manifests)
}
pub fn spawn_player(cache_dir: std::path::PathBuf, ctx: egui::Context) -> (PlayerHandle, tokio::sync::mpsc::UnboundedReceiver<PlayerEvent>);
pub fn spawn_player_with_mpv(mpv: PathBuf, pipe_connect_timeout: std::time::Duration, cache_dir: PathBuf, ctx: egui::Context) -> (PlayerHandle, tokio::sync::mpsc::UnboundedReceiver<PlayerEvent>); // spawn_player finds mpv then delegates; tests inject a missing path or short timeout
```
- `src/player/mpv.rs`:
  - `pub fn find_mpv() -> Option<PathBuf>` and testable `pub(crate) fn find_mpv_in(exe_dir: &Path, local_app_data: Option<&Path>, path_var: Option<&OsStr>) -> Option<PathBuf>`: order `<exe_dir>\mpv\mpv.exe`, `<exe_dir>\mpv.exe`, `<local_app_data>\tidal-desktop\mpv\mpv.exe`, directories of `PATH` (`mpv.exe`).
  - Pipe name `\\.\pipe\tidal-desktop-mpv-{pid}`; `pub(crate) async fn connect_pipe(pipe: &str, total_timeout: Duration) -> Result<tokio::net::windows::named_pipe::NamedPipeClient, String>` polling `ClientOptions::new().open(pipe)` every 100 ms (use `#[cfg(windows)]` module).
  - Launch args (exact, one per arg): `--no-video`, `--idle=yes`, `--keep-open=no`, `--input-ipc-server=<pipe>`, `--really-quiet`, `--prefetch-playlist=yes`, `--load-scripts=no`, `--volume-max=100`, `--cache=yes`, `--demuxer-max-bytes=150MiB`, `--demuxer-readahead-secs=60`, `--force-window=no`, `--audio-display=no`, `--osc=no`; stdout/stderr/stdin null. First `SetVolume(prefs volume)` handled by app via command after spawn.
  - JSON-lines IPC: commands `{"command":["loadfile",uri,"replace"]}`, `["loadfile",uri,"append"]`, `["playlist-clear"]`, `["cycle","pause"]`, `["set_property","pause",bool]`, `["seek",secs,"absolute"]`, `["add","volume",n]`, `["set_property","volume",n]`, `["stop"]`, `["get_property",prop,"request_id",n]`; property ids 1=`time-pos`, 2=`duration`, 3=`pause`, 4=`audio-params`, 5=`audio-codec`, 6=`volume`. Events: `file-loaded`→`Started`; `end-file` with `reason=="eof"`→`TrackEnded` (other reasons ignored). Parsing helper `pub(crate) fn parse_ipc_line(line: &str) -> Option<PlayerEvent>` pure + unit-tested.
  - Polling: every 500 ms send the 6 property queries only when `active == true && !paused`; commands `TogglePause`/`SetPaused`/`Seek` immediately query `pause`/`time-pos` so UI gets fast feedback; `Play`/`Stop` reset paused state. `SetNext` sends `playlist-clear` then `loadfile <uri> append` (replaces any queued next); `ClearNext` sends `playlist-clear`. `Play` sends `loadfile <uri> replace` then `set_property pause false`.
  - If mpv process exits/pipe EOF → `Error("mpv closed unexpectedly")`; the next `Play` command attempts to relaunch mpv + reconnect once (if relaunch fails → `Unavailable`).
- `src/player/manifest.rs`:
  - `pub fn build_flac_m3u8(segment_urls: &[String]) -> String` (`#EXTM3U\n#EXT-X-VERSION:3\n`, each url preceded by `#EXTINF:10.0,`, ends `#EXT-X-ENDLIST\n`).
  - `pub struct ManifestServer` with `pub fn start(cache_dir: PathBuf) -> anyhow::Result<Self>` (binds `TcpListener` 127.0.0.1:0, tokio task serving `GET /{track_id}.m3u8` with `application/vnd.apple.mpegurl`, 404 otherwise), `pub fn register(&self, track_id: u64, urls: &[String]) -> String` (writes `cache_dir/manifests/<track_id>.m3u8` via `atomic_write`? plain write is fine, stores content in shared map, returns `http://127.0.0.1:<port>/<track_id>.m3u8`), `pub fn cleanup(&self)` (removes manifest files created by this server), `pub fn port(&self) -> u16`.
  - `pub fn resolve_playable_uri(track_id: u64, stream: &StreamInfo, manifests: &ManifestServer) -> String`: `stream.urls.len() == 1` → `urls[0].clone()`; else (FLAC multipart) → `manifests.register(track_id, &stream.urls)`. `PlaySource::Local(path)` → `path.to_string_lossy().into_owned()`.
- [ ] **Step 1: Write failing tests** in `src/player/mpv.rs` / `manifest.rs`:
  - `find_mpv_in_prefers_exe_dir_then_localappdata_then_path` (temp dirs + fake files)
  - `parse_ipc_line_maps_events_and_property_ids` (file-loaded, end-file eof vs stop/pause, request ids 1–6 including audio-params samplerate, malformed JSON → None)
  - `connect_pipe_times_out_when_pipe_absent` (random pipe name, 300 ms timeout → Err)
  - `spawn_with_missing_binary_emits_unavailable` (spawn worker with explicit missing mpv path via `pub(crate) fn spawn_player_with_mpv(mpv: PathBuf, ...)`, Play → `Unavailable` within 2 s)
  - `m3u8_contains_all_segments_in_order`
  - `manifest_server_serves_registered_playlist_and_404s_unknown` (register 2 URLs, GET via reqwest → same text; cleanup removes file)
  - `resolve_playable_uri_uses_direct_url_for_single_and_server_for_multipart`
  - optional `plays_local_wav_through_real_mpv_and_reports_started_then_ended` (skip early if `find_mpv()` is None; generate a 0.3 s silent mono 8 kHz WAV in tempdir; expect `Started` then `TrackEnded` within 10 s)
- [ ] **Step 2: Run** `cargo test player::` — Expected: FAIL.
- [ ] **Step 3: Implement `mpv.rs`, `manifest.rs`, `mod.rs`** (worker owns tokio runtime on its own thread; owns `ManifestServer`; shutdown ack via `tokio::sync::oneshot` triggered after killing child + manifest cleanup; worker thread exits when channel closed/shutdown).
- [ ] **Step 4: Run** `cargo test player::` — Expected: PASS (optional integration test runs if mpv present in `vendor\mpv` or PATH).
- [ ] **Step 5: Commit** — `git commit -am "feat: worker de mpv por named pipe y servidor local de manifiestos FLAC"`.

---

### Task 10: Playback controller, now-playing bar, session persistence

**Files:**
- Create: `src/session.rs`, `src/ui/now_playing.rs`
- Modify: `src/app.rs` (playback state + event handling), `src/ui/mod.rs` (bottom bar), `src/i18n.rs`, `src/main.rs` (`mod session;`)

**Interfaces:**
- Consumes: `player::{spawn_player, PlayerHandle, PlayerCmd, PlayerEvent, PlaySource}`, `queue::{Queue, QueueTrack, QueueSnapshot, NextAction, PeekNext, RemoveResult}`, `api::worker::{ApiRequest, ApiPayload, ApiEvent}`, `config::{RepeatMode, QualityPref}`.
- Produces:
```rust
// src/session.rs
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionFile { pub queue: QueueSnapshot, pub position_secs: f64 }
pub fn load_session(paths: &Paths) -> SessionFile; // missing/corrupt → default + quarantine corrupt
pub fn save_session(paths: &Paths, s: &SessionFile) -> anyhow::Result<()>; // atomic_write

// src/ui/now_playing.rs
pub fn format_time(secs: f64) -> String; // "m:ss" or "h:mm:ss" when >= 3600
pub fn interpolated_position(base: f64, elapsed_secs: f64, playing: bool, duration: f64) -> f64; // clamps to [0, duration]
pub fn show(ui: &mut egui::Ui, app: &mut App);

// src/app.rs additions
#[derive(Clone, Debug, PartialEq)]
pub enum PlaybackStatus { Stopped, Loading, Playing, Paused, Error(String) }
pub struct PlaybackUi {
    pub status: PlaybackStatus, pub track: Option<QueueTrack>, pub quality: Option<StreamInfo>,
    pub position_base: f64, pub position_at: Option<std::time::Instant>, pub duration: f64, pub volume: u8,
    pub prefetched: Option<(u64, StreamInfo)>, pub current_source: Option<PlaySource>,
    pub resume_at: Option<f64>, pub consecutive_failures: u8,
    pub play_request: Option<(RequestId, u64)>,   // in-flight ResolveStream for PlayNow (request id, track id)
    pub prefetch_request: Option<(RequestId, u64)>, // in-flight ResolveStream for prefetch
}
// src/app.rs free function (pure, tested)
pub fn on_stream_failure(queue: &mut Queue, consecutive_failures: &mut u8) -> NextAction;
// increments consecutive_failures; if it reaches 5 → return NextAction::Stop (caller resets counter after stopping); else return queue.on_playback_failure()
pub enum PendingKind { /* existing */ PlayNow { track_id: u64 }, PrefetchNext { track_id: u64 }, /* extended later */ }
impl App {
    pub fn play_now(&mut self, tracks: &[Track], start: usize, shuffle: bool); // converts, queue.play_now, toggle shuffle if requested & differs, starts first track
    pub fn enqueue_tracks(&mut self, tracks: &[Track]); // queue.enqueue, prefetch refresh
    pub fn play_next_track(&mut self, track: &Track);  // queue.play_next, prefetch refresh
    pub fn start_track(&mut self, track: QueueTrack);  // resolve stream or local, sets Loading, sends ResolveStream/Play
    pub fn toggle_play_pause(&mut self);
    pub fn next_manual(&mut self); pub fn previous_manual(&mut self);
    pub fn seek_to(&mut self, secs: f64);
    pub fn toggle_shuffle_pref(&mut self); pub fn cycle_repeat_pref(&mut self);
    pub fn update_prefetch(&mut self); // inspects queue.peek_next(true), resolves next track if needed, sends SetNext/ClearNext, updates self.playback.prefetched
    pub fn current_position(&self) -> f64; // base + elapsed if Playing, clamped
}
```
- Normative playback algorithm:
  - `start_track(t)`: set `playback.track = Some(t.clone())`, status Loading, clear prefetched, `current_source = None`, `position_base = 0`, `resume_at = None`. Increment a `generation: u64` counter and store it with pending ids; if a download entry exists (added Task 19; for now `downloads_lookup` returns None) use `PlaySource::Local(path)` immediately via `PlayerCmd::Play`; otherwise send `ApiRequest::ResolveStream { track_id, quality: config.prefs.quality_pref }` with `PendingKind::PlayNow { track_id }`.
  - When `Response { id, result }` matches the current `play_now_request` id and `track_id == current track`: `Ok(ApiPayload::Stream(s))` → `playback.quality = Some(s.clone())`, `current_source = Some(PlaySource::Stream(s.clone()))`, send `PlayerCmd::Play { track_id, source }`, `playback.position_base = 0`, `position_at = None`; when `Started` arrives → status Playing, `position_at = Some(now)`, `consecutive_failures = 0`, call `update_prefetch()`, request lyrics (Task 17) and SMTC (Task 21). If `resume_at = Some(pos)` → send `PlayerCmd::Seek(pos)` upon `Started` and clear.
  - Error resolving current track (`Err(_)`): toast error; action = `on_stream_failure(&mut queue, &mut playback.consecutive_failures)`; `Play(t)` → `start_track(t)`; `ReplayCurrent` → resend cached source if any else Stop; `Stop` → send `PlayerCmd::Stop`, status Stopped, reset `consecutive_failures = 0`.
  - `update_prefetch()`: first `player.SetNext/ClearNext` state reset; match `queue.peek_next(true)`: `Track(t)` → if `playback.quality` exists and t.id == current track id (only possible via wrap to same id? avoid) still resolve; send `ResolveStream` with `PendingKind::PrefetchNext { track_id: t.id }` unless already prefetched with same id and request in flight; `ReplayCurrent` or `Stop` → send `PlayerCmd::ClearNext`, `prefetched = None`.
  - Prefetch response `Ok(Stream(s))`: if `queue.peek_next(true) == PeekNext::Track(t)` with `t.id == track_id` → send `PlayerCmd::SetNext { track_id, source }`, `playback.prefetched = Some((track_id, s))`; else ignore (stale). `Err(_)` → leave prefetched `None` (on TrackEnded app resolves next itself).
  - `PlayerEvent::TrackEnded`: look at `queue.peek_next(true)`:
    - `PeekNext::ReplayCurrent` → advance queue (no cursor change) and resend `PlayerCmd::Play` with `current_source` cached (reuse quality), reset position, status Loading until Started.
    - `PeekNext::Track(t)` with `playback.prefetched == Some((t.id, stream))` → mpv already has it queued and is gaplessly starting it: `let act = queue.advance(true)`; move `prefetched` stream into `quality`/`current_source` for t (set position 0, Started will follow from mpv; set status Playing / position_at now to keep UI responsive), clear `prefetched`, call `update_prefetch()`.
    - `PeekNext::Track(t)` without matching prefetch → `queue.advance(true)` (returns Play(t)) → `start_track(t)` (fresh resolve).
    - `PeekNext::Stop` → `queue.advance(true)` (stops), `player.Stop`, status Stopped.
  - `next_manual()`: action = `queue.advance(false)`; `Play(t)` → `start_track(t)`; `Stop` → player Stop + status Stopped + `prefetched = None`; `update_prefetch()` not needed because start_track does it (Stop path clear next). `previous_manual()`: `queue.previous(current_position())` → same mapping.
  - `toggle_play_pause()`: status Playing → `TogglePause` (status updates on `Paused(true)` event via immediate query); Paused → `TogglePause`; Stopped + queue.current Some(t) (restored session) → `start_track(t.clone())` (with `resume_at` already set from restore); Loading → ignore.
  - `seek_to(secs)`: clamp to duration; if status Playing/Paused and current_source exists → `PlayerCmd::Seek(secs)`, set `position_base = secs`, `position_at = Some(now if Playing)`.
  - `toggle_shuffle_pref()`: `queue.toggle_shuffle()`; persist `config.prefs.shuffle`; `update_prefetch()` (next may change; also `SetNext` must replace mpv queue → `update_prefetch` handles by resolving new next; if `ReplayCurrent`/Stop sends ClearNext first). Wait: if new next required and old prefetched existed, before resolving send `ClearNext` so mpv drops old queued entry — implement inside `update_prefetch` when target differs from `prefetched`. Normative: `update_prefetch` computes desired next; if desired is Track(t) and `prefetched` matches t → no-op; otherwise send `ClearNext` and clear prefetched; for Track(t) send resolve/prefetch; ReplayCurrent/Stop → nothing more.
  - `cycle_repeat_pref()`: Off→Queue→Track→Off; `queue.set_repeat`; persist; `update_prefetch()`.
  - `PlayerEvent` handling: `Started` → if status was Loading → Playing + position_at now; if `resume_at` Some(pos) → Seek(pos) + position_base=pos + clear. `Paused(b)` → if track active: status = if b Paused else Playing; `position_at = Some(now)`; `Position(p)` → `position_base = p`, `position_at = Some(now)`; `Duration(d)` → duration = d; `Volume(v)` → playback.volume = v (and prefs.volume = v at save); `Error(msg)` / `Unavailable(msg)` → status Error(msg); toast; `Unavailable` also shows mpv missing guidance (text from i18n `mpv_missing_title/body` for missing case).
  - Session restore at startup (App::new / first update): `let s = load_session(&paths); queue = Queue::restore(s.queue)` with initial shuffle/repeat from config prefs applied? Snapshot already contains shuffle/repeat; sync `config.prefs.shuffle/repeat` from queue state if snapshot non-empty; if `queue.current()` Some(t): `playback.track = Some(t.clone())`, `status = Paused`, `position_base = s.position_secs`, `resume_at = Some(s.position_secs)` (only if > 1.0), `duration = t.duration as f64`, `volume = config.prefs.volume`; volume applied to mpv with `SetVolume` after spawn. Queue snapshot `Order`/`cursor` restored.
  - Autosave: in `App::update`, every 10 s while `session_dirty` → `save_session(paths, &SessionFile { queue: queue.snapshot(), position_secs: current_position() })`; also on exit (Task 21 `on_exit`).
  - Volume: slider 0–100 → `PlayerCmd::SetVolume(v)`; `config.prefs.volume = v`; mute button toggles between 0 and previous non-zero.
- Now-playing bar UI (`src/ui/now_playing.rs`): full-width bottom panel (~96 px) using theme colors; left: 64×64 cover placeholder (rounded rect with first letter until Task 11 replaces with real cover via `CoverCache`), title + artist + album (click opens Album/Artist via `app.open_view`), heart button for current track → `SetFavoriteTrack` (favorite state from Task 12 favorites map, optional then); center: shuffle toggle, previous, play/pause (symbol ▶/⏸/spinner when Loading), next, repeat cycle (Off/Queue/Track distinct icons), progress slider (drag → `seek_to`), `format_time(current)` / `format_time(duration)`; right: quality badge from `playback.quality`: FLAC → `"FLAC {bit_depth}-bit · {sample_rate/1000} kHz"`, AAC → `"AAC 320"` (localized template keys `quality_flac`, `quality_aac`), volume mute button + slider, queue toggle button, lyrics toggle button (both toggle `config.prefs.queue_panel_open` / set `right_panel_tab`; panel content is placeholder until Task 17). Disabled/dim controls when no track. Progress updates use `ctx.request_repaint_after(Duration::from_millis(250))` only when status is Playing.
- i18n keys to add: `play`, `pause`, `previous`, `next`, `shuffle`, `repeat`, `repeat_off`, `repeat_queue`, `repeat_track`, `mute`, `queue`, `lyrics`, `now_playing_empty`, `quality_flac`, `quality_aac`, `playback_error`, `stream_error`.
- [ ] **Step 1: Write failing tests**: `session.rs` (`session_roundtrip_and_corrupt_session_is_quarantined`); `now_playing.rs` (`format_time_cases`, `interpolated_position_clamps_and_freezes_when_paused`); `app.rs` (`stream_failures_advance_then_stop_after_five` — uses `on_stream_failure` with a 7-track queue: after 5 failures returns `Stop` and never replays/wraps).
- [ ] **Step 2: Run** `cargo test session now_playing` — Expected: FAIL.
- [ ] **Step 3: Implement `session.rs`, playback state/handlers in `app.rs`, `ui/now_playing.rs`**, spawn player in `App::new` with `ctx`, send initial `SetVolume(config.prefs.volume)`, wire bottom bar in `ui/mod.rs`.
- [ ] **Step 4: Verify**: `cargo test` PASS; `cargo run --release`: log in, search/open an album only after Task 12/14 exists — for this task verify by manual code path not UI? Provide a temporary dev-only smoke: none. Manual smoke deferred; compile + tests must pass.
- [ ] **Step 5: Commit** — `git commit -am "feat: controlador de reproducción, barra now playing y persistencia de sesión"`.

---

### Task 11: Cover art disk cache

**Files:**
- Create: `src/covers.rs`
- Modify: `src/main.rs` (`mod covers;`), `src/app.rs` (own `CoverCache`), `src/ui/now_playing.rs` (render real cover), `src/ui/widgets.rs`? (created Task 12; here add helper `pub fn cover_image(app: &mut App, cover: &str, size: CoverSize, px: f32) -> egui::Image` in `src/ui/widgets.rs`)

**Interfaces:**
- Consumes: `config::Paths::covers_dir`, `api::models::cover_art_url`.
- Produces:
```rust
// src/covers.rs
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoverSize { Thumb, Large }
impl CoverSize { pub fn px(self) -> u32; /* 320 | 640 */ }

pub fn cache_file_name(cover: &str, size: CoverSize) -> String; // stable, filename-safe, ends ".jpg"; derived from cover id or URL hash-like sanitized tail
pub struct CoverCache { /* dir, pending set, tx */ }
impl CoverCache {
    pub fn new(cache_dir: PathBuf, ctx: egui::Context) -> Self; // creates dir, spawns background fetch thread (current-thread tokio runtime, reqwest client, max 6 concurrent fetches via semaphore)
    pub fn get(&self, cover: &str, size: CoverSize) -> Option<PathBuf>; // Some(path) if file exists on disk; else queue download (dedup) and return None
    pub fn cache_dir(&self) -> &Path;
    pub fn cache_size_bytes(&self) -> u64; // recursive sum of files
    pub fn clear(&self) -> anyhow::Result<()>; // delete cached cover files, keep directory
    pub fn cover_path(&self, cover: &str, size: CoverSize) -> PathBuf; // dir.join(cache_file_name(..))
}
```
- Fetch worker: `reqwest::get(cover_art_url(cover, size.px()))` (no auth needed; CDN URL when `cover` is a Tidal image id, or full URL as-is); on 2xx bytes → `atomic_write(path, bytes)`; remove from pending; `ctx.request_repaint()`. Failures are logged at debug/warn and removed from pending so a later `get` retries.
- UI helper (`src/ui/widgets.rs`): `pub fn show_cover(ui: &mut egui::Ui, app: &mut App, cover: Option<&str>, size: CoverSize, px: f32, rounding: f32)` → if cover Some and `app.covers.get(...)` returns path: read bytes with `std::fs::read`, render `egui::Image::from_bytes(("bytes://".to_owned() + &cache_file_name(cover, size), bytes))` sized `px×px` with rounding; else placeholder rounded rect (surface color + initial letter). Threads are told apart by bytes URI name so egui caches textures; keep bytes reads only on cache hit.
- [ ] **Step 1: Write failing tests**:
  - `cache_file_name_is_stable_safe_and_size_specific` (dashed id, URL with query, no `<>:"/\|?*` chars, 320 vs 640 differ)
  - `get_returns_none_and_queues_once_for_missing_then_refetches_after_failure`
  - `fetch_downloads_full_url_cover_and_writes_atomic_file` (local TCP server/mock returning 4 bytes; wait up to 3 s polling `get` until `Some(path)`; assert bytes; no leftover `.tmp`)
  - `clear_removes_cached_files_and_cache_size_reports_bytes`
- [ ] **Step 2: Run** `cargo test covers` — Expected: FAIL.
- [ ] **Step 3: Implement `src/covers.rs`**, instantiate in `App::new` (`CoverCache::new(paths.covers_dir(), ctx.clone())`), replace now-playing placeholder with `show_cover`.
- [ ] **Step 4: Verify**: `cargo test` PASS; `cargo run --release` after login covers appear in now playing once a track plays (can be confirmed after Task 14).
- [ ] **Step 5: Commit** — `git commit -am "feat: caché de portadas en disco con descarga en segundo plano"`.

---

### Task 12: Library view (favorites) with sorting and favorite toggles

**Files:**
- Create: `src/library.rs`, `src/ui/library.rs`, `src/ui/widgets.rs` (track/album/artist/playlist rows, section header, quality badge pill, heart button, `show_cover` from Task 11)
- Modify: `src/app.rs`, `src/ui/mod.rs` (route Library view), `src/ui/shell.rs`, `src/i18n.rs`, `src/main.rs` (`mod library;`)

**Interfaces:**
- Consumes: `ApiRequest::{FavoriteTracks, FavoriteAlbums, FavoriteArtists, UserPlaylists, OwnedPlaylistIds, SetFavoriteTrack, SetFavoriteAlbum}`, `ApiPayload::{Tracks, Albums, Artists, Playlists, OwnedPlaylistIds, Unit}`, `SortKey`, `CoverCache`.
- Produces:
```rust
// src/library.rs (pure, testable)
pub fn sort_tracks(tracks: &mut [Track], key: SortKey);
pub fn sort_albums(albums: &mut [Album], key: SortKey);
pub fn sort_artists(artists: &mut [Artist], key: SortKey);
pub fn sort_playlists(playlists: &mut [Playlist], key: SortKey);
// Alpha: case-insensitive title/name, stable tie-break by id/uuid; Date: added_at descending (None last);
// Artist: tracks by artist_name then title; albums by artist_name then title; artists/playlists fall back to Alpha.

// src/app.rs additions
#[derive(Default)]
pub struct LibraryState {
    pub tab: LibraryTab,
    pub tracks: Vec<Track>, pub albums: Vec<Album>, pub artists: Vec<Artist>,
    pub playlists: Vec<Playlist>, pub owned_ids: HashSet<String>,
    pub loaded: [bool; 4], pub loading: [bool; 4], pub errors: [Option<String>; 4],
    pub favorite_track_ids: HashSet<u64>, pub favorite_album_ids: HashSet<u64>, pub followed_artist_ids: HashSet<u64>,
}
pub enum PendingKind { /* existing */ FavoriteTracks, FavoriteAlbums, FavoriteArtists, UserPlaylists, OwnedPlaylistIds,
    SetFavoriteTrack { track_id: u64, favorite: bool }, SetFavoriteAlbum { album_id: u64, favorite: bool },
    SetFollowArtist { artist_id: u64, follow: bool }, /* extended later */ }
impl App {
    pub fn open_library_tab(&mut self, tab: LibraryTab); // sets view Library(tab) and triggers missing loads
    pub fn load_library_tab(&mut self, tab: LibraryTab); // sends the tab's request(s) if not loaded and not loading (Tracks→FavoriteTracks; Albums→FavoriteAlbums; Artists→FavoriteArtists; Playlists→UserPlaylists + OwnedPlaylistIds)
    pub fn set_track_favorite(&mut self, track_id: u64, favorite: bool); // optimistic set update + request + toast on error (revert)
    pub fn set_album_favorite(&mut self, album_id: u64, favorite: bool);
    pub fn set_artist_follow(&mut self, artist_id: u64, follow: bool);   // optimistic followed_artist_ids update + SetFollowArtist request; revert + toast on error
    pub fn is_track_favorite(&self, id: u64) -> bool; pub fn is_album_favorite(&self, id: u64) -> bool;
}
// src/ui/widgets.rs
pub fn show_cover(ui: &mut egui::Ui, app: &mut App, cover: Option<&str>, size: CoverSize, px: f32, rounding: f32);
pub fn quality_badge(ui: &mut egui::Ui, badge: Option<&str>); // "MAX"/"HI-FI" pill, localized tooltip keys
pub fn heart_button(ui: &mut egui::Ui, active: bool, on_click: impl FnOnce()) -> egui::Response;
pub fn section_header(ui: &mut egui::Ui, title: &str);
pub fn show_track_row(ui: &mut egui::Ui, app: &mut App, track: &Track, index: Option<u32>, actions: TrackRowActions); // returns/records clicks via actions flags
```
- `TrackRowActions { play_on_double_click: bool }` — the row shows cover thumb (or index), title, artist, album (optional), duration, quality badge, heart, `⋯`/right-click context menu hook (Task 14 fills menu; in this task right-click does nothing). The exact widget signatures are a builder call; the views must support double-click/Enter to play, inline heart toggle and `⋯`/right-click context menu.
- Library view: header title + sort combo (`A–Z` / `Recientes` / `Por artista`; By artist hidden for Artists/Playlists tabs), tabs buttons (Tracks/Albums/Artists/Playlists) synced with `view = View::Library(tab)` and `LibraryState.tab`; each tab renders loading spinner, error + Retry, empty state, or list sorted via `library::sort_*` + current `config.prefs.sorts.<tab>`; changing sort updates pref + `save_config`. Tracks tab rows play on double-click/Enter via `app.play_now(&tracks, idx, false)`; `⋯`/heart toggles favorite. Albums tab grid/list with cover 48 px + title + artist + quality badge; double-click opens `View::Album(id)`; heart → `set_album_favorite`. Artists tab rows with picture (use `artist.picture` cover if present) + name + heart (follow toggle via `set_artist_follow`). Playlists tab: sections «Tuyas» / «Guardadas» / «De Tidal» using `Playlist::kind(&owned_ids)`; double-click opens `View::Playlist { uuid, kind, title }`. On shell shows Library view.
- [ ] **Step 1: Write failing tests** in `src/library.rs`: `sort_tracks_alpha_date_and_artist_with_missing_dates_last`, `sort_albums_by_artist_and_date`, `sort_artists_alpha_and_playlists_alpha_fallback`, `sorts_are_stable_on_ties`.
- [ ] **Step 2: Run** `cargo test library` — Expected: FAIL.
- [ ] **Step 3: Implement `library.rs`, `widgets.rs`, `ui/library.rs`, App handlers**; route `View::Library(_)` in `ui/mod.rs`; after login/open home, initialize favorites lazily when tabs are opened. Add i18n keys (`library_tracks`, `library_albums`, `library_artists`, `library_playlists`, `sort_alpha`, `sort_date`, `sort_artist`, `tab_yours`, `tab_saved`, `tab_tidal`, `empty_library`, `toast_favorite_failed`, etc. — every label used).
- [ ] **Step 4: Verify**: `cargo test` PASS; `cargo run --release` after real login: Library tabs load, double-click plays (now-playing bar responds), heart toggles and persists after restarting.
- [ ] **Step 5: Commit** — `git commit -am "feat: vista Biblioteca con favoritos, orden y toggles"`.

---

### Task 13: Search view

**Files:**
- Create: `src/search.rs`, `src/ui/search.rs`
- Modify: `src/app.rs`, `src/ui/mod.rs`, `src/ui/shell.rs` (Search nav + Ctrl+F focus flag), `src/i18n.rs`, `src/main.rs` (`mod search;`)

**Interfaces:**
- Consumes: `ApiRequest::Search { kind, query, next }`, `ApiPayload::Search*`, `SearchPage<T>`, `SearchKind`.
- Produces:
```rust
// src/search.rs (pure helpers + state containers)
pub const SEARCH_DEBOUNCE_MS: u64 = 350;
pub const SEARCH_MIN_CHARS: usize = 2;
pub fn debounce_due(query: &str, last_edit: Option<std::time::Instant>, now: std::time::Instant, already_searched: Option<&str>) -> Option<String>;
// Some(trimmed query) when trimmed len >= 2, last_edit + 350ms <= now, and trimmed != already_searched; else None

#[derive(Clone, Debug)]
pub struct TabState<T> { pub items: Vec<T>, pub next: Option<String>, pub total: Option<u32>, pub loading: bool, pub error: Option<String>, pub loaded: bool }
impl<T> Default for TabState<T>;
pub struct SearchState {
    pub query: String, pub tab: SearchKind, pub focused: bool, pub last_edit: Option<Instant>,
    pub last_searched: Option<String>, pub tracks: TabState<Track>, pub albums: TabState<Album>,
    pub artists: TabState<Artist>, pub playlists: TabState<Playlist>,
}
impl SearchState {
    pub fn on_text_changed(&mut self, text: String, now: Instant);
    pub fn submit_now(&mut self) -> Option<String>; // returns trimmed query if len >= 2 and refreshes last_searched/last_edit reset
    pub fn pending_debounce(&self, now: Instant) -> Option<String>;
    pub fn clear_results(&mut self);
}
```
- App behavior: while on Search view, each frame if `search.focused` → `ui.memory_mut` request focus on the TextEdit; `pending_debounce(now)` returns query → `start_search(query)`: resets the 4 tab states (keeping requested tab), sets `last_searched = Some(query)`, sends four requests? Simpler & fewer requests: send only the active tab's search immediately and lazily load others when tab selected (store pending query). Normative: `start_search(q)` sends `Search { kind: current tab, query: q, next: None }`; switching tabs with a `last_searched` query and `!tab.loaded` sends that tab's request. PendingKind `Search { kind, query, append }`; response accepted only if `Some(query) == search.last_searched` and `kind == tab` → replace items/next/total (append adds items) or set error. «Cargar más» sends `next` with `append: true`. `submit_now` triggers search immediately. Results: tabs with counts (`Tracks (12)` style, localized format), rows reuse widgets; track double-click plays entire tracks result list at index (`app.play_now(&search.tracks.items, i, false)`); album → `View::Album(id)`; artist → `View::Artist { id, name }`; playlist → `View::Playlist { kind, .. }`. Empty query state shows hint text; no results state; errors with Retry.
- [ ] **Step 1: Write failing tests** in `src/search.rs`: `debounce_waits_350ms_and_requires_two_chars`, `debounce_ignores_unchanged_query`, `submit_now_trims_and_updates_state`, `clear_results_resets_tabs`.
- [ ] **Step 2: Run** `cargo test search` — Expected: FAIL.
- [ ] **Step 3: Implement**, wire `View::Search` and Ctrl+F (shortcut handling infrastructure: in `App::update` check `ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::F))` → set view Search + `search.focused = true`). Add i18n keys (`search_placeholder`, `search_hint`, `search_no_results`, `search_tab_with_count`, `load_more`).
- [ ] **Step 4: Verify**: `cargo test` PASS; manual: search shows debounced results, tabs paginate, double-click plays tracks.
- [ ] **Step 5: Commit** — `git commit -am "feat: vista de búsqueda con debounce, pestañas y paginación"`.

---

### Task 14: Toasts, shared menus, album and artist detail views

**Files:**
- Create: `src/ui/toast.rs`, `src/ui/menus.rs`, `src/ui/detail.rs`
- Modify: `src/app.rs` (toasts, detail state, pending kinds), `src/ui/mod.rs` (toast overlay + routes), `src/ui/widgets.rs` (row menu trigger), `src/i18n.rs`

**Interfaces:**
- Consumes: `ApiRequest::{Album, AlbumTracks, Artist, ArtistTopTracks, ArtistAlbums, ArtistBio, SetFavoriteAlbum, SetFollowArtist, RadioArtist, RadioTrack, Lyrics?, ...}` (radio here), `Player`/queue actions from Task 10.
- Produces:
```rust
// src/ui/toast.rs
#[derive(Clone, Copy, Debug, PartialEq, Eq)] pub enum ToastLevel { Info, Success, Error }
#[derive(Clone, Debug)] pub struct Toast { pub level: ToastLevel, pub text: String, pub created: std::time::Instant }
#[derive(Default)] pub struct ToastState { pub items: Vec<Toast> }
impl ToastState { pub fn push(&mut self, level: ToastLevel, text: impl Into<String>); pub fn expire(&mut self, now: std::time::Instant); }
pub fn show(ctx: &egui::Context, app: &mut App); // bottom-left above now-playing bar, 4 s lifetime, colored by level

// src/ui/menus.rs
pub fn track_context_menu(ui: &mut egui::Ui, app: &mut App, track: &Track); // rendered inside response.context_menu(...)
// Items (i18n labels): Reproducir (play_now single), Reproducir a continuación, Añadir a la cola, Añadir a playlist… (sets app.pending_add_to_playlist = Some(track.id)), ♥ Me gusta/Quitar, Ir al artista, Ir al álbum,
// Iniciar radio (RadioTrack), Copiar enlace de Tidal (ctx.copy_text(track.share_url()) + toast).
// "Descargar / Quitar descarga" is added in Task 19.
pub fn album_context_menu(ui: &mut egui::Ui, app: &mut App, album: &Album); // Reproducir (needs tracks: uses loaded app detail tracks when available), Añadir a la cola, ♥, Copiar enlace
pub fn playlist_context_menu(ui: &mut egui::Ui, app: &mut App, playlist: &Playlist, kind: PlaylistKind); // Abrir, Reproducir, Aleatorio, Guardar/Quitar, Renombrar/Borrar (owned) — editor hooks land in Task 16

// src/app.rs additions
#[derive(Clone, Debug, Default)]
pub struct AlbumDetailState { pub album: Option<Album>, pub cover: Option<String>, pub tracks: Vec<Track>, pub loading: bool, pub error: Option<String>, pub tracks_error: Option<String> }
#[derive(Clone, Debug, Default)]
pub struct ArtistDetailState {
    pub id: u64, pub name: String, pub picture: Option<String>, pub bio: Option<String>,
    pub tab: ArtistTab, pub top_tracks: Vec<Track>, pub albums: Vec<Album>, pub eps: Vec<Album>, pub singles: Vec<Album>,
    pub loading: bool, pub error: Option<String>, pub following: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)] pub enum ArtistTab { #[default] Popular, Albums, Eps, Singles }
pub struct App { /* + */ pub toasts: ToastState, pub album_detail: AlbumDetailState, pub artist_detail: ArtistDetailState,
    pub pending_add_to_playlist: Option<u64>, /* + follow sets in LibraryState */ }
pub enum PendingKind { /* + */ AlbumDetail(u64), AlbumTracks(u64), ArtistProfile(u64), ArtistTopTracks(u64),
    ArtistAlbums { artist_id: u64, kind: AlbumKind }, ArtistBio(u64), RadioTracks, /* ... */ }
impl App {
    pub fn toast(&mut self, level: ToastLevel, text: impl Into<String>);
    pub fn open_album(&mut self, id: u64); // open_view(View::Album(id)); sends Album + AlbumTracks (PendingKind), resets state
    pub fn open_artist(&mut self, id: u64, name: String); // open_view(View::Artist{..}); sends profile/top tracks/albums/eps/singles/bio
    pub fn start_radio_track(&mut self, track_id: u64); // RadioTrack -> PendingKind::RadioTracks
    pub fn start_radio_artist(&mut self, artist_id: u64);
    // set_artist_follow is already defined in Task 12 and reused here
}
```
- `ui/detail.rs`:
  - Album view: header with large cover (200 px, `CoverSize::Large`), title, artist link (opens artist if id known? Album model lacks artist id — keep artist name plain or resolve from track's artists; builder uses available data), year from `release_date`, track count, quality badge; buttons Play (sends play_now of loaded tracks at 0), Shuffle (play_now with shuffle=true), heart (`set_album_favorite`), context `⋯`; track table with number, title, duration, badge, heart, `⋯` menu (`menus::track_context_menu`); loading/error states with Retry (`open_album` reload).
  - Artist view: header picture 180 px, name, follow button (i18n Seguir/Siguiendo → `set_artist_follow`), «Radio del artista» button (`start_radio_artist`), bio paragraph; tab bar Popular/Álbumes/EPs/Sencillos; Popular lists top tracks rows with menus; album grids by kind open `View::Album`.
  - `App` handles responses: `AlbumDetail(id)`/`AlbumTracks(id)` only if current view matches; `Artist*` only if current artist id matches; `RadioTracks` → `play_now(&tracks, 0, false)` + toast error if empty.
  - Favorite/follow failures: toast error + revert optimistic set (spec behavior).
- [ ] **Step 1: Write failing tests** in `src/ui/toast.rs` (`toasts_expire_after_four_seconds`) and a small pure helper in `src/app.rs` tests (`artist_album_buckets_split_by_kind` if a helper is used; otherwise test `Album`/`Track` context actions only compile). At least the toast lifetime test must fail first.
- [ ] **Step 2: Run** `cargo test toast` — Expected: FAIL.
- [ ] **Step 3: Implement** toasts, menus, detail views, app handlers/pending kinds, i18n keys (`play`, `play_next`, `add_to_queue`, `add_to_playlist`, `unlike`, `like`, `go_to_artist`, `go_to_album`, `start_radio`, `copy_link`, `link_copied`, `follow`, `following`, `artist_radio`, `artist_popular`, `artist_albums`, `artist_eps`, `artist_singles`, `toasts_*`, etc.). Render toast overlay in `ui/mod.rs` after content.
- [ ] **Step 4: Verify**: `cargo test` PASS; manual: open albums/artists from Library/search, play/shuffle, favorite/follow, radio starts queue.
- [ ] **Step 5: Commit** — `git commit -am "feat: toasts, menús contextuales y vistas de detalle de álbum y artista"`.

---

### Task 15: Home view with mixes and radio actions

**Files:**
- Create: `src/ui/home.rs`
- Modify: `src/app.rs` (`HomeState`), `src/ui/mod.rs` (route Home), `src/i18n.rs`

**Interfaces:**
- Consumes: `ApiRequest::{DailyMixes, DiscoveryMixes, NewReleaseMixes}`, `ApiPayload::Playlists`, `CoverCache`.
- Produces:
```rust
#[derive(Clone, Debug, Default)]
pub struct LoadState<T> { pub data: Option<T>, pub loading: bool, pub error: Option<String> }
impl<T> LoadState<T> { pub fn is_loaded(&self) -> bool; }
#[derive(Default)]
pub struct HomeState {
    pub daily: LoadState<Vec<Playlist>>, pub discovery: LoadState<Vec<Playlist>>, pub new_releases: LoadState<Vec<Playlist>>,
}
pub enum PendingKind { /* + */ DailyMixes, DiscoveryMixes, NewReleaseMixes, /* ... */ }
impl App {
    pub fn load_home(&mut self); // sends the 3 mix requests for any section not loading/loaded
    pub fn reload_home_section(&mut self, section: HomeSection);
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)] pub enum HomeSection { Daily, Discovery, NewReleases }
```
- Home UI: greeting header (`strings.home_greeting`), three carousel sections using `egui::ScrollArea::horizontal()` — cards ~160×160 cover + title + subtitle; loading skeleton/spinner per section; error per section with Retry button (`reload_home_section`); empty section hidden or shows short empty text. Card click → `open_view(View::Playlist { uuid, kind: PlaylistKind::Mix, title })`. Since playlist detail is Task 16, provide the route there; Home task must still compile with `open_view` (Task 16 implements rendering).
- Home loaded when `open_view(View::Home)` is called and after `LoginFinished(Ok)` (Task 7 already calls `open_view(Home)` — extend there so `load_home` runs).
- Add i18n keys: `home_greeting`, `home_daily_mixes`, `home_discovery_mixes`, `home_new_releases`, `home_section_empty`.
- [ ] **Step 1: Write failing test** in `src/app.rs` (`load_state_is_loaded_only_with_data`) or `home.rs` pure helper `fn mix_cards(section: &LoadState<Vec<Playlist>>) -> ...` — simplest: test `LoadState::is_loaded`. Run to fail.
- [ ] **Step 2: Run** `cargo test home` — Expected: FAIL.
- [ ] **Step 3: Implement `ui/home.rs`, `HomeState`, handlers** for the three pending kinds; `View::Home` route.
- [ ] **Step 4: Verify**: `cargo test` PASS; manual after login: Home shows Daily/Discovery/New Releases cards with covers; failures show Retry.
- [ ] **Step 5: Commit** — `git commit -am "feat: vista Inicio con mixes diarios, discovery y novedades"`.

---

### Task 16: Playlists list/detail, editing and add-to-playlist picker

**Files:**
- Create: `src/ui/playlists.rs`, `src/ui/playlist_picker.rs`
- Modify: `src/app.rs` (`PlaylistDetailState`, picker state, mutations), `src/ui/mod.rs` (route Playlists + Playlist detail), `src/ui/menus.rs`, `src/i18n.rs`

**Interfaces:**
- Consumes: `ApiRequest::{UserPlaylists, OwnedPlaylistIds, Playlist, PlaylistTracks, MixTracks, CreatePlaylist, RenamePlaylist, DeletePlaylist, AddToPlaylist, RemoveFromPlaylist, MovePlaylistItem, SetPlaylistSaved}`, `PlaylistPage`, `AddOutcome`.
- Produces:
```rust
#[derive(Clone, Debug, Default)]
pub struct PlaylistDetailState {
    pub uuid: String, pub kind: Option<PlaylistKind>, pub title: String, pub cover: Option<String>,
    pub description: Option<String>, pub total: u32, pub tracks: Vec<Track>, pub next: Option<String>,
    pub loading: bool, pub loading_more: bool, pub error: Option<String>,
    pub owned: bool, pub saved: bool,
}
#[derive(Clone, Debug, Default)]
pub struct PlaylistPickerState {
    pub open: bool, pub track_id: Option<u64>, pub new_name: String, pub busy: bool,
}
pub enum PendingKind {
    /* + */ PlaylistDetail { uuid: String }, PlaylistTracks { uuid: String, append: bool },
    MixTracks { mix_id: String, append: bool },
    CreatePlaylist { name: String, then_add_track: Option<u64> }, RenamePlaylist { uuid: String, name: String }, DeletePlaylist { uuid: String },
    AddToPlaylist { uuid: String, track_id: u64 }, RemoveFromPlaylist { uuid: String, track_id: u64, item_id: String },
    MovePlaylistItem { uuid: String, track_id: u64, item_id: String, before_item_id: Option<String> },
    SetPlaylistSaved { uuid: String, saved: bool }, /* ... */
}
impl App {
    pub fn open_playlist(&mut self, uuid: String, kind: PlaylistKind, title: String); // sets view, resets PlaylistDetailState; Mix → MixTracks request; others → Playlist + PlaylistTracks (and saved state from library playlists if present)
    pub fn load_more_playlist_tracks(&mut self); // sends next page with append flag
    pub fn create_playlist(&mut self, name: String, then_add_track: Option<u64>);
    // On ApiPayload::Playlist from CreatePlaylist: toast, reload user playlists (UserPlaylists + OwnedPlaylistIds);
    // if then_add_track = Some(track_id) → send AddToPlaylist { uuid: new.uuid, track_id } (picker flow, stays closed after add toast);
    // else → open_playlist(new.uuid, PlaylistKind::Yours, new.title).
    pub fn rename_playlist(&mut self, uuid: String, name: String);
    pub fn delete_playlist(&mut self, uuid: String); // after Ok: pop back to View::Playlists, reload
    pub fn add_track_to_playlist(&mut self, uuid: String, track_id: u64); // toast: Added → success; Skipped(reason) → info/error toast with reason
    pub fn remove_track_from_playlist(&mut self, uuid: String, track: &Track); // needs track_id + playlist_item_id (Some required; toast error if missing); after Ok remove from state.tracks and decrement total
    pub fn move_playlist_track(&mut self, uuid: String, index: usize, up: bool); // computes item_id + before_item_id from current tracks; after Ok reorder local tracks
    pub fn set_playlist_saved(&mut self, uuid: String, saved: bool);
}
```
- Playlists list view (`View::Playlists`): header + «Nueva playlist» button (inline modal: text field + Crear/Cancelar → `create_playlist(name, None)`); sections Propias / Guardadas / De Tidal from `library.playlists` + `owned_ids` (ensure owned ids appear even if collection lacks them: placeholder Playlist with uuid+title? `get_user_playlists` should include owned; if not, request owned list details is out of scope — builder uses collection list and tags kinds); each row: cover, title, count, kind label, context menu (Open/Play/Shuffle/Save/Rename/Delete if owned).
- `View::Playlist { uuid, kind, title }` detail: header with cover (Large), title, kind label, description, track count, buttons: Play (all loaded tracks from 0), Shuffle (shuffle true), Save/Unsave for non-owned (SetPlaylistSaved), Download placeholder added Task 19, `⋯` (Add all to queue → `enqueue_tracks`, Copy link `https://tidal.com/browse/playlist/{uuid}` for non-mix; Rename/Delete with confirm modal for owned); track table rows with number, title, artist, album, duration, badge, heart, `⋯` menu + owned-only buttons ↑ ↓ ✕ (move up/down calls `move_playlist_track`, remove asks confirmation inline or immediate with toast); «Cargar más» when `next.is_some()`; loading/error states with Retry (`open_playlist` again).
- Mix kind: header from view title (no Playlist metadata request), tracks via `MixTracks { mix_id, append:false }`; `PlaylistPage` gives description/cover/total/next; Save/rename/delete not offered for Mix (owner Tidal).
- Add-to-playlist picker modal (`ui/playlist_picker.rs`): opened when `app.pending_add_to_playlist = Some(track_id)` is consumed at frame start (sets picker.open, clears pending). Lists owned playlists (from `library.playlists` where `owned_ids.contains`), each row clickable → `add_track_to_playlist`, closes picker on request; below: «Nueva playlist…» text field + «Crear y añadir» → `create_playlist(name, Some(track_id))` (closes picker; add result arrives as toast); Cancel/Esc closes. If library playlists not loaded yet, trigger `UserPlaylists` + `OwnedPlaylistIds`.
- Context menus in `src/ui/menus.rs`: fill playlist menu actions (Open, Play/Shuffle need tracks → open detail then play? Simpler: menu only Open + Save/Rename/Delete/Copy link; Play lives in detail) — spec allows; keep menu items listed in Task 14 comment updated to implemented ones. Track menu «Añadir a playlist…» now actually opens picker.
- [ ] **Step 1: Write failing test** for a pure helper in `src/app.rs`/`playlists.rs`: `move_before_item_id_is_previous_item_when_moving_up_and_none_semantics` — define pure `pub fn move_targets(tracks: &[Track], index: usize, up: bool) -> Option<(String /*item_id*/, Option<String> /*before*/)>` (moving up: before = item id of index-2 or None; moving down: before = item id of index+1, or None → end) in `src/ui/playlists.rs` or `src/app.rs`; test it.
- [ ] **Step 2: Run** test — Expected: FAIL.
- [ ] **Step 3: Implement** views, picker, state and handlers; add i18n keys (playlists_new, playlist_name, create, rename, delete, delete_confirm, save, unsave, saved, owned, mix, add_all_queue, move_up, move_down, remove_track, load_more, picker_title, picker_new_playlist, picker_create_add, playlist_added, playlist_skipped, etc.).
- [ ] **Step 4: Verify**: `cargo test` PASS; manual: create playlist, add track from search/library, reorder, rename, delete, open mixes from Home and play.
- [ ] **Step 5: Commit** — `git commit -am "feat: playlists propias y guardadas, detalle, edición y selector de añadir"`.

---

### Task 17: Right panel with queue and synced lyrics

**Files:**
- Create: `src/lyrics.rs`, `src/ui/queue_panel.rs`, `src/ui/lyrics_panel.rs`
- Modify: `src/app.rs` (lyrics state, queue panel actions), `src/ui/mod.rs` (right panel renders tabs), `src/i18n.rs`, `src/main.rs` (`mod lyrics;`)

**Interfaces:**
- Consumes: `ApiRequest::Lyrics { track_id }`, `ApiPayload::Lyrics(LyricsResponse)`, `queue::{Queue, RemoveResult, NextAction}`, `PlayerCmd`.
- Produces:
```rust
// src/lyrics.rs
#[derive(Clone, Debug, PartialEq)] pub struct LyricLine { pub time_secs: Option<f64>, pub text: String }
#[derive(Clone, Debug, PartialEq, Default)] pub struct ParsedLyrics { pub synced: Vec<LyricLine>, pub plain: Option<String> }
pub fn parse_lrc(lrc: &str) -> Vec<LyricLine>; // [mm:ss], [mm:ss.xx], [mm:ss.xxx]; multiple timestamps per line expand; metadata tags [ar:..] [ti:..] [offset:..] skipped; blank texts skipped; sorted by time (stable)
pub fn parse_lyrics(resp: &LyricsResponse) -> ParsedLyrics; // synced from subtitles; plain from lyrics (or stripped subtitles if lyrics absent)
pub fn active_line(synced: &[LyricLine], pos_secs: f64) -> Option<usize>; // last index with time <= pos (requires at least one timed line)
pub fn strip_lrc_timestamps(text: &str) -> String; // used for plain fallback

// src/app.rs additions
#[derive(Clone, Debug, Default)]
pub enum LyricsState { #[default] Empty, Loading { track_id: u64 }, Loaded { track_id: u64, lyrics: ParsedLyrics }, NotFound { track_id: u64 }, Error { track_id: u64, message: String } }
pub enum PendingKind { /* + */ Lyrics { track_id: u64 }, /* ... */ }
impl App {
    pub fn request_lyrics_for_current(&mut self); // called when current track changes; skips if LyricsState already for same track; sends Lyrics request, state Loading
    pub fn queue_move_up(&mut self, order_pos: usize); // queue.move_order(pos, pos-1) (bounds checked), update_prefetch, session_dirty
    pub fn queue_move_down(&mut self, order_pos: usize);
    pub fn queue_remove(&mut self, order_pos: usize); // queue.remove_at → handle Removed/CurrentAdvanced/CurrentStopped (CurrentAdvanced → start_track; CurrentStopped → PlayerCmd::Stop + status Stopped), update_prefetch, session_dirty
    pub fn queue_jump(&mut self, order_pos: usize); // queue.jump_to → start_track
    pub fn queue_clear_upcoming(&mut self); // queue.clear_upcoming + update_prefetch (sends ClearNext since next is Stop)
}
```
- Handle `ApiPayload::Lyrics(resp)` in App: if pending track matches current track id → `let parsed = lyrics::parse_lyrics(&resp)`; if synced empty && plain None → state None else Loaded; error → state Error (panel shows brief message, not a toast).
- Right panel (`ui/mod.rs` + `queue_panel.rs` + `lyrics_panel.rs`): width ~340 px, visible when `config.prefs.queue_panel_open` (buttons in now-playing bar toggle; when opening, set `right_panel_tab`); header tabs «Cola» / «Letras» switching `config.prefs.right_panel_tab` (persist on exit); panel scroll area. Queue tab: «Sonando ahora» section (current track row highlighted, not movable/removable? allow remove current too) + «A continuación» list of `queue.upcoming()` with row controls ↑ ↓ ✕ and click-to-jump; «Vaciar próximas» button disabled when no upcoming; empty state. Lyrics tab: Loading spinner; Loaded: if synced non-empty → scroll area showing lines; active index from `lyrics::active_line(&synced, app.current_position())`; active line accent color, others secondary; auto-scroll when active line changes (`ScrollArea` with `vertical_scroll_offset` or `scroll_to_me` when line changes; clicking a timed line → `app.seek_to(time)`); if only plain → scrollable `Label::new(RichText)` with selectable text (`ui.add(egui::Label::new(...).selectable(true))`); None → «Sin letras para esta pista»; Error → short error text.
- Request lyrics when track changes: call `request_lyrics_for_current()` from `start_track` and after `TrackEnded`/prefetch advance (both places that update `playback.track`).
- i18n keys: `panel_queue`, `panel_lyrics`, `queue_now_playing`, `queue_up_next`, `queue_clear_upcoming`, `queue_empty`, `lyrics_loading`, `lyrics_none`, `lyrics_error`.
- [ ] **Step 1: Write failing tests** in `src/lyrics.rs`: `parse_lrc_handles_centiseconds_milliseconds_and_multiple_timestamps`, `parse_lrc_skips_metadata_and_blanks_and_sorts`, `strip_lrc_timestamps_for_plain_fallback`, `parse_lyrics_prefers_synced_and_falls_back_to_plain`, `active_line_boundaries_and_empty`.
- [ ] **Step 2: Run** `cargo test lyrics` — Expected: FAIL.
- [ ] **Step 3: Implement `lyrics.rs`, panels, app handlers**, wire panel into `ui/mod.rs` and replace placeholder in now-playing toggles. Remove any old placeholder right panel.
- [ ] **Step 4: Verify**: `cargo test` PASS; manual: playing a song with synced lyrics highlights/advances with position; queue reorder/remove/jump/clear work (including removing the current track).
- [ ] **Step 5: Commit** — `git commit -am "feat: panel derecho con cola editable y letras sincronizadas"`.

---

### Task 18: Downloads store, paths, metadata and index

**Files:**
- Create: `src/downloads/mod.rs`, `src/downloads/store.rs`
- Modify: `src/main.rs` (`mod downloads;`)

**Interfaces:**
- Consumes: `config::Paths`, `api::models::{Track, StreamCodec, DeliveredQuality}`, `app::App` not here.
- Produces (`src/downloads/store.rs`):
```rust
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DownloadEntry {
    pub track_id: u64, pub root: PathBuf, pub rel_path: PathBuf,
    pub title: String, pub artists: String, pub album: String, pub album_id: Option<u64>,
    pub cover: Option<String>, pub duration: u32,
    pub codec: StreamCodec, pub bit_depth: Option<i32>, pub sample_rate: Option<i32>,
    pub bytes: u64, pub downloaded_at: String, // RFC3339
}
impl DownloadEntry { pub fn absolute_path(&self) -> PathBuf; /* root.join(rel_path) */ }

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DownloadIndex { pub entries: BTreeMap<u64, DownloadEntry> }
impl DownloadIndex {
    pub fn load(path: &Path) -> Self; // missing or corrupt → empty; corrupt renamed via config::quarantine
    pub fn save(&self, path: &Path) -> anyhow::Result<()>; // atomic_write pretty JSON
    pub fn get(&self, track_id: u64) -> Option<&DownloadEntry>;
    pub fn insert(&mut self, entry: DownloadEntry);
    pub fn remove(&mut self, track_id: u64) -> Option<DownloadEntry>;
    pub fn prune_missing(&mut self) -> Vec<u64>; // removes entries whose absolute_path() doesn't exist; returns removed ids
}

pub fn sanitize_component(name: &str) -> String;
// Replace `<>:"/\|?*` and control chars (<0x20) with '_'; trim trailing dots/spaces; collapse/normalize? keep other chars incl. Unicode/emoji;
// if result (case-insensitive, trimmed) is a reserved Windows device name (CON, PRN, AUX, NUL, COM1-COM9, LPT1-LPT9, also with extension like "CON.txt" → prefix '_');
// truncate to <= 80 chars on a char boundary; empty after cleaning → "_".
pub fn track_rel_path(track: &Track, codec: StreamCodec) -> PathBuf;
pub fn track_rel_path_with_disc(track: &Track, codec: StreamCodec, multi_disc: bool) -> PathBuf;
// <sanitize(artist_name) or "Unknown Artist"> / <sanitize(album_title) or "Unknown Album"> /
// file: "{nn:02} - {sanitize(title)}.{ext}" (track_rel_path = with_disc(..., false));
//       when multi_disc: "{disc}-{nn:02} - {sanitize(title)}.{ext}" (disc = disc_number.unwrap_or(1), nn = track_number.unwrap_or(0))
pub fn unique_target_path(root: &Path, rel: &Path, track_id: u64, exists: impl Fn(&Path) -> bool) -> PathBuf;
// root.join(rel); if exists → insert " (<track_id>)" before extension; loop suffix "(<track_id>-2)"... if still exists
pub fn part_path(target: &Path) -> PathBuf; // "<target>.part" appended to the file name
pub fn cleanup_orphan_parts(index: &DownloadIndex, current_dir: &Path) -> Vec<PathBuf>;
// remove `<abs>.part` for every index entry, plus walk current_dir and every entry.root deleting files ending in ".flac.part" or ".m4a.part"; returns removed paths

pub fn build_tag(track: &Track, cover_jpeg: Option<&[u8]>) -> lofty::tag::Tag;
// title, artist (artist_names), album, album_artist (artist_name), track number/disc, year from release_date[..4], picture (MIME image/jpeg, PictureType::CoverFront)
pub fn write_tags(path: &Path, track: &Track, cover_jpeg: Option<&[u8]>) -> anyhow::Result<()>;
// lofty::read_from_path + TagExt::save_to_path (or probe + save) writing build_tag items; MIME inferred from extension
```
- Index integrity rules: `load` never panics on garbage (wrong types, truncated) → quarantine + empty; `prune_missing` only checks file existence. `DownloadEntry.root` is the folder chosen at download time; index resolution never depends on current `prefs.download_dir` (Review Focus #3/#4 covered).
- [ ] **Step 1: Write failing tests** in `src/downloads/store.rs`:
  - `sanitize_replaces_illegal_chars_trims_dots_and_spaces`
  - `sanitize_handles_reserved_device_names_with_and_without_extension` (`CON`, `con.txt`, `PRN`, `AUX`, `NUL`, `COM1`, `LPT9` → prefixed `_`)
  - `sanitize_preserves_unicode_and_emoji_and_truncates_on_char_boundary` (80-char limit; emoji-heavy input stays valid UTF-8)
  - `sanitize_empty_becomes_underscore`
  - `track_rel_path_single_and_multi_disc_numbering` (01-padding, disc prefix only when multi_disc)
  - `unique_target_path_appends_track_id_suffix_on_collision`
  - `part_path_appends_part_extension`
  - `cleanup_orphan_parts_removes_index_and_root_parts_only` (leaves unrelated `.part` and other files untouched)
  - `index_roundtrip_and_missing_file_prune`
  - `corrupt_index_is_quarantined_and_empty` (garbage JSON → empty + `.corrupt` file; existing files not deleted)
  - `entry_resolves_against_its_own_root_not_current_dir` (two entries with different roots both resolve)
  - `build_tag_contains_expected_metadata_and_cover`
  - `write_tags_roundtrips_on_generated_flac` (create a minimal FLAC container in tempdir: `fLaC` + last-metadata-block STREAMINFO 34 bytes; call `write_tags`; read back via `lofty::read_from_path` and find the Vorbis comment items + picture; if lofty rejects the minimal container, construct the smallest valid frame the library accepts — document the fixture in the test)
- [ ] **Step 2: Run** `cargo test downloads::store` — Expected: FAIL.
- [ ] **Step 3: Implement `src/downloads/store.rs`** and `pub mod store;` in `src/downloads/mod.rs` (worker comes in Task 19).
- [ ] **Step 4: Run** `cargo test downloads::store` — Expected: PASS.
- [ ] **Step 5: Commit** — `git commit -am "feat: almacén de descargas, saneado de rutas Windows, índice y tags"`.

---

### Task 19: Download worker, offline playback and download menu actions

**Files:**
- Create: `src/downloads/worker.rs` (re-export from `src/downloads/mod.rs`)
- Modify: `src/app.rs` (download state, pending DownloadStream, offline playback lookup), `src/ui/menus.rs` (add Descargar / Quitar descarga items), `src/ui/detail.rs`/`playlists.rs` (download album/playlist buttons), `src/i18n.rs`, `src/downloads/mod.rs`

**Interfaces:**
- Consumes: `downloads::store::*`, `ApiRequest::ResolveStream`, `ApiPayload::Stream`, `ApiError`, `CoverCache`/CDN URL, `PlaySource::Local`.
- Produces:
```rust
// src/downloads/worker.rs
#[derive(Clone, Debug)]
pub enum DownloadCmd {
    EnqueueTracks { tracks: Vec<Track>, album_id: Option<u64> },
    StreamResolved { track_id: u64, result: Result<StreamInfo, ApiError> },
    Cancel { track_id: u64 },
    Remove { track_id: u64 },
    SetConcurrency(u8),
    Shutdown,
}

#[derive(Clone, Debug, PartialEq)]
pub enum DownloadJobState {
    Queued, Resolving, Downloading { received: u64, total: Option<u64> }, Tagging, Failed(String), Cancelled,
}

#[derive(Debug)]
pub enum DownloadEvent {
    Job { track_id: u64, title: String, state: DownloadJobState },
    NeedStream { track_id: u64 },                         // worker asks UI/API to resolve stream; job waiting
    Index(DownloadIndex),                                 // full index snapshot after any change
    Completed(DownloadEntry),
    Removed { track_id: u64 },
}

#[derive(Clone, Debug)]
pub struct DownloadSettings { pub download_dir: PathBuf, pub concurrency: u8 /* 1..=4 */ }

pub struct DownloadHandle { pub cmds: tokio::sync::mpsc::UnboundedSender<DownloadCmd> }
impl DownloadHandle { pub fn shutdown(&self); }

pub fn spawn_download_worker(
    paths: Paths, settings: DownloadSettings, initial_index: DownloadIndex, ctx: egui::Context,
) -> (DownloadHandle, tokio::sync::mpsc::UnboundedReceiver<DownloadEvent>);
```
- Worker behavior:
  - On start: `initial_index.prune_missing()` (emit `Index` if changed), `cleanup_orphan_parts(&index, &settings.download_dir)`, save index if needed.
  - Job states as spec: `EnqueueTracks` creates a job per track not already in the index and not already queued/in-flight (title kept for events; full `Track` metadata kept for path/tagging). Worker pulls jobs with concurrency limit (default from settings, `SetConcurrency` adjusts; clamp 1..=4). For a job: `Resolving` → emit `NeedStream { track_id }` and wait for `DownloadCmd::StreamResolved` (match track_id; if `Err(ApiError::Unauthorized)` → job `Failed(unauthorized message)`, other errors → retry up to 2 with backoff then Failed). On `StreamResolved Ok(stream)` → `Downloading`: fetch each URL sequentially with own `reqwest::Client` (streamed bytes; write to `part_path(unique_target_path(...))`); FLAC multipart: append all URLs in order into the same `.part` file; AAC: first URL only; progress events throttled to ≥200 ms; HTTP 403/410 during fetch → re-emit `NeedStream` once per job (re-resolve) then fail; other non-2xx/transport → retry up to 2 with 500 ms backoff; on success `Tagging`: fetch cover 640×640 JPEG from `cover_art_url(track.cover, 640)` if cover id present (best-effort), `write_tags(&part, &track, cover.as_deref())` — tagging failure logs warning but does not fail the download; rename `.part` → final target; build `DownloadEntry { root: settings.download_dir.clone(), rel_path, ..., bytes, downloaded_at: Utc::now().to_rfc3339() }`; insert into index, save index atomically, emit `Completed` + `Index` + `Job` done? (no Done state variant — UI removes job from active list when it receives `Completed` or `Index` contains track; define: emit `Job { state: Tagging }` then `Completed` and `Index`; UI treats completion via Completed).
  - `Cancel { track_id }`: if queued/waiting/downloading → abort task, delete `.part`, emit `Job Cancelled`, remove from active jobs. `Remove { track_id }`: if known entry → delete file, remove empty parent dirs up to `entry.root` (never above root), remove from index, save, emit `Removed` + `Index` (keep files if delete fails → `Job Failed`? emit `Index` unchanged + log; builder surfaces error via `Job` state or keeps entry).
  - `Index` snapshot emitted after every index mutation; App keeps `downloads.index` in sync.
- App integration:
  - App adds:
```rust
#[derive(Default)]
pub struct DownloadsUiState {
    pub index: DownloadIndex,
    pub jobs: std::collections::BTreeMap<u64, (String, DownloadJobState)>, // track_id → (title, state)
    pub handle: Option<DownloadHandle>, // Some after App::new spawns the worker
    pub filter: String,
}
pub struct App { /* + */ pub downloads: DownloadsUiState, /* ... */ }
pub enum PendingKind { /* + */ DownloadStream { track_id: u64 }, /* ... */ }
```
  - App creates worker in `App::new`: `DownloadSettings { download_dir: config.prefs.download_dir_or_default(), concurrency: config.prefs.concurrent_downloads }`, `initial_index = DownloadIndex::load(&paths.downloads_file())`, stores output in `downloads.rx` and `downloads.handle = Some(handle)`.
  - `PendingKind::DownloadStream { track_id }` for stream resolution requests made for downloads: on `ApiPayload::Stream(s)` → `downloads.handle.as_ref().unwrap().cmds.send(DownloadCmd::StreamResolved { track_id, result: Ok(s) })`; on error → `result: Err(err)`.
  - On `DownloadEvent::NeedStream { track_id }` → `send(ApiRequest::ResolveStream { track_id, quality: config.prefs.quality_pref }, PendingKind::DownloadStream { track_id })`. On `Job` → update `downloads.jobs` map (+ titles). On `Completed`/`Removed` → remove job from active map. On `Index` → `downloads.index = idx`.
  - `EnqueueTracks` computes `multi_disc` for the batch (`tracks.iter().any(|t| t.disc_number.unwrap_or(1) > 1)`) and passes it to `track_rel_path_with_disc` for each job.
  - `App::download_tracks(&mut self, tracks: &[Track], album_id: Option<u64>)` sends `EnqueueTracks`; if not signed in → toast error.
  - Playback: in `start_track(t)` (Task 10), first check `downloads.index.get(t.id)` → if present use `PlaySource::Local(entry.absolute_path())` and set `playback.quality` from entry (build synthetic `StreamInfo`? Badge formatting can read entry directly — define `PlaybackUi.local_entry: Option<DownloadEntry>` or set `quality` to `Some(StreamInfo { urls: vec![], codec: entry.codec, tier: if Flac {Lossless} else {High}, delivered { bit_depth, sample_rate } })`). The synthetic `StreamInfo` approach keeps badge code unchanged; document it. `current_source = Some(PlaySource::Local(path))`. No network request. Prefetch for a local next track: `PlayerCmd::SetNext { track_id, source: Local(path) }` directly without ResolveStream.
  - Menus: track menu adds «Descargar» → `download_tracks(&[track.clone()], track.album_id())`; «Quitar descarga» (when `app.downloads.index.get(id).is_some()`) → `DownloadCmd::Remove`; album detail header + album menu adds «Descargar» → `download_tracks(&album_detail.tracks, Some(album_id))`; playlist detail header adds «Descargar» → `download_tracks(&playlist_detail.tracks, None)`. Label changes to «Quitar descarga» not applicable to collections.
- [ ] **Step 1: Write failing worker tests** (`src/downloads/worker.rs`, wiremock/local HTTP server, tempdir, `initial_index` empty, `download_dir` tempdir):
  - `multipart_flac_is_concatenated_in_order_and_indexed` (serve two segments "AAA" + "BBB"; respond `StreamResolved Ok(StreamInfo { urls: [url1,url2], codec: Flac, ...})`; expect file bytes `AAABBB`, `Completed`, `Index` entry resolves under tempdir; tagging failure tolerated)
  - `aac_fallback_saves_m4a_with_first_url`
  - `fetch_403_re_resolves_once` (first URL 403 → worker emits `NeedStream` again; respond with good URL → completes)
  - `cancel_removes_part_and_does_not_index`
  - `remove_deletes_file_empty_parents_and_index_entry` (keep unrelated file in root intact)
  - `orphan_parts_are_cleaned_on_start`
  - `completed_track_is_not_enqueued_twice`
  - `index_persists_to_disk_after_completion`
- [ ] **Step 2: Run** `cargo test downloads::` — Expected: FAIL.
- [ ] **Step 3: Implement worker + app integration + menu buttons**; i18n keys (`download`, `remove_download`, `downloading`, `download_failed`, `download_requires_login`, `toast_download_started`, etc.).
- [ ] **Step 4: Verify**: `cargo test` PASS; manual: download a track/album, see file in download dir, replay from Downloads/index offline (with network disconnected: local playback works).
- [ ] **Step 5: Commit** — `git commit -am "feat: worker de descargas con progreso, cancelación, reintentos y reproducción offline"`.

---

### Task 20: Descargas view and Ajustes (settings) page

**Files:**
- Create: `src/ui/downloads.rs`, `src/ui/settings.rs`
- Modify: `src/app.rs`, `src/ui/mod.rs`, `src/ui/shell.rs`, `src/ui/menus.rs` (playlist/album download buttons if not added), `src/api/worker.rs` (`WorkerCmd::SignOut` already exists), `src/i18n.rs`

**Interfaces:**
- Consumes: `downloads::{DownloadHandle, DownloadCmd, DownloadJobState, DownloadIndex, DownloadEntry, DownloadsUiState}` (state struct defined in Task 19), `config::{Prefs, LanguagePref, QualityPref}`, `covers::CoverCache`, `i18n::LanguagePref`.
- Produces:
```rust
// src/app.rs additions
impl App {
    pub fn sign_out(&mut self); // api.sign_out(); config.clear_auth(); save_config(); clear library/home/search/playlist/detail state; login = Idle; keep downloads + queue; open_view(View::Home) (shows Login)
    pub fn set_quality_pref(&mut self, q: QualityPref); // config.prefs.quality_pref; save_config
    pub fn set_download_dir(&mut self, dir: std::path::PathBuf); // config.prefs.download_dir = Some(dir); save_config; no migration; toast info
    pub fn set_concurrency(&mut self, n: u8); // clamp 1..=4; prefs + save + DownloadCmd::SetConcurrency
    pub fn clear_cover_cache(&mut self); // covers.clear(); toast
}
```
- Descargas view (`View::Downloads`, reachable without session): header title + «Elegir carpeta» button (rfd folder picker → `set_download_dir`; note text that only new downloads use it), «Abrir carpeta» button (`open::that(current or configured dir)` — if missing dir, open parent or toast), filter text box; section «En curso» (from `downloads.jobs`: title, state label: En cola / Resolviendo / Descargando with `ProgressBar` from received/total or indeterminate / Etiquetando / Error message / Cancelado, Cancel button → `DownloadCmd::Cancel`); section «Descargadas» (entries from index; filter by title/artist/album case-insensitive; row with cover thumb, title, artist, album, codec/size text localized, play button/double-click → `play_now` on entry as QueueTrack? Define: double-click plays the downloaded file by constructing a single-track queue from entry (QueueTrack from DownloadEntry) and `start_track` which finds the local index entry → offline works without network; delete button with confirm → `DownloadCmd::Remove`); empty state text when no downloads.
- Ajustes view (`View::Settings`): sections with headers (localized):
  - Cuenta: signed in → user id, country, note «Plan TIDAL: lossless 16/44.1; los badges MAX son informativos»; «Cerrar sesión» button → `sign_out()`; signed out → short text «Inicia sesión para acceder a tu biblioteca».
  - Reproducción: calidad preferida combo (Lossless preferido (FLAC) / Alta eficiencia (AAC 320)) → `set_quality_pref`; gapless row showing «Siempre activo» disabled.
  - Descargas: current folder path (`prefs.download_dir_or_default()`), «Cambiar carpeta…» (rfd), concurrencia steps 1–4 → `set_concurrency`; note existing downloads keep their location.
  - Apariencia: idioma radio/combo «Sistema / Español / English» → `app.set_language(pref)` (live), tema «Oscuro».
  - Almacenamiento: cover cache size formatted (B/KB/MB) + «Borrar caché» → `clear_cover_cache()`.
  - Acerca de: version `env!("CARGO_PKG_VERSION")`, license GPL-3.0, attribution Riptide, warning «Cliente no oficial; no afiliado a TIDAL. Usa credenciales públicas de cliente que TIDAL podría revocar», usage personal downloads note.
- i18n keys for all above labels plus `settings_account`, `settings_playback`, `settings_downloads`, `settings_appearance`, `settings_storage`, `settings_about`, `sign_out`, `sign_out_confirm`, `quality_lossless_pref`, `quality_high`, `downloads_in_progress`, `downloads_done`, `downloads_empty`, `choose_folder`, `open_folder`, `change_folder`, `concurrency`, `clear_cache`, `cache_size`, `about_unofficial`, etc.
- [ ] **Step 1: Write failing test** for pure formatting helpers used by settings/downloads: `format_bytes` (e.g., 0 B, 1023 B, 1.5 KB, MB) and `filter_entries` matching case-insensitively on title/artist/album — place in `src/ui/downloads.rs`/`settings.rs` with tests.
- [ ] **Step 2: Run** the helper tests — Expected: FAIL.
- [ ] **Step 3: Implement views + handlers + routes**; sidebar Descargas/Ajustes active for both signed-in and signed-out; language switch updates `app.lang` and labels everywhere immediately; `sign_out` navigates so Login view shows.
- [ ] **Step 4: Verify**: `cargo test` PASS; manual: change language live, sign out/in, change download folder leaves old downloads listed/playable, clear cache works.
- [ ] **Step 5: Commit** — `git commit -am "feat: vista Descargas y Ajustes con idioma en vivo, cuenta y almacenamiento"`.

---

### Task 21: Windows media controls (SMTC), shortcuts, window persistence and graceful shutdown

**Files:**
- Create: `src/media_controls.rs`
- Modify: `src/app.rs` (media integration, shortcuts, shutdown), `src/main.rs` (`mod media_controls;`), `src/ui/mod.rs` (no visual change), `src/i18n.rs`

**Interfaces:**
- Consumes: `souvlaki` 0.9, `player::PlayerEvent`, `playback` state, `api::models::cover_art_url`.
- Produces (`src/media_controls.rs`):
```rust
#[derive(Clone, Debug)]
pub enum MediaCmd {
    NowPlaying { title: Option<String>, artist: Option<String>, album: Option<String>, cover_url: Option<String>, duration: Option<std::time::Duration> },
    Playback(MediaPlaybackState), // Playing | Paused | Stopped
    Clear,
    Shutdown,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaPlaybackState { Playing, Paused, Stopped }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaControlEvent { Play, Pause, Toggle, Next, Previous, Stop, SeekBy(i64) }
pub fn spawn_media_controls(ctx: egui::Context) -> (std::sync::mpsc::Sender<MediaCmd>, tokio::sync::mpsc::UnboundedReceiver<MediaControlEvent>);
// Dedicated thread creates souvlaki::PlatformMediaControls (MediaControls::new), attaches callback forwarding mapped events + ctx.request_repaint(), then loops on MediaCmd applying set_metadata/set_playback/clear; exits on Shutdown or closed channel.
```
- Mapping `souvlaki::MediaControlEvent` → our `MediaControlEvent` (Play, Pause, Toggle, Next, Previous, Stop, Seek(SeekDirection::Forward/Backward by offset) → SeekBy(millis→seconds? use i64 seconds)). In App: events → `toggle_play_pause`, `next_manual`, `previous_manual`, `seek_to(current ± secs)`.
- App pushes `MediaCmd::NowPlaying` whenever current track changes (title, artists, album, cover URL 640 via `cover_art_url`, duration from track duration), `Playback(Playing/Paused/Stopped)` whenever status changes (Playing = Playing, Paused = Paused, Stopped/Loading/Error = Stopped), `Clear` when no track/sign-out.
- Shortcuts in `App::update` before UI: if `ctx.wants_keyboard_input()` skip text-affecting keys (Space, arrows); global: `Ctrl+Left` previous, `Ctrl+Right` next, `Ctrl+F` open Search + focus, `Ctrl+Q` send `ViewportCommand::Close`; non-typing: `Space` toggle play, `Esc` closes open modal (picker/confirm) or right panel if focused (builder keeps simple: closes picker/confirm, else clears search focus).
- Window persistence: `App::new` reads `config.prefs.window_size` and sets `ViewportBuilder::with_inner_size` (clamped min 1024×680 via pure `pub fn clamp_window_size([f32;2]) -> [f32;2]`); each `update` captures inner rect size when it changes (compare stored `last_window_size`), updates `prefs.window_size`; saved in `on_exit`/shutdown.
- Shutdown: implement `eframe::App::on_exit(&mut self, _gl: Option<&eframe::glow::Context>)` (builder adapts to eframe 0.38 signature): `settings_dirty` prefs (window size, volume, panel, shuffle/repeat, sorts) → `save_config`; `save_session` with queue snapshot + `current_position()`; `player.shutdown_blocking(Duration::from_secs(2))`; send `DownloadCmd::Shutdown`; `api.shutdown()`; media `Shutdown`. Ensure `tracing_appender` guard stays alive until exit (keep `WorkerGuard` in `main`).
- [ ] **Step 1: Write failing tests**: `clamp_window_size_enforces_minimum`; `media_event_mapping_maps_souvlaki_variants` (pure mapping fn from a simplified internal enum or souvlaki event constructed in test); `shortcuts_are_ignored_while_typing` pure helper `fn shortcut_allowed(text_focused: bool, action: ShortcutAction) -> bool`.
- [ ] **Step 2: Run** `cargo test` (new tests) — Expected: FAIL.
- [ ] **Step 3: Implement `media_controls.rs`, App wiring, shortcuts, window size, on_exit**.
- [ ] **Step 4: Verify**: `cargo test` PASS; manual: media keys play/pause/next/prev; SMTC overlay shows title/cover; closing the window leaves no `mpv.exe` (check `Get-Process mpv -ErrorAction SilentlyContinue`); window size restored next launch.
- [ ] **Step 5: Commit** — `git commit -am "feat: controles multimedia SMTC, atajos, tamaño de ventana y cierre limpio"`.

---

### Task 22: Release script, docs, license/notices and final verification

**Files:**
- Create: `LICENSE`, `THIRD_PARTY_NOTICES.md`, `README.md`, `scripts/build-release.ps1`
- Modify: any i18n/UI polish gaps found during the checklist pass

**Interfaces:**
- Consumes: all previous tasks.
- Produces:
  - `LICENSE`: GPL-3.0 full text (fetch from `https://www.gnu.org/licenses/gpl-3.0.txt`).
  - `THIRD_PARTY_NOTICES.md`: Riptide (GPL-3.0, API/auth/parser reference and code adaptation, link + copyright «Fezzik the Giant»); tidalapi/tiddl (source of the public client credentials); egui/eframe/egui_extras (MIT/Apache-2.0); Inter font (SIL OFL 1.1); mpv (GPL/LGPL, distributed as separate executable); souvlaki, lofty, rfd, tokio, reqwest, wiremock dev-only.
  - `README.md` (Spanish, with a short English summary section): qué es y aviso de cliente no oficial; requisitos (Windows 10/11 x64, cuenta TIDAL, mpv); instalación sin admin (`scripts/setup-toolchain.ps1`, `scripts/fetch-mpv.ps1`), build (`cargo build --release`), uso (`target\x86_64-pc-windows-gnu\release\tidal-desktop.exe` o `dist\tidal-desktop\tidal-desktop.exe`); inicio de sesión por código (abre URL, inicia sesión en navegador, autoriza; nunca se pide contraseña en la app); funciones (atajos, descargas, offline, idioma); limitaciones (plan TIDAL lossless 16/44.1, sin hi-res/Atmos, credenciales de cliente no oficiales que Tidal puede revocar, descargas solo uso personal, sin reanudación de descargas tras cierre, sin migración al cambiar carpeta); solución de problemas (mpv no encontrado, sesión expirada, sin red); licencia y créditos; tests (`cargo test`).
  - `scripts/build-release.ps1`: `cargo build --release`; creates `dist\tidal-desktop\`; copies `target\x86_64-pc-windows-gnu\release\tidal-desktop.exe`, `vendor\mpv\mpv.exe` → `dist\tidal-desktop\mpv\mpv.exe`, `README.md`, `LICENSE`, `THIRD_PARTY_NOTICES.md`; throws if any missing; prints resulting tree.
- [ ] **Step 1: Write LICENSE, THIRD_PARTY_NOTICES.md, README.md, scripts/build-release.ps1.**
- [ ] **Step 2: Full verification run**
  - `cargo fmt --all` then `cargo fmt --all -- --check`
  - `cargo test` — Expected: all tests PASS, no ignored network tests; optional mpv integration test passes when `vendor\mpv\mpv.exe` exists.
  - `cargo clippy --all-targets` — fix warnings that indicate real problems (allow only justified ones).
  - `powershell -ExecutionPolicy Bypass -File scripts\build-release.ps1` — Expected: `dist\tidal-desktop\tidal-desktop.exe` and `dist\tidal-desktop\mpv\mpv.exe` exist; launch the dist exe, window opens.
- [ ] **Step 3: Manual acceptance checklist (spec §5.13)** — run the 16 items on this PC with the user's Tidal account (user completes the browser login step; agent verifies the rest): build, first-run login + persistence, Home mixes, search, lossless playback controls + gapless, queue persistence, synced lyrics, favorites persistence, playlist editing, album download + tags/cover + offline play + delete, offline start with expired token + download dir change, SMTC/media keys, sign out/in keeps downloads, no orphan `mpv.exe`, UI fluent + ~0 % CPU when paused, language switch live + persisted.
- [ ] **Step 4: Fix defects found by the checklist, re-run `cargo test`, and commit** — `git add -A && git commit -m "docs: release script, README, licencias y verificación final"`.
