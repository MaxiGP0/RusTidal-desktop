#Requires -Version 5.1
<#
.SYNOPSIS
    Downloads a portable mpv build for Windows x64 into vendor\mpv\mpv.exe.
.DESCRIPTION
    Fetches the latest shinchiro/mpv-winbuild-cmake release asset matching
    mpv-x86_64-*.7z and extracts it with Windows' bundled tar.exe (bsdtar).
    If download or extraction fails (for example, Windows 10's tar.exe cannot
    decode the LZMA-compressed .7z), falls back to installing shinchiro.mpv
    with winget and copying the located mpv.exe (and mpv.com when present).
    Finally runs `vendor\mpv\mpv.exe --version` (stdout redirected, since
    mpv.exe is a GUI-subsystem binary) and fails loudly if it does not work or
    reports a version older than 0.41 (Tidal Desktop's named-pipe IPC threat
    model relies on the restricted pipe controls introduced in mpv 0.41).
    Re-running the script is a no-op when a working vendor\mpv\mpv.exe of
    version 0.41 or newer already exists (use -Force to re-download). An older
    or unreadable cached binary is never reused: the script downloads a current
    build instead. Every archive or installed candidate is staged in a temporary
    directory and validated (>= 0.41) before vendor\mpv\mpv.exe is replaced, so
    unsupported or broken binaries are never published to vendor\mpv.
#>
[CmdletBinding()]
param(
    [switch]$Force
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
try { [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12 } catch { }

$RepoRoot = Split-Path -Parent $PSScriptRoot
$DestDir = Join-Path $RepoRoot 'vendor\mpv'
$DestExe = Join-Path $DestDir 'mpv.exe'
$DestCom = Join-Path $DestDir 'mpv.com'
$MinimumMpvMinor = 41
$UserAgent = 'tidal-desktop-fetch-mpv'
$ReleasesApi = 'https://api.github.com/repos/shinchiro/mpv-winbuild-cmake/releases/latest'

function Write-Step([string]$Message) {
    Write-Host "==> $Message" -ForegroundColor Cyan
}

# mpv.exe is linked as a Windows GUI-subsystem binary: when invoked directly
# from PowerShell it returns immediately without attaching to the console.
# Start-Process -Wait with redirected stdout reliably captures its output.
# Returns $null if the executable is missing, fails, or prints no recognizable
# version header; otherwise an object with Full/Major/Minor/Supported.
function Get-MpvVersionInfo([string]$ExePath) {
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

function Test-UsableMpv {
    param([string]$ExePath)
    $info = Get-MpvVersionInfo -ExePath $ExePath
    if ($null -eq $info) { return $false }
    return $info.Supported
}

function Copy-MpvFromDirectory([string]$SourceExe) {
    $sourceDir = Split-Path -Parent $SourceExe
    $sourceCom = Join-Path $sourceDir 'mpv.com'
    $stageDir = Join-Path $env:TEMP ("tidal-mpv-candidate-" + [Guid]::NewGuid().ToString('N'))
    $tmpExe = $null
    $tmpCom = $null
    $tmpExeBak = $null
    $tmpComBak = $null
    try {
        New-Item -ItemType Directory -Force -Path $stageDir | Out-Null
        $stagedExe = Join-Path $stageDir 'mpv.exe'
        $stagedCom = Join-Path $stageDir 'mpv.com'
        Copy-Item -LiteralPath $SourceExe -Destination $stagedExe -Force
        $hasCom = Test-Path -LiteralPath $sourceCom -PathType Leaf
        if ($hasCom) {
            Copy-Item -LiteralPath $sourceCom -Destination $stagedCom -Force
        }

        # Validate the staged candidate before touching vendor\mpv so an
        # unsupported or broken binary is never published (not even briefly).
        $info = Get-MpvVersionInfo -ExePath $stagedExe
        if ($null -eq $info) {
            throw "Candidate mpv from '$sourceDir' failed validation ('mpv.exe --version' did not run correctly); vendor\mpv was not modified."
        }
        if (-not $info.Supported) {
            throw "Candidate mpv from '$sourceDir' is $($info.Full), older than $($info.Minimum) (required for restricted named-pipe IPC); vendor\mpv was not modified."
        }

        # Copy to temporary names inside vendor\mpv, then replace the published
        # copies so a failed copy cannot leave a partial/unsupported binary.
        New-Item -ItemType Directory -Force -Path $DestDir | Out-Null
        $token = [Guid]::NewGuid().ToString('N')
        $tmpExe = Join-Path $DestDir (".mpv.exe." + $token + '.tmp')
        Copy-Item -LiteralPath $stagedExe -Destination $tmpExe -Force
        if ($hasCom) {
            $tmpCom = Join-Path $DestDir (".mpv.com." + $token + '.tmp')
            Copy-Item -LiteralPath $stagedCom -Destination $tmpCom -Force
        }
        if (Test-Path -LiteralPath $DestExe -PathType Leaf) {
            # File.Replace needs an explicit backup path: PowerShell binds a
            # $null string argument to '' (invalid path).
            $tmpExeBak = Join-Path $DestDir (".mpv.exe." + $token + '.bak')
            [System.IO.File]::Replace($tmpExe, $DestExe, $tmpExeBak)
            $tmpExe = $null
            Remove-Item -LiteralPath $tmpExeBak -Force -ErrorAction SilentlyContinue
            if (-not (Test-Path -LiteralPath $tmpExeBak -PathType Leaf)) { $tmpExeBak = $null }
        } else {
            [System.IO.File]::Move($tmpExe, $DestExe)
            $tmpExe = $null
        }
        if ($tmpCom) {
            if (Test-Path -LiteralPath $DestCom -PathType Leaf) {
                $tmpComBak = Join-Path $DestDir (".mpv.com." + $token + '.bak')
                [System.IO.File]::Replace($tmpCom, $DestCom, $tmpComBak)
                $tmpCom = $null
                Remove-Item -LiteralPath $tmpComBak -Force -ErrorAction SilentlyContinue
                if (-not (Test-Path -LiteralPath $tmpComBak -PathType Leaf)) { $tmpComBak = $null }
            } else {
                [System.IO.File]::Move($tmpCom, $DestCom)
                $tmpCom = $null
            }
        }
    } finally {
        foreach ($leftover in @($tmpExe, $tmpCom, $tmpExeBak, $tmpComBak)) {
            if ($leftover -and (Test-Path -LiteralPath $leftover -PathType Leaf)) {
                Remove-Item -LiteralPath $leftover -Force -ErrorAction SilentlyContinue
            }
        }
        Remove-Item -LiteralPath $stageDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}

function Invoke-ArchiveDownload {
    Write-Step 'Downloading latest shinchiro mpv build (x86_64)'
    $release = Invoke-RestMethod -Uri $ReleasesApi -UseBasicParsing -Headers @{ 'User-Agent' = $UserAgent }
    $asset = @($release.assets | Where-Object { $_.name -match '^mpv-x86_64-\d[^/]*\.7z$' }) | Select-Object -First 1
    if (-not $asset) {
        throw 'No mpv-x86_64-*.7z asset found in the latest shinchiro/mpv-winbuild-cmake release.'
    }
    Write-Host "    Release $($release.tag_name): $($asset.name) ($([math]::Round($asset.size / 1MB, 1)) MB)"

    $work = Join-Path $env:TEMP ("tidal-mpv-" + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Force -Path $work | Out-Null
    try {
        $archive = Join-Path $work $asset.name
        Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $archive -UseBasicParsing -Headers @{ 'User-Agent' = $UserAgent }
        $size = (Get-Item -LiteralPath $archive).Length
        if ([int64]$asset.size -gt 0 -and $size -ne [int64]$asset.size) {
            throw "Downloaded archive size mismatch: expected $($asset.size) bytes, got $size bytes."
        }

        $tar = Join-Path $env:SystemRoot 'System32\tar.exe'
        if (-not (Test-Path -LiteralPath $tar)) { $tar = 'tar.exe' }
        $extractDir = Join-Path $work 'extract'
        New-Item -ItemType Directory -Force -Path $extractDir | Out-Null
        Write-Step 'Extracting archive with Windows tar.exe'
        $tarOutput = & $tar -xf $archive -C $extractDir 2>&1
        if ($LASTEXITCODE -ne 0) {
            throw "tar.exe could not extract $($asset.name) (exit $LASTEXITCODE): $($tarOutput -join ' ')"
        }
        $found = Get-ChildItem -LiteralPath $extractDir -Recurse -File -Filter 'mpv.exe' | Select-Object -First 1
        if (-not $found) {
            throw 'mpv.exe was not found inside the extracted archive.'
        }
        Copy-MpvFromDirectory -SourceExe $found.FullName
    } finally {
        Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
    }
}

function Find-InstalledMpvExe {
    $candidates = New-Object System.Collections.Generic.List[string]

    # 1) Add/Remove Programs entries: InstallLocation / DisplayIcon / UninstallString.
    $uninstallRoots = @(
        'HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*',
        'HKLM:\Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*',
        'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*'
    )
    foreach ($root in $uninstallRoots) {
        $entries = @(Get-ItemProperty -Path $root -ErrorAction SilentlyContinue | Where-Object {
            $_.PSObject.Properties['DisplayName'] -and $_.DisplayName -match 'mpv'
        })
        foreach ($entry in $entries) {
            if ($entry.PSObject.Properties['InstallLocation'] -and $entry.InstallLocation) {
                $candidates.Add((Join-Path $entry.InstallLocation 'mpv.exe'))
            }
            if ($entry.PSObject.Properties['DisplayIcon'] -and $entry.DisplayIcon -and $entry.DisplayIcon -match 'mpv\.exe') {
                $candidates.Add((($entry.DisplayIcon -replace ',\d+\s*$', '').Trim('"')))
            }
        }
    }

    # 2) Common install and portable locations.
    $programDirs = @($env:ProgramFiles, ${env:ProgramFiles(x86)}, (Join-Path $env:LOCALAPPDATA 'Programs'))
    foreach ($dir in $programDirs) {
        if ($dir -and (Test-Path -LiteralPath $dir)) {
            $candidates.Add((Join-Path $dir 'MPV Player\mpv.exe'))
            $candidates.Add((Join-Path $dir 'mpv\mpv.exe'))
            foreach ($sub in @(Get-ChildItem -LiteralPath $dir -Directory -Filter '*mpv*' -ErrorAction SilentlyContinue)) {
                $candidates.Add((Join-Path $sub.FullName 'mpv.exe'))
            }
        }
    }
    $wingetLinks = Join-Path $env:LOCALAPPDATA 'Microsoft\WinGet\Links\mpv.exe'
    $candidates.Add($wingetLinks)
    $onPath = Get-Command mpv.exe -ErrorAction SilentlyContinue
    if ($onPath -and $onPath.Source) { $candidates.Add($onPath.Source) }

    # Test candidates in priority order and skip unsupported/unreadable ones so
    # an old install does not hide a usable one later in the list. Each path is
    # tested at most once.
    $tested = @{}
    foreach ($candidate in $candidates) {
        if (-not $candidate) { continue }
        if ($tested.ContainsKey($candidate)) { continue }
        $tested[$candidate] = $true
        if (-not (Test-Path -LiteralPath $candidate -PathType Leaf)) { continue }
        if (Test-UsableMpv -ExePath $candidate) {
            return $candidate
        }
    }

    # 3) Last resort: scan the WinGet packages tree for portable zip installs.
    $packagesDir = Join-Path $env:LOCALAPPDATA 'Microsoft\WinGet\Packages'
    if (Test-Path -LiteralPath $packagesDir) {
        $files = @(Get-ChildItem -LiteralPath $packagesDir -Recurse -File -Filter 'mpv.exe' -ErrorAction SilentlyContinue)
        foreach ($file in $files) {
            if ($tested.ContainsKey($file.FullName)) { continue }
            $tested[$file.FullName] = $true
            if (Test-UsableMpv -ExePath $file.FullName) {
                return $file.FullName
            }
        }
    }
    return $null
}

function Invoke-WingetFallback {
    Write-Step 'Falling back to winget (shinchiro.mpv)'
    $winget = Get-Command winget -ErrorAction SilentlyContinue
    if (-not $winget) {
        throw 'winget is not available on this machine.'
    }
    & winget install --id shinchiro.mpv -e --accept-source-agreements --accept-package-agreements
    if ($LASTEXITCODE -ne 0) {
        Write-Warning "winget exited with code $LASTEXITCODE; searching for the installed mpv.exe anyway."
    }
    $source = Find-InstalledMpvExe
    if (-not $source) {
        throw 'mpv.exe could not be located after winget install.'
    }
    Write-Host "    Copying $source"
    Copy-MpvFromDirectory -SourceExe $source
}

# ---------------------------------------------------------------------------
# Already installed and supported?
# ---------------------------------------------------------------------------
if (-not $Force) {
    $existing = Get-MpvVersionInfo -ExePath $DestExe
    if ($null -ne $existing) {
        if ($existing.Supported) {
            Write-Host "mpv already present at $DestExe" -ForegroundColor Green
            Write-Host "    $($existing.Full) (requires $($existing.Minimum) or newer)" -ForegroundColor DarkGray
            $existing.FirstLine | ForEach-Object { Write-Host "    $_" }
            exit 0
        }
        Write-Warning "Existing mpv at $DestExe is $($existing.Full), older than $($existing.Minimum) (required for restricted named-pipe IPC). Downloading a current build."
    }
}

# ---------------------------------------------------------------------------
# 1) Preferred path: shinchiro release archive + tar.exe
# ---------------------------------------------------------------------------
$haveExe = $false
try {
    Invoke-ArchiveDownload
    $haveExe = Test-UsableMpv -ExePath $DestExe
} catch {
    Write-Warning "Release download/extraction failed: $($_.Exception.Message)"
}

# ---------------------------------------------------------------------------
# 2) Fallback: winget shinchiro.mpv
# ---------------------------------------------------------------------------
if (-not $haveExe) {
    try {
        Invoke-WingetFallback
        $haveExe = Test-UsableMpv -ExePath $DestExe
    } catch {
        Write-Warning "winget fallback failed: $($_.Exception.Message)"
    }
}

if (-not $haveExe) {
    throw "Failed to provide a usable vendor\mpv\mpv.exe of version 0.41 or newer (tried the shinchiro release archive and the winget fallback). Run this script with network access, or install mpv 0.41+ manually and copy mpv.exe to vendor\mpv\mpv.exe."
}

# ---------------------------------------------------------------------------
# 3) Verify version and that the installed binary actually runs
# ---------------------------------------------------------------------------
Write-Step 'Verifying vendor\mpv\mpv.exe --version (requires 0.41 or newer)'
$version = Get-MpvVersionInfo -ExePath $DestExe
if ($null -eq $version) {
    Remove-Item -LiteralPath $DestExe -Force -ErrorAction SilentlyContinue
    throw "Verification failed: '$DestExe --version' did not run correctly. Removed the broken binary."
}
if (-not $version.Supported) {
    Remove-Item -LiteralPath $DestExe -Force -ErrorAction SilentlyContinue
    throw "Verification failed: vendor\mpv\mpv.exe is mpv $($version.Full), but version $($version.Minimum) or newer is required (restricted named-pipe IPC). Removed the unsupported binary; install/share a newer mpv build and retry."
}

$version.FirstLine
Write-Host "mpv $($version.Full) ready at $DestExe" -ForegroundColor Green
exit 0
