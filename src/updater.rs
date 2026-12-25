//! Installer auto-updater (Windows installed builds).
//!
//! The updater runs on its own worker thread with a small tokio runtime and
//! talks to the app only through [`UpdaterCommand`]/[`UpdaterEvent`] channels.
//! It fetches `latest.json` plus its detached Ed25519 signature, verifies the
//! signature over the exact raw manifest bytes BEFORE parsing or trusting the
//! JSON, validates the installer asset, and (only on eligible Windows builds)
//! streams the installer to `<cache_dir>/updates/RusTidal-Setup-<version>.exe`
//! while enforcing size and SHA-256 integrity. Partial downloads never become
//! the final file and are removed on error or cancellation.
//!
//! Failure events carry stable, language-neutral codes; all user-facing copy
//! is resolved in the UI layer.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine as _;
use ed25519_dalek::{Signature, VerifyingKey};
use futures::StreamExt;
use reqwest::redirect::Policy as RedirectPolicy;
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

/// Production Ed25519 public key (base64 of the raw 32-byte key).
pub const PRODUCTION_PUBLIC_KEY_B64: &str = "dqM7Lzrqa3cMdKo+zWLXDLFt8U5vhFqDDHjgIIstpMI=";
/// Release manifest URL (`latest.json`).
pub const DEFAULT_MANIFEST_URL: &str =
    "https://github.com/MaxiGP0/RusTidal-desktop/releases/latest/download/latest.json";
/// Detached manifest signature URL (`latest.json.sig`).
pub const DEFAULT_SIGNATURE_URL: &str =
    "https://github.com/MaxiGP0/RusTidal-desktop/releases/latest/download/latest.json.sig";
/// Human-facing latest release page.
pub const DEFAULT_RELEASES_URL: &str =
    "https://github.com/MaxiGP0/RusTidal-desktop/releases/latest";
/// Only installer asset URLs with this prefix are accepted.
pub const ASSET_URL_PREFIX: &str = "https://github.com/MaxiGP0/RusTidal-desktop/releases/download/";
/// Marker file placed next to the executable by the Windows installer.
pub const INSTALLER_MARKER: &str = "installer.marker";
/// Optional environment override that forces install eligibility on Windows.
pub const FORCE_INSTALLED_ENV: &str = "TIDAL_DESKTOP_FORCE_INSTALLED";
/// User-Agent sent with every updater request.
pub const USER_AGENT: &str = concat!("tidal-desktop-updater/", env!("CARGO_PKG_VERSION"));
/// Maximum accepted manifest size (64 KiB).
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024;
/// Maximum accepted signature file size (1 KiB).
pub const MAX_SIGNATURE_BYTES: usize = 1024;
/// Maximum accepted installer size (300 MiB).
pub const MAX_INSTALLER_BYTES: u64 = 300 * 1024 * 1024;
/// TCP/TLS connect timeout.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Total timeout for manifest and signature requests.
pub const MANIFEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Total timeout for the installer download.
pub const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
/// Progress events are coalesced to at most one per this many bytes.
const PROGRESS_STEP_BYTES: u64 = 512 * 1024;
/// Stale partial downloads older than this are cleaned up at worker startup.
const STALE_PART_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// Completed installers older than this are pruned, except the freshly
/// verified one. Recent installers are kept because another running desktop
/// instance may have a pending verified update waiting to launch.
const OLD_INSTALLER_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Windows `CREATE_NO_WINDOW` process creation flag.
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Silent installer arguments used on graceful exit.
pub const INSTALLER_ARGS: [&str; 5] = [
    "/VERYSILENT",
    "/SUPPRESSMSGBOXES",
    "/NORESTART",
    "/CLOSEAPPLICATIONS",
    "/AUTOUPDATE=1",
];

/// Installer arguments, exposed as a pure helper for tests and callers.
pub fn installer_args() -> [&'static str; 5] {
    INSTALLER_ARGS
}

/// Builds the installer command (without spawning it). Pure so tests can
/// inspect the program and arguments.
pub fn installer_command(installer_path: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new(installer_path);
    cmd.args(installer_args());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Spawns the verified installer detached (never waits for it). The caller
/// must only pass a path produced by a verified `Ready` event.
#[cfg_attr(test, allow(dead_code))]
pub fn spawn_installer_detached(installer_path: &Path) -> std::io::Result<()> {
    let mut cmd = installer_command(installer_path);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let _child = cmd.spawn()?;
    Ok(())
}

/// Installer eligibility: Windows only, and either the installer marker sits
/// next to the current executable or the optional force env var is `1`.
pub fn is_install_eligible(
    exe_path: Option<&Path>,
    is_windows: bool,
    force_installed: Option<&str>,
) -> bool {
    if !is_windows {
        return false;
    }
    if force_installed == Some("1") {
        return true;
    }
    exe_path
        .and_then(Path::parent)
        .map(|dir| dir.join(INSTALLER_MARKER).is_file())
        .unwrap_or(false)
}

/// Installer asset entry in the manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsInstallerAsset {
    pub url: String,
    pub sha256: String,
    pub size: u64,
}

/// Signed release manifest (`latest.json`). Unknown fields are ignored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateManifest {
    pub version: String,
    pub tag: String,
    pub published_at: String,
    pub notes_url: String,
    pub windows_installer: WindowsInstallerAsset,
}

/// Verified, validated update metadata ready to compare/download.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateInfo {
    pub version: String,
    pub tag: String,
    pub published_at: String,
    pub notes_url: String,
    pub installer_url: String,
    pub installer_sha256: String,
    pub installer_size: u64,
}

/// Updater failures. `Display` never includes response bodies or secrets.
#[derive(Debug, thiserror::Error)]
pub enum UpdaterError {
    #[error("network request failed")]
    Network,
    #[error("unexpected HTTP status {0}")]
    HttpStatus(u16),
    #[error("response exceeds size limit")]
    ResponseTooLarge,
    #[error("invalid updater configuration: {0}")]
    Config(&'static str),
    #[error("signature verification failed")]
    SignatureInvalid,
    #[error("manifest is invalid")]
    ManifestInvalid,
    #[error("installer URL is not allowed")]
    AssetUrlNotAllowed,
    #[error("installer checksum format is invalid")]
    ChecksumFormat,
    #[error("installer size is out of bounds")]
    SizeOutOfBounds,
    #[error("installer download failed")]
    Download,
    #[error("installer download returned HTTP status {0}")]
    DownloadStatus(u16),
    #[error("installer checksum mismatch")]
    ChecksumMismatch,
    #[error("installer size mismatch")]
    SizeMismatch,
    #[error("filesystem error")]
    Io,
}

impl UpdaterError {
    /// Stable language-neutral failure code carried by `Failed(code)`.
    pub fn code(&self) -> &'static str {
        match self {
            UpdaterError::Network | UpdaterError::HttpStatus(_) => "network",
            UpdaterError::ResponseTooLarge
            | UpdaterError::ManifestInvalid
            | UpdaterError::AssetUrlNotAllowed
            | UpdaterError::ChecksumFormat
            | UpdaterError::SizeOutOfBounds => "manifest",
            UpdaterError::SignatureInvalid => "signature",
            UpdaterError::Download | UpdaterError::DownloadStatus(_) => "download",
            UpdaterError::ChecksumMismatch | UpdaterError::SizeMismatch => "integrity",
            UpdaterError::Io => "io",
            UpdaterError::Config(_) => "config",
        }
    }
}

/// Commands accepted by the updater worker. `auto` is true only for the
/// startup automatic check; it decides whether `Ready` auto-installs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdaterCommand {
    Check { auto: bool },
    Shutdown,
}

/// Events emitted by the updater worker. `Failed` carries a failure code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdaterEvent {
    Checking,
    UpToDate,
    Available {
        version: String,
        releases_url: String,
    },
    Downloading {
        version: String,
        downloaded: u64,
        total: u64,
    },
    Ready {
        version: String,
        installer_path: PathBuf,
        installer_size: u64,
        installer_sha256: String,
        auto_install: bool,
    },
    Failed(String),
}

/// Injectable updater configuration.
#[derive(Clone, Debug)]
pub struct UpdaterConfig {
    pub manifest_url: String,
    pub signature_url: String,
    pub releases_url: String,
    pub asset_url_prefix: String,
    pub public_key_b64: String,
    pub current_version: String,
    pub cache_dir: PathBuf,
    pub eligible_install: bool,
}

impl UpdaterConfig {
    /// Production configuration. Only `cache_dir` and the eligibility inputs
    /// vary; the URLs, key and current version are fixed.
    pub fn production(
        cache_dir: PathBuf,
        current_exe: Option<&Path>,
        is_windows: bool,
        force_installed: Option<&str>,
    ) -> Self {
        Self {
            manifest_url: DEFAULT_MANIFEST_URL.to_owned(),
            signature_url: DEFAULT_SIGNATURE_URL.to_owned(),
            releases_url: DEFAULT_RELEASES_URL.to_owned(),
            asset_url_prefix: ASSET_URL_PREFIX.to_owned(),
            public_key_b64: PRODUCTION_PUBLIC_KEY_B64.to_owned(),
            current_version: env!("CARGO_PKG_VERSION").to_owned(),
            cache_dir,
            eligible_install: is_install_eligible(current_exe, is_windows, force_installed),
        }
    }
}

/// Worker command handle. Sending commands is non-blocking.
#[derive(Clone, Debug)]
pub struct UpdaterHandle {
    pub cmds: UnboundedSender<UpdaterCommand>,
}

impl UpdaterHandle {
    /// Queues a check. Returns false when the worker is already gone.
    pub fn check(&self, auto: bool) -> bool {
        self.cmds.send(UpdaterCommand::Check { auto }).is_ok()
    }

    /// Queues a non-blocking shutdown.
    pub fn shutdown(&self) {
        let _ = self.cmds.send(UpdaterCommand::Shutdown);
    }
}

/// Spawns the updater worker thread. Does not start a check by itself; the
/// caller sends `Check { auto: true }` when `prefs.auto_update` is enabled.
pub fn spawn_updater(
    config: UpdaterConfig,
    ctx: egui::Context,
) -> (UpdaterHandle, UnboundedReceiver<UpdaterEvent>) {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let handle = UpdaterHandle { cmds: cmd_tx };
    let thread_ctx = ctx.clone();
    let spawn_result = std::thread::Builder::new()
        .name("tidal-updater".to_owned())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("tidal-updater-io")
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(err) => {
                    tracing::warn!(reason = %err, "no se pudo iniciar el runtime del actualizador");
                    return;
                }
            };
            runtime.block_on(run_worker(config, thread_ctx, cmd_rx, event_tx));
            // Never block process exit on lingering DNS/blocking work.
            runtime.shutdown_background();
        });
    if let Err(err) = spawn_result {
        tracing::warn!(reason = %err, "no se pudo iniciar el hilo del actualizador");
    }
    (handle, event_rx)
}

fn emit(events: &UnboundedSender<UpdaterEvent>, ctx: &egui::Context, event: UpdaterEvent) {
    let _ = events.send(event);
    ctx.request_repaint();
}

async fn run_worker(
    config: UpdaterConfig,
    ctx: egui::Context,
    mut cmd_rx: UnboundedReceiver<UpdaterCommand>,
    events: UnboundedSender<UpdaterEvent>,
) {
    let client = match build_client() {
        Ok(client) => client,
        Err(err) => {
            while let Some(cmd) = cmd_rx.recv().await {
                match cmd {
                    UpdaterCommand::Shutdown => return,
                    UpdaterCommand::Check { .. } => {
                        emit(&events, &ctx, UpdaterEvent::Failed(err.code().to_owned()));
                    }
                }
            }
            return;
        }
    };
    sweep_updates_dir(&config.cache_dir.join("updates"), None);
    loop {
        let auto = match cmd_rx.recv().await {
            Some(UpdaterCommand::Check { auto }) => auto,
            Some(UpdaterCommand::Shutdown) | None => return,
        };
        // One check/download in flight: extra `Check` commands are coalesced
        // while the work future runs, and `Shutdown` cancels it (dropping the
        // download future removes any `.part` file through its drop guard).
        let work = run_update(&client, &config, auto, &events, &ctx);
        tokio::pin!(work);
        let mut shutdown = false;
        loop {
            tokio::select! {
                _ = &mut work => break,
                cmd = cmd_rx.recv() => match cmd {
                    Some(UpdaterCommand::Shutdown) | None => {
                        shutdown = true;
                        break;
                    }
                    Some(UpdaterCommand::Check { .. }) => {}
                }
            }
        }
        if shutdown {
            return;
        }
    }
}

fn build_client() -> Result<Client, UpdaterError> {
    let redirects = RedirectPolicy::custom(|attempt| {
        if attempt.previous().len() >= 8 || !is_allowed_redirect_url(attempt.url()) {
            attempt.stop()
        } else {
            attempt.follow()
        }
    });
    Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(MANIFEST_TIMEOUT)
        .redirect(redirects)
        .build()
        .map_err(|_| UpdaterError::Config("http client"))
}

async fn run_update(
    client: &Client,
    config: &UpdaterConfig,
    auto: bool,
    events: &UnboundedSender<UpdaterEvent>,
    ctx: &egui::Context,
) {
    emit(events, ctx, UpdaterEvent::Checking);
    if let Err(err) = check_for_update(client, config, auto, events, ctx).await {
        tracing::warn!(code = err.code(), auto, "la actualización falló");
        emit(events, ctx, UpdaterEvent::Failed(err.code().to_owned()));
    }
}

async fn check_for_update(
    client: &Client,
    config: &UpdaterConfig,
    auto: bool,
    events: &UnboundedSender<UpdaterEvent>,
    ctx: &egui::Context,
) -> Result<(), UpdaterError> {
    let signature_bytes = fetch_bounded(
        client,
        &config.signature_url,
        MANIFEST_TIMEOUT,
        MAX_SIGNATURE_BYTES,
    )
    .await?;
    let manifest_bytes = fetch_bounded(
        client,
        &config.manifest_url,
        MANIFEST_TIMEOUT,
        MAX_MANIFEST_BYTES,
    )
    .await?;
    // Signature verification happens BEFORE parsing or trusting the JSON.
    verify_manifest_bytes(&manifest_bytes, &signature_bytes, &config.public_key_b64)?;
    let manifest: UpdateManifest =
        serde_json::from_slice(&manifest_bytes).map_err(|_| UpdaterError::ManifestInvalid)?;
    let info = validate_manifest(manifest, &config.asset_url_prefix)?;
    if !is_newer_version(&config.current_version, &info.version) {
        emit(events, ctx, UpdaterEvent::UpToDate);
        return Ok(());
    }
    if !config.eligible_install {
        emit(
            events,
            ctx,
            UpdaterEvent::Available {
                version: info.version.clone(),
                releases_url: config.releases_url.clone(),
            },
        );
        return Ok(());
    }
    let installer_path = download_installer(client, config, &info, events, ctx).await?;
    emit(
        events,
        ctx,
        UpdaterEvent::Ready {
            version: info.version,
            installer_path,
            installer_size: info.installer_size,
            installer_sha256: info.installer_sha256,
            auto_install: auto,
        },
    );
    Ok(())
}

async fn fetch_bounded(
    client: &Client,
    url: &str,
    timeout: Duration,
    max_bytes: usize,
) -> Result<Vec<u8>, UpdaterError> {
    let response = client
        .get(url)
        .timeout(timeout)
        .send()
        .await
        .map_err(|_| UpdaterError::Network)?;
    if !response.status().is_success() {
        return Err(UpdaterError::HttpStatus(response.status().as_u16()));
    }
    read_bounded(response, max_bytes).await
}

async fn read_bounded(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, UpdaterError> {
    if let Some(length) = response.content_length()
        && length > max_bytes as u64
    {
        return Err(UpdaterError::ResponseTooLarge);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| UpdaterError::Network)? {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(UpdaterError::ResponseTooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn verifying_key(public_key_b64: &str) -> Result<VerifyingKey, UpdaterError> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(public_key_b64.trim())
        .map_err(|_| UpdaterError::Config("public key"))?;
    let key_bytes: [u8; 32] = bytes
        .try_into()
        .map_err(|_| UpdaterError::Config("public key"))?;
    VerifyingKey::from_bytes(&key_bytes).map_err(|_| UpdaterError::Config("public key"))
}

fn parse_signature(bytes: &[u8]) -> Result<Signature, UpdaterError> {
    let text = std::str::from_utf8(bytes).map_err(|_| UpdaterError::SignatureInvalid)?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(text.trim())
        .map_err(|_| UpdaterError::SignatureInvalid)?;
    let sig_bytes: [u8; 64] = decoded
        .try_into()
        .map_err(|_| UpdaterError::SignatureInvalid)?;
    Ok(Signature::from_bytes(&sig_bytes))
}

fn verify_manifest_bytes(
    manifest_bytes: &[u8],
    signature_bytes: &[u8],
    public_key_b64: &str,
) -> Result<(), UpdaterError> {
    let key = verifying_key(public_key_b64)?;
    let signature = parse_signature(signature_bytes)?;
    key.verify_strict(manifest_bytes, &signature)
        .map_err(|_| UpdaterError::SignatureInvalid)
}

/// Validates the asset URL allowlist, checksum format, size bounds and the
/// semver version, returning trusted [`UpdateInfo`].
pub fn validate_manifest(
    manifest: UpdateManifest,
    asset_url_prefix: &str,
) -> Result<UpdateInfo, UpdaterError> {
    let version = manifest.version.trim();
    if version.is_empty() || parse_version(version).is_none() {
        return Err(UpdaterError::ManifestInvalid);
    }
    if manifest.tag.trim().is_empty() || manifest.notes_url.trim().is_empty() {
        return Err(UpdaterError::ManifestInvalid);
    }
    let asset = manifest.windows_installer;
    let installer_url = asset.url.trim();
    if !is_allowed_asset_url(installer_url, asset_url_prefix) {
        return Err(UpdaterError::AssetUrlNotAllowed);
    }
    if !is_valid_sha256(&asset.sha256) {
        return Err(UpdaterError::ChecksumFormat);
    }
    if asset.size == 0 || asset.size > MAX_INSTALLER_BYTES {
        return Err(UpdaterError::SizeOutOfBounds);
    }
    Ok(UpdateInfo {
        version: version.to_owned(),
        tag: manifest.tag,
        published_at: manifest.published_at,
        notes_url: manifest.notes_url,
        installer_url: installer_url.to_owned(),
        installer_sha256: asset.sha256.to_ascii_lowercase(),
        installer_size: asset.size,
    })
}

fn is_allowed_asset_url(url: &str, prefix: &str) -> bool {
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let (Ok(parsed), Ok(base)) = (Url::parse(url), Url::parse(prefix)) else {
        return false;
    };
    if !base.path().ends_with('/') {
        return false;
    }
    if parsed.scheme() != base.scheme()
        || parsed.host_str() != base.host_str()
        || parsed.port_or_known_default() != base.port_or_known_default()
    {
        return false;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return false;
    }
    let base_path = base.path();
    let path = parsed.path();
    if !path.starts_with(base_path) || path.len() <= base_path.len() {
        return false;
    }
    let lower = path.to_ascii_lowercase();
    !lower.contains("%2e")
        && !lower.contains("%2f")
        && !path
            .split('/')
            .any(|segment| segment == "." || segment == "..")
}

/// Redirects are followed only to HTTPS GitHub hosts (GitHub release assets
/// redirect to `*.githubusercontent.com`). Anything else is treated as a
/// non-success response instead of being fetched.
fn is_allowed_redirect_url(url: &Url) -> bool {
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    if url.port().is_some() && url.port_or_known_default() != Some(443) {
        return false;
    }
    match url.host_str() {
        Some("github.com") => true,
        Some(host) => host.ends_with(".githubusercontent.com"),
        None => false,
    }
}

/// Re-verifies a cached installer's exact byte size and SHA-256 before launch.
pub fn verify_installer_file(
    path: &Path,
    expected_size: u64,
    expected_sha256: &str,
) -> Result<(), UpdaterError> {
    if expected_size == 0
        || expected_size > MAX_INSTALLER_BYTES
        || !is_valid_sha256(expected_sha256)
    {
        return Err(UpdaterError::ManifestInvalid);
    }
    let metadata = std::fs::metadata(path).map_err(|_| UpdaterError::Io)?;
    if !metadata.is_file() {
        return Err(UpdaterError::Io);
    }
    if metadata.len() != expected_size {
        return Err(UpdaterError::SizeMismatch);
    }
    let mut file = std::fs::File::open(path).map_err(|_| UpdaterError::Io)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        use std::io::Read as _;
        let read = file.read(&mut buffer).map_err(|_| UpdaterError::Io)?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        if total > expected_size {
            return Err(UpdaterError::SizeMismatch);
        }
        hasher.update(&buffer[..read]);
    }
    if total != expected_size {
        return Err(UpdaterError::SizeMismatch);
    }
    if hex_lower(&hasher.finalize()) != expected_sha256.to_ascii_lowercase() {
        return Err(UpdaterError::ChecksumMismatch);
    }
    Ok(())
}

/// Removes stale `.part` files and old updater installers from `updates_dir`.
/// Only files older than [`STALE_PART_MAX_AGE`] / [`OLD_INSTALLER_MAX_AGE`] are
/// removed, and `keep` (the freshly verified installer file name) is never
/// deleted. Recent installers may belong to another instance's pending update
/// so worker startup must not delete them.
fn sweep_updates_dir(updates_dir: &Path, keep: Option<&str>) {
    let Ok(entries) = std::fs::read_dir(updates_dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let is_part = name.ends_with(".part");
        let is_installer = name.starts_with("RusTidal-Setup-") && name.ends_with(".exe");
        if !is_part && !is_installer {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let age = metadata
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .unwrap_or(Duration::ZERO);
        let stale = if is_part {
            age >= STALE_PART_MAX_AGE
        } else {
            Some(name) != keep && age >= OLD_INSTALLER_MAX_AGE
        };
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Refreshes a cache-hit installer's modification time so another instance's
/// age-based startup sweep does not immediately prune a recently verified file.
fn refresh_installer_retention(path: &Path) {
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        const FILE_SHARE_READ: u32 = 0x1;
        const FILE_SHARE_WRITE: u32 = 0x2;
        const FILE_SHARE_DELETE: u32 = 0x4;
        // Request only attribute-write access and share read/write/delete so
        // another instance executing the installer is not blocked by this
        // brief timestamp refresh.
        std::fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(path)
    };
    #[cfg(not(windows))]
    let file = std::fs::OpenOptions::new().write(true).open(path);
    if let Ok(file) = file {
        let _ = file.set_modified(std::time::SystemTime::now());
    }
}

fn is_valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

struct PartGuard {
    path: PathBuf,
    armed: bool,
}

impl Drop for PartGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

async fn download_installer(
    client: &Client,
    config: &UpdaterConfig,
    info: &UpdateInfo,
    events: &UnboundedSender<UpdaterEvent>,
    ctx: &egui::Context,
) -> Result<PathBuf, UpdaterError> {
    let version = info.version.trim();
    if version.is_empty() || !version_is_filename_safe(version) {
        return Err(UpdaterError::ManifestInvalid);
    }
    let updates_dir = config.cache_dir.join("updates");
    tokio::fs::create_dir_all(&updates_dir)
        .await
        .map_err(|_| UpdaterError::Io)?;
    let file_name = format!("RusTidal-Setup-{version}.exe");
    let target = updates_dir.join(&file_name);
    // Per-process partial name: another instance downloading the same version
    // must not truncate or delete this instance's in-flight file.
    let part_name = format!("{file_name}.{}.part", std::process::id());
    let part_path = updates_dir.join(&part_name);
    let _ = tokio::fs::remove_file(&part_path).await;
    let mut guard = PartGuard {
        path: part_path.clone(),
        armed: true,
    };
    let response = client
        .get(&info.installer_url)
        .timeout(DOWNLOAD_TIMEOUT)
        .send()
        .await
        .map_err(|_| UpdaterError::Download)?;
    if !response.status().is_success() {
        return Err(UpdaterError::DownloadStatus(response.status().as_u16()));
    }
    if let Some(length) = response.content_length()
        && length != info.installer_size
    {
        return Err(UpdaterError::SizeMismatch);
    }
    emit(
        events,
        ctx,
        UpdaterEvent::Downloading {
            version: info.version.clone(),
            downloaded: 0,
            total: info.installer_size,
        },
    );
    let mut file = tokio::fs::File::create(&part_path)
        .await
        .map_err(|_| UpdaterError::Io)?;
    let mut hasher = Sha256::new();
    let mut stream = response.bytes_stream();
    let mut downloaded: u64 = 0;
    let mut last_emitted: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| UpdaterError::Download)?;
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        if downloaded > info.installer_size || downloaded > MAX_INSTALLER_BYTES {
            return Err(UpdaterError::SizeMismatch);
        }
        file.write_all(&chunk).await.map_err(|_| UpdaterError::Io)?;
        hasher.update(&chunk);
        if last_emitted == 0
            || downloaded - last_emitted >= PROGRESS_STEP_BYTES
            || downloaded == info.installer_size
        {
            last_emitted = downloaded;
            emit(
                events,
                ctx,
                UpdaterEvent::Downloading {
                    version: info.version.clone(),
                    downloaded,
                    total: info.installer_size,
                },
            );
        }
    }
    file.flush().await.map_err(|_| UpdaterError::Io)?;
    drop(file);
    if downloaded != info.installer_size {
        return Err(UpdaterError::SizeMismatch);
    }
    let digest = hex_lower(&hasher.finalize());
    if digest != info.installer_sha256 {
        return Err(UpdaterError::ChecksumMismatch);
    }
    // Another instance may already have produced the same verified installer:
    // keep it (our .part is removed by the guard) instead of replacing a file
    // that instance may be about to launch.
    if verify_installer_file(&target, info.installer_size, &info.installer_sha256).is_ok() {
        refresh_installer_retention(&target);
        return Ok(target);
    }
    // Windows rename fails if the destination exists; remove any stale/invalid copy.
    let _ = tokio::fs::remove_file(&target).await;
    if tokio::fs::rename(&part_path, &target).await.is_err() {
        // Another instance may have won the same rename race with an identical
        // verified installer; accept it and let the guard drop our `.part`.
        if verify_installer_file(&target, info.installer_size, &info.installer_sha256).is_ok() {
            refresh_installer_retention(&target);
            return Ok(target);
        }
        return Err(UpdaterError::Io);
    }
    guard.armed = false;
    sweep_updates_dir(&updates_dir, Some(&file_name));
    Ok(target)
}

fn version_is_filename_safe(version: &str) -> bool {
    !version.is_empty()
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Parsed semver core plus optional pre-release identifiers. Build metadata
/// is ignored for ordering.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Version {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Vec<PreIdent>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PreIdent {
    Numeric(u64),
    Alpha(String),
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => cmp_pre(&self.pre, &other.pre),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn cmp_pre(a: &[PreIdent], b: &[PreIdent]) -> Ordering {
    for (left, right) in a.iter().zip(b.iter()) {
        let ord = match (left, right) {
            (PreIdent::Numeric(x), PreIdent::Numeric(y)) => x.cmp(y),
            (PreIdent::Numeric(_), PreIdent::Alpha(_)) => Ordering::Less,
            (PreIdent::Alpha(_), PreIdent::Numeric(_)) => Ordering::Greater,
            (PreIdent::Alpha(x), PreIdent::Alpha(y)) => x.cmp(y),
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

fn valid_ident(ident: &str) -> bool {
    !ident.is_empty() && ident.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

fn parse_numeric(part: &str) -> Option<u64> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if part.len() > 1 && part.starts_with('0') {
        return None;
    }
    part.parse::<u64>().ok()
}

fn parse_version(raw: &str) -> Option<Version> {
    let raw = raw.trim();
    let raw = raw
        .strip_prefix('v')
        .or_else(|| raw.strip_prefix('V'))
        .unwrap_or(raw);
    if raw.is_empty() {
        return None;
    }
    let (core_pre, build) = match raw.split_once('+') {
        Some((left, right)) => (left, Some(right)),
        None => (raw, None),
    };
    if let Some(build) = build
        && !build.split('.').all(valid_ident)
    {
        return None;
    }
    let (core, pre) = match core_pre.split_once('-') {
        Some((left, right)) => (left, Some(right)),
        None => (core_pre, None),
    };
    let mut parts = core.split('.');
    let major = parse_numeric(parts.next()?)?;
    let minor = parse_numeric(parts.next()?)?;
    let patch = parse_numeric(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    let mut pre_idents = Vec::new();
    if let Some(pre) = pre {
        if pre.is_empty() {
            return None;
        }
        for ident in pre.split('.') {
            if !valid_ident(ident) {
                return None;
            }
            if ident.bytes().all(|b| b.is_ascii_digit()) {
                pre_idents.push(PreIdent::Numeric(parse_numeric(ident)?));
            } else {
                pre_idents.push(PreIdent::Alpha(ident.to_owned()));
            }
        }
    }
    Some(Version {
        major,
        minor,
        patch,
        pre: pre_idents,
    })
}

/// True only when `candidate` is a strictly newer semver than `current`.
/// Build metadata is ignored; a pre-release sorts before its release. Invalid
/// versions never count as an update.
pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    match (parse_version(current), parse_version(candidate)) {
        (Some(current), Some(candidate)) => candidate > current,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn signing_key() -> SigningKey {
        SigningKey::from_bytes(&[7u8; 32])
    }

    fn public_key_b64(signing: &SigningKey) -> String {
        base64::engine::general_purpose::STANDARD.encode(signing.verifying_key().to_bytes())
    }

    fn test_manifest_json(
        version: &str,
        asset_url: &str,
        sha256: &str,
        size: u64,
        extra_root: &str,
    ) -> Vec<u8> {
        format!(
            r#"{{"version":"{version}","tag":"v{version}","published_at":"2026-01-01T00:00:00Z","notes_url":"https://example.invalid/releases/notes","windows_installer":{{"url":"{asset_url}","sha256":"{sha256}","size":{size}}}{extra_root}}}"#
        )
        .into_bytes()
    }

    async fn mount_manifest(server: &MockServer, manifest_bytes: &[u8], signing: &SigningKey) {
        let signature = base64::engine::general_purpose::STANDARD
            .encode(signing.sign(manifest_bytes).to_bytes());
        Mock::given(method("GET"))
            .and(path("/latest.json"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(manifest_bytes.to_vec()))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/latest.json.sig"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(format!("\n {signature} \n").into_bytes()),
            )
            .mount(server)
            .await;
    }

    fn test_config(
        server: &MockServer,
        cache_dir: &Path,
        current_version: &str,
        eligible_install: bool,
        signing: &SigningKey,
    ) -> UpdaterConfig {
        UpdaterConfig {
            manifest_url: format!("{}/latest.json", server.uri()),
            signature_url: format!("{}/latest.json.sig", server.uri()),
            releases_url: "https://example.invalid/releases/latest".to_owned(),
            asset_url_prefix: format!("{}/releases/download/", server.uri()),
            public_key_b64: public_key_b64(signing),
            current_version: current_version.to_owned(),
            cache_dir: cache_dir.to_path_buf(),
            eligible_install,
        }
    }

    async fn next_event(rx: &mut UnboundedReceiver<UpdaterEvent>) -> UpdaterEvent {
        tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("timed out waiting for updater event")
            .expect("updater channel closed")
    }

    async fn collect_until_terminal(rx: &mut UnboundedReceiver<UpdaterEvent>) -> Vec<UpdaterEvent> {
        let mut events = Vec::new();
        loop {
            let event = next_event(rx).await;
            let terminal = matches!(
                event,
                UpdaterEvent::UpToDate
                    | UpdaterEvent::Available { .. }
                    | UpdaterEvent::Ready { .. }
                    | UpdaterEvent::Failed(_)
            );
            events.push(event);
            if terminal {
                return events;
            }
        }
    }

    #[test]
    fn version_compare_is_strict_semver_with_simple_prerelease() {
        assert!(!is_newer_version("0.1.0", "0.1.0"));
        assert!(is_newer_version("0.1.0", "0.1.1"));
        assert!(is_newer_version("0.1.0", "0.2.0"));
        assert!(is_newer_version("0.1.0", "1.0.0"));
        assert!(!is_newer_version("0.2.0", "0.1.9"));
        assert!(!is_newer_version("1.0.0", "0.9.9"));

        // Optional leading `v` and ignored build metadata.
        assert!(is_newer_version("v0.1.0", "v0.2.0"));
        assert!(!is_newer_version("0.1.0+build.5", "0.1.0+build.6"));
        assert!(is_newer_version("0.1.0+abc", "0.1.1+def"));
        assert!(is_newer_version("0.1.0", "v1.0.0-rc.1"));

        // Pre-releases sort before their release and among themselves.
        assert!(!is_newer_version("0.2.0", "0.2.0-rc.1"));
        assert!(is_newer_version("0.2.0-rc.1", "0.2.0"));
        assert!(is_newer_version("0.2.0-alpha.1", "0.2.0-alpha.2"));
        assert!(is_newer_version("0.2.0-alpha.2", "0.2.0-alpha.10"));
        assert!(is_newer_version("0.2.0-alpha", "0.2.0-beta"));
        assert!(is_newer_version("0.2.0-alpha", "0.2.0-alpha.1"));
        assert!(!is_newer_version("0.2.0-beta", "0.2.0-alpha"));

        // Invalid versions never count as an update.
        assert!(!is_newer_version("0.1.0", "not-a-version"));
        assert!(!is_newer_version("0.1.0", "0.2"));
        assert!(!is_newer_version("0.1.0", "0.2.0.1"));
        assert!(!is_newer_version("0.1.0", "01.2.0"));
        assert!(!is_newer_version("0.1.0", ""));
        assert!(!is_newer_version("invalid", "1.0.0"));
    }

    #[test]
    fn installer_helpers_expose_silent_args_and_command() {
        let expected = [
            "/VERYSILENT",
            "/SUPPRESSMSGBOXES",
            "/NORESTART",
            "/CLOSEAPPLICATIONS",
            "/AUTOUPDATE=1",
        ];
        assert_eq!(installer_args(), expected);
        let path = Path::new(r"C:\cache\updates\RusTidal-Setup-0.2.0.exe");
        let cmd = installer_command(path);
        assert_eq!(cmd.get_program(), path.as_os_str());
        let args: Vec<String> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, expected);
        assert_eq!(
            USER_AGENT,
            format!("tidal-desktop-updater/{}", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn production_config_uses_expected_endpoints_key_and_version() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("RusTidal.exe");
        let config = UpdaterConfig::production(dir.path().to_path_buf(), Some(&exe), false, None);
        assert_eq!(config.manifest_url, DEFAULT_MANIFEST_URL);
        assert_eq!(config.signature_url, DEFAULT_SIGNATURE_URL);
        assert_eq!(config.releases_url, DEFAULT_RELEASES_URL);
        assert_eq!(config.asset_url_prefix, ASSET_URL_PREFIX);
        assert_eq!(config.public_key_b64, PRODUCTION_PUBLIC_KEY_B64);
        assert_eq!(config.current_version, env!("CARGO_PKG_VERSION"));
        assert!(!config.eligible_install);
    }

    #[test]
    fn install_eligibility_requires_windows_and_marker_or_force() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("RusTidal.exe");
        assert!(!is_install_eligible(Some(&exe), false, Some("1")));
        assert!(!is_install_eligible(Some(&exe), true, None));
        assert!(!is_install_eligible(Some(&exe), true, Some("0")));
        assert!(is_install_eligible(Some(&exe), true, Some("1")));
        std::fs::write(dir.path().join(INSTALLER_MARKER), b"installed").unwrap();
        assert!(is_install_eligible(Some(&exe), true, None));
        assert!(!is_install_eligible(Some(&exe), false, None));
        assert!(!is_install_eligible(None, true, None));
        assert!(is_install_eligible(None, true, Some("1")));
    }

    fn sample_manifest() -> UpdateManifest {
        UpdateManifest {
            version: "0.2.0".to_owned(),
            tag: "v0.2.0".to_owned(),
            published_at: "2026-01-01T00:00:00Z".to_owned(),
            notes_url: "https://example.invalid/releases".to_owned(),
            windows_installer: WindowsInstallerAsset {
                url: format!("{ASSET_URL_PREFIX}v0.2.0/RusTidal-Setup-0.2.0.exe"),
                sha256: "a".repeat(64),
                size: 1024,
            },
        }
    }

    #[test]
    fn manifest_validation_enforces_asset_allowlist_checksum_and_size() {
        let info = validate_manifest(sample_manifest(), ASSET_URL_PREFIX).unwrap();
        assert_eq!(info.version, "0.2.0");
        assert_eq!(info.installer_sha256, "a".repeat(64));
        assert_eq!(info.installer_size, 1024);

        let mut bad_url = sample_manifest();
        bad_url.windows_installer.url =
            "https://evil.example/RusTidal-desktop/releases/download/v0.2.0/x.exe".to_owned();
        assert!(matches!(
            validate_manifest(bad_url, ASSET_URL_PREFIX),
            Err(UpdaterError::AssetUrlNotAllowed)
        ));
        let mut prefix_only = sample_manifest();
        prefix_only.windows_installer.url = ASSET_URL_PREFIX.to_owned();
        assert!(matches!(
            validate_manifest(prefix_only, ASSET_URL_PREFIX),
            Err(UpdaterError::AssetUrlNotAllowed)
        ));
        let mut space_url = sample_manifest();
        space_url.windows_installer.url = format!("{ASSET_URL_PREFIX}v0.2.0/a b.exe");
        assert!(matches!(
            validate_manifest(space_url, ASSET_URL_PREFIX),
            Err(UpdaterError::AssetUrlNotAllowed)
        ));

        let mut short_sha = sample_manifest();
        short_sha.windows_installer.sha256 = "abc".to_owned();
        assert!(matches!(
            validate_manifest(short_sha, ASSET_URL_PREFIX),
            Err(UpdaterError::ChecksumFormat)
        ));
        let mut non_hex = sample_manifest();
        non_hex.windows_installer.sha256 = "z".repeat(64);
        assert!(matches!(
            validate_manifest(non_hex, ASSET_URL_PREFIX),
            Err(UpdaterError::ChecksumFormat)
        ));

        let mut zero_size = sample_manifest();
        zero_size.windows_installer.size = 0;
        assert!(matches!(
            validate_manifest(zero_size, ASSET_URL_PREFIX),
            Err(UpdaterError::SizeOutOfBounds)
        ));
        let mut huge = sample_manifest();
        huge.windows_installer.size = MAX_INSTALLER_BYTES + 1;
        assert!(matches!(
            validate_manifest(huge, ASSET_URL_PREFIX),
            Err(UpdaterError::SizeOutOfBounds)
        ));

        let mut bad_version = sample_manifest();
        bad_version.version = "banana".to_owned();
        assert!(matches!(
            validate_manifest(bad_version, ASSET_URL_PREFIX),
            Err(UpdaterError::ManifestInvalid)
        ));
        let mut empty_tag = sample_manifest();
        empty_tag.tag = String::new();
        assert!(matches!(
            validate_manifest(empty_tag, ASSET_URL_PREFIX),
            Err(UpdaterError::ManifestInvalid)
        ));
    }

    #[test]
    fn manifest_schema_ignores_unknown_fields_and_requires_core_fields() {
        let json = format!(
            r#"{{
                "version": "v0.3.0",
                "tag": "v0.3.0",
                "published_at": "2026-02-01T00:00:00Z",
                "notes_url": "https://example.invalid/notes",
                "extra": {{"ignored": true}},
                "windows_installer": {{
                    "url": "{ASSET_URL_PREFIX}v0.3.0/RusTidal-Setup-0.3.0.exe",
                    "sha256": "{}",
                    "size": 2048,
                    "sig": "ignored"
                }}
            }}"#,
            "AB".repeat(32)
        );
        let manifest: UpdateManifest = serde_json::from_str(&json).unwrap();
        let info = validate_manifest(manifest, ASSET_URL_PREFIX).unwrap();
        assert_eq!(info.version, "v0.3.0");
        assert_eq!(info.installer_sha256, "ab".repeat(32));

        let missing = r#"{"version":"0.3.0","tag":"v0.3.0","published_at":"x","notes_url":"y"}"#;
        assert!(serde_json::from_str::<UpdateManifest>(missing).is_err());
    }

    #[test]
    fn failure_codes_are_stable_and_language_neutral() {
        assert_eq!(UpdaterError::Network.code(), "network");
        assert_eq!(UpdaterError::HttpStatus(503).code(), "network");
        assert_eq!(UpdaterError::ResponseTooLarge.code(), "manifest");
        assert_eq!(UpdaterError::SignatureInvalid.code(), "signature");
        assert_eq!(UpdaterError::ManifestInvalid.code(), "manifest");
        assert_eq!(UpdaterError::AssetUrlNotAllowed.code(), "manifest");
        assert_eq!(UpdaterError::ChecksumFormat.code(), "manifest");
        assert_eq!(UpdaterError::SizeOutOfBounds.code(), "manifest");
        assert_eq!(UpdaterError::Download.code(), "download");
        assert_eq!(UpdaterError::ChecksumMismatch.code(), "integrity");
        assert_eq!(UpdaterError::SizeMismatch.code(), "integrity");
        assert_eq!(UpdaterError::Io.code(), "io");
        assert_eq!(UpdaterError::Config("x").code(), "config");
    }

    #[tokio::test]
    async fn verified_newer_release_emits_available_when_not_eligible_and_never_downloads() {
        let server = MockServer::start().await;
        let signing = signing_key();
        let cache = tempfile::tempdir().unwrap();
        let asset_path = "/releases/download/v0.2.0/RusTidal-Setup-0.2.0.exe";
        let asset_url = format!("{}{}", server.uri(), asset_path);
        let bytes = b"installer-bytes";
        let manifest = test_manifest_json(
            "0.2.0",
            &asset_url,
            &hex_lower(&Sha256::digest(bytes)),
            bytes.len() as u64,
            r#","extra":"ignored""#,
        );
        mount_manifest(&server, &manifest, &signing).await;
        Mock::given(method("GET"))
            .and(path(asset_path))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.to_vec()))
            .expect(0)
            .mount(&server)
            .await;

        let config = test_config(&server, cache.path(), "0.1.0", false, &signing);
        let (handle, mut rx) = spawn_updater(config, egui::Context::default());
        assert!(handle.check(true));
        let events = collect_until_terminal(&mut rx).await;
        assert_eq!(
            events,
            vec![
                UpdaterEvent::Checking,
                UpdaterEvent::Available {
                    version: "0.2.0".to_owned(),
                    releases_url: "https://example.invalid/releases/latest".to_owned(),
                },
            ]
        );
        assert!(!cache.path().join("updates").exists());
        handle.shutdown();
    }

    #[tokio::test]
    async fn eligible_release_downloads_verifies_and_emits_ready_auto_and_manual() {
        let server = MockServer::start().await;
        let signing = signing_key();
        let cache = tempfile::tempdir().unwrap();
        let asset_path = "/releases/download/v0.2.0/RusTidal-Setup-0.2.0.exe";
        let asset_url = format!("{}{}", server.uri(), asset_path);
        let bytes: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        let manifest = test_manifest_json(
            "0.2.0",
            &asset_url,
            &hex_lower(&Sha256::digest(&bytes)),
            bytes.len() as u64,
            "",
        );
        mount_manifest(&server, &manifest, &signing).await;
        Mock::given(method("GET"))
            .and(path(asset_path))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
            .expect(2)
            .mount(&server)
            .await;

        let config = test_config(&server, cache.path(), "0.1.0", true, &signing);
        let (handle, mut rx) = spawn_updater(config, egui::Context::default());

        handle.check(true);
        let events = collect_until_terminal(&mut rx).await;
        let expected_path = cache
            .path()
            .join("updates")
            .join("RusTidal-Setup-0.2.0.exe");
        assert_eq!(events.first(), Some(&UpdaterEvent::Checking));
        assert!(events.iter().any(|ev| matches!(
            ev,
            UpdaterEvent::Downloading { version, total, .. }
                if version == "0.2.0" && *total == 4096
        )));
        assert_eq!(
            events.last(),
            Some(&UpdaterEvent::Ready {
                version: "0.2.0".to_owned(),
                installer_path: expected_path.clone(),
                installer_size: bytes.len() as u64,
                installer_sha256: hex_lower(&Sha256::digest(&bytes)),
                auto_install: true,
            })
        );
        assert_eq!(std::fs::read(&expected_path).unwrap(), bytes);
        let leftover_parts: Vec<_> = std::fs::read_dir(cache.path().join("updates"))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".part"))
            .collect();
        assert!(
            leftover_parts.is_empty(),
            "no debe quedar ningún .part tras verificar: {leftover_parts:?}"
        );

        // A manual check emits Ready with auto_install = false.
        handle.check(false);
        let events = collect_until_terminal(&mut rx).await;
        assert_eq!(
            events.last(),
            Some(&UpdaterEvent::Ready {
                version: "0.2.0".to_owned(),
                installer_path: expected_path,
                installer_size: bytes.len() as u64,
                installer_sha256: hex_lower(&Sha256::digest(&bytes)),
                auto_install: false,
            })
        );
        let leftover_parts: Vec<_> = std::fs::read_dir(cache.path().join("updates"))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".part"))
            .collect();
        assert!(leftover_parts.is_empty(), "{leftover_parts:?}");
        handle.shutdown();
    }

    #[tokio::test]
    async fn up_to_date_release_emits_up_to_date_without_download() {
        let server = MockServer::start().await;
        let signing = signing_key();
        let cache = tempfile::tempdir().unwrap();
        let asset_path = "/releases/download/v0.1.0/RusTidal-Setup-0.1.0.exe";
        let asset_url = format!("{}{}", server.uri(), asset_path);
        let manifest = test_manifest_json("0.1.0", &asset_url, &"a".repeat(64), 10, "");
        mount_manifest(&server, &manifest, &signing).await;
        Mock::given(method("GET"))
            .and(path(asset_path))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"x".to_vec()))
            .expect(0)
            .mount(&server)
            .await;

        let config = test_config(&server, cache.path(), "0.1.0", true, &signing);
        let (handle, mut rx) = spawn_updater(config, egui::Context::default());
        handle.check(true);
        let events = collect_until_terminal(&mut rx).await;
        assert_eq!(events, vec![UpdaterEvent::Checking, UpdaterEvent::UpToDate]);
        handle.shutdown();
    }

    #[tokio::test]
    async fn bad_signature_fails_before_manifest_parsing_or_download() {
        let server = MockServer::start().await;
        let signing = signing_key();
        let other_signing = SigningKey::from_bytes(&[9u8; 32]);
        let cache = tempfile::tempdir().unwrap();
        let asset_path = "/releases/download/v0.2.0/RusTidal-Setup-0.2.0.exe";
        // Even with garbage JSON, signature verification must run first and
        // report a signature failure rather than a manifest/parse failure.
        let manifest = b"not json at all".to_vec();
        mount_manifest(&server, &manifest, &other_signing).await;
        Mock::given(method("GET"))
            .and(path(asset_path))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"x".to_vec()))
            .expect(0)
            .mount(&server)
            .await;

        let config = test_config(&server, cache.path(), "0.1.0", true, &signing);
        let (handle, mut rx) = spawn_updater(config, egui::Context::default());
        handle.check(false);
        let events = collect_until_terminal(&mut rx).await;
        assert_eq!(
            events,
            vec![
                UpdaterEvent::Checking,
                UpdaterEvent::Failed("signature".to_owned())
            ]
        );
        handle.shutdown();
    }

    #[tokio::test]
    async fn signed_invalid_json_fails_as_manifest() {
        let server = MockServer::start().await;
        let signing = signing_key();
        let cache = tempfile::tempdir().unwrap();
        let manifest = b"{\"version\": 3}".to_vec();
        mount_manifest(&server, &manifest, &signing).await;
        let config = test_config(&server, cache.path(), "0.1.0", true, &signing);
        let (handle, mut rx) = spawn_updater(config, egui::Context::default());
        handle.check(false);
        let events = collect_until_terminal(&mut rx).await;
        assert_eq!(
            events,
            vec![
                UpdaterEvent::Checking,
                UpdaterEvent::Failed("manifest".to_owned())
            ]
        );
        handle.shutdown();
    }

    #[tokio::test]
    async fn disallowed_asset_url_fails_without_fetching_asset() {
        let server = MockServer::start().await;
        let signing = signing_key();
        let cache = tempfile::tempdir().unwrap();
        let manifest = test_manifest_json(
            "0.2.0",
            "https://evil.example/download/RusTidal-Setup-0.2.0.exe",
            &"a".repeat(64),
            10,
            "",
        );
        mount_manifest(&server, &manifest, &signing).await;
        let config = test_config(&server, cache.path(), "0.1.0", true, &signing);
        let (handle, mut rx) = spawn_updater(config, egui::Context::default());
        handle.check(true);
        let events = collect_until_terminal(&mut rx).await;
        assert_eq!(
            events,
            vec![
                UpdaterEvent::Checking,
                UpdaterEvent::Failed("manifest".to_owned())
            ]
        );
        assert!(!cache.path().join("updates").exists());
        handle.shutdown();
    }

    #[tokio::test]
    async fn checksum_mismatch_cleans_part_file_and_never_writes_target() {
        let server = MockServer::start().await;
        let signing = signing_key();
        let cache = tempfile::tempdir().unwrap();
        let asset_path = "/releases/download/v0.2.0/RusTidal-Setup-0.2.0.exe";
        let asset_url = format!("{}{}", server.uri(), asset_path);
        let bytes = b"tampered-installer";
        let manifest =
            test_manifest_json("0.2.0", &asset_url, &"0".repeat(64), bytes.len() as u64, "");
        mount_manifest(&server, &manifest, &signing).await;
        Mock::given(method("GET"))
            .and(path(asset_path))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.to_vec()))
            .mount(&server)
            .await;
        let config = test_config(&server, cache.path(), "0.1.0", true, &signing);
        let (handle, mut rx) = spawn_updater(config, egui::Context::default());
        handle.check(true);
        let events = collect_until_terminal(&mut rx).await;
        assert_eq!(
            events.last(),
            Some(&UpdaterEvent::Failed("integrity".to_owned()))
        );
        let updates = cache.path().join("updates");
        assert!(!updates.join("RusTidal-Setup-0.2.0.exe").exists());
        assert!(!updates.join("RusTidal-Setup-0.2.0.exe.part").exists());
        handle.shutdown();
    }

    #[tokio::test]
    async fn size_mismatch_cleans_part_file_and_fails_integrity() {
        let server = MockServer::start().await;
        let signing = signing_key();
        let cache = tempfile::tempdir().unwrap();
        let asset_path = "/releases/download/v0.2.0/RusTidal-Setup-0.2.0.exe";
        let asset_url = format!("{}{}", server.uri(), asset_path);
        let bytes = b"short";
        let manifest = test_manifest_json(
            "0.2.0",
            &asset_url,
            &hex_lower(&Sha256::digest(bytes)),
            bytes.len() as u64 + 10,
            "",
        );
        mount_manifest(&server, &manifest, &signing).await;
        Mock::given(method("GET"))
            .and(path(asset_path))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.to_vec()))
            .mount(&server)
            .await;
        let config = test_config(&server, cache.path(), "0.1.0", true, &signing);
        let (handle, mut rx) = spawn_updater(config, egui::Context::default());
        handle.check(true);
        let events = collect_until_terminal(&mut rx).await;
        assert_eq!(
            events.last(),
            Some(&UpdaterEvent::Failed("integrity".to_owned()))
        );
        let updates = cache.path().join("updates");
        assert!(!updates.join("RusTidal-Setup-0.2.0.exe").exists());
        assert!(!updates.join("RusTidal-Setup-0.2.0.exe.part").exists());
        handle.shutdown();
    }

    #[tokio::test]
    async fn http_errors_and_oversized_manifest_fail_without_leaking_bodies() {
        let server = MockServer::start().await;
        let signing = signing_key();
        let cache = tempfile::tempdir().unwrap();
        Mock::given(method("GET"))
            .and(path("/latest.json.sig"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"AAAA".to_vec()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/latest.json"))
            .respond_with(
                ResponseTemplate::new(200).set_body_bytes(vec![b'a'; MAX_MANIFEST_BYTES + 1]),
            )
            .mount(&server)
            .await;
        let config = test_config(&server, cache.path(), "0.1.0", true, &signing);
        let (handle, mut rx) = spawn_updater(config.clone(), egui::Context::default());
        handle.check(true);
        let events = collect_until_terminal(&mut rx).await;
        assert_eq!(
            events.last(),
            Some(&UpdaterEvent::Failed("manifest".to_owned()))
        );
        handle.shutdown();

        let server2 = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/latest.json.sig"))
            .respond_with(ResponseTemplate::new(500).set_body_bytes(b"secret-body".to_vec()))
            .mount(&server2)
            .await;
        let mut config2 = config;
        config2.manifest_url = format!("{}/latest.json", server2.uri());
        config2.signature_url = format!("{}/latest.json.sig", server2.uri());
        let (handle2, mut rx2) = spawn_updater(config2, egui::Context::default());
        handle2.check(false);
        let events = collect_until_terminal(&mut rx2).await;
        assert_eq!(
            events.last(),
            Some(&UpdaterEvent::Failed("network".to_owned()))
        );
        for event in &events {
            if let UpdaterEvent::Failed(reason) = event {
                assert!(!reason.contains("secret-body"));
            }
        }
        handle2.shutdown();
    }

    #[tokio::test]
    async fn signed_sig_with_whitespace_is_trimmed() {
        let server = MockServer::start().await;
        let signing = signing_key();
        let cache = tempfile::tempdir().unwrap();
        // Signed correctly with surrounding whitespace in latest.json.sig.
        let manifest = test_manifest_json(
            "0.2.0",
            &format!("{}/releases/download/v0.2.0/a.exe", server.uri()),
            &"a".repeat(64),
            10,
            "",
        );
        mount_manifest(&server, &manifest, &signing).await;
        let config = test_config(&server, cache.path(), "0.1.0", false, &signing);
        let (handle, mut rx) = spawn_updater(config, egui::Context::default());
        handle.check(true);
        let events = collect_until_terminal(&mut rx).await;
        assert!(matches!(
            events.last(),
            Some(UpdaterEvent::Available { version, .. }) if version == "0.2.0"
        ));
        handle.shutdown();
    }

    #[test]
    fn asset_url_allowlist_rejects_traversal_credentials_queries_and_other_hosts() {
        let prefix = ASSET_URL_PREFIX;
        assert!(is_allowed_asset_url(
            "https://github.com/MaxiGP0/RusTidal-desktop/releases/download/v0.2.0/RusTidal-Setup-0.2.0.exe",
            prefix
        ));
        assert!(!is_allowed_asset_url(
            "https://github.com/MaxiGP0/RusTidal-desktop/releases/download/../../../../MaxiGP0/other/releases/download/v0.2.0/x.exe",
            prefix
        ));
        assert!(!is_allowed_asset_url(
            "https://github.com/MaxiGP0/RusTidal-desktop/releases/download/%2e%2e/x.exe",
            prefix
        ));
        assert!(!is_allowed_asset_url(
            "http://github.com/MaxiGP0/RusTidal-desktop/releases/download/v0.2.0/x.exe",
            prefix
        ));
        assert!(!is_allowed_asset_url(
            "https://user@github.com/MaxiGP0/RusTidal-desktop/releases/download/v0.2.0/x.exe",
            prefix
        ));
        assert!(!is_allowed_asset_url(
            "https://github.com/MaxiGP0/RusTidal-desktop/releases/download/v0.2.0/x.exe?download=1",
            prefix
        ));
        assert!(!is_allowed_asset_url(
            "https://github.com.evil.example/MaxiGP0/RusTidal-desktop/releases/download/v0.2.0/x.exe",
            prefix
        ));
        assert!(!is_allowed_asset_url(
            "https://github.com/MaxiGP0/RusTidal-desktop/releases/download/",
            prefix
        ));
    }

    #[test]
    fn redirects_are_restricted_to_https_github_hosts() {
        assert!(is_allowed_redirect_url(
            &Url::parse(
                "https://github.com/MaxiGP0/RusTidal-desktop/releases/download/v0.2.0/x.exe"
            )
            .unwrap()
        ));
        assert!(is_allowed_redirect_url(
            &Url::parse("https://release-assets.githubusercontent.com/github-production-release-asset/1/2?sp=r&sig=x").unwrap()
        ));
        assert!(!is_allowed_redirect_url(
            &Url::parse("http://release-assets.githubusercontent.com/x").unwrap()
        ));
        assert!(!is_allowed_redirect_url(
            &Url::parse("https://evil.example/x").unwrap()
        ));
        assert!(!is_allowed_redirect_url(
            &Url::parse("https://github.com.evil.example/x").unwrap()
        ));
    }

    #[test]
    fn verify_installer_file_rechecks_size_and_sha256() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("RusTidal-Setup-0.2.0.exe");
        let bytes = b"verified installer bytes";
        std::fs::write(&path, bytes).unwrap();
        let sha = hex_lower(&Sha256::digest(bytes));
        verify_installer_file(&path, bytes.len() as u64, &sha).unwrap();
        assert!(matches!(
            verify_installer_file(&path, bytes.len() as u64 + 1, &sha),
            Err(UpdaterError::SizeMismatch)
        ));
        assert!(matches!(
            verify_installer_file(&path, bytes.len() as u64, &"0".repeat(64)),
            Err(UpdaterError::ChecksumMismatch)
        ));
        assert!(matches!(
            verify_installer_file(&dir.path().join("missing.exe"), 1, &sha),
            Err(UpdaterError::Io)
        ));
        std::fs::write(&path, b"tampered installer bytes").unwrap();
        assert!(matches!(
            verify_installer_file(&path, bytes.len() as u64, &sha),
            Err(UpdaterError::ChecksumMismatch) | Err(UpdaterError::SizeMismatch)
        ));
    }

    fn set_age(path: &Path, age: Duration) {
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(std::time::SystemTime::now() - age)
            .unwrap();
    }

    #[test]
    fn sweep_updates_dir_only_prunes_stale_files_and_protects_recent_installers() {
        let dir = tempfile::tempdir().unwrap();
        let updates = dir.path();
        let old_installer = updates.join("RusTidal-Setup-0.1.0.exe");
        let fresh_installer = updates.join("RusTidal-Setup-0.2.0.exe");
        let old_part = updates.join("RusTidal-Setup-0.2.0.exe.111.part");
        let fresh_part = updates.join("RusTidal-Setup-0.2.0.exe.222.part");
        let unrelated = updates.join("unrelated.txt");
        std::fs::write(&old_installer, b"old").unwrap();
        std::fs::write(&fresh_installer, b"new").unwrap();
        std::fs::write(&old_part, b"old part").unwrap();
        std::fs::write(&fresh_part, b"fresh part").unwrap();
        std::fs::write(&unrelated, b"keep").unwrap();
        set_age(
            &old_installer,
            OLD_INSTALLER_MAX_AGE + Duration::from_secs(60),
        );
        set_age(&old_part, STALE_PART_MAX_AGE + Duration::from_secs(60));

        // Startup sweep (keep = None) must protect a recent installer that
        // another running instance may still launch, and recent partials.
        sweep_updates_dir(updates, None);
        assert!(!old_installer.exists());
        assert!(fresh_installer.exists());
        assert!(!old_part.exists());
        assert!(fresh_part.exists());
        assert!(unrelated.exists());

        set_age(
            &fresh_installer,
            OLD_INSTALLER_MAX_AGE + Duration::from_secs(60),
        );
        set_age(&fresh_part, STALE_PART_MAX_AGE + Duration::from_secs(60));
        sweep_updates_dir(updates, None);
        assert!(!fresh_installer.exists());
        assert!(!fresh_part.exists());
        assert!(unrelated.exists());

        // A freshly verified installer is kept even if its timestamp is old.
        let keep = "RusTidal-Setup-0.2.0.exe";
        std::fs::write(updates.join(keep), b"new").unwrap();
        sweep_updates_dir(updates, Some(keep));
        assert!(updates.join(keep).exists());
        assert!(unrelated.exists());
    }

    #[tokio::test]
    async fn installer_download_http_error_maps_to_download_failure_code() {
        let server = MockServer::start().await;
        let signing = signing_key();
        let cache = tempfile::tempdir().unwrap();
        let asset_path = "/releases/download/v0.2.0/RusTidal-Setup-0.2.0.exe";
        let asset_url = format!("{}{}", server.uri(), asset_path);
        let bytes = b"installer-bytes";
        let manifest = test_manifest_json(
            "0.2.0",
            &asset_url,
            &hex_lower(&Sha256::digest(bytes)),
            bytes.len() as u64,
            "",
        );
        mount_manifest(&server, &manifest, &signing).await;
        Mock::given(method("GET"))
            .and(path(asset_path))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;

        let config = test_config(&server, cache.path(), "0.1.0", true, &signing);
        let (handle, mut rx) = spawn_updater(config, egui::Context::default());
        handle.check(true);
        let events = collect_until_terminal(&mut rx).await;
        assert_eq!(
            events.last(),
            Some(&UpdaterEvent::Failed("download".to_owned()))
        );
        assert!(
            !cache
                .path()
                .join("updates")
                .join("RusTidal-Setup-0.2.0.exe")
                .exists()
        );
        assert!(
            !cache
                .path()
                .join("updates")
                .join("RusTidal-Setup-0.2.0.exe.part")
                .exists()
        );
        handle.shutdown();
    }

    #[test]
    fn cache_hit_retention_refreshes_modified_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("RusTidal-Setup-0.2.0.exe");
        std::fs::write(&path, b"installer").unwrap();
        set_age(&path, OLD_INSTALLER_MAX_AGE + Duration::from_secs(60));
        refresh_installer_retention(&path);
        let age = std::time::SystemTime::now()
            .duration_since(std::fs::metadata(&path).unwrap().modified().unwrap())
            .unwrap_or(Duration::ZERO);
        assert!(age < Duration::from_secs(60), "age={age:?}");
    }
}
