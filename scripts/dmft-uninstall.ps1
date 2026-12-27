<#
.SYNOPSIS
    Removes the DefinerC device MFT and restores the camera configuration
    exactly as it was before dmft-install.ps1 ran.

.DESCRIPTION
    Automatically re-launches itself with administrator rights (one UAC prompt)
    when run from a normal terminal; -DryRun needs no elevation.
    Restores the chains recorded in the backup, then sweeps every camera chain
    for our CLSID (covering cameras plugged in after installation) and removes
    the legacy singular value as well. User settings and logs are kept.
.PARAMETER NoRestart
    Do not restart the camera frame server.
.PARAMETER DryRun
    Show what would be done without changing anything (no elevation needed).
#>
param(
    [switch]$NoRestart,
    [switch]$DryRun
)

$ErrorActionPreference = 'Stop'

$CLSID = '{20195221-D3E8-4105-9AAB-877ABFEF000E}'
$IFACE_CLASS = '{e5323777-f976-4f5b-9b55-b94699c46e44}'
$DataDir = Join-Path $env:ProgramData 'DefinerC'
$BackupFile = Join-Path $DataDir 'dmft-install.json'

function Fail([string]$message) {
    Write-Host "ERROR: $message" -ForegroundColor Red
    exit 1
}

function Test-Admin {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    (New-Object Security.Principal.WindowsPrincipal($identity)).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

# Re-launch elevated automatically when run from a normal terminal, matching
# install.ps1. Dry-run needs no elevation.
if (-not $DryRun -and -not (Test-Admin)) {
    $scriptPath = if ($PSCommandPath) { $PSCommandPath } else { [string]$MyInvocation.MyCommand.Path }
    if (-not $scriptPath) { Fail 'Cannot locate dmft-uninstall.ps1 for elevation.' }
    $argList = "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File `"$scriptPath`""
    foreach ($key in @($PSBoundParameters.Keys)) {
        $val = $PSBoundParameters[$key]
        if ($val -is [switch] -and $val.IsPresent) { $argList += " -$key" }
    }
    try {
        $proc = Start-Process -FilePath 'powershell.exe' -Verb RunAs -ArgumentList $argList -WindowStyle Hidden -Wait -PassThru
        $code = $proc.ExitCode
    } catch {
        Fail "Could not start the elevated uninstaller (UAC cancelled?): $($_.Exception.Message)"
    }
    if ($code -eq 0) {
        Write-Host 'Done. Camera protection removed.' -ForegroundColor Green
    } else {
        Write-Host "Elevated uninstaller failed with exit code $code. Run this script in an administrator PowerShell to see details." -ForegroundColor Yellow
    }
    exit $code
}

if (-not $DryRun) {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($identity)
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        Fail 'Administrator rights are required.'
    }
}

$hklm = [Microsoft.Win32.RegistryKey]::OpenBaseKey([Microsoft.Win32.RegistryHive]::LocalMachine, [Microsoft.Win32.RegistryView]::Registry64)
$writable = -not $DryRun
$restored = 0
$softwareKeys = New-Object System.Collections.ArrayList

if (Test-Path -LiteralPath $BackupFile) {
    $backup = Get-Content -LiteralPath $BackupFile -Raw | ConvertFrom-Json
    foreach ($record in @($backup.devices)) {
        $path = "SYSTEM\CurrentControlSet\Control\DeviceClasses\$IFACE_CLASS\$($record.interface)\#GLOBAL\Device Parameters"
        $parameters = $hklm.OpenSubKey($path, $writable)
        if (-not $parameters) { continue }
        if ($record.hadChain) {
            $kind = [Microsoft.Win32.RegistryValueKind]::$($record.chainKind)
            if ($writable) { $parameters.SetValue('CameraDeviceMftCLSIDChain', [string[]]@($record.chainValue), $kind) }
            Write-Host "RESTORED chain on $($record.device)"
        } else {
            if ($writable) { $parameters.DeleteValue('CameraDeviceMftCLSIDChain', $false) }
            Write-Host "REMOVED  chain on $($record.device)"
        }
        $parameters.Close()
        if ($record.softwareKey) { [void]$softwareKeys.Add($record.softwareKey) }
        $restored++
    }
} else {
    Write-Host 'No backup file: removing DefinerC from every camera chain instead.' -ForegroundColor Yellow
}

# Always sweep every camera interface as well: a camera plugged in after
# installation (or a -Force run) is not necessarily in the backup.
$classRoot = $hklm.OpenSubKey("SYSTEM\CurrentControlSet\Control\DeviceClasses\$IFACE_CLASS", $writable)
if ($classRoot) {
    foreach ($interface in $classRoot.GetSubKeyNames()) {
        $parameters = $classRoot.OpenSubKey("$interface\#GLOBAL\Device Parameters", $writable)
        if (-not $parameters) { continue }
        $changed = $false
        foreach ($valueName in @('CameraDeviceMftCLSIDChain', 'CameraDeviceMftClsid')) {
            if ($parameters.GetValueNames() -notcontains $valueName) { continue }
            $raw = $parameters.GetValue($valueName)
            $chain = @($raw | Where-Object { $_ })
            if ($chain -notcontains $CLSID) { continue }
            $rest = @($chain | Where-Object { $_ -ne $CLSID -and $_.Trim() })
            if ($writable) {
                if ($rest.Count -gt 0) {
                    $parameters.SetValue('CameraDeviceMftCLSIDChain', [string[]]$rest, [Microsoft.Win32.RegistryValueKind]::MultiString)
                } else {
                    $parameters.DeleteValue('CameraDeviceMftCLSIDChain', $false)
                }
                if ($valueName -ne 'CameraDeviceMftCLSIDChain') {
                    $parameters.DeleteValue($valueName, $false)
                }
            }
            $changed = $true
        }
        if ($changed) { $restored++ }
        $parameters.Close()
    }
    $classRoot.Close()
}

# New-style per-device COM registration: scan every device class for ours.
$classRoot = $hklm.OpenSubKey('SYSTEM\CurrentControlSet\Control\Class', $false)
if ($classRoot) {
    foreach ($sub in $classRoot.GetSubKeyNames()) {
        if ($sub -notmatch '^\{[0-9a-fA-F-]+\}\\\d{4}$') { continue }
        $candidate = "SYSTEM\CurrentControlSet\Control\Class\$sub"
        if ($softwareKeys -notcontains $candidate) { [void]$softwareKeys.Add($candidate) }
    }
}
foreach ($softwareKey in $softwareKeys) {
    $parent = $hklm.OpenSubKey($softwareKey, $writable)
    if (-not $parent) { continue }
    $classes = $parent.OpenSubKey('Classes\CLSID', $writable)
    if ($classes -and ($classes.GetSubKeyNames() -contains $CLSID)) {
        if ($writable) { $classes.DeleteSubKeyTree($CLSID, $false) }
        Write-Host "REMOVED  COM class under $softwareKey"
    }
    if ($classes) { $classes.Close() }
    $parent.Close()
}

$classesRoot = $hklm.OpenSubKey('SOFTWARE\Classes\CLSID', $writable)
$registeredDll = ''
if ($classesRoot) {
    $sub = $classesRoot.OpenSubKey("$CLSID\InprocServer32", $false)
    if ($sub) { $registeredDll = [string]$sub.GetValue('', ''); $sub.Close() }
    if ($classesRoot.GetSubKeyNames() -contains $CLSID) {
        if ($writable) { $classesRoot.DeleteSubKeyTree($CLSID, $false) }
        Write-Host 'REMOVED  global COM class'
    }
    $classesRoot.Close()
}
$hklm.Close()

$deployedDll = Join-Path $DataDir 'definerc_dmft.dll'
if ((Test-Path -LiteralPath $deployedDll) -and (($registeredDll -eq $deployedDll) -or -not $registeredDll)) {
    try {
        if ($writable) { Remove-Item -LiteralPath $deployedDll -Force }
        Write-Host "REMOVED  deployed DLL $deployedDll"
    } catch {
        Write-Host "Could not remove ${deployedDll}: $($_.Exception.Message)" -ForegroundColor Yellow
    }
}

if ((Test-Path -LiteralPath $BackupFile) -and $writable) {
    Move-Item -LiteralPath $BackupFile -Destination ($BackupFile + ".removed-" + (Get-Date -Format 'yyyyMMdd-HHmmss')) -Force
}

if ($writable -and -not $NoRestart) {
    $running = Get-Service -Name FrameServer -ErrorAction SilentlyContinue
    if ($running -and $running.Status -ne 'Stopped') {
        try { Stop-Service -Name FrameServer -Force -ErrorAction Stop; Write-Host 'Frame Server service stopped (it restarts on demand).' } catch { Write-Host "Could not stop the Frame Server service: $($_.Exception.Message)" -ForegroundColor Yellow }
    }
    $monitors = @(Get-Process -Name FrameServerMonitor -ErrorAction SilentlyContinue)
    if ($monitors.Count -gt 0) {
        $monitors | Stop-Process -Force -ErrorAction SilentlyContinue
        Write-Host "Frame Server Monitor restarted ($($monitors.Count) process)."
    }
}

Write-Host ''
Write-Host "Done. Cameras restored: $restored. DefinerC no longer touches any camera." -ForegroundColor Green
exit 0
