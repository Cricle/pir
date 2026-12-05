#Requires -Version 5.1
<#
.SYNOPSIS
  Install pir on Windows: downloads the x86_64 release archive and puts `pir`
  (and `pir-phone-server`) on your PATH.

.EXAMPLE
  irm http://<this-site>/install.ps1 | iex

.NOTES
  Environment:
    PIR_VERSION      release tag to install (default: latest release)
    PIR_INSTALL_DIR  destination (default: $env:LOCALAPPDATA\pir\bin)
    PIR_REPO         owner/repo (default: Cricle/pir)
    PIR_DOWNLOAD_BASE release download root (default: GitHub releases)
#>
[CmdletBinding()]
param(
  [string]$Version = $env:PIR_VERSION,
  [string]$InstallDir = $env:PIR_INSTALL_DIR,
  [string]$Repo = $(if ($env:PIR_REPO) { $env:PIR_REPO } else { 'Cricle/pir' })
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

function Say([string]$Message) { Write-Host $Message }
function Fail([string]$Message) { Write-Error "pir: $Message"; exit 1 }

$architecture = $env:PROCESSOR_ARCHITECTURE
if ($architecture -ne 'AMD64') {
  Fail "this installer supports x86_64 Windows only (found '$architecture'); build from source with cargo install pir-sdk"
}

if (-not $Version) {
  Say 'Resolving the latest pir release...'
  try {
    $release = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -UseBasicParsing
    $Version = $release.tag_name
  } catch {
    Fail "could not resolve the latest release. Set PIR_VERSION=vX.Y.Z and retry. ($($_.Exception.Message))"
  }
  if (-not $Version) { Fail 'the latest release has no tag; set PIR_VERSION=vX.Y.Z and retry' }
}

$asset = "pir-$Version-windows-x86_64.zip"
# Mirrors: PIR_DOWNLOAD_BASE points at a host that serves the same layout
# (<base>/<tag>/<asset>). Default is GitHub so this script keeps working when
# it is copied out of the page.
$downloadBase = if ($env:PIR_DOWNLOAD_BASE) { $env:PIR_DOWNLOAD_BASE.TrimEnd('/') } else { "https://github.com/$Repo/releases/download" }
$url = "$downloadBase/$Version/$asset"

$work = Join-Path ([System.IO.Path]::GetTempPath()) ("pir-install-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $work -Force | Out-Null

try {
  $zip = Join-Path $work $asset
  Say "Downloading $asset..."
  Invoke-WebRequest -Uri $url -OutFile $zip -UseBasicParsing

  # Integrity check: releases publish one SHA256SUMS.txt covering every
  # archive. A missing sums file is not fatal — the download is HTTPS-only.
  try {
    $sumsPath = Join-Path $work 'SHA256SUMS.txt'
    Invoke-WebRequest -Uri "$downloadBase/$Version/SHA256SUMS.txt" `
      -OutFile $sumsPath -UseBasicParsing
    $line = Get-Content $sumsPath | Where-Object { $_ -match [regex]::Escape($asset) } | Select-Object -First 1
    if ($line) {
      $expected = ($line -split '\s+')[0].ToLowerInvariant()
      $actual = (Get-FileHash -Path $zip -Algorithm SHA256).Hash.ToLowerInvariant()
      if ($expected -ne $actual) { Fail "checksum mismatch for $asset" }
      Say 'Checksum verified.'
    }
  } catch {
    if ($_.Exception.Message -match 'checksum mismatch') { throw }
  }

  Expand-Archive -Path $zip -DestinationPath $work -Force

  if (-not $InstallDir) {
    $InstallDir = Join-Path $env:LOCALAPPDATA 'pir\bin'
  }
  New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null

  $wanted = @('pir.exe', 'pir-phone-server.exe')
  $found = Get-ChildItem -Path $work -Recurse -File |
    Where-Object { $wanted -contains $_.Name }
  if (-not ($found | Where-Object { $_.Name -eq 'pir.exe' })) {
    Fail 'the archive did not contain pir.exe'
  }
  foreach ($binary in $found) {
    Copy-Item -Path $binary.FullName -Destination (Join-Path $InstallDir $binary.Name) -Force
    Say "installed $(Join-Path $InstallDir $binary.Name)"
  }

  $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
  $entries = @($userPath -split ';' | Where-Object { $_ })
  if ($entries -notcontains $InstallDir) {
    $newPath = (@($entries) + $InstallDir) -join ';'
    [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
    $env:Path = "$env:Path;$InstallDir"
    Say "Added $InstallDir to your user PATH (restart your terminal to pick it up everywhere)."
  }

  Say ''
  Say "pir $Version installed. Next: pir auth"
} finally {
  Remove-Item -Path $work -Recurse -Force -ErrorAction SilentlyContinue
}
