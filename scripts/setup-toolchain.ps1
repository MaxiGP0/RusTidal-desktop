#Requires -Version 5.1
<#
.SYNOPSIS
    Bootstraps a per-user Rust (GNU host) + portable MinGW-w64 toolchain for Tidal Desktop.
.DESCRIPTION
    Installs, without administrator rights:
      1. rustup + stable Rust for x86_64-pc-windows-gnu (minimal profile) if cargo is absent.
      2. rustfmt and clippy components.
      3. Portable winlibs MinGW-w64 GCC into %LOCALAPPDATA%\tidal-desktop\toolchain\mingw64.
      4. A git-ignored .cargo\config.toml in the repository pointing the GNU target linker to gcc.exe.
    The script is idempotent: already-installed pieces are skipped and it is safe to re-run.
#>
[CmdletBinding()]
param(
    [string]$ToolchainDir = (Join-Path $env:LOCALAPPDATA 'tidal-desktop\toolchain'),
    [switch]$Force
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
try { [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12 } catch { }

$RepoRoot = Split-Path -Parent $PSScriptRoot
$CargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
$RustupExe = Join-Path $CargoBin 'rustup.exe'
$GccPath = Join-Path $ToolchainDir 'mingw64\bin\gcc.exe'
$UserAgent = 'tidal-desktop-setup-script'

function Write-Step([string]$Message) {
    Write-Host "==> $Message" -ForegroundColor Cyan
}

function Write-Ok([string]$Message) {
    Write-Host "    $Message" -ForegroundColor Green
}

function Add-CargoToPath {
    if ((Test-Path $CargoBin) -and (($env:Path -split ';') -notcontains $CargoBin)) {
        $env:Path = "$CargoBin;$env:Path"
    }
}

function Get-RemoteFile([string]$Uri, [string]$OutFile) {
    Write-Host "    Downloading $Uri"
    Invoke-WebRequest -Uri $Uri -OutFile $OutFile -UseBasicParsing -Headers @{ 'User-Agent' = $UserAgent }
    if (-not (Test-Path $OutFile) -or ((Get-Item $OutFile).Length -le 0)) {
        throw "Download failed or produced an empty file: $Uri"
    }
}

Add-CargoToPath

# ---------------------------------------------------------------------------
# 1. rustup / cargo (GNU host, stable, minimal profile)
# ---------------------------------------------------------------------------
$cargoCmd = Get-Command cargo -ErrorAction SilentlyContinue
if ($Force -or -not $cargoCmd) {
    Write-Step 'Installing Rust (x86_64-pc-windows-gnu) with rustup-init'
    # rustup-init derives its mode from argv[0], so the file must keep its canonical name.
    $rustupInitDir = Join-Path $env:TEMP 'tidal-desktop-rustup'
    New-Item -ItemType Directory -Force -Path $rustupInitDir | Out-Null
    $rustupInit = Join-Path $rustupInitDir 'rustup-init.exe'
    Get-RemoteFile -Uri 'https://win.rustup.rs/x86_64' -OutFile $rustupInit
    & $rustupInit --default-host x86_64-pc-windows-gnu --default-toolchain stable --profile minimal -y
    if ($LASTEXITCODE -ne 0) {
        throw "rustup-init failed with exit code $LASTEXITCODE"
    }
    Remove-Item -Recurse -Force $rustupInitDir -ErrorAction SilentlyContinue
    Add-CargoToPath
} else {
    Write-Step 'Rust already installed; skipping rustup-init'
}

if (-not (Test-Path (Join-Path $CargoBin 'cargo.exe'))) {
    throw "cargo.exe not found in $CargoBin after rustup install."
}
Add-CargoToPath
$cargoVersion = (& cargo --version) -join ' '
if ($LASTEXITCODE -ne 0) { throw 'cargo --version failed after install.' }
Write-Ok $cargoVersion

# ---------------------------------------------------------------------------
# 2. rustfmt + clippy components
# ---------------------------------------------------------------------------
Write-Step 'Ensuring rustfmt and clippy components'
if (Test-Path $RustupExe) {
    $installed = (& $RustupExe component list --installed) -join "`n"
    foreach ($component in @('rustfmt', 'clippy')) {
        if ($installed -notmatch "(?m)^$component\b") {
            & $RustupExe component add $component
            if ($LASTEXITCODE -ne 0) { throw "rustup component add $component failed with exit code $LASTEXITCODE" }
        } else {
            Write-Ok "$component already installed"
        }
    }
} else {
    Write-Warning "rustup.exe not found at $RustupExe; cannot verify rustfmt/clippy components."
}

# ---------------------------------------------------------------------------
# 3. Portable MinGW-w64 GCC (winlibs zip) -> <ToolchainDir>\mingw64
# ---------------------------------------------------------------------------
if ($Force -or -not (Test-Path $GccPath)) {
    Write-Step "Installing portable MinGW-w64 GCC into $ToolchainDir"
    New-Item -ItemType Directory -Force -Path $ToolchainDir | Out-Null

    $releases = Invoke-RestMethod -Uri 'https://api.github.com/repos/brechtsanders/winlibs_mingw/releases?per_page=20' `
        -UseBasicParsing -Headers @{ 'User-Agent' = $UserAgent }
    # Prefer the classic GCC build (not the LLVM/experimental flavour), UCRT runtime, x86_64.
    $pattern = '^winlibs-x86_64-posix-seh-gcc-[\d.]+-mingw-w64ucrt-[\d.]+-r\d+\.zip$'
    $asset = $null
    foreach ($release in $releases) {
        $match = @($release.assets | Where-Object { $_.name -match $pattern })
        if ($match.Count -gt 0) {
            $asset = $match[0]
            break
        }
    }
    if (-not $asset) {
        throw 'Could not find a winlibs MinGW-w64 x86_64 UCRT zip asset in the latest GitHub releases.'
    }

    $zipPath = Join-Path $ToolchainDir 'winlibs.zip'
    Write-Ok "Selected $($asset.name) ($([math]::Round($asset.size / 1MB)) MB)"
    Get-RemoteFile -Uri $asset.browser_download_url -OutFile $zipPath
    $expectedSize = [int64]$asset.size
    $actualSize = (Get-Item $zipPath).Length
    if ($expectedSize -gt 0 -and $actualSize -ne $expectedSize) {
        Remove-Item -Force $zipPath -ErrorAction SilentlyContinue
        throw "Downloaded winlibs zip size mismatch: expected $expectedSize bytes, got $actualSize bytes."
    }

    Write-Step 'Extracting MinGW-w64 (this can take a minute)'
    $extractDir = Join-Path $ToolchainDir '_extract'
    if (Test-Path $extractDir) { Remove-Item -Recurse -Force $extractDir }
    New-Item -ItemType Directory -Force -Path $extractDir | Out-Null
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    [System.IO.Compression.ZipFile]::ExtractToDirectory($zipPath, $extractDir)

    $extractedRoot = Join-Path $extractDir 'mingw64'
    if (-not (Test-Path (Join-Path $extractedRoot 'bin\gcc.exe'))) {
        # Some archives nest everything under an extra top-level directory.
        $candidate = Get-ChildItem -Path $extractDir -Recurse -Filter 'gcc.exe' -ErrorAction SilentlyContinue |
            Where-Object { $_.DirectoryName -like '*\mingw64\bin' } | Select-Object -First 1
        if (-not $candidate) {
            throw "gcc.exe was not found inside the extracted winlibs archive ($extractDir)."
        }
        $extractedRoot = Split-Path -Parent (Split-Path -Parent $candidate.DirectoryName)
    }

    $destRoot = Join-Path $ToolchainDir 'mingw64'
    if (Test-Path $destRoot) { Remove-Item -Recurse -Force $destRoot }
    Move-Item -Path $extractedRoot -Destination $destRoot
    Remove-Item -Recurse -Force $extractDir -ErrorAction SilentlyContinue
    Remove-Item -Force $zipPath -ErrorAction SilentlyContinue
} else {
    Write-Step 'MinGW-w64 already installed; skipping download'
}

if (-not (Test-Path $GccPath)) {
    throw "gcc.exe not found at $GccPath after MinGW-w64 setup."
}
$gccVersion = (& $GccPath --version | Select-Object -First 1) -join ' '
if ($LASTEXITCODE -ne 0) { throw "gcc.exe --version failed ($GccPath)." }
Write-Ok $gccVersion

# ---------------------------------------------------------------------------
# 4. Write git-ignored .cargo\config.toml with the GNU target linker
# ---------------------------------------------------------------------------
Write-Step 'Writing .cargo\config.toml linker configuration'
$cargoConfigDir = Join-Path $RepoRoot '.cargo'
New-Item -ItemType Directory -Force -Path $cargoConfigDir | Out-Null
$cargoConfigPath = Join-Path $cargoConfigDir 'config.toml'
$linkerForToml = ($GccPath -replace '\\', '/')
$configText = @(
    '# Generated by scripts/setup-toolchain.ps1. This directory is git-ignored: do not commit.',
    '[target.x86_64-pc-windows-gnu]',
    "linker = `"$linkerForToml`"",
    ''
) -join "`n"
$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
[System.IO.File]::WriteAllText($cargoConfigPath, $configText, $utf8NoBom)
Write-Ok "linker = $linkerForToml"

Write-Host ''
Write-Host 'Toolchain ready.' -ForegroundColor Green
Write-Host "  cargo : $((& cargo --version) -join ' ')"
Write-Host "  linker: $GccPath"
Write-Host 'Open a new terminal (or add %USERPROFILE%\.cargo\bin to PATH) before running cargo.'
