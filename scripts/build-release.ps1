#Requires -Version 5.1
<#
.SYNOPSIS
    Builds the release binary and assembles the distributable dist\tidal-desktop\ folder.
.DESCRIPTION
    Steps:
      1. Verifies required repository files (Cargo.toml, README.md, README.es.md, LICENSE,
         THIRD_PARTY_NOTICES.md, THIRD_PARTY_LICENSES.txt, assets\fonts\OFL.txt,
         assets\licenses\mpv-Copyright.txt, GPL-2.0.txt, LGPL-2.1.txt and
         vendor\mpv\mpv.exe), rejecting a missing vendor mpv with fetch instructions.
      2. Runs `vendor\mpv\mpv.exe --version` (GUI-subsystem binary, stdout
         redirected) and requires mpv 0.41 or newer as an early prerequisite
         before building. After copying that binary into the staging directory,
         validates the STAGED mpv.exe again, requires mpv 0.41 or newer, and
         records that staged copy's version in mpv\VERSION.txt (version header,
         minimum, upstream source commit/tag URL, optional build provenance
         accepted only from vendor\mpv\PROVENANCE.txt when its recorded version
         matches the staged copy, and the written source offer). The provenance
         sidecar itself is not copied into dist\.
      3. Runs `cargo build --release --message-format=json-render-diagnostics`
         from the repository root with UTF-8 console output decoding (restored
         afterwards). When CARGO_BUILD_JOBS is not set, defaults it to 1.
      4. Derives the release executable from cargo's compiler-artifact JSON, so a
         configured [build] target or CARGO_BUILD_TARGET is respected and fresh
         (up-to-date) builds still work.
      5. Early on every invocation, under the exclusive release lock, recovers an
         interrupted publication from dist\.publish-backup.txt (restoring or
         cleaning the recorded .old-* backup). Recovery accepts intact backups
         from the previous 11-file layout as well as the current 12-file layout;
         newly staged and published releases must contain all 12 files. If
         recovery cannot finish (for example, a stale backup cannot be removed),
         it throws and stops before publication so the marker still references
         that backup. Then populates and verifies a unique staging directory
         under dist\, records the backup path in dist\.publish-backup.txt BEFORE
         moving the previous release aside, swaps staging into
         dist\tidal-desktop as a unit, restores the backup if the swap fails,
         and removes the marker only after the swap and backup cleanup succeed.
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
$PublishMarker = Join-Path $DistRoot '.publish-backup.txt'
$VendorMpv = Join-Path $RepoRootFull 'vendor\mpv\mpv.exe'
$VendorProvenance = Join-Path $RepoRootFull 'vendor\mpv\PROVENANCE.txt'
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
    param(
        [Parameter(Mandatory = $true)][string]$Root,
        [switch]$AllowLegacyLayout
    )
    $expected = @(
        'tidal-desktop.exe',
        'mpv\mpv.exe',
        'mpv\VERSION.txt',
        'README.md'
    )
    if (-not $AllowLegacyLayout) {
        $expected += 'README.es.md'
    }
    $expected += @(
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

# Recovery/orphan-marker checks accept intact releases from the previous
# 11-file layout (without README.es.md) as well as the current 12-file layout.
# New staging and newly published releases still use strict Assert-ReleaseTree.
function Test-ReleaseTreeQuiet {
    param([Parameter(Mandatory = $true)][string]$Root)
    try {
        Assert-ReleaseTree -Root $Root -AllowLegacyLayout
        return $true
    } catch {
        return $false
    }
}

function Get-ManualRecoveryInstructions {
    param(
        [Parameter(Mandatory = $true)][string]$FinalDir,
        [Parameter(Mandatory = $true)][string]$MarkerPath,
        [string]$BackupDir = ''
    )
    if ($BackupDir) {
        return "Automatic recovery failed. Final: '$FinalDir'. Backup: '$BackupDir'. Marker: '$MarkerPath'. Manual recovery: if the backup is a complete release tree, move '$FinalDir' out of the way, rename '$BackupDir' to '$FinalDir', and delete '$MarkerPath'; if no valid backup exists, delete '$FinalDir' and '$MarkerPath' and re-run scripts\build-release.ps1."
    }
    return "Automatic recovery failed. Final: '$FinalDir'. Marker: '$MarkerPath'. Manual recovery: locate the previous release backup (dist\.old-*), restore it to '$FinalDir' if valid, and delete '$MarkerPath'; if no valid backup exists, delete '$FinalDir' and '$MarkerPath' and re-run scripts\build-release.ps1."
}

# Marker deletion failures must stop recovery/publication (never silently leave
# an unresolved recovery reference that a later publish could overwrite).
function Remove-PublishMarkerOrThrow {
    param([Parameter(Mandatory = $true)][string]$MarkerPath)
    try {
        Remove-Item -LiteralPath $MarkerPath -Force -ErrorAction Stop
    } catch {
        throw "Could not remove the publication marker '$MarkerPath': $($_.Exception.Message). Publication stopped; verify dist\tidal-desktop is a valid release, remove the marker, or re-run scripts\build-release.ps1."
    }
}

# Reads the optional fetch provenance sidecar (bounded UTF-8, single-line
# "Key: value" fields only). Returns $null when missing, unreadable, malformed
# or unsafe; callers then fall back to an explicit "not recorded" line.
function Read-MpvProvenance {
    param([Parameter(Mandatory = $true)][string]$Path)
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { return $null }
    try {
        $item = Get-Item -LiteralPath $Path
        if ($item.Length -le 0 -or $item.Length -gt 65536) { return $null }
        $text = [System.IO.File]::ReadAllText($Path, [System.Text.Encoding]::UTF8)
        if ($text -match '[\x00-\x08\x0B\x0C\x0E-\x1F\x7F]') { return $null }
        $fields = @{}
        $lineCount = 0
        foreach ($rawLine in ($text -split "`r?`n")) {
            $line = $rawLine.Trim()
            if (-not $line) { continue }
            $lineCount++
            if ($lineCount -gt 32 -or $line.Length -gt 1536) { return $null }
            if ($line -notmatch '^([A-Za-z][A-Za-z0-9 _/-]*):[ \t]*(.+)$') { return $null }
            $key = $Matches[1].Trim()
            $value = $Matches[2].Trim()
            if (-not $value -or $fields.ContainsKey($key)) { return $null }
            $fields[$key] = $value
        }
        if ($fields.Count -eq 0) { return $null }
        return $fields
    } catch {
        return $null
    }
}

# Upstream mpv source line: a -g<hash> suffix identifies the commit; a
# suffix-free version (e.g. mpv 0.41.0) maps to the upstream tag/release.
function Get-MpvUpstreamSourceLine {
    param([Parameter(Mandatory = $true)]$MpvInfo)
    $full = [string]$MpvInfo.Full
    if ($full -match '-g([0-9a-f]{7,40})') {
        $commit = $Matches[1].ToLowerInvariant()
        return "Upstream mpv source: https://github.com/mpv-player/mpv/commit/$commit (commit $commit from the -g suffix in mpv version $full; repository https://github.com/mpv-player/mpv)"
    }
    $tag = $full
    if ($full -match '^v?(\d+\.\d+(?:\.\d+)?)') { $tag = 'v' + $Matches[1] }
    return "Upstream mpv source: https://github.com/mpv-player/mpv/releases/tag/$tag (upstream tag $tag for suffix-free mpv version $full; no commit hash suffix; repository https://github.com/mpv-player/mpv)"
}

# Durable recovery for an interrupted publish swap. The marker records the
# backup directory of the previous release; it is written before the previous
# dist\tidal-desktop is moved aside and is only removed once the new release is
# in place and the backup has been cleaned up.
function Invoke-PublishRecovery {
    param(
        [Parameter(Mandatory = $true)][string]$DistRoot,
        [Parameter(Mandatory = $true)][string]$FinalDir,
        [Parameter(Mandatory = $true)][string]$MarkerPath
    )
    if (-not (Test-Path -LiteralPath $MarkerPath -PathType Leaf)) { return }
    Write-Step 'Recovering from an interrupted release publication'
    $backupFromMarker = $null
    $markerResolved = $false
    try {
        $markerText = [System.IO.File]::ReadAllText($MarkerPath, [System.Text.Encoding]::UTF8)
        $lines = @($markerText -split "`r?`n" | ForEach-Object { $_.Trim() } | Where-Object { $_ })
        if ($lines.Count -gt 0) {
            $rawPath = [string]$lines[0]
            if ([System.IO.Path]::IsPathRooted($rawPath)) {
                $candidate = [System.IO.Path]::GetFullPath($rawPath)
            } else {
                $candidate = [System.IO.Path]::GetFullPath((Join-Path $DistRoot $rawPath))
            }
            $distFull = [System.IO.Path]::GetFullPath($DistRoot).TrimEnd('\')
            $candidateParent = [System.IO.Path]::GetDirectoryName($candidate)
            if ($candidateParent -and ($candidateParent.TrimEnd('\') -ieq $distFull) -and ([System.IO.Path]::GetFileName($candidate) -ine [System.IO.Path]::GetFileName($FinalDir))) {
                $backupFromMarker = $candidate
                $markerResolved = $true
            }
        }
    } catch {
        $markerResolved = $false
    }
    if (-not $markerResolved) {
        $hint = Get-ManualRecoveryInstructions -FinalDir $FinalDir -MarkerPath $MarkerPath -BackupDir ''
        throw "The publication marker '$MarkerPath' is unreadable or does not name a backup directory directly under '$DistRoot'. $hint"
    }

    $finalExists = [System.IO.Directory]::Exists($FinalDir)
    $backupExists = [System.IO.Directory]::Exists($backupFromMarker)
    $finalValid = $false
    $backupValid = $false
    if ($finalExists) { $finalValid = Test-ReleaseTreeQuiet -Root $FinalDir }
    if ($backupExists) { $backupValid = Test-ReleaseTreeQuiet -Root $backupFromMarker }

    if (-not $finalExists) {
        if ($backupExists -and $backupValid) {
            [System.IO.Directory]::Move($backupFromMarker, $FinalDir)
            Remove-PublishMarkerOrThrow -MarkerPath $MarkerPath
            Write-Warning "Interrupted publication recovered: restored the previous release from '$backupFromMarker' to '$FinalDir' and removed '$MarkerPath'."
            return
        }
        $hint = Get-ManualRecoveryInstructions -FinalDir $FinalDir -MarkerPath $MarkerPath -BackupDir $backupFromMarker
        if ($backupExists) {
            throw "Interrupted publication left '$FinalDir' missing and the recorded backup '$backupFromMarker' is not a valid release tree. $hint"
        }
        throw "Interrupted publication left '$FinalDir' missing and the recorded backup '$backupFromMarker' does not exist. $hint"
    }

    if ($backupExists) {
        if ($finalValid) {
            try {
                Remove-Item -LiteralPath $backupFromMarker -Recurse -Force -ErrorAction Stop
            } catch {
                $hint = Get-ManualRecoveryInstructions -FinalDir $FinalDir -MarkerPath $MarkerPath -BackupDir $backupFromMarker
                throw "Could not remove the stale backup '$backupFromMarker' during recovery: $($_.Exception.Message). Publication stopped: the valid release at '$FinalDir' was kept and '$MarkerPath' still references that backup. Verify '$FinalDir' is complete, free any lock on the backup and remove '$backupFromMarker' (or re-run scripts\build-release.ps1 after doing so). $hint"
            }
            Remove-PublishMarkerOrThrow -MarkerPath $MarkerPath
            Write-Warning "Kept the validated release at '$FinalDir'; removed stale backup '$backupFromMarker' and marker '$MarkerPath'."
            return
        }
        if ($backupValid) {
            try {
                Remove-Item -LiteralPath $FinalDir -Recurse -Force -ErrorAction Stop
            } catch {
                $hint = Get-ManualRecoveryInstructions -FinalDir $FinalDir -MarkerPath $MarkerPath -BackupDir $backupFromMarker
                throw "Could not remove the incomplete release '$FinalDir' while restoring backup '$backupFromMarker': $($_.Exception.Message). $hint"
            }
            try {
                [System.IO.Directory]::Move($backupFromMarker, $FinalDir)
            } catch {
                $hint = Get-ManualRecoveryInstructions -FinalDir $FinalDir -MarkerPath $MarkerPath -BackupDir $backupFromMarker
                throw "Could not restore backup '$backupFromMarker' to '$FinalDir': $($_.Exception.Message). $hint"
            }
            Remove-PublishMarkerOrThrow -MarkerPath $MarkerPath
            Write-Warning "Incomplete release at '$FinalDir' was replaced with the previous release from '$backupFromMarker'; removed '$MarkerPath'."
            return
        }
        $hint = Get-ManualRecoveryInstructions -FinalDir $FinalDir -MarkerPath $MarkerPath -BackupDir $backupFromMarker
        throw "Interrupted publication left neither '$FinalDir' nor backup '$backupFromMarker' as a valid release tree. $hint"
    }

    if ($finalValid) {
        Remove-PublishMarkerOrThrow -MarkerPath $MarkerPath
        Write-Warning "Removed stale publication marker '$MarkerPath': '$FinalDir' is a valid release and backup '$backupFromMarker' no longer exists."
        return
    }
    $hint = Get-ManualRecoveryInstructions -FinalDir $FinalDir -MarkerPath $MarkerPath -BackupDir $backupFromMarker
    throw "Publication marker '$MarkerPath' references missing backup '$backupFromMarker' and '$FinalDir' is not a valid release tree. $hint"
}

# ---------------------------------------------------------------------------
# 0. Recover an interrupted publication early, under the release lock
# ---------------------------------------------------------------------------
[System.IO.Directory]::CreateDirectory($DistRoot) | Out-Null
$recoveryLockPath = Join-Path $DistRoot '.release.lock'
$recoveryLock = $null
try {
    $recoveryLock = Enter-ReleaseLock -LockPath $recoveryLockPath
    Invoke-PublishRecovery -DistRoot $DistRoot -FinalDir $DistDirFull -MarkerPath $PublishMarker
} finally {
    if ($recoveryLock) {
        $recoveryLock.Dispose()
    }
}

# ---------------------------------------------------------------------------
# 1. Prerequisites
# ---------------------------------------------------------------------------
Write-Step 'Checking required source files'
Assert-RequiredFile (Join-Path $RepoRootFull 'Cargo.toml')
Assert-RequiredFile (Join-Path $RepoRootFull 'README.md')
Assert-RequiredFile (Join-Path $RepoRootFull 'README.es.md')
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
$vendorMpvInfo = Get-MpvVersionInfo -ExePath $VendorMpv
if ($null -eq $vendorMpvInfo) {
    throw "Could not determine the version of $VendorMpv ('--version' failed or printed unexpected output). Re-run: powershell -ExecutionPolicy Bypass -File scripts\fetch-mpv.ps1 -Force"
}
if (-not $vendorMpvInfo.Supported) {
    throw "vendor\mpv\mpv.exe is mpv $($vendorMpvInfo.Full), but RusTidal requires mpv $($vendorMpvInfo.Minimum) or newer (restricted named-pipe IPC). Run: powershell -ExecutionPolicy Bypass -File scripts\fetch-mpv.ps1 -Force"
}
Write-Ok "vendor mpv $($vendorMpvInfo.Full) (>= $($vendorMpvInfo.Minimum); the staged copy is validated again)"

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
$stagedMpvInfo = $null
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
        @{ Source = (Join-Path $RepoRootFull 'README.es.md'); Destination = (Join-Path $stagingDir 'README.es.md') },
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

    # Validate the exact staged copy (not the earlier vendor observation) and
    # derive every VERSION.txt field from it; if vendor\mpv\mpv.exe changed while
    # cargo was building, an unsupported/broken copy is rejected here and the
    # release is not published.
    Write-Step 'Validating staged mpv copy (requires 0.41 or newer)'
    $stagedMpvPath = Join-Path $stagingMpv 'mpv.exe'
    $stagedMpvInfo = Get-MpvVersionInfo -ExePath $stagedMpvPath
    if ($null -eq $stagedMpvInfo) {
        throw "Could not determine the version of the staged mpv '$stagedMpvPath' ('--version' failed or printed unexpected output). vendor\mpv\mpv.exe may have changed during the build; nothing was published. Re-run: powershell -ExecutionPolicy Bypass -File scripts\fetch-mpv.ps1 -Force"
    }
    if (-not $stagedMpvInfo.Supported) {
        throw "The staged mpv '$stagedMpvPath' is mpv $($stagedMpvInfo.Full), but RusTidal requires mpv $($stagedMpvInfo.Minimum) or newer (restricted named-pipe IPC). vendor\mpv\mpv.exe may have changed during the build; nothing was published. Run: powershell -ExecutionPolicy Bypass -File scripts\fetch-mpv.ps1 -Force"
    }
    Write-Ok "staged mpv $($stagedMpvInfo.Full) (>= $($stagedMpvInfo.Minimum))"

    $upstreamSourceLine = Get-MpvUpstreamSourceLine -MpvInfo $stagedMpvInfo
    $versionLines = @(
        "mpv version: $($stagedMpvInfo.Full)",
        "Minimum required by RusTidal: $($stagedMpvInfo.Minimum)",
        "Version header: $($stagedMpvInfo.FirstLine)",
        "Binary: mpv\mpv.exe (separate executable; see licenses\mpv-Copyright.txt, licenses\GPL-2.0.txt and licenses\LGPL-2.1.txt)",
        "Source: vendor\mpv\mpv.exe, fetched by scripts\fetch-mpv.ps1 (shinchiro/mpv-winbuild-cmake build)",
        $upstreamSourceLine,
        "Build recipe and dependency sources: https://github.com/shinchiro/mpv-winbuild-cmake"
    )
    # Optional provenance sidecar written by fetch-mpv.ps1. It is accepted only
    # when its version/header matches the STAGED binary; the sidecar itself is
    # never copied into dist (the 12-file layout is unchanged).
    $provenance = Read-MpvProvenance -Path $VendorProvenance
    $provenanceAccepted = $false
    if ($null -ne $provenance) {
        $hasVersion = $provenance.ContainsKey('mpv version')
        $hasHeader = $provenance.ContainsKey('Version header')
        $hasFetchSource = $provenance.ContainsKey('Fetch source')
        if ($hasFetchSource -and ($hasVersion -or $hasHeader)) {
            $versionOk = (-not $hasVersion) -or ($provenance['mpv version'] -ceq $stagedMpvInfo.Full)
            $headerOk = (-not $hasHeader) -or ($provenance['Version header'] -ceq $stagedMpvInfo.FirstLine)
            if ($versionOk -and $headerOk) { $provenanceAccepted = $true }
        }
    }
    if ($provenanceAccepted) {
        foreach ($provKey in @('Fetch source', 'Shinchiro release tag', 'Shinchiro release URL', 'Shinchiro asset', 'Build recipe revision', 'Build recipe source')) {
            if ($provenance.ContainsKey($provKey)) {
                $versionLines += "${provKey}: $($provenance[$provKey])"
            }
        }
        Write-Ok "build provenance recorded (Fetch source: $($provenance['Fetch source']))"
    } else {
        Write-Warning "Build provenance for staged mpv $($stagedMpvInfo.Full) is missing, invalid or does not match vendor\mpv\PROVENANCE.txt; recording an explicit not-recorded line in mpv\VERSION.txt."
        $versionLines += 'Build provenance: not recorded for this copy (pre-existing/manual/winget copy without provenance; re-run scripts\fetch-mpv.ps1 -Force to record release tag, asset and build recipe revision)'
    }
    $versionLines += "Corresponding source written offer (GPLv2 section 3(b), valid for at least 3 years): https://github.com/MaxiGP0/RusTidal-desktop/issues (see THIRD_PARTY_NOTICES.md)"
    [System.IO.File]::WriteAllText((Join-Path $stagingMpv 'VERSION.txt'), (($versionLines -join "`n") + "`n"), $Utf8NoBom)

    Assert-ReleaseTree -Root $stagingDir
    Write-Ok "staged in $stagingDir"

    # Serialize only the swap: overlapping runs may assemble in parallel, but
    # dist\tidal-desktop is always replaced as one complete directory.
    $lockPath = Join-Path $DistRoot '.release.lock'
    $lockStream = Enter-ReleaseLock -LockPath $lockPath

    # Re-check under the publication lock: another invocation could have been
    # interrupted after our startup recovery and before we acquired this lock.
    Invoke-PublishRecovery -DistRoot $DistRoot -FinalDir $DistDirFull -MarkerPath $PublishMarker

    if ([System.IO.Directory]::Exists($DistDirFull)) {
        $backupDir = Join-Path $DistRoot (".old-" + $runToken)
        # Durable journal: record the backup path BEFORE moving the previous
        # release aside so a crash between the two moves can be recovered.
        [System.IO.File]::WriteAllText($PublishMarker, ($backupDir + "`n"), $Utf8NoBom)
        try {
            [System.IO.Directory]::Move($DistDirFull, $backupDir)
        } catch {
            if ((Test-Path -LiteralPath $PublishMarker -PathType Leaf) -and (Test-ReleaseTreeQuiet -Root $DistDirFull)) {
                Remove-Item -LiteralPath $PublishMarker -Force -ErrorAction SilentlyContinue
            }
            throw
        }
    }
    try {
        [System.IO.Directory]::Move($stagingDir, $DistDirFull)
    } catch {
        if ($backupDir -and (-not [System.IO.Directory]::Exists($DistDirFull)) -and [System.IO.Directory]::Exists($backupDir)) {
            try {
                [System.IO.Directory]::Move($backupDir, $DistDirFull)
                $backupDir = $null
                if (Test-Path -LiteralPath $PublishMarker -PathType Leaf) {
                    Remove-Item -LiteralPath $PublishMarker -Force -ErrorAction SilentlyContinue
                }
            } catch {
                Write-Warning "Could not restore the previous dist\tidal-desktop from '$backupDir': $($_.Exception.Message). Re-run scripts\build-release.ps1 to recover automatically (marker: $PublishMarker)."
            }
        }
        throw
    }
    $backupDirToRemove = $backupDir
    $backupDir = $null
    Assert-ReleaseTree -Root $DistDirFull

    # Compute the listing and finish backup cleanup while the lock is still
    # held so the result certifies this run and recovery cannot race it.
    $distFiles = @(Get-ChildItem -LiteralPath $DistDirFull -Recurse -File | Sort-Object FullName)
    foreach ($file in $distFiles) {
        $relative = $file.FullName.Substring($DistDirFull.Length).TrimStart('\')
        $totalBytes += $file.Length
        $rows += [pscustomobject]@{ Relative = $relative; Size = (Format-Size $file.Length) }
    }
    $backupCleanupOk = $true
    if ($backupDirToRemove -and [System.IO.Directory]::Exists($backupDirToRemove)) {
        try {
            Remove-Item -LiteralPath $backupDirToRemove -Recurse -Force -ErrorAction Stop
        } catch {
            $backupCleanupOk = $false
            Write-Warning "Release is ready, but the previous dist backup could not be removed: $backupDirToRemove ($($_.Exception.Message)). Keeping '$PublishMarker' so a later run finishes the cleanup."
        }
    }
    if ($backupCleanupOk -and (Test-Path -LiteralPath $PublishMarker -PathType Leaf)) {
        try {
            Remove-Item -LiteralPath $PublishMarker -Force -ErrorAction Stop
        } catch {
            Write-Warning "Release is ready, but the publication marker could not be removed: $PublishMarker ($($_.Exception.Message))."
        }
    }
    $lockStream.Dispose()
    $lockStream = $null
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
Write-Host "    mpv packaged: $($stagedMpvInfo.Full) (>= $($stagedMpvInfo.Minimum))"
Write-Host '    dist\tidal-desktop\'
foreach ($row in $rows) {
    Write-Host ("      {0}  {1}" -f $row.Relative.PadRight($maxLen), $row.Size.PadLeft(10))
}
$summary = "Total: $($rows.Count) files, $(Format-Size $totalBytes)"
Write-Host "    $summary" -ForegroundColor DarkGray
Write-Host "Release ready: $(Join-Path $DistDirFull 'tidal-desktop.exe')" -ForegroundColor Green
