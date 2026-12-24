#Requires -Version 5.1
<#
.SYNOPSIS
    Builds the per-user Windows installer from dist\tidal-desktop.
.DESCRIPTION
    Requires the 12-file release tree produced by scripts\build-release.ps1 and
    Inno Setup 6.3+ (ISCC.exe). Output: dist\RusTidal-Setup-<Version>.exe.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidatePattern('^\d+\.\d+\.\d+$')]
    [string]$Version
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$RepoRootFull = [System.IO.Path]::GetFullPath((Split-Path -Parent $PSScriptRoot)).TrimEnd('\')
$DistDir = Join-Path $RepoRootFull 'dist\tidal-desktop'
$DistRoot = Join-Path $RepoRootFull 'dist'
$Iss = Join-Path $RepoRootFull 'installer\rustidal.iss'
$Icon = Join-Path $RepoRootFull 'assets\icon.ico'
$Marker = Join-Path $RepoRootFull 'installer\installer.marker'
$OutputExe = Join-Path $DistRoot "RusTidal-Setup-$Version.exe"

function Assert-File {
    param([Parameter(Mandatory = $true)][string]$Path)
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "Missing required file: $Path"
    }
    if ((Get-Item -LiteralPath $Path).Length -le 0) {
        throw "Required file is empty: $Path"
    }
}

function Find-Iscc {
    $command = Get-Command 'ISCC.exe' -ErrorAction SilentlyContinue
    if ($command -and $command.Source -and (Test-Path -LiteralPath $command.Source -PathType Leaf)) {
        return $command.Source
    }
    $candidates = @()
    if ($env:LOCALAPPDATA) {
        $candidates += Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe'
    }
    if (${env:ProgramFiles(x86)}) {
        $candidates += Join-Path ${env:ProgramFiles(x86)} 'Inno Setup 6\ISCC.exe'
    }
    if ($env:ProgramFiles) {
        $candidates += Join-Path $env:ProgramFiles 'Inno Setup 6\ISCC.exe'
    }
    foreach ($candidate in $candidates) {
        if (Test-Path -LiteralPath $candidate -PathType Leaf) {
            return $candidate
        }
    }
    throw 'Inno Setup 6 (ISCC.exe) was not found. Install it from https://jrsoftware.org/isdl.php or with: winget install JRSoftware.InnoSetup'
}

Assert-File $Iss
Assert-File $Icon
Assert-File $Marker
foreach ($relative in @(
    'tidal-desktop.exe',
    'mpv\mpv.exe',
    'mpv\VERSION.txt',
    'README.md',
    'README.es.md',
    'LICENSE',
    'THIRD_PARTY_NOTICES.md',
    'THIRD_PARTY_LICENSES.txt',
    'licenses\OFL-Inter.txt',
    'licenses\mpv-Copyright.txt',
    'licenses\GPL-2.0.txt',
    'licenses\LGPL-2.1.txt'
)) {
    Assert-File (Join-Path $DistDir $relative)
}

$iscc = Find-Iscc
[System.IO.Directory]::CreateDirectory($DistRoot) | Out-Null

& $iscc "/DAppVersion=$Version" "/DRusTidalSourceDir=$DistDir" "/DRusTidalOutputDir=$DistRoot" $Iss
if ($LASTEXITCODE -ne 0) {
    throw "ISCC failed with exit code $LASTEXITCODE"
}
if (-not (Test-Path -LiteralPath $OutputExe -PathType Leaf) -or (Get-Item -LiteralPath $OutputExe).Length -le 0) {
    throw "Installer output was not created: $OutputExe"
}

$hash = (Get-FileHash -LiteralPath $OutputExe -Algorithm SHA256).Hash.ToLowerInvariant()
$size = (Get-Item -LiteralPath $OutputExe).Length
Write-Host "Installer ready: $OutputExe" -ForegroundColor Green
Write-Host "  size: $size bytes"
Write-Host "  sha256: $hash"
