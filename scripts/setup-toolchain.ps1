#Requires -Version 5.1
<#
.SYNOPSIS
    Bootstraps a per-user Rust (GNU host) + portable MinGW-w64 toolchain for Tidal Desktop.
.DESCRIPTION
    Installs, without administrator rights:
      1. rustup + stable Rust for x86_64-pc-windows-gnu (minimal profile) if cargo is absent.
      2. Ensures the stable-x86_64-pc-windows-gnu toolchain exists (also when a
         different Rust host, e.g. MSVC, was already installed) and selects it
         for this repository with `rustup override set` (it does not change the
         user's global default toolchain). Requires rustup: a standalone cargo
         installation without rustup stops with instructions.
      3. rustfmt and clippy components for stable-x86_64-pc-windows-gnu.
      4. Portable winlibs MinGW-w64 GCC into %LOCALAPPDATA%\tidal-desktop\toolchain\mingw64.
      5. A git-ignored .cargo\config.toml in the repository pointing the GNU target linker to gcc.exe.
      6. Verifies that the repository selects an x86_64-pc-windows-gnu host.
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
$GnuToolchain = 'stable-x86_64-pc-windows-gnu'
$UserAgent = 'tidal-desktop-setup-script'

function Write-Step([string]$Message) {
    Write-Host "==> $Message" -ForegroundColor Cyan
}

function Write-Ok([string]$Message) {
    Write-Host "    $Message" -ForegroundColor Green
}

function Add-CargoToPath {
    if ((Test-Path -LiteralPath $CargoBin) -and (($env:Path -split ';') -notcontains $CargoBin)) {
        $env:Path = "$CargoBin;$env:Path"
    }
}

function Get-RemoteFile([string]$Uri, [string]$OutFile) {
    Write-Host "    Downloading $Uri"
    Invoke-WebRequest -Uri $Uri -OutFile $OutFile -UseBasicParsing -Headers @{ 'User-Agent' = $UserAgent }
    if (-not (Test-Path -LiteralPath $OutFile) -or ((Get-Item -LiteralPath $OutFile).Length -le 0)) {
        throw "Download failed or produced an empty file: $Uri"
    }
}

function Find-Rustup {
    if (Test-Path -LiteralPath $RustupExe -PathType Leaf) {
        return $RustupExe
    }
    $cmd = Get-Command rustup -ErrorAction SilentlyContinue
    if ($cmd -and $cmd.Source -and (Test-Path -LiteralPath $cmd.Source -PathType Leaf)) {
        return $cmd.Source
    }
    return $null
}

Add-CargoToPath

# ---------------------------------------------------------------------------
# 1. rustup / cargo (GNU host, stable, minimal profile) when missing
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
    Remove-Item -LiteralPath $rustupInitDir -Recurse -Force -ErrorAction SilentlyContinue
    Add-CargoToPath
} else {
    Write-Step 'Rust already installed; ensuring the GNU toolchain is available and selected'
}

Add-CargoToPath
$cargoCmd = Get-Command cargo -ErrorAction SilentlyContinue
if (-not $cargoCmd -and (Test-Path -LiteralPath (Join-Path $CargoBin 'cargo.exe') -PathType Leaf)) {
    Add-CargoToPath
    $cargoCmd = Get-Command cargo -ErrorAction SilentlyContinue
}
if (-not $cargoCmd -or -not $cargoCmd.Source) {
    throw "cargo was not found after rustup setup (looked in PATH and $CargoBin). Open a new terminal and re-run this script."
}
$cargoVersion = (& cargo --version) -join ' '
if ($LASTEXITCODE -ne 0) { throw 'cargo --version failed after install.' }
Write-Ok $cargoVersion

$resolvedRustup = Find-Rustup
if (-not $resolvedRustup) {
    throw ("cargo was found at '$($cargoCmd.Source)', but rustup was not found (looked in $CargoBin and PATH). " +
        "Tidal Desktop needs rustup to install and select the $GnuToolchain toolchain. " +
        "Install rustup from https://rustup.rs, open a new terminal and re-run this script; " +
        "if a standalone cargo installation is shadowing rustup, remove it from PATH or let rustup manage cargo.")
}

# ---------------------------------------------------------------------------
# 2. GNU-hosted toolchain + rustfmt + clippy (also for pre-existing MSVC Rust)
# ---------------------------------------------------------------------------
Write-Step "Ensuring Rust toolchain $GnuToolchain (GNU host)"
$toolchains = @(& $resolvedRustup toolchain list)
if ($LASTEXITCODE -ne 0) {
    throw "rustup toolchain list failed with exit code $LASTEXITCODE."
}
$hasGnuToolchain = $false
foreach ($line in $toolchains) {
    if (("$line").Trim() -match '^stable-x86_64-pc-windows-gnu(\s|$)') {
        $hasGnuToolchain = $true
        break
    }
}
if (-not $hasGnuToolchain) {
    Write-Host "    Installing $GnuToolchain (minimal profile)"
    & $resolvedRustup toolchain install $GnuToolchain --profile minimal
    if ($LASTEXITCODE -ne 0) {
        throw "rustup toolchain install $GnuToolchain failed with exit code $LASTEXITCODE."
    }
} else {
    Write-Ok "$GnuToolchain already installed"
}

Write-Step "Selecting $GnuToolchain for this repository (rustup override)"
Push-Location -LiteralPath $RepoRoot
try {
    & $resolvedRustup override set $GnuToolchain
    if ($LASTEXITCODE -ne 0) {
        throw "rustup override set $GnuToolchain failed with exit code $LASTEXITCODE."
    }
} finally {
    Pop-Location
}
Write-Ok "override: $GnuToolchain for $RepoRoot"

Write-Step "Ensuring rustfmt and clippy for $GnuToolchain"
$installedComponents = @(& $resolvedRustup component list --toolchain $GnuToolchain --installed)
if ($LASTEXITCODE -ne 0) {
    throw "rustup component list --toolchain $GnuToolchain failed with exit code $LASTEXITCODE."
}
foreach ($component in @('rustfmt', 'clippy')) {
    $present = $false
    foreach ($line in $installedComponents) {
        if (("$line").Trim() -match "^$component\b") {
            $present = $true
            break
        }
    }
    if (-not $present) {
        & $resolvedRustup component add --toolchain $GnuToolchain $component
        if ($LASTEXITCODE -ne 0) {
            throw "rustup component add $GnuToolchain $component failed with exit code $LASTEXITCODE"
        }
    } else {
        Write-Ok "$component already installed for $GnuToolchain"
    }
}

# ---------------------------------------------------------------------------
# 3. Portable MinGW-w64 GCC (winlibs zip) -> <ToolchainDir>\mingw64
# ---------------------------------------------------------------------------
if ($Force -or -not (Test-Path -LiteralPath $GccPath)) {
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
    $actualSize = (Get-Item -LiteralPath $zipPath).Length
    if ($expectedSize -gt 0 -and $actualSize -ne $expectedSize) {
        Remove-Item -LiteralPath $zipPath -Force -ErrorAction SilentlyContinue
        throw "Downloaded winlibs zip size mismatch: expected $expectedSize bytes, got $actualSize bytes."
    }

    Write-Step 'Extracting MinGW-w64 (this can take a minute)'
    $extractDir = Join-Path $ToolchainDir '_extract'
    if (Test-Path -LiteralPath $extractDir) { Remove-Item -LiteralPath $extractDir -Recurse -Force }
    New-Item -ItemType Directory -Force -Path $extractDir | Out-Null
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    [System.IO.Compression.ZipFile]::ExtractToDirectory($zipPath, $extractDir)

    $extractedRoot = Join-Path $extractDir 'mingw64'
    if (-not (Test-Path -LiteralPath (Join-Path $extractedRoot 'bin\gcc.exe'))) {
        # Some archives nest everything under an extra top-level directory.
        $candidate = Get-ChildItem -Path $extractDir -Recurse -Filter 'gcc.exe' -ErrorAction SilentlyContinue |
            Where-Object { $_.DirectoryName -like '*\mingw64\bin' } | Select-Object -First 1
        if (-not $candidate) {
            throw "gcc.exe was not found inside the extracted winlibs archive ($extractDir)."
        }
        $extractedRoot = Split-Path -Parent (Split-Path -Parent $candidate.DirectoryName)
    }

    $destRoot = Join-Path $ToolchainDir 'mingw64'
    if (Test-Path -LiteralPath $destRoot) { Remove-Item -LiteralPath $destRoot -Recurse -Force }
    Move-Item -LiteralPath $extractedRoot -Destination $destRoot
    Remove-Item -LiteralPath $extractDir -Recurse -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $zipPath -Force -ErrorAction SilentlyContinue
} else {
    Write-Step 'MinGW-w64 already installed; skipping download'
}

if (-not (Test-Path -LiteralPath $GccPath)) {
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

# ---------------------------------------------------------------------------
# 5. Verify that the repository now selects an x86_64-pc-windows-gnu host
# ---------------------------------------------------------------------------
Write-Step "Verifying the Rust host selected in $RepoRoot"
$cargoDir = Split-Path -Parent $cargoCmd.Source
$rustcExe = Join-Path $cargoDir 'rustc.exe'
if (-not (Test-Path -LiteralPath $rustcExe -PathType Leaf)) {
    $rustcCmd = Get-Command rustc -ErrorAction SilentlyContinue
    if (-not $rustcCmd -or -not $rustcCmd.Source) {
        throw 'rustc was not found after rustup setup.'
    }
    $rustcExe = $rustcCmd.Source
}
Push-Location -LiteralPath $RepoRoot
try {
    $rustcVerbose = @(& $rustcExe -vV)
    if ($LASTEXITCODE -ne 0) {
        throw "rustc -vV failed with exit code $LASTEXITCODE."
    }
} finally {
    Pop-Location
}
$hostLine = $rustcVerbose | Where-Object { $_ -match '^host:' } | Select-Object -First 1
if (-not $hostLine -or $hostLine -notmatch 'x86_64-pc-windows-gnu') {
    throw ("The toolchain selected in $RepoRoot is not GNU-hosted (got '$hostLine'; expected x86_64-pc-windows-gnu). " +
        "Run 'rustup override set $GnuToolchain' inside the repository and retry.")
}
Write-Ok ("selected host: " + $hostLine.Trim())

Write-Host ''
Write-Host 'Toolchain ready.' -ForegroundColor Green
Write-Host "  cargo : $((& cargo --version) -join ' ')"
Write-Host "  rustc : $hostLine"
Write-Host "  linker: $GccPath"
Write-Host "  Note  : '$GnuToolchain' is selected for this repository via a rustup override (global default unchanged)."
Write-Host 'Open a new terminal (or add %USERPROFILE%\.cargo\bin to PATH) before running cargo.'
