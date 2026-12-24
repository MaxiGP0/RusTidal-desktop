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
    unsupported or broken binaries are never published to vendor\mpv. A
    PROVENANCE.txt sidecar recording the validated version/header and the fetch
    source (shinchiro release tag, release URL, asset, build-recipe revision or
    winget fallback) is published atomically with the binary.
    -PinFile <path> uses a pinned release JSON (tag, asset, archive_size,
    archive_sha256, mpv_exe_sha256): the archive and extracted mpv.exe are
    verified by SHA-256 before extraction/execution, and no latest lookup or
    winget fallback is allowed (used by the release workflow).
#>
[CmdletBinding()]
param(
    [switch]$Force,
    [string]$PinFile = ''
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
try { [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12 } catch { }

$RepoRoot = Split-Path -Parent $PSScriptRoot
$DestDir = Join-Path $RepoRoot 'vendor\mpv'
$DestExe = Join-Path $DestDir 'mpv.exe'
$DestCom = Join-Path $DestDir 'mpv.com'
$DestProv = Join-Path $DestDir 'PROVENANCE.txt'
$MinimumMpvMinor = 41
$UserAgent = 'tidal-desktop-fetch-mpv'
$ReleasesApi = 'https://api.github.com/repos/shinchiro/mpv-winbuild-cmake/releases/latest'
$RecipeApiBase = 'https://api.github.com/repos/shinchiro/mpv-winbuild-cmake'
$Utf8NoBom = New-Object System.Text.UTF8Encoding($false)

# Optional pinned release (release workflow): exact shinchiro asset + SHA-256.
$PinnedTag = ''
$PinnedAsset = ''
$PinnedArchiveSize = 0
$PinnedArchiveSha256 = ''
$PinnedExeSha256 = ''
if ($PinFile) {
    $pinPath = $PinFile
    if (-not [System.IO.Path]::IsPathRooted($pinPath)) {
        $pinPath = Join-Path (Get-Location).Path $pinPath
    }
    if (-not (Test-Path -LiteralPath $pinPath -PathType Leaf)) {
        throw "mpv pin file not found: $pinPath"
    }
    $pin = Get-Content -LiteralPath $pinPath -Raw -Encoding UTF8 | ConvertFrom-Json
    $PinnedTag = [string]$pin.tag
    $PinnedAsset = [string]$pin.asset
    $PinnedArchiveSize = [int64]$pin.archive_size
    $PinnedArchiveSha256 = ([string]$pin.archive_sha256).ToLowerInvariant()
    $PinnedExeSha256 = ([string]$pin.mpv_exe_sha256).ToLowerInvariant()
    if ($PinnedTag -notmatch '^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$') { throw "Invalid pinned mpv tag: '$PinnedTag'" }
    if ($PinnedAsset -notmatch '^mpv-x86_64-[A-Za-z0-9._-]+\.7z$') { throw "Invalid pinned mpv asset: '$PinnedAsset'" }
    if ($PinnedArchiveSize -le 0) { throw 'Invalid pinned mpv archive_size.' }
    if ($PinnedArchiveSha256 -notmatch '^[0-9a-f]{64}$') { throw 'Invalid pinned mpv archive_sha256.' }
    if ($PinnedExeSha256 -notmatch '^[0-9a-f]{64}$') { throw 'Invalid pinned mpv mpv_exe_sha256.' }
    Write-Host "Pinned mpv release: $PinnedTag / $PinnedAsset" -ForegroundColor DarkGray
}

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

function ConvertTo-SingleLineField {
    param([AllowNull()][string]$Value)
    if ($null -eq $Value) { return '' }
    $clean = $Value -replace '[\r\n\t]+', ' '
    $clean = ($clean -replace '[\x00-\x1F\x7F]', '').Trim()
    if ($clean.Length -gt 1024) { $clean = $clean.Substring(0, 1024).Trim() }
    return $clean
}

# Best-effort build-recipe revision lookup for a shinchiro release tag:
# lightweight refs provide the commit directly; annotated tags are dereferenced
# via the git/tags endpoint. Failures never fail the mpv download: they record
# "unresolved" and the release tag URL.
function Resolve-ShinchiroRecipeRevision {
    param([AllowNull()][string]$Tag)
    $result = [pscustomobject]@{
        Revision = 'unresolved'
        Source   = 'https://github.com/shinchiro/mpv-winbuild-cmake'
    }
    $cleanTag = ConvertTo-SingleLineField $Tag
    if ($cleanTag) {
        $encoded = [Uri]::EscapeDataString($cleanTag)
        $result.Source = "https://github.com/shinchiro/mpv-winbuild-cmake/releases/tag/$encoded"
        try {
            $headers = @{ 'User-Agent' = $UserAgent; 'Accept' = 'application/vnd.github+json' }
            $ref = Invoke-RestMethod -Uri "$RecipeApiBase/git/ref/tags/$encoded" -UseBasicParsing -Headers $headers -TimeoutSec 15
            $sha = ''
            if ($ref -and $ref.object -and $ref.object.sha) {
                if ($ref.object.type -eq 'tag') {
                    $tagObj = Invoke-RestMethod -Uri "$RecipeApiBase/git/tags/$($ref.object.sha)" -UseBasicParsing -Headers $headers -TimeoutSec 15
                    if ($tagObj -and $tagObj.object -and $tagObj.object.sha) { $sha = [string]$tagObj.object.sha }
                } else {
                    $sha = [string]$ref.object.sha
                }
            }
            if ($sha -match '^[0-9a-fA-F]{7,40}$') {
                $result.Revision = $sha.ToLowerInvariant()
                $result.Source = "https://github.com/shinchiro/mpv-winbuild-cmake/commit/$($result.Revision)"
            }
        } catch {
            # Keep tag URL + "unresolved"; never fail the download for this.
        }
    }
    return $result
}

function Copy-MpvFromDirectory {
    param(
        [Parameter(Mandatory = $true)][string]$SourceExe,
        [hashtable]$Provenance = @{},
        [string]$ExpectedExeSha256 = ''
    )
    if ($null -eq $Provenance) { $Provenance = @{} }
    $sourceDir = Split-Path -Parent $SourceExe
    $sourceCom = Join-Path $sourceDir 'mpv.com'
    $stageDir = Join-Path $env:TEMP ("tidal-mpv-candidate-" + [Guid]::NewGuid().ToString('N'))
    $tmpExe = $null
    $tmpCom = $null
    $tmpProv = $null
    $tmpExeBak = $null
    $tmpComBak = $null
    $tmpProvBak = $null
    try {
        New-Item -ItemType Directory -Force -Path $stageDir | Out-Null
        $stagedExe = Join-Path $stageDir 'mpv.exe'
        $stagedCom = Join-Path $stageDir 'mpv.com'
        $stagedProv = Join-Path $stageDir 'PROVENANCE.txt'
        Copy-Item -LiteralPath $SourceExe -Destination $stagedExe -Force
        $hasCom = Test-Path -LiteralPath $sourceCom -PathType Leaf
        if ($hasCom) {
            Copy-Item -LiteralPath $sourceCom -Destination $stagedCom -Force
        }
        if ($ExpectedExeSha256) {
            $actualExeHash = (Get-FileHash -LiteralPath $stagedExe -Algorithm SHA256).Hash.ToLowerInvariant()
            if ($actualExeHash -ne $ExpectedExeSha256.ToLowerInvariant()) {
                throw "Pinned mpv.exe SHA-256 mismatch (expected $ExpectedExeSha256, got $actualExeHash); candidate was not executed or published."
            }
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

        # Build the provenance sidecar for the validated candidate. Recording
        # the validated version/header makes stale metadata detectable later.
        $fetchSource = ''
        if ($Provenance.ContainsKey('Fetch source')) {
            $fetchSource = ConvertTo-SingleLineField ([string]$Provenance['Fetch source'])
        }
        if (-not $fetchSource) {
            throw "Internal error: provenance metadata for '$sourceDir' is missing 'Fetch source'; vendor\mpv was not modified."
        }
        $provLines = New-Object System.Collections.Generic.List[string]
        $provLines.Add("mpv version: $($info.Full)")
        $provLines.Add("Version header: $(ConvertTo-SingleLineField ([string]$info.FirstLine))")
        $provLines.Add("Fetch source: $fetchSource")
        foreach ($provKey in @('Shinchiro release tag', 'Shinchiro release URL', 'Shinchiro asset', 'Build recipe revision', 'Build recipe source')) {
            if ($Provenance.ContainsKey($provKey)) {
                $provValue = ConvertTo-SingleLineField ([string]$Provenance[$provKey])
                if ($provValue) { $provLines.Add("${provKey}: $provValue") }
            }
        }
        [System.IO.File]::WriteAllText($stagedProv, (($provLines -join "`n") + "`n"), $Utf8NoBom)

        # Copy to temporary names inside vendor\mpv, then replace the published
        # copies so a failed copy cannot leave a partial/unsupported binary or
        # old provenance attached to a different installed mpv.
        New-Item -ItemType Directory -Force -Path $DestDir | Out-Null
        $token = [Guid]::NewGuid().ToString('N')
        $tmpExe = Join-Path $DestDir (".mpv.exe." + $token + '.tmp')
        Copy-Item -LiteralPath $stagedExe -Destination $tmpExe -Force
        $tmpProv = Join-Path $DestDir (".PROVENANCE.txt." + $token + '.tmp')
        Copy-Item -LiteralPath $stagedProv -Destination $tmpProv -Force
        if ($hasCom) {
            $tmpCom = Join-Path $DestDir (".mpv.com." + $token + '.tmp')
            Copy-Item -LiteralPath $stagedCom -Destination $tmpCom -Force
        }

        $provInstalled = $false
        $exeInstalled = $false
        try {
            # Publish provenance first: once the new exe is in place the new
            # provenance is already in place (never old provenance + new mpv).
            # If the exe publish fails before swapping, roll provenance back.
            if (Test-Path -LiteralPath $DestProv -PathType Leaf) {
                $tmpProvBak = Join-Path $DestDir (".PROVENANCE.txt." + $token + '.bak')
                [System.IO.File]::Replace($tmpProv, $DestProv, $tmpProvBak)
                $tmpProv = $null
            } else {
                [System.IO.File]::Move($tmpProv, $DestProv)
                $tmpProv = $null
            }
            $provInstalled = $true

            if (Test-Path -LiteralPath $DestExe -PathType Leaf) {
                # File.Replace needs an explicit backup path: PowerShell binds a
                # $null string argument to '' (invalid path).
                $tmpExeBak = Join-Path $DestDir (".mpv.exe." + $token + '.bak')
                [System.IO.File]::Replace($tmpExe, $DestExe, $tmpExeBak)
                $tmpExe = $null
            } else {
                [System.IO.File]::Move($tmpExe, $DestExe)
                $tmpExe = $null
            }
            $exeInstalled = $true

            if ($tmpCom) {
                if (Test-Path -LiteralPath $DestCom -PathType Leaf) {
                    $tmpComBak = Join-Path $DestDir (".mpv.com." + $token + '.bak')
                    [System.IO.File]::Replace($tmpCom, $DestCom, $tmpComBak)
                    $tmpCom = $null
                } else {
                    [System.IO.File]::Move($tmpCom, $DestCom)
                    $tmpCom = $null
                }
            }
        } catch {
            if ($provInstalled -and -not $exeInstalled) {
                try {
                    if ($tmpProvBak -and (Test-Path -LiteralPath $tmpProvBak -PathType Leaf)) {
                        if (Test-Path -LiteralPath $DestProv -PathType Leaf) {
                            Remove-Item -LiteralPath $DestProv -Force -ErrorAction SilentlyContinue
                        }
                        [System.IO.File]::Move($tmpProvBak, $DestProv)
                        $tmpProvBak = $null
                    } elseif (Test-Path -LiteralPath $DestProv -PathType Leaf) {
                        Remove-Item -LiteralPath $DestProv -Force -ErrorAction SilentlyContinue
                    }
                } catch { }
            }
            throw
        }

        # Drop backups only after all selected files are in place.
        foreach ($bak in @($tmpProvBak, $tmpExeBak, $tmpComBak)) {
            if ($bak -and (Test-Path -LiteralPath $bak -PathType Leaf)) {
                Remove-Item -LiteralPath $bak -Force -ErrorAction SilentlyContinue
                if (-not (Test-Path -LiteralPath $bak -PathType Leaf)) {
                    if ($bak -eq $tmpProvBak) { $tmpProvBak = $null }
                    elseif ($bak -eq $tmpExeBak) { $tmpExeBak = $null }
                    elseif ($bak -eq $tmpComBak) { $tmpComBak = $null }
                }
            }
        }
    } finally {
        foreach ($leftover in @($tmpExe, $tmpCom, $tmpProv, $tmpExeBak, $tmpComBak, $tmpProvBak)) {
            if ($leftover -and (Test-Path -LiteralPath $leftover -PathType Leaf)) {
                Remove-Item -LiteralPath $leftover -Force -ErrorAction SilentlyContinue
            }
        }
        Remove-Item -LiteralPath $stageDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}

function Find-SevenZip {
    $candidates = New-Object System.Collections.Generic.List[string]
    $cmd = Get-Command '7z.exe' -ErrorAction SilentlyContinue
    if ($cmd -and $cmd.Source) { $candidates.Add($cmd.Source) }
    if ($env:ProgramFiles) { $candidates.Add((Join-Path $env:ProgramFiles '7-Zip\7z.exe')) }
    if (${env:ProgramFiles(x86)}) { $candidates.Add((Join-Path ${env:ProgramFiles(x86)} '7-Zip\7z.exe')) }
    foreach ($candidate in $candidates) {
        if ($candidate -and (Test-Path -LiteralPath $candidate -PathType Leaf)) { return $candidate }
    }
    return $null
}

function Invoke-ArchiveDownload {
    $release = $null
    if ($PinnedTag) {
        Write-Step "Downloading pinned shinchiro mpv build ($PinnedTag)"
        $assetName = $PinnedAsset
        $assetUrl = "https://github.com/shinchiro/mpv-winbuild-cmake/releases/download/$PinnedTag/$PinnedAsset"
        $assetSize = [int64]$PinnedArchiveSize
        $releaseTag = $PinnedTag
        $releaseUrl = "https://github.com/shinchiro/mpv-winbuild-cmake/releases/tag/$([Uri]::EscapeDataString($PinnedTag))"
    } else {
        Write-Step 'Downloading latest shinchiro mpv build (x86_64)'
        $release = Invoke-RestMethod -Uri $ReleasesApi -UseBasicParsing -Headers @{ 'User-Agent' = $UserAgent }
        $asset = @($release.assets | Where-Object { $_.name -match '^mpv-x86_64-\d[^/]*\.7z$' }) | Select-Object -First 1
        if (-not $asset) {
            throw 'No mpv-x86_64-*.7z asset found in the latest shinchiro/mpv-winbuild-cmake release.'
        }
        $assetName = [string]$asset.name
        $assetUrl = [string]$asset.browser_download_url
        $assetSize = [int64]$asset.size
        $releaseTag = ''
        if ($release.PSObject.Properties['tag_name']) {
            $releaseTag = ConvertTo-SingleLineField ([string]$release.tag_name)
        }
        $releaseUrl = ''
        if ($release.PSObject.Properties['html_url'] -and $release.html_url) {
            $releaseUrl = ConvertTo-SingleLineField ([string]$release.html_url)
        }
        if (-not $releaseUrl) {
            $encodedTag = [Uri]::EscapeDataString($releaseTag)
            $releaseUrl = "https://github.com/shinchiro/mpv-winbuild-cmake/releases/tag/$encodedTag"
        }
    }
    Write-Host "    Release ${releaseTag}: $assetName ($([math]::Round($assetSize / 1MB, 1)) MB)"

    $work = Join-Path $env:TEMP ("tidal-mpv-" + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Force -Path $work | Out-Null
    try {
        $archive = Join-Path $work $assetName
        Invoke-WebRequest -Uri $assetUrl -OutFile $archive -UseBasicParsing -Headers @{ 'User-Agent' = $UserAgent }
        $size = (Get-Item -LiteralPath $archive).Length
        if ($assetSize -gt 0 -and $size -ne $assetSize) {
            throw "Downloaded archive size mismatch: expected $assetSize bytes, got $size bytes."
        }
        if ($PinnedTag) {
            $archiveHash = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash.ToLowerInvariant()
            if ($archiveHash -ne $PinnedArchiveSha256) {
                throw "Pinned mpv archive SHA-256 mismatch for $assetName (expected $PinnedArchiveSha256, got $archiveHash); archive was not extracted."
            }
        }

        $extractDir = Join-Path $work 'extract'
        New-Item -ItemType Directory -Force -Path $extractDir | Out-Null
        $sevenZip = Find-SevenZip
        if ($sevenZip) {
            Write-Step 'Extracting archive with 7-Zip'
            $extractOutput = & $sevenZip x -y "-o$extractDir" $archive 2>&1
            if ($LASTEXITCODE -ne 0) {
                throw "7z.exe could not extract $assetName (exit $LASTEXITCODE): $($extractOutput -join ' ')"
            }
        } else {
            $tar = Join-Path $env:SystemRoot 'System32\tar.exe'
            if (-not (Test-Path -LiteralPath $tar)) { $tar = 'tar.exe' }
            Write-Step 'Extracting archive with Windows tar.exe'
            $tarOutput = & $tar -xf $archive -C $extractDir 2>&1
            if ($LASTEXITCODE -ne 0) {
                throw "tar.exe could not extract $assetName (exit $LASTEXITCODE): $($tarOutput -join ' ')"
            }
        }
        $found = Get-ChildItem -LiteralPath $extractDir -Recurse -File -Filter 'mpv.exe' | Select-Object -First 1
        if (-not $found) {
            throw 'mpv.exe was not found inside the extracted archive.'
        }
        $recipe = Resolve-ShinchiroRecipeRevision -Tag $releaseTag
        $fetchSource = if ($PinnedTag) { 'pinned shinchiro archive' } else { 'shinchiro archive' }
        $archiveProvenance = @{
            'Fetch source'             = $fetchSource
            'Shinchiro release tag'    = $releaseTag
            'Shinchiro release URL'    = $releaseUrl
            'Shinchiro asset'          = $assetName
            'Build recipe revision'    = $recipe.Revision
            'Build recipe source'      = $recipe.Source
        }
        Copy-MpvFromDirectory -SourceExe $found.FullName -Provenance $archiveProvenance -ExpectedExeSha256 $PinnedExeSha256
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
    Copy-MpvFromDirectory -SourceExe $source -Provenance @{ 'Fetch source' = 'winget shinchiro.mpv' }
}

# ---------------------------------------------------------------------------
# Already installed and supported?
# ---------------------------------------------------------------------------
if (-not $Force -and -not $PinnedTag) {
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
    if ($PinnedTag) {
        throw "Pinned mpv fetch failed: $($_.Exception.Message)"
    }
    Write-Warning "Release download/extraction failed: $($_.Exception.Message)"
}

if ($PinnedTag -and -not $haveExe) {
    throw 'Pinned mpv verification failed; refusing fallback to an unpinned build.'
}

# ---------------------------------------------------------------------------
# 2) Fallback: winget shinchiro.mpv (never used in pinned mode)
# ---------------------------------------------------------------------------
if (-not $haveExe -and -not $PinnedTag) {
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
    Remove-Item -LiteralPath $DestProv -Force -ErrorAction SilentlyContinue
    throw "Verification failed: '$DestExe --version' did not run correctly. Removed the broken binary."
}
if (-not $version.Supported) {
    Remove-Item -LiteralPath $DestExe -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $DestProv -Force -ErrorAction SilentlyContinue
    throw "Verification failed: vendor\mpv\mpv.exe is mpv $($version.Full), but version $($version.Minimum) or newer is required (restricted named-pipe IPC). Removed the unsupported binary; install/share a newer mpv build and retry."
}

$version.FirstLine
Write-Host "mpv $($version.Full) ready at $DestExe" -ForegroundColor Green
exit 0
