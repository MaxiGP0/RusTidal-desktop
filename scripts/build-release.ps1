#Requires -Version 5.1
<#
.SYNOPSIS
    Builds the release binary and assembles the distributable dist\tidal-desktop\ folder.
.DESCRIPTION
    Steps:
      1. Verifies required repository files (Cargo.toml, README.md, LICENSE,
         THIRD_PARTY_NOTICES.md, THIRD_PARTY_LICENSES.txt, assets\fonts\OFL.txt,
         assets\licenses\mpv-Copyright.txt, GPL-2.0.txt, LGPL-2.1.txt and
         vendor\mpv\mpv.exe), rejecting a missing vendor mpv with fetch instructions.
      2. Runs `vendor\mpv\mpv.exe --version` (GUI-subsystem binary, stdout
         redirected) and requires mpv 0.41 or newer (restricted named-pipe IPC
         prerequisite); the exact packaged version is recorded in mpv\VERSION.txt.
      3. Runs `cargo build --release --message-format=json-render-diagnostics`
         from the repository root with UTF-8 console output decoding (restored
         afterwards). When CARGO_BUILD_JOBS is not set, defaults it to 1.
      4. Derives the release executable from cargo's compiler-artifact JSON, so a
         configured [build] target or CARGO_BUILD_TARGET is respected and fresh
         (up-to-date) builds still work.
      5. Populates and verifies a unique staging directory under dist\, then swaps
         it into dist\tidal-desktop as a unit under an exclusive cross-process
         lock (dist\.release.lock): the previous directory is moved aside, removed
         after a successful swap, and restored if the swap fails.
      6. Prints the resulting release tree (relative paths + sizes) and the
         packaged mpv version.
    The script resolves the repository root relative to its own location, uses
    literal paths (safe for directories with square brackets or non-ASCII names)
    and can be invoked from any current directory. Apart from cargo's own target
    directory, the script only writes under dist\.
#>
[CmdletBinding()]
param()

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$RepoRootFull = [System.IO.Path]::GetFullPath((Split-Path -Parent $PSScriptRoot)).TrimEnd('\')
$DistRoot = Join-Path $RepoRootFull 'dist'
$DistDirFull = [System.IO.Path]::GetFullPath((Join-Path $DistRoot 'tidal-desktop'))
$VendorMpv = Join-Path $RepoRootFull 'vendor\mpv\mpv.exe'
$InterOfl = Join-Path $RepoRootFull 'assets\fonts\OFL.txt'
$MpvCopyright = Join-Path $RepoRootFull 'assets\licenses\mpv-Copyright.txt'
$MpvGpl = Join-Path $RepoRootFull 'assets\licenses\GPL-2.0.txt'
$MpvLgpl = Join-Path $RepoRootFull 'assets\licenses\LGPL-2.1.txt'
$ThirdPartyLicenses = Join-Path $RepoRootFull 'THIRD_PARTY_LICENSES.txt'
$Utf8NoBom = New-Object System.Text.UTF8Encoding($false)
$MinimumMpvMinor = 41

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

# mpv.exe is a Windows GUI-subsystem binary: Start-Process -Wait with
# redirected stdout reliably captures `--version`. Returns $null when the file
# is missing, fails, or prints no recognizable version header.
function Get-MpvVersionInfo {
    param([Parameter(Mandatory = $true)][string]$ExePath)
    if (-not (Test-Path -LiteralPath $ExePath -PathType Leaf)) { return $null }
    $outFile = Join-Path $env:TEMP ("tidal-mpv-version-" + [Guid]::NewGuid().ToString('N') + '.txt')
    try {
        $proc = Start-Process -FilePath $ExePath -ArgumentList '--version' -NoNewWindow -Wait -PassThru `
            -RedirectStandardOutput $outFile -RedirectStandardError ($outFile + '.err')
        if ($proc.ExitCode -ne 0) { return $null }
        if (-not (Test-Path -LiteralPath $outFile)) { return $null }
        $lines = @(Get-Content -LiteralPath $outFile -Encoding UTF8 -ErrorAction SilentlyContinue)
        if ($lines.Count -eq 0) { return $null }
        $first = ("$($lines[0])").Trim()
        if ($first -notmatch '^mpv\s+(v?(\d+)\.(\d+)(?:\.(\d+))?)(-[^\s]+)?') { return $null }
        $major = [int]$Matches[2]
        $minor = [int]$Matches[3]
        $versionToken = $Matches[1]
        $suffix = if ($Matches[5]) { $Matches[5] } else { '' }
        $full = if ($versionToken -match '^v') { "$versionToken$suffix" } else { "v$versionToken$suffix" }
        return [pscustomobject]@{
            FirstLine = $first
            Full      = $full
            Major     = $major
            Minor     = $minor
            Supported = (($major -gt 0) -or ($major -eq 0 -and $minor -ge $MinimumMpvMinor))
            Minimum   = '0.41'
        }
    } catch {
        return $null
    } finally {
        Remove-Item -LiteralPath $outFile -Force -ErrorAction SilentlyContinue
        Remove-Item -LiteralPath ($outFile + '.err') -Force -ErrorAction SilentlyContinue
    }
}

function Assert-ReleaseTree {
    param([Parameter(Mandatory = $true)][string]$Root)
    $expected = @(
        'tidal-desktop.exe',
        'mpv\mpv.exe',
        'mpv\VERSION.txt',
        'README.md',
        'LICENSE',
        'THIRD_PARTY_NOTICES.md',
        'THIRD_PARTY_LICENSES.txt',
        'licenses\OFL-Inter.txt',
        'licenses\mpv-Copyright.txt',
        'licenses\GPL-2.0.txt',
        'licenses\LGPL-2.1.txt'
    )
    foreach ($rel in $expected) {
        $full = Join-Path $Root $rel
        if (-not (Test-Path -LiteralPath $full -PathType Leaf)) {
            throw "Release output is missing '$rel' ($full)."
        }
        if ((Get-Item -LiteralPath $full).Length -le 0) {
            throw "Release output is empty: '$rel' ($full)."
        }
    }
}

# Exclusive cross-process lock file under dist\. The file is intentionally kept
# after release: deleting it could let two processes lock different files.
function Enter-ReleaseLock {
    param(
        [Parameter(Mandatory = $true)][string]$LockPath,
        [int]$TimeoutSeconds = 180
    )
    $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
    while ($true) {
        try {
            return [System.IO.File]::Open(
                $LockPath,
                [System.IO.FileMode]::OpenOrCreate,
                [System.IO.FileAccess]::ReadWrite,
                [System.IO.FileShare]::None
            )
        } catch [System.IO.IOException] {
            if ((Get-Date) -ge $deadline) {
                throw "Timed out waiting for the release lock '$LockPath'. Another build-release.ps1 may be swapping dist\tidal-desktop."
            }
            Start-Sleep -Milliseconds 200
        }
    }
}

# ---------------------------------------------------------------------------
# 1. Prerequisites
# ---------------------------------------------------------------------------
Write-Step 'Checking required source files'
Assert-RequiredFile (Join-Path $RepoRootFull 'Cargo.toml')
Assert-RequiredFile (Join-Path $RepoRootFull 'README.md')
Assert-RequiredFile (Join-Path $RepoRootFull 'LICENSE')
Assert-RequiredFile (Join-Path $RepoRootFull 'THIRD_PARTY_NOTICES.md')
Assert-RequiredFile $ThirdPartyLicenses
Assert-RequiredFile $InterOfl
Assert-RequiredFile $MpvCopyright
Assert-RequiredFile $MpvGpl
Assert-RequiredFile $MpvLgpl
if (-not (Test-Path -LiteralPath $VendorMpv -PathType Leaf)) {
    throw 'vendor\mpv\mpv.exe is missing. Run: powershell -ExecutionPolicy Bypass -File scripts\fetch-mpv.ps1'
}
Assert-RequiredFile $VendorMpv
Write-Ok 'prerequisites OK'

# ---------------------------------------------------------------------------
# 2. Verify the bundled mpv version (0.41+ named-pipe isolation prerequisite)
# ---------------------------------------------------------------------------
Write-Step 'Verifying bundled mpv version (requires 0.41 or newer)'
$mpvInfo = Get-MpvVersionInfo -ExePath $VendorMpv
if ($null -eq $mpvInfo) {
    throw "Could not determine the version of $VendorMpv ('--version' failed or printed unexpected output). Re-run: powershell -ExecutionPolicy Bypass -File scripts\fetch-mpv.ps1 -Force"
}
if (-not $mpvInfo.Supported) {
    throw "vendor\mpv\mpv.exe is mpv $($mpvInfo.Full), but RusTidal requires mpv $($mpvInfo.Minimum) or newer (restricted named-pipe IPC). Run: powershell -ExecutionPolicy Bypass -File scripts\fetch-mpv.ps1 -Force"
}
Write-Ok "mpv $($mpvInfo.Full) (>= $($mpvInfo.Minimum))"

# ---------------------------------------------------------------------------
# 3. cargo build --release (single job unless CARGO_BUILD_JOBS is already set)
# ---------------------------------------------------------------------------
$cargoExe = Resolve-Cargo
if ([string]::IsNullOrWhiteSpace($env:CARGO_BUILD_JOBS)) {
    $env:CARGO_BUILD_JOBS = '1'
}
Write-Step "Building release binary (CARGO_BUILD_JOBS=$($env:CARGO_BUILD_JOBS))"

# Native tools write progress to stderr; keep that from becoming a terminating
# error under Windows PowerShell 5.1 with ErrorActionPreference=Stop. The real
# success check is $LASTEXITCODE right after the process exits. Cargo emits its
# JSON messages as UTF-8 bytes, so decoding is switched to UTF-8 before capture
# and restored in finally; this keeps non-ASCII paths (accented folder names) intact.
Push-Location -LiteralPath $RepoRootFull
$previousErrorAction = $ErrorActionPreference
$previousConsoleEncoding = $null
$consoleEncodingChanged = $false
$buildExit = 1
$cargoOutput = @()
try {
    $ErrorActionPreference = 'Continue'
    try {
        $previousConsoleEncoding = [Console]::OutputEncoding
        [Console]::OutputEncoding = $Utf8NoBom
        $consoleEncodingChanged = $true
    } catch {
        # Some hosts reject console encoding changes (e.g. redirected output);
        # ASCII-only paths still parse fine in that case.
        $consoleEncodingChanged = $false
    }
    # stdout carries cargo's JSON artifact messages; rendered diagnostics and
    # progress still go to stderr in real time.
    $cargoOutput = @(& $cargoExe build --release --message-format=json-render-diagnostics)
    $buildExit = $LASTEXITCODE
} finally {
    if ($consoleEncodingChanged -and $null -ne $previousConsoleEncoding) {
        try { [Console]::OutputEncoding = $previousConsoleEncoding } catch { }
    }
    $ErrorActionPreference = $previousErrorAction
    Pop-Location
}
if ($buildExit -ne 0) {
    throw "cargo build --release failed with exit code $buildExit."
}

# ---------------------------------------------------------------------------
# 4. Locate the release executable reported by cargo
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
# 5. Stage the complete release and swap it into dist\tidal-desktop under lock
# ---------------------------------------------------------------------------
# Refuse to manage anything that is not <repo>\dist\tidal-desktop.
$expectedPrefix = (Join-Path $RepoRootFull 'dist') + '\'
$distLeaf = Split-Path -Leaf $DistDirFull
if (-not $DistDirFull.StartsWith($expectedPrefix, [System.StringComparison]::OrdinalIgnoreCase) -or $distLeaf -ne 'tidal-desktop') {
    throw "Refusing to manage unexpected output directory: $DistDirFull"
}

$runToken = "$PID-" + [Guid]::NewGuid().ToString('N')
$stagingDir = Join-Path $DistRoot (".staging-" + $runToken)
$stagingMpv = Join-Path $stagingDir 'mpv'
$stagingLicenses = Join-Path $stagingDir 'licenses'
$lockStream = $null
$backupDir = $null
$rows = @()
$totalBytes = [int64]0

try {
    Write-Step 'Staging release files'
    [System.IO.Directory]::CreateDirectory($DistRoot) | Out-Null
    [System.IO.Directory]::CreateDirectory($stagingDir) | Out-Null
    [System.IO.Directory]::CreateDirectory($stagingMpv) | Out-Null
    [System.IO.Directory]::CreateDirectory($stagingLicenses) | Out-Null

    $copies = @(
        @{ Source = $releaseExe; Destination = (Join-Path $stagingDir 'tidal-desktop.exe') },
        @{ Source = $VendorMpv; Destination = (Join-Path $stagingMpv 'mpv.exe') },
        @{ Source = (Join-Path $RepoRootFull 'README.md'); Destination = (Join-Path $stagingDir 'README.md') },
        @{ Source = (Join-Path $RepoRootFull 'LICENSE'); Destination = (Join-Path $stagingDir 'LICENSE') },
        @{ Source = (Join-Path $RepoRootFull 'THIRD_PARTY_NOTICES.md'); Destination = (Join-Path $stagingDir 'THIRD_PARTY_NOTICES.md') },
        @{ Source = $ThirdPartyLicenses; Destination = (Join-Path $stagingDir 'THIRD_PARTY_LICENSES.txt') },
        @{ Source = $InterOfl; Destination = (Join-Path $stagingLicenses 'OFL-Inter.txt') },
        @{ Source = $MpvCopyright; Destination = (Join-Path $stagingLicenses 'mpv-Copyright.txt') },
        @{ Source = $MpvGpl; Destination = (Join-Path $stagingLicenses 'GPL-2.0.txt') },
        @{ Source = $MpvLgpl; Destination = (Join-Path $stagingLicenses 'LGPL-2.1.txt') }
    )
    foreach ($copy in $copies) {
        Copy-Item -LiteralPath $copy.Source -Destination $copy.Destination -Force
    }

    $versionLines = @(
        "mpv version: $($mpvInfo.Full)",
        "Minimum required by RusTidal: $($mpvInfo.Minimum)",
        "Version header: $($mpvInfo.FirstLine)",
        "Binary: mpv\mpv.exe (separate executable; see licenses\mpv-Copyright.txt, licenses\GPL-2.0.txt and licenses\LGPL-2.1.txt)",
        "Source: vendor\mpv\mpv.exe, fetched by scripts\fetch-mpv.ps1 (shinchiro/mpv-winbuild-cmake build)"
    )
    [System.IO.File]::WriteAllText((Join-Path $stagingMpv 'VERSION.txt'), (($versionLines -join "`n") + "`n"), $Utf8NoBom)

    Assert-ReleaseTree -Root $stagingDir
    Write-Ok "staged in $stagingDir"

    # Serialize only the swap: overlapping runs may assemble in parallel, but
    # dist\tidal-desktop is always replaced as one complete directory.
    $lockPath = Join-Path $DistRoot '.release.lock'
    $lockStream = Enter-ReleaseLock -LockPath $lockPath
    if ([System.IO.Directory]::Exists($DistDirFull)) {
        $backupDir = Join-Path $DistRoot (".old-" + $runToken)
        [System.IO.Directory]::Move($DistDirFull, $backupDir)
    }
    try {
        [System.IO.Directory]::Move($stagingDir, $DistDirFull)
    } catch {
        if ($backupDir -and (-not [System.IO.Directory]::Exists($DistDirFull)) -and [System.IO.Directory]::Exists($backupDir)) {
            try {
                [System.IO.Directory]::Move($backupDir, $DistDirFull)
                $backupDir = $null
            } catch {
                Write-Warning "Could not restore the previous dist\tidal-desktop from '$backupDir': $($_.Exception.Message)"
            }
        }
        throw
    }
    $backupDirToRemove = $backupDir
    $backupDir = $null
    Assert-ReleaseTree -Root $DistDirFull

    # Compute the listing while the lock is still held so it certifies this run.
    $distFiles = @(Get-ChildItem -LiteralPath $DistDirFull -Recurse -File | Sort-Object FullName)
    foreach ($file in $distFiles) {
        $relative = $file.FullName.Substring($DistDirFull.Length).TrimStart('\')
        $totalBytes += $file.Length
        $rows += [pscustomobject]@{ Relative = $relative; Size = (Format-Size $file.Length) }
    }
    $lockStream.Dispose()
    $lockStream = $null

    if ($backupDirToRemove -and [System.IO.Directory]::Exists($backupDirToRemove)) {
        try {
            Remove-Item -LiteralPath $backupDirToRemove -Recurse -Force
        } catch {
            Write-Warning "Release is ready, but the previous dist backup could not be removed: $backupDirToRemove ($($_.Exception.Message))"
        }
    }
} finally {
    if ($lockStream) {
        $lockStream.Dispose()
    }
    if ([System.IO.Directory]::Exists($stagingDir)) {
        try {
            Remove-Item -LiteralPath $stagingDir -Recurse -Force
        } catch {
            Write-Warning "Could not remove staging directory: $stagingDir"
        }
    }
}

# ---------------------------------------------------------------------------
# 6. Print the resulting tree (relative paths + sizes)
# ---------------------------------------------------------------------------
Write-Step 'Release tree'
$maxLen = 0
foreach ($row in $rows) {
    if ($row.Relative.Length -gt $maxLen) { $maxLen = $row.Relative.Length }
}
Write-Host "    mpv packaged: $($mpvInfo.Full) (>= $($mpvInfo.Minimum))"
Write-Host '    dist\tidal-desktop\'
foreach ($row in $rows) {
    Write-Host ("      {0}  {1}" -f $row.Relative.PadRight($maxLen), $row.Size.PadLeft(10))
}
$summary = "Total: $($rows.Count) files, $(Format-Size $totalBytes)"
Write-Host "    $summary" -ForegroundColor DarkGray
Write-Host "Release ready: $(Join-Path $DistDirFull 'tidal-desktop.exe')" -ForegroundColor Green
