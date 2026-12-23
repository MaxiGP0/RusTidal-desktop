#Requires -Version 5.1
<#
.SYNOPSIS
    Builds the release binary and assembles the distributable dist\tidal-desktop\ folder.
.DESCRIPTION
    Steps:
      1. Verifies required repository files (Cargo.toml, README.md, LICENSE,
         THIRD_PARTY_NOTICES.md, assets\fonts\OFL.txt, vendor\mpv\mpv.exe).
      2. Runs `cargo build --release --message-format=json-render-diagnostics`
         from the repository root. When CARGO_BUILD_JOBS is not set, defaults
         it to 1 to limit CPU/RAM usage.
      3. Derives the release executable from the executable artifact reported by
         cargo (--message-format=json-render-diagnostics), so a configured
         [build] target or CARGO_BUILD_TARGET is respected even when a stale
         target\release\tidal-desktop.exe exists. Fails if cargo reports none.
      4. Recreates dist\tidal-desktop\ and copies the executable, mpv\mpv.exe,
         README.md, LICENSE, THIRD_PARTY_NOTICES.md and licenses\OFL-Inter.txt.
      5. Verifies every copied file exists and is non-empty, then prints the tree.
    The script resolves the repository root relative to its own location, so it
    can be invoked from any current directory. Apart from cargo's own target
    directory, the script only writes under dist\.
#>
[CmdletBinding()]
param()

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$RepoRootFull = [System.IO.Path]::GetFullPath((Split-Path -Parent $PSScriptRoot)).TrimEnd('\')
$DistDirFull = [System.IO.Path]::GetFullPath((Join-Path $RepoRootFull 'dist\tidal-desktop'))
$VendorMpv = Join-Path $RepoRootFull 'vendor\mpv\mpv.exe'
$InterOfl = Join-Path $RepoRootFull 'assets\fonts\OFL.txt'

function Write-Step([string]$Message) {
    Write-Host "==> $Message" -ForegroundColor Cyan
}

function Write-Ok([string]$Message) {
    Write-Host "    $Message" -ForegroundColor DarkGray
}

function Assert-RequiredFile {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [string]$Hint = ''
    )
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        $suffix = if ($Hint) { " $Hint" } else { '' }
        throw "Missing required file: $Path.$suffix"
    }
    if ((Get-Item -LiteralPath $Path).Length -le 0) {
        throw "Required file is empty: $Path"
    }
}

function Resolve-Cargo {
    $command = Get-Command cargo -ErrorAction SilentlyContinue
    if ($command -and $command.Source -and (Test-Path -LiteralPath $command.Source -PathType Leaf)) {
        return $command.Source
    }
    $fallbackDir = Join-Path $env:USERPROFILE '.cargo\bin'
    $fallback = Join-Path $fallbackDir 'cargo.exe'
    if (Test-Path -LiteralPath $fallback -PathType Leaf) {
        if (($env:Path -split ';') -notcontains $fallbackDir) {
            $env:Path = "$fallbackDir;$env:Path"
        }
        return $fallback
    }
    throw 'cargo was not found. Run scripts\setup-toolchain.ps1, open a new terminal, and try again.'
}

function Format-Size([int64]$Bytes) {
    if ($Bytes -ge 1MB) { return ('{0:N1} MB' -f ($Bytes / 1MB)) }
    if ($Bytes -ge 1KB) { return ('{0:N1} KB' -f ($Bytes / 1KB)) }
    return "$Bytes B"
}

# ---------------------------------------------------------------------------
# 1. Prerequisites
# ---------------------------------------------------------------------------
Write-Step 'Checking required source files'
Assert-RequiredFile (Join-Path $RepoRootFull 'Cargo.toml')
Assert-RequiredFile (Join-Path $RepoRootFull 'README.md')
Assert-RequiredFile (Join-Path $RepoRootFull 'LICENSE')
Assert-RequiredFile (Join-Path $RepoRootFull 'THIRD_PARTY_NOTICES.md')
Assert-RequiredFile $InterOfl
if (-not (Test-Path -LiteralPath $VendorMpv -PathType Leaf)) {
    throw 'vendor\mpv\mpv.exe is missing. Run: powershell -ExecutionPolicy Bypass -File scripts\fetch-mpv.ps1'
}
Assert-RequiredFile $VendorMpv
Write-Ok 'prerequisites OK'

# ---------------------------------------------------------------------------
# 2. cargo build --release (single job unless CARGO_BUILD_JOBS is already set)
# ---------------------------------------------------------------------------
$cargoExe = Resolve-Cargo
if ([string]::IsNullOrWhiteSpace($env:CARGO_BUILD_JOBS)) {
    $env:CARGO_BUILD_JOBS = '1'
}
Write-Step "Building release binary (CARGO_BUILD_JOBS=$($env:CARGO_BUILD_JOBS))"

# Native tools write progress to stderr; keep that from becoming a terminating
# error under Windows PowerShell 5.1 with ErrorActionPreference=Stop. The real
# success check is $LASTEXITCODE right after the process exits.
Push-Location -Path $RepoRootFull
$previousErrorAction = $ErrorActionPreference
$buildExit = 1
$cargoOutput = @()
try {
    $ErrorActionPreference = 'Continue'
    # stdout carries cargo's JSON artifact messages; rendered diagnostics and
    # progress still go to stderr in real time.
    $cargoOutput = @(& $cargoExe build --release --message-format=json-render-diagnostics)
    $buildExit = $LASTEXITCODE
} finally {
    $ErrorActionPreference = $previousErrorAction
    Pop-Location
}
if ($buildExit -ne 0) {
    throw "cargo build --release failed with exit code $buildExit."
}

# ---------------------------------------------------------------------------
# 3. Locate the release executable reported by cargo
# ---------------------------------------------------------------------------
# Using cargo's own compiler-artifact message (instead of fixed target paths)
# guarantees the copied binary belongs to this build even when [build] target
# or CARGO_BUILD_TARGET changes the output directory and a stale
# target\release\tidal-desktop.exe exists. Cargo reports fresh (up-to-date)
# artifacts too, so repeated no-op builds keep working.
Write-Step 'Locating release executable'
$releaseExe = $null
foreach ($line in $cargoOutput) {
    if ($line -notmatch '"reason"\s*:\s*"compiler-artifact"') { continue }
    if ($line -notmatch '"name"\s*:\s*"tidal-desktop"') { continue }
    try {
        $message = $line | ConvertFrom-Json
    } catch {
        continue
    }
    if ($message.reason -ne 'compiler-artifact') { continue }
    if ($message.target.name -ne 'tidal-desktop') { continue }
    if (@($message.target.kind) -notcontains 'bin') { continue }
    if (-not $message.PSObject.Properties['executable']) { continue }
    if ([string]::IsNullOrWhiteSpace([string]$message.executable)) { continue }
    $releaseExe = [string]$message.executable
}
if (-not $releaseExe) {
    throw 'Cargo did not report a release executable artifact for tidal-desktop.'
}
$releaseExe = [System.IO.Path]::GetFullPath($releaseExe)
if (-not (Test-Path -LiteralPath $releaseExe -PathType Leaf) -or ((Get-Item -LiteralPath $releaseExe).Length -le 0)) {
    throw "Cargo reported a release executable that is missing or empty: $releaseExe"
}
Write-Ok $releaseExe

# ---------------------------------------------------------------------------
# 4. Recreate dist\tidal-desktop safely and copy the release files
# ---------------------------------------------------------------------------
# Refuse to delete anything that is not <repo>\dist\tidal-desktop.
$expectedPrefix = (Join-Path $RepoRootFull 'dist') + '\'
$distLeaf = Split-Path -Leaf $DistDirFull
if (-not $DistDirFull.StartsWith($expectedPrefix, [System.StringComparison]::OrdinalIgnoreCase) -or $distLeaf -ne 'tidal-desktop') {
    throw "Refusing to clean unexpected output directory: $DistDirFull"
}

Write-Step "Assembling $DistDirFull"
if (Test-Path -LiteralPath $DistDirFull) {
    Remove-Item -LiteralPath $DistDirFull -Recurse -Force
}
New-Item -ItemType Directory -Force -Path $DistDirFull | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $DistDirFull 'mpv') | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $DistDirFull 'licenses') | Out-Null

$copies = @(
    @{ Source = $releaseExe; Destination = (Join-Path $DistDirFull 'tidal-desktop.exe') },
    @{ Source = $VendorMpv; Destination = (Join-Path $DistDirFull 'mpv\mpv.exe') },
    @{ Source = (Join-Path $RepoRootFull 'README.md'); Destination = (Join-Path $DistDirFull 'README.md') },
    @{ Source = (Join-Path $RepoRootFull 'LICENSE'); Destination = (Join-Path $DistDirFull 'LICENSE') },
    @{ Source = (Join-Path $RepoRootFull 'THIRD_PARTY_NOTICES.md'); Destination = (Join-Path $DistDirFull 'THIRD_PARTY_NOTICES.md') },
    @{ Source = $InterOfl; Destination = (Join-Path $DistDirFull 'licenses\OFL-Inter.txt') }
)
foreach ($copy in $copies) {
    Copy-Item -LiteralPath $copy.Source -Destination $copy.Destination -Force
    Assert-RequiredFile -Path $copy.Destination
}

# ---------------------------------------------------------------------------
# 5. Print the resulting tree (relative paths + sizes)
# ---------------------------------------------------------------------------
Write-Step 'Release tree'
$distFiles = @(Get-ChildItem -LiteralPath $DistDirFull -Recurse -File | Sort-Object FullName)
$totalBytes = [int64]0
$rows = @()
foreach ($file in $distFiles) {
    $relative = $file.FullName.Substring($DistDirFull.Length).TrimStart('\')
    $totalBytes += $file.Length
    $rows += [pscustomobject]@{ Relative = $relative; Size = (Format-Size $file.Length) }
}
$maxLen = 0
foreach ($row in $rows) {
    if ($row.Relative.Length -gt $maxLen) { $maxLen = $row.Relative.Length }
}
Write-Host '    dist\tidal-desktop\'
foreach ($row in $rows) {
    Write-Host ("      {0}  {1}" -f $row.Relative.PadRight($maxLen), $row.Size.PadLeft(10))
}
$summary = "Total: $($rows.Count) files, $(Format-Size $totalBytes)"
Write-Host "    $summary" -ForegroundColor DarkGray
Write-Host "Release ready: $(Join-Path $DistDirFull 'tidal-desktop.exe')" -ForegroundColor Green
exit 0
