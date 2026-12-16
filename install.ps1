# One-line Windows installer for standalone rustd.exe
# Usage: irm https://raw.githubusercontent.com/chhuneang/rustd/main/install.ps1 | iex

$ErrorActionPreference = "Stop"

$InstallDir = Join-Path $env:LOCALAPPDATA "rustd"
$ExePath = Join-Path $InstallDir "rustd.exe"
$ReleaseUrl = "https://github.com/chhuneang/rustd/releases/latest/download/rustd.exe"

Write-Host "Installing rustd to $InstallDir..." -ForegroundColor Cyan
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null

$TmpPath = "$ExePath.tmp"
Invoke-WebRequest -Uri $ReleaseUrl -OutFile $TmpPath -UseBasicParsing
Move-Item -Path $TmpPath -Destination $ExePath -Force

# Add to User PATH if missing
$UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
if (-not $UserPath) { $UserPath = "" }
$PathParts = $UserPath -split ";" | Where-Object { $_ -and $_.Trim() -ne "" }
if ($PathParts -notcontains $InstallDir) {
    $NewPath = ($PathParts + $InstallDir) -join ";"
    [Environment]::SetEnvironmentVariable("Path", $NewPath, "User")
    $env:Path = "$env:Path;$InstallDir"
    Write-Host "Added $InstallDir to your User PATH." -ForegroundColor Green
}

Write-Host ""
Write-Host "rustd installed successfully!" -ForegroundColor Green
Write-Host "Launch GUI:  $ExePath"
Write-Host "Or open a new terminal and run:  rustd"
