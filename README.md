# RusTidal — Tidal Desktop

Native desktop client for **TIDAL**, written in Rust with **egui/eframe** and audio playback via **mpv**. Runs on **Windows 10/11 x64** (per-user installer with automatic updates, or build from source), **Linux x86_64** (release tarball or build from source) and **macOS** (build from source; no prebuilt macOS asset yet). CI covers `ubuntu-latest`, `windows-latest` and `macos-latest`.

English | [Español](README.es.md)

[![CI](https://github.com/MaxiGP0/RusTidal-desktop/actions/workflows/ci.yml/badge.svg)](https://github.com/MaxiGP0/RusTidal-desktop/actions/workflows/ci.yml)

> **Important notice:** RusTidal is an **unofficial** client and is **not affiliated with, sponsored by, or endorsed by TIDAL**. It works with unofficial public client endpoints and credentials that TIDAL may revoke or change at any time, with no availability guarantee. Downloads are for **personal use** only.

## Requirements

- Windows 10/11 x64 (installer or source build), Linux x86_64 (release tarball or source build) or macOS (source build).
- A TIDAL account (the plan and region determine the available quality).
- [mpv](https://mpv.io) **0.41 or newer on every OS** for audio. On Windows, `scripts\fetch-mpv.ps1` downloads the latest shinchiro x86_64 build to `vendor\mpv\mpv.exe` (rejects versions older than 0.41; candidates are validated in staging before replacing the binary) and saves `vendor\mpv\PROVENANCE.txt` with the installed binary's provenance (shinchiro release, asset and recipe revision, or `winget shinchiro.mpv`); `scripts\build-release.ps1` copies it, re-validates the staged copy and records version, upstream source and provenance in `dist\tidal-desktop\mpv\VERSION.txt`. On Linux and macOS, install mpv 0.41+ with your package manager, Homebrew (`brew install mpv`) or a newer build/source build if the distro package is older, and verify `mpv --version` reports 0.41 or newer; the app searches the Unix paths listed under [Troubleshooting](#troubleshooting), and Windows packaging still requires mpv >= 0.41 (CI does not install or validate mpv; real-mpv tests skip when the vendored binary is absent). On Unix, mpv must be a direct executable or an `exec` wrapper so the process listening on the IPC socket is the child launched by the app (wrappers that spawn mpv as a separate child are rejected by peer PID verification, and the app kills the spawned process group on failure); non-executable candidates found in the search paths are skipped. IPC isolation differs by OS: Windows named pipes rely on mpv 0.41+ restricted pipe controls, while Unix uses a private 0700 Unix socket directory (`$XDG_RUNTIME_DIR/tidal-desktop/mpv-<pid>.sock` or a private temp directory) whose prepared directory identity is pinned for descriptor-based cleanup on exit and stale-socket removal before relaunch.
- **Windows build:** stable Rust with the `x86_64-pc-windows-gnu` host, `rustfmt`, `clippy` and portable MinGW-w64. Administrator rights are not required: `scripts\setup-toolchain.ps1` installs everything in the user profile, ensures the `stable-x86_64-pc-windows-gnu` toolchain and selects it for this repository; build with `cargo build --release` and optionally package the 12-file `dist` with `scripts\build-release.ps1`. Building the per-user installer (`scripts\build-installer.ps1`) additionally requires Inno Setup 6.3+ (`ISCC.exe` in `PATH` or installed in the default per-user/system location).
- **Linux build:** stable Rust (`rustup`), `rustfmt`, `clippy` and the system packages used by CI: `libdbus-1-dev libegl1-mesa-dev libgl1-mesa-dev libwayland-dev libx11-dev libxcursor-dev libxi-dev libxkbcommon-dev libxrandr-dev pkg-config`; build with `cargo build --release`.
- **macOS build:** stable Rust (`rustup`), `rustfmt`, `clippy` and Xcode Command Line Tools/frameworks (no extra packages); build with `cargo build --release`.
- Optional: Python 3 only to regenerate `THIRD_PARTY_LICENSES.txt` (the Windows notices file is already versioned, so Python is not needed to build, assemble or sign the Windows release; the Linux release job runs the generator to produce the tarball's target-specific notices).

## Installation and build

The PowerShell helper scripts, the 12-file `dist` packager and the Windows installer build are Windows-only; the release workflow runs on `windows-latest` (installer and signed manifest) and `ubuntu-latest` (Linux tarball). On macOS build directly with Cargo (no prebuilt release asset yet).

### Windows installer and releases

The recommended Windows install is the per-user installer published on [GitHub Releases](https://github.com/MaxiGP0/RusTidal-desktop/releases/latest):

1. Run `RusTidal-Setup-<version>.exe` (no administrator rights). It installs under `%LOCALAPPDATA%\Programs\RusTidal`, copies all 12 release files (including the bundled mpv >= 0.41), places `installer.marker` next to `tidal-desktop.exe`, adds a Start Menu shortcut (plus an optional desktop shortcut) and registers an uninstaller in Windows Settings > Apps; user data (`config.json`, session, downloads, cache) stays outside the install folder and is kept on uninstall. The installer is built with Inno Setup (`installer\rustidal.iss`) and is not signed with a commercial code-signing certificate, so SmartScreen may warn about an unknown publisher.
2. **Automatic updates (installed Windows builds):** at startup, when **Settings > Updates > Check for updates automatically** is enabled (default; `prefs.auto_update` in `config.json`), the app fetches `latest.json` and `latest.json.sig` from the latest GitHub release, verifies the Ed25519 signature with the embedded public key over the exact manifest bytes, requires a strictly newer semver version, downloads the installer asset to `%LOCALAPPDATA%\tidal-desktop\updates\`, enforces the manifest's byte size and SHA-256 (a `.part` file never becomes the final installer on error), and closes the app to save preferences/session and launch the installer detached with `/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /CLOSEAPPLICATIONS /AUTOUPDATE=1`; after installing, the installer relaunches the updated app (also for the manual **Restart and install** action). **Settings > Updates > Check for updates** runs the same check manually; on installed Windows builds it verifies the download and offers **Restart and install** instead of closing automatically. If a media download is active or queued when an automatic update becomes ready, the app does not close and offers **Restart and install** instead; the installer is handed off only after preferences, login state and the playback session have been saved. Builds not installed by this installer (portable `dist` folder, Linux, macOS) never download or self-install; they report the newer version and offer **Open releases page**. Disabling automatic checks cancels a pending automatic close and converts an in-flight update into the manual **Restart and install** option; manual checks remain available, and automatic failures are logged without interrupting startup. `TIDAL_DESKTOP_FORCE_INSTALLED=1` forces installer eligibility on Windows for testing.
3. **Release automation and signing:** pushing a `vX.Y.Z` tag runs `.github/workflows/release.yml`, which requires the tag to match `Cargo.toml`'s version, runs the tests, fetches the pinned mpv artifact from `scripts\mpv-pin.json` (archive and `mpv.exe` SHA-256 verified before extraction/execution; no unpinned fallback), downloads the pinned 7-Zip and Inno Setup tools from `scripts\release-tools-pin.json` (SHA-256 verified), runs `scripts\build-release.ps1`, builds and smoke-tests the installer silently (including the `/AUTOUPDATE=1` relaunch path), then signs `latest.json` with the repository's `sign_release_manifest` binary (built from the same Cargo.lock-locked Rust dependencies; no unpinned package is installed in the signing step) using the repository secret `UPDATER_SIGNING_KEY` (base64 of the 32-byte Ed25519 seed; never commit it; the matching public key is embedded in `src\updater.rs`) and prepares the installer, `latest.json` and `latest.json.sig`; a parallel `ubuntu-latest` job installs the Linux build dependencies, runs `cargo test --locked`, builds `tidal-desktop`, and packages `RusTidal-<version>-linux-x86_64.tar.gz` plus its `.sha256` checksum (binary, both READMEs, `LICENSE`, notices and `licenses/`). A final publish job attaches the Windows and Linux assets to the GitHub release. macOS has no prebuilt release asset (build from source). Manual downloads from the releases page remain available.

### Windows from source (PowerShell, no administrator)

From the repository root, in PowerShell:

```powershell
# 1) User toolchain: Rust (x86_64-pc-windows-gnu), rustfmt, clippy and portable MinGW-w64.
#    If cargo already exists, ensures/installs the GNU toolchain and selects it for this repo
#    (rustup override set stable-x86_64-pc-windows-gnu; does not change the global default).
#    Generates .cargo\config.toml (untracked) pointing the linker to gcc.exe.
powershell -ExecutionPolicy Bypass -File scripts\setup-toolchain.ps1

# 2) Portable mpv (>= 0.41) in vendor\mpv\mpv.exe (shinchiro build; if download fails, uses winget shinchiro.mpv).
powershell -ExecutionPolicy Bypass -File scripts\fetch-mpv.ps1

# 3) Build release (optional: limit CPU/RAM with a single job).
$env:CARGO_BUILD_JOBS = '1'
cargo build --release

# 4) Assemble the ready-to-run folder in dist\tidal-desktop\.
powershell -ExecutionPolicy Bypass -File scripts\build-release.ps1

# 5) Optional: build the per-user installer from dist\tidal-desktop (requires Inno Setup 6.3+).
powershell -ExecutionPolicy Bypass -File scripts\build-installer.ps1 -Version 0.6.0
```

`scripts\build-installer.ps1 -Version X.Y.Z` needs the 12-file `dist\tidal-desktop` from step 4 and Inno Setup 6.3+; it writes `dist\RusTidal-Setup-X.Y.Z.exe`.

If `setup-toolchain.ps1` installed Rust for the first time, open a new terminal (or add `%USERPROFILE%\.cargo\bin` to `PATH`) before using `cargo`.

**If you already have Rust installed (for example with the MSVC host):** `setup-toolchain.ps1` installs the `stable-x86_64-pc-windows-gnu` toolchain if missing, selects it only for this repository with `rustup override set stable-x86_64-pc-windows-gnu`, and then writes `.cargo\config.toml` with the MinGW `gcc.exe` linker; your default toolchain is left untouched. The script needs `rustup`: if it finds a self-contained `cargo` without `rustup`, it fails with instructions (install rustup from <https://rustup.rs> or remove that `cargo` from `PATH`). After running the script for MinGW and `.cargo\config.toml`, the manual equivalent is:

```powershell
rustup toolchain install stable-x86_64-pc-windows-gnu --profile minimal
rustup override set stable-x86_64-pc-windows-gnu   # run inside the repository
rustup component add --toolchain stable-x86_64-pc-windows-gnu rustfmt clippy
```

Before building you can confirm that the repo uses the GNU host with `rustc -vV` (it must say `host: x86_64-pc-windows-gnu`); `rustup override list` shows the repository override.

### Linux and macOS (cargo)

```bash
# Linux (Debian/Ubuntu example): build deps + mpv >= 0.41
sudo apt-get update
sudo apt-get install -y libdbus-1-dev libegl1-mesa-dev libgl1-mesa-dev libwayland-dev libx11-dev libxcursor-dev libxi-dev libxkbcommon-dev libxrandr-dev pkg-config mpv
mpv --version   # must be 0.41 or newer
# macOS: Xcode Command Line Tools; install Rust and mpv >= 0.41 (e.g. brew install mpv or rustup)
rustup component add rustfmt clippy
cargo build --release
target/release/tidal-desktop
```

- If your distribution's `mpv` package is older than 0.41, install a newer build (official release, Homebrew, another package source, or build from source) and make sure `mpv --version` reports 0.41 or newer.
- On Linux and macOS, mpv can also be placed at `<exe_dir>/mpv/mpv` or beside the binary (`target/release/mpv/mpv` or `target/release/mpv`), or under the managed data directory (see the Unix search order under [Output paths](#output-paths)).
- `scripts\setup-toolchain.ps1`, `scripts\fetch-mpv.ps1` and `scripts\build-release.ps1` remain Windows-only helpers; Linux and macOS build with `cargo`, and the release workflow packages the Linux binary as a tarball (macOS has no prebuilt release asset yet).

### Linux release tarball

GitHub Releases also publish `RusTidal-<version>-linux-x86_64.tar.gz` with a `.sha256` checksum (built on `ubuntu-latest`). The archive contains `tidal-desktop`, `README.md`, `README.es.md`, `LICENSE`, `THIRD_PARTY_NOTICES.md`, `licenses/` and a `THIRD_PARTY_LICENSES.txt` generated for `x86_64-unknown-linux-gnu` at packaging time. `mpv` 0.41+ is **not** bundled on Linux: install it with your package manager (see Requirements above), then extract and run:

```bash
# Use the version you downloaded (0.6.0 for this release):
sha256sum -c RusTidal-0.6.0-linux-x86_64.tar.gz.sha256
tar -xzf RusTidal-0.6.0-linux-x86_64.tar.gz
./RusTidal-0.6.0-linux-x86_64/tidal-desktop
```

Linux builds check the signed update manifest but do not self-install: when a newer version is available they offer **Open releases page**.

### Output paths

| Path | What it is |
|---|---|
| `target\release\tidal-desktop.exe` | Windows release binary from `cargo build --release` in this checkout (the host is already `x86_64-pc-windows-gnu`). If you build with `--target x86_64-pc-windows-gnu`, it ends up in `target\x86_64-pc-windows-gnu\release\tidal-desktop.exe`. |
| `target/release/tidal-desktop` | Linux/macOS release binary from `cargo build --release`; the release workflow packages the Linux x86_64 binary as `RusTidal-<version>-linux-x86_64.tar.gz` (macOS has no prebuilt asset). |
| `dist\tidal-desktop\tidal-desktop.exe` | Windows release copy alongside mpv and the documentation, ready to use. |
| `dist\RusTidal-Setup-<version>.exe` | Per-user Windows installer from `scripts\build-installer.ps1` (Inno Setup; includes the 12 release files plus `installer.marker`, Start Menu shortcut and uninstaller). |
| `dist\tidal-desktop\mpv\mpv.exe` | mpv copied from `vendor\mpv\mpv.exe` (must be 0.41 or newer). |
| `dist\tidal-desktop\mpv\VERSION.txt` | Exact packaged mpv version (derived from the validated staging copy), generated by `build-release.ps1`: version, required minimum, `Version header`, `Upstream mpv source` (commit if the version has a `-g<hash>` suffix, or tag/release `v<version>` if it does not), build provenance read from `vendor\mpv\PROVENANCE.txt` only when its version matches the staged copy (`Fetch source`, shinchiro release tag/URL/asset and recipe revision/source, or `winget shinchiro.mpv`) or an explicit `Build provenance: not recorded...` line, and a reference to the written source offer. |
| `dist\tidal-desktop\THIRD_PARTY_NOTICES.md` | Third-party notices; includes the GPLv2 §3(b) written offer and the upstream Corresponding Source locations for mpv. |
| `dist\tidal-desktop\THIRD_PARTY_LICENSES.txt` | Copyright notices and full license texts for the 341 Rust crates resolved for the packaged Windows target. |
| `dist\tidal-desktop\licenses\` | `OFL-Inter.txt` (Inter font) and `mpv-Copyright.txt`, `GPL-2.0.txt`, `LGPL-2.1.txt` (mpv, complete upstream texts). |

On Windows, the folder assembled by `scripts\build-release.ps1` looks like this (≈171 MB; the executable and mpv take up almost all of it). `THIRD_PARTY_NOTICES.md` (included in the release) contains the GPLv2 §3(b) written offer to obtain the Corresponding Source of `mpv\mpv.exe` and the upstream source locations (mpv source —commit via `-g<hash>` suffix or tag/release if the version has no suffix— and shinchiro build recipe); `mpv\VERSION.txt` records the exact packaged version, the resolved `Upstream mpv source` (commit or tag) and the build provenance (or its explicit absence). The `vendor\mpv\PROVENANCE.txt` sidecar is not copied to `dist`:

```text
dist\tidal-desktop\
├─ tidal-desktop.exe
├─ mpv\
│  ├─ mpv.exe
│  └─ VERSION.txt
├─ README.md
├─ README.es.md
├─ LICENSE
├─ THIRD_PARTY_NOTICES.md
├─ THIRD_PARTY_LICENSES.txt
└─ licenses\
   ├─ OFL-Inter.txt
   ├─ mpv-Copyright.txt
   ├─ GPL-2.0.txt
   └─ LGPL-2.1.txt
```

**mpv when running `target\release\tidal-desktop.exe` (Windows):** `cargo build --release` does not copy mpv, and `scripts\fetch-mpv.ps1` only writes `vendor\mpv\mpv.exe`, which the app **does not** search. The app searches for `mpv.exe` in this order: `<exe folder>\mpv\mpv.exe`, `<exe folder>\mpv.exe`, `%LOCALAPPDATA%\tidal-desktop\mpv\mpv.exe` and `PATH`. If an older `mpv.exe` sits in one of the first paths (for example next to the executable), it is used before `PATH`. `scripts\build-release.ps1` only updates `dist\tidal-desktop\mpv\mpv.exe` (plus its `VERSION.txt`): it does **not** copy mpv to `target\release`. To test the `target\release` binary without assembling `dist`, copy `vendor\mpv\mpv.exe` to `target\release\mpv\mpv.exe` (or to `%LOCALAPPDATA%\tidal-desktop\mpv\mpv.exe`) and restart `target\release\tidal-desktop.exe`; the recommended way is to run `dist\tidal-desktop\tidal-desktop.exe`, which already includes `mpv\mpv.exe` (>= 0.41) and its `VERSION.txt`.

**mpv on Linux and macOS:** the app searches for `mpv` (no `.exe`) in this order: `<exe_dir>/mpv/mpv`, `<exe_dir>/mpv` (regular file), `<data_local_dir>/tidal-desktop/mpv/mpv` (`~/.local/share/tidal-desktop/mpv/mpv` on Linux, `~/Library/Application Support/tidal-desktop/mpv/mpv` on macOS), non-empty `PATH` entries, and finally the fallback dirs `/opt/homebrew/bin/mpv`, `/usr/local/bin/mpv` and `/usr/bin/mpv` (useful when a macOS app is launched with a minimal `PATH`). An older mpv in an earlier path shadows later ones; `cargo build --release` does not copy mpv, so install mpv >= 0.41 on `PATH` or place it at `target/release/mpv/mpv` or `target/release/mpv`. Unix IPC uses a private 0700 directory (`$XDG_RUNTIME_DIR/tidal-desktop/mpv-<pid>.sock` when it fits `sockaddr_un`, otherwise a private directory under the system temp dir); the socket is cleaned up on shutdown and a stale socket from a crash is removed before relaunch.

### What `scripts\build-release.ps1` does (Windows)

- Verifies that `Cargo.toml`, `README.md`, `README.es.md`, `LICENSE`, `THIRD_PARTY_NOTICES.md`, `THIRD_PARTY_LICENSES.txt`, `assets\fonts\OFL.txt`, `assets\licenses\mpv-Copyright.txt`, `assets\licenses\GPL-2.0.txt`, `assets\licenses\LGPL-2.1.txt` and `vendor\mpv\mpv.exe` exist (if mpv is missing, it tells you to run `scripts\fetch-mpv.ps1`).
- Runs `vendor\mpv\mpv.exe --version` and requires **mpv 0.41 or newer** before building (if it is older or unreadable, it fails telling you to run `fetch-mpv.ps1 -Force`). After copying `vendor\mpv\mpv.exe` into staging, it runs `--version` again on the **staged copy** (`mpv\mpv.exe`), requires 0.41 or newer again, and derives all fields of `mpv\VERSION.txt` from that copy: version, required minimum, `Version header`, `Upstream mpv source` (commit if the `-g<hash>` suffix is present, or tag/release `v<version>` if the version has no suffix) and a reference to the GPLv2 §3(b) written offer in `THIRD_PARTY_NOTICES.md`. It also reads the optional `vendor\mpv\PROVENANCE.txt` sidecar (bounded UTF-8, single-line fields): it accepts it only when its version/header matches the validated staging copy, and then writes the fetch source, shinchiro release tag/URL/asset and recipe revision/source into `VERSION.txt` (or `Fetch source: winget shinchiro.mpv`); if it is missing, invalid or does not match, it warns and writes `Build provenance: not recorded for this copy (pre-existing/manual/winget copy without provenance; re-run scripts\fetch-mpv.ps1 -Force to record release tag, asset and build recipe revision)`. The sidecar is not copied to `dist`. If the staging copy is invalid (for example, if `vendor\mpv\mpv.exe` changed during the build), it fails with a clear message without publishing and the `finally` block cleans staging.
- Runs `cargo build --release --message-format=json-render-diagnostics` from the repository root with UTF-8 console decoding (restored afterwards) to tolerate non-ASCII paths; if `CARGO_BUILD_JOBS` is not set, it uses `1`. If the build fails, it stops with an error.
- Gets the executable path from cargo's own report, so it respects `[build] target` or `CARGO_BUILD_TARGET` even if an old `target\release\tidal-desktop.exe` exists and even when the build did not need to recompile; it verifies the file exists and is not empty, and fails if cargo does not report the artifact.
- Assembles each release in a unique *staging* directory inside `dist\` (copies the executable, `mpv\mpv.exe`, `mpv\VERSION.txt`, `README.md`, `README.es.md`, `LICENSE`, `THIRD_PARTY_NOTICES.md`, `THIRD_PARTY_LICENSES.txt` and `licenses\*`) and verifies that the 12 files exist and are not empty.
- Under an exclusive cross-process lock (`dist\.release.lock`), swaps staging for `dist\tidal-desktop` as a unit. Before moving the previous folder to an `.old-*` backup, it writes the backup path to the durable marker `dist\.publish-backup.txt` (UTF-8); if the swap fails, it restores the backup and deletes the marker, and on success it deletes the backup and only then removes the marker. At the start of every run (and again under the publish lock) it automatically recovers an interrupted publication: if `dist\tidal-desktop` were missing and the recorded backup is a valid release, it restores it; if the final release is valid, it keeps it and cleans the backup/marker; if nothing is valid, it fails pointing out the paths for manual recovery. Recovery accepts intact releases from the previous 11-file layout (without `README.es.md`) as well as the current 12-file layout; newly staged and published releases always require all 12 files. If recovery cannot finish (for example, the old backup cannot be deleted because a file is locked, or marker deletion fails), it **stops publication with an error** and keeps the backup and marker intact so the recovery reference is not overwritten. Two simultaneous runs cannot mix files: the final folder always comes complete from a single run.
- Prints the resulting tree with sizes and the packaged mpv version (the one from the staging copy). It can be invoked from any directory (it resolves the repository root from the script location and uses literal paths, suitable for names with `[brackets]` or accents). `dist\` and `vendor\` are in `.gitignore`: they are not versioned.

## First use: device-code sign-in

The app **never asks for your TIDAL password**: it is only entered in the browser.

1. Run `dist\tidal-desktop\tidal-desktop.exe` on Windows (or `target/release/tidal-desktop` on Linux/macOS). If there is no saved session, the sign-in view automatically starts the device-code flow.
2. The app shows a code (for example `ABCDEF`) and the URL `https://link.tidal.com/XXXXX`. The **Open in browser** button opens that URL in the default browser; you can also open it manually in your browser.
3. Sign in to TIDAL in the browser and authorize the device. The app waits for authorization and, once accepted, enters **Home**.
4. Tokens and preferences are saved in `config.json` inside the per-OS configuration directory: `%APPDATA%\tidal-desktop\config.json` (Windows), `~/.config/tidal-desktop/config.json` (Linux, default) or `~/Library/Application Support/tidal-desktop/config.json` (macOS). On later launches the session is restored and automatically refreshed while the *refresh token* remains valid. Do not share your profile folder.
5. If the code expires, is cancelled or access is denied, the view shows the status and the **Retry** button.

## Features

- **Home:** greeting and carousels with **Daily Mixes**, **Discovery Mixes** and **New Releases**; open a mix or an album to play it. The **Recent** carousel keeps the last 20 played tracks, recorded once playback is confirmed, deduplicated and ordered with the most recent first; click a track or press `Enter` to play it. It is local-device history that survives signing out and is not synced; **Clear** asks for confirmation before erasing it.
- **Search:** field with 350 ms *debounce* (minimum 2 characters), results in tracks, albums, artists and playlists tabs with counts, and pagination with **Load more**. `Ctrl+F` opens the view and focuses the field.
- **Library:** saved tracks, albums, artists and playlists tabs; in playlists, **Yours / Saved / From Tidal** sub-tabs. Sort by name, date or artist. Likes/unlikes and follow/unfollow artist actions are reflected in TIDAL.
- **Albums and artists:** detail view with cover art, metadata, tracks and albums/EPs/singles; play, queue, like, follow, radio, add to playlist, copy link and navigation between artist and album.
- **Playlists:** create, rename, delete (with confirmation), reorder (move up/down), remove tracks, add the current track to an existing or new playlist from the picker, and save/unsave TIDAL playlists to/from the library. **Play**, **Shuffle**, row activation, **Add all to queue** and **Download** automatically load any remaining pages first (including mixes) so the whole playlist is used; **Load more** remains available for incremental browsing.
- **Queue and lyrics (right panel):** **Queue** and **Lyrics** tabs. The queue shows "Now playing" and "Up next", with move up/down, remove, clear upcoming and click to jump. Synced lyrics (LRC) highlight the active line and allow clicking to seek to that position; if there are only plain lyrics, they are shown selectable.
- **Now Playing bar:** shows the current cover, with a clickable title that opens the **Song** view (artists, album, duration, quality, release date and track/disc number, plus play, queue, download, favorite, add-to-playlist, radio and copy-link actions); the artist opens its page and the album opens the album. Includes play/pause, previous/next, shuffle, repeat (off / queue / track), volume with mute, progress bar with seek and quality badge (`FLAC 16-bit · 44.1 kHz` or `AAC 320`). *Gapless* is always on.
- **Downloads:** download tracks, albums and playlists from the menus; states (queued, resolving, downloading, tagging, failed, cancelled), progress and cancellation; filter by title, artist or album; **In progress** and **Downloaded** sections; play, delete with confirmation, open or change the folder. See [Offline downloads and playback](#offline-downloads-and-playback).
- **Settings:** account (ID, country, sign out with confirmation), playback (preferred quality, gapless status: always on, not configurable, and a sleep timer: pause in 15/30/60 min or stop at the end of the current track; it can be replaced or cancelled, works with the window minimized or hidden, and is not saved when the app closes), downloads (folder and concurrency 1–4), appearance (language, dark theme and adaptive artwork background toggle that subtly tints the central background, detail headers and Now Playing bar from the cover palette, with a static fallback), storage (cover cache size and clearing it), updates (automatic startup checks toggle, manual check, status/progress, install or releases-page actions), dynamic island (show toggle, edit mode, templates/presets, click-through) and about (version, license, attribution and notices).
- **Updates (Windows installed build):** verifies the signed release manifest and installer SHA-256, downloads at startup when automatic checks are enabled and installs silently on restart; manual checks offer **Restart and install**; portable and non-Windows builds offer the releases page. See [Windows installer and releases](#windows-installer-and-releases).
- **OS integration (media controls):** Windows SMTC media controls ("Now playing" overlay with title, artist, album and cover art from local cache) and media keys (play/pause, next, previous, stop), running on a dedicated thread with its own hidden window and Win32 message loop so headphone buttons also work while the window is in the background; Linux MPRIS over the session D-Bus (pure-Rust `zbus` via souvlaki's `use_zbus` feature); macOS media controls via souvlaki's platform backend; 10 s seek forward/backward when the system sends a *seek*.
- **Dynamic Island:** optional floating overlay (`Settings → Dynamic Island`, disabled by default) that stays on top of other windows — including borderless windowed games — on a borderless transparent canvas. Fully freeform editing: drag and resize each element (cover, title, artist, album, time, progress bar with click-to-seek, controls, lyrics and quality), adjust colors, border, corner radius, opacity, font size/weight/alignment and time formats, or start from the built-in **Horizontal**, **Vertical** and **Square** templates; save, load and delete your own presets. In normal mode, dragging anywhere non-interactive moves the island, previous/play-pause/next control playback, lyrics follow the synced line (or plain text), and optional **click-through** lets clicks reach the app behind it (automatically disabled while editing). Position and canvas size are remembered across restarts and recovered if they end up off-screen. Not guaranteed over exclusive-fullscreen apps or UAC/secure-desktop prompts (it does not compete with them); minimizing the main window keeps the island visible, while closing the app exits and closes the island.
- **Persistence and shutdown:** preferences, session, queue and position, download index and window size are saved; on shutdown mpv and the workers are stopped and pending changes are flushed in a bounded way, without leaving an orphan `mpv` process (`mpv.exe` on Windows).

### Keyboard shortcuts

| Shortcut | Action |
|---|---|
| `Ctrl+←` | Previous track (also works while typing). |
| `Ctrl+→` | Next track (also works while typing). |
| `Ctrl+F` | Open **Search** and focus the field (while signed in). |
| `Ctrl+Q` | Close the app with an orderly shutdown. |
| `Space` | Play / pause when no text field is focused. |
| `Shift+←` | Seek backward 10 s. |
| `Shift+→` | Seek forward 10 s. |
| `Ctrl+↑` | Volume up 5%. |
| `Ctrl+↓` | Volume down 5%. |
| `M` | Mute / unmute. |
| `S` | Toggle shuffle. |
| `R` | Cycle repeat: off → queue → track. |
| `L` | Like / unlike the current track (when favorite membership is loaded). |
| `?` / `F1` | Open / close the keyboard shortcuts help. |
| `Esc` | Close the modal, confirmation or top picker (including the shortcuts help); if none is open, remove focus from search. If the app does not handle it, egui receives it to close menus and popups. |

`Space`, `Shift+←`/`Shift+→`, `Ctrl+↑`/`Ctrl+↓` and the `M`, `S`, `R`, `L` and `?`/`F1` shortcuts only act when no text field is focused; `Ctrl+←`, `Ctrl+→`, `Ctrl+F` and `Ctrl+Q` also work while typing. The shortcuts help is also available from **Settings → About → View keyboard shortcuts**.

### Languages

The interface is available in **Spanish** and **English**. In **Settings → Appearance → Language** choose **System**, **Spanish** or **English**. The change is immediate (no restart) and saved in `config.json`. **System** uses the operating system language: if the locale starts with `es` it uses Spanish; any other case falls back to English.

## Offline downloads and playback

- **Formats:** lossless FLAC (16-bit/44.1 kHz, one or more URLs) when the track and account allow it; otherwise AAC 320 in `.m4a`. The **Preferred quality** preference in Settings decides whether lossless is tried first (`Lossless preferred (FLAC)`) or AAC is used directly (`High efficiency (AAC 320)`).
- **Organization:** each track is saved to `<downloads folder>/<Artist>/<Album>/<NN> - <Title>.<ext>` (path separators follow the OS; Windows uses `\`); in multi-disc albums the file gets the `<disc>-<NN>` prefix (for example `2-05 - Title.flac`). If the name already exists, ` (<track_id>)` is appended (and a counter if needed).
- **Tags and cover art:** on completion, title, artist, album artist, album, track/disc number and year are embedded with `lofty`, plus the downloaded cover art if available.
- **Index:** completed downloads are recorded in `downloads.json` in the per-OS configuration directory (`%APPDATA%\tidal-desktop\downloads.json` on Windows, `~/.config/tidal-desktop/downloads.json` on Linux, `~/Library/Application Support/tidal-desktop/downloads.json` on macOS). Each entry stores the folder (`root`) it was downloaded to, so **changing the downloads folder does not migrate or invalidate what is already downloaded**: it only affects new jobs. Files are written as `.part` and renamed when published; orphaned partials are cleaned on startup.
- **Offline and without a session:** **Downloads** and **Settings** remain accessible even without a valid session (for example, an expired token with no network) or without network. Playing a download uses the local file and needs neither network nor login; covers for downloaded tracks are read only from the local cache. When the network returns and the *refresh token* is still valid, the session is refreshed without signing in again.
- **No resume:** pending or in-progress downloads **do not resume** after closing the app: on exit they are cancelled, their `.part` files are cleaned, and what has already completed is kept. To download something left half-done, queue it again.
- **Personal use:** downloads are for personal use only. The app does not bypass DRM or redistribute content; respect TIDAL's terms and applicable law.

## Where data is stored

| Path | Contents |
|---|---|
| `%APPDATA%\tidal-desktop\config.json` · `~/.config/tidal-desktop/config.json` (Linux, default) · `~/Library/Application Support/tidal-desktop/config.json` (macOS) | Session tokens, preferences (language, quality, volume, shuffle/repeat, downloads folder and concurrency, window size, order) and optional `client_id` / `client_secret` overrides. |
| `%APPDATA%\tidal-desktop\session.json` · `~/.config/tidal-desktop/session.json` (Linux, default) · `~/Library/Application Support/tidal-desktop/session.json` (macOS) | Queue, current track and playback position (restored paused on restart). |
| `%APPDATA%\tidal-desktop\downloads.json` · `~/.config/tidal-desktop/downloads.json` (Linux, default) · `~/Library/Application Support/tidal-desktop/downloads.json` (macOS) | Index of completed downloads. |
| `%APPDATA%\tidal-desktop\*.lock` · `~/.config/tidal-desktop/*.lock` (Linux, default) · `~/Library/Application Support/tidal-desktop/*.lock` (macOS) | Internal profile, session and downloads locks. |
| `%LOCALAPPDATA%\tidal-desktop\cache\covers` · `~/.cache/tidal-desktop/cache/covers` (Linux, default) · `~/Library/Caches/tidal-desktop/cache/covers` (macOS) | Cover cache (128 MiB cap with eviction; can be cleared from Settings). |
| `%LOCALAPPDATA%\tidal-desktop\cache\manifests` · `~/.cache/tidal-desktop/cache/manifests` (Linux, default) · `~/Library/Caches/tidal-desktop/cache/manifests` (macOS) | Temporary playback manifests (cleaned on exit). |
| `%LOCALAPPDATA%\tidal-desktop\updates` | Downloaded and verified Windows update installers (`RusTidal-Setup-<version>.exe`; Windows installed builds only). |
| `%APPDATA%\tidal-desktop\updates.disabled` ? `~/.config/tidal-desktop/updates.disabled` (Linux, default) ? `~/Library/Application Support/tidal-desktop/updates.disabled` (macOS) | Sidecar marker for the automatic-update opt-out so an older client that rewrites `config.json` cannot silently re-enable unattended updates (removed when automatic updates are re-enabled). |
| `%LOCALAPPDATA%\tidal-desktop\logs` · `~/.cache/tidal-desktop/logs` (Linux, default) · `~/Library/Caches/tidal-desktop/logs` (macOS) | Daily logs `tidal-desktop.log.YYYY-MM-DD` (`warn` level by default; controlled by the `TIDAL_DESKTOP_LOG` variable). |
| `%USERPROFILE%\Music\Tidal Desktop` · `~/Music/Tidal Desktop` (or localized XDG music directory) | Default downloads folder (or the localized OS music folder). |

On Linux, the `~/.config`, `~/.cache` and `~/.local/share` paths shown above are defaults. Configuration and cache paths come from `dirs`: absolute `XDG_CONFIG_HOME` and `XDG_CACHE_HOME` values relocate `config.json`, `session.json`, `downloads.json` and `*.lock` under `$XDG_CONFIG_HOME/tidal-desktop` and the cover/manifest caches and logs under `$XDG_CACHE_HOME/tidal-desktop`; `XDG_DATA_HOME` similarly relocates the managed mpv directory. If `config.json` or `session.json` is corrupt, the app moves it aside as `.corrupt` and starts with default values. Tokens are never written to logs.

## Known limitations

- **Supported operating systems:** Windows 10/11 x64, Linux x86_64 and macOS. Windows remains the reference platform with the `dist` package built by PowerShell; Linux releases also ship a prebuilt `tar.gz` from `ubuntu-latest`, while macOS has no prebuilt release asset yet (build from source with `cargo build --release`). All three are covered by CI build/unit tests, but real-account interactive verification on Linux/macOS is still pending.
- **Auto-update:** only installed Windows builds are eligible (detected by `installer.marker` next to the executable) and updates require a GitHub release with a valid signed manifest; portable, Linux and macOS builds check the manifest only to show availability and link to the releases page. The installer is not commercially code-signed, so SmartScreen may warn.
- **Quality:** lossless FLAC **16-bit / 44.1 kHz** or AAC 320 as alternative/fallback. **No hi-res, MQA or Atmos**: the device-code sign-in flow (TV client) does not receive `HI_RES_LOSSLESS`; TIDAL MAX badges are informational only. Actual quality depends on the plan and credentials.
- **Unofficial credentials:** embedded public client credentials may be revoked or changed by TIDAL, and the endpoints are not a guaranteed public API. If that happens, sign-in, catalog or playback may stop working; there is no availability guarantee. `client_id` and `client_secret` can be overridden in `config.json` (there is no UI to do so).
- **One active instance per profile:** the app does not prevent opening a second window, but it is designed for a single instance. Profile locks serialize config writes and the downloads worker holds `downloads.json.worker.lock` while alive. A second instance shows *"Downloads are unavailable. Another instance may be using this profile."* and cannot download or manage downloads; its worker only retries after that instance restarts. Avoid using two instances at once on the same profile.
- **Downloads:** do not resume after closing the app; changing the folder does not migrate existing files; they are stored track by track rather than as a packaged album; quality is set globally in Settings. Concurrency is limited to **1–4** simultaneous downloads.
- **Player:** no equalizer, output device selector, crossfade or ReplayGain. *Gapless* is always on and cannot be disabled. The theme is dark only.
- **Window:** minimum size **1024×680**; initial size is 1280×800 and the last used size is remembered. No multi-window or system tray.
- **Bounded shutdown:** if another process holds a profile lock, changes that cannot be saved within the shutdown deadline are logged and may not persist (for example, the last window adjustments).
- **Recent and sleep timer:** the **Recent** carousel is local-device history: it is not synced across devices or accounts and is cleared only with **Clear** on Home or by removing the profile; the sleep timer is session-only and is not persisted across restarts.
- **Tests:** there are no automated E2E tests against TIDAL servers; tests are local unit/integration tests with fixtures and `wiremock`, run in CI on Linux, Windows and macOS. Verification with a real account is manual.

## Troubleshooting

- **"mpv was not found" (Windows)** (warning when trying to play): mpv is missing or not in the paths the app searches. The app searches for `mpv.exe` in this priority order: `<exe folder>\mpv\mpv.exe`, `<exe folder>\mpv.exe`, `%LOCALAPPDATA%\tidal-desktop\mpv\mpv.exe` and, only at the end, the `PATH` folders. Note: `scripts\fetch-mpv.ps1` downloads mpv **0.41+** to `vendor\mpv\mpv.exe`, but the app **does not search** `vendor\`. After running it, choose one of these options:
  - run `powershell -ExecutionPolicy Bypass -File scripts\build-release.ps1` and use `dist\tidal-desktop\tidal-desktop.exe` (the release copies `mpv\mpv.exe` and its `VERSION.txt`);
  - for the `target\release` build, copy `vendor\mpv\mpv.exe` to `target\release\mpv\mpv.exe` (or to `%LOCALAPPDATA%\tidal-desktop\mpv\mpv.exe`);
  - or install `shinchiro.mpv` (0.41+) and make sure `mpv.exe` is on `PATH` (only used if there is no copy in the earlier paths).
  If you had an mpv older than 0.41, run `scripts\fetch-mpv.ps1 -Force` (the fetch script does not reuse old versions either): that updates **only** `vendor\mpv\mpv.exe` (and its `PROVENANCE.txt`), not the copies next to the app executable. If an old `mpv.exe` sits in a higher-priority path, act according to the executable you use:
  - **`dist\tidal-desktop\tidal-desktop.exe`:** run `powershell -ExecutionPolicy Bypass -File scripts\build-release.ps1` again (it updates `dist\tidal-desktop\mpv\mpv.exe` and its `VERSION.txt`, not other copies) or replace `dist\tidal-desktop\mpv\mpv.exe` with the new `vendor\mpv\mpv.exe`, and restart the `dist` executable.
  - **`target\release\tidal-desktop.exe`:** `scripts\build-release.ps1` does **not** copy mpv to `target\release`; if an old mpv remains there (`target\release\mpv\mpv.exe` or `target\release\mpv.exe`), that executable will keep using it even after rebuilding the release. Replace that higher-priority copy with the new `vendor\mpv\mpv.exe` and restart `target\release\tidal-desktop.exe`; the alternative is to launch/restart the rebuilt executable `dist\tidal-desktop\tidal-desktop.exe` (which does use the updated mpv in `dist`).
  Installing or updating mpv on `PATH` does not replace an old copy next to the app because executable-folder paths are searched before `PATH`.
- **"mpv was not found" (Linux/macOS)** (warning when trying to play): install mpv **0.41 or newer** (there is no `mpv.exe` on Unix). On Linux use your distribution package manager (for example `sudo apt-get install mpv`) or a newer native build/source build if the distro package is older than 0.41; on macOS use Homebrew (`brew install mpv`) or another 0.41+ build. Verify with `mpv --version`, then choose one of:
  - make sure `mpv` is on `PATH` (searched after the bundled/managed paths, before the fallback dirs);
  - place it at `target/release/mpv/mpv` or `target/release/mpv` (the `<exe_dir>` paths take priority; an older copy there shadows `PATH` and fallbacks);
  - or place it at `~/.local/share/tidal-desktop/mpv/mpv` (Linux) / `~/Library/Application Support/tidal-desktop/mpv/mpv` (macOS).
  Fallbacks `/opt/homebrew/bin/mpv`, `/usr/local/bin/mpv` and `/usr/bin/mpv` are also checked last when the app is launched with a minimal `PATH`. After installing or replacing mpv, restart `target/release/tidal-desktop`; if an older mpv in a higher-priority path (for example `target/release/mpv/mpv` or `target/release/mpv`) is still selected, replace that copy too.
- **Interrupted release during `scripts\build-release.ps1` (Windows):** if the process is killed while replacing `dist\tidal-desktop`, the marker `dist\.publish-backup.txt` remains with the path to the `.old-*` backup. Running `scripts\build-release.ps1` again recovers the state automatically at startup (restores the backup if `dist\tidal-desktop` is missing, or keeps the valid release and cleans the old backup/marker) and then assembles the new release. If recovery cannot complete (for example, the old backup is locked and cannot be deleted, or marker deletion fails), the script **stops with an error before publishing** and leaves the backup and marker intact: verify that `dist\tidal-desktop` is complete, release the lock/delete the old backup (or retry), and run `scripts\build-release.ps1` again. As a manual fallback: if `dist\tidal-desktop` does not exist, rename the `.old-*` folder listed in `dist\.publish-backup.txt` to `dist\tidal-desktop` and delete the marker; if the final folder exists and the marker was orphaned, verify that the release is complete (12 files for current releases; automatic recovery also accepts intact 11-file backups from the previous layout) and only then delete the marker and the `.old-*` backup if it is no longer needed.
- **Expired or rejected session:** the app returns to the sign-in view; authorize again with the device code. If only the *access token* expired and the *refresh token* is still valid, renewal is automatic (even if the app started without network and the connection returned later). To sign out: **Settings → Account → Sign out** (keeps completed downloads and preferences; cancels pending downloads and clears the queue and playback).
- **Offline:** Home, Search, Library, Playlists and streaming need network; the **You're offline** banner appears. **Downloads** plays downloaded content without network or session. Check your connection and retry.
- **"Downloads are unavailable. Another instance may be using this profile.":** another RusTidal instance (or a process holding `downloads.json.worker.lock`) is using the same profile. Close the other instances and restart the app.
- **A download failed or was cancelled:** partials are cleaned; you can queue it again from the menu. If you closed the app, pending downloads do not resume on their own.
- **Cover cache:** **Settings → Storage** shows the used size and allows **Clear cache** (the app only deletes its own cover files; it does not touch your downloads).
- **`cargo` is not recognized or the build fails looking for the MSVC linker (Windows):** open a new terminal after `setup-toolchain.ps1` or add `%USERPROFILE%\.cargo\bin` to `PATH`. Verify that `.cargo\config.toml` exists (generated by `setup-toolchain.ps1`; not versioned) and that the repo uses the GNU host: `rustc -vV` must show `host: x86_64-pc-windows-gnu` and `rustup override list` must list this repository with `stable-x86_64-pc-windows-gnu`. If you had MSVC Rust, run `setup-toolchain.ps1` again (installs and selects the GNU toolchain for the repo) or manually run `rustup toolchain install stable-x86_64-pc-windows-gnu --profile minimal` and `rustup override set stable-x86_64-pc-windows-gnu` inside the repository. If `setup-toolchain.ps1` reports a `cargo` without `rustup`, install rustup from <https://rustup.rs> or remove that `cargo` from `PATH`.
- **Linux build dependencies / missing linker or libraries:** install the CI packages `sudo apt-get install -y libdbus-1-dev libegl1-mesa-dev libgl1-mesa-dev libwayland-dev libx11-dev libxcursor-dev libxi-dev libxkbcommon-dev libxrandr-dev pkg-config`, then confirm `pkg-config --version` works and Rust is stable with `rustc -vV`. Missing `dbus-1`, Wayland/X11, EGL/GL or `pkg-config` errors at build time are fixed by installing those packages and re-running `cargo build --release`. On macOS, install the Xcode Command Line Tools (`xcode-select --install`), ensure `rustup component add rustfmt clippy`, and build with `cargo build --release`; no extra packages are needed.
- **Logs:** located in `logs\tidal-desktop.log.YYYY-MM-DD` under the per-OS cache directory: `%LOCALAPPDATA%\tidal-desktop\logs` (Windows), `~/.cache/tidal-desktop/logs` (Linux default; `$XDG_CACHE_HOME/tidal-desktop/logs` when `XDG_CACHE_HOME` is set), `~/Library/Caches/tidal-desktop/logs` (macOS). For more detail, set `TIDAL_DESKTOP_LOG` to `debug` (or `info`) and launch the app from the same terminal. PowerShell: `$env:TIDAL_DESKTOP_LOG = 'debug'; & .\dist\tidal-desktop\tidal-desktop.exe` (or `Start-Process`); `cmd.exe`: `set TIDAL_DESKTOP_LOG=debug`; bash/zsh on Linux/macOS: `TIDAL_DESKTOP_LOG=debug target/release/tidal-desktop`. The variable only applies to processes launched from that window; clear it with `Remove-Item Env:TIDAL_DESKTOP_LOG` (PowerShell) or `unset TIDAL_DESKTOP_LOG` (bash/zsh). Logs do not include tokens or secrets.
- **Windows auto-update:** automatic checks require the installed build (`installer.marker` next to `tidal-desktop.exe`) and a reachable GitHub release with a valid `latest.json` + `latest.json.sig`; automatic failures are only logged. If a manual check finds an update, use **Settings > Updates > Restart and install** (or the releases page link on portable/non-Windows builds). Installing over an existing per-user install keeps `%APPDATA%` preferences, session and downloads.

## Tests and verification (development)

GitHub Actions CI (`.github/workflows/ci.yml`) runs on an `ubuntu-latest`, `windows-latest`, `macos-latest` matrix: Linux installs the system packages listed above, then all three run `cargo test --locked`, `cargo clippy --all-targets --locked` and `cargo build --release --locked`; `cargo fmt --all -- --check` runs on Linux. Locally, from the repository root:

```powershell
# Windows (PowerShell)
$env:CARGO_BUILD_JOBS = '1'   # optional: limits CPU/RAM
cargo fetch                   # once, with network: caches dependencies so tests can run offline afterwards
cargo fmt --all -- --check
cargo test
cargo clippy --all-targets
powershell -ExecutionPolicy Bypass -File scripts\build-release.ps1
```

```bash
# Linux / macOS (bash/zsh)
export CARGO_BUILD_JOBS=1   # optional: limits CPU/RAM
cargo fetch                 # once, with network: caches dependencies so tests can run offline afterwards
cargo fmt --all -- --check
cargo test
cargo clippy --all-targets
cargo build --release
```

- `cargo test` does not use the network during execution: it uses JSON fixtures and `wiremock`; if `vendor\mpv\mpv.exe` (Windows) or `vendor/mpv/mpv` (Unix) exists with version 0.41+, local player integration tests against real mpv also run (silent audio files generated on the fly) and they skip cleanly when the binary is absent. There are no automated tests against TIDAL. **To work offline**, Cargo needs to download crates.io dependencies the first time: run `cargo fetch` (or `cargo build` / `cargo test`) while connected before disconnecting; afterwards you can run `cargo test --offline`.
- `cargo fmt --all` formats; `cargo clippy --all-targets` lints all targets; CI uses `--locked` for test, clippy and release builds.
- Updater tests use local `wiremock` fixtures and ephemeral Ed25519 keys; no test touches the network or spawns a real installer (test constructors have no updater worker, and graceful-shutdown tests only record the installer path). The release workflow (`.github/workflows/release.yml`) builds and smoke-tests the Windows installer on `windows-latest`, builds and packages the Linux x86_64 tarball on `ubuntu-latest`, and signs the manifest with the `UPDATER_SIGNING_KEY` secret; the local installer build is `scripts\build-installer.ps1 -Version X.Y.Z` (Inno Setup 6.3+; signing is `cargo run --release --locked --bin sign_release_manifest -- ...`, with no extra Python packages).
- `scripts\build-release.ps1` (Windows-only) builds release and assembles `dist\tidal-desktop\` (in staging + atomic swap under lock with a recovery marker that stops publication if cleanup cannot finish; includes staged-validated mpv, `mpv\VERSION.txt` derived from that copy with `Upstream mpv source` commit/tag and provenance validated against staging or its explicit not-recorded line, `THIRD_PARTY_LICENSES.txt`, `THIRD_PARTY_NOTICES.md` with mpv's GPLv2 §3(b) written offer, both READMEs `README.md` and `README.es.md`, and `licenses\*`; does not copy `PROVENANCE.txt` to `dist`); afterwards you can run `dist\tidal-desktop\tidal-desktop.exe` for manual verification. On Linux/macOS use `cargo build --release`; the release workflow additionally produces the Linux tarball, while macOS has no prebuilt release asset. If `Cargo.lock` changes or a dependency is added/removed, regenerate the notices with `python scripts\generate_third_party_licenses.py` (requires Python 3 and crate sources in Cargo's cache; `--check` verifies `THIRD_PARTY_LICENSES.txt` is up to date).

## License and credits

RusTidal is released under the **GNU General Public License v3.0 or later** (`GPL-3.0-or-later`). The full text is in [`LICENSE`](LICENSE). Third-party notices and texts are in [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md) (overview, non-Rust components, upstream source locations for mpv and the **GPLv2 §3(b) written offer** to obtain the Corresponding Source of the packaged Windows `mpv\mpv.exe`) and [`THIRD_PARTY_LICENSES.txt`](THIRD_PARTY_LICENSES.txt) (copyright notices, authors, SPDX licenses and full license texts for the 341 Rust crates resolved for the packaged Windows target, with deduplicated texts). The Windows release folder copies both files (including the written offer) and adds `licenses\OFL-Inter.txt` (Inter), `licenses\mpv-Copyright.txt`, `licenses\GPL-2.0.txt` and `licenses\LGPL-2.1.txt` (mpv, complete upstream texts), plus `mpv\VERSION.txt` with the exact packaged version, the `Upstream mpv source` (commit if the version has a `-g<hash>` suffix, or tag/release if it does not) and the build provenance obtained from `vendor\mpv\PROVENANCE.txt` when it matches the staging copy (shinchiro tag/asset/recipe revision or `winget shinchiro.mpv`), or the explicit indication that it is not recorded; `THIRD_PARTY_NOTICES.md` explains both source lookups and provenance.

`THIRD_PARTY_LICENSES.txt` in the repository covers the 341 crates resolved for the packaged Windows target (`x86_64-pc-windows-gnu`). The Linux release tarball ships its own `THIRD_PARTY_LICENSES.txt` generated for `x86_64-unknown-linux-gnu` during packaging (`scripts/generate_third_party_licenses.py --target x86_64-unknown-linux-gnu --output ...`), because Linux uses target-specific crates from `Cargo.lock` (for example the pure-Rust `zbus` stack enabled by souvlaki's `use_zbus` feature). macOS has no prebuilt release asset, so its target-specific platform crates are not shipped in a generated inventory; `cargo build --release` uses `Cargo.lock`. Windows mpv notices and the GPLv2 ?3(b) written offer are unchanged.

- **Riptide** (Fezzik the Giant, GPL-3.0, <https://github.com/fezzik-the-giant/riptide>): reference for authentication, endpoints and TIDAL API parsers; this project adapts that logic and is therefore GPL-3.0.
- **tidalapi / tiddl**: source of the public client credentials used by the app (unofficial; TIDAL may revoke them).
- **egui / eframe / egui_extras** (MIT OR Apache-2.0), **Inter** (SIL OFL 1.1, <https://github.com/rsms/inter>), **mpv** (0.41+; GPLv2+ / LGPLv2.1+ depending on build, distributed as a separate executable with its full texts in `licenses\`, its version in `mpv\VERSION.txt` and the GPLv2 §3(b) corresponding-source written offer in `THIRD_PARTY_NOTICES.md`), **souvlaki** (media controls: Windows SMTC, Linux MPRIS via pure-Rust `zbus` using the `use_zbus` feature on the session D-Bus, macOS platform backend), **lofty**, **rfd**, **tokio**, **reqwest** and the rest of the crates listed in `THIRD_PARTY_LICENSES.txt` / `Cargo.lock`.
- Project: <https://github.com/MaxiGP0/RusTidal-desktop>
