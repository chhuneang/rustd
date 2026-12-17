# One-line Windows installer for standalone rustd.exe
# Usage: irm https://raw.githubusercontent.com/chhuneang/rustd/main/install.ps1 | iex

$ErrorActionPreference = "Stop"

# Ensure TLS 1.2 is enabled on Windows PowerShell 5.1
try {
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
} catch {
}

$InstallDir = (Join-Path $env:LOCALAPPDATA "rustd").TrimEnd('\')
$ExePath = Join-Path $InstallDir "rustd.exe"
$ReleaseUrl = "https://github.com/chhuneang/rustd/releases/latest/download/rustd.exe"

Write-Host "Installing rustd to $InstallDir..." -ForegroundColor Cyan
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null

$TmpPath = "$ExePath.tmp"
$PrevProgress = $ProgressPreference
$ProgressPreference = "SilentlyContinue"
try {
    Invoke-WebRequest -Uri $ReleaseUrl -OutFile $TmpPath -UseBasicParsing
    $FileInfo = Get-Item -LiteralPath $TmpPath
    if ($FileInfo.Length -lt 1048576) {
        throw "Downloaded rustd.exe appears incomplete ($($FileInfo.Length) bytes)."
    }
    $Header = New-Object byte[] 2
    $Stream = [System.IO.File]::OpenRead($TmpPath)
    try {
        [void]$Stream.Read($Header, 0, 2)
    } finally {
        $Stream.Dispose()
    }
    if ($Header[0] -ne 0x4D -or $Header[1] -ne 0x5A) {
        throw "Downloaded file is not a valid Windows executable."
    }
    Move-Item -Path $TmpPath -Destination $ExePath -Force
} finally {
    $ProgressPreference = $PrevProgress
    if (Test-Path -LiteralPath $TmpPath) {
        Remove-Item -LiteralPath $TmpPath -Force -ErrorAction SilentlyContinue
    }
}

# Add to User PATH if missing
$UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
if (-not $UserPath) { $UserPath = "" }
$PathParts = @($UserPath -split ";" | ForEach-Object { $_.Trim().TrimEnd('\') } | Where-Object { $_ -ne "" })
if ($PathParts -notcontains $InstallDir) {
    $NewPath = ($PathParts + $InstallDir) -join ";"
    [Environment]::SetEnvironmentVariable("Path", $NewPath, "User")
    Write-Host "Added $InstallDir to your User PATH." -ForegroundColor Green
}

$CurrentParts = @($env:Path -split ";" | ForEach-Object { $_.Trim().TrimEnd('\') } | Where-Object { $_ -ne "" })
if ($CurrentParts -notcontains $InstallDir) {
    $env:Path = ($CurrentParts + $InstallDir) -join ";"
}

Write-Host ""
Write-Host "rustd installed successfully!" -ForegroundColor Green
Write-Host "Launch GUI:  $ExePath"
Write-Host "Or open a new terminal and run:  rustd"
