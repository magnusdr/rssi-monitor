<#
.SYNOPSIS
    Builds, installs rssi-monitor to C:\Program Files\rssi-monitor, enables launch at login, and starts it.
.DESCRIPTION
    Takes no arguments. Always runs 'cargo build --release' and installs the resulting
    executable to C:\Program Files\rssi-monitor\rssi-monitor.exe. Elevates to Administrator
    automatically because Program Files requires administrative write access.
    Run with: powershell -ExecutionPolicy Bypass -File .\install.ps1
#>
$ErrorActionPreference = 'Stop'

$installDir = 'C:\Program Files\rssi-monitor'
$exeName = 'rssi-monitor.exe'
$sourceExe = Join-Path $PSScriptRoot "target\release\$exeName"
$targetExe = Join-Path $installDir $exeName
$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$runValue = 'RssiMonitorNetQuality'

# Elevate if not already running as Administrator (Program Files is protected).
$principal = New-Object Security.Principal.WindowsPrincipal(
    [Security.Principal.WindowsIdentity]::GetCurrent()
)
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Host "Administrator privileges required for '$installDir'; elevating..." -ForegroundColor Yellow
    $psExe = Join-Path $env:WINDIR 'System32\WindowsPowerShell\v1.0\powershell.exe'
    $argList = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', ('"' + $PSCommandPath + '"'))
    $proc = Start-Process -FilePath $psExe -ArgumentList $argList -Verb RunAs -PassThru -Wait
    if ($proc.ExitCode -ne 0) {
        throw "Elevated install failed (exit $($proc.ExitCode))"
    }
    return
}

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    throw "cargo is not on PATH. Install the Rust toolchain first."
}

Write-Host 'Building release binary with cargo...' -ForegroundColor Yellow
Push-Location $PSScriptRoot
try {
    & cargo build --release
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build --release failed (exit $LASTEXITCODE)"
    }
}
finally {
    Pop-Location
}

if (-not (Test-Path -LiteralPath $sourceExe -PathType Leaf)) {
    throw "Release executable not found at '$sourceExe'."
}

# Stop any running instance before replacing the binary.
$running = @(Get-Process -Name 'rssi-monitor' -ErrorAction SilentlyContinue)
if ($running.Count -gt 0) {
    Write-Host "Stopping $($running.Count) running instance(s) of rssi-monitor..."
    $running | Stop-Process -Force
    Start-Sleep -Milliseconds 400
}

New-Item -ItemType Directory -Path $installDir -Force | Out-Null
Copy-Item -LiteralPath $sourceExe -Destination $targetExe -Force
Write-Host "Installed: $targetExe" -ForegroundColor Green

$command = '"' + $targetExe + '"'
New-ItemProperty -Path $runKey -Name $runValue -Value $command -PropertyType String -Force | Out-Null
Write-Host "Launch at login enabled: $command" -ForegroundColor Green

Start-Process -FilePath $targetExe
Write-Host 'Started rssi-monitor (Net Quality). Right-click its tray icon for options.' -ForegroundColor Green
Write-Host "State is kept in $env:LOCALAPPDATA\RssiMonitor (config.toml, netquality.db, latest.html)." -ForegroundColor DarkGray
Write-Host "On Windows 11, new tray icons may appear under the '^' hidden-icons menu; pin it there to keep it visible." -ForegroundColor DarkGray
