# Installer for furl (https://github.com/ghimiresdp/furl-cli).
#
#   powershell -ExecutionPolicy ByPass -c "irm https://raw.githubusercontent.com/ghimiresdp/furl-cli/main/scripts/install.ps1 | iex"
#
# Env vars:
#   $env:FURL_VERSION      Install a specific tag (e.g. "v0.9.1") instead of latest.
#   $env:FURL_INSTALL_DIR  Where to put the binary (default: "$env:LOCALAPPDATA\furl\bin").

$ErrorActionPreference = "Stop"

$Repo = "ghimiresdp/furl-cli"
$InstallDir = if ($env:FURL_INSTALL_DIR) { $env:FURL_INSTALL_DIR } else { "$env:LOCALAPPDATA\furl\bin" }

function Write-Info($msg) { Write-Host "info: $msg" -ForegroundColor Cyan }
function Write-Warn($msg) { Write-Host "warn: $msg" -ForegroundColor Yellow }
function Die($msg) { Write-Host "error: $msg" -ForegroundColor Red; exit 1 }

$Arch = if ([Environment]::Is64BitOperatingSystem) { "x86_64" } else { Die "unsupported architecture (32-bit Windows is not supported)" }
$Platform = "windows-$Arch"

# Returns the tag of the release GitHub marks as "Latest", which is never a
# pre-release. This repo's separate "furl-cli@X.Y.Z" / "furl-core@X.Y.Z"
# releases have no binaries, so only a "vX.Y.Z" tag will do.
function Get-LatestTag {
    try {
        $release = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest"
    } catch {
        Die "couldn't look up the latest release: $_"
    }
    if ($release.tag_name -notmatch '^v[0-9]') {
        Die "the latest release has no binaries; set `$env:FURL_VERSION to a tag from https://github.com/$Repo/releases"
    }
    return $release.tag_name
}

$Tag = if ($env:FURL_VERSION) { $env:FURL_VERSION } else {
    Write-Info "looking up the latest release..."
    Get-LatestTag
}

$Asset = "furl-$Tag-$Platform.zip"
$Url = "https://github.com/$Repo/releases/download/$Tag/$Asset"

$TmpDir = Join-Path $env:TEMP ([System.IO.Path]::GetRandomFileName())
New-Item -ItemType Directory -Path $TmpDir | Out-Null

try {
    Write-Info "downloading furl $Tag for $Platform..."
    $ArchivePath = Join-Path $TmpDir $Asset
    try {
        Invoke-WebRequest -Uri $Url -OutFile $ArchivePath
    } catch {
        Die "download failed: $Url (does a release for $Platform exist for $Tag?)"
    }

    Expand-Archive -Path $ArchivePath -DestinationPath $TmpDir -Force

    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    Copy-Item -Path (Join-Path $TmpDir "furl.exe") -Destination (Join-Path $InstallDir "furl.exe") -Force

    Write-Info "installed furl to $InstallDir\furl.exe"

    $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if (";$UserPath;" -notlike "*;$InstallDir;*") {
        Write-Warn "$InstallDir is not on your PATH"
        [Environment]::SetEnvironmentVariable("Path", "$UserPath;$InstallDir", "User")
        Write-Info "added $InstallDir to your user PATH (restart your terminal to pick it up)"
    }

    Write-Info "run 'furl --help' to get started"
} finally {
    Remove-Item -Path $TmpDir -Recurse -Force -ErrorAction SilentlyContinue
}
