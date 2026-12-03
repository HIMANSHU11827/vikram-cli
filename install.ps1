# VIKRAM installer for Windows (PowerShell 5+).
#
# One line:
#   irm https://raw.githubusercontent.com/HIMANSHU11827/vikram-cli/master/install.ps1 | iex
#
# Downloads the latest release zip for this machine, installs vikram.exe under
# %LOCALAPPDATA%\Vikram\bin, and adds that directory to the user PATH.
# Pass -Version v0.2.0 to pin, -Bin PATH to install a local binary, -NoPath to
# leave the PATH alone, or -Uninstall to remove it.
param(
    [string]$Version = "",
    [string]$Bin = "",
    [switch]$NoPath,
    [switch]$Uninstall
)

$ErrorActionPreference = "Stop"
$Repo = if ($env:VIKRAM_REPO) { $env:VIKRAM_REPO } else { "HIMANSHU11827/vikram-cli" }
$InstallDir = Join-Path $env:LOCALAPPDATA "Vikram\bin"
$Exe = Join-Path $InstallDir "vikram.exe"

function Write-Step($text) { Write-Host "`n==> $text" }
function Write-Say($text) { Write-Host "    $text" }

function Get-UserPath {
    [Environment]::GetEnvironmentVariable("Path", "User")
}

function Add-ToUserPath {
    $current = Get-UserPath
    $parts = @()
    if ($current) { $parts = $current -split ';' | Where-Object { $_ -ne "" } }
    if ($parts -contains $InstallDir) {
        Write-Say "$InstallDir is already on the user PATH"
        return
    }
    $next = (@($InstallDir) + $parts) -join ';'
    [Environment]::SetEnvironmentVariable("Path", $next, "User")
    Write-Say "added $InstallDir to the user PATH (open a new terminal)"
}

function Remove-FromUserPath {
    $current = Get-UserPath
    if (-not $current) { return }
    $next = ($current -split ';' | Where-Object { $_ -ne "" -and $_ -ne $InstallDir }) -join ';'
    [Environment]::SetEnvironmentVariable("Path", $next, "User")
    Write-Say "removed $InstallDir from the user PATH"
}

Write-Step "Detecting platform"
$arch = switch ($env:PROCESSOR_ARCHITECTURE) {
    "AMD64" { "x86_64" }
    "ARM64" { "x86_64" } # the shipped Windows build is x64 and runs under emulation
    default { throw "unsupported Windows architecture: $env:PROCESSOR_ARCHITECTURE" }
}
$target = "$arch-pc-windows-msvc"
Write-Say "os:   windows"
Write-Say "arch: $arch ($target)"
Write-Say "dir:  $InstallDir"

if ($Uninstall) {
    Write-Step "Uninstalling"
    if (Test-Path $Exe) {
        Remove-Item -Force $Exe
        Write-Say "removed $Exe"
    } else {
        Write-Say "not installed at $Exe"
    }
    Remove-FromUserPath
    Write-Say "State in %USERPROFILE%\.vikram was left untouched."
    exit 0
}

Write-Step "Locating the vikram binary"
if ($Bin) {
    if (-not (Test-Path $Bin)) { throw "-Bin does not exist: $Bin" }
    $source = (Resolve-Path $Bin).Path
    Write-Say "local binary: $source"
} else {
    if (-not $Version) {
        $release = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -UseBasicParsing
        $Version = $release.tag_name
        if (-not $Version) { throw "could not resolve the latest release; pass -Version vX.Y.Z" }
    }
    $asset = "vikram-$Version-$target.zip"
    $url = "https://github.com/$Repo/releases/download/$Version/$asset"
    Write-Say "release: $Version"
    Write-Say "source:  $url"
    $tmp = Join-Path $env:TEMP ("vikram-install-" + [guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Path $tmp | Out-Null
    try {
        Invoke-WebRequest -Uri $url -OutFile (Join-Path $tmp $asset) -UseBasicParsing
        Expand-Archive -Path (Join-Path $tmp $asset) -DestinationPath $tmp -Force
        $found = Get-ChildItem -Path $tmp -Recurse -Filter "vikram.exe" | Select-Object -First 1
        if (-not $found) { throw "$asset contains no vikram.exe" }
        $source = $found.FullName
    } finally {
        Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
    }
}

Write-Step "Installing the binary"
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
Copy-Item -Force $source $Exe
Write-Say "installed: $Exe"

Write-Step "Verifying"
& $Exe --version
if ($LASTEXITCODE -ne 0) { throw "$Exe --version failed" }

if (-not $NoPath) { Add-ToUserPath } else { Write-Say "-NoPath: left the user PATH unchanged" }

Write-Host ""
Write-Host "Done. Binary: $Exe"
Write-Host "Open a new terminal, then run: vikram doctor"
