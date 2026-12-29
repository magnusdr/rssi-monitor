<#
.SYNOPSIS
    Stops rssi-monitor, removes its launch-at-login entry, and deletes C:\Program Files\rssi-monitor.
.DESCRIPTION
    Takes no arguments. Elevates to Administrator automatically because Program Files is protected.
    Run with: powershell -ExecutionPolicy Bypass -File .\uninstall.ps1
#>
$ErrorActionPreference = 'Stop'

$installDir = 'C:\Program Files\rssi-monitor'
$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$runValue = 'RssiMonitor'

$principal = New-Object Security.Principal.WindowsPrincipal(
    [Security.Principal.WindowsIdentity]::GetCurrent()
)
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Host "Administrator privileges required for '$installDir'; elevating..." -ForegroundColor Yellow
    $psExe = Join-Path $env:WINDIR 'System32\WindowsPowerShell\v1.0\powershell.exe'
    $argList = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', ('"' + $PSCommandPath + '"'))
    $proc = Start-Process -FilePath $psExe -ArgumentList $argList -Verb RunAs -PassThru -Wait
    if ($proc.ExitCode -ne 0) {
        throw "Elevated uninstall failed (exit $($proc.ExitCode))"
    }
    return
}

$running = @(Get-Process -Name 'rssi-monitor' -ErrorAction SilentlyContinue)
if ($running.Count -gt 0) {
    Write-Host "Stopping $($running.Count) running instance(s) of rssi-monitor..."
    $running | Stop-Process -Force
    Start-Sleep -Milliseconds 400
}

$existing = (Get-ItemProperty -Path $runKey -Name $runValue -ErrorAction SilentlyContinue).$runValue
if ($existing) {
    if ($existing -like '*rssi-monitor.exe*') {
        Remove-ItemProperty -Path $runKey -Name $runValue
        Write-Host "Removed launch-at-login entry '$runValue'." -ForegroundColor Green
    }
    else {
        Write-Warning "Run key '$runValue' holds an unexpected value ('$existing'); left untouched."
    }
}
else {
    Write-Host 'No launch-at-login entry to remove.'
}

if (Test-Path -LiteralPath $installDir -PathType Container) {
    Remove-Item -LiteralPath $installDir -Recurse -Force
    Write-Host "Removed installed files: $installDir" -ForegroundColor Green
}
else {
    Write-Host "Install directory not found: $installDir"
}
